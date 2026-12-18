import type {
	Agent,
	AttachmentRef,
	AuthMeState,
	Computer,
	ComputerStatus,
	ContextMenuState,
	EnrolledDevice,
	HarnessKind,
	HostOpenTunnelStatus,
	PairingCodeState,
	Pane,
	PaneKind,
	PaneLayout,
	PaneLens,
	PresenceViewer,
	PromptDialogState,
	ServerAgentStatus,
	StreamEntry,
	Tab,
	ToastItem,
	ViewMode,
	WorkspaceItem
} from '$lib/types';
import {
	hydrateShellEntries,
	isShellProgram,
	trimScreenLines,
	updateShellTurn,
	type ActiveShellTurn
} from '$lib/state/stream';
import {
	formatChatAttachmentPrompt,
	formatTerminalAttachmentPaths,
	prepareTerminalPaste
} from '$lib/terminal/clipboard';
import { normalizeReportedApp, type Osc7501Status } from '$lib/terminal/osc7501';
import { ResilientWebSocket, type WsConnState } from '$lib/net/ws-resilience';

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
	cwd?: string;
	program?: string;
	live_program?: string;
	base_program?: string;
	agent_status?: ServerAgentStatus;
	screen?: string[];
};
type SessionTab = { id: string; name?: string; panes?: SessionPane[] };
type SessionWorkspace = { id: string; name?: string; cwd?: string; tabs?: SessionTab[] };

function nowTime(): string {
	return new Date().toLocaleTimeString([], { hour: '2-digit', minute: '2-digit', hour12: false });
}

function harnessOf(program: string): { harness: HarnessKind; model: string; kind: PaneKind } {
	const norm = String(program || 'sh').trim().toLowerCase();
	if (norm === 'gemini') {
		return { harness: 'gemini', model: 'Gemini', kind: 'chat' };
	}
	const preset = HARNESS_PRESETS.find((item) => item.program === norm);
	if (!preset || preset.harness === 'terminal') {
		return { harness: 'terminal', model: 'Terminal', kind: 'shell' };
	}
	return { harness: preset.harness, model: preset.model, kind: 'chat' };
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

function loadSavedLens(computerId: string, seatId: string): PaneLens | null {
	if (typeof window === 'undefined') return null;
	try {
		const raw = window.localStorage.getItem(`lattice:lens:${computerId}:${seatId}`);
		return raw === 'chat' || raw === 'terminal' ? raw : null;
	} catch {
		return null;
	}
}

function saveLens(computerId: string, seatId: string, lens: PaneLens) {
	if (typeof window === 'undefined') return;
	try {
		window.localStorage.setItem(`lattice:lens:${computerId}:${seatId}`, lens);
	} catch {
		/* ignore storage quota errors */
	}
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
		lens: 'terminal',
		agent: 'lattice',
		harness: 'terminal',
		model: 'Terminal',
		cwd: '',
		status: 'idle',
		thinkingElapsed: 0,
		tokensUsed: 0,
		tokensLimit: 0,
		entries: []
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
	viewMode = $state<ViewMode>('terminal');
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
	contextMenu = $state<ContextMenuState | null>(null);
	promptDialog = $state<PromptDialogState | null>(null);
	toast = $state<ToastItem | null>(null);
	mountedTabKeys = $state<string[]>([]);
	presenceState = $state<WsConnState>('idle');
	presenceLostAt = $state<number | null>(null);
	presenceRetryAt = $state<number | null>(null);
	presenceError = $state<string | null>(null);
	activeComputerError = $state<string | null>(null);
	preferred: HarnessPreset = HARNESS_PRESETS[0];

	private static readonly MAX_MOUNTED_TABS = 12;
	private mountedTabLastUsed = new Map<string, number>();
	private prewarmScheduled = false;
	private lastSessionRev = -1;
	private refreshSeq = 0;
	private presenceClient: ResilientWebSocket | null = null;
	private presencePublishQueued = false;
	private lastPublishedPresenceKey = '';
	private restoredSessionSelection = false;
	private refreshInterval: ReturnType<typeof setInterval> | null = null;

	private toastTimer: ReturnType<typeof setTimeout> | null = null;
	private sockets = new Map<string, WebSocket>();
	private terminalApis = new Map<
		string,
		{
			sendRawInput: (data: string) => void;
			sendChatPrompt: (text: string, opts?: { isShell?: boolean }) => void;
			focus: () => void;
			retryNow?: () => void;
		}
	>();
	private reconnectTimers = new Map<string, ReturnType<typeof setTimeout>>();
	private screenBuffers = new Map<string, string[]>();
	private activeTurns = new Map<string, ActiveShellTurn>();
	private thinkingTimers = new Map<string, ReturnType<typeof setInterval>>();
	private tuiSettleTimers = new Map<string, ReturnType<typeof setTimeout>>();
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
					const baseLabel =
						pane.harness !== 'terminal' && isDefaultProgramTitle(tab.title)
							? pane.model
							: tab.title || pane.agent;
					const label = tab.panes.length > 1 ? `${baseLabel} ${idx + 1}` : baseLabel;
					list.push({
						id: pane.id,
						name: label,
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

	private async rpc(method: string, params: Record<string, string> = {}) {
		const res = await fetch(`${this.apiPrefix()}api/rpc`, {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ method, params }),
			signal: AbortSignal.timeout(10_000)
		});
		const text = await res.text();
		let body: { error?: { message?: string } | string; result?: unknown } = {};
		try {
			body = text ? JSON.parse(text) : {};
		} catch {
			if (!res.ok) throw new Error(`Remote bridge error (HTTP ${res.status})`);
			throw new Error('Unexpected non-JSON response from bridge');
		}
		if (!res.ok) {
			const msg = typeof body.error === 'string' ? body.error : body.error?.message || res.statusText;
			throw new Error(msg || `HTTP ${res.status}`);
		}
		if (body.error) {
			const msg = typeof body.error === 'string' ? body.error : body.error?.message || 'rpc error';
			throw new Error(msg);
		}
		return body.result;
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

		await this.checkAuth();
		if (this.pairingRequired) return;

		await this.loadComputers();
		await this.refresh();
		this.connectPresence();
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
							this.applyServerAgentStatuses(msg.statuses);
						}
						if (msg.machines && typeof msg.machines === 'object') {
							this.applyServerMachineStates(msg.machines);
						}
						this.publishPresenceView(true);
					} else if (msg.type === 'presence' && Array.isArray(msg.viewers)) {
						this.viewers = msg.viewers;
					} else if (msg.type === 'agent_statuses' && msg.statuses && typeof msg.statuses === 'object') {
						this.applyServerAgentStatuses(msg.statuses);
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
		const key = `${workspace.id}|${tab.id}|${pane.id}|${pane.lens}|${active ? 1 : 0}`;
		if (!force && key === this.lastPublishedPresenceKey) return;
		this.lastPublishedPresenceKey = key;
		saveSelection(workspace.id, tab.id, pane.id);
		this.presenceClient.sendJson({
			type: 'view',
			workspaceId: workspace.id,
			tabId: tab.id,
			paneId: pane.id,
			target: `${workspace.code}:${tab.code}:${pane.code}`,
			lens: pane.lens,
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

	applyServerAgentStatuses(statuses: Record<string, ServerAgentStatus>) {
		for (const [seatId, st] of Object.entries(statuses)) {
			const pane = this.findPane(seatId);
			if (!pane || !st) continue;
			if (st.state === 'working') {
				if (pane.status !== 'thinking') {
					pane.status = 'thinking';
					pane.thinkingElapsed = 0;
					this.startThinkingTimer(seatId, performance.now());
				}
				pane.statusMessage = st.message || undefined;
			} else if (st.state === 'blocked') {
				this.stopThinkingTimer(seatId);
				pane.status = 'blocked';
				pane.statusMessage = st.message || st.kind || 'needs input';
			} else if (st.state === 'done') {
				this.stopThinkingTimer(seatId);
				pane.status = 'done';
				pane.statusMessage = st.message || undefined;
			} else if (st.state === 'error') {
				this.stopThinkingTimer(seatId);
				pane.status = 'error';
				pane.statusMessage = st.message || 'error';
			} else if (st.state === 'idle') {
				this.stopThinkingTimer(seatId);
				pane.status = 'idle';
				pane.statusMessage = undefined;
			}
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
		if (this.presenceSocket) {
			this.presenceSocket.close();
			this.presenceSocket = null;
		}
		await this.loadComputers();
		await this.refresh();
		this.connectPresence();
		// Zero-polling push drives all live updates via /ws/presence (`session_snapshot`).
		// Only poll as a degraded-WS fallback if the presence WebSocket is offline.
		if (!this.refreshInterval) {
			this.refreshInterval = setInterval(() => {
				if (!this.presenceClient?.isOpen) {
					void this.refresh({ silent: true });
				}
			}, 30000);
		}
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

	async loadComputers() {
		try {
			const res = await fetch('/api/machines');
			const body = await res.json();
			const now = Date.now();
			const remote: Computer[] = (body.machines || []).map(
				(machine: {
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
				}) => ({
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
				})
			);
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

	async refresh(opts: { silent?: boolean } = {}) {
		if (this.refreshing) return;
		this.refreshing = true;
		const reqComputerId = this.activeComputerId;
		const reqSeq = ++this.refreshSeq;
		try {
			const doc = (await this.rpc('session.get')) as { workspaces?: SessionWorkspace[] };
			// Discard stale responses if the user switched computers while this RPC was in flight
			if (this.activeComputerId !== reqComputerId || reqSeq !== this.refreshSeq) return;
			this.activeComputerError = null;
			this.applySessionDoc(doc, null);
		} catch (err) {
			if (this.activeComputerId !== reqComputerId) return;
			const msg = err instanceof Error ? err.message : 'daemon unavailable';
			this.activeComputerError = msg;
			if (!opts.silent) this.showToast(msg);
		} finally {
			this.refreshing = false;
		}
	}

	private applySessionDoc(
		doc: { workspaces?: SessionWorkspace[] } | null | undefined,
		explicitFocus: { workspaceId?: string; tabId?: string; paneId?: string } | null
	) {
		const incoming: SessionWorkspace[] = doc?.workspaces || [];
		if (incoming.length === 0) return;
		const prev = new Map(this.workspaces.map((ws) => [ws.id, ws]));
		this.workspaces = incoming.map((ws) => this.mapWorkspace(ws, prev.get(ws.id)));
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
			this.activeWorkspaceId = this.workspaces[0].id;
		}
		// Never hijack this user's view on background/other-user mutations — only jump if
		// an explicit focus directive targeted THIS viewer session.
		if (explicitFocus?.workspaceId) {
			this.commitSelection(explicitFocus.workspaceId, explicitFocus.tabId, explicitFocus.paneId);
		} else {
			this.pruneMountedTabs();
			this.touchMountedTab(this.activeWorkspace.id, this.activeTab.id);
			this.schedulePrewarmOtherWorkspaces();
			this.syncViewModeFromPane();
			this.schedulePresencePublish();
		}
	}

	private mapWorkspace(ws: SessionWorkspace, prev: WorkspaceItem | undefined): WorkspaceItem {
		const tabs = (ws.tabs || []).map((tab) => this.mapTab(ws, tab, prev));
		const active = tabs.find((tab) => tab.id === prev?.activeTabId) ?? tabs[0];
		return {
			id: ws.id,
			code: ws.id,
			name: ws.name || ws.id,
			computerId: this.activeComputerId,
			path: ws.cwd || '',
			tabs,
			activeTabId: active.id
		};
	}

	private mapTab(ws: SessionWorkspace, tab: SessionTab, prevWs: WorkspaceItem | undefined): Tab {
		const prevTab = prevWs?.tabs.find((item) => item.id === tab.id);
		const panes = (tab.panes || []).map((pane) => this.mapPane(pane, prevTab));
		const active = panes.find((pane) => pane.id === prevTab?.activePaneId) ?? panes[0];
		const kind: PaneKind = panes.some((pane) => pane.kind === 'chat') ? 'chat' : 'shell';
		const rawTitle = tab.name || tab.id;
		const primary = panes[0];
		const dynamicTitle =
			panes.length === 1 && primary && isDefaultProgramTitle(rawTitle)
				? displayLabelForProgram(primary.agent)
				: rawTitle;
		return {
			id: tab.id,
			code: tab.id,
			title: dynamicTitle,
			kind,
			layout: prevTab?.layout ?? (panes.length > 1 ? 'split-h' : 'single'),
			panes,
			activePaneId: active?.id ?? ''
		};
	}

	private mapPane(pane: SessionPane, prevTab: Tab | undefined): Pane {
		const program = pane.live_program || pane.program || 'sh';
		const info = harnessOf(program);
		const prev = prevTab?.panes.find((item) => item.id === pane.seat_id);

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

		// Preserve existing pane transcript, lens, and live state across background refreshes
		// while dynamically reflecting live foreground harness transitions (sh <-> codex/opencode/grok/claude/agy)
		if (prev) {
			return {
				...prev,
				code: pane.id || prev.code,
				cwd: pane.cwd || prev.cwd,
				seat: pane.seat_id,
				agent: program,
				harness: info.harness,
				model: info.model,
				kind: info.kind,
				status: serverState ? mappedStatus : prev.status,
				statusMessage: pane.agent_status?.message || prev.statusMessage
			};
		}

		const rawLines = pane.screen ?? [];
		if (!this.screenBuffers.has(pane.seat_id) && rawLines.length > 0) {
			this.screenBuffers.set(pane.seat_id, trimScreenLines(rawLines));
		}

		let entries: StreamEntry[] = [];
		if (rawLines.length > 0) {
			if (isShellProgram(program)) {
				entries = hydrateShellEntries(pane.seat_id, rawLines);
			} else {
				const text = trimScreenLines(rawLines).join('\n');
				if (text) {
					entries = [
						{
							id: `${pane.seat_id}-screen`,
							type: 'terminal',
							timestamp: '',
							command: program,
							content: text
						}
					];
				}
			}
		}

		// Default to Terminal mode on desktop (like Ovis), respecting any user-picked lens
		const savedLens = loadSavedLens(this.activeComputerId, pane.seat_id);
		const lens: PaneLens = savedLens ?? 'terminal';

		return {
			id: pane.seat_id,
			code: pane.id || pane.seat_id,
			title: pane.seat_id,
			kind: info.kind,
			lens,
			agent: program,
			harness: info.harness,
			model: info.model,
			cwd: pane.cwd || '',
			status: mappedStatus,
			statusMessage: pane.agent_status?.message || undefined,
			thinkingElapsed: 0,
			tokensUsed: 0,
			tokensLimit: 0,
			entries,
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
		} else if (osc.state === 'working') {
			pane.status = 'thinking';
			pane.statusMessage = osc.message;
			pane.statusProgress = osc.progress;
		} else if (osc.state === 'blocked') {
			pane.status = 'blocked';
			pane.statusMessage = osc.message || osc.kind || 'needs input';
			pane.statusProgress = undefined;
		} else if (osc.state === 'done') {
			pane.status = 'done';
			pane.statusMessage = osc.message;
			pane.statusProgress = 100;
		} else if (osc.state === 'error') {
			pane.status = 'error';
			pane.statusMessage = osc.message || 'error';
			pane.statusProgress = undefined;
		}
	}

	/**
	 * Immediately promote or revert a pane when a shell launches or exits a coding harness.
	 * Preserves the user's current Chat/Terminal lens (Ovis `usePaneLens` stability pattern).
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
				tab.kind = tab.panes.some((p) => p.kind === 'chat') ? 'chat' : 'shell';
				if (tab.panes.length === 1 && isDefaultProgramTitle(tab.title)) {
					tab.title = displayLabelForProgram(program);
				}
				return;
			}
		}
	}

	setSidebarWidth(px: number) {
		const clamped = Math.round(Math.max(180, Math.min(480, px)));
		this.sidebarWidth = clamped;
		if (typeof window !== 'undefined') {
			try {
				window.localStorage.setItem('lattice:sidebarWidth', String(clamped));
			} catch {
				/* ignore */
			}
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
		this.syncViewModeFromPane();
	}

	syncViewportWidth(width: number) {
		const mobile = width <= 768;
		if (mobile !== this.isMobile) {
			this.isMobile = mobile;
			if (mobile) this.sidebarOpen = false;
		}
	}

	private startThinkingTimer(seat: string, startedAt: number) {
		this.stopThinkingTimer(seat);
		const timer = setInterval(() => {
			const pane = this.findPane(seat);
			if (!pane || pane.status !== 'thinking') {
				this.stopThinkingTimer(seat);
				return;
			}
			pane.thinkingElapsed = (performance.now() - startedAt) / 1000;
		}, 100);
		this.thinkingTimers.set(seat, timer);
	}

	private stopThinkingTimer(seat: string) {
		const timer = this.thinkingTimers.get(seat);
		if (timer) {
			clearInterval(timer);
			this.thinkingTimers.delete(seat);
		}
	}

	private handleScreenUpdate(seat: string, isInitialSnapshot: boolean) {
		const pane = this.findPane(seat);
		if (!pane) return;
		const lines = this.screenBuffers.get(seat) ?? [];

		if (isShellProgram(pane.agent)) {
			const turn = this.activeTurns.get(seat);
			if (turn) {
				const res = updateShellTurn(turn, lines);
				if (res.changed) {
					const entry = pane.entries.find((item) => item.id === turn.responseEntryId);
					if (entry) {
						entry.content = res.content;
					}
					if (res.done) {
						pane.status = 'done';
						pane.thinkingElapsed = (performance.now() - turn.startedAt) / 1000;
						this.stopThinkingTimer(seat);
						this.activeTurns.delete(seat);
					}
				}
				return;
			}

			if (isInitialSnapshot && pane.entries.length === 0) {
				const hydrated = hydrateShellEntries(seat, lines);
				if (hydrated.length > 0) {
					pane.entries = hydrated;
				}
			}
			return;
		}

		// Non-shell interactive TUI / agent pane in Chat mode
		const text = trimScreenLines(lines).join('\n');
		const screenId = `${seat}-screen`;
		let entry = pane.entries.find((item) => item.id === screenId);
		if (!entry) {
			if (text) {
				pane.entries.push({
					id: screenId,
					type: 'terminal',
					timestamp: nowTime(),
					command: pane.agent,
					content: text
				});
			}
		} else {
			entry.content = text;
		}

		if (!isInitialSnapshot && pane.status === 'thinking') {
			const prevSettle = this.tuiSettleTimers.get(seat);
			if (prevSettle) clearTimeout(prevSettle);
			this.tuiSettleTimers.set(
				seat,
				setTimeout(() => {
					const p = this.findPane(seat);
					if (p && p.status === 'thinking') {
						p.status = 'done';
						this.stopThinkingTimer(seat);
					}
					this.tuiSettleTimers.delete(seat);
				}, 350)
			);
		}
	}

	/**
	 * Screen-state WebSocket used by Chat mode for lightweight turn extraction and diffs.
	 * Terminal mode maintains its own direct `/ws/raw` stream inside `TerminalPane.svelte`.
	 */
	attach(pane: Pane | undefined) {
		if (!pane || pane.id === 'pending' || typeof window === 'undefined') return;
		const seat = pane.id;
		const existing = this.sockets.get(seat);
		if (
			existing &&
			(existing.readyState === WebSocket.OPEN || existing.readyState === WebSocket.CONNECTING)
		) {
			return;
		}
		const pendingReconnect = this.reconnectTimers.get(seat);
		if (pendingReconnect) {
			clearTimeout(pendingReconnect);
			this.reconnectTimers.delete(seat);
		}

		const computerIdAtConnect = this.activeComputerId;
		const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
		const path = `${this.apiPrefix()}ws?seat_id=${encodeURIComponent(seat)}`;
		const socket = new WebSocket(`${proto}//${location.host}/${path.replace(/^\//, '')}`);
		this.sockets.set(seat, socket);

		let sawFirstSnapshot = false;
		socket.addEventListener('message', (ev) => {
			try {
				const msg = JSON.parse(String(ev.data));
				if (msg.type === 'snapshot' && Array.isArray(msg.lines)) {
					const lines = msg.lines.map((line: string) => String(line).replace(/\s+$/, ''));
					this.screenBuffers.set(seat, lines);
					const isInitial = !sawFirstSnapshot;
					sawFirstSnapshot = true;
					this.handleScreenUpdate(seat, isInitial);
				} else if (msg.type === 'diff' && Array.isArray(msg.rows_changed)) {
					const buf = this.screenBuffers.get(seat) ?? [];
					for (const change of msg.rows_changed) {
						const row = Number(change.row);
						if (!Number.isInteger(row) || row < 0) continue;
						while (buf.length <= row) buf.push('');
						buf[row] = String(change.text ?? '').replace(/\s+$/, '');
					}
					this.screenBuffers.set(seat, buf);
					this.handleScreenUpdate(seat, false);
				} else if (msg.type === 'output' && typeof msg.data === 'string') {
					const buf = this.screenBuffers.get(seat) ?? [];
					const joined = `${buf.join('\n')}${msg.data}`;
					this.screenBuffers.set(seat, joined.split('\n').map((l) => l.replace(/\s+$/, '')));
					this.handleScreenUpdate(seat, false);
				} else if (msg.type === 'error') {
					this.showToast(msg.message || 'seat error');
				}
			} catch {
				/* ignore malformed frame */
			}
		});

		socket.addEventListener('close', () => {
			if (this.sockets.get(seat) === socket) {
				this.sockets.delete(seat);
				if (this.activeComputerId === computerIdAtConnect) {
					const active = this.findPane(seat);
					if (active && active.lens === 'chat' && this.activeTab.panes.some((p) => p.id === seat)) {
						const t = setTimeout(() => {
							this.reconnectTimers.delete(seat);
							if (this.activeComputerId === computerIdAtConnect) {
								this.attach(this.findPane(seat));
							}
						}, 500);
						this.reconnectTimers.set(seat, t);
					}
				}
			}
		});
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

		const wsChanged = this.activeWorkspaceId !== ws.id;
		const tabChanged = ws.activeTabId !== targetTab.id;
		const paneChanged = Boolean(targetPane && targetTab.activePaneId !== targetPane.id);

		if (wsChanged) this.activeWorkspaceId = ws.id;
		if (tabChanged) ws.activeTabId = targetTab.id;
		if (paneChanged && targetPane) targetTab.activePaneId = targetPane.id;

		this.touchMountedTab(ws.id, targetTab.id);
		this.syncViewModeFromPane();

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

	private syncViewModeFromPane() {
		const tab = this.activeTab;
		const pane = this.activePane;
		if (!tab || !pane) return;
		const next: ViewMode = tab.panes.length > 1 && tab.layout !== 'single' ? 'split' : pane.lens;
		if (this.viewMode !== next) this.viewMode = next;
	}

	setPaneLens(paneId: string, lens: PaneLens) {
		const pane = this.findPane(paneId);
		if (!pane) return;
		pane.lens = lens;
		saveLens(this.activeComputerId, pane.id, lens);
		this.syncViewModeFromPane();
		this.publishPresenceView();
	}

	toggleActivePaneLens() {
		const pane = this.activePane;
		if (!pane || pane.id === 'pending') return;
		const next: PaneLens = pane.lens === 'terminal' ? 'chat' : 'terminal';
		this.setPaneLens(pane.id, next);
		this.showToast(next === 'terminal' ? 'Terminal mode' : 'Chat mode');
	}

	setViewMode(mode: ViewMode) {
		if (mode === 'split') {
			this.viewMode = 'split';
			if (this.activeTab.panes.length === 1) void this.addPane('split-h');
			else this.activeTab.layout = 'split-h';
			return;
		}
		// Flip the active pane's lens directly (Ovis behavior — same live PTY, instant flip)
		this.setPaneLens(this.activePane.id, mode);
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
			await this.rpc('session.workspace.open', { name: trimmed });
			await this.refresh();
			const created = this.workspaces.find((ws) => ws.name === trimmed);
			if (created) this.selectWorkspace(created.id);
			this.showToast(`Created ${trimmed}`);
		} catch (err) {
			this.showToast(err instanceof Error ? err.message : 'could not create workspace');
		}
	}

	async createTab(
		kind: PaneKind = 'chat',
		customTitle?: string,
		programOverride?: string,
		initialLens?: PaneLens,
		workspaceIdOverride?: string
	): Promise<void> {
		const targetWsId = workspaceIdOverride || this.activeWorkspace.id;
		const program = programOverride || (kind === 'shell' ? 'sh' : this.preferred.program);
		const preset = HARNESS_PRESETS.find((p) => p.program === program);
		const name = customTitle?.trim() || (preset ? preset.label : kind === 'shell' ? 'shell' : program);
		try {
			const created = await this.rpc('session.tab.open', {
				workspace_id: targetWsId,
				name,
				program
			});
			await this.refresh();
			if (created.tab_id) {
				this.selectTab(targetWsId, created.tab_id);
				if (initialLens && this.activePane) {
					this.setPaneLens(this.activePane.id, initialLens);
				}
			}
			this.showToast(`Opened ${name}`);
		} catch (err) {
			this.showToast(err instanceof Error ? err.message : 'could not open tab');
		}
	}

	async renameWorkspace(workspaceId: string, name: string) {
		const trimmed = name.trim();
		if (!trimmed) return;
		try {
			await this.rpc('session.workspace.rename', { workspace_id: workspaceId, name: trimmed });
			await this.refresh();
			this.showToast(`Renamed workspace to ${trimmed}`);
		} catch (err) {
			this.showToast(err instanceof Error ? err.message : 'could not rename workspace');
		}
	}

	async moveWorkspace(workspaceId: string, direction: 'up' | 'down') {
		try {
			await this.rpc('session.workspace.move', { workspace_id: workspaceId, direction });
			await this.refresh();
		} catch (err) {
			this.showToast(err instanceof Error ? err.message : 'could not move workspace');
		}
	}

	async closeWorkspace(workspaceId: string) {
		if (this.workspaces.length <= 1) {
			this.showToast('Cannot close the last workspace');
			return;
		}
		try {
			await this.rpc('session.workspace.close', { workspace_id: workspaceId });
			await this.refresh();
			this.showToast('Closed workspace');
		} catch (err) {
			this.showToast(err instanceof Error ? err.message : 'could not close workspace');
		}
	}

	async renameTab(workspaceId: string, tabId: string, name: string) {
		const trimmed = name.trim();
		if (!trimmed) return;
		try {
			await this.rpc('session.tab.rename', {
				workspace_id: workspaceId,
				tab_id: tabId,
				name: trimmed
			});
			await this.refresh();
			this.showToast(`Renamed to ${trimmed}`);
		} catch (err) {
			this.showToast(err instanceof Error ? err.message : 'could not rename tab');
		}
	}

	async moveTab(
		workspaceId: string,
		tabId: string,
		opts: { direction?: 'left' | 'right'; targetWorkspaceId?: string }
	) {
		try {
			const params: Record<string, string> = { workspace_id: workspaceId, tab_id: tabId };
			if (opts.direction) params.direction = opts.direction;
			if (opts.targetWorkspaceId) params.target_workspace_id = opts.targetWorkspaceId;
			await this.rpc('session.tab.move', params);
			await this.refresh();
			if (opts.targetWorkspaceId) {
				this.selectTab(opts.targetWorkspaceId, tabId);
				const dst = this.workspaces.find((w) => w.id === opts.targetWorkspaceId);
				this.showToast(`Moved tab to ${dst?.name ?? opts.targetWorkspaceId}`);
			}
		} catch (err) {
			this.showToast(err instanceof Error ? err.message : 'could not move tab');
		}
	}

	async closeTab(workspaceId?: string, tabId?: string) {
		const wsId = workspaceId ?? this.activeWorkspace.id;
		const tId = tabId ?? this.activeTab.id;
		try {
			await this.rpc('session.tab.close', { workspace_id: wsId, tab_id: tId });
			await this.refresh();
			this.showToast('Closed tab');
		} catch (err) {
			this.showToast(err instanceof Error ? err.message : 'could not close tab');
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
			const created = await this.rpc('session.pane.open', {
				workspace_id: this.activeWorkspace.id,
				tab_id: tab.id,
				program
			});
			tab.layout = layout === 'single' ? 'split-h' : layout;
			this.viewMode = 'split';
			await this.refresh();
			if (created.seat_id) this.focusPane(this.activeWorkspace.id, tab.id, created.seat_id);
		} catch (err) {
			this.showToast(err instanceof Error ? err.message : 'could not open pane');
		}
	}

	async renamePane(target: string, name: string) {
		const trimmed = name.trim();
		if (!trimmed) return;
		try {
			await this.rpc('session.pane.rename', { target, name: trimmed });
			await this.refresh();
			this.showToast(`Renamed to ${trimmed}`);
		} catch (err) {
			this.showToast(err instanceof Error ? err.message : 'could not rename pane');
		}
	}

	async movePane(
		target: string,
		opts: { direction?: 'left' | 'right'; targetWorkspaceId?: string; index?: number }
	) {
		try {
			const params: Record<string, string> = { target };
			if (opts.direction) params.direction = opts.direction;
			if (opts.targetWorkspaceId) params.target_workspace_id = opts.targetWorkspaceId;
			if (typeof opts.index === 'number' && Number.isInteger(opts.index)) {
				params.index = String(opts.index);
			}
			await this.rpc('session.pane.move', params);
			await this.refresh();
			if (opts.targetWorkspaceId) {
				const dst = this.workspaces.find((w) => w.id === opts.targetWorkspaceId);
				this.showToast(`Moved pane to ${dst?.name ?? opts.targetWorkspaceId}`);
			}
		} catch (err) {
			this.showToast(err instanceof Error ? err.message : 'could not move pane');
		}
	}

	async closePane(paneId?: string) {
		const target = paneId ?? this.activePane.id;
		try {
			await this.rpc('session.pane.close', { target });
			const socket = this.sockets.get(target);
			if (socket) {
				socket.close();
				this.sockets.delete(target);
			}
			await this.refresh();
			this.showToast('Closed pane');
		} catch (err) {
			this.showToast(err instanceof Error ? err.message : 'could not close pane');
		}
	}

	clearPane(paneId?: string) {
		const pane = paneId ? this.activeTab.panes.find((item) => item.id === paneId) : this.activePane;
		if (!pane) return;
		this.activeTurns.delete(pane.id);
		this.stopThinkingTimer(pane.id);
		pane.status = 'idle';
		pane.entries = [];
		this.showToast('Cleared the local transcript');
	}

	async copyScreen(paneId?: string, overrideText?: string) {
		const pane = paneId ? this.activeTab.panes.find((item) => item.id === paneId) : this.activePane;
		if (!pane) return;
		const rawBuf = this.screenBuffers.get(pane.id);
		const text =
			overrideText ||
			(rawBuf && rawBuf.length > 0 ? trimScreenLines(rawBuf).join('\n') : '') ||
			pane.entries.map((entry) => entry.content || '').filter(Boolean).join('\n');
		try {
			await navigator.clipboard.writeText(text);
			this.showToast(`Copied ${pane.code}`);
		} catch {
			this.showToast('Copy unavailable');
		}
	}

	selectComputer(computerId: string) {
		if (!this.computers.some((computer) => computer.id === computerId)) return;
		for (const timer of this.reconnectTimers.values()) clearTimeout(timer);
		this.reconnectTimers.clear();
		for (const timer of this.thinkingTimers.values()) clearInterval(timer);
		this.thinkingTimers.clear();
		for (const socket of this.sockets.values()) socket.close();
		this.sockets.clear();
		this.screenBuffers.clear();
		this.activeTurns.clear();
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
				? { mode, label: cleanLabel, ssh: cleanTarget, remote_port: 7327 }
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
		void this.createTab(kind === 'shell' ? 'shell' : 'chat', agentName, programOverride);
	}

	registerTerminalApi(
		seatId: string,
		api: {
			sendRawInput: (data: string) => void;
			sendChatPrompt: (text: string, opts?: { isShell?: boolean }) => void;
			focus: () => void;
		} | null
	) {
		if (!api) {
			this.terminalApis.delete(seatId);
		} else {
			this.terminalApis.set(seatId, api);
		}
	}

	notePaneOutput(seatId: string, fastSettle = false) {
		const pane = this.findPane(seatId);
		if (!pane || pane.status !== 'thinking') return;
		const existing = this.tuiSettleTimers.get(seatId);
		if (existing) clearTimeout(existing);
		const delay = fastSettle ? 650 : isShellProgram(pane.agent) ? 600 : 1200;
		this.tuiSettleTimers.set(
			seatId,
			setTimeout(() => {
				this.tuiSettleTimers.delete(seatId);
				const current = this.findPane(seatId);
				if (current && current.status === 'thinking') {
					this.stopThinkingTimer(seatId);
					current.status = 'idle';
				}
			}, delay)
		);
	}

	sendPaneRawInput(seatId: string, data: string) {
		if (!data) return;
		const api = this.terminalApis.get(seatId);
		if (api) {
			api.sendRawInput(data);
			return;
		}
		const socket = this.sockets.get(seatId);
		if (socket && socket.readyState === WebSocket.OPEN) {
			socket.send(JSON.stringify({ type: 'input', data }));
		}
	}

	stopStreaming() {
		const pane = this.activePane;
		this.sendPaneRawInput(pane.id, '\u0003');
		const settle = this.tuiSettleTimers.get(pane.id);
		if (settle) {
			clearTimeout(settle);
			this.tuiSettleTimers.delete(pane.id);
		}
		this.activeTurns.delete(pane.id);
		this.stopThinkingTimer(pane.id);
		pane.status = 'idle';
		this.showToast('Sent interrupt (^C)');
	}

	sendMessage(rawText: string, attachments: AttachmentRef[] = []) {
		const text = rawText.trim();
		if (!text && attachments.length === 0) return;
		const pane = this.activePane;
		const seat = pane.id;
		const startedAt = performance.now();
		const paths = attachments.map((a) => a.path);
		const shellMode = isShellProgram(pane.agent);

		const wireText =
			paths.length > 0
				? shellMode
					? `${text ? `${text} ` : ''}${formatTerminalAttachmentPaths(paths).trimEnd()}`
					: formatChatAttachmentPrompt(text, paths, pane.harness)
				: text;

		const isSlash = /^\/[^\s\r\n]+(?:\s[^\r\n]*)?$/.test(wireText);
		pane.status = 'thinking';
		pane.thinkingElapsed = 0;
		this.startThinkingTimer(seat, startedAt);
		this.notePaneOutput(seat, isSlash);

		// Preferred fast path: send directly down the live /ws/raw PTY WebSocket (sub-ms RTT)
		const liveApi = this.terminalApis.get(seat);
		if (liveApi) {
			liveApi.sendChatPrompt(wireText, { isShell: shellMode });
			return;
		}

		// Fallback if TerminalPane hasn't mounted yet
		this.attach(pane);
		const socket = this.sockets.get(seat);
		const send = () => {
			if (!socket || socket.readyState !== WebSocket.OPEN) return;
			if (shellMode) {
				socket.send(JSON.stringify({ type: 'input', data: `${wireText}\r` }));
			} else {
				const isSlash = /^\/[^\s\r\n]+(?:\s[^\r\n]*)?$/.test(wireText);
				const payload = isSlash ? wireText : prepareTerminalPaste(wireText, true);
				socket.send(JSON.stringify({ type: 'input', data: payload }));
				setTimeout(() => {
					if (socket.readyState === WebSocket.OPEN) {
						socket.send(JSON.stringify({ type: 'input', data: '\r' }));
					}
				}, 110);
			}
		};
		if (socket && socket.readyState === WebSocket.OPEN) send();
		else socket?.addEventListener('open', send, { once: true });
	}
}

export const lattice = new LatticeStore();
