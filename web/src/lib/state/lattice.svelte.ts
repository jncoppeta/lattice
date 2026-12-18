import type {
	Agent,
	AuthMeState,
	Computer,
	ComputerStatus,
	ContextMenuState,
	DagTemplateSummary,
	EnrolledDevice,
	HarnessKind,
	HostOpenTunnelStatus,
	PairingCodeState,
	Pane,
	PaneKind,
	PaneLayout,
	PresenceViewer,
	PromptDialogState,
	ServerAgentStatus,
	Tab,
	TaskDag,
	ToastItem,
	WatchEventRecord,
	WatchKillRecord,
	WatchRecord,
	WorkspaceItem
} from '$lib/types';
import { normalizeReportedApp, type Osc7501Status } from '$lib/terminal/osc7501';
import { ResilientWebSocket, type WsConnState } from '$lib/net/ws-resilience';
import { explorerStore } from '$lib/state/explorer.svelte';
import {
	createNotificationTracker,
	DEFAULT_HOLD_MS,
	initAgentChimeAudio,
	playAgentChime,
	upsertNotification,
	type AgentNotification,
	type AgentNotificationKind
} from '$lib/terminal/notifications';

export interface HarnessPreset {
	harness: HarnessKind;
	model: string;
	label: string;
	program: string;
}

export const HARNESS_PRESETS: HarnessPreset[] = [
	{ harness: 'codex', model: 'Codex', label: 'Codex', program: 'codex' },
	{ harness: 'opencode', model: 'OpenCode', label: 'OpenCode', program: 'opencode' },
	{ harness: 'claude', model: 'Claude', label: 'Claude', program: 'claude' },
	{ harness: 'grok', model: 'Grok Build', label: 'Grok Build', program: 'grok' },
	{ harness: 'agy', model: 'AGY', label: 'AGY', program: 'agy' },
	{ harness: 'terminal', model: 'Terminal', label: 'Shell', program: 'sh' }
];

type SessionPane = {
	id: string;
	seat_id: string;
	name?: string;
	cwd?: string;
	program?: string;
	live_program?: string;
	base_program?: string;
	cols?: number;
	rows?: number;
	agent_status?: ServerAgentStatus;
};
type SessionTab = {
	id: string;
	name?: string;
	layout?: PaneLayout;
	ratios?: number[];
	grid_ratios?: { col: number; col_bottom: number; row: number };
	zoomed_pane?: string | null;
	panes?: SessionPane[];
};
type SessionWorkspace = { id: string; name?: string; cwd?: string; tabs?: SessionTab[] };
type SessionDoc = {
	ui?: { sidebar_width?: number };
	workspaces?: SessionWorkspace[];
};

function harnessOf(program: string): { harness: HarnessKind; model: string; kind: PaneKind } {
	const norm = String(program || 'sh').trim().toLowerCase();
	if (norm === 'gemini') {
		return { harness: 'gemini', model: 'Gemini', kind: 'agent' };
	}
	const preset = HARNESS_PRESETS.find((item) => item.program === norm);
	if (!preset || preset.harness === 'terminal') {
		return { harness: 'terminal', model: 'Terminal', kind: 'shell' };
	}
	return { harness: preset.harness, model: preset.model, kind: 'agent' };
}

const DEFAULT_PROGRAM_TITLES = new Set([
	'shell',
	'sh',
	'bash',
	'zsh',
	'terminal',
	'codex',
	'opencode',
	'claude',
	'grok',
	'grok build',
	'agy',
	'gemini'
]);

function isDefaultProgramTitle(title: string): boolean {
	return DEFAULT_PROGRAM_TITLES.has(title.trim().toLowerCase());
}

function displayLabelForProgram(program: string): string {
	const norm = String(program || 'sh').trim().toLowerCase();
	if (norm === 'gemini') return 'Gemini';
	const preset = HARNESS_PRESETS.find((item) => item.program === norm);
	if (!preset || preset.harness === 'terminal') return 'shell';
	return preset.label;
}

function normalizeHostToken(mode: 'ssh' | 'opentunnel', raw: string): string {
	const text = raw.trim().toLowerCase();
	if (!text) return '';
	if (mode === 'opentunnel') {
		try {
			const url = new URL(/^https?:\/\//.test(text) ? text : `https://${text}`);
			return url.hostname.toLowerCase();
		} catch {
			return text.split('/')[0].split(':')[0];
		}
	}
	const noUser = text.includes('@') ? text.slice(text.lastIndexOf('@') + 1) : text;
	return noUser.split(':')[0];
}

function loadSavedSelection(): { workspaceId?: string; tabId?: string; paneId?: string } | null {
	if (typeof window === 'undefined') return null;
	try {
		const raw = window.sessionStorage.getItem('lattice:view-selection');
		return raw ? JSON.parse(raw) : null;
	} catch {
		return null;
	}
}

function saveSelection(workspaceId: string, tabId: string, paneId: string) {
	if (typeof window === 'undefined') return;
	if (!workspaceId || workspaceId === 'pending') return;
	try {
		window.sessionStorage.setItem(
			'lattice:view-selection',
			JSON.stringify({ workspaceId, tabId, paneId })
		);
	} catch {
		/* ignore */
	}
}

function loadPresenceIdentity(): { sessionId?: string; name?: string } {
	if (typeof window === 'undefined') return {};
	try {
		const raw = window.sessionStorage.getItem('lattice:presence:identity');
		return raw ? JSON.parse(raw) : {};
	} catch {
		return {};
	}
}

function savePresenceIdentity(sessionId: string, name: string) {
	if (typeof window === 'undefined') return;
	try {
		window.sessionStorage.setItem(
			'lattice:presence:identity',
			JSON.stringify({ sessionId, name })
		);
	} catch {
		/* ignore */
	}
}

function takePairCodeFromUrl(): string | null {
	if (typeof window === 'undefined') return null;
	try {
		const url = new URL(window.location.href);
		const code = url.searchParams.get('pair');
		if (!code) return null;
		url.searchParams.delete('pair');
		const clean = `${url.pathname}${url.search}${url.hash}`;
		window.history.replaceState(null, '', clean);
		return code.replace(/\D/g, '');
	} catch {
		return null;
	}
}

function blankWorkspace(): WorkspaceItem {
	const pane: Pane = {
		id: 'pending',
		code: 'p',
		title: 'connecting',
		kind: 'shell',
		agent: 'lattice',
		harness: 'terminal',
		model: 'Terminal',
		cwd: '',
		status: 'idle'
	};
	const tab: Tab = {
		id: 'pending',
		code: 't',
		title: 'connecting',
		kind: 'shell',
		layout: 'single',
		panes: [pane],
		activePaneId: pane.id
	};
	return {
		id: 'pending',
		code: 'w',
		name: 'connecting',
		computerId: 'local',
		path: '',
		tabs: [tab],
		activeTabId: tab.id
	};
}

export class LatticeStore {
	workspaces = $state<WorkspaceItem[]>([blankWorkspace()]);
	activeWorkspaceId = $state('pending');
	computers = $state<Computer[]>([
		{ id: 'local', label: 'This computer', tunnelId: 'loopback', isLocal: true, mode: 'local' }
	]);
	activeComputerId = $state('local');
	sidebarOpen = $state(typeof window === 'undefined' ? true : window.innerWidth > 768);
	sidebarWidth = $state(
		typeof window === 'undefined'
			? 240
			: Math.max(180, Math.min(480, Number(window.localStorage.getItem('lattice:sidebarWidth')) || 240))
	);
	isMobile = $state(typeof window !== 'undefined' && window.innerWidth <= 768);
	terminalFontSize = $state(
		typeof window === 'undefined'
			? 13.5
			: Math.max(
					8,
					Math.min(
						22,
						Number(window.localStorage.getItem('lattice:terminalFontSize')) ||
							(window.innerWidth <= 768 ? 11.5 : 13.5)
					)
				)
	);
	zoomPercent = $derived(Math.round((this.terminalFontSize / 13.5) * 100));
	theme = $state<'dark' | 'light'>(
		typeof document !== 'undefined' && document.documentElement.dataset.theme === 'light'
			? 'light'
			: 'dark'
	);
	draggingItem = $state<{
		kind: 'pane' | 'tab';
		workspaceId: string;
		tabId: string;
		paneId?: string;
		target: string;
	} | null>(null);
	paletteOpen = $state(false);
	addComputerOpen = $state(false);
	managingComputerId = $state<string | null>(null);
	devicesModalOpen = $state(false);
	authState = $state<AuthMeState | null>(null);
	pairingRequired = $state(false);
	enrolledDevices = $state<EnrolledDevice[]>([]);
	pairingCode = $state<PairingCodeState | null>(null);
	selfPresence = $state<{
		sessionId: string;
		name: string;
		color: string;
		deviceId: string | null;
		deviceLabel: string;
		deviceKind: 'phone' | 'computer';
	} | null>(null);
	viewers = $state<PresenceViewer[]>([]);
	paneDags = $state<Record<string, TaskDag>>({});
	dagTemplates = $state<DagTemplateSummary[]>([]);
	watches = $state<WatchRecord[]>([]);
	watchKills = $state<WatchKillRecord[]>([]);
	watchesGlobalEnabled = $state(true);
	watchModalOpen = $state(false);
	watchModalTargetSeatId = $state<string | null>(null);
	contextMenu = $state<ContextMenuState | null>(null);
	promptDialog = $state<PromptDialogState | null>(null);
	toast = $state<ToastItem | null>(null);
	agentNotifications = $state<AgentNotification[]>([]);
	mountedTabKeys = $state<string[]>([]);
	presenceState = $state<WsConnState>('idle');
	presenceLostAt = $state<number | null>(null);
	presenceRetryAt = $state<number | null>(null);
	presenceError = $state<string | null>(null);
	activeComputerError = $state<string | null>(null);
	preferred: HarnessPreset = HARNESS_PRESETS[0];

	private static readonly MAX_MOUNTED_TABS = 12;
	private mountedTabLastUsed = new Map<string, number>();
	private workspaceHistory: string[] = [];
	private notifTracker = createNotificationTracker();
	private prewarmScheduled = false;
	private lastSessionRev = -1;
	private sessionRevWaiters = new Set<() => void>();
	private refreshSeq = 0;
	private presenceClient: ResilientWebSocket | null = null;
	private presencePublishQueued = false;
	private lastPublishedPresenceKey = '';
	private restoredSessionSelection = false;
	private refreshInterval: ReturnType<typeof setInterval> | null = null;

	private toastTimer: ReturnType<typeof setTimeout> | null = null;
	private terminalApis = new Map<
		string,
		{
			sendRawInput: (data: string) => void;
			getVisibleText: () => string;
			focus: () => void;
			retryNow?: () => void;
		}
	>();
	private seq = 0;
	private refreshing = false;

	activeWorkspace = $derived(
		this.workspaces.find((w) => w.id === this.activeWorkspaceId) ?? this.workspaces[0]
	);
	activeTab = $derived.by(() => {
		const ws = this.activeWorkspace;
		return ws.tabs.find((t) => t.id === ws.activeTabId) ?? ws.tabs[0];
	});
	activePane = $derived.by(() => {
		const tab = this.activeTab;
		return tab.panes.find((p) => p.id === tab.activePaneId) ?? tab.panes[0];
	});
	activeComputer = $derived(
		this.computers.find((c) => c.id === this.activeComputerId) ?? this.computers[0]
	);
	activeTargetCode = $derived(
		`${this.activeWorkspace.code}:${this.activeTab.code}:${this.activePane.code}`
	);
	managingComputer = $derived(
		this.managingComputerId
			? (this.computers.find((c) => c.id === this.managingComputerId) ?? null)
			: null
	);
	agents = $derived.by(() => {
		const list: Agent[] = [];
		for (const ws of this.workspaces) {
			for (const tab of ws.tabs) {
				for (const [idx, pane] of tab.panes.entries()) {
					const customName = pane.name?.trim() || '';
					const baseLabel =
						customName ||
						(pane.harness !== 'terminal' && isDefaultProgramTitle(tab.title)
							? pane.model
							: tab.title || pane.agent);
					const label = customName
						? customName
						: tab.panes.length > 1
							? `${baseLabel} ${idx + 1}`
							: baseLabel;
					list.push({
						id: pane.id,
						name: label,
						customName: customName || undefined,
						computerId: ws.computerId,
						kind: pane.kind === 'shell' ? 'shell' : 'agent',
						harness: pane.harness,
						model: pane.model,
						state:
							pane.status === 'thinking'
								? 'working'
								: pane.status === 'blocked'
									? 'blocked'
									: pane.status === 'error'
										? 'error'
										: pane.status === 'done'
											? 'done'
											: 'idle',
						statusMessage: pane.statusMessage,
						elapsed: pane.seat ?? '',
						workspaceId: ws.id,
						tabId: tab.id,
						paneId: pane.id
					});
				}
			}
		}
		return list;
	});
	workingAgentsCount = $derived(this.agents.filter((a) => a.state === 'working').length);
	totalTokensUsed = $derived(0);

	constructor() {
		if (typeof window !== 'undefined') void this.connect();
	}

	private nextId(prefix: string): string {
		this.seq += 1;
		return `${prefix}-${Date.now()}-${this.seq}`;
	}

	apiPrefix(): string {
		const computer = this.activeComputer;
		return computer.isLocal ? '/' : `/api/machines/${computer.id}/`;
	}

	private async rpc(method: string, params: Record<string, unknown> = {}, signal?: AbortSignal) {
		const timeoutSig = AbortSignal.timeout(10_000);
		const combinedSignal = signal ? AbortSignal.any([signal, timeoutSig]) : timeoutSig;
		const res = await fetch(`${this.apiPrefix()}api/rpc`, {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ method, params }),
			signal: combinedSignal
		});
		const text = await res.text();
		let body: {
			error?: { message?: string; reason?: string; viewers?: PresenceViewer[] } | string;
			result?: unknown;
		} = {};
		try {
			body = text ? JSON.parse(text) : {};
		} catch {
			if (!res.ok) throw new Error(`Remote bridge error (HTTP ${res.status})`);
			throw new Error('Unexpected non-JSON response from bridge');
		}
		if (!res.ok || body.error) {
			const errObj = typeof body.error === 'object' && body.error ? body.error : null;
			const msg =
				typeof body.error === 'string'
					? body.error
					: errObj?.message || res.statusText || 'rpc error';
			const err = new Error(msg || `HTTP ${res.status}`) as Error & {
				reason?: string;
				viewers?: PresenceViewer[];
				status?: number;
			};
			if (errObj?.reason) err.reason = errObj.reason;
			if (Array.isArray(errObj?.viewers)) err.viewers = errObj.viewers;
			err.status = res.status;
			throw err;
		}
		return body.result;
	}

	private ensureFallbackRefreshLoop() {
		// Zero-polling push drives all live updates via /ws/presence (`session_snapshot`).
		// Only poll as a degraded-WS fallback if the presence WebSocket is offline.
		if (!this.refreshInterval) {
			this.refreshInterval = setInterval(() => {
				if (!this.presenceClient?.isOpen) {
					void this.refresh({ silent: true });
				}
			}, 30000);
		}
	}

	/**
	 * Avoid redundant HTTP `session.get` double-fetches after mutations on local host:
	 * `/ws/presence` already pushes the authoritative `session_snapshot` in ~1.6ms.
	 * Falls back cleanly to `refresh()` on remote hosts or if push does not arrive within 80ms.
	 */
	private async syncAfterMutation(prevRev: number) {
		if (!this.activeComputer.isLocal || !this.presenceClient?.isOpen) {
			await this.refresh();
			return;
		}
		if (this.lastSessionRev > prevRev) return;
		await new Promise<void>((resolve) => {
			let settled = false;
			const done = () => {
				if (settled) return;
				settled = true;
				clearTimeout(timer);
				this.sessionRevWaiters.delete(onRev);
				resolve();
			};
			const onRev = () => {
				if (this.lastSessionRev > prevRev) done();
			};
			const timer = setTimeout(done, 80);
			this.sessionRevWaiters.add(onRev);
		});
		if (this.lastSessionRev <= prevRev) {
			await this.refresh();
		}
	}

	async connect() {
		const urlPairCode = takePairCodeFromUrl();
		if (urlPairCode && urlPairCode.length === 6) {
			try {
				await this.redeemPairingCode(urlPairCode);
			} catch (err) {
				this.showToast(err instanceof Error ? err.message : 'Pairing code invalid or expired');
			}
		}

		// Single-RTT fast bootstrap (auth + stripped session + cached machines + viewers in 1 compressed call!)
		let bootstrapped = false;
		try {
			const res = await fetch('/api/bootstrap', { cache: 'no-store' });
			if (res.status === 401) {
				const body = (await res.json().catch(() => ({}))) as { auth?: AuthMeState };
				if (body.auth) {
					this.authState = body.auth;
					this.pairingRequired = Boolean(body.auth.pairing_required && !body.auth.authenticated);
				} else {
					await this.checkAuth();
				}
				if (this.pairingRequired) return;
			} else if (res.ok) {
				const boot = (await res.json()) as {
					auth?: AuthMeState;
					rev?: number;
					session?: SessionDoc;
					viewers?: PresenceViewer[];
					watches?: WatchRecord[];
					watchKills?: WatchKillRecord[];
					watchesEnabled?: boolean;
					machines?: { local?: { label?: string }; machines?: Array<Record<string, unknown>> };
				};
				if (boot.auth) {
					this.authState = boot.auth;
					this.pairingRequired = Boolean(boot.auth.pairing_required && !boot.auth.authenticated);
					if (this.pairingRequired) return;
				}
				if (boot.machines) {
					this.applyComputersPayload(boot.machines);
				}
				if (boot.session) {
					if (typeof boot.rev === 'number') this.lastSessionRev = boot.rev;
					this.applySessionDoc(boot.session);
				}
				if (Array.isArray(boot.viewers)) {
					this.viewers = boot.viewers;
				}
				if (Array.isArray(boot.watches)) {
					this.watches = boot.watches;
				}
				if (Array.isArray(boot.watchKills)) {
					this.watchKills = boot.watchKills;
				}
				if (typeof boot.watchesEnabled === 'boolean') {
					this.watchesGlobalEnabled = boot.watchesEnabled;
				}
				bootstrapped = true;
			}
		} catch {
			/* fall through to legacy multi-step connect */
		}

		if (!bootstrapped) {
			await this.checkAuth();
			if (this.pairingRequired) return;
			await this.loadComputers();
			await this.refresh();
		} else {
			// Background-refresh upstream machines silently after paint
			void this.loadComputers();
		}

		initAgentChimeAudio();
		this.connectPresence();
		this.ensureFallbackRefreshLoop();
	}

	async checkAuth(): Promise<AuthMeState | null> {
		try {
			const res = await fetch('/api/auth/me', { cache: 'no-store' });
			if (!res.ok) return null;
			const body = (await res.json()) as AuthMeState;
			this.authState = body;
			this.pairingRequired = Boolean(body.pairing_required && !body.authenticated);
			return body;
		} catch {
			return null;
		}
	}

	connectPresence() {
		if (typeof window === 'undefined' || this.pairingRequired) return;
		if (this.presenceClient) {
			this.presenceClient.wake(true);
			return;
		}
		this.presenceClient = new ResilientWebSocket({
			getUrl: () => {
				const saved = loadPresenceIdentity();
				const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
				const params = new URLSearchParams();
				if (saved.sessionId) params.set('session', saved.sessionId);
				if (saved.name) params.set('name', saved.name);
				return `${proto}//${location.host}/ws/presence${params.toString() ? `?${params.toString()}` : ''}`;
			},
			supportsPing: true,
			onStateChange: (snap) => {
				this.presenceState = snap.state;
				this.presenceLostAt = snap.lostAt;
				this.presenceRetryAt = snap.nextRetryAt;
				this.presenceError = snap.lastError;
			},
			onOpen: ({ reconnected }) => {
				this.publishPresenceView(true);
				if (reconnected) {
					// Resync computers + active workspace state after any connection outage
					void this.loadComputers();
					void this.refresh({ silent: true });
				}
			},
			onMessage: (raw) => {
				try {
					const msg = JSON.parse(raw);
					if (msg.type === 'hello' && msg.self) {
						this.selfPresence = msg.self;
						savePresenceIdentity(msg.self.sessionId, msg.self.name);
						if (Array.isArray(msg.viewers)) {
							this.viewers = msg.viewers;
						}
						if (msg.statuses && typeof msg.statuses === 'object') {
							this.applyServerAgentStatuses(msg.statuses, true);
						}
						if (msg.machines && typeof msg.machines === 'object') {
							this.applyServerMachineStates(msg.machines);
						}
						if (msg.paneDags && typeof msg.paneDags === 'object') {
							this.paneDags = msg.paneDags;
						}
						if (msg.watches && typeof msg.watches === 'object') {
							if (Array.isArray(msg.watches.watches)) this.watches = msg.watches.watches;
							if (Array.isArray(msg.watches.kills)) this.watchKills = msg.watches.kills;
							if (typeof msg.watches.global_enabled === 'boolean') {
								this.watchesGlobalEnabled = msg.watches.global_enabled;
							}
						}
						this.publishPresenceView(true);
					} else if (msg.type === 'watches_update') {
						if (Array.isArray(msg.watches)) this.watches = msg.watches;
						if (Array.isArray(msg.kills)) this.watchKills = msg.kills;
						if (typeof msg.global_enabled === 'boolean') {
							this.watchesGlobalEnabled = msg.global_enabled;
						}
					} else if (msg.type === 'presence' && Array.isArray(msg.viewers)) {
						this.viewers = msg.viewers;
					} else if (msg.type === 'pane_dag_update' && msg.seat_id) {
						if (msg.dag) {
							this.paneDags = { ...this.paneDags, [msg.seat_id]: msg.dag };
						} else {
							const next = { ...this.paneDags };
							delete next[msg.seat_id];
							this.paneDags = next;
						}
					} else if (msg.type === 'agent_statuses' && msg.statuses && typeof msg.statuses === 'object') {
						this.applyServerAgentStatuses(msg.statuses, false);
					} else if (msg.type === 'agent_notification' && msg.notification) {
						this.receivePushedNotification(msg.notification);
					} else if (msg.type === 'machine_states' && msg.machines && typeof msg.machines === 'object') {
						this.applyServerMachineStates(msg.machines);
					} else if (msg.type === 'session_snapshot' && msg.doc && Array.isArray(msg.doc.workspaces)) {
						const rev = typeof msg.rev === 'number' ? msg.rev : -1;
						if (rev >= 0 && rev <= this.lastSessionRev) return;
						if (rev >= 0) this.lastSessionRev = rev;
						if (this.activeComputer.isLocal) {
							this.activeComputerError = null;
							this.applySessionDoc(msg.doc, msg.focus || null);
						}
						for (const fn of Array.from(this.sessionRevWaiters)) fn();
					}
				} catch {
					/* ignore malformed presence frame */
				}
			},
			onClose: ({ code }) => {
				if (code === 1008) {
					this.presenceClient?.dispose();
					this.presenceClient = null;
					void this.checkAuth();
					this.showToast('This device was revoked');
				}
			}
		});
		this.presenceClient.connect();
	}

	async fetchDagTemplates() {
		try {
			const res = await this.rpc('dag.templates', {});
			if (Array.isArray(res?.templates)) {
				this.dagTemplates = res.templates;
			}
		} catch {
			/* ignore */
		}
	}

	async loadDagTemplate(seatId: string, templateId: string) {
		await this.rpc('dag.load', { target: seatId, template: templateId });
	}

	async clearPaneDag(seatId: string) {
		await this.rpc('dag.rm', { target: seatId });
	}

	async resetPaneDag(seatId: string, empty = false) {
		await this.rpc('dag.reset', { target: seatId, empty });
	}

	async dagNodeAction(
		seatId: string,
		action: 'start' | 'done' | 'fail' | 'skip' | 'note',
		nodeId: string,
		text?: string
	) {
		const params: Record<string, unknown> = { target: seatId, node: nodeId };
		if (text !== undefined) {
			if (action === 'note') params.note = text;
			else params.result = text;
		}
		await this.rpc(`dag.${action}`, params);
	}

	async dagReworkNode(seatId: string, nodeId: string, reason: string, rerunDownstream = true) {
		await this.rpc('dag.rework', {
			target: seatId,
			node: nodeId,
			reason: reason || 'rework requested',
			rerun: rerunDownstream ? ['auto'] : []
		});
	}

	async dagAddNode(seatId: string, id: string, title: string, deps: string[] = []) {
		await this.rpc('dag.add', {
			target: seatId,
			id,
			title: title || id,
			deps
		});
	}

	async refreshPaneDag(seatId: string) {
		try {
			const res = await this.rpc('dag.status', { target: seatId });
			if (res?.dag) {
				this.paneDags = { ...this.paneDags, [seatId]: res.dag };
			}
		} catch {
			/* ignore */
		}
	}

	applyServerMachineStates(
		states: Record<
			string,
			{
				status?: 'connected' | 'reconnecting' | 'degraded' | 'offline';
				tunnel_open?: boolean;
				daemon_ok?: boolean;
				latency_ms?: number | null;
				last_error?: string | null;
				retry_in_ms?: number | null;
				last_seen_at?: number | null;
			}
		>
	) {
		const now = Date.now();
		let recoveredActiveRemote = false;
		for (const comp of this.computers) {
			const st = states[comp.id];
			if (!st) continue;
			const prevStatus = comp.status;
			if (st.status) comp.status = st.status;
			if (typeof st.tunnel_open === 'boolean') comp.tunnelOpen = st.tunnel_open;
			if (typeof st.daemon_ok === 'boolean') comp.daemonOk = st.daemon_ok;
			comp.latencyMs = st.latency_ms ?? null;
			comp.lastError = st.last_error ?? null;
			comp.retryInMs = st.retry_in_ms ?? null;
			comp.retryDeadlineAt = st.retry_in_ms != null ? now + st.retry_in_ms : null;
			if (st.last_seen_at) comp.lastSeenAt = st.last_seen_at;
			if (
				comp.id === this.activeComputerId &&
				!comp.isLocal &&
				prevStatus &&
				prevStatus !== 'connected' &&
				st.status === 'connected'
			) {
				recoveredActiveRemote = true;
			}
		}
		if (recoveredActiveRemote) {
			this.activeComputerError = null;
			void this.refresh({ silent: true });
			for (const api of this.terminalApis.values()) {
				api.retryNow?.();
			}
		}
	}

	async reconnectMachine(computerId: string) {
		try {
			const res = await fetch(`/api/machines/${encodeURIComponent(computerId)}/reconnect`, {
				method: 'POST',
				signal: AbortSignal.timeout(12_000)
			});
			const body = await res.json().catch(() => ({}));
			if (res.ok && body && body.id) {
				this.applyServerMachineStates({ [body.id]: body });
			}
			if (computerId === this.activeComputerId) {
				this.activeComputerError = null;
				await this.refresh({ silent: true });
				for (const api of this.terminalApis.values()) {
					api.retryNow?.();
				}
			}
		} catch {
			/* ignore */
		}
	}

	async retryActiveConnection() {
		this.presenceClient?.retryNow();
		for (const api of this.terminalApis.values()) {
			api.retryNow?.();
		}
		await this.reconnectMachine(this.activeComputerId);
	}

	publishPresenceView(force = false) {
		if (!this.presenceClient?.isOpen) return;
		const workspace = this.activeWorkspace;
		const tab = this.activeTab;
		const pane = this.activePane;
		if (!workspace || workspace.id === 'pending') return;
		const active = typeof document === 'undefined' ? true : document.visibilityState === 'visible';
		const key = `${workspace.id}|${tab.id}|${pane.id}|${active ? 1 : 0}`;
		if (!force && key === this.lastPublishedPresenceKey) return;
		this.lastPublishedPresenceKey = key;
		saveSelection(workspace.id, tab.id, pane.id);
		this.presenceClient.sendJson({
			type: 'view',
			workspaceId: workspace.id,
			tabId: tab.id,
			paneId: pane.id,
			target: `${workspace.code}:${tab.code}:${pane.code}`,
			active
		});
	}

	private schedulePresencePublish() {
		if (this.presencePublishQueued) return;
		this.presencePublishQueued = true;
		// Defer presence broadcast + sessionStorage write until AFTER the switched tab paints
		// so loopback `presence` echo never triggers a sidebar re-render during the click frame.
		const run = () => {
			this.presencePublishQueued = false;
			this.publishPresenceView(false);
		};
		if (typeof requestAnimationFrame === 'function') {
			requestAnimationFrame(() => setTimeout(run, 0));
		} else {
			queueMicrotask(run);
		}
	}

	renameSelfSession(name: string) {
		const clean = name.trim().slice(0, 40);
		if (!clean) return;
		if (this.selfPresence) {
			savePresenceIdentity(this.selfPresence.sessionId, clean);
		}
		if (this.presenceClient?.isOpen) {
			this.presenceClient.sendJson({ type: 'rename', name: clean });
		}
	}

	private isOtherBlockingViewer(v: PresenceViewer): boolean {
		const myId = this.selfPresence?.sessionId;
		// Before presence hello identifies self, never mistake our own session for another user
		if (!myId) return false;
		if (v.sessionId === myId) return false;
		// Ignore hidden/backgrounded browser tabs (only actively viewing users block normal close)
		if (v.active === false) return false;
		// Multiple tabs on the same enrolled device belong to the same user
		const myDeviceId = this.selfPresence?.deviceId;
		if (myDeviceId && myDeviceId !== 'local-host' && v.deviceId && v.deviceId === myDeviceId) return false;
		return true;
	}

	otherViewersOnWorkspace(workspaceId: string): PresenceViewer[] {
		return this.viewers.filter(
			(v) => v.workspaceId === workspaceId && this.isOtherBlockingViewer(v)
		);
	}

	otherViewersOnTab(workspaceId: string, tabId: string): PresenceViewer[] {
		return this.viewers.filter(
			(v) => v.workspaceId === workspaceId && v.tabId === tabId && this.isOtherBlockingViewer(v)
		);
	}

	otherViewersOnPane(workspaceId: string, tabId: string, paneId: string): PresenceViewer[] {
		return this.viewers.filter(
			(v) =>
				this.isOtherBlockingViewer(v) &&
				(v.paneId === paneId || (v.workspaceId === workspaceId && v.tabId === tabId))
		);
	}

	promptForceClose(opts: {
		kind: 'workspace' | 'tab' | 'pane';
		label: string;
		viewers: { name: string }[];
		onForce: () => Promise<void>;
	}) {
		const names =
			opts.viewers.length > 0 ? opts.viewers.map((v) => v.name).join(', ') : 'another viewer';
		this.openPromptDialog({
			mode: 'confirm',
			danger: true,
			title: `Force close ${opts.kind}?`,
			label: `Force close ${opts.label}`,
			value: 'confirm',
			description: `${names} ${opts.viewers.length === 1 ? 'is' : 'are'} currently viewing "${opts.label}". Normal close is blocked until they leave. Only force close if their session is stuck.`,
			confirmLabel: 'Force close',
			onConfirm: async () => {
				await opts.onForce();
			}
		});
	}

	viewersForTab(workspaceId: string, tabId: string, includeSelf = true): PresenceViewer[] {
		const myId = this.selfPresence?.sessionId;
		return this.viewers.filter(
			(v) =>
				v.workspaceId === workspaceId &&
				v.tabId === tabId &&
				(includeSelf || v.sessionId !== myId)
		);
	}

	viewersForPane(paneId: string, includeSelf = false): PresenceViewer[] {
		const myId = this.selfPresence?.sessionId;
		return this.viewers.filter(
			(v) => v.paneId === paneId && (includeSelf || v.sessionId !== myId)
		);
	}

	jumpToViewer(viewer: PresenceViewer) {
		if (!viewer.workspaceId) return;
		if (viewer.tabId && viewer.paneId) {
			this.focusPane(viewer.workspaceId, viewer.tabId, viewer.paneId);
		} else if (viewer.tabId) {
			this.selectTab(viewer.workspaceId, viewer.tabId);
		} else {
			this.selectWorkspace(viewer.workspaceId);
		}
		this.devicesModalOpen = false;
		this.showToast(`Jumped to ${viewer.name}`);
	}

	private findPaneLocation(seatId: string): { ws: WorkspaceItem; tab: Tab; pane: Pane } | null {
		for (const ws of this.workspaces) {
			for (const tab of ws.tabs) {
				for (const pane of tab.panes) {
					if (pane.id === seatId) return { ws, tab, pane };
				}
			}
		}
		return null;
	}

	private handleNotificationTransition(
		seatId: string,
		nextState: 'idle' | 'working' | 'blocked' | 'done' | 'error',
		opts: { message?: string; kind?: string; isInitialSeed?: boolean } = {}
	) {
		if (opts.isInitialSeed) {
			this.notifTracker.seed(seatId, nextState);
			return;
		}
		const loc = this.findPaneLocation(seatId);
		if (!loc) return;
		const isActivePane =
			this.activeWorkspaceId === loc.ws.id &&
			this.activeTab.id === loc.tab.id &&
			this.activePane.id === loc.pane.id;
		const res = this.notifTracker.evaluate({
			seatId,
			workspaceId: loc.ws.id,
			workspaceName: loc.ws.name,
			tabId: loc.tab.id,
			tabTitle: loc.pane.name || loc.tab.title,
			target: `${loc.ws.code}:${loc.tab.code}:${loc.pane.code}`,
			harness: loc.pane.harness,
			model: loc.pane.model,
			nextState,
			message: opts.message,
			kind: opts.kind,
			isActivePane,
			isShell: loc.pane.kind === 'shell'
		});
		if (res.dismissBlockedSeatId) {
			this.agentNotifications = this.agentNotifications.filter(
				(n) => !(n.seatId === res.dismissBlockedSeatId && n.kind === 'blocked')
			);
		}
		if (res.emit) {
			this.pushAgentNotification(res.emit);
		}
	}

	pushAgentNotification(notif: AgentNotification) {
		this.agentNotifications = upsertNotification(this.agentNotifications, notif);
		playAgentChime(notif.kind, `${notif.seatId}:${notif.kind}`);
	}

	receivePushedNotification(raw: Record<string, unknown>) {
		const seatId = String(raw.seat_id || raw.seatId || '');
		const loc = seatId ? this.findPaneLocation(seatId) : null;
		const kind = (['done', 'blocked', 'error', 'ended'].includes(String(raw.kind || ''))
			? String(raw.kind)
			: 'done') as AgentNotificationKind;
		const now = Date.now();
		this.pushAgentNotification({
			id: `notif-push-${now}-${Math.random().toString(36).slice(2, 6)}`,
			seatId: seatId || `custom-${now}`,
			workspaceId: String(raw.workspace_id || loc?.ws.id || ''),
			workspaceName: String(raw.workspace_name || loc?.ws.name || ''),
			tabId: String(raw.tab_id || loc?.tab.id || ''),
			tabTitle: String(raw.title || loc?.pane.name || loc?.tab.title || 'Lattice'),
			target: String(raw.target || (loc ? `${loc.ws.code}:${loc.tab.code}:${loc.pane.code}` : '')),
			harness: (raw.harness as HarnessKind) || loc?.pane.harness || 'terminal',
			model: String(raw.model || loc?.pane.model || 'Agent'),
			kind,
			headline:
				String(raw.headline || '') ||
				(kind === 'done'
					? 'Finished work'
					: kind === 'blocked'
						? 'Needs your input'
						: kind === 'error'
							? 'Attention needed'
							: 'Session ended'),
			detail: String(raw.message || raw.detail || 'Ready'),
			durationMs: typeof raw.duration_ms === 'number' ? raw.duration_ms : null,
			createdAt: now,
			holdMs: typeof raw.hold_ms === 'number' ? raw.hold_ms : DEFAULT_HOLD_MS[kind],
			revision: 1
		});
	}

	dismissAgentNotification(id: string) {
		this.agentNotifications = this.agentNotifications.filter((n) => n.id !== id);
	}

	applyServerAgentStatuses(statuses: Record<string, ServerAgentStatus>, isInitialSeed = false) {
		const entries = Object.entries(statuses);
		if (entries.length === 0) return;
		// O(N) lookup map instead of O(N^2) nested findPane per status entry
		const paneById = new Map<string, Pane>();
		for (const ws of this.workspaces) {
			for (const tab of ws.tabs) {
				for (const p of tab.panes) {
					paneById.set(p.id, p);
				}
			}
		}
		for (const [seatId, st] of entries) {
			const pane = paneById.get(seatId);
			if (!pane || !st) continue;
			const nextStatus: Pane['status'] =
				st.state === 'working'
					? 'thinking'
					: st.state === 'blocked'
						? 'blocked'
						: st.state === 'done'
							? 'done'
							: st.state === 'error'
								? 'error'
								: 'idle';
			const nextMsg =
				st.state === 'blocked'
					? st.message || st.kind || 'needs input'
					: st.state === 'error'
						? st.message || 'error'
						: st.state === 'idle'
							? undefined
							: st.message || undefined;
			if (pane.status !== nextStatus) pane.status = nextStatus;
			if (pane.statusMessage !== nextMsg) pane.statusMessage = nextMsg;
			this.handleNotificationTransition(seatId, st.state, {
				message: st.message,
				kind: st.kind,
				isInitialSeed
			});
		}
	}

	markPaneSeen(seatId: string) {
		const pane = this.findPane(seatId);
		if (pane && pane.status === 'done') {
			pane.status = 'idle';
			pane.statusMessage = undefined;
		}
		if (typeof fetch !== 'undefined' && seatId && seatId !== 'pending') {
			void fetch(`${this.apiPrefix()}api/pane/seen`, {
				method: 'POST',
				headers: { 'content-type': 'application/json' },
				body: JSON.stringify({ seat_id: seatId })
			}).catch(() => {});
		}
	}

	async openDevicesModal() {
		this.devicesModalOpen = true;
		await this.loadEnrolledDevices();
	}

	closeDevicesModal() {
		this.devicesModalOpen = false;
	}

	watchesForSeat(seatId: string): WatchRecord[] {
		return this.watches.filter(
			(w) => w.target_seat_id === seatId && (w.status === 'running' || w.status === 'paused')
		);
	}

	async openWatchModal(seatId: string | null = null) {
		this.watchModalTargetSeatId = seatId;
		this.watchModalOpen = true;
		await this.refreshWatches();
	}

	closeWatchModal() {
		this.watchModalOpen = false;
	}

	async refreshWatches() {
		try {
			const res = (await this.rpc('watch.jobs', {})) as {
				global_enabled?: boolean;
				watches?: WatchRecord[];
				kills?: WatchKillRecord[];
			};
			if (Array.isArray(res?.watches)) this.watches = res.watches;
			if (Array.isArray(res?.kills)) this.watchKills = res.kills;
			if (typeof res?.global_enabled === 'boolean') this.watchesGlobalEnabled = res.global_enabled;
		} catch {
			/* ignore */
		}
	}

	private upsertWatchLocal(w: WatchRecord | undefined) {
		if (!w?.id) return;
		const idx = this.watches.findIndex((x) => x.id === w.id);
		if (idx >= 0) {
			const next = [...this.watches];
			next[idx] = w;
			this.watches = next;
		} else {
			this.watches = [w, ...this.watches];
		}
	}

	async startWatch(params: Record<string, unknown>) {
		const res = (await this.rpc('watch.start', params)) as { watch?: WatchRecord };
		this.upsertWatchLocal(res?.watch);
		this.showToast('Timed watch started');
		return res;
	}

	async toggleWatch(id: string) {
		const res = (await this.rpc('watch.toggle', { id })) as { watch?: WatchRecord };
		this.upsertWatchLocal(res?.watch);
	}

	async stopWatch(id: string, reason = 'stopped from UI') {
		const res = (await this.rpc('watch.stop', { id, reason })) as { watch?: WatchRecord };
		this.upsertWatchLocal(res?.watch);
	}

	async removeWatch(id: string) {
		await this.rpc('watch.remove', { id });
		this.watches = this.watches.filter((w) => w.id !== id);
	}

	async triggerWatchOnce(id: string, force = false) {
		const res = (await this.rpc('watch.once', { id, force })) as { outcome?: string; watch?: WatchRecord };
		this.upsertWatchLocal(res?.watch);
		this.showToast(`Watch ${id}: ${res?.outcome || 'ticked'}`);
		return res;
	}

	async setWatchesGlobal(enabled: boolean) {
		this.watchesGlobalEnabled = enabled;
		await this.rpc('watch.global', { enabled });
		this.showToast(enabled ? 'All watch loops turned ON' : 'All watch loops turned OFF');
	}

	async fetchWatchLogs(id: string, lines = 40): Promise<WatchEventRecord[]> {
		const res = (await this.rpc('watch.logs', { id, lines })) as { events?: WatchEventRecord[] };
		return Array.isArray(res?.events) ? res.events : [];
	}

	async loadEnrolledDevices() {
		try {
			const res = await fetch('/api/devices', { cache: 'no-store' });
			if (!res.ok) return;
			const body = await res.json();
			this.enrolledDevices = Array.isArray(body.devices) ? body.devices : [];
			this.pairingCode = body.pairing?.active ? body.pairing : null;
		} catch {
			/* ignore */
		}
	}

	async startDevicePairing(): Promise<PairingCodeState> {
		const res = await fetch('/api/devices/pair/start', { method: 'POST' });
		const body = await res.json().catch(() => ({}));
		if (!res.ok) throw new Error(body.error || res.statusText);
		this.pairingCode = { active: true, ...body };
		return this.pairingCode;
	}

	async cancelDevicePairing() {
		await fetch('/api/devices/pair/cancel', {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ id: this.pairingCode?.id })
		});
		this.pairingCode = null;
	}

	async redeemPairingCode(code: string, label?: string) {
		const res = await fetch('/api/devices/pair', {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ code, label })
		});
		const body = await res.json().catch(() => ({}));
		if (!res.ok) throw new Error(body.error || res.statusText);
		this.pairingRequired = false;
		// Confirm cookie immediately via /api/auth/me (Ovis unconfirmed first-pair confirmation)
		await this.checkAuth();
		this.showToast(`Enrolled ${body.device?.label || 'device'}`);
		// Reconnect presence with enrolled device color & load workspaces
		if (this.presenceClient) {
			this.presenceClient.dispose();
			this.presenceClient = null;
		}
		await this.loadComputers();
		await this.refresh();
		initAgentChimeAudio();
		this.connectPresence();
		this.ensureFallbackRefreshLoop();
		return body.device as EnrolledDevice;
	}

	async renameEnrolledDevice(id: string, label: string) {
		const res = await fetch(`/api/devices/${encodeURIComponent(id)}`, {
			method: 'PATCH',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ label })
		});
		const body = await res.json().catch(() => ({}));
		if (!res.ok) throw new Error(body.error || res.statusText);
		await this.loadEnrolledDevices();
		this.showToast('Renamed device');
	}

	async revokeEnrolledDevice(id: string) {
		const res = await fetch(`/api/devices/${encodeURIComponent(id)}`, {
			method: 'DELETE'
		});
		const body = await res.json().catch(() => ({}));
		if (!res.ok) throw new Error(body.error || res.statusText);
		await this.loadEnrolledDevices();
		this.showToast('Revoked device');
	}

	private applyComputersPayload(body: {
		local?: {
			label?: string;
			status?: 'connected' | 'reconnecting' | 'degraded' | 'offline';
			daemon_ok?: boolean;
			latency_ms?: number | null;
			last_error?: string | null;
			last_seen_at?: number | null;
		};
		machines?: Array<Record<string, unknown>>;
	}) {
		const now = Date.now();
		const remote: Computer[] = ((body.machines || []) as Array<{
			id: string;
			label: string;
			mode: string;
			ssh?: string;
			endpoint?: string;
			tunnel_open?: boolean;
			status?: 'connected' | 'reconnecting' | 'degraded' | 'offline';
			daemon_ok?: boolean;
			latency_ms?: number | null;
			last_error?: string | null;
			retry_in_ms?: number | null;
			last_seen_at?: number | null;
		}>).map((machine) => ({
			id: machine.id,
			label: machine.label,
			tunnelId: machine.mode === 'ssh' ? machine.ssh || 'ssh' : machine.endpoint || 'opentunnel',
			isLocal: false,
			mode: machine.mode === 'ssh' ? 'ssh' : 'opentunnel',
			tunnelOpen: machine.tunnel_open,
			status: machine.status ?? (machine.tunnel_open ? 'connected' : 'offline'),
			daemonOk: machine.daemon_ok,
			latencyMs: machine.latency_ms ?? null,
			lastError: machine.last_error ?? null,
			retryInMs: machine.retry_in_ms ?? null,
			retryDeadlineAt: machine.retry_in_ms != null ? now + machine.retry_in_ms : null,
			lastSeenAt: machine.last_seen_at ?? null
		}));
		const host = typeof window !== 'undefined' ? window.location.host : '';
		const isLoopback = !host || /^(127\.0\.0\.1|localhost|\[::1\])(?::\d+)?$/i.test(host);
		const isOpenTunnel = /opentunnel/i.test(host);
		const localLabel =
			typeof body.local?.label === 'string' && body.local.label.trim()
				? body.local.label.trim()
				: 'This computer';
		this.computers = [
			{
				id: 'local',
				label: localLabel,
				tunnelId: isLoopback ? '127.0.0.1:7327' : host,
				isLocal: true,
				mode: isOpenTunnel ? 'opentunnel' : 'local',
				tunnelOpen: true,
				status: body.local?.status ?? 'connected',
				daemonOk: body.local?.daemon_ok ?? true,
				latencyMs: body.local?.latency_ms ?? null,
				lastError: body.local?.last_error ?? null,
				lastSeenAt: body.local?.last_seen_at ?? null
			},
			...remote
		];
		if (!this.computers.some((c) => c.id === this.activeComputerId)) {
			this.activeComputerId = 'local';
		}
	}

	async loadComputers() {
		try {
			const res = await fetch('/api/machines');
			const body = await res.json();
			this.applyComputersPayload(body);
		} catch (err) {
			this.showToast(err instanceof Error ? err.message : 'computers unavailable');
		}
	}

	computerHoverLabel(comp: Computer): string {
		if (comp.mode === 'opentunnel') return 'via opentunnel';
		if (comp.mode === 'ssh') return 'via ssh';
		if (comp.isLocal && typeof window !== 'undefined') {
			const host = window.location.host;
			if (/opentunnel/i.test(host)) return 'via opentunnel';
			if (host && !/^(127\.0\.0\.1|localhost|\[::1\])(?::\d+)?$/i.test(host)) {
				return 'via opentunnel';
			}
		}
		return 'direct host';
	}

	computerTooltip(comp: Computer): string {
		const via = this.computerHoverLabel(comp);
		return comp.tunnelId ? `${via} · ${comp.tunnelId}` : via;
	}

	openContextMenu(menu: ContextMenuState) {
		this.contextMenu = menu;
	}

	closeContextMenu() {
		this.contextMenu = null;
	}

	openPromptDialog(dialog: PromptDialogState) {
		this.contextMenu = null;
		this.promptDialog = dialog;
	}

	closePromptDialog() {
		this.promptDialog = null;
	}

	openMachineModal(computerId: string) {
		this.contextMenu = null;
		this.managingComputerId = computerId;
	}

	closeMachineModal() {
		this.managingComputerId = null;
	}

	private refreshAbort: AbortController | null = null;

	async refresh(opts: { silent?: boolean } = {}) {
		this.refreshAbort?.abort();
		const ctrl = new AbortController();
		this.refreshAbort = ctrl;
		this.refreshing = true;
		const reqComputerId = this.activeComputerId;
		const reqSeq = ++this.refreshSeq;
		try {
			const doc = (await this.rpc('session.get', {}, ctrl.signal)) as {
				workspaces?: SessionWorkspace[];
			};
			// Discard stale responses if the user switched computers while this RPC was in flight
			if (this.activeComputerId !== reqComputerId || reqSeq !== this.refreshSeq) return;
			this.activeComputerError = null;
			this.applySessionDoc(doc, null);
		} catch (err) {
			if (ctrl.signal.aborted || this.activeComputerId !== reqComputerId || reqSeq !== this.refreshSeq) {
				return;
			}
			const msg = err instanceof Error ? err.message : 'daemon unavailable';
			this.activeComputerError = msg;
			if (!opts.silent) this.showToast(msg);
		} finally {
			if (reqSeq === this.refreshSeq) {
				this.refreshing = false;
				if (this.refreshAbort === ctrl) this.refreshAbort = null;
			}
		}
	}

	private applySessionDoc(
		doc: SessionDoc | null | undefined,
		explicitFocus: { workspaceId?: string; tabId?: string; paneId?: string } | null
	) {
		const incoming: SessionWorkspace[] = doc?.workspaces || [];
		if (incoming.length === 0) return;
		if (typeof doc?.ui?.sidebar_width === 'number' && Number.isFinite(doc.ui.sidebar_width)) {
			const serverW = Math.round(Math.max(180, Math.min(480, doc.ui.sidebar_width)));
			if (serverW !== this.sidebarWidth) {
				this.sidebarWidth = serverW;
			}
		}
		const prevActiveIdx = this.workspaces.findIndex((ws) => ws.id === this.activeWorkspaceId);
		const prevById = new Map(this.workspaces.map((ws) => [ws.id, ws]));
		const nextWorkspaces = incoming.map((ws) => this.reconcileWorkspace(ws, prevById.get(ws.id)));
		const sameWsOrder =
			nextWorkspaces.length === this.workspaces.length &&
			nextWorkspaces.every((w, i) => w === this.workspaces[i]);
		if (!sameWsOrder) {
			this.workspaces = nextWorkspaces;
		}
		if (!this.restoredSessionSelection) {
			this.restoredSessionSelection = true;
			const savedSel = loadSavedSelection();
			if (savedSel?.workspaceId && this.workspaces.some((w) => w.id === savedSel.workspaceId)) {
				this.activeWorkspaceId = savedSel.workspaceId;
				const ws = this.workspaces.find((w) => w.id === savedSel.workspaceId);
				if (ws && savedSel.tabId && ws.tabs.some((t) => t.id === savedSel.tabId)) {
					ws.activeTabId = savedSel.tabId;
					const tab = ws.tabs.find((t) => t.id === savedSel.tabId);
					if (tab && savedSel.paneId && tab.panes.some((p) => p.id === savedSel.paneId)) {
						tab.activePaneId = savedSel.paneId;
					}
				}
			}
		}
		if (!this.workspaces.some((ws) => ws.id === this.activeWorkspaceId)) {
			// Fall back to the most recently visited surviving workspace (or nearest sibling)
			// instead of blindly jumping to workspaces[0] and colliding with other users' open harness.
			let fallbackId: string | null = null;
			for (let i = this.workspaceHistory.length - 1; i >= 0; i--) {
				const cand = this.workspaceHistory[i];
				if (cand !== this.activeWorkspaceId && this.workspaces.some((ws) => ws.id === cand)) {
					fallbackId = cand;
					break;
				}
			}
			if (!fallbackId && prevActiveIdx >= 0 && this.workspaces.length > 0) {
				const neighborIdx = Math.min(prevActiveIdx, this.workspaces.length - 1);
				fallbackId = this.workspaces[neighborIdx]?.id ?? null;
			}
			this.activeWorkspaceId = fallbackId || this.workspaces[0].id;
		}
		this.recordWorkspaceVisit(this.activeWorkspaceId);
		// Never hijack this user's view on background/other-user mutations — only jump if
		// an explicit focus directive targeted THIS viewer session.
		if (explicitFocus?.workspaceId) {
			this.commitSelection(explicitFocus.workspaceId, explicitFocus.tabId, explicitFocus.paneId);
		} else {
			this.pruneMountedTabs();
			this.touchMountedTab(this.activeWorkspace.id, this.activeTab.id);
			this.schedulePrewarmOtherWorkspaces();
			this.schedulePresencePublish();
		}
	}

	/**
	 * Granular in-place structural reconciliation: preserves existing Svelte `$state` proxy
	 * identities for untouched workspaces, tabs, and panes so background `session_snapshot`
	 * broadcasts cause ZERO reactive churn on unaffected TerminalPanes.
	 */
	private reconcileWorkspace(ws: SessionWorkspace, prev: WorkspaceItem | undefined): WorkspaceItem {
		const nextName = ws.name || ws.id;
		const nextPath = ws.cwd || '';
		if (prev) {
			const prevTabsById = new Map(prev.tabs.map((t) => [t.id, t]));
			const nextTabs = (ws.tabs || []).map((t) => this.reconcileTab(t, prevTabsById.get(t.id)));
			const sameTabOrder =
				nextTabs.length === prev.tabs.length &&
				nextTabs.every((t, i) => t === prev.tabs[i]);
			if (!sameTabOrder) prev.tabs = nextTabs;
			if (prev.name !== nextName) prev.name = nextName;
			if (prev.path !== nextPath) prev.path = nextPath;
			if (prev.computerId !== this.activeComputerId) prev.computerId = this.activeComputerId;
			if (!prev.tabs.some((t) => t.id === prev.activeTabId) && prev.tabs[0]) {
				prev.activeTabId = prev.tabs[0].id;
			}
			return prev;
		}
		const tabs = (ws.tabs || []).map((tab) => this.reconcileTab(tab, undefined));
		return {
			id: ws.id,
			code: ws.id,
			name: nextName,
			computerId: this.activeComputerId,
			path: nextPath,
			tabs,
			activeTabId: tabs[0]?.id ?? ''
		};
	}

	private reconcileTab(tab: SessionTab, prevTab: Tab | undefined): Tab {
		const prevPanesById = prevTab ? new Map(prevTab.panes.map((p) => [p.id, p])) : null;
		const nextPanes = (tab.panes || []).map((pane) =>
			this.reconcilePane(pane, prevPanesById?.get(pane.seat_id))
		);
		const kind: PaneKind = nextPanes.some((pane) => pane.kind === 'agent') ? 'agent' : 'shell';
		const rawTitle = tab.name || tab.id;
		const primary = nextPanes[0];
		const dynamicTitle =
			nextPanes.length === 1 && primary && isDefaultProgramTitle(rawTitle)
				? displayLabelForProgram(primary.agent)
				: rawTitle;
		const serverLayout =
			tab.layout === 'single' || tab.layout === 'split-h' || tab.layout === 'split-v'
				? tab.layout
				: undefined;
		const nextLayout = serverLayout ?? prevTab?.layout ?? (nextPanes.length > 1 ? 'split-h' : 'single');
		const nextGrid = tab.grid_ratios
			? {
					col: tab.grid_ratios.col ?? 0.5,
					col_bottom: tab.grid_ratios.col_bottom ?? 0.5,
					row: tab.grid_ratios.row ?? 0.5
				}
			: prevTab?.gridRatios;
		const nextZoomed = tab.zoomed_pane !== undefined ? tab.zoomed_pane : prevTab?.zoomedPane ?? null;

		if (prevTab) {
			const samePaneOrder =
				nextPanes.length === prevTab.panes.length &&
				nextPanes.every((p, i) => p === prevTab.panes[i]);
			if (!samePaneOrder) prevTab.panes = nextPanes;
			if (prevTab.title !== dynamicTitle) prevTab.title = dynamicTitle;
			if (prevTab.kind !== kind) prevTab.kind = kind;
			if (prevTab.layout !== nextLayout) prevTab.layout = nextLayout;
			if (Array.isArray(tab.ratios)) {
				const sameRatios =
					Array.isArray(prevTab.ratios) &&
					prevTab.ratios.length === tab.ratios.length &&
					prevTab.ratios.every((v, i) => v === tab.ratios![i]);
				if (!sameRatios) prevTab.ratios = tab.ratios;
			}
			if (nextGrid) {
				const pg = prevTab.gridRatios;
				if (!pg || pg.col !== nextGrid.col || pg.col_bottom !== nextGrid.col_bottom || pg.row !== nextGrid.row) {
					prevTab.gridRatios = nextGrid;
				}
			}
			if (prevTab.zoomedPane !== nextZoomed) prevTab.zoomedPane = nextZoomed;
			if (!prevTab.panes.some((p) => p.id === prevTab.activePaneId) && prevTab.panes[0]) {
				prevTab.activePaneId = prevTab.panes[0].id;
			}
			return prevTab;
		}

		return {
			id: tab.id,
			code: tab.id,
			title: dynamicTitle,
			kind,
			layout: nextLayout,
			ratios: Array.isArray(tab.ratios) ? tab.ratios : undefined,
			gridRatios: nextGrid,
			zoomedPane: nextZoomed,
			panes: nextPanes,
			activePaneId: nextPanes[0]?.id ?? ''
		};
	}

	private reconcilePane(pane: SessionPane, prev: Pane | undefined): Pane {
		const program = pane.live_program || pane.program || 'sh';
		const info = harnessOf(program);
		const serverState = pane.agent_status?.state;
		const mappedStatus: Pane['status'] =
			serverState === 'working'
				? 'thinking'
				: serverState === 'blocked'
					? 'blocked'
					: serverState === 'done'
						? 'done'
						: serverState === 'error'
							? 'error'
							: 'idle';

		if (prev) {
			const nextCode = pane.id || prev.code;
			const nextCwd = pane.cwd || prev.cwd;
			const nextName = pane.name?.trim() || undefined;
			const nextStatus = serverState ? mappedStatus : prev.status;
			const nextMsg = pane.agent_status?.message || prev.statusMessage;
			if (prev.code !== nextCode) prev.code = nextCode;
			if (prev.name !== nextName) prev.name = nextName;
			if (prev.cwd !== nextCwd) prev.cwd = nextCwd;
			if (prev.agent !== program) prev.agent = program;
			if (prev.harness !== info.harness) prev.harness = info.harness;
			if (prev.model !== info.model) prev.model = info.model;
			if (prev.kind !== info.kind) prev.kind = info.kind;
			if (prev.status !== nextStatus) prev.status = nextStatus;
			if (prev.statusMessage !== nextMsg) prev.statusMessage = nextMsg;
			return prev;
		}

		return {
			id: pane.seat_id,
			code: pane.id || pane.seat_id,
			title: pane.seat_id,
			name: pane.name?.trim() || undefined,
			kind: info.kind,
			agent: program,
			harness: info.harness,
			model: info.model,
			cwd: pane.cwd || '',
			status: mappedStatus,
			statusMessage: pane.agent_status?.message || undefined,
			seat: pane.seat_id
		};
	}

	private findPane(seat: string): Pane | undefined {
		for (const ws of this.workspaces) {
			for (const tab of ws.tabs) {
				const pane = tab.panes.find((item) => item.id === seat);
				if (pane) return pane;
			}
		}
		return undefined;
	}

	touchMountedTab(workspaceId: string, tabId: string) {
		if (!workspaceId || !tabId || workspaceId === 'pending' || tabId === 'pending') return;
		const key = `${workspaceId}:${tabId}`;
		this.mountedTabLastUsed.set(key, Date.now());
		// Fast path: keep mountedTabKeys order completely stable on warm switches so Svelte
		// never rebuilds mountedTabEntries or reconciles sibling tab DOM nodes!
		if (this.mountedTabKeys.includes(key)) return;
		if (this.mountedTabKeys.length < LatticeStore.MAX_MOUNTED_TABS) {
			this.mountedTabKeys = [...this.mountedTabKeys, key];
			return;
		}
		// Evict the least-recently-used non-active key
		const activeKey = `${this.activeWorkspace.id}:${this.activeTab.id}`;
		let evictIdx = 0;
		let oldestTs = Infinity;
		for (let i = 0; i < this.mountedTabKeys.length; i++) {
			const k = this.mountedTabKeys[i];
			if (k === activeKey) continue;
			const ts = this.mountedTabLastUsed.get(k) ?? 0;
			if (ts < oldestTs) {
				oldestTs = ts;
				evictIdx = i;
			}
		}
		const next = [...this.mountedTabKeys];
		next[evictIdx] = key;
		this.mountedTabKeys = next;
	}

	private pruneMountedTabs() {
		const valid = new Set<string>();
		for (const ws of this.workspaces) {
			for (const tab of ws.tabs) {
				valid.add(`${ws.id}:${tab.id}`);
			}
		}
		const filtered = this.mountedTabKeys.filter((k) => valid.has(k));
		if (filtered.length !== this.mountedTabKeys.length) {
			this.mountedTabKeys = filtered;
		}
	}

	private schedulePrewarmOtherWorkspaces() {
		if (this.prewarmScheduled || typeof window === 'undefined') return;
		this.prewarmScheduled = true;
		// Ovis-style lean cache: pre-warm ONLY the active tab of the first other workspace
		// once initial load settles so switching workspaces is instant without flooding DOM nodes.
		const runPrewarm = () => {
			for (const ws of this.workspaces) {
				if (ws.id === 'pending' || ws.id === this.activeWorkspace.id) continue;
				const active = ws.tabs.find((t) => t.id === ws.activeTabId) ?? ws.tabs[0];
				if (active && active.id !== 'pending') {
					const key = `${ws.id}:${active.id}`;
					if (
						!this.mountedTabKeys.includes(key) &&
						this.mountedTabKeys.length < LatticeStore.MAX_MOUNTED_TABS
					) {
						this.mountedTabLastUsed.set(key, Date.now() - 1000);
						this.mountedTabKeys = [...this.mountedTabKeys, key];
					}
					break;
				}
			}
		};
		if (typeof requestIdleCallback === 'function') {
			setTimeout(() => requestIdleCallback(runPrewarm, { timeout: 1000 }), 450);
		} else {
			setTimeout(runPrewarm, 500);
		}
	}

	updatePaneOscStatus(seatId: string, osc: Osc7501Status) {
		const pane = this.findPane(seatId);
		if (!pane) return;
		const reportedProg = normalizeReportedApp(osc.app);
		if (reportedProg) {
			this.updatePaneLiveProgram(seatId, reportedProg);
		}
		if (osc.state === 'clear' || osc.state === 'idle') {
			pane.status = 'idle';
			pane.statusMessage = undefined;
			pane.statusProgress = undefined;
			this.handleNotificationTransition(seatId, 'idle', { message: osc.message });
		} else if (osc.state === 'working') {
			pane.status = 'thinking';
			pane.statusMessage = osc.message;
			pane.statusProgress = osc.progress;
			this.handleNotificationTransition(seatId, 'working', { message: osc.message });
		} else if (osc.state === 'blocked') {
			pane.status = 'blocked';
			pane.statusMessage = osc.message || osc.kind || 'needs input';
			pane.statusProgress = undefined;
			this.handleNotificationTransition(seatId, 'blocked', {
				message: osc.message,
				kind: osc.kind
			});
		} else if (osc.state === 'done') {
			pane.status = 'done';
			pane.statusMessage = osc.message;
			pane.statusProgress = 100;
			this.handleNotificationTransition(seatId, 'done', { message: osc.message });
		} else if (osc.state === 'error') {
			pane.status = 'error';
			pane.statusMessage = osc.message || 'error';
			pane.statusProgress = undefined;
			this.handleNotificationTransition(seatId, 'error', { message: osc.message });
		}
	}

	/**
	 * Immediately promote or revert a pane when a shell launches or exits a coding harness.
	 */
	updatePaneLiveProgram(seatId: string, rawProgram: string) {
		const program = String(rawProgram || 'sh').trim().toLowerCase() || 'sh';
		for (const ws of this.workspaces) {
			for (const tab of ws.tabs) {
				const pane = tab.panes.find((item) => item.id === seatId);
				if (!pane) continue;
				if (pane.agent === program) return;
				const info = harnessOf(program);
				pane.agent = program;
				pane.harness = info.harness;
				pane.model = info.model;
				pane.kind = info.kind;
				tab.kind = tab.panes.some((p) => p.kind === 'agent') ? 'agent' : 'shell';
				if (tab.panes.length === 1 && isDefaultProgramTitle(tab.title)) {
					tab.title = displayLabelForProgram(program);
				}
				return;
			}
		}
	}

	setSidebarWidth(px: number, persist = false) {
		const clamped = Math.round(Math.max(180, Math.min(480, px)));
		this.sidebarWidth = clamped;
		if (typeof window !== 'undefined') {
			try {
				window.localStorage.setItem('lattice:sidebarWidth', String(clamped));
			} catch {
				/* ignore */
			}
		}
		if (persist) {
			void this.rpc('session.ui.set', { sidebar_width: clamped }).catch(() => {});
		}
	}

	setTerminalFontSize(size: number) {
		const clamped = Math.round(Math.max(8, Math.min(22, size)) * 2) / 2;
		this.terminalFontSize = clamped;
		if (typeof window !== 'undefined') {
			try {
				window.localStorage.setItem('lattice:terminalFontSize', String(clamped));
			} catch {
				/* ignore */
			}
		}
	}

	setTheme(mode: 'dark' | 'light') {
		this.theme = mode;
		if (typeof document !== 'undefined') {
			document.documentElement.dataset.theme = mode;
			document.documentElement.classList.toggle('dark', mode === 'dark');
			const meta = document.querySelector('meta[name="theme-color"]:not([media])') as HTMLMetaElement | null;
			if (meta) meta.content = mode === 'light' ? '#FFFFFF' : '#000000';
		}
		if (typeof localStorage !== 'undefined') {
			try {
				localStorage.setItem('lattice.theme', mode);
			} catch {
				/* ignore */
			}
		}
	}

	toggleTheme() {
		this.setTheme(this.theme === 'dark' ? 'light' : 'dark');
	}

	zoomIn() {
		this.setTerminalFontSize(this.terminalFontSize + 1.5);
	}

	zoomOut() {
		this.setTerminalFontSize(this.terminalFontSize - 1.5);
	}

	resetZoom() {
		this.setTerminalFontSize(this.isMobile ? 11.5 : 13.5);
	}

	setTabLayout(workspaceId: string, tabId: string, layout: PaneLayout) {
		const ws = this.workspaces.find((w) => w.id === workspaceId);
		const tab = ws?.tabs.find((t) => t.id === tabId);
		if (!tab) return;
		tab.layout = layout;
		void this.rpc('session.tab.layout', { workspace_id: workspaceId, tab_id: tabId, layout }).catch(() => {});
	}

	saveTabSplitRatios(
		workspaceId: string,
		tabId: string,
		patch: {
			layout?: PaneLayout;
			ratios?: number[];
			gridRatios?: { col: number; col_bottom: number; row: number };
		}
	) {
		const ws = this.workspaces.find((w) => w.id === workspaceId);
		const tab = ws?.tabs.find((t) => t.id === tabId);
		if (tab) {
			if (patch.layout) tab.layout = patch.layout;
			if (patch.ratios) tab.ratios = patch.ratios;
			if (patch.gridRatios) tab.gridRatios = { ...patch.gridRatios };
		}
		void this.rpc('session.tab.layout', {
			workspace_id: workspaceId,
			tab_id: tabId,
			...(patch.layout ? { layout: patch.layout } : {}),
			...(patch.ratios ? { ratios: patch.ratios } : {}),
			...(patch.gridRatios ? { grid_ratios: patch.gridRatios } : {})
		}).catch(() => {});
	}

	syncViewportWidth(width: number) {
		const mobile = width <= 768;
		if (mobile !== this.isMobile) {
			this.isMobile = mobile;
			if (mobile) this.sidebarOpen = false;
		}
	}

	showToast(title: string) {
		if (this.toastTimer) clearTimeout(this.toastTimer);
		this.toast = { id: this.nextId('toast'), title };
		this.toastTimer = setTimeout(() => {
			this.toast = null;
		}, 2600);
	}

	dismissToast() {
		if (this.toastTimer) clearTimeout(this.toastTimer);
		this.toast = null;
	}

	private recordWorkspaceVisit(workspaceId: string) {
		if (!workspaceId || workspaceId === 'pending') return;
		if (this.workspaceHistory[this.workspaceHistory.length - 1] === workspaceId) return;
		this.workspaceHistory = this.workspaceHistory.filter((id) => id !== workspaceId);
		this.workspaceHistory.push(workspaceId);
		if (this.workspaceHistory.length > 24) this.workspaceHistory.shift();
	}

	private commitSelection(workspaceId: string, tabId?: string, paneId?: string) {
		const ws = this.workspaces.find((item) => item.id === workspaceId);
		if (!ws) return;
		const targetTab =
			(tabId ? ws.tabs.find((t) => t.id === tabId) : undefined) ??
			ws.tabs.find((t) => t.id === ws.activeTabId) ??
			ws.tabs[0];
		if (!targetTab) return;
		const targetPane =
			(paneId ? targetTab.panes.find((p) => p.id === paneId) : undefined) ??
			targetTab.panes.find((p) => p.id === targetTab.activePaneId) ??
			targetTab.panes[0];

		const prevTab = this.activeTab;
		const wsChanged = this.activeWorkspaceId !== ws.id;
		const tabChanged = ws.activeTabId !== targetTab.id;
		const paneChanged = Boolean(targetPane && targetTab.activePaneId !== targetPane.id);

		if (wsChanged || tabChanged) {
			// Switching away from a tab resets its panes' File Explorer paths back to live pane CWD on return
			if (prevTab && prevTab.id !== 'pending') {
				explorerStore.resetPanes(prevTab.panes.map((p) => p.id));
			}
		}

		if (wsChanged) {
			this.activeWorkspaceId = ws.id;
			this.recordWorkspaceVisit(ws.id);
		}
		if (tabChanged) ws.activeTabId = targetTab.id;
		if (paneChanged && targetPane) targetTab.activePaneId = targetPane.id;

		this.touchMountedTab(ws.id, targetTab.id);

		if (wsChanged || tabChanged || paneChanged) {
			this.schedulePresencePublish();
			if (targetPane?.status === 'done') {
				const seatId = targetPane.id;
				queueMicrotask(() => this.markPaneSeen(seatId));
			}
		}
	}

	selectWorkspace(workspaceId: string) {
		this.commitSelection(workspaceId);
	}

	selectTab(workspaceId: string, tabId: string) {
		this.commitSelection(workspaceId, tabId);
	}

	focusPane(workspaceId: string, tabId: string, paneId: string) {
		this.commitSelection(workspaceId, tabId, paneId);
	}

	focusAgent(agent: Agent) {
		this.commitSelection(agent.workspaceId, agent.tabId, agent.paneId);
	}

	getTargetCode(workspaceId: string, tabId?: string, paneId?: string): string {
		const ws = this.workspaces.find((item) => item.id === workspaceId);
		if (!ws) return '';
		if (!tabId) return ws.code;
		const tab = ws.tabs.find((item) => item.id === tabId);
		if (!tab) return ws.code;
		if (!paneId) return `${ws.code}:${tab.code}`;
		const pane = tab.panes.find((item) => item.id === paneId);
		return pane ? `${ws.code}:${tab.code}:${pane.code}` : `${ws.code}:${tab.code}`;
	}

	getAgentTargetCode(agent: Agent): string {
		return this.getTargetCode(agent.workspaceId, agent.tabId, agent.paneId);
	}

	setActivePaneHarness(harness: HarnessKind, model: string) {
		const preset = HARNESS_PRESETS.find((item) => item.harness === harness && item.model === model);
		if (preset) this.preferred = preset;
		const pane = this.activePane;
		pane.harness = harness;
		pane.model = model;
		this.showToast(`New sessions use ${model}`);
	}

	async createWorkspace(name: string) {
		const trimmed = name.trim();
		if (!trimmed) return;
		try {
			const prevRev = this.lastSessionRev;
			await this.rpc('session.workspace.open', { name: trimmed });
			await this.syncAfterMutation(prevRev);
			const created = this.workspaces.find((ws) => ws.name === trimmed);
			if (created) this.selectWorkspace(created.id);
			this.showToast(`Created ${trimmed}`);
		} catch (err) {
			this.showToast(err instanceof Error ? err.message : 'could not create workspace');
		}
	}

	async createTab(
		kind: PaneKind = 'agent',
		customTitle?: string,
		programOverride?: string,
		workspaceIdOverride?: string
	): Promise<void> {
		const targetWsId = workspaceIdOverride || this.activeWorkspace.id;
		const program = programOverride || (kind === 'shell' ? 'sh' : this.preferred.program);
		const preset = HARNESS_PRESETS.find((p) => p.program === program);
		const name = customTitle?.trim() || (preset ? preset.label : kind === 'shell' ? 'shell' : program);
		try {
			const prevRev = this.lastSessionRev;
			const created = (await this.rpc('session.tab.open', {
				workspace_id: targetWsId,
				name,
				program
			})) as { tab_id?: string };
			await this.syncAfterMutation(prevRev);
			if (created.tab_id) {
				this.selectTab(targetWsId, created.tab_id);
			}
			this.showToast(`Opened ${name}`);
		} catch (err) {
			this.showToast(err instanceof Error ? err.message : 'could not open tab');
		}
	}

	async renameWorkspace(workspaceId: string, name: string) {
		const trimmed = name.trim();
		if (!trimmed) return;
		const ws = this.workspaces.find((w) => w.id === workspaceId);
		const prevName = ws?.name;
		if (ws) ws.name = trimmed;
		try {
			const prevRev = this.lastSessionRev;
			await this.rpc('session.workspace.rename', { workspace_id: workspaceId, name: trimmed });
			await this.syncAfterMutation(prevRev);
			this.showToast(`Renamed workspace to ${trimmed}`);
		} catch (err) {
			if (ws && prevName !== undefined) ws.name = prevName;
			this.showToast(err instanceof Error ? err.message : 'could not rename workspace');
		}
	}

	async moveWorkspace(workspaceId: string, direction: 'up' | 'down') {
		try {
			const prevRev = this.lastSessionRev;
			await this.rpc('session.workspace.move', { workspace_id: workspaceId, direction });
			await this.syncAfterMutation(prevRev);
		} catch (err) {
			this.showToast(err instanceof Error ? err.message : 'could not move workspace');
		}
	}

	async closeWorkspace(workspaceId: string, opts: { force?: boolean } = {}) {
		if (this.workspaces.length <= 1) {
			this.showToast('Cannot close the last workspace');
			return;
		}
		const ws = this.workspaces.find((w) => w.id === workspaceId);
		const others = this.otherViewersOnWorkspace(workspaceId);
		if (!opts.force && others.length > 0) {
			this.showToast(`In use by ${others.map((v) => v.name).join(', ')} — wait or Force close`);
			this.promptForceClose({
				kind: 'workspace',
				label: ws?.name || workspaceId,
				viewers: others,
				onForce: () => this.closeWorkspace(workspaceId, { force: true })
			});
			return;
		}
		try {
			const prevRev = this.lastSessionRev;
			await this.rpc('session.workspace.close', {
				workspace_id: workspaceId,
				session_id: this.selfPresence?.sessionId || '',
				force: Boolean(opts.force)
			});
			await this.syncAfterMutation(prevRev);
			this.showToast(opts.force ? 'Force-closed workspace' : 'Closed workspace');
		} catch (err) {
			const e = err as Error & { reason?: string; viewers?: PresenceViewer[] };
			if (!opts.force && (e.reason === 'viewer_conflict' || e.status === 409)) {
				this.promptForceClose({
					kind: 'workspace',
					label: ws?.name || workspaceId,
					viewers: e.viewers || others,
					onForce: () => this.closeWorkspace(workspaceId, { force: true })
				});
			}
			this.showToast(e instanceof Error ? e.message : 'could not close workspace');
		}
	}

	async renameTab(workspaceId: string, tabId: string, name: string) {
		const trimmed = name.trim();
		if (!trimmed) return;
		const ws = this.workspaces.find((w) => w.id === workspaceId);
		const tab = ws?.tabs.find((t) => t.id === tabId);
		const prevTitle = tab?.title;
		if (tab) tab.title = trimmed;
		try {
			const prevRev = this.lastSessionRev;
			await this.rpc('session.tab.rename', {
				workspace_id: workspaceId,
				tab_id: tabId,
				name: trimmed
			});
			await this.syncAfterMutation(prevRev);
			this.showToast(`Renamed to ${trimmed}`);
		} catch (err) {
			if (tab && prevTitle !== undefined) tab.title = prevTitle;
			this.showToast(err instanceof Error ? err.message : 'could not rename tab');
		}
	}

	async moveTab(
		workspaceId: string,
		tabId: string,
		opts: { direction?: 'left' | 'right'; targetWorkspaceId?: string }
	) {
		try {
			const prevRev = this.lastSessionRev;
			const params: Record<string, string> = { workspace_id: workspaceId, tab_id: tabId };
			if (opts.direction) params.direction = opts.direction;
			if (opts.targetWorkspaceId) params.target_workspace_id = opts.targetWorkspaceId;
			await this.rpc('session.tab.move', params);
			await this.syncAfterMutation(prevRev);
			if (opts.targetWorkspaceId) {
				this.selectTab(opts.targetWorkspaceId, tabId);
				const dst = this.workspaces.find((w) => w.id === opts.targetWorkspaceId);
				this.showToast(`Moved tab to ${dst?.name ?? opts.targetWorkspaceId}`);
			}
		} catch (err) {
			this.showToast(err instanceof Error ? err.message : 'could not move tab');
		}
	}

	async closeTab(workspaceId?: string, tabId?: string, opts: { force?: boolean } = {}) {
		const wsId = workspaceId ?? this.activeWorkspace.id;
		const tId = tabId ?? this.activeTab.id;
		const ws = this.workspaces.find((w) => w.id === wsId);
		const tab = ws?.tabs.find((t) => t.id === tId);
		const others = this.otherViewersOnTab(wsId, tId);
		if (!opts.force && others.length > 0) {
			this.showToast(`In use by ${others.map((v) => v.name).join(', ')} — wait or Force close`);
			this.promptForceClose({
				kind: 'tab',
				label: tab?.title || tId,
				viewers: others,
				onForce: () => this.closeTab(wsId, tId, { force: true })
			});
			return;
		}
		try {
			const prevRev = this.lastSessionRev;
			await this.rpc('session.tab.close', {
				workspace_id: wsId,
				tab_id: tId,
				session_id: this.selfPresence?.sessionId || '',
				force: Boolean(opts.force)
			});
			await this.syncAfterMutation(prevRev);
			this.showToast(opts.force ? 'Force-closed tab' : 'Closed tab');
		} catch (err) {
			const e = err as Error & { reason?: string; viewers?: PresenceViewer[] };
			if (!opts.force && (e.reason === 'viewer_conflict' || e.status === 409)) {
				this.promptForceClose({
					kind: 'tab',
					label: tab?.title || tId,
					viewers: e.viewers || others,
					onForce: () => this.closeTab(wsId, tId, { force: true })
				});
			}
			this.showToast(e instanceof Error ? e.message : 'could not close tab');
		}
	}

	async addPane(layout: PaneLayout = 'split-h', kind?: PaneKind, programOverride?: string) {
		const tab = this.activeTab;
		if (tab.panes.length >= 4) {
			this.showToast('Max 4 panes per tab');
			return;
		}
		const paneKind = kind ?? 'shell';
		const program = programOverride || (paneKind === 'shell' ? 'sh' : this.preferred.program);
		try {
			const prevRev = this.lastSessionRev;
			const created = (await this.rpc('session.pane.open', {
				workspace_id: this.activeWorkspace.id,
				tab_id: tab.id,
				program
			})) as { seat_id?: string };
			tab.layout = layout === 'single' ? 'split-h' : layout;
			await this.syncAfterMutation(prevRev);
			if (created.seat_id) this.focusPane(this.activeWorkspace.id, tab.id, created.seat_id);
		} catch (err) {
			this.showToast(err instanceof Error ? err.message : 'could not open pane');
		}
	}

	async renamePane(target: string, name: string) {
		const trimmed = name.trim();
		// Optimistic 0ms update across sidebar, pane header, and agents list
		let matchedPane: Pane | null = null;
		let prevName: string | undefined;
		for (const ws of this.workspaces) {
			for (const tab of ws.tabs) {
				for (const pn of tab.panes) {
					if (pn.id === target || `${ws.code}:${tab.code}:${pn.code}` === target) {
						matchedPane = pn;
						prevName = pn.name;
						pn.name = trimmed || undefined;
					}
				}
			}
		}
		try {
			const prevRev = this.lastSessionRev;
			await this.rpc('session.pane.rename', {
				target,
				name: trimmed,
				clear: trimmed.length === 0
			});
			await this.syncAfterMutation(prevRev);
			this.showToast(trimmed ? `Named pane "${trimmed}"` : 'Reset pane to auto harness name');
		} catch (err) {
			if (matchedPane) matchedPane.name = prevName;
			this.showToast(err instanceof Error ? err.message : 'could not rename pane');
		}
	}

	async movePane(
		target: string,
		opts: { direction?: 'left' | 'right'; targetWorkspaceId?: string; index?: number }
	) {
		try {
			const prevRev = this.lastSessionRev;
			const params: Record<string, string> = { target };
			if (opts.direction) params.direction = opts.direction;
			if (opts.targetWorkspaceId) params.target_workspace_id = opts.targetWorkspaceId;
			if (typeof opts.index === 'number' && Number.isInteger(opts.index)) {
				params.index = String(opts.index);
			}
			await this.rpc('session.pane.move', params);
			await this.syncAfterMutation(prevRev);
			if (opts.targetWorkspaceId) {
				const dst = this.workspaces.find((w) => w.id === opts.targetWorkspaceId);
				this.showToast(`Moved pane to ${dst?.name ?? opts.targetWorkspaceId}`);
			}
		} catch (err) {
			this.showToast(err instanceof Error ? err.message : 'could not move pane');
		}
	}

	async closePane(paneId?: string, opts: { force?: boolean } = {}) {
		const target = paneId ?? this.activePane.id;
		const loc =
			this.findPaneLocation(target) ||
			(() => {
				for (const ws of this.workspaces) {
					for (const tab of ws.tabs) {
						for (const p of tab.panes) {
							if (`${ws.code}:${tab.code}:${p.code}` === target) return { ws, tab, pane: p };
						}
					}
				}
				return null;
			})();
		const others = loc
			? this.otherViewersOnPane(loc.ws.id, loc.tab.id, loc.pane.id)
			: this.viewers.filter((v) => v.paneId === target && this.isOtherBlockingViewer(v));
		const label = loc ? loc.tab.title : target;
		if (!opts.force && others.length > 0) {
			this.showToast(`In use by ${others.map((v) => v.name).join(', ')} — wait or Force close`);
			this.promptForceClose({
				kind: loc && loc.tab.panes.length <= 1 ? 'tab' : 'pane',
				label,
				viewers: others,
				onForce: () => this.closePane(target, { force: true })
			});
			return;
		}
		try {
			const prevRev = this.lastSessionRev;
			await this.rpc('session.pane.close', {
				target,
				session_id: this.selfPresence?.sessionId || '',
				force: Boolean(opts.force)
			});
			await this.syncAfterMutation(prevRev);
			this.showToast(opts.force ? 'Force-closed pane' : 'Closed pane');
		} catch (err) {
			const e = err as Error & { reason?: string; viewers?: PresenceViewer[] };
			if (!opts.force && (e.reason === 'viewer_conflict' || e.status === 409)) {
				this.promptForceClose({
					kind: loc && loc.tab.panes.length <= 1 ? 'tab' : 'pane',
					label,
					viewers: e.viewers || others,
					onForce: () => this.closePane(target, { force: true })
				});
			}
			this.showToast(e instanceof Error ? e.message : 'could not close pane');
		}
	}

	clearPane(paneId?: string) {
		const pane = paneId ? this.activeTab.panes.find((item) => item.id === paneId) : this.activePane;
		if (!pane) return;
		this.sendPaneRawInput(pane.id, '\x0c');
		this.showToast('Cleared terminal');
	}

	async copyScreen(paneId?: string, overrideText?: string) {
		const pane = paneId ? this.activeTab.panes.find((item) => item.id === paneId) : this.activePane;
		if (!pane) return;
		const text = overrideText || this.terminalApis.get(pane.id)?.getVisibleText() || '';
		try {
			await navigator.clipboard.writeText(text);
			this.showToast(`Copied ${pane.code}`);
		} catch {
			this.showToast('Copy unavailable');
		}
	}

	selectComputer(computerId: string) {
		if (!this.computers.some((computer) => computer.id === computerId)) return;
		this.refreshAbort?.abort();
		explorerStore.clearAll();
		this.activeComputerId = computerId;
		this.activeComputerError = null;
		this.mountedTabKeys = [];
		this.prewarmScheduled = false;
		this.workspaces = [blankWorkspace()];
		this.activeWorkspaceId = 'pending';
		void this.refresh({ silent: true });
		this.showToast(`Target: ${this.activeComputer.label}`);
	}

	useLocalComputer() {
		this.selectComputer('local');
	}

	findComputerConflict(mode: 'ssh' | 'opentunnel', label: string, target: string): Computer | null {
		const normLabel = label.trim().toLowerCase();
		const normTarget = normalizeHostToken(mode, target);
		for (const comp of this.computers) {
			if (comp.isLocal) continue;
			if (normLabel && comp.label.trim().toLowerCase() === normLabel) {
				return comp;
			}
			const existingMode = comp.mode === 'ssh' ? 'ssh' : 'opentunnel';
			const existingHost = normalizeHostToken(existingMode, comp.tunnelId);
			if (normTarget && existingHost && normTarget === existingHost) {
				return comp;
			}
		}
		return null;
	}

	async addComputer(mode: 'ssh' | 'opentunnel', label: string, target: string) {
		const cleanLabel = label.trim();
		const cleanTarget = target.trim();
		if (!cleanLabel || !cleanTarget) return;
		const conflict = this.findComputerConflict(mode, cleanLabel, cleanTarget);
		if (conflict) {
			const existingMethod = conflict.mode === 'opentunnel' ? 'OpenTunnel' : 'SSH';
			const requestedMethod = mode === 'opentunnel' ? 'OpenTunnel' : 'SSH';
			throw new Error(
				conflict.mode !== mode
					? `Host "${conflict.label}" is already connected via ${existingMethod} and cannot also be connected via ${requestedMethod}. Remove the ${existingMethod} connection first.`
					: `Host "${conflict.label}" is already connected via ${existingMethod}.`
			);
		}
		const body =
			mode === 'ssh'
				? { mode, label: cleanLabel, ssh: cleanTarget, remote_port: 7330 }
				: { mode, label: cleanLabel, endpoint: cleanTarget };
		const res = await fetch('/api/machines', {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify(body)
		});
		const payload = await res.json().catch(() => ({}));
		if (!res.ok) throw new Error(payload.error || res.statusText);
		this.addComputerOpen = false;
		await this.loadComputers();
		if (payload.id) this.selectComputer(payload.id);
		this.showToast(mode === 'ssh' ? `SSH ${cleanLabel}` : `OpenTunnel ${cleanLabel}`);
	}

	async renameComputer(computerId: string, label: string) {
		return this.updateComputerConnection(computerId, { label });
	}

	async updateComputerConnection(
		computerId: string,
		patch: { label?: string; endpoint?: string; ssh?: string }
	) {
		const isLocal = computerId === 'local';
		const payload = isLocal ? { label: patch.label } : patch;
		const res = await fetch(`/api/machines/${encodeURIComponent(computerId)}`, {
			method: 'PATCH',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify(payload)
		});
		const body = await res.json().catch(() => ({}));
		if (!res.ok) throw new Error(body.error || res.statusText);
		await this.loadComputers();
		this.showToast(isLocal || (!patch.endpoint && !patch.ssh) ? 'Renamed machine' : 'Updated connection');
	}

	async getHostOpenTunnel(): Promise<HostOpenTunnelStatus> {
		const res = await fetch('/api/opentunnel/host');
		const body = await res.json().catch(() => ({}));
		if (!res.ok) throw new Error(body.error || res.statusText);
		return body as HostOpenTunnelStatus;
	}

	async establishHostOpenTunnel(regenerate = false): Promise<HostOpenTunnelStatus> {
		const res = await fetch('/api/opentunnel/host/connect', {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ regenerate })
		});
		const body = await res.json().catch(() => ({}));
		if (!res.ok) throw new Error(body.error || res.statusText);
		await this.loadComputers();
		this.showToast(
			body.hostname ? `OpenTunnel live: ${body.hostname}` : 'OpenTunnel established'
		);
		return body as HostOpenTunnelStatus;
	}

	async disconnectHostOpenTunnel(removeIdentity = false): Promise<HostOpenTunnelStatus> {
		const res = await fetch('/api/opentunnel/host/disconnect', {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ removeIdentity })
		});
		const body = await res.json().catch(() => ({}));
		if (!res.ok) throw new Error(body.error || res.statusText);
		await this.loadComputers();
		this.showToast('Disconnected OpenTunnel');
		return body as HostOpenTunnelStatus;
	}

	async getComputerStatus(computerId: string): Promise<ComputerStatus> {
		const res = await fetch(`/api/machines/${encodeURIComponent(computerId)}/status`);
		const body = await res.json().catch(() => ({}));
		if (!res.ok) throw new Error(body.error || res.statusText);
		return body as ComputerStatus;
	}

	async removeComputer(computerId: string) {
		if (computerId === 'local') return;
		try {
			const res = await fetch(`/api/machines/${encodeURIComponent(computerId)}`, {
				method: 'DELETE'
			});
			if (!res.ok) {
				const body = await res.json().catch(() => ({}));
				throw new Error(body.error || res.statusText);
			}
			if (this.managingComputerId === computerId) {
				this.managingComputerId = null;
			}
			if (this.activeComputerId === computerId) {
				this.selectComputer('local');
			}
			await this.loadComputers();
			this.showToast('Removed computer');
		} catch (err) {
			this.showToast(err instanceof Error ? err.message : 'could not remove computer');
		}
	}

	addOpenTunnelComputer(label: string, tunnelId: string) {
		void this.addComputer('opentunnel', label, tunnelId).catch((err) => {
			this.showToast(err instanceof Error ? err.message : 'tunnel failed');
		});
	}

	spawnAgent(agentName: string, kind: 'agent' | 'shell' = 'agent', programOverride?: string) {
		void this.createTab(kind, agentName, programOverride);
	}

	registerTerminalApi(
		seatId: string,
		api: {
			sendRawInput: (data: string) => void;
			getVisibleText: () => string;
			focus: () => void;
			retryNow?: () => void;
		} | null
	) {
		if (!api) {
			this.terminalApis.delete(seatId);
		} else {
			this.terminalApis.set(seatId, api);
		}
	}

	sendPaneRawInput(seatId: string, data: string) {
		if (!data) return;
		this.terminalApis.get(seatId)?.sendRawInput(data);
	}
}

export const lattice = new LatticeStore();
