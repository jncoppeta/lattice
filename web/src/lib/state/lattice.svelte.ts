import type {
	Agent,
	AuthMeState,
	Computer,
	ComputerStatus,
	ContextMenuState,
	DagTemplateSummary,
	EnrolledDevice,
	HarnessKind,
	HostTailcatStatus,
	MtlsCertUploadPayload,
	MtlsTestResult,
	PairingCodeState,
	Pane,
	PaneKind,
	PaneLayout,
	PresenceViewer,
	PromptDialogState,
	SecretPromptItem,
	ServerAgentStatus,
	SplitDirection,
	SplitNode,
	Tab,
	TaskDag,
	ToastItem,
	UsageReport,
	WatchEventRecord,
	WatchKillRecord,
	WatchRecord,
	WorkspaceItem
} from '$lib/types';
import { normalizeReportedApp, type Osc7501Status } from '$lib/terminal/osc7501';
import { latticeSettings, type SettingsPageId } from '$lib/state/settings.svelte';
import { ResilientWebSocket, type WsConnState } from '$lib/net/ws-resilience';
import { explorerStore } from '$lib/state/explorer.svelte';
import { DEFAULT_LATTICE_PORT, type NetworkSettings } from '$lib/ports';
import {
	mapSplitTreePanes,
	normalizeSplitTree,
	setSplitRatioInTree,
	splitTreeEquals
} from '$lib/split-tree';
import {
	createNotificationTracker,
	DEFAULT_HOLD_MS,
	initAgentChimeAudio,
	playAgentChime,
	upsertNotification,
	type AgentNotification,
	type AgentNotificationKind
} from '$lib/terminal/notifications';
import {
	evaluateOfflineWorkspaceVisibility,
	OFFLINE_WORKSPACE_GRACE_MS,
	resolveDisconnectedSince,
	type OfflineWorkspaceNotice
} from '$lib/offline-workspaces';
import { buildAgentLaunchArgs } from '$lib/agent-launch';
import type {
	MetricsSummaryResult,
	TraceListResult,
	TracePruneResult,
	TraceSettingsPatch,
	TraceStatusResult
} from '$lib/traces';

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
	split_tree?: SplitNode | null;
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

function normalizeHostToken(mode: 'ssh' | 'tailcat', raw: string, remotePort = DEFAULT_LATTICE_PORT): string {
	const text = raw.trim();
	if (!text) return '';
	const port = Number.isInteger(remotePort) && remotePort > 0 && remotePort <= 65535 ? remotePort : DEFAULT_LATTICE_PORT;
	if (mode === 'tailcat') {
		const cleaned = text.replace(/^[a-z]+:\/\//i, '').split('/')[0].trim();
		const host = cleaned.startsWith('tc') ? cleaned : cleaned.toLowerCase();
		return host ? `${host}:${port}` : '';
	}
	const lower = text.toLowerCase();
	const noUser = lower.includes('@') ? lower.slice(lower.lastIndexOf('@') + 1) : lower;
	const host = noUser.split(':')[0];
	return host ? `${host}:${port}` : '';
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

function stripPairParamFromUrl() {
	// Never accept pairing codes via URL paths or query parameters; strip any stray `?pair=` cleanly.
	if (typeof window === 'undefined') return;
	try {
		const url = new URL(window.location.href);
		if (!url.searchParams.has('pair')) return;
		url.searchParams.delete('pair');
		const clean = `${url.pathname}${url.search}${url.hash}`;
		window.history.replaceState(null, '', clean);
	} catch {
		/* ignore */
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
		rawId: 'pending',
		code: 'w',
		name: 'connecting',
		computerId: 'local',
		path: '',
		tabs: [tab],
		activeTabId: tab.id
	};
}

function loadBootCache(): {
	workspaces?: WorkspaceItem[];
	activeWorkspaceId?: string;
	activeComputerId?: string;
	computers?: Computer[];
	hostMetrics?: Record<
		string,
		{
			host: string;
			label?: string;
			cpu_percent: number | null;
			memory_percent: number | null;
			disk_percent: number | null;
		}
	>;
} | null {
	if (typeof window === 'undefined') return null;
	try {
		const raw = window.sessionStorage.getItem('lattice:boot-cache');
		if (!raw) return null;
		const parsed = JSON.parse(raw);
		if (!parsed || typeof parsed !== 'object') return null;
		return parsed;
	} catch {
		return null;
	}
}

export class LatticeStore {
	private initialBootCache = loadBootCache();
	bootstrapped = $state(false);
	workspaces = $state<WorkspaceItem[]>(
		this.initialBootCache?.workspaces?.length ? this.initialBootCache.workspaces : [blankWorkspace()]
	);
	activeWorkspaceId = $state(
		this.initialBootCache?.activeWorkspaceId ||
			this.initialBootCache?.workspaces?.[0]?.id ||
			'pending'
	);
	computers = $state<Computer[]>(
		this.initialBootCache?.computers?.length
			? this.initialBootCache.computers
			: [{ id: 'local', label: 'This computer', tunnelId: 'loopback', isLocal: true, mode: 'local' }]
	);
	activeComputerId = $state(this.initialBootCache?.activeComputerId || 'local');
	computerDisconnectedSince = $state<Record<string, number>>({});
	hiddenOfflineComputerIds = $state<string[]>([]);
	offlineWorkspaceNotices = $state<OfflineWorkspaceNotice[]>([]);
	disconnectClockMs = $state(Date.now());
	private disconnectClockTimer: ReturnType<typeof setInterval> | null = null;
	private disconnectClockStepMs = 0;
	private dismissedOfflineNoticeKeys = new Set<string>();
	private seenActiveOrGraceComputerIds = new Set<string>();
	private offlineNoticeTimers = new Map<string, ReturnType<typeof setTimeout>>();
	private bootCacheTimer: ReturnType<typeof setTimeout> | null = null;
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
	theme = $derived<'dark' | 'light'>(latticeSettings.effectiveTheme);
	draggingItem = $state<{
		kind: 'pane' | 'tab';
		computerId: string;
		workspaceId: string;
		tabId: string;
		paneId?: string;
		target: string;
	} | null>(null);
	paletteOpen = $state(false);
	addComputerOpen = $state(false);
	managingComputerId = $state<string | null>(null);
	devicesModalOpen = $state(false);
	networkSettingsOpen = $state(false);
	settingsModalOpen = $state(false);
	settingsInitialPage = $state<SettingsPageId>('appearance');
	settingsStartAtList = $state(false);
	hostMetrics = $state<
		Record<
			string,
			{
				host: string;
				label?: string;
				cpu_percent: number | null;
				memory_percent: number | null;
				disk_percent: number | null;
			}
		>
	>(this.initialBootCache?.hostMetrics ?? {});
	private hostMetricsTimer: ReturnType<typeof setInterval> | null = null;
	networkSettings = $state<NetworkSettings | null>(null);
	authState = $state<AuthMeState | null>(null);
	storageInfo = $state<import('$lib/types').WebStorageInfo | null>(null);
	authChecked = $state(false);
	pairingRequired = $state(false);
	pairingUnconfirmed = $state(false);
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
	usageByComputer = $state<Record<string, UsageReport>>({});
	usageRefreshing = $state<Record<string, boolean>>({});
	usageErrorByComputer = $state<Record<string, string | null>>({});
	watchModalOpen = $state(false);
	watchModalTargetSeatId = $state<string | null>(null);
	traceModalOpen = $state(false);
	contextMenu = $state<ContextMenuState | null>(null);
	promptDialog = $state<PromptDialogState | null>(null);
	secretPromptsByComputer = $state<Record<string, SecretPromptItem[]>>({});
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
	private machineSessionRevs = new Map<string, number>();
	private machineBootIds = new Map<string, string>();
	private machineWorkspaces = new Map<string, WorkspaceItem[]>();
	private remotePresenceClients = new Map<string, ResilientWebSocket>();
	private remoteRefreshInFlight = new Set<string>();
	private sseFallback: EventSource | null = null;
	private sessionRevWaiters = new Set<() => void>();
	private closingTargets = new Set<string>();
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
			scrollPages?: (delta: number) => void;
			cycleLens?: () => void;
			retryNow?: () => void;
		}
	>();
	agentActivitySeq = $state<Record<string, number>>({});
	private activityCounter = 0;
	private seq = 0;
	private refreshing = false;

	activeWorkspace = $derived(
		this.workspaces?.find((w) => w.id === this.activeWorkspaceId) ?? this.workspaces?.[0]
	);
	activeTab = $derived.by(() => {
		const ws = this.activeWorkspace;
		return ws?.tabs?.find((t) => t.id === ws.activeTabId) ?? ws?.tabs?.[0];
	});
	activePane = $derived.by(() => {
		const tab = this.activeTab;
		return tab?.panes?.find((p) => p.id === tab.activePaneId) ?? tab?.panes?.[0];
	});
	activeComputer = $derived(
		this.computers?.find((c) => c.id === this.activeComputerId) ?? this.computers?.[0]
	);
	connectedComputers = $derived(
		this.computers.filter((c) => (c.isLocal ? c.status !== 'offline' : c.status === 'connected'))
	);
	hasMultipleConnectedMachines = $derived(this.connectedComputers.length > 1);
	activeTargetCode = $derived(
		`${this.activeWorkspace?.code ?? ''}:${this.activeTab?.code ?? ''}:${this.activePane?.code ?? ''}`
	);
	managingComputer = $derived(
		this.managingComputerId
			? (this.computers.find((c) => c.id === this.managingComputerId) ?? null)
			: null
	);
	agents = $derived.by(() => {
		const list: Agent[] = [];
		for (const ws of this.workspaces) {
			if (ws.id === 'pending') continue;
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
		if (typeof window !== 'undefined') {
			this.loadDismissedOfflineNoticeKeys();
			// Seed per-machine workspace map from cached reload skeleton so bootstrap reconciles in-place
			if (this.initialBootCache?.workspaces?.length) {
				for (const ws of this.workspaces) {
					if (ws.id === 'pending') continue;
					const list = this.machineWorkspaces.get(ws.computerId);
					if (list) list.push(ws);
					else this.machineWorkspaces.set(ws.computerId, [ws]);
				}
			}
			this.syncDisconnectGraceClock();
			void this.connect();
			this.startHostMetricsPoller();
		}
	}

	private loadDismissedOfflineNoticeKeys() {
		if (typeof window === 'undefined') return;
		try {
			const raw =
				window.localStorage.getItem('lattice:dismissed-offline-notices') ||
				window.sessionStorage.getItem('lattice:dismissed-offline-notices');
			if (!raw) return;
			const parsed = JSON.parse(raw);
			if (Array.isArray(parsed)) {
				for (const key of parsed) {
					if (typeof key === 'string' && key) this.dismissedOfflineNoticeKeys.add(key);
				}
			}
		} catch {
			/* ignore */
		}
	}

	private saveDismissedOfflineNoticeKeys() {
		if (typeof window === 'undefined') return;
		const serialized = JSON.stringify(Array.from(this.dismissedOfflineNoticeKeys).slice(-64));
		try {
			window.localStorage.setItem('lattice:dismissed-offline-notices', serialized);
		} catch {
			/* ignore quota errors */
		}
		try {
			window.sessionStorage.setItem('lattice:dismissed-offline-notices', serialized);
		} catch {
			/* ignore */
		}
	}

	isComputerWorkspacesHidden(computerId: string): boolean {
		return Boolean(computerId && computerId !== 'local' && this.hiddenOfflineComputerIds.includes(computerId));
	}

	dismissOfflineWorkspaceNotice(noticeId: string) {
		const target = this.offlineWorkspaceNotices.find((n) => n.id === noticeId);
		if (target && target.kind === 'hidden') {
			const key = `${target.computerId}:${target.disconnectedSince ?? 0}`;
			this.dismissedOfflineNoticeKeys.add(key);
			this.saveDismissedOfflineNoticeKeys();
		}
		const timer = this.offlineNoticeTimers.get(noticeId);
		if (timer) {
			clearTimeout(timer);
			this.offlineNoticeTimers.delete(noticeId);
		}
		this.offlineWorkspaceNotices = this.offlineWorkspaceNotices.filter((n) => n.id !== noticeId);
	}

	private pushOfflineWorkspaceNotice(notice: OfflineWorkspaceNotice, autoDismissMs = 0) {
		// Replace any existing notice for the same computer so we never duplicate pills per machine
		const existingForComp = this.offlineWorkspaceNotices.filter((n) => n.computerId === notice.computerId);
		for (const old of existingForComp) {
			const t = this.offlineNoticeTimers.get(old.id);
			if (t) {
				clearTimeout(t);
				this.offlineNoticeTimers.delete(old.id);
			}
		}
		const filtered = this.offlineWorkspaceNotices.filter((n) => n.computerId !== notice.computerId);
		this.offlineWorkspaceNotices = [notice, ...filtered].slice(0, 4);
		if (autoDismissMs > 0 && typeof window !== 'undefined') {
			const timer = setTimeout(() => {
				this.offlineNoticeTimers.delete(notice.id);
				this.offlineWorkspaceNotices = this.offlineWorkspaceNotices.filter((n) => n.id !== notice.id);
			}, autoDismissMs);
			this.offlineNoticeTimers.set(notice.id, timer);
		}
	}

	private enforceOfflineWorkspaceGrace(now = Date.now()): { anyPendingExpiry: boolean } {
		const prevHidden = new Set(this.hiddenOfflineComputerIds);
		const nextHidden: string[] = [];
		let anyPendingExpiry = false;
		let workspacesEvicted = false;
		const newlyRestoredIds: string[] = [];
		const activeComputerIds = new Set(this.computers.map((c) => c.id));

		for (const comp of this.computers) {
			if (comp.isLocal) continue;
			const ev = evaluateOfflineWorkspaceVisibility(
				comp,
				this.computerDisconnectedSince[comp.id],
				now,
				OFFLINE_WORKSPACE_GRACE_MS
			);

			if (!ev.disconnected) {
				this.seenActiveOrGraceComputerIds.add(comp.id);
				// Machine is back online: clear hidden state, clear stale dismissed keys, and trigger rediscovery
				let clearedDismissed = false;
				for (const key of Array.from(this.dismissedOfflineNoticeKeys)) {
					if (key.startsWith(`${comp.id}:`)) {
						this.dismissedOfflineNoticeKeys.delete(key);
						clearedDismissed = true;
					}
				}
				if (clearedDismissed) this.saveDismissedOfflineNoticeKeys();

				if (prevHidden.has(comp.id)) {
					newlyRestoredIds.push(comp.id);
					this.pushOfflineWorkspaceNotice(
						{
							id: `offline-ws-restored:${comp.id}:${now}`,
							computerId: comp.id,
							label: comp.label,
							kind: 'restored',
							hiddenCount: 0,
							disconnectedSince: null,
							createdAt: now
						},
						4_500
					);
				} else if (
					this.offlineWorkspaceNotices.some((n) => n.computerId === comp.id && n.kind === 'hidden')
				) {
					this.offlineWorkspaceNotices = this.offlineWorkspaceNotices.filter(
						(n) => !(n.computerId === comp.id && n.kind === 'hidden')
					);
				}
				continue;
			}

			if (!ev.hidden) {
				this.seenActiveOrGraceComputerIds.add(comp.id);
				anyPendingExpiry = true;
				continue;
			}

			// Machine has been continuously disconnected >= 10 minutes: hide/evict its workspaces
			nextHidden.push(comp.id);
			const cachedList = this.machineWorkspaces.get(comp.id);
			const visibleCount =
				cachedList?.length ??
				this.workspaces.filter((w) => w.id !== 'pending' && w.computerId === comp.id).length;

			if (this.machineWorkspaces.delete(comp.id)) {
				workspacesEvicted = true;
			}
			if (this.workspaces.some((w) => w.computerId === comp.id)) {
				workspacesEvicted = true;
			}
			this.machineSessionRevs.delete(comp.id);
			const existingPresence = this.remotePresenceClients.get(comp.id);
			if (existingPresence) {
				existingPresence.dispose();
				this.remotePresenceClients.delete(comp.id);
			}

			// Remove stale per-machine DAG entries while offline (rediscovered on reconnect)
			let dagMutated = false;
			const nextDags: Record<string, TaskDag> = {};
			for (const [k, v] of Object.entries(this.paneDags)) {
				if (k.startsWith(`${comp.id}/`)) {
					dagMutated = true;
					continue;
				}
				nextDags[k] = v;
			}
			if (dagMutated) this.paneDags = nextDags;

			const since = ev.disconnectedSince ?? now;
			const episodeKey = `${comp.id}:${since}`;
			const alreadyNotified = this.offlineWorkspaceNotices.some(
				(n) => n.computerId === comp.id && n.kind === 'hidden'
			);
			// Only show a floating top banner if workspaces were actually hidden in this session
			// OR the machine transitioned from online/grace -> hidden during this session.
			// Never spam stale floating banners on cold page load for long-offline machines with 0 workspaces!
			const shouldPopNotice =
				visibleCount > 0 || workspacesEvicted || this.seenActiveOrGraceComputerIds.has(comp.id);
			if (
				shouldPopNotice &&
				(!prevHidden.has(comp.id) || (!alreadyNotified && !this.dismissedOfflineNoticeKeys.has(episodeKey)))
			) {
				if (!this.dismissedOfflineNoticeKeys.has(episodeKey)) {
					this.pushOfflineWorkspaceNotice({
						id: `offline-ws-hidden:${episodeKey}`,
						computerId: comp.id,
						label: comp.label,
						kind: 'hidden',
						hiddenCount: visibleCount,
						disconnectedSince: since,
						createdAt: now
					});
				}
			}
		}

		// Drop notices for removed machines
		if (this.offlineWorkspaceNotices.some((n) => !activeComputerIds.has(n.computerId))) {
			this.offlineWorkspaceNotices = this.offlineWorkspaceNotices.filter((n) =>
				activeComputerIds.has(n.computerId)
			);
		}

		const hiddenChanged =
			nextHidden.length !== this.hiddenOfflineComputerIds.length ||
			nextHidden.some((id, idx) => id !== this.hiddenOfflineComputerIds[idx]);
		if (hiddenChanged) {
			this.hiddenOfflineComputerIds = nextHidden;
		}

		if (workspacesEvicted) {
			this.rebuildMergedWorkspaces(null);
			this.pruneMountedTabs();
		}

		if (newlyRestoredIds.length > 0 && this.bootstrapped) {
			for (const cid of newlyRestoredIds) {
				this.machineSessionRevs.set(cid, -1);
				this.connectRemotePresence(cid, true);
				void this.refreshMachine(cid, { silent: true });
			}
		}

		return { anyPendingExpiry };
	}

	private scheduleBootCacheSave() {
		if (typeof window === 'undefined' || this.pairingRequired || !this.bootstrapped) return;
		if (this.bootCacheTimer) return;
		this.bootCacheTimer = setTimeout(() => {
			this.bootCacheTimer = null;
			try {
				const realWorkspaces = this.workspaces.filter((w) => w.id !== 'pending');
				if (realWorkspaces.length === 0) return;
				window.sessionStorage.setItem(
					'lattice:boot-cache',
					JSON.stringify({
						workspaces: realWorkspaces,
						activeWorkspaceId: this.activeWorkspaceId,
						activeComputerId: this.activeComputerId,
						computers: this.computers,
						hostMetrics: this.hostMetrics
					})
				);
			} catch {
				/* ignore quota errors */
			}
		}, 150);
	}

	private syncDisconnectGraceClock() {
		const now = Date.now();
		let anyFastGrace = false;
		const nextMap: Record<string, number> = { ...this.computerDisconnectedSince };
		let mapChanged = false;
		const seen = new Set<string>();
		for (const c of this.computers) {
			seen.add(c.id);
			const st = c.status ?? 'connected';
			const isDown =
				st === 'reconnecting' || st === 'degraded' || st === 'offline' || (!c.isLocal && c.wsOk === false);
			if (isDown) {
				const resolved = c.isLocal ? (nextMap[c.id] ?? now) : (resolveDisconnectedSince(c, nextMap[c.id], now) ?? now);
				if (nextMap[c.id] !== resolved) {
					nextMap[c.id] = resolved;
					mapChanged = true;
				}
				if ((st === 'reconnecting' || st === 'degraded') && now - resolved < 15_000) {
					anyFastGrace = true;
				}
			} else if (nextMap[c.id]) {
				delete nextMap[c.id];
				mapChanged = true;
			}
		}
		for (const id of Object.keys(nextMap)) {
			if (!seen.has(id)) {
				delete nextMap[id];
				mapChanged = true;
			}
		}
		if (mapChanged) this.computerDisconnectedSince = nextMap;
		const { anyPendingExpiry } = this.enforceOfflineWorkspaceGrace(now);
		const desiredStep = anyFastGrace ? 450 : anyPendingExpiry ? 5_000 : 0;
		if (desiredStep > 0 && typeof window !== 'undefined') {
			if (!this.disconnectClockTimer || this.disconnectClockStepMs !== desiredStep) {
				if (this.disconnectClockTimer) clearInterval(this.disconnectClockTimer);
				this.disconnectClockMs = now;
				this.disconnectClockStepMs = desiredStep;
				this.disconnectClockTimer = setInterval(() => {
					const tickNow = Date.now();
					this.disconnectClockMs = tickNow;
					const { anyPendingExpiry: stillPending } = this.enforceOfflineWorkspaceGrace(tickNow);
					if (!stillPending && this.disconnectClockStepMs >= 5_000 && this.disconnectClockTimer) {
						clearInterval(this.disconnectClockTimer);
						this.disconnectClockTimer = null;
						this.disconnectClockStepMs = 0;
					} else if (this.disconnectClockStepMs < 5_000) {
						// Re-evaluate cadence once initial 15s fast grace passes
						this.syncDisconnectGraceClock();
					}
				}, desiredStep);
			}
		} else if (this.disconnectClockTimer) {
			clearInterval(this.disconnectClockTimer);
			this.disconnectClockTimer = null;
			this.disconnectClockStepMs = 0;
		}
	}

	activeHostMetrics = $derived.by(() => {
		const cid = this.activeWorkspace?.computerId || this.activeComputerId || 'local';
		return this.hostMetrics[cid] || null;
	});

	activeHostDisplayName = $derived.by(() => {
		const cid = this.activeWorkspace?.computerId || this.activeComputerId || 'local';
		const comp = this.computerById(cid);
		const m = this.hostMetrics[cid];
		if (comp?.name) return comp.name;
		if (m?.host) return m.host;
		return comp?.label || 'local';
	});

	activeFullAddress = $derived.by(() => {
		const code = this.activeTargetCode;
		const cid = this.activeWorkspace?.computerId || this.activeComputerId || 'local';
		const comp = this.computerById(cid);
		const prefix = comp?.code || comp?.name || this.hostMetrics[cid]?.host;
		return prefix ? `${prefix}:${code}` : code;
	});

	private hostMetricsFetchedAt = new Map<string, number>();
	private hostMetricsInflight = new Map<string, Promise<void>>();

	async refreshActiveHostMetrics(force = false) {
		if (typeof window === 'undefined' || this.pairingRequired) return;
		if (typeof document !== 'undefined' && (document.hidden || document.visibilityState !== 'visible')) return;
		if (!latticeSettings.data.pcLoadInFooter) return;
		const cid = this.activeWorkspace?.computerId || this.activeComputerId || 'local';
		const comp = this.computerById(cid);
		if (comp && !comp.isLocal && comp.status !== 'connected') return;
		const now = Date.now();
		if (!force) {
			const last = this.hostMetricsFetchedAt.get(cid) ?? 0;
			if (last > 0 && now - last < 8_000) return;
		}
		if (this.hostMetricsInflight.has(cid)) return;
		const req = (async () => {
			try {
				const res = await fetch(`${this.apiPrefixFor(cid)}api/system/metrics`);
				if (!res.ok) return;
				this.hostMetricsFetchedAt.set(cid, Date.now());
				const body = await res.json();
				const prev = this.hostMetrics[cid];
				if (
					prev &&
					prev.host === body.host &&
					prev.cpu_percent === body.cpu_percent &&
					prev.memory_percent === body.memory_percent &&
					prev.disk_percent === body.disk_percent
				) {
					return;
				}
				this.hostMetrics = {
					...this.hostMetrics,
					[cid]: {
						host: String(body.host || comp?.name || comp?.label || 'local'),
						label: body.label,
						cpu_percent: typeof body.cpu_percent === 'number' ? body.cpu_percent : null,
						memory_percent: typeof body.memory_percent === 'number' ? body.memory_percent : null,
						disk_percent: typeof body.disk_percent === 'number' ? body.disk_percent : null
					}
				};
				this.scheduleBootCacheSave();
			} catch {
				/* silent */
			} finally {
				this.hostMetricsInflight.delete(cid);
			}
		})();
		this.hostMetricsInflight.set(cid, req);
		return req;
	}

	private startHostMetricsPoller() {
		if (typeof window === 'undefined' || this.hostMetricsTimer) return;
		const cid = this.activeWorkspace?.computerId || this.activeComputerId || 'local';
		const hasBootCachedMetrics = Boolean(this.hostMetrics[cid]);
		if (hasBootCachedMetrics) {
			setTimeout(() => {
				void this.refreshActiveHostMetrics();
			}, 1500);
		} else {
			void this.refreshActiveHostMetrics();
		}
		this.hostMetricsTimer = setInterval(() => {
			if (typeof document !== 'undefined' && (document.hidden || document.visibilityState !== 'visible')) {
				return;
			}
			void this.refreshActiveHostMetrics();
		}, 10_000);
	}

	private nextId(prefix: string): string {
		this.seq += 1;
		return `${prefix}-${Date.now()}-${this.seq}`;
	}

	nodePolicies = $state<Record<string, Record<string, boolean>>>({});
	private nodePoliciesFetchedAt = 0;
	private nodePoliciesInFlight: Promise<void> | null = null;

	computerById(computerId: string): Computer | undefined {
		return this.computers.find((c) => c.id === computerId);
	}

	getNodePolicy(computerId?: string): Record<string, boolean> | null {
		const cid = computerId || 'local';
		if (this.nodePolicies[cid]) return this.nodePolicies[cid];
		const comp = this.computerById(cid);
		if (comp?.machineId && this.nodePolicies[comp.machineId]) {
			return this.nodePolicies[comp.machineId];
		}
		return null;
	}

	isFeatureAllowed(computerId: string | undefined, key: string): boolean {
		const pol = this.getNodePolicy(computerId);
		if (!pol || typeof pol[key] !== 'boolean') return true;
		return pol[key];
	}

	recordPolicyDenied(computerId: string | undefined, policyKey: string): void {
		if (!policyKey) return;
		const cid = computerId || 'local';
		const prev = this.nodePolicies[cid] || {};
		const next: Record<string, Record<string, boolean>> = {
			...this.nodePolicies,
			[cid]: { ...prev, [policyKey]: false }
		};
		const comp = this.computerById(cid);
		if (comp?.machineId) {
			next[comp.machineId] = { ...(this.nodePolicies[comp.machineId] || {}), [policyKey]: false };
		}
		this.nodePolicies = next;
	}

	applyPolicyOverview(
		nodes: Array<{
			id?: string;
			machine_id?: string | null;
			online?: boolean;
			policy?: Record<string, boolean> | null;
			entries?: Array<{ key?: string; enabled?: boolean }>;
		}>
	): void {
		if (!Array.isArray(nodes)) return;
		const next: Record<string, Record<string, boolean>> = { ...this.nodePolicies };
		for (const node of nodes) {
			if (!node || !node.id || node.online === false) continue;
			const map: Record<string, boolean> = {};
			if (node.policy && typeof node.policy === 'object') {
				for (const [k, v] of Object.entries(node.policy)) {
					if (typeof v === 'boolean') map[k] = v;
				}
			}
			if (Array.isArray(node.entries)) {
				for (const e of node.entries) {
					if (e && typeof e.key === 'string' && typeof e.enabled === 'boolean' && !(e.key in map)) {
						map[e.key] = e.enabled;
					}
				}
			}
			if (Object.keys(map).length > 0) {
				next[node.id] = map;
				if (node.machine_id) next[node.machine_id] = map;
			}
		}
		this.nodePolicies = next;
		this.nodePoliciesFetchedAt = Date.now();
	}

	async refreshNodePolicies(force = false): Promise<void> {
		if (!force && this.nodePoliciesFetchedAt > 0 && Date.now() - this.nodePoliciesFetchedAt < 15_000) {
			return;
		}
		if (this.nodePoliciesInFlight) return this.nodePoliciesInFlight;
		this.nodePoliciesInFlight = (async () => {
			try {
				const res = await fetch('/api/policy/overview', { cache: 'no-store' });
				if (!res.ok) return;
				const body = (await res.json().catch(() => ({}))) as {
					nodes?: Array<{
						id?: string;
						machine_id?: string | null;
						online?: boolean;
						policy?: Record<string, boolean> | null;
						entries?: Array<{ key?: string; enabled?: boolean }>;
					}>;
				};
				if (Array.isArray(body.nodes)) {
					this.applyPolicyOverview(body.nodes);
				}
			} catch {
				/* non-fatal background policy refresh */
			} finally {
				this.nodePoliciesInFlight = null;
			}
		})();
		return this.nodePoliciesInFlight;
	}

	scopeWorkspaceId(computerId: string, rawWorkspaceId: string): string {
		if (!computerId || computerId === 'local') return rawWorkspaceId;
		return `${computerId}/${rawWorkspaceId}`;
	}

	scopePaneId(computerId: string, rawSeatId: string): string {
		if (!computerId || computerId === 'local') return rawSeatId;
		return `${computerId}/${rawSeatId}`;
	}

	parsePaneKey(paneKey: string): { computerId: string; seatId: string } {
		const loc = this.findPaneLocation(paneKey);
		if (loc) {
			return { computerId: loc.ws.computerId, seatId: loc.pane.seat || loc.pane.id };
		}
		const slash = paneKey.indexOf('/');
		if (slash > 0) {
			const prefix = paneKey.slice(0, slash);
			if (this.computers.some((c) => c.id === prefix)) {
				return { computerId: prefix, seatId: paneKey.slice(slash + 1) };
			}
		}
		return { computerId: this.activeWorkspace?.computerId || this.activeComputerId || 'local', seatId: paneKey };
	}

	apiPrefixFor(computerId?: string): string {
		if (!computerId || computerId === 'local') return '/';
		return `/api/machines/${encodeURIComponent(computerId)}/`;
	}

	apiPrefix(): string {
		const cid = this.activeWorkspace?.computerId || this.activeComputerId || 'local';
		return this.apiPrefixFor(cid);
	}

	private async rpcFor(
		computerId: string,
		method: string,
		params: Record<string, unknown> = {},
		signal?: AbortSignal
	) {
		const timeoutSig = AbortSignal.timeout(10_000);
		const combinedSignal = signal ? AbortSignal.any([signal, timeoutSig]) : timeoutSig;
		const res = await fetch(`${this.apiPrefixFor(computerId)}api/rpc`, {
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

	private async rpc(method: string, params: Record<string, unknown> = {}, signal?: AbortSignal) {
		const cid = this.activeWorkspace?.computerId || this.activeComputerId || 'local';
		return this.rpcFor(cid, method, params, signal);
	}

	private noteMachineBootId(computerId: string, bootId: unknown) {
		if (typeof bootId !== 'string' || !bootId) return;
		const cid = computerId || 'local';
		const prev = this.machineBootIds.get(cid);
		if (prev && prev !== bootId) {
			// Daemon/web server restarted: reset monotonic rev floor so fresh snapshots are never dropped!
			this.machineSessionRevs.set(cid, -1);
			if (cid === 'local') this.lastSessionRev = -1;
		}
		this.machineBootIds.set(cid, bootId);
	}

	private startSseFallback() {
		if (typeof window === 'undefined' || typeof EventSource === 'undefined' || this.pairingRequired) return;
		if (this.sseFallback) return;
		try {
			const es = new EventSource('/api/events');
			this.sseFallback = es;
			es.onmessage = (ev) => {
				try {
					const msg = JSON.parse(ev.data);
					if (!msg || typeof msg !== 'object') return;
					if (msg.boot_id) this.noteMachineBootId('local', msg.boot_id);
					if (msg.kind === 'connected') {
						if (msg.machines) this.applyComputersPayload(msg.machines);
					} else if (msg.kind === 'machines_catalog' && msg.catalog) {
						this.applyComputersPayload(msg.catalog);
					} else if (msg.kind === 'machine_states' && msg.machines) {
						this.applyServerMachineStates(msg.machines);
					} else if (msg.kind === 'preferences_updated' && (msg.settings || msg.preferences)) {
						latticeSettings.applyRemotePreferences(
							msg.settings || msg.preferences,
							msg.revision,
							msg.device_id
						);
					} else if (msg.kind === 'devices_update') {
						if (this.devicesModalOpen) void this.loadEnrolledDevices();
					} else if (msg.kind === 'usage_update' && msg.usage && Array.isArray(msg.usage.providers)) {
						this.applyUsageReport('local', msg.usage as UsageReport);
					} else if (msg.kind === 'presence' && Array.isArray(msg.viewers)) {
						this.viewers = msg.viewers;
					} else if (msg.kind === 'agent_statuses' && msg.statuses) {
						this.applyServerAgentStatuses(msg.statuses, false, 'local');
					} else if (msg.doc && Array.isArray(msg.doc.workspaces)) {
						const rev = typeof msg.rev === 'number' ? msg.rev : -1;
						if (rev >= 0 && rev <= this.lastSessionRev) return;
						if (rev >= 0) this.setMachineRev('local', rev);
						this.applySessionDocFor('local', msg.doc, null);
						for (const fn of Array.from(this.sessionRevWaiters)) fn();
					}
				} catch {
					/* ignore malformed SSE frame */
				}
			};
		} catch {
			this.sseFallback = null;
		}
	}

	private stopSseFallback() {
		if (!this.sseFallback) return;
		try {
			this.sseFallback.close();
		} catch {
			/* ignore */
		}
		this.sseFallback = null;
	}

	private getMachineRev(computerId: string): number {
		if (!computerId || computerId === 'local') return this.lastSessionRev;
		return this.machineSessionRevs.get(computerId) ?? -1;
	}

	private setMachineRev(computerId: string, rev: number) {
		if (rev < 0) return;
		if (!computerId || computerId === 'local') {
			this.lastSessionRev = rev;
		}
		this.machineSessionRevs.set(computerId || 'local', rev);
	}

	private isPresenceOpenFor(computerId: string): boolean {
		if (!computerId || computerId === 'local') return Boolean(this.presenceClient?.isOpen);
		return Boolean(this.remotePresenceClients.get(computerId)?.isOpen);
	}

	private resumeWakeCleanup: (() => void) | null = null;
	private resumeLastHiddenAt = 0;
	private resumeLastSyncAt = 0;

	/**
	 * Ovis-inspired browser resume & OS sleep/wake coordinator:
	 * when the user returns to the tab after minutes/hours away or after laptop sleep,
	 * immediately wake local + remote presence WebSockets, re-sync machine states,
	 * and refresh live sessions so zero manual page reload is ever needed.
	 */
	private setupResumeWakeCoordinator() {
		if (typeof window === 'undefined' || this.resumeWakeCleanup) return;
		const WAKE_JUMP_MS = 12_000;
		const AWAY_RESYNC_MS = 6_000;
		const MIN_SYNC_GAP_MS = 2_000;
		let lastTickAt = Date.now();

		const triggerResume = (reason: 'visibility' | 'pageshow' | 'online' | 'wake-jump', forceRefresh: boolean) => {
			if (this.pairingRequired || !this.bootstrapped) return;
			const now = Date.now();
			const throttled = now - this.resumeLastSyncAt < MIN_SYNC_GAP_MS;
			if (!throttled) this.resumeLastSyncAt = now;

			// 1. Immediately wake local and all connected remote presence sockets
			this.presenceClient?.wake(true);
			for (const client of this.remotePresenceClients.values()) {
				client.wake(true);
			}

			// 2. Refresh machine catalog & sessions silently when returning from sleep/away/offline
			if (forceRefresh && !throttled) {
				void this.loadComputers().then(() => {
					this.syncRemoteMachines();
					void this.refreshMachine('local', { silent: true });
					for (const comp of this.computers) {
						if (!comp.isLocal && comp.status === 'connected' && comp.wsOk !== false) {
							void this.refreshMachine(comp.id, { silent: true });
						}
					}
					void this.refreshActiveHostMetrics(true);
				});
			} else if (reason === 'visibility' && !this.presenceClient?.isOpen && !throttled) {
				void this.refreshMachine('local', { silent: true });
			}
		};

		const onVisibility = () => {
			if (document.visibilityState !== 'visible') {
				this.resumeLastHiddenAt = Date.now();
				return;
			}
			const awayMs = this.resumeLastHiddenAt > 0 ? Date.now() - this.resumeLastHiddenAt : 0;
			this.resumeLastHiddenAt = 0;
			triggerResume('visibility', awayMs >= AWAY_RESYNC_MS);
		};
		const onPageShow = (ev: PageTransitionEvent) => {
			if (ev.persisted || document.visibilityState === 'visible') {
				triggerResume('pageshow', Boolean(ev.persisted));
			}
		};
		const onOnline = () => {
			triggerResume('online', true);
		};

		const tickTimer = setInterval(() => {
			const now = Date.now();
			const elapsed = now - lastTickAt;
			lastTickAt = now;
			if (elapsed > WAKE_JUMP_MS) {
				triggerResume('wake-jump', true);
			}
		}, 5_000);

		document.addEventListener('visibilitychange', onVisibility);
		window.addEventListener('pageshow', onPageShow);
		window.addEventListener('online', onOnline);
		this.resumeWakeCleanup = () => {
			clearInterval(tickTimer);
			document.removeEventListener('visibilitychange', onVisibility);
			window.removeEventListener('pageshow', onPageShow);
			window.removeEventListener('online', onOnline);
		};
	}

	private ensureFallbackRefreshLoop() {
		// Zero-polling push drives all live updates via /ws/presence (`session_snapshot`).
		// Only poll as a degraded-WS fallback if a presence WebSocket is offline.
		if (!this.refreshInterval) {
			this.refreshInterval = setInterval(() => {
				if (!this.presenceClient?.isOpen) {
					void this.refreshMachine('local', { silent: true });
				}
				for (const comp of this.computers) {
					if (comp.isLocal || comp.status !== 'connected') continue;
					if (!this.remotePresenceClients.get(comp.id)?.isOpen) {
						void this.refreshMachine(comp.id, { silent: true });
					}
				}
			}, 30000);
		}
	}

	/**
	 * Avoid redundant HTTP `session.get` double-fetches after mutations:
	 * `/ws/presence` (local and per-remote-machine) pushes the authoritative `session_snapshot` in ~2ms.
	 * Falls back cleanly to `refreshMachine(computerId)` if push does not arrive within 100ms.
	 */
	private async syncAfterMutation(prevRev: number, computerId = 'local') {
		const cid = computerId || 'local';
		if (!this.isPresenceOpenFor(cid)) {
			await this.refreshMachine(cid, { silent: true });
			return;
		}
		if (this.getMachineRev(cid) > prevRev) return;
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
				if (this.getMachineRev(cid) > prevRev) done();
			};
			const timer = setTimeout(done, cid === 'local' ? 80 : 180);
			this.sessionRevWaiters.add(onRev);
		});
		if (this.getMachineRev(cid) <= prevRev) {
			await this.refreshMachine(cid, { silent: true });
		}
	}

	private lockForEnrollment(auth?: AuthMeState | null) {
		if (auth) this.authState = auth;
		this.pairingRequired = true;
		this.authChecked = true;
		this.bootstrapped = false;
		this.presenceClient?.dispose();
		this.presenceClient = null;
		this.stopSseFallback();
		for (const client of this.remotePresenceClients.values()) {
			client.dispose();
		}
		this.remotePresenceClients.clear();
		if (this.refreshInterval) {
			clearInterval(this.refreshInterval);
			this.refreshInterval = null;
		}
		if (this.resumeWakeCleanup) {
			this.resumeWakeCleanup();
			this.resumeWakeCleanup = null;
		}
		this.workspaces = [blankWorkspace()];
		this.activeWorkspaceId = 'pending';
		this.activeTabId = 'pending';
		this.activePaneId = 'pending';
		this.viewers = [];
		this.enrolledDevices = [];
		this.settingsModalOpen = false;
		this.devicesModalOpen = false;
		this.managingComputerId = null;
		this.paletteOpen = false;
		try {
			window.sessionStorage.removeItem('lattice:boot-cache');
		} catch {
			/* ignore */
		}
	}

	async connect() {
		stripPairParamFromUrl();

		// Single-RTT fast bootstrap (auth + stripped session + cached machines + viewers in 1 compressed call!)
		let bootstrapped = false;
		try {
			const res = await fetch('/api/bootstrap', { cache: 'no-store' });
			if (res.status === 401) {
				const body = (await res.json().catch(() => ({}))) as { auth?: AuthMeState };
				if (body.auth) {
					this.lockForEnrollment(body.auth);
					return;
				}
				const checked = await this.checkAuth();
				if (this.pairingRequired || !checked?.authenticated) {
					this.lockForEnrollment(checked);
					return;
				}
			} else if (res.ok) {
				const boot = (await res.json()) as {
					auth?: AuthMeState;
					boot_id?: string;
					rev?: number;
					device_settings?: {
						device_id?: string | null;
						revision?: number;
						settings?: Record<string, unknown>;
					};
					storage?: import('$lib/types').WebStorageInfo;
					session?: SessionDoc;
					viewers?: PresenceViewer[];
					watches?: WatchRecord[];
					watchKills?: WatchKillRecord[];
					watchesEnabled?: boolean;
					secretPrompts?: SecretPromptItem[];
					usage?: UsageReport;
					machines?: { local?: { label?: string }; machines?: Array<Record<string, unknown>> };
				};
				if (boot.auth) {
					this.authState = boot.auth;
					this.pairingRequired = Boolean(boot.auth.pairing_required && !boot.auth.authenticated);
					if (this.pairingRequired) {
						this.lockForEnrollment(boot.auth);
						return;
					}
				}
				if (boot.storage) {
					this.storageInfo = boot.storage;
				}
				if (boot.device_settings) {
					latticeSettings.hydrateFromServer(boot.device_settings);
					this.terminalFontSize = latticeSettings.data.terminalFontSize;
				}
				if (boot.boot_id) {
					this.noteMachineBootId('local', boot.boot_id);
				}
				if (boot.machines) {
					this.applyComputersPayload(boot.machines);
				}
				if (boot.session) {
					if (typeof boot.rev === 'number') this.setMachineRev('local', boot.rev);
					this.applySessionDocFor('local', boot.session, null);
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
				if (Array.isArray(boot.secretPrompts)) {
					this.applySecretPrompts('local', boot.secretPrompts);
				}
				if (boot.usage && Array.isArray(boot.usage.providers)) {
					this.applyUsageReport('local', boot.usage);
				}
				bootstrapped = true;
			}
		} catch {
			/* fall through to legacy multi-step connect */
		}

		if (!bootstrapped) {
			const checked = await this.checkAuth();
			if (this.pairingRequired || (checked && !checked.authenticated)) {
				this.lockForEnrollment(checked);
				return;
			}
			await latticeSettings.pullDeviceSettings(true);
			this.terminalFontSize = latticeSettings.data.terminalFontSize;
			await this.loadComputers();
			await this.refresh();
		} else if (this.computers.length === 0) {
			// Only fetch /api/machines if /api/bootstrap did not already provide the catalog!
			void this.loadComputers();
		}

		this.authChecked = true;
		this.pairingUnconfirmed = false;
		this.bootstrapped = true;
		this.scheduleBootCacheSave();
		initAgentChimeAudio();
		this.connectPresence();
		// Defer remote machine presence WSs slightly so local `/ws/presence` and local active
		// `/ws/raw` terminals ALWAYS complete their RFC 6455 handshakes first (~25ms) without
		// ever being queued behind a slow remote Tailcat/SSH upgrade!
		setTimeout(() => {
			this.syncRemoteMachines();
		}, 450);
		this.ensureFallbackRefreshLoop();
		this.setupResumeWakeCoordinator();
	}

	async checkAuth(): Promise<AuthMeState | null> {
		try {
			const res = await fetch('/api/auth/me', { cache: 'no-store' });
			if (!res.ok) return null;
			const body = (await res.json()) as AuthMeState;
			this.authState = body;
			this.pairingRequired = Boolean(body.pairing_required && !body.authenticated);
			this.authChecked = true;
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
				if (snap.state === 'open') {
					this.stopSseFallback();
				} else if (snap.state === 'reconnecting' || snap.state === 'offline') {
					this.startSseFallback();
				}
			},
			onOpen: ({ reconnected }) => {
				this.stopSseFallback();
				this.publishPresenceView(true);
				if (reconnected) {
					this.lastSessionRev = -1;
					this.machineSessionRevs.set('local', -1);
					// Resync computers + active workspace state after any connection outage
					void this.loadComputers();
					void this.refresh({ silent: true });
				}
			},
			onMessage: (raw) => {
				try {
					const msg = JSON.parse(raw);
					if (msg.type === 'hello' && msg.self) {
						if (msg.bootId) this.noteMachineBootId('local', msg.bootId);
						this.selfPresence = msg.self;
						savePresenceIdentity(msg.self.sessionId, msg.self.name);
						if (Array.isArray(msg.viewers)) {
							this.viewers = msg.viewers;
						}
						if (msg.statuses && typeof msg.statuses === 'object') {
							this.applyServerAgentStatuses(msg.statuses, true);
						}
						if (msg.machinesCatalog && typeof msg.machinesCatalog === 'object') {
							this.applyComputersPayload(msg.machinesCatalog);
						} else if (msg.machines && typeof msg.machines === 'object') {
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
						if (Array.isArray(msg.secretPrompts)) {
							this.applySecretPrompts('local', msg.secretPrompts);
						}
						if (msg.usage && Array.isArray(msg.usage.providers)) {
							this.applyUsageReport('local', msg.usage as UsageReport);
						}
						this.publishPresenceView(true);
					} else if (msg.type === 'machines_catalog' && msg.catalog && typeof msg.catalog === 'object') {
						this.applyComputersPayload(msg.catalog);
					} else if (msg.type === 'devices_update') {
						if (this.devicesModalOpen) {
							void this.loadEnrolledDevices();
						}
					} else if (msg.type === 'usage_update' && msg.usage && Array.isArray(msg.usage.providers)) {
						this.applyUsageReport('local', msg.usage as UsageReport);
					} else if (msg.type === 'watches_update') {
						if (Array.isArray(msg.watches)) this.watches = msg.watches;
						if (Array.isArray(msg.kills)) this.watchKills = msg.kills;
						if (typeof msg.global_enabled === 'boolean') {
							this.watchesGlobalEnabled = msg.global_enabled;
						}
					} else if (msg.type === 'secret_prompts_update') {
						this.applySecretPrompts('local', Array.isArray(msg.prompts) ? msg.prompts : []);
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
						if (msg.bootId) this.noteMachineBootId('local', msg.bootId);
						const rev = typeof msg.rev === 'number' ? msg.rev : -1;
						if (rev >= 0 && rev <= this.lastSessionRev) return;
						if (rev >= 0) this.setMachineRev('local', rev);
						if (this.activeComputer.isLocal) {
							this.activeComputerError = null;
						}
						this.applySessionDocFor('local', msg.doc, msg.focus || null);
						for (const fn of Array.from(this.sessionRevWaiters)) fn();
					}
				} catch {
					/* ignore malformed presence frame */
				}
			},
			onClose: ({ code }) => {
				if (code === 1008) {
					void this.checkAuth().then((checked) => {
						this.lockForEnrollment(
							checked ?? {
								authenticated: false,
								via: null,
								device: null,
								gate_closed: true,
								pairing_required: true,
								revoked: true
							}
						);
					});
				}
			}
		});
		this.presenceClient.connect();
	}

	syncRemoteMachines() {
		if (typeof window === 'undefined' || this.pairingRequired) return;
		const validRemoteIds = new Set(this.computers.filter((c) => !c.isLocal).map((c) => c.id));
		let prunedAny = false;
		for (const [cid, client] of Array.from(this.remotePresenceClients.entries())) {
			if (!validRemoteIds.has(cid)) {
				client.dispose();
				this.remotePresenceClients.delete(cid);
				this.machineSessionRevs.delete(cid);
				this.machineBootIds.delete(cid);
				if (this.machineWorkspaces.delete(cid)) prunedAny = true;
			}
		}
		for (const cid of Array.from(this.machineWorkspaces.keys())) {
			if (cid !== 'local' && !validRemoteIds.has(cid)) {
				this.machineWorkspaces.delete(cid);
				this.machineSessionRevs.delete(cid);
				this.machineBootIds.delete(cid);
				prunedAny = true;
			}
		}
		// Prune stale per-machine DAGs & usage reports for removed computers
		if (prunedAny) {
			const nextDags: Record<string, TaskDag> = {};
			for (const [k, v] of Object.entries(this.paneDags)) {
				const slash = k.indexOf('/');
				if (slash !== -1 && !validRemoteIds.has(k.slice(0, slash))) continue;
				nextDags[k] = v;
			}
			this.paneDags = nextDags;
			const nextUsage = { ...this.usageByComputer };
			for (const cid of Object.keys(nextUsage)) {
				if (cid !== 'local' && !validRemoteIds.has(cid)) delete nextUsage[cid];
			}
			this.usageByComputer = nextUsage;
			this.rebuildMergedWorkspaces(null);
			this.pruneMountedTabs();
		}
		for (const comp of this.computers) {
			if (comp.isLocal) continue;
			if (comp.status === 'connected' && comp.wsOk !== false) {
				this.connectRemotePresence(comp.id);
				if (!this.machineWorkspaces.has(comp.id)) {
					void this.refreshMachine(comp.id, { silent: true });
				}
			} else if (comp.status === 'offline' || comp.status === 'degraded' || comp.wsOk === false) {
				const existing = this.remotePresenceClients.get(comp.id);
				if (existing) {
					existing.dispose();
					this.remotePresenceClients.delete(comp.id);
				}
			}
		}
	}

	private connectRemotePresence(computerId: string, forceWake = false) {
		if (typeof window === 'undefined' || !computerId || computerId === 'local') return;
		const existing = this.remotePresenceClients.get(computerId);
		if (existing) {
			// Never bounce an open socket or reset exponential backoff on routine catalog/metrics broadcasts.
			if (forceWake && !existing.isOpen) existing.wake(true);
			return;
		}
		const client = new ResilientWebSocket({
			getUrl: () => {
				const saved = loadPresenceIdentity();
				const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
				const params = new URLSearchParams();
				if (saved.sessionId) params.set('session', saved.sessionId);
				if (saved.name) params.set('name', saved.name);
				const prefix = this.apiPrefixFor(computerId).replace(/^\//, '');
				return `${proto}//${location.host}/${prefix}ws/presence${params.toString() ? `?${params.toString()}` : ''}`;
			},
			// Use gentler background retry backoff (2s..30s) so a slow/unreachable remote host's
			// presence WS never repeatedly locks Chromium's per-origin WebSocket handshake queue.
			isVisible: () => false,
			supportsPing: true,
			onOpen: ({ reconnected }) => {
				if (reconnected) {
					this.machineSessionRevs.set(computerId, -1);
				}
				if (reconnected || !this.machineWorkspaces.has(computerId)) {
					void this.refreshMachine(computerId, { silent: true });
				}
			},
			onMessage: (raw) => {
				try {
					const msg = JSON.parse(raw);
					if (msg.type === 'hello') {
						if (msg.bootId) this.noteMachineBootId(computerId, msg.bootId);
						if (msg.statuses && typeof msg.statuses === 'object') {
							this.applyServerAgentStatuses(msg.statuses, true, computerId);
						}
						if (msg.paneDags && typeof msg.paneDags === 'object') {
							const merged = { ...this.paneDags };
							for (const [sid, dag] of Object.entries(msg.paneDags as Record<string, TaskDag>)) {
								merged[this.scopePaneId(computerId, sid)] = dag;
							}
							this.paneDags = merged;
						}
						if (msg.usage && Array.isArray(msg.usage.providers)) {
							this.applyUsageReport(computerId, msg.usage as UsageReport);
						}
						if (Array.isArray(msg.secretPrompts)) {
							this.applySecretPrompts(computerId, msg.secretPrompts);
						}
					} else if (msg.type === 'secret_prompts_update') {
						this.applySecretPrompts(computerId, Array.isArray(msg.prompts) ? msg.prompts : []);
					} else if (msg.type === 'usage_update' && msg.usage && Array.isArray(msg.usage.providers)) {
						this.applyUsageReport(computerId, msg.usage as UsageReport);
					} else if (msg.type === 'pane_dag_update' && msg.seat_id) {
						const scopedKey = this.scopePaneId(computerId, String(msg.seat_id));
						if (msg.dag) {
							this.paneDags = { ...this.paneDags, [scopedKey]: msg.dag };
						} else {
							const next = { ...this.paneDags };
							delete next[scopedKey];
							this.paneDags = next;
						}
					} else if (msg.type === 'agent_statuses' && msg.statuses && typeof msg.statuses === 'object') {
						this.applyServerAgentStatuses(msg.statuses, false, computerId);
					} else if (msg.type === 'agent_notification' && msg.notification) {
						this.receivePushedNotification(msg.notification, computerId);
					} else if (msg.type === 'session_snapshot' && msg.doc && Array.isArray(msg.doc.workspaces)) {
						if (msg.bootId) this.noteMachineBootId(computerId, msg.bootId);
						const rev = typeof msg.rev === 'number' ? msg.rev : -1;
						const curRev = this.getMachineRev(computerId);
						if (rev >= 0 && rev <= curRev) return;
						if (rev >= 0) this.setMachineRev(computerId, rev);
						if (this.activeComputerId === computerId) {
							this.activeComputerError = null;
						}
						this.applySessionDocFor(computerId, msg.doc, null);
						for (const fn of Array.from(this.sessionRevWaiters)) fn();
					}
				} catch {
					/* ignore malformed remote presence frame */
				}
			}
		});
		this.remotePresenceClients.set(computerId, client);
		client.connect();
	}

	applySecretPrompts(computerId: string, prompts: SecretPromptItem[]) {
		const cid = computerId || 'local';
		const normalized = (Array.isArray(prompts) ? prompts : []).map((p) => ({
			...p,
			computerId: cid
		}));
		this.secretPromptsByComputer = {
			...this.secretPromptsByComputer,
			[cid]: normalized
		};
	}

	get secretPrompts(): SecretPromptItem[] {
		const out: SecretPromptItem[] = [];
		for (const list of Object.values(this.secretPromptsByComputer)) {
			if (Array.isArray(list)) out.push(...list);
		}
		out.sort((a, b) => (a.created_at || 0) - (b.created_at || 0));
		return out;
	}

	async respondSecretPrompt(
		prompt: SecretPromptItem,
		action: 'submit' | 'cancel',
		secret?: string
	): Promise<{ ok: boolean; status?: string; error?: string }> {
		const cid = prompt.computerId || 'local';
		const prefix = this.apiPrefixFor(cid);
		const url = `${prefix}api/secret-prompts/${encodeURIComponent(prompt.id)}/respond`;
		const body = action === 'submit' ? { action: 'submit', secret: secret ?? '' } : { action: 'cancel' };
		const res = await fetch(url, {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			cache: 'no-store',
			body: JSON.stringify(body)
		});
		const data = (await res.json().catch(() => ({}))) as {
			ok?: boolean;
			status?: string;
			error?: string;
		};
		if (!res.ok || !data.ok) {
			if (res.status === 404) {
				const cur = this.secretPromptsByComputer[cid] || [];
				this.applySecretPrompts(
					cid,
					cur.filter((p) => p.id !== prompt.id)
				);
			}
			return { ok: false, error: data.error || `HTTP ${res.status}` };
		}
		const cur = this.secretPromptsByComputer[cid] || [];
		this.applySecretPrompts(
			cid,
			cur.filter((p) => p.id !== prompt.id)
		);
		return { ok: true, status: data.status };
	}

	applyUsageReport(computerId: string, report: UsageReport) {
		const cid = computerId || 'local';
		const prev = this.usageByComputer[cid];
		// Never overwrite a warm report containing providers with an empty cold-boot snapshot
		if (
			prev &&
			prev.providers.length > 0 &&
			report.providers.length === 0 &&
			report.installed_harnesses.length === 0
		) {
			return;
		}
		this.usageByComputer = { ...this.usageByComputer, [cid]: report };
		if (this.usageErrorByComputer[cid]) {
			this.usageErrorByComputer = { ...this.usageErrorByComputer, [cid]: null };
		}
	}

	async refreshUsage(computerId?: string, forceRefresh = false): Promise<UsageReport | null> {
		const cid = computerId || this.activeWorkspace?.computerId || this.activeComputerId || 'local';
		if (this.usageRefreshing[cid]) return this.usageByComputer[cid] ?? null;
		this.usageRefreshing = { ...this.usageRefreshing, [cid]: true };
		this.usageErrorByComputer = { ...this.usageErrorByComputer, [cid]: null };
		try {
			const prefix = this.apiPrefixFor(cid);
			const url = `${prefix}api/usage${forceRefresh ? '?refresh=1' : ''}`;
			const res = await fetch(url, { cache: 'no-store', signal: AbortSignal.timeout(25_000) });
			if (!res.ok) throw new Error(`HTTP ${res.status}`);
			const data = (await res.json()) as UsageReport;
			this.applyUsageReport(cid, data);
			return data;
		} catch (err) {
			this.usageErrorByComputer = {
				...this.usageErrorByComputer,
				[cid]: err instanceof Error ? err.message : 'Unable to read usage metrics'
			};
			return this.usageByComputer[cid] ?? null;
		} finally {
			this.usageRefreshing = { ...this.usageRefreshing, [cid]: false };
		}
	}

	ensureUsageWarm(computerId?: string) {
		const cid = computerId || this.activeWorkspace?.computerId || this.activeComputerId || 'local';
		const cur = this.usageByComputer[cid];
		if (!cur || (cur.providers.length === 0 && cur.installed_harnesses.length === 0)) {
			void this.refreshUsage(cid, false);
		}
	}

	async refreshAllConnectedUsage(forceRefresh = false): Promise<void> {
		const hosts = this.computers.filter((c) => c.isLocal || c.status === 'connected');
		const ids = hosts.length > 0 ? hosts.map((h) => h.id) : ['local'];
		await Promise.allSettled(ids.map((id) => this.refreshUsage(id, forceRefresh)));
	}

	async fetchDagTemplates(paneKey?: string) {
		const res = await this.searchDagTemplates(paneKey || 'local', { limit: 10, offset: 0 });
		this.dagTemplates = res.templates;
		return res;
	}

	async searchDagTemplates(
		paneKey: string,
		opts: { query?: string; limit?: number; offset?: number; tag?: string; refresh?: boolean } = {}
	): Promise<{
		templates: DagTemplateSummary[];
		total: number;
		library_total: number;
		offset: number;
		limit: number;
		has_more: boolean;
		query: string;
		templates_dir?: string;
		took_ms?: number;
	}> {
		const { computerId } = this.parsePaneKey(paneKey);
		const limit = Math.max(1, Math.min(100, opts.limit ?? 10));
		const offset = Math.max(0, opts.offset ?? 0);
		const query = (opts.query ?? '').trim();
		try {
			const res = await this.rpcFor(computerId, 'dag.templates', {
				query,
				limit,
				offset,
				...(opts.tag ? { tag: opts.tag } : {}),
				...(opts.refresh ? { refresh: true } : {})
			});
			const list: DagTemplateSummary[] = Array.isArray(res?.templates) ? res.templates : [];
			// Backwards-compatible client-side cap if a remote host runs an older daemon returning an unpaginated list
			if (typeof res?.total !== 'number') {
				const qLower = query.toLowerCase();
				const filtered = qLower
					? list.filter(
							(t) =>
								t.id.toLowerCase().includes(qLower) ||
								(t.title || '').toLowerCase().includes(qLower) ||
								(t.description || '').toLowerCase().includes(qLower) ||
								(t.tags || []).some((tg) => tg.toLowerCase().includes(qLower))
						)
					: list;
				const sliced = filtered.slice(offset, offset + limit);
				return {
					templates: sliced,
					total: filtered.length,
					library_total: list.length,
					offset,
					limit,
					has_more: offset + sliced.length < filtered.length,
					query
				};
			}
			return {
				templates: list,
				total: res.total,
				library_total: typeof res.library_total === 'number' ? res.library_total : res.total,
				offset: typeof res.offset === 'number' ? res.offset : offset,
				limit: typeof res.limit === 'number' ? res.limit : limit,
				has_more: Boolean(res.has_more),
				query: typeof res.query === 'string' ? res.query : query,
				templates_dir: typeof res.templates_dir === 'string' ? res.templates_dir : '',
				took_ms: typeof res.took_ms === 'number' ? res.took_ms : undefined
			};
		} catch {
			return {
				templates: [],
				total: 0,
				library_total: 0,
				offset,
				limit,
				has_more: false,
				query
			};
		}
	}

	async importPaneDag(
		paneKey: string,
		payload: {
			raw: string;
			filename?: string;
			title?: string;
			description?: string;
			tags?: string[];
			save_as?: string;
			load?: boolean;
			merge?: boolean;
		}
	) {
		const { computerId, seatId } = this.parsePaneKey(paneKey);
		return await this.rpcFor(computerId, 'dag.import', {
			target: seatId,
			raw: payload.raw,
			filename: payload.filename || '',
			title: payload.title || '',
			description: payload.description || '',
			tags: payload.tags || [],
			save_as: payload.save_as || '',
			load: payload.load !== false,
			merge: Boolean(payload.merge)
		});
	}

	async deleteDagTemplate(paneKey: string, templateId: string) {
		const { computerId } = this.parsePaneKey(paneKey);
		return await this.rpcFor(computerId, 'dag.delete_template', { template: templateId });
	}

	computerLabelForPane(paneKey: string): string {
		const { computerId } = this.parsePaneKey(paneKey);
		if (computerId === 'local') return 'This computer';
		const m = this.machines.find((item) => item.id === computerId);
		return m?.label || computerId;
	}

	async loadDagTemplate(paneKey: string, templateId: string) {
		const { computerId, seatId } = this.parsePaneKey(paneKey);
		await this.rpcFor(computerId, 'dag.load', { target: seatId, template: templateId });
	}

	async clearPaneDag(paneKey: string) {
		const { computerId, seatId } = this.parsePaneKey(paneKey);
		await this.rpcFor(computerId, 'dag.rm', { target: seatId });
	}

	async resetPaneDag(paneKey: string, empty = false) {
		const { computerId, seatId } = this.parsePaneKey(paneKey);
		await this.rpcFor(computerId, 'dag.reset', { target: seatId, empty });
	}

	async dagNodeAction(
		paneKey: string,
		action: 'start' | 'done' | 'fail' | 'skip' | 'note',
		nodeId: string,
		text?: string
	) {
		const { computerId, seatId } = this.parsePaneKey(paneKey);
		const params: Record<string, unknown> = { target: seatId, node: nodeId };
		if (text !== undefined) {
			if (action === 'note') params.note = text;
			else params.result = text;
		}
		await this.rpcFor(computerId, `dag.${action}`, params);
	}

	async dagReworkNode(paneKey: string, nodeId: string, reason: string, rerunDownstream = true) {
		const { computerId, seatId } = this.parsePaneKey(paneKey);
		await this.rpcFor(computerId, 'dag.rework', {
			target: seatId,
			node: nodeId,
			reason: reason || 'rework requested',
			rerun: rerunDownstream ? ['auto'] : []
		});
	}

	async dagAddNode(paneKey: string, id: string, title: string, deps: string[] = []) {
		const { computerId, seatId } = this.parsePaneKey(paneKey);
		await this.rpcFor(computerId, 'dag.add', {
			target: seatId,
			id,
			title: title || id,
			deps
		});
	}

	async refreshPaneDag(paneKey: string) {
		try {
			const { computerId, seatId } = this.parsePaneKey(paneKey);
			const res = await this.rpcFor(computerId, 'dag.status', { target: seatId });
			if (res?.dag) {
				this.paneDags = { ...this.paneDags, [paneKey]: res.dag };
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
				ws_ok?: boolean;
				latency_ms?: number | null;
				direct?: boolean | null;
				peer_endpoint?: string | null;
				derp_region?: string | null;
				last_error?: string | null;
				retry_in_ms?: number | null;
				last_seen_at?: number | null;
				disconnected_since?: number | null;
			}
		>
	) {
		const now = Date.now();
		let recoveredActiveRemote = false;
		const newlyConnectedRemotes: string[] = [];
		for (const comp of this.computers) {
			const st = states[comp.id];
			if (!st) continue;
			const prevStatus = comp.status;
			if (st.status) comp.status = st.status;
			if (typeof st.tunnel_open === 'boolean') comp.tunnelOpen = st.tunnel_open;
			if (typeof st.daemon_ok === 'boolean') comp.daemonOk = st.daemon_ok;
			if (typeof st.ws_ok === 'boolean') comp.wsOk = st.ws_ok;
			comp.latencyMs = st.latency_ms ?? null;
			if (st.direct !== undefined) comp.direct = st.direct;
			if (st.peer_endpoint !== undefined) comp.peerEndpoint = st.peer_endpoint;
			if (st.derp_region !== undefined) comp.derpRegion = st.derp_region;
			comp.lastError = st.last_error ?? null;
			comp.retryInMs = st.retry_in_ms ?? null;
			comp.retryDeadlineAt = st.retry_in_ms != null ? now + st.retry_in_ms : null;
			if (st.last_seen_at) comp.lastSeenAt = st.last_seen_at;
			if (st.disconnected_since !== undefined) {
				comp.disconnectedSince = st.disconnected_since;
			} else if (!comp.isLocal && st.status === 'connected' && st.ws_ok !== false) {
				comp.disconnectedSince = null;
			}
			if (!comp.isLocal && st.status === 'connected' && st.ws_ok !== false && prevStatus !== 'connected') {
				newlyConnectedRemotes.push(comp.id);
				if (comp.id === this.activeComputerId) {
					recoveredActiveRemote = true;
				}
			} else if (!comp.isLocal && (st.status === 'degraded' || st.status === 'offline' || st.ws_ok === false)) {
				const existing = this.remotePresenceClients.get(comp.id);
				if (existing) {
					existing.dispose();
					this.remotePresenceClients.delete(comp.id);
				}
			}
		}
		if (newlyConnectedRemotes.length > 0) {
			this.syncRemoteMachines();
			for (const cid of newlyConnectedRemotes) {
				void this.refreshMachine(cid, { silent: true });
			}
		}
		this.syncDisconnectGraceClock();
		if (recoveredActiveRemote) {
			this.activeComputerError = null;
			for (const api of this.terminalApis.values()) {
				api.retryNow?.();
			}
		}
	}

	async reconnectMachine(computerId: string) {
		const targetLabel = this.computerById(computerId)?.label || computerId;
		try {
			const res = await fetch(`/api/machines/${encodeURIComponent(computerId)}/reconnect`, {
				method: 'POST',
				signal: AbortSignal.timeout(20_000)
			});
			const body = await res.json().catch(() => ({}));
			if (res.ok && body && body.id) {
				this.applyServerMachineStates({ [body.id]: body });
			}
			const isTrulyHealthy =
				res.ok &&
				body?.status === 'connected' &&
				body?.daemon_ok !== false &&
				body?.ws_ok !== false;
			if (!isTrulyHealthy) {
				const errMsg =
					body?.last_error ||
					body?.error ||
					'Reconnect failed — remote terminal WebSocket stream is not responding';
				if (computerId === this.activeComputerId) {
					this.activeComputerError = errMsg;
				}
				this.showToast(errMsg);
				return false;
			}
			await this.loadComputers();
			if (computerId !== 'local') {
				this.machineSessionRevs.set(computerId, -1);
				this.connectRemotePresence(computerId, true);
				await this.refreshMachine(computerId, { silent: true });
			}
			if (computerId === this.activeComputerId) {
				this.activeComputerError = null;
				await this.refresh({ silent: true });
			}
			for (const [paneKey, api] of this.terminalApis.entries()) {
				const parsed = this.parsePaneKey(paneKey);
				if (parsed.computerId === computerId) {
					api.retryNow?.();
				}
			}
			this.showToast(`Reconnected to ${targetLabel}`);
			return true;
		} catch (err) {
			const errMsg = err instanceof Error ? err.message : 'Reconnect failed';
			if (computerId === this.activeComputerId) {
				this.activeComputerError = errMsg;
			}
			this.showToast(errMsg);
			return false;
		}
	}

	private inflightRespawns = new Map<string, Promise<boolean>>();

	hasPane(paneKey: string): boolean {
		for (const ws of this.workspaces) {
			for (const tab of ws.tabs) {
				if (tab.panes.some((p) => p.id === paneKey)) return true;
			}
		}
		return false;
	}

	async respawnPane(paneKey: string, opts: { auto?: boolean } = {}): Promise<boolean> {
		const existing = this.inflightRespawns.get(paneKey);
		if (existing) return await existing;

		const run = (async () => {
			if (opts.auto && !this.hasPane(paneKey)) return false;
			const { computerId, seatId } = this.parsePaneKey(paneKey);
			await this.rpcFor(computerId, 'pane.respawn', {
				target: seatId,
				...(opts.auto ? { auto: true } : {})
			});
			await this.refreshMachine(computerId, { silent: true });
			const api = this.terminalApis.get(paneKey);
			api?.retryNow?.();
			return true;
		})();

		this.inflightRespawns.set(paneKey, run);
		try {
			return await run;
		} finally {
			if (this.inflightRespawns.get(paneKey) === run) {
				this.inflightRespawns.delete(paneKey);
			}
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
		const active = typeof document === 'undefined' ? true : document.visibilityState === 'visible';
		if (this.traceModalOpen) {
			const key = `traces|||${active ? 1 : 0}`;
			if (!force && key === this.lastPublishedPresenceKey) return;
			this.lastPublishedPresenceKey = key;
			this.presenceClient.sendJson({
				type: 'view',
				workspaceId: '',
				tabId: '',
				paneId: '',
				target: 'traces',
				active
			});
			return;
		}
		const workspace = this.activeWorkspace;
		const tab = this.activeTab;
		const pane = this.activePane;
		if (!workspace || workspace.id === 'pending') return;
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
				!(this.traceModalOpen && v.sessionId === myId) &&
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

	private shouldEmitAlert(
		notif: AgentNotification,
		computerId: string,
		subtype?: string
	): boolean {
		const s = latticeSettings.data;
		if (!s.alertsOn) return false;
		if (s.alertPcsOff?.includes(computerId)) return false;
		if (notif.kind === 'blocked') {
			return subtype === 'permission' ? Boolean(s.alertPermission) : Boolean(s.alertInput);
		}
		if (notif.kind === 'error') {
			return Boolean(s.alertError);
		}
		if (notif.kind === 'done') {
			if (s.alertDone === 'off') return false;
			if (s.alertDone === 'always') return true;
			// 'long': notify when turn lasted >= 60s (or duration unknown from push)
			return notif.durationMs === null || notif.durationMs >= 60_000;
		}
		return true;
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
		this.agentActivitySeq = { ...this.agentActivitySeq, [seatId]: ++this.activityCounter };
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
		if (res.emit && this.shouldEmitAlert(res.emit, loc.ws.computerId || 'local', opts.kind)) {
			this.pushAgentNotification(res.emit);
		}
	}

	pushAgentNotification(notif: AgentNotification) {
		if (!latticeSettings.data.alertsOn) return;
		this.agentNotifications = upsertNotification(this.agentNotifications, notif);
		if (latticeSettings.data.alertSound) {
			playAgentChime(notif.kind, `${notif.seatId}:${notif.kind}`);
		}
		if (
			typeof Notification !== 'undefined' &&
			Notification.permission === 'granted' &&
			typeof document !== 'undefined' &&
			document.visibilityState !== 'visible'
		) {
			try {
				new Notification(`${notif.tabTitle} · ${notif.headline}`, {
					body: notif.detail,
					tag: `lattice:${notif.seatId}`
				});
			} catch {
				/* ignore */
			}
		}
	}

	receivePushedNotification(raw: Record<string, unknown>, computerId = 'local') {
		const rawSeatId = String(raw.seat_id || raw.seatId || '');
		const seatId = rawSeatId ? this.scopePaneId(computerId, rawSeatId) : '';
		const loc = seatId ? this.findPaneLocation(seatId) : null;
		const kind = (['done', 'blocked', 'error', 'ended'].includes(String(raw.kind || ''))
			? String(raw.kind)
			: 'done') as AgentNotificationKind;
		const now = Date.now();
		const rawWsId = String(raw.workspace_id || '');
		const scopedWsId = rawWsId ? this.scopeWorkspaceId(computerId, rawWsId) : loc?.ws.id || '';
		this.pushAgentNotification({
			id: `notif-push-${now}-${Math.random().toString(36).slice(2, 6)}`,
			seatId: seatId || `custom-${now}`,
			workspaceId: scopedWsId,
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

	applyServerAgentStatuses(
		statuses: Record<string, ServerAgentStatus>,
		isInitialSeed = false,
		computerId = 'local'
	) {
		const entries = Object.entries(statuses);
		if (entries.length === 0) return;
		// O(N) lookup map instead of O(N^2) nested findPane per status entry
		const paneById = new Map<string, Pane>();
		for (const ws of this.workspaces) {
			if (ws.computerId !== computerId) continue;
			for (const tab of ws.tabs) {
				for (const p of tab.panes) {
					paneById.set(p.id, p);
				}
			}
		}
		for (const [rawSeatId, st] of entries) {
			const seatId = this.scopePaneId(computerId, rawSeatId);
			const pane = paneById.get(seatId);
			if (!pane || !st) continue;
			const isActivelyViewed =
				seatId === this.activePaneId &&
				(typeof document === 'undefined' || (!document.hidden && document.visibilityState === 'visible'));
			if (st.state === 'done' && isActivelyViewed) {
				if (pane.status !== 'idle') pane.status = 'idle';
				if (pane.statusMessage !== undefined) pane.statusMessage = undefined;
				queueMicrotask(() => this.markPaneSeen(seatId));
				this.handleNotificationTransition(seatId, 'done', {
					message: st.message,
					kind: st.kind,
					isInitialSeed
				});
				continue;
			}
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

	markPaneSeen(paneKey: string) {
		const { computerId, seatId } = this.parsePaneKey(paneKey);
		const pane = this.findPane(paneKey);
		if (pane && pane.status === 'done') {
			pane.status = 'idle';
			pane.statusMessage = undefined;
		}
		if (typeof fetch !== 'undefined' && seatId && seatId !== 'pending') {
			void fetch(`${this.apiPrefixFor(computerId)}api/pane/seen`, {
				method: 'POST',
				headers: { 'content-type': 'application/json' },
				body: JSON.stringify({ seat_id: seatId })
			}).catch(() => {});
		}
	}

	async loadNetworkSettings(): Promise<NetworkSettings | null> {
		try {
			const res = await fetch('/api/settings/network');
			if (!res.ok) return this.networkSettings;
			this.networkSettings = (await res.json()) as NetworkSettings;
		} catch {
			/* keep last known */
		}
		return this.networkSettings;
	}

	async saveNetworkSettings(patch: {
		listen_port?: number;
		default_remote_port?: number;
		auto_remove_offline_enabled?: boolean;
		auto_remove_offline_hours?: number;
	}) {
		const res = await fetch('/api/settings/network', {
			method: 'PUT',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify(patch)
		});
		const body = await res.json().catch(() => ({}));
		if (!res.ok) throw new Error(body?.error || `failed to save (${res.status})`);
		this.networkSettings = body as NetworkSettings;
		return this.networkSettings;
	}

	openNetworkSettings() {
		this.networkSettingsOpen = true;
		void this.loadNetworkSettings();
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

	openTraceModal() {
		this.traceModalOpen = true;
		this.publishPresenceView(true);
	}

	closeTraceModal() {
		this.traceModalOpen = false;
		this.publishPresenceView(true);
	}

	toggleTraceView() {
		this.traceModalOpen = !this.traceModalOpen;
		this.publishPresenceView(true);
	}

	async fetchTraceList(
		params: {
			run_id?: string;
			bundle_id?: string;
			harness?: string;
			seat_id?: string;
			trace_id?: string;
			kind?: string;
			status?: string;
			query?: string;
			limit?: number;
		} = {},
		computerId?: string
	): Promise<TraceListResult> {
		const cid = computerId || this.activeWorkspace?.computerId || this.activeComputerId || 'local';
		return (await this.rpcFor(cid, 'trace.list', params)) as TraceListResult;
	}

	async fetchTraceStatus(computerId?: string): Promise<TraceStatusResult> {
		const cid = computerId || this.activeWorkspace?.computerId || this.activeComputerId || 'local';
		return (await this.rpcFor(cid, 'trace.status', {})) as TraceStatusResult;
	}

	async pruneTraces(
		params: { retention_days?: number; max_spans?: number; all?: boolean } = {},
		computerId?: string
	): Promise<TracePruneResult> {
		const cid = computerId || this.activeWorkspace?.computerId || this.activeComputerId || 'local';
		return (await this.rpcFor(cid, 'trace.prune', params)) as TracePruneResult;
	}

	async fetchMetricsSummary(
		params: { run_id?: string; bundle_id?: string; harness?: string } = {},
		computerId?: string
	): Promise<MetricsSummaryResult> {
		const cid = computerId || this.activeWorkspace?.computerId || this.activeComputerId || 'local';
		return (await this.rpcFor(cid, 'metrics.summary', params)) as MetricsSummaryResult;
	}

	async updateTraceSettings(
		patch: TraceSettingsPatch,
		computerId?: string
	): Promise<Record<string, unknown>> {
		const cid = computerId || this.activeWorkspace?.computerId || this.activeComputerId || 'local';
		return (await this.rpcFor(cid, 'settings.update', patch as Record<string, unknown>)) as Record<
			string,
			unknown
		>;
	}

	jumpToSeatAddress(seatId: string): boolean {
		const target = String(seatId || '').trim();
		if (!target) return false;
		for (const ws of this.workspaces) {
			if (ws.id === 'pending') continue;
			const comp = this.computerById(ws.computerId);
			const prefix = comp?.code || comp?.name || '';
			for (const tab of ws.tabs) {
				for (const pane of tab.panes) {
					const shortAddr = `${ws.code}:${tab.code}:${pane.code}`;
					const fullAddr = prefix ? `${prefix}:${shortAddr}` : shortAddr;
					if (
						pane.id === target ||
						pane.seat === target ||
						shortAddr === target ||
						fullAddr === target
					) {
						this.focusPane(ws.id, tab.id, pane.id);
						return true;
					}
				}
			}
		}
		return false;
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

	async removeAllWatches() {
		const count = this.watches.length;
		await this.rpc('watch.remove_all', {});
		this.watches = [];
		this.watchKills = this.watchKills.filter((k) => k.status !== 'pending');
		if (count > 0) this.showToast(`Deleted ${count} watch${count === 1 ? '' : 'es'}`);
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
		this.pairingUnconfirmed = false;
		const res = await fetch('/api/devices/pair', {
			method: 'POST',
			headers: {
				'content-type': 'application/json',
				'x-lattice-pair': '1'
			},
			body: JSON.stringify({ code, label })
		});
		const body = await res.json().catch(() => ({}));
		if (!res.ok) throw new Error(body.error || res.statusText);
		// Confirm the HttpOnly cookie actually stuck via /api/auth/me (Ovis unconfirmed first-pair confirmation)
		const auth = await this.checkAuth();
		if (!auth || !auth.authenticated) {
			this.pairingUnconfirmed = true;
			this.lockForEnrollment(auth);
			return null;
		}
		this.pairingUnconfirmed = false;
		this.pairingRequired = false;
		this.authChecked = true;
		// Hydrate THIS newly registered device's settings from SQLite DB
		await latticeSettings.pullDeviceSettings(true);
		this.terminalFontSize = latticeSettings.data.terminalFontSize;
		this.showToast(`Enrolled ${body.device?.label || 'device'}`);
		// Reconnect presence with enrolled device color & load workspaces
		if (this.presenceClient) {
			this.presenceClient.dispose();
			this.presenceClient = null;
		}
		await this.loadComputers();
		await this.refresh();
		this.bootstrapped = true;
		this.scheduleBootCacheSave();
		initAgentChimeAudio();
		this.connectPresence();
		this.syncRemoteMachines();
		this.ensureFallbackRefreshLoop();
		return body.device as EnrolledDevice;
	}

	async enrollLocalBrowser(label?: string) {
		const res = await fetch('/api/devices/enroll-self', {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ label })
		});
		const body = await res.json().catch(() => ({}));
		if (!res.ok) throw new Error(body.error || res.statusText);
		await this.checkAuth();
		await latticeSettings.pullDeviceSettings(true);
		this.terminalFontSize = latticeSettings.data.terminalFontSize;
		await this.loadEnrolledDevices();
		this.showToast(`Registered ${body.device?.label || 'this browser'}`);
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
		const revokingSelf = this.authState?.device?.id === id;
		const res = await fetch(`/api/devices/${encodeURIComponent(id)}`, {
			method: 'DELETE'
		});
		const body = await res.json().catch(() => ({}));
		if (!res.ok) throw new Error(body.error || res.statusText);
		if (revokingSelf) {
			this.devicesModalOpen = false;
			this.settingsModalOpen = false;
			if (this.presenceClient) {
				this.presenceClient.dispose();
				this.presenceClient = null;
			}
			latticeSettings.resetForUnauthenticated();
			await this.checkAuth();
			return;
		}
		await this.loadEnrolledDevices();
		this.showToast('Revoked device');
	}

	private applyComputersPayload(body: {
		local?: {
			label?: string;
			code?: string;
			name?: string;
			machine_id?: string | null;
			status?: 'connected' | 'reconnecting' | 'degraded' | 'offline';
			daemon_ok?: boolean;
			ws_ok?: boolean;
			latency_ms?: number | null;
			direct?: boolean | null;
			peer_endpoint?: string | null;
			derp_region?: string | null;
			derp_mode?: 'public' | 'private' | 'hybrid' | 'off' | null;
			derp_server?: string | null;
			last_error?: string | null;
			last_seen_at?: number | null;
			mtls?: boolean;
			mtls_required?: boolean;
			mtls_locked_by_host?: boolean;
			mtls_port?: number | null;
			mtls_has_custom_certs?: boolean;
			mtls_ca_fingerprint?: string | null;
			mtls_cert_fingerprint?: string | null;
			mtls_cert_subject?: string | null;
			mtls_cert_not_after?: string | null;
		};
		machines?: Array<Record<string, unknown>>;
	}) {
		if (!body || !Array.isArray(body.machines)) return;
		const now = Date.now();
		const remote: Computer[] = ((body.machines || []) as Array<{
			id: string;
			label: string;
			name?: string;
			machine_id?: string | null;
			code?: string;
			mode: string;
			ssh?: string;
			tailcat?: string;
			endpoint?: string;
			remote_port?: number;
			tunnel_open?: boolean;
			status?: 'connected' | 'reconnecting' | 'degraded' | 'offline';
			daemon_ok?: boolean;
			ws_ok?: boolean;
			latency_ms?: number | null;
			direct?: boolean | null;
			peer_endpoint?: string | null;
			derp_region?: string | null;
			derp_mode?: 'public' | 'private' | 'hybrid' | 'off' | null;
			derp_server?: string | null;
			last_error?: string | null;
			retry_in_ms?: number | null;
			last_seen_at?: number | null;
			never_auto_remove?: boolean;
			disconnected_since?: number | null;
			mtls?: boolean;
			mtls_required?: boolean;
			mtls_locked_by_host?: boolean;
			mtls_fallback_active?: boolean;
			mtls_fallback_reason?: string | null;
			mtls_port?: number | null;
			mtls_server_name?: string | null;
			mtls_fingerprint?: string | null;
			mtls_has_custom_certs?: boolean;
			mtls_ca_fingerprint?: string | null;
			mtls_cert_fingerprint?: string | null;
			mtls_cert_subject?: string | null;
			mtls_cert_not_after?: string | null;
		}>).map((machine) => ({
			id: machine.id,
			label: machine.label,
			code: machine.code || undefined,
			name: machine.name || undefined,
			machineId: machine.machine_id ?? null,
			tunnelId:
				machine.mode === 'ssh'
					? machine.ssh || 'ssh'
					: machine.tailcat || machine.endpoint || 'tailcat',
			isLocal: false,
			mode: machine.mode === 'ssh' ? 'ssh' : 'tailcat',
			remotePort: Number(machine.remote_port) || DEFAULT_LATTICE_PORT,
			tunnelOpen: machine.tunnel_open,
			status: machine.status ?? (machine.tunnel_open ? 'connected' : 'offline'),
			daemonOk: machine.daemon_ok,
			wsOk: machine.ws_ok !== false,
			latencyMs: machine.latency_ms ?? null,
			direct: machine.direct ?? null,
			peerEndpoint: machine.peer_endpoint ?? null,
			derpRegion: machine.derp_region ?? null,
			derpMode: machine.derp_mode ?? null,
			derpServer: machine.derp_server ?? null,
			lastError: machine.last_error ?? null,
			retryInMs: machine.retry_in_ms ?? null,
			retryDeadlineAt: machine.retry_in_ms != null ? now + machine.retry_in_ms : null,
			lastSeenAt: machine.last_seen_at ?? null,
			neverAutoRemove: Boolean(machine.never_auto_remove),
			disconnectedSince: machine.disconnected_since ?? null,
			mtls: Boolean(machine.mtls),
			mtlsRequired: Boolean(machine.mtls_required),
			mtlsLockedByHost: Boolean(machine.mtls_locked_by_host),
			mtlsFallbackActive: Boolean(machine.mtls_fallback_active),
			mtlsFallbackReason: machine.mtls_fallback_reason ?? null,
			mtlsPort: machine.mtls_port ?? null,
			mtlsServerName: machine.mtls_server_name ?? null,
			mtlsFingerprint: machine.mtls_fingerprint ?? null,
			mtlsHasCustomCerts: Boolean(machine.mtls_has_custom_certs),
			mtlsCaFingerprint: machine.mtls_ca_fingerprint ?? null,
			mtlsCertFingerprint: machine.mtls_cert_fingerprint ?? null,
			mtlsCertSubject: machine.mtls_cert_subject ?? null,
			mtlsCertNotAfter: machine.mtls_cert_not_after ?? null
		}));
		const host = typeof window !== 'undefined' ? window.location.host : '';
		const isLoopback = !host || /^(127\.0\.0\.1|localhost|\[::1\])(?::\d+)?$/i.test(host);
		const localLabel =
			typeof body.local?.label === 'string' && body.local.label.trim()
				? body.local.label.trim()
				: 'This computer';
		const nextList: Computer[] = [
			{
				id: 'local',
				label: localLabel,
				code: body.local?.code || undefined,
				name: body.local?.name || undefined,
				machineId: body.local?.machine_id ?? null,
				tunnelId: isLoopback ? `127.0.0.1:${this.networkSettings?.active_port ?? DEFAULT_LATTICE_PORT}` : host,
				isLocal: true,
				mode: 'local',
				tunnelOpen: true,
				status: body.local?.status ?? 'connected',
				daemonOk: body.local?.daemon_ok ?? true,
				wsOk: true,
				latencyMs: body.local?.latency_ms ?? null,
				lastError: body.local?.last_error ?? null,
				lastSeenAt: body.local?.last_seen_at ?? null,
				mtls: Boolean(body.local?.mtls),
				mtlsRequired: Boolean(body.local?.mtls_required),
				mtlsLockedByHost: Boolean(body.local?.mtls_locked_by_host),
				mtlsPort: body.local?.mtls_port ?? null,
				mtlsHasCustomCerts: Boolean(body.local?.mtls_has_custom_certs),
				mtlsCaFingerprint: body.local?.mtls_ca_fingerprint ?? null,
				mtlsCertFingerprint: body.local?.mtls_cert_fingerprint ?? null,
				mtlsCertSubject: body.local?.mtls_cert_subject ?? null,
				mtlsCertNotAfter: body.local?.mtls_cert_not_after ?? null
			},
			...remote
		];

		// Emit a ONE-TIME system notification per connection establishment cycle whenever
		// mTLS falls back to the primary transport (ADR-0024). Never spams on periodic polls.
		for (const comp of remote) {
			if (comp.mtlsFallbackActive && comp.status === 'connected') {
				const cycleKey = `${comp.mtlsFallbackReason || 'fallback'}:${comp.mode}`;
				if (this.mtlsFallbackNotified.get(comp.id) !== cycleKey) {
					this.mtlsFallbackNotified.set(comp.id, cycleKey);
					this.notifyMtlsFallback(comp.label || comp.id, comp.mode, comp.mtlsFallbackReason);
				}
			} else if (!comp.mtlsFallbackActive || comp.status === 'offline') {
				// Reset when mTLS recovers or machine disconnects so a future new connection notifies once.
				this.mtlsFallbackNotified.delete(comp.id);
			}
		}

		// Reconcile `this.computers` IN PLACE so unchanged machines keep object identity
		// and NEVER cause spurious sidebar re-renders, flicker, or bouncing!
		const sameIds =
			this.computers.length === nextList.length &&
			this.computers.every((c, i) => c.id === nextList[i].id);
		let statusOrTopologyChanged = !sameIds;
		if (sameIds) {
			for (let i = 0; i < nextList.length; i++) {
				const cur = this.computers[i];
				const nxt = nextList[i];
				if (cur.status !== nxt.status || cur.wsOk !== nxt.wsOk) statusOrTopologyChanged = true;
				if (cur.label !== nxt.label) cur.label = nxt.label;
				if (cur.code !== nxt.code) cur.code = nxt.code;
				if (cur.name !== nxt.name) cur.name = nxt.name;
				if (cur.machineId !== nxt.machineId) cur.machineId = nxt.machineId;
				if (cur.tunnelId !== nxt.tunnelId) cur.tunnelId = nxt.tunnelId;
				if (cur.mode !== nxt.mode) cur.mode = nxt.mode;
				if (cur.remotePort !== nxt.remotePort) cur.remotePort = nxt.remotePort;
				if (cur.tunnelOpen !== nxt.tunnelOpen) cur.tunnelOpen = nxt.tunnelOpen;
				if (cur.status !== nxt.status) cur.status = nxt.status;
				if (cur.daemonOk !== nxt.daemonOk) cur.daemonOk = nxt.daemonOk;
				if (cur.wsOk !== nxt.wsOk) cur.wsOk = nxt.wsOk;
				if (cur.latencyMs !== nxt.latencyMs) cur.latencyMs = nxt.latencyMs;
				if (cur.direct !== nxt.direct) cur.direct = nxt.direct;
				if (cur.peerEndpoint !== nxt.peerEndpoint) cur.peerEndpoint = nxt.peerEndpoint;
				if (cur.derpRegion !== nxt.derpRegion) cur.derpRegion = nxt.derpRegion;
				if (cur.derpMode !== nxt.derpMode) cur.derpMode = nxt.derpMode;
				if (cur.derpServer !== nxt.derpServer) cur.derpServer = nxt.derpServer;
				if (cur.lastError !== nxt.lastError) cur.lastError = nxt.lastError;
				if (cur.retryInMs !== nxt.retryInMs) cur.retryInMs = nxt.retryInMs;
				if (cur.retryDeadlineAt !== nxt.retryDeadlineAt) cur.retryDeadlineAt = nxt.retryDeadlineAt;
				if (cur.lastSeenAt !== nxt.lastSeenAt) cur.lastSeenAt = nxt.lastSeenAt;
				if (cur.neverAutoRemove !== nxt.neverAutoRemove) cur.neverAutoRemove = nxt.neverAutoRemove;
				if (cur.disconnectedSince !== nxt.disconnectedSince) cur.disconnectedSince = nxt.disconnectedSince;
				if (cur.mtls !== nxt.mtls) cur.mtls = nxt.mtls;
				if (cur.mtlsRequired !== nxt.mtlsRequired) cur.mtlsRequired = nxt.mtlsRequired;
				if (cur.mtlsFallbackActive !== nxt.mtlsFallbackActive) cur.mtlsFallbackActive = nxt.mtlsFallbackActive;
				if (cur.mtlsFallbackReason !== nxt.mtlsFallbackReason) cur.mtlsFallbackReason = nxt.mtlsFallbackReason;
				if (cur.mtlsPort !== nxt.mtlsPort) cur.mtlsPort = nxt.mtlsPort;
				if (cur.mtlsServerName !== nxt.mtlsServerName) cur.mtlsServerName = nxt.mtlsServerName;
				if (cur.mtlsFingerprint !== nxt.mtlsFingerprint) cur.mtlsFingerprint = nxt.mtlsFingerprint;
				if (cur.mtlsHasCustomCerts !== nxt.mtlsHasCustomCerts) cur.mtlsHasCustomCerts = nxt.mtlsHasCustomCerts;
				if (cur.mtlsCaFingerprint !== nxt.mtlsCaFingerprint) cur.mtlsCaFingerprint = nxt.mtlsCaFingerprint;
				if (cur.mtlsCertFingerprint !== nxt.mtlsCertFingerprint) cur.mtlsCertFingerprint = nxt.mtlsCertFingerprint;
				if (cur.mtlsCertSubject !== nxt.mtlsCertSubject) cur.mtlsCertSubject = nxt.mtlsCertSubject;
				if (cur.mtlsCertNotAfter !== nxt.mtlsCertNotAfter) cur.mtlsCertNotAfter = nxt.mtlsCertNotAfter;
			}
		} else {
			this.computers = nextList;
		}
		if (!this.computers.some((c) => c.id === this.activeComputerId)) {
			this.activeComputerId = 'local';
		}
		this.syncDisconnectGraceClock();
		// Only trigger immediate remote presence sync after initial bootstrap has let local
		// terminals claim Chromium's per-origin WebSocket handshake queue first.
		if (this.bootstrapped && statusOrTopologyChanged) {
			this.syncRemoteMachines();
		}
		this.scheduleBootCacheSave();
	}

	async loadComputers() {
		try {
			const res = await fetch('/api/machines');
			if (!res.ok) return;
			const body = await res.json();
			this.applyComputersPayload(body);
		} catch (err) {
			this.showToast(err instanceof Error ? err.message : 'computers unavailable');
		}
	}

	computerHoverLabel(comp: Computer): string {
		if (comp.mode === 'tailcat') return 'via tailcat';
		if (comp.mode === 'ssh') return 'via ssh';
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

	async refreshMachine(computerId: string, opts: { silent?: boolean } = {}) {
		const cid = computerId || 'local';
		if (cid !== 'local' && this.remoteRefreshInFlight.has(cid)) return;
		if (cid !== 'local') this.remoteRefreshInFlight.add(cid);
		try {
			const doc = (await this.rpcFor(cid, 'session.get', {})) as SessionDoc;
			if (!this.computers.some((c) => c.id === cid)) return;
			if (this.activeComputerId === cid) {
				this.activeComputerError = null;
			}
			this.applySessionDocFor(cid, doc, null);
		} catch (err) {
			const msg = err instanceof Error ? err.message : 'daemon unavailable';
			if (this.activeComputerId === cid) {
				this.activeComputerError = msg;
			}
			if (!opts.silent) this.showToast(msg);
		} finally {
			if (cid !== 'local') this.remoteRefreshInFlight.delete(cid);
		}
	}

	async refresh(opts: { silent?: boolean } = {}) {
		this.refreshAbort?.abort();
		const ctrl = new AbortController();
		this.refreshAbort = ctrl;
		this.refreshing = true;
		const reqComputerId = this.activeComputerId || 'local';
		const reqSeq = ++this.refreshSeq;
		try {
			const doc = (await this.rpcFor(reqComputerId, 'session.get', {}, ctrl.signal)) as SessionDoc;
			if (reqSeq !== this.refreshSeq) return;
			if (this.activeComputerId === reqComputerId) {
				this.activeComputerError = null;
			}
			this.applySessionDocFor(reqComputerId, doc, null);
			// Also refresh any other connected remote machines in background
			for (const comp of this.computers) {
				if (comp.id === reqComputerId) continue;
				if (comp.isLocal || comp.status === 'connected') {
					void this.refreshMachine(comp.id, { silent: true });
				}
			}
		} catch (err) {
			if (ctrl.signal.aborted || reqSeq !== this.refreshSeq) {
				return;
			}
			const msg = err instanceof Error ? err.message : 'daemon unavailable';
			if (this.activeComputerId === reqComputerId) {
				this.activeComputerError = msg;
			}
			if (!opts.silent) this.showToast(msg);
		} finally {
			if (reqSeq === this.refreshSeq) {
				this.refreshing = false;
				if (this.refreshAbort === ctrl) this.refreshAbort = null;
			}
		}
	}

	private applySessionDocFor(
		computerId: string,
		doc: SessionDoc | null | undefined,
		explicitFocus: { workspaceId?: string; tabId?: string; paneId?: string } | null
	) {
		const cid = computerId || 'local';
		if (cid !== 'local' && this.isComputerWorkspacesHidden(cid)) return;
		const incoming: SessionWorkspace[] = doc?.workspaces || [];
		if (incoming.length === 0) return;
		if (cid === 'local' && typeof doc?.ui?.sidebar_width === 'number' && Number.isFinite(doc.ui.sidebar_width)) {
			const serverW = Math.round(Math.max(180, Math.min(480, doc.ui.sidebar_width)));
			if (serverW !== this.sidebarWidth) {
				this.sidebarWidth = serverW;
			}
			try {
				window.localStorage.setItem('lattice:sidebarWidth', String(serverW));
			} catch {
				/* ignore */
			}
		}
		const prevMachineList = this.machineWorkspaces.get(cid) ?? [];
		const prevByRawId = new Map(prevMachineList.map((ws) => [ws.rawId, ws]));
		const nextMachineWorkspaces = incoming.map((ws) =>
			this.reconcileWorkspace(ws, prevByRawId.get(ws.id), cid)
		);
		this.machineWorkspaces.set(cid, nextMachineWorkspaces);
		const scopedFocus =
			explicitFocus?.workspaceId
				? {
						workspaceId: this.scopeWorkspaceId(cid, explicitFocus.workspaceId),
						tabId: explicitFocus.tabId,
						paneId: explicitFocus.paneId ? this.scopePaneId(cid, explicitFocus.paneId) : undefined
					}
				: null;
		this.rebuildMergedWorkspaces(scopedFocus);
	}

	private rebuildMergedWorkspaces(
		explicitFocus: { workspaceId?: string; tabId?: string; paneId?: string } | null
	) {
		const prevActiveIdx = this.workspaces.findIndex((ws) => ws.id === this.activeWorkspaceId);
		const merged: WorkspaceItem[] = [];
		const seenCids = new Set<string>();
		for (const comp of this.computers) {
			seenCids.add(comp.id);
			if (!comp.isLocal && this.isComputerWorkspacesHidden(comp.id)) continue;
			const list = this.machineWorkspaces.get(comp.id);
			if (list && list.length > 0) merged.push(...list);
		}
		for (const [cid, list] of this.machineWorkspaces.entries()) {
			if (!seenCids.has(cid) && !this.isComputerWorkspacesHidden(cid) && list.length > 0) merged.push(...list);
		}
		if (merged.length === 0) return;
		const sameWsOrder =
			merged.length === this.workspaces.length &&
			merged.every((w, i) => w === this.workspaces[i]);
		if (!sameWsOrder) {
			this.workspaces = merged;
		}
		// Assigning into `$state` wraps raw objects in NEW proxies, and user selection (activeTabId /
		// activePaneId) is written through those proxies. Re-point the per-machine registries at the
		// live proxies so the next snapshot reconciles against the SAME objects the UI mutates —
		// otherwise every snapshot resurrects stale raw copies and resets focus to the first pane.
		const liveByCid = new Map<string, WorkspaceItem[]>();
		for (const ws of this.workspaces) {
			const list = liveByCid.get(ws.computerId);
			if (list) list.push(ws);
			else liveByCid.set(ws.computerId, [ws]);
		}
		for (const cid of Array.from(this.machineWorkspaces.keys())) {
			const live = liveByCid.get(cid);
			if (live) this.machineWorkspaces.set(cid, live);
		}
		if (!this.restoredSessionSelection) {
			const savedSel = loadSavedSelection();
			if (savedSel?.workspaceId && this.workspaces.some((w) => w.id === savedSel.workspaceId)) {
				this.restoredSessionSelection = true;
				this.activeWorkspaceId = savedSel.workspaceId;
				const ws = this.workspaces.find((w) => w.id === savedSel.workspaceId);
				if (ws) {
					this.activeComputerId = ws.computerId;
					if (savedSel.tabId && ws.tabs.some((t) => t.id === savedSel.tabId)) {
						ws.activeTabId = savedSel.tabId;
						const tab = ws.tabs.find((t) => t.id === savedSel.tabId);
						if (tab && savedSel.paneId && tab.panes.some((p) => p.id === savedSel.paneId)) {
							tab.activePaneId = savedSel.paneId;
						}
					}
				}
			} else if (!savedSel?.workspaceId || !savedSel.workspaceId.includes('/')) {
				this.restoredSessionSelection = true;
			}
		}
		if (!this.workspaces.some((ws) => ws.id === this.activeWorkspaceId)) {
			const preferredCid = this.activeComputerId;
			const sameHostWorkspaces = this.workspaces.filter((ws) => ws.computerId === preferredCid);
			let fallbackId: string | null = null;
			// 1. Prefer most recently visited surviving workspace on the SAME machine
			for (let i = this.workspaceHistory.length - 1; i >= 0; i--) {
				const cand = this.workspaceHistory[i];
				if (cand !== this.activeWorkspaceId && sameHostWorkspaces.some((ws) => ws.id === cand)) {
					fallbackId = cand;
					break;
				}
			}
			// 2. Otherwise pick nearest surviving workspace on the SAME machine
			if (!fallbackId && sameHostWorkspaces.length > 0) {
				fallbackId = sameHostWorkspaces[0].id;
			}
			// 3. Otherwise fall back to recent history or neighbor across all machines
			if (!fallbackId) {
				for (let i = this.workspaceHistory.length - 1; i >= 0; i--) {
					const cand = this.workspaceHistory[i];
					if (cand !== this.activeWorkspaceId && this.workspaces.some((ws) => ws.id === cand)) {
						fallbackId = cand;
						break;
					}
				}
			}
			if (!fallbackId && prevActiveIdx >= 0 && this.workspaces.length > 0) {
				const neighborIdx = Math.min(prevActiveIdx, this.workspaces.length - 1);
				fallbackId = this.workspaces[neighborIdx]?.id ?? null;
			}
			this.activeWorkspaceId = fallbackId || this.workspaces[0].id;
		}
		const activeWs = this.workspaces.find((ws) => ws.id === this.activeWorkspaceId) ?? this.workspaces[0];
		if (activeWs && this.activeComputerId !== activeWs.computerId) {
			this.activeComputerId = activeWs.computerId;
		}
		this.recordWorkspaceVisit(this.activeWorkspaceId);
		if (explicitFocus?.workspaceId) {
			this.commitSelection(explicitFocus.workspaceId, explicitFocus.tabId, explicitFocus.paneId);
		} else {
			this.pruneMountedTabs();
			this.touchMountedTab(this.activeWorkspace.id, this.activeTab.id);
			this.schedulePrewarmOtherWorkspaces();
			this.schedulePresencePublish();
		}
		this.scheduleBootCacheSave();
	}

	/**
	 * Granular in-place structural reconciliation: preserves existing Svelte `$state` proxy
	 * identities for untouched workspaces, tabs, and panes across ALL connected machines so
	 * background `session_snapshot` broadcasts cause ZERO reactive churn on unaffected TerminalPanes.
	 */
	private reconcileWorkspace(
		ws: SessionWorkspace,
		prev: WorkspaceItem | undefined,
		computerId = 'local'
	): WorkspaceItem {
		const scopedWsId = this.scopeWorkspaceId(computerId, ws.id);
		const nextName = ws.name || ws.id;
		const nextPath = ws.cwd || '';
		if (prev) {
			const prevTabsById = new Map(prev.tabs.map((t) => [t.id, t]));
			const nextTabs = (ws.tabs || []).map((t) =>
				this.reconcileTab(t, prevTabsById.get(t.id), computerId)
			);
			const sameTabOrder =
				nextTabs.length === prev.tabs.length &&
				nextTabs.every((t, i) => t === prev.tabs[i]);
			if (!sameTabOrder) prev.tabs = nextTabs;
			if (prev.name !== nextName) prev.name = nextName;
			if (prev.path !== nextPath) prev.path = nextPath;
			if (prev.computerId !== computerId) prev.computerId = computerId;
			if (prev.rawId !== ws.id) prev.rawId = ws.id;
			if (!prev.tabs.some((t) => t.id === prev.activeTabId) && prev.tabs[0]) {
				prev.activeTabId = prev.tabs[0].id;
			}
			return prev;
		}
		const tabs = (ws.tabs || []).map((tab) => this.reconcileTab(tab, undefined, computerId));
		return {
			id: scopedWsId,
			rawId: ws.id,
			code: ws.id,
			name: nextName,
			computerId,
			path: nextPath,
			tabs,
			activeTabId: tabs[0]?.id ?? ''
		};
	}

	private reconcileTab(tab: SessionTab, prevTab: Tab | undefined, computerId = 'local'): Tab {
		const prevPanesById = prevTab ? new Map(prevTab.panes.map((p) => [p.id, p])) : null;
		const nextPanes = (tab.panes || []).map((pane) => {
			const scopedPaneId = this.scopePaneId(computerId, pane.seat_id);
			return this.reconcilePane(pane, prevPanesById?.get(scopedPaneId), computerId);
		});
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
		const nextPaneIds = nextPanes.map((p) => p.id);
		const fallbackAxis = nextLayout === 'split-v' ? 'v' : 'h';
		const rawServerTree =
			tab.split_tree !== undefined
				? mapSplitTreePanes(tab.split_tree, (sid) => this.scopePaneId(computerId, sid))
				: prevTab?.splitTree;
		const nextSplitTree = normalizeSplitTree(rawServerTree, nextPaneIds, fallbackAxis);
		const nextZoomed =
			tab.zoomed_pane !== undefined
				? tab.zoomed_pane
					? this.scopePaneId(computerId, tab.zoomed_pane)
					: null
				: prevTab?.zoomedPane ?? null;

		if (prevTab) {
			const samePaneOrder =
				nextPanes.length === prevTab.panes.length &&
				nextPanes.every((p, i) => p === prevTab.panes[i]);
			if (!samePaneOrder) prevTab.panes = nextPanes;
			if (prevTab.title !== dynamicTitle) prevTab.title = dynamicTitle;
			if (prevTab.kind !== kind) prevTab.kind = kind;
			if (prevTab.layout !== nextLayout) prevTab.layout = nextLayout;
			if (!splitTreeEquals(prevTab.splitTree, nextSplitTree)) {
				prevTab.splitTree = nextSplitTree;
			}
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
			splitTree: nextSplitTree,
			ratios: Array.isArray(tab.ratios) ? tab.ratios : undefined,
			gridRatios: nextGrid,
			zoomedPane: nextZoomed,
			panes: nextPanes,
			activePaneId: nextPanes[0]?.id ?? ''
		};
	}

	private reconcilePane(pane: SessionPane, prev: Pane | undefined, computerId = 'local'): Pane {
		const scopedPaneId = this.scopePaneId(computerId, pane.seat_id);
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
			if (prev.seat !== pane.seat_id) prev.seat = pane.seat_id;
			return prev;
		}

		return {
			id: scopedPaneId,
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

	private isConstrainedNetwork(): boolean {
		if (typeof navigator === 'undefined') return false;
		const conn = (
			navigator as unknown as {
				connection?: { effectiveType?: string; saveData?: boolean };
			}
		).connection;
		if (!conn) return false;
		if (conn.saveData) return true;
		return (
			conn.effectiveType === 'slow-2g' ||
			conn.effectiveType === '2g' ||
			conn.effectiveType === '3g'
		);
	}

	private schedulePrewarmOtherWorkspaces() {
		if (this.prewarmScheduled || typeof window === 'undefined') return;
		this.prewarmScheduled = true;
		// On Slow 4G / 3G / 2G / Save-Data networks, avoid eagerly pre-warming off-screen
		// background tab WebSockets until the user explicitly selects that workspace.
		if (this.isConstrainedNetwork()) return;
		// Ovis-style lean cache: pre-warm ONLY the active tab of the first other workspace
		// once initial load settles so switching workspaces is instant without flooding DOM nodes.
		const runPrewarm = () => {
			for (const ws of this.workspaces) {
				if (ws.id === 'pending' || ws.id === this.activeWorkspace.id) continue;
				const comp = this.computerById(ws.computerId);
				if (comp && !comp.isLocal && (comp.status !== 'connected' || comp.wsOk === false)) {
					continue;
				}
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
		if (latticeSettings.data.terminalFontSize !== clamped) {
			latticeSettings.update('terminalFontSize', clamped);
		}
	}

	openSettings(page?: SettingsPageId) {
		this.settingsInitialPage = page ?? 'appearance';
		this.settingsStartAtList = page === undefined;
		this.settingsModalOpen = true;
	}

	closeSettings() {
		this.settingsModalOpen = false;
	}

	setTheme(mode: 'dark' | 'light') {
		if (latticeSettings.effectiveTheme !== mode) {
			latticeSettings.update('themeMode', mode);
		} else {
			latticeSettings.applyToDocument();
		}
		if (typeof document !== 'undefined') {
			document.documentElement.dataset.theme = mode;
			document.documentElement.classList.toggle('dark', mode === 'dark');
			const meta = document.querySelector('meta[name="theme-color"]:not([media])') as HTMLMetaElement | null;
			if (meta) meta.content = mode === 'light' ? '#FFFFFF' : '#000000';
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
		if (!ws || !tab) return;
		tab.layout = layout;
		void this.rpcFor(ws.computerId, 'session.tab.layout', {
			workspace_id: ws.rawId,
			tab_id: tabId,
			layout
		}).catch(() => {});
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
		if (!ws) return;
		if (tab) {
			if (patch.layout) tab.layout = patch.layout;
			if (patch.ratios) tab.ratios = patch.ratios;
			if (patch.gridRatios) tab.gridRatios = { ...patch.gridRatios };
		}
		void this.rpcFor(ws.computerId, 'session.tab.layout', {
			workspace_id: ws.rawId,
			tab_id: tabId,
			...(patch.layout ? { layout: patch.layout } : {}),
			...(patch.ratios ? { ratios: patch.ratios } : {}),
			...(patch.gridRatios ? { grid_ratios: patch.gridRatios } : {})
		}).catch(() => {});
	}

	saveSplitNodeRatio(workspaceId: string, tabId: string, splitId: string, ratio: number) {
		const ws = this.workspaces.find((w) => w.id === workspaceId);
		const tab = ws?.tabs.find((t) => t.id === tabId);
		if (!ws || !tab) return;
		const clamped = Math.round(Math.max(0.1, Math.min(0.9, ratio)) * 1000) / 1000;
		if (tab.splitTree) {
			tab.splitTree = setSplitRatioInTree(tab.splitTree, splitId, clamped);
		}
		void this.rpcFor(ws.computerId, 'session.tab.layout', {
			workspace_id: ws.rawId,
			tab_id: tabId,
			split_id: splitId,
			ratio: clamped
		}).catch(() => {});
	}

	setZoomedPane(workspaceId: string, tabId: string, paneId: string | null) {
		const ws = this.workspaces.find((w) => w.id === workspaceId);
		const tab = ws?.tabs.find((t) => t.id === tabId);
		if (!ws || !tab) return;
		tab.zoomedPane = paneId;
		const seatId = paneId ? (tab.panes.find((p) => p.id === paneId)?.seat ?? this.parsePaneKey(paneId).seatId) : null;
		if (seatId) {
			void this.rpcFor(ws.computerId, 'session.pane.zoom', { target: seatId, mode: 'on' }).catch(() => {});
		} else {
			void this.rpcFor(ws.computerId, 'session.tab.layout', {
				workspace_id: ws.rawId,
				tab_id: tabId,
				zoomed_pane: null
			}).catch(() => {});
		}
	}

	syncViewportWidth(width: number) {
		const mobile = width <= 768;
		if (mobile !== this.isMobile) {
			this.isMobile = mobile;
			if (mobile) this.sidebarOpen = false;
		}
	}

	showToast(title: string, durationMs = 2600) {
		if (this.toastTimer) clearTimeout(this.toastTimer);
		this.toast = { id: this.nextId('toast'), title };
		this.toastTimer = setTimeout(() => {
			this.toast = null;
		}, durationMs);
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
			if (ws.computerId && this.activeComputerId !== ws.computerId) {
				this.activeComputerId = ws.computerId;
				this.activeComputerError = null;
			}
			this.recordWorkspaceVisit(ws.id);
		}
		if (tabChanged) ws.activeTabId = targetTab.id;
		if (paneChanged && targetPane) targetTab.activePaneId = targetPane.id;
		// If the tab is zoomed onto a different pane, follow the explicitly clicked pane so
		// clicking another pane in the left nav is never hidden behind the old zoomed pane.
		if (paneId && targetPane && targetTab.zoomedPane && targetTab.zoomedPane !== targetPane.id) {
			targetTab.zoomedPane = targetPane.id;
		}

		this.touchMountedTab(ws.id, targetTab.id);

		if (wsChanged || tabChanged || paneChanged) {
			this.schedulePresencePublish();
		}
		if (targetPane?.status === 'done') {
			const seatId = targetPane.id;
			queueMicrotask(() => this.markPaneSeen(seatId));
		}
	}

	selectWorkspace(workspaceId: string) {
		this.commitSelection(workspaceId);
		void this.refreshActiveHostMetrics();
	}

	selectTab(workspaceId: string, tabId: string) {
		this.commitSelection(workspaceId, tabId);
	}

	focusPane(workspaceId: string, tabId: string, paneId: string) {
		this.commitSelection(workspaceId, tabId, paneId);
		if (!this.isMobile && typeof requestAnimationFrame === 'function') {
			requestAnimationFrame(() => {
				if (this.activePane?.id === paneId) {
					this.terminalApis.get(paneId)?.focus();
				}
			});
		}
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

	async createWorkspace(name: string, targetComputerId?: string) {
		const trimmed = name.trim();
		if (!trimmed) return;
		const cid =
			targetComputerId && this.computers.some((c) => c.id === targetComputerId)
				? targetComputerId
				: this.activeWorkspace?.computerId || this.activeComputerId || 'local';
		const targetComp = this.computerById(cid);
		try {
			const prevRev = this.getMachineRev(cid);
			const res = (await this.rpcFor(cid, 'session.workspace.open', { name: trimmed })) as {
				workspace_id?: string;
			};
			await this.syncAfterMutation(prevRev, cid);
			const scopedId = res?.workspace_id ? this.scopeWorkspaceId(cid, res.workspace_id) : null;
			const created =
				(scopedId ? this.workspaces.find((ws) => ws.id === scopedId) : undefined) ??
				this.workspaces.find((ws) => ws.computerId === cid && ws.name === trimmed);
			if (created) this.selectWorkspace(created.id);
			this.showToast(
				this.hasMultipleConnectedMachines && targetComp
					? `Created ${trimmed} on ${targetComp.label}`
					: `Created ${trimmed}`
			);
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
		const targetWs =
			(workspaceIdOverride ? this.workspaces.find((w) => w.id === workspaceIdOverride) : undefined) ??
			this.activeWorkspace;
		if (!targetWs || targetWs.id === 'pending') return;
		const cid = targetWs.computerId || 'local';
		const program = programOverride || (kind === 'shell' ? 'sh' : this.preferred.program);
		const launchArgs = buildAgentLaunchArgs(program, latticeSettings.data);
		const preset = HARNESS_PRESETS.find((p) => p.program === program);
		const name = customTitle?.trim() || (preset ? preset.label : kind === 'shell' ? 'shell' : program);
		try {
			const prevRev = this.getMachineRev(cid);
			const created = (await this.rpcFor(cid, 'session.tab.open', {
				workspace_id: targetWs.rawId,
				name,
				program,
				...(launchArgs.length > 0 ? { args: launchArgs } : {})
			})) as { tab_id?: string };
			await this.syncAfterMutation(prevRev, cid);
			if (created.tab_id) {
				this.selectTab(targetWs.id, created.tab_id);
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
		if (!ws) return;
		const cid = ws.computerId || 'local';
		const prevName = ws.name;
		ws.name = trimmed;
		try {
			const prevRev = this.getMachineRev(cid);
			await this.rpcFor(cid, 'session.workspace.rename', { workspace_id: ws.rawId, name: trimmed });
			await this.syncAfterMutation(prevRev, cid);
			this.showToast(`Renamed workspace to ${trimmed}`);
		} catch (err) {
			ws.name = prevName;
			this.showToast(err instanceof Error ? err.message : 'could not rename workspace');
		}
	}

	async moveWorkspace(workspaceId: string, direction: 'up' | 'down') {
		const ws = this.workspaces.find((w) => w.id === workspaceId);
		if (!ws) return;
		const cid = ws.computerId || 'local';
		try {
			const prevRev = this.getMachineRev(cid);
			await this.rpcFor(cid, 'session.workspace.move', { workspace_id: ws.rawId, direction });
			await this.syncAfterMutation(prevRev, cid);
		} catch (err) {
			this.showToast(err instanceof Error ? err.message : 'could not move workspace');
		}
	}

	private applyCloseNextFocus(
		cid: string,
		wasViewingClosed: boolean,
		res: {
			respawned?: boolean;
			next_focus?: { workspace_id?: string | null; tab_id?: string | null; seat_id?: string | null } | null;
		} | null
	) {
		if (!wasViewingClosed || !res?.next_focus?.workspace_id) return;
		const nextWsId = this.scopeWorkspaceId(cid, res.next_focus.workspace_id);
		const nextTabId = res.next_focus.tab_id || undefined;
		const nextPaneId = res.next_focus.seat_id ? this.scopePaneId(cid, res.next_focus.seat_id) : undefined;
		if (this.workspaces.some((w) => w.id === nextWsId)) {
			this.commitSelection(nextWsId, nextTabId, nextPaneId);
		}
	}

	private async rpcCloseWithLastRespawn(
		cid: string,
		method: 'session.workspace.close' | 'session.tab.close' | 'session.pane.close',
		params: Record<string, unknown>,
		fallbackCwd?: string
	): Promise<{
		respawned?: boolean;
		respawned_workspace_id?: string | null;
		next_focus?: { workspace_id?: string | null; tab_id?: string | null; seat_id?: string | null } | null;
	}> {
		try {
			return (await this.rpcFor(cid, method, params)) as {
				respawned?: boolean;
				respawned_workspace_id?: string | null;
				next_focus?: { workspace_id?: string | null; tab_id?: string | null; seat_id?: string | null } | null;
			};
		} catch (err) {
			const msg = err instanceof Error ? err.message : String(err || '');
			if (!/cannot close the last/i.test(msg)) throw err;
			// Older remote hosts refuse closing the last workspace/tab/pane: create a fresh
			// workspace + pane + shell on that machine first, then close the original cleanly.
			const openParams: Record<string, unknown> = { name: 'shell' };
			if (fallbackCwd) openParams.cwd = fallbackCwd;
			const opened = (await this.rpcFor(cid, 'session.workspace.open', openParams)) as {
				workspace_id?: string;
			};
			const retried = (await this.rpcFor(cid, method, params)) as {
				next_focus?: { workspace_id?: string | null; tab_id?: string | null; seat_id?: string | null } | null;
			};
			return {
				...(retried || {}),
				respawned: true,
				respawned_workspace_id: opened?.workspace_id || null,
				next_focus: opened?.workspace_id
					? { workspace_id: opened.workspace_id, tab_id: null, seat_id: null }
					: retried?.next_focus || null
			};
		}
	}

	async closeWorkspace(workspaceId: string, opts: { force?: boolean } = {}) {
		const ws = this.workspaces.find((w) => w.id === workspaceId);
		if (!ws) return;
		const lockKey = `ws:${workspaceId}`;
		if (this.closingTargets.has(lockKey)) return;
		const cid = ws.computerId || 'local';
		const wasViewing = this.activeWorkspaceId === workspaceId;
		const others = this.otherViewersOnWorkspace(workspaceId);
		if (!opts.force && others.length > 0) {
			this.showToast(`In use by ${others.map((v) => v.name).join(', ')} — wait or Force close`);
			this.promptForceClose({
				kind: 'workspace',
				label: ws.name || workspaceId,
				viewers: others,
				onForce: () => this.closeWorkspace(workspaceId, { force: true })
			});
			return;
		}
		this.closingTargets.add(lockKey);
		try {
			const prevRev = this.getMachineRev(cid);
			const res = await this.rpcCloseWithLastRespawn(
				cid,
				'session.workspace.close',
				{
					workspace_id: ws.rawId,
					session_id: this.selfPresence?.sessionId || '',
					force: Boolean(opts.force)
				},
				ws.path
			);
			await this.syncAfterMutation(prevRev, cid);
			this.applyCloseNextFocus(cid, wasViewing, res);
			this.showToast(
				res?.respawned
					? 'Closed workspace · started fresh shell'
					: opts.force
						? 'Force-closed workspace'
						: 'Closed workspace'
			);
		} catch (err) {
			const e = err as Error & { reason?: string; status?: number; viewers?: PresenceViewer[] };
			if (!opts.force && (e.reason === 'viewer_conflict' || e.status === 409)) {
				this.promptForceClose({
					kind: 'workspace',
					label: ws.name || workspaceId,
					viewers: e.viewers || others,
					onForce: () => this.closeWorkspace(workspaceId, { force: true })
				});
			}
			this.showToast(e instanceof Error ? e.message : 'could not close workspace');
		} finally {
			this.closingTargets.delete(lockKey);
		}
	}

	async renameTab(workspaceId: string, tabId: string, name: string) {
		const trimmed = name.trim();
		if (!trimmed) return;
		const ws = this.workspaces.find((w) => w.id === workspaceId);
		if (!ws) return;
		const cid = ws.computerId || 'local';
		const tab = ws.tabs.find((t) => t.id === tabId);
		const prevTitle = tab?.title;
		if (tab) tab.title = trimmed;
		try {
			const prevRev = this.getMachineRev(cid);
			await this.rpcFor(cid, 'session.tab.rename', {
				workspace_id: ws.rawId,
				tab_id: tabId,
				name: trimmed
			});
			await this.syncAfterMutation(prevRev, cid);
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
		const ws = this.workspaces.find((w) => w.id === workspaceId);
		if (!ws) return;
		const cid = ws.computerId || 'local';
		const dst = opts.targetWorkspaceId
			? this.workspaces.find((w) => w.id === opts.targetWorkspaceId)
			: undefined;
		if (dst && dst.computerId !== cid) {
			this.showToast('Cannot move tabs across different machines');
			return;
		}
		try {
			const prevRev = this.getMachineRev(cid);
			const params: Record<string, string> = { workspace_id: ws.rawId, tab_id: tabId };
			if (opts.direction) params.direction = opts.direction;
			if (dst) params.target_workspace_id = dst.rawId;
			await this.rpcFor(cid, 'session.tab.move', params);
			await this.syncAfterMutation(prevRev, cid);
			if (dst) {
				this.selectTab(dst.id, tabId);
				this.showToast(`Moved tab to ${dst.name}`);
			}
		} catch (err) {
			this.showToast(err instanceof Error ? err.message : 'could not move tab');
		}
	}

	async closeTab(workspaceId?: string, tabId?: string, opts: { force?: boolean } = {}) {
		const wsId = workspaceId ?? this.activeWorkspace.id;
		const tId = tabId ?? this.activeTab.id;
		const ws = this.workspaces.find((w) => w.id === wsId);
		if (!ws) return;
		const lockKey = `tab:${wsId}:${tId}`;
		if (this.closingTargets.has(lockKey)) return;
		const cid = ws.computerId || 'local';
		const tab = ws.tabs.find((t) => t.id === tId);
		const wasViewing = this.activeWorkspaceId === wsId && ws.activeTabId === tId;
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
		this.closingTargets.add(lockKey);
		try {
			const prevRev = this.getMachineRev(cid);
			const res = await this.rpcCloseWithLastRespawn(
				cid,
				'session.tab.close',
				{
					workspace_id: ws.rawId,
					tab_id: tId,
					session_id: this.selfPresence?.sessionId || '',
					force: Boolean(opts.force)
				},
				ws.path
			);
			await this.syncAfterMutation(prevRev, cid);
			this.applyCloseNextFocus(cid, wasViewing, res);
			this.showToast(
				res?.respawned
					? 'Closed tab · started fresh shell'
					: opts.force
						? 'Force-closed tab'
						: 'Closed tab'
			);
		} catch (err) {
			const e = err as Error & { reason?: string; status?: number; viewers?: PresenceViewer[] };
			if (!opts.force && (e.reason === 'viewer_conflict' || e.status === 409)) {
				this.promptForceClose({
					kind: 'tab',
					label: tab?.title || tId,
					viewers: e.viewers || others,
					onForce: () => this.closeTab(wsId, tId, { force: true })
				});
			}
			this.showToast(e instanceof Error ? e.message : 'could not close tab');
		} finally {
			this.closingTargets.delete(lockKey);
		}
	}

	async addPane(
		directionOrLayout: SplitDirection | PaneLayout = 'right',
		kind?: PaneKind,
		programOverride?: string,
		targetPaneId?: string
	) {
		const loc = targetPaneId ? this.findPaneLocation(targetPaneId) : null;
		const ws = loc?.ws ?? this.activeWorkspace;
		const tab = loc?.tab ?? this.activeTab;
		if (!ws || ws.id === 'pending' || !tab) return;
		const anchorPane =
			loc?.pane ??
			tab.panes.find((p) => p.id === tab.activePaneId) ??
			tab.panes[tab.panes.length - 1];
		const cid = ws.computerId || 'local';
		const paneKind = kind ?? 'shell';
		const program = programOverride || (paneKind === 'shell' ? 'sh' : this.preferred.program);
		const launchArgs = buildAgentLaunchArgs(program, latticeSettings.data);
		const direction: SplitDirection =
			directionOrLayout === 'split-v' || directionOrLayout === 'down'
				? 'down'
				: directionOrLayout === 'left'
					? 'left'
					: directionOrLayout === 'up'
						? 'up'
						: 'right';
		try {
			const prevRev = this.getMachineRev(cid);
			const created = (await this.rpcFor(cid, 'session.pane.split', {
				workspace_id: ws.rawId,
				tab_id: tab.id,
				...(anchorPane ? { target: anchorPane.seat || this.parsePaneKey(anchorPane.id).seatId } : {}),
				direction,
				program,
				...(launchArgs.length > 0 ? { args: launchArgs } : {})
			})) as { seat_id?: string };
			await this.syncAfterMutation(prevRev, cid);
			if (created.seat_id) {
				this.focusPane(ws.id, tab.id, this.scopePaneId(cid, created.seat_id));
			}
		} catch (err) {
			this.showToast(err instanceof Error ? err.message : 'could not open pane');
		}
	}

	async renamePane(target: string, name: string) {
		const trimmed = name.trim();
		let matchedWs: WorkspaceItem | null = null;
		let matchedPane: Pane | null = null;
		let prevName: string | undefined;
		for (const ws of this.workspaces) {
			for (const tab of ws.tabs) {
				for (const pn of tab.panes) {
					if (pn.id === target || `${ws.code}:${tab.code}:${pn.code}` === target) {
						matchedWs = ws;
						matchedPane = pn;
						prevName = pn.name;
						pn.name = trimmed || undefined;
						break;
					}
				}
				if (matchedPane) break;
			}
			if (matchedPane) break;
		}
		const cid = matchedWs?.computerId || this.parsePaneKey(target).computerId;
		const rpcTarget = matchedPane?.seat || this.parsePaneKey(target).seatId;
		try {
			const prevRev = this.getMachineRev(cid);
			await this.rpcFor(cid, 'session.pane.rename', {
				target: rpcTarget,
				name: trimmed,
				clear: trimmed.length === 0
			});
			await this.syncAfterMutation(prevRev, cid);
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
		const cid = loc?.ws.computerId || this.parsePaneKey(target).computerId;
		const rpcTarget = loc?.pane.seat || this.parsePaneKey(target).seatId;
		const dst = opts.targetWorkspaceId
			? this.workspaces.find((w) => w.id === opts.targetWorkspaceId)
			: undefined;
		if (dst && dst.computerId !== cid) {
			this.showToast('Cannot move panes across different machines');
			return;
		}
		try {
			const prevRev = this.getMachineRev(cid);
			const params: Record<string, string> = { target: rpcTarget };
			if (opts.direction) params.direction = opts.direction;
			if (dst) params.target_workspace_id = dst.rawId;
			if (typeof opts.index === 'number' && Number.isInteger(opts.index)) {
				params.index = String(opts.index);
			}
			await this.rpcFor(cid, 'session.pane.move', params);
			await this.syncAfterMutation(prevRev, cid);
			if (dst) {
				this.showToast(`Moved pane to ${dst.name}`);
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
		const cid = loc?.ws.computerId || this.parsePaneKey(target).computerId;
		const rpcTarget = loc?.pane.seat || this.parsePaneKey(target).seatId;
		if (!opts.force && latticeSettings.isPaneLocked(loc?.pane.id || target)) {
			this.showToast('Pane is locked — unlock it from the pane menu to close');
			return;
		}
		const lockKey = `pane:${cid}:${rpcTarget}`;
		if (this.closingTargets.has(lockKey)) return;
		const wasViewing = loc
			? this.activeWorkspaceId === loc.ws.id &&
				loc.ws.activeTabId === loc.tab.id &&
				(loc.tab.activePaneId === loc.pane.id || loc.tab.panes.length <= 1)
			: true;
		const others = loc
			? this.otherViewersOnPane(loc.ws.id, loc.tab.id, loc.pane.id)
			: this.viewers.filter((v) => v.paneId === target && this.isOtherBlockingViewer(v));
		const label = loc ? (loc.tab.panes.length > 1 ? loc.pane.name || loc.pane.model : loc.tab.title) : target;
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
		this.closingTargets.add(lockKey);
		try {
			const prevRev = this.getMachineRev(cid);
			const res = await this.rpcCloseWithLastRespawn(
				cid,
				'session.pane.close',
				{
					target: rpcTarget,
					session_id: this.selfPresence?.sessionId || '',
					force: Boolean(opts.force)
				},
				loc?.ws.path
			);
			await this.syncAfterMutation(prevRev, cid);
			this.applyCloseNextFocus(cid, wasViewing, res);
			this.showToast(
				res?.respawned
					? 'Closed pane · started fresh shell'
					: opts.force
						? 'Force-closed pane'
						: loc && loc.tab.panes.length <= 1
							? 'Closed tab'
							: 'Closed pane'
			);
		} catch (err) {
			const e = err as Error & { reason?: string; status?: number; viewers?: PresenceViewer[] };
			if (!opts.force && (e.reason === 'viewer_conflict' || e.status === 409)) {
				this.promptForceClose({
					kind: loc && loc.tab.panes.length <= 1 ? 'tab' : 'pane',
					label,
					viewers: e.viewers || others,
					onForce: () => this.closePane(target, { force: true })
				});
			}
			this.showToast(e instanceof Error ? e.message : 'could not close pane');
		} finally {
			this.closingTargets.delete(lockKey);
		}
	}

	clearPane(paneId?: string) {
		const pane = paneId ? this.activeTab?.panes?.find((item) => item.id === paneId) : this.activePane;
		if (!pane) return;
		this.sendPaneRawInput(pane.id, '\x0c');
		this.showToast('Cleared terminal');
	}

	async copyScreen(paneId?: string, overrideText?: string) {
		const pane = paneId ? this.activeTab?.panes?.find((item) => item.id === paneId) : this.activePane;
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
		this.activeComputerId = computerId;
		this.activeComputerError = null;
		const hostWs = this.workspaces.find((ws) => ws.computerId === computerId);
		if (hostWs) {
			this.commitSelection(hostWs.id);
		} else {
			void this.refreshMachine(computerId, { silent: true }).then(() => {
				const loaded = this.workspaces.find((ws) => ws.computerId === computerId);
				if (loaded) this.commitSelection(loaded.id);
			});
		}
		this.showToast(`Target: ${this.activeComputer.label}`);
	}

	useLocalComputer() {
		this.selectComputer('local');
	}

	findComputerConflict(
		mode: 'ssh' | 'tailcat',
		label: string,
		target: string,
		remotePort = DEFAULT_LATTICE_PORT
	): Computer | null {
		const normLabel = label.trim().toLowerCase();
		const normTarget = normalizeHostToken(mode, target, remotePort);
		for (const comp of this.computers) {
			if (comp.isLocal) continue;
			if (normLabel && comp.label.trim().toLowerCase() === normLabel) {
				return comp;
			}
			const existingMode = comp.mode === 'ssh' ? 'ssh' : 'tailcat';
			const existingHost = normalizeHostToken(existingMode, comp.tunnelId, comp.remotePort ?? DEFAULT_LATTICE_PORT);
			if (normTarget && existingHost && normTarget === existingHost) {
				return comp;
			}
		}
		return null;
	}

	async addComputer(
		modeOrOpts:
			| 'ssh'
			| 'tailcat'
			| {
					mode: 'ssh' | 'tailcat';
					label: string;
					tailcat?: string;
					ssh?: string;
					remotePort?: number;
					derp_mode?: 'public' | 'private' | 'hybrid' | 'off' | null;
					derp_server?: string | null;
					mtls?: boolean;
					mtls_required?: boolean;
					mtls_port?: number | null;
					mtls_server_name?: string | null;
					mtls_fingerprint?: string | null;
					mtls_certs?: MtlsCertUploadPayload | null;
			  },
		labelArg?: string,
		targetArg?: string,
		remotePortArg = DEFAULT_LATTICE_PORT,
		mtlsArg?: {
			derp_mode?: 'public' | 'private' | 'hybrid' | 'off' | null;
			derp_server?: string | null;
			mtls?: boolean;
			mtls_required?: boolean;
			mtls_port?: number | null;
			mtls_server_name?: string | null;
			mtls_fingerprint?: string | null;
			mtls_certs?: MtlsCertUploadPayload | null;
		}
	) {
		const isObj = typeof modeOrOpts === 'object';
		const mode: 'ssh' | 'tailcat' = isObj ? modeOrOpts.mode : modeOrOpts;
		const cleanLabel = String(isObj ? modeOrOpts.label : labelArg ?? '').trim();
		const cleanTarget = String(
			isObj ? (mode === 'tailcat' ? modeOrOpts.tailcat : modeOrOpts.ssh) ?? '' : targetArg ?? ''
		).trim();
		const remotePort = isObj ? (modeOrOpts.remotePort ?? DEFAULT_LATTICE_PORT) : remotePortArg;
		const mtlsOpts = isObj ? modeOrOpts : mtlsArg;
		const portNum =
			Number.isInteger(remotePort) && remotePort > 0 && remotePort <= 65535
				? remotePort
				: DEFAULT_LATTICE_PORT;
		if (!cleanLabel || !cleanTarget) throw new Error('Label and target address are required');
		const conflict = this.findComputerConflict(mode, cleanLabel, cleanTarget, portNum);
		if (conflict) {
			const existingMethod = conflict.mode === 'tailcat' ? 'Tailcat' : 'SSH';
			const requestedMethod = mode === 'tailcat' ? 'Tailcat' : 'SSH';
			throw new Error(
				conflict.mode !== mode
					? `Host "${conflict.label}" is already connected via ${existingMethod} and cannot also be connected via ${requestedMethod}. Remove the ${existingMethod} connection first.`
					: `Host "${conflict.label}" is already connected via ${existingMethod}.`
			);
		}
		const body: Record<string, unknown> =
			mode === 'ssh'
				? { mode, label: cleanLabel, ssh: cleanTarget, remote_port: portNum }
				: { mode, label: cleanLabel, tailcat: cleanTarget, remote_port: portNum };
		if (mode === 'tailcat' && mtlsOpts?.derp_mode) {
			body.derp_mode = mtlsOpts.derp_mode;
		}
		if (mode === 'tailcat' && mtlsOpts?.derp_server) {
			body.derp_server = mtlsOpts.derp_server;
		}
		if (mtlsOpts?.mtls !== undefined) body.mtls = Boolean(mtlsOpts.mtls);
		if (mtlsOpts?.mtls_required !== undefined) body.mtls_required = Boolean(mtlsOpts.mtls_required);
		if (mtlsOpts?.mtls) {
			if (mtlsOpts.mtls_port !== undefined && mtlsOpts.mtls_port !== null) {
				body.mtls_port = mtlsOpts.mtls_port;
			}
			if (mtlsOpts.mtls_server_name && mtlsOpts.mtls_server_name.trim()) {
				body.mtls_server_name = mtlsOpts.mtls_server_name.trim();
			}
			if (mtlsOpts.mtls_fingerprint && mtlsOpts.mtls_fingerprint.trim()) {
				body.mtls_fingerprint = mtlsOpts.mtls_fingerprint.trim();
			}
			if (mtlsOpts.mtls_certs) {
				body.mtls_certs = mtlsOpts.mtls_certs;
			}
		}
		const res = await fetch('/api/machines', {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify(body)
		});
		const payload = await res.json().catch(() => ({}));
		if (!res.ok) throw new Error(payload.error || res.statusText);
		this.addComputerOpen = false;
		await this.loadComputers();
		if (payload.id) {
			await this.refreshMachine(payload.id, { silent: true });
			this.selectComputer(payload.id);
		}
		this.showToast(mode === 'ssh' ? `SSH ${cleanLabel}` : `Tailcat ${cleanLabel}`);
		return { ok: true as const, id: payload.id as string | undefined };
	}

	async renameComputer(computerId: string, label: string) {
		return this.updateComputerConnection(computerId, { label });
	}

	async updateComputerConnection(
		computerId: string,
		patch: {
			label?: string;
			tailcat?: string;
			endpoint?: string;
			ssh?: string;
			derp_mode?: 'public' | 'private' | 'hybrid' | 'off' | null;
			derp_server?: string | null;
			never_auto_remove?: boolean;
			mtls?: boolean;
			mtls_required?: boolean;
			mtls_port?: number | null;
			mtls_server_name?: string | null;
			mtls_fingerprint?: string | null;
			mtls_certs?: MtlsCertUploadPayload | null;
			mtls_clear_certs?: boolean;
		}
	) {
		const isLocal = computerId === 'local';
		const payload: Record<string, unknown> = isLocal ? {} : { ...patch };
		if (isLocal) {
			if (patch.label !== undefined) payload.label = patch.label;
			if (patch.mtls !== undefined) payload.mtls = patch.mtls;
			if (patch.mtls_required !== undefined) payload.mtls_required = patch.mtls_required;
			if (patch.mtls_port !== undefined) payload.mtls_port = patch.mtls_port;
			if (patch.mtls_certs !== undefined) payload.mtls_certs = patch.mtls_certs;
			if (patch.mtls_clear_certs !== undefined) payload.mtls_clear_certs = patch.mtls_clear_certs;
		}
		const res = await fetch(`/api/machines/${encodeURIComponent(computerId)}`, {
			method: 'PATCH',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify(payload)
		});
		const body = await res.json().catch(() => ({}));
		if (!res.ok) throw new Error(body.error || res.statusText);
		await this.loadComputers();
		const hasMtlsUpdate =
			patch.mtls !== undefined ||
			patch.mtls_required !== undefined ||
			patch.mtls_port !== undefined ||
			patch.mtls_server_name !== undefined ||
			patch.mtls_fingerprint !== undefined ||
			patch.mtls_certs !== undefined ||
			patch.mtls_clear_certs !== undefined;
		if (hasMtlsUpdate && !patch.tailcat && !patch.endpoint && !patch.ssh && patch.label === undefined) {
			this.showToast(
				patch.mtls === true
					? 'mTLS enabled'
					: patch.mtls === false
						? 'mTLS disabled'
						: 'Updated mTLS settings'
			);
		} else if (!patch.tailcat && !patch.endpoint && !patch.ssh && !hasMtlsUpdate && patch.label !== undefined) {
			this.showToast('Renamed machine');
		} else {
			this.showToast('Updated connection');
		}
	}

	// Tracks one-time mTLS fallback toast notifications per machine connection cycle (ADR-0024).
	private mtlsFallbackNotified = new Map<string, string>();
	derpConfig = $state<{
		mode: 'public' | 'private' | 'hybrid' | 'off';
		active_server: string | null;
		servers: Array<{
			id: string;
			name: string;
			hostname?: string | null;
			derp_map_url?: string | null;
			region_id: number;
			derp_port: number;
			stun_port: number;
			ipv4?: string | null;
			ipv6?: string | null;
			cert_sha256?: string | null;
			derp_path?: string | null;
			auth_header?: string | null;
			has_auth_key?: boolean;
			has_client_mtls?: boolean;
			allow_private_ip?: boolean;
		}>;
	} | null>(null);

	notifyMtlsFallback(hostLabel: string, transport: string | null | undefined, reason: string | null | undefined) {
		const primary =
			transport === 'ssh-tunnel' || transport === 'ssh'
				? 'SSH tunnel'
				: transport === 'tailcat-wireguard' || transport === 'tailcat'
					? 'Tailcat WireGuard'
					: transport || 'primary transport';
		const detail = reason ? ` (${reason})` : '';
		this.showToast(`mTLS fell back to ${primary} for ${hostLabel}${detail}`, 6000);
	}

	async decodeMtlsPairingBundle(bundle: string, passphrase = ''): Promise<{
		host_label: string;
		server_name: string;
		mtls_port: number;
		server_fingerprint_sha256: string;
		ca_fingerprint_sha256: string;
		client_cn: string;
		not_after: string;
		ca_pem: string;
		client_cert_pem: string;
		client_key_pem: string;
	}> {
		const res = await fetch('/api/tls/decode-pairing-bundle', {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ bundle, passphrase })
		});
		const body = await res.json().catch(() => ({}));
		if (!res.ok || !body.ok) {
			throw new Error(body.error || 'Could not decode mTLS pairing bundle');
		}
		return body;
	}

	async inspectTailcatAddress(address: string): Promise<{
		is_self_hosted: boolean;
		derp_host: string | null;
		derp_port: number | null;
		derp_url: string | null;
		region_id: number | null;
		matched_server_id: string | null;
		matched_server_name: string | null;
		has_preshared_key: boolean;
	} | null> {
		try {
			const res = await fetch('/api/tailcat/inspect', {
				method: 'POST',
				headers: { 'content-type': 'application/json' },
				body: JSON.stringify({ address })
			});
			if (!res.ok) return null;
			const body = await res.json();
			return body?.ok ? body : null;
		} catch {
			return null;
		}
	}

	async loadDerpConfig() {
		try {
			const res = await fetch('/api/tailcat/derp', { cache: 'no-store' });
			if (!res.ok) return null;
			const body = await res.json();
			this.derpConfig = {
				mode: body.mode ?? 'public',
				active_server: body.active_server ?? null,
				servers: Array.isArray(body.servers) ? body.servers : []
			};
			return this.derpConfig;
		} catch {
			return null;
		}
	}

	async saveDerpSettings(patch: { mode?: 'public' | 'private' | 'hybrid' | 'off'; active_server?: string | null }) {
		const res = await fetch('/api/tailcat/derp', {
			method: 'PUT',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify(patch)
		});
		const body = await res.json().catch(() => ({}));
		if (!res.ok) throw new Error(body.error || 'Could not save DERP settings');
		this.derpConfig = {
			mode: body.mode ?? 'public',
			active_server: body.active_server ?? null,
			servers: Array.isArray(body.servers) ? body.servers : []
		};
		return this.derpConfig;
	}

	async upsertPrivateDerpServer(server: {
		id?: string;
		name: string;
		hostname?: string;
		derp_map_url?: string;
		region_id?: number;
		derp_port?: number;
		stun_port?: number;
		ipv4?: string;
		ipv6?: string;
		cert_sha256?: string;
		ca_pem?: string;
		auth_key?: string;
		clear_auth_key?: boolean;
		auth_header?: string;
		derp_path?: string;
		client_cert_pem?: string;
		client_key_pem?: string;
		clear_client_mtls?: boolean;
		allow_private_ip?: boolean;
	}) {
		const res = await fetch('/api/tailcat/derp/servers', {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify(server)
		});
		const body = await res.json().catch(() => ({}));
		if (!res.ok) throw new Error(body.error || 'Could not save private DERP server');
		this.derpConfig = {
			mode: body.mode ?? 'public',
			active_server: body.active_server ?? null,
			servers: Array.isArray(body.servers) ? body.servers : []
		};
		return this.derpConfig;
	}

	async testPrivateDerpServer(payload: {
		id?: string;
		hostname?: string;
		derp_map_url?: string;
		derp_port?: number;
		derp_path?: string;
		auth_key?: string;
		auth_header?: string;
		cert_sha256?: string;
		ca_pem?: string;
		client_cert_pem?: string;
		client_key_pem?: string;
	}): Promise<{
		ok: boolean;
		latency_ms?: number;
		transport?: string;
		status_code?: number;
		authenticated?: boolean;
		error?: string;
	}> {
		const res = await fetch('/api/tailcat/derp/test', {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify(payload)
		});
		const body = await res.json().catch(() => ({ ok: false, error: 'DERP probe failed' }));
		return {
			ok: Boolean(res.ok && body.ok),
			latency_ms: body.latency_ms,
			transport: body.transport,
			status_code: body.status_code,
			authenticated: body.authenticated,
			error: body.error
		};
	}

	async deletePrivateDerpServer(id: string) {
		const res = await fetch(`/api/tailcat/derp/servers/${encodeURIComponent(id)}`, { method: 'DELETE' });
		const body = await res.json().catch(() => ({}));
		if (!res.ok) throw new Error(body.error || 'Could not delete private DERP server');
		this.derpConfig = {
			mode: body.mode ?? 'public',
			active_server: body.active_server ?? null,
			servers: Array.isArray(body.servers) ? body.servers : []
		};
		return this.derpConfig;
	}

	async testMachineMtls(
		machineId: string | null,
		opts?: {
			host?: string;
			port?: number | null;
			server_name?: string | null;
			fingerprint?: string | null;
			ca_pem?: string;
			cert_pem?: string;
			key_pem?: string;
			use_host_certs?: boolean;
		}
	): Promise<MtlsTestResult> {
		const endpoint = machineId
			? `/api/machines/${encodeURIComponent(machineId)}/test-mtls`
			: '/api/machines/test-mtls';
		const body: Record<string, unknown> = {};
		if (opts?.host) body.host = opts.host;
		if (opts?.port !== undefined && opts?.port !== null) body.port = opts.port;
		if (opts?.server_name) body.server_name = opts.server_name;
		if (opts?.fingerprint) body.fingerprint = opts.fingerprint;
		if (opts?.ca_pem) body.ca_pem = opts.ca_pem;
		if (opts?.cert_pem) body.cert_pem = opts.cert_pem;
		if (opts?.key_pem) body.key_pem = opts.key_pem;
		if (opts?.use_host_certs) body.use_host_certs = true;

		const res = await fetch(endpoint, {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify(body)
		});
		const parsed = (await res.json().catch(() => ({}))) as Partial<MtlsTestResult> & { error?: string };
		if (!res.ok) {
			return {
				ok: false,
				stage: parsed.stage ?? 'certs',
				certs_valid: Boolean(parsed.certs_valid),
				handshake_ok: false,
				bridge_ok: false,
				target: parsed.target ?? null,
				protocol: null,
				cipher: null,
				key_exchange: null,
				pqc: false,
				latency_ms: null,
				peer_subject: null,
				peer_fingerprint: null,
				peer_not_after: null,
				client_subject: null,
				client_fingerprint: null,
				ca_fingerprint: null,
				using_custom_certs: false,
				error: parsed.error || res.statusText || 'mTLS test request failed'
			};
		}
		return parsed as MtlsTestResult;
	}

	async getHostTailcat(): Promise<HostTailcatStatus> {
		const res = await fetch('/api/tailcat/host');
		const body = await res.json().catch(() => ({}));
		if (!res.ok) throw new Error(body.error || res.statusText);
		return body as HostTailcatStatus;
	}

	async establishHostTailcat(regenerate = false): Promise<HostTailcatStatus> {
		const res = await fetch('/api/tailcat/host/connect', {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ regenerate })
		});
		const body = await res.json().catch(() => ({}));
		if (!res.ok) throw new Error(body.error || res.statusText);
		await this.loadComputers();
		this.showToast(
			body.address ? `Tailcat live: ${String(body.address).slice(0, 20)}…` : 'Tailcat started'
		);
		return body as HostTailcatStatus;
	}

	async disconnectHostTailcat(removeIdentity = false): Promise<HostTailcatStatus> {
		const res = await fetch('/api/tailcat/host/disconnect', {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ removeIdentity })
		});
		const body = await res.json().catch(() => ({}));
		if (!res.ok) throw new Error(body.error || res.statusText);
		await this.loadComputers();
		this.showToast('Disconnected Tailcat');
		return body as HostTailcatStatus;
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

	addTailcatComputer(label: string, tailcatAddr: string) {
		void this.addComputer('tailcat', label, tailcatAddr).catch((err) => {
			this.showToast(err instanceof Error ? err.message : 'tailcat failed');
		});
	}

	spawnAgent(agentName: string, kind: 'agent' | 'shell' = 'agent', programOverride?: string) {
		void this.createTab(kind, agentName, programOverride);
	}

	focusRelativePane(delta: number) {
		const ws = this.activeWorkspace;
		const tab = this.activeTab;
		if (!ws || !tab || tab.panes.length <= 1) return;
		const curIdx = Math.max(0, tab.panes.findIndex((p) => p.id === tab.activePaneId));
		const nextIdx = (curIdx + delta + tab.panes.length) % tab.panes.length;
		const nextPane = tab.panes[nextIdx];
		if (nextPane) this.focusPane(ws.id, tab.id, nextPane.id);
	}

	selectRelativeTab(delta: number) {
		const ws = this.activeWorkspace;
		if (!ws || ws.tabs.length <= 1) return;
		const curIdx = Math.max(0, ws.tabs.findIndex((t) => t.id === ws.activeTabId));
		const nextIdx = (curIdx + delta + ws.tabs.length) % ws.tabs.length;
		const nextTab = ws.tabs[nextIdx];
		if (nextTab) this.selectTab(ws.id, nextTab.id);
	}

	toggleZoomActivePane() {
		const ws = this.activeWorkspace;
		const tab = this.activeTab;
		const pane = this.activePane;
		if (!ws || !tab || !pane) return;
		this.setZoomedPane(ws.id, tab.id, tab.zoomedPane === pane.id ? null : pane.id);
	}

	focusActiveTerminal() {
		const pane = this.activePane;
		if (pane) this.terminalApis.get(pane.id)?.focus();
	}

	scrollActiveTerminalPages(delta: number) {
		const pane = this.activePane;
		if (pane) this.terminalApis.get(pane.id)?.scrollPages?.(delta);
	}

	cycleActivePaneLens() {
		const pane = this.activePane;
		if (pane) this.terminalApis.get(pane.id)?.cycleLens?.();
	}

	registerTerminalApi(
		seatId: string,
		api: {
			sendRawInput: (data: string) => void;
			getVisibleText: () => string;
			focus: () => void;
			scrollPages?: (delta: number) => void;
			cycleLens?: () => void;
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
