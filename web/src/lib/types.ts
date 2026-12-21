export type PaneKind = 'agent' | 'shell';
export type PaneLayout = 'single' | 'split-h' | 'split-v';
export type SplitDirection = 'right' | 'down' | 'left' | 'up';
export type SplitAxis = 'h' | 'v';
export type SplitNode =
	| { type: 'leaf'; pane: string }
	| {
			type: 'split';
			id: string;
			axis: SplitAxis;
			ratio: number;
			first: SplitNode;
			second: SplitNode;
	  };
export type AgentState = 'working' | 'active' | 'blocked' | 'done' | 'error' | 'idle';
export type HarnessKind = 'claude' | 'codex' | 'opencode' | 'grok' | 'agy' | 'gemini' | 'terminal';

export interface Pane {
	id: string;
	code: string;
	title: string;
	/** Optional permanent user-assigned label for this pane (persisted across restarts). */
	name?: string;
	kind: PaneKind;
	agent: string;
	harness: HarnessKind;
	model: string;
	cwd: string;
	status: 'idle' | 'thinking' | 'blocked' | 'done' | 'error';
	statusMessage?: string;
	statusProgress?: number;
	seat?: string;
}

export interface TabGridRatios {
	col: number;
	col_bottom: number;
	row: number;
}

export interface Tab {
	id: string;
	code: string;
	title: string;
	kind: PaneKind;
	layout: PaneLayout;
	splitTree?: SplitNode | null;
	ratios?: number[];
	gridRatios?: TabGridRatios;
	zoomedPane?: string | null;
	panes: Pane[];
	activePaneId: string;
}

export interface WorkspaceItem {
	id: string;
	/** Daemon-native workspace id (e.g. `w1`), distinct from composite UI `id` on remote hosts. */
	rawId: string;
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
	customName?: string;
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
	/** Immutable short Crockford Base32 machine ID (`m<id>`, e.g. `m7k2`) locked to this host */
	code?: string;
	/** Mesh machine name: friendly slug (e.g. `ai-server`, `laptop`) */
	name?: string;
	machineId?: string | null;
	tunnelId: string;
	isLocal: boolean;
	mode: 'local' | 'ssh' | 'tailcat';
	remotePort?: number;
	tunnelOpen?: boolean;
	status?: MachineHealthStatus;
	daemonOk?: boolean;
	wsOk?: boolean;
	latencyMs?: number | null;
	direct?: boolean | null;
	peerEndpoint?: string | null;
	derpRegion?: string | null;
	derpMode?: 'public' | 'private' | 'hybrid' | 'off' | null;
	derpServer?: string | null;
	lastError?: string | null;
	retryInMs?: number | null;
	retryDeadlineAt?: number | null;
	lastSeenAt?: number | null;
	neverAutoRemove?: boolean;
	disconnectedSince?: number | null;
	mtls?: boolean;
	mtlsRequired?: boolean;
	mtlsLockedByHost?: boolean;
	mtlsFallbackActive?: boolean;
	mtlsFallbackReason?: string | null;
	mtlsPort?: number | null;
	mtlsServerName?: string | null;
	mtlsFingerprint?: string | null;
	mtlsHasCustomCerts?: boolean;
	mtlsCaFingerprint?: string | null;
	mtlsCertFingerprint?: string | null;
	mtlsCertSubject?: string | null;
	mtlsCertNotAfter?: string | null;
}

export interface MtlsCertUploadPayload {
	ca_pem: string;
	cert_pem: string;
	key_pem: string;
}

export interface MtlsTestResult {
	ok: boolean;
	stage: 'certs' | 'connect' | 'handshake' | 'done';
	certs_valid: boolean;
	handshake_ok: boolean;
	bridge_ok: boolean;
	target: string | null;
	protocol: string | null;
	cipher: string | null;
	key_exchange: string | null;
	pqc: boolean;
	latency_ms: number | null;
	peer_subject: string | null;
	peer_fingerprint: string | null;
	peer_not_after: string | null;
	client_subject: string | null;
	client_fingerprint: string | null;
	ca_fingerprint: string | null;
	using_custom_certs: boolean;
	primary_transport_ok?: boolean;
	fallback_available?: boolean;
	fallback_active?: boolean;
	fallback_transport?: 'tailcat-wireguard' | 'ssh-tunnel' | 'local-loopback' | string;
	error: string | null;
}

export interface HostTailcatStatus {
	key_name: string;
	available: boolean;
	binary?: string;
	status: 'idle' | 'connecting' | 'reconnecting' | 'connected' | 'error';
	stage: string | null;
	connected: boolean;
	has_identity: boolean;
	address: string | null;
	ports?: number[];
	error: string | null;
	updated_at?: number | null;
}

export interface ComputerStatus {
	id: string;
	label: string;
	mode: 'local' | 'ssh' | 'tailcat';
	ssh?: string | null;
	tailcat?: string | null;
	endpoint?: string | null;
	derp_mode?: 'public' | 'private' | 'hybrid' | 'off' | null;
	derp_server?: string | null;
	local_port?: number | null;
	remote_port?: number | null;
	connected_via: string;
	browser_via?: string;
	never_auto_remove?: boolean;
	disconnected_since?: number | null;
	tunnel_open?: boolean;
	host_tailcat?: HostTailcatStatus;
	reachable: boolean;
	daemon_ok: boolean;
	latency_ms: number | null;
	runtime_dir?: string | null;
	cli_version?: string | null;
	cli_revision?: string | null;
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
	encryption?: {
		outer_transport?: string;
		inner_mtls?: boolean;
		mtls_required?: boolean;
		fallback_active?: boolean;
		fallback_reason?: string | null;
		tls_version?: string | null;
		daemon_ipc_mtls?: boolean;
	} | null;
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
	sourceId?: string;
	items: ContextMenuItem[];
}

export interface PromptDialogState {
	title: string;
	label: string;
	value: string;
	mode?: 'prompt' | 'confirm';
	description?: string;
	danger?: boolean;
	placeholder?: string;
	confirmLabel?: string;
	allowEmpty?: boolean;
	onConfirm: (value: string) => void | Promise<void>;
}

export interface SecretPromptItem {
	id: string;
	computerId?: string;
	program: string;
	caller_comm?: string | null;
	caller_pid?: number | null;
	title: string;
	prompt: string;
	hint?: string;
	file?: string;
	kind: 'open' | 'new' | 'confirm' | 'password';
	cwd?: string;
	seat_id?: string;
	pane_id?: string;
	workspace_id?: string;
	workspace_name?: string;
	tab_id?: string;
	tab_title?: string;
	pane_title?: string;
	harness?: string;
	created_at: number;
	expires_at: number;
	timeout_ms: number;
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
	remaining_ms?: number;
}

export interface AuthMeState {
	authenticated: boolean;
	via: 'device' | 'local' | 'open' | null;
	device: EnrolledDevice | null;
	gate_closed: boolean;
	pairing_required: boolean;
	revoked?: boolean;
}

export interface WebStorageInfo {
	engine: string;
	engine_version?: string;
	sqlite_version: string;
	dependencies: number;
	path: string;
	device_count: number;
	settings_count: number;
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

export interface TaskDagNode {
	id: string;
	title: string;
	deps: string[];
	owner: string;
	state: 'pending' | 'running' | 'done' | 'failed' | 'skipped';
	prompt: string;
	criteria: string;
	result: string;
	note: string;
	attempt: number;
	rework_of: string | null;
	layer: number;
	ready?: boolean;
	blocked?: boolean;
	blocked_by_failure?: boolean;
	started_at?: number | null;
	finished_at?: number | null;
	duration_ms?: number | null;
}

export interface TaskDag {
	schema: string;
	seat_id: string;
	target: string;
	workspace_id: string;
	agent: string;
	template: string | null;
	title: string;
	file: string;
	state: 'empty' | 'pending' | 'running' | 'done' | 'failed';
	done_count: number;
	total: number;
	total_nodes: number;
	pct: number;
	ready: string[];
	running: string[];
	failed: string[];
	created_at: number;
	updated_at: number;
	nodes: TaskDagNode[];
}

export interface DagTemplateSummary {
	id: string;
	title: string;
	description: string;
	category?: string;
	tags?: string[];
	builtin: boolean;
	node_count: number;
	nodes: string[];
	file?: string;
	updated_at?: number;
}

export interface DagTemplateSearchResult {
	templates: DagTemplateSummary[];
	total: number;
	library_total: number;
	offset: number;
	limit: number;
	has_more: boolean;
	query: string;
	templates_dir?: string;
	took_ms?: number;
}

export interface WatchRecord {
	id: string;
	run_id?: string;
	target_seat_id: string;
	target: string;
	target_label: string;
	agent_kind?: string;
	goal: string | null;
	message: string;
	steps?: string[];
	step_index?: number;
	step_loop?: 'once' | 'hold' | 'cycle';
	interval_secs: number;
	mode: 'interval' | 'on-idle';
	ttl_secs: number | null;
	deadline_at: number | null;
	max_ticks: number | null;
	max_misses: number;
	no_initial_tick: boolean;
	until_dag_done: boolean;
	stop_on_regex: string | null;
	allow_shell: boolean;
	status: 'running' | 'paused' | 'stopped' | 'expired';
	paused_reason?: string;
	stopped_reason?: string;
	tick_count: number;
	skip_count?: number;
	miss_streak: number;
	last_result: string;
	next_due_at: number;
	due_in_secs?: number | null;
	ttl_remaining_secs?: number | null;
	live_agent_state?: string;
	created_at: number;
	updated_at: number;
}

export interface WatchKillRecord {
	id: string;
	watch_id: string;
	fire_at: number;
	fire_at_iso: string;
	fires_in_secs?: number | null;
	reason?: string;
	status: string;
}

export interface WatchEventRecord {
	ts: string;
	epoch_ms: number;
	event: string;
	id: string;
	actor: string;
	reason?: string;
	agent_status?: string;
	tick?: number;
}

export type UsageWindowKind = 'session' | 'day' | 'week' | 'month';
export type UsageHarnessKind = HarnessKind | 'cursor' | 'copilot' | 'devin' | 'kimi';

export interface UsageWindow {
	kind: UsageWindowKind;
	scope: string | null;
	used_percent: number;
	resets_at: string | null;
	starts_at: string | null;
}

export interface UsageCredits {
	kind: 'spend' | 'balance';
	currency?: string;
	used?: number | null;
	limit?: number | null;
	used_percent?: number | null;
	balance?: number | null;
	unlimited?: boolean;
}

export interface UsageResets {
	available: number;
	expires_at: string | null;
}

export interface ProviderUsage {
	id: string;
	name: string;
	harness: UsageHarnessKind;
	installed: boolean;
	key: string;
	account: string | null;
	plan: string | null;
	windows: UsageWindow[];
	credits?: UsageCredits | null;
	resets?: UsageResets | null;
	problem: 'expired' | 'rate_limited' | 'failed' | 'locked' | null;
	failure?: 'upstream' | 'timeout' | 'bad_response' | 'network' | null;
	checked_at: string | null;
}

export interface InstalledHarnessSummary {
	id: string;
	name: string;
	harness: UsageHarnessKind;
	installed: boolean;
	has_usage: boolean;
}

export interface UsageReport {
	server_time: string;
	providers: ProviderUsage[];
	installed_harnesses: InstalledHarnessSummary[];
}
