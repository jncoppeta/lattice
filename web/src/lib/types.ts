export type PaneKind = 'chat' | 'shell';
export type PaneLens = 'chat' | 'terminal';
export type ViewMode = 'chat' | 'terminal' | 'split';
export type PaneLayout = 'single' | 'split-h' | 'split-v';
export type AgentState = 'working' | 'active' | 'blocked' | 'done' | 'error' | 'idle';
export type HarnessKind = 'claude' | 'codex' | 'opencode' | 'grok' | 'agy' | 'gemini' | 'terminal';

export interface AttachmentRef {
	id: string;
	name: string;
	url: string;
	path: string;
	mime: string;
}

export interface TraceStep {
	id: string;
	label: string;
	kind: 'ran' | 'explored' | 'thought' | 'edit';
	detail?: string;
	diffStat?: string;
	status: 'ok' | 'running';
}

export interface StreamEntry {
	id: string;
	type: 'user' | 'trace' | 'assistant' | 'terminal' | 'system';
	timestamp: string;
	content?: string;
	attachments?: AttachmentRef[];
	steps?: TraceStep[];
	command?: string;
	exitCode?: number;
	codeBlock?: {
		filename: string;
		language: string;
		code: string;
	};
	agentLabel?: string;
}

export interface Pane {
	id: string;
	code: string;
	title: string;
	kind: PaneKind;
	lens: PaneLens;
	agent: string;
	harness: HarnessKind;
	model: string;
	cwd: string;
	status: 'idle' | 'thinking' | 'blocked' | 'done' | 'error';
	statusMessage?: string;
	statusProgress?: number;
	thinkingElapsed: number;
	tokensUsed: number;
	tokensLimit: number;
	entries: StreamEntry[];
	seat?: string;
}

export interface Tab {
	id: string;
	code: string;
	title: string;
	kind: PaneKind;
	layout: PaneLayout;
	panes: Pane[];
	activePaneId: string;
}

export interface WorkspaceItem {
	id: string;
	code: string;
	name: string;
	computerId: string;
	path: string;
	tabs: Tab[];
	activeTabId: string;
}

export interface Agent {
	id: string;
	name: string;
	computerId: string;
	kind: 'shell' | 'agent';
	harness: HarnessKind;
	model: string;
	state: AgentState;
	statusMessage?: string;
	elapsed: string;
	workspaceId: string;
	tabId: string;
	paneId: string;
}

export type MachineHealthStatus = 'connected' | 'reconnecting' | 'degraded' | 'offline';

export interface Computer {
	id: string;
	label: string;
	tunnelId: string;
	isLocal: boolean;
	mode: 'local' | 'ssh' | 'opentunnel';
	tunnelOpen?: boolean;
	status?: MachineHealthStatus;
	daemonOk?: boolean;
	latencyMs?: number | null;
	lastError?: string | null;
	retryInMs?: number | null;
	retryDeadlineAt?: number | null;
	lastSeenAt?: number | null;
}

export interface HostOpenTunnelStatus {
	profile: string;
	status: 'idle' | 'connecting' | 'reconnecting' | 'connected' | 'error';
	stage: string | null;
	connected: boolean;
	has_identity: boolean;
	tunnel_id: string | null;
	hostname: string | null;
	url: string | null;
	error: string | null;
}

export interface ComputerStatus {
	id: string;
	label: string;
	mode: 'local' | 'ssh' | 'opentunnel';
	ssh?: string | null;
	endpoint?: string | null;
	local_port?: number | null;
	remote_port?: number | null;
	connected_via: string;
	browser_via?: string;
	tunnel_open?: boolean;
	host_opentunnel?: HostOpenTunnelStatus;
	reachable: boolean;
	daemon_ok: boolean;
	latency_ms: number | null;
	runtime_dir?: string | null;
}

export interface ContextMenuItem {
	id: string;
	label: string;
	shortcut?: string;
	danger?: boolean;
	disabled?: boolean;
	dividerBefore?: boolean;
	sectionLabel?: string;
	onSelect?: () => void | Promise<void>;
}

export interface ContextMenuState {
	x: number;
	y: number;
	title?: string;
	subtitle?: string;
	items: ContextMenuItem[];
}

export interface PromptDialogState {
	title: string;
	label: string;
	value: string;
	placeholder?: string;
	confirmLabel?: string;
	onConfirm: (value: string) => void | Promise<void>;
}

export interface ToastItem {
	id: string;
	title: string;
}

export interface EnrolledDevice {
	id: string;
	label: string;
	kind: 'phone' | 'computer';
	color: string;
	created_at: string | null;
	last_seen_at: string | null;
	current?: boolean;
	online_sessions?: number;
}

export interface PairingCodeState {
	active: boolean;
	id?: string;
	code?: string;
	formatted_code?: string;
	expires_at?: string;
	pair_url?: string;
	remaining_ms?: number;
}

export interface AuthMeState {
	authenticated: boolean;
	via: 'device' | 'local' | 'open' | null;
	device: EnrolledDevice | null;
	gate_closed: boolean;
	pairing_required: boolean;
}

export interface PresenceViewer {
	sessionId: string;
	name: string;
	color: string;
	deviceId: string | null;
	deviceLabel: string;
	deviceKind: 'phone' | 'computer';
	workspaceId: string;
	tabId: string;
	paneId: string;
	target: string;
	lens: PaneLens;
	active: boolean;
	connectedAt: string;
}

export interface ServerAgentStatus {
	state: 'idle' | 'working' | 'blocked' | 'done' | 'error';
	kind?: string;
	message?: string;
	program?: string;
	updatedAt?: number;
}
