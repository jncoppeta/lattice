/**
 * Unified Ovis-parity Settings store for Lattice Web UI (`web/src/lib/state/settings.svelte.ts`).
 *
 * - Persists device-local & shared preferences in `localStorage` (`lattice:settings:v1`)
 * - Syncs shared preferences across browsers via `GET/PUT /api/preferences` + SSE
 * - Applies theme palettes, typography, density, markdown styles, monochrome marks,
 *   and terminal/chat CSS variables directly onto `document.documentElement`
 */

export type ThemeMode = 'dark' | 'light' | 'system';
export type MarkdownStyle = 'editorial' | 'tinted' | 'colorful' | 'plain';
export type DensityMode = 'comfortable' | 'compact';
export type SidebarRowsMode = 'one' | 'two';
export type AgentOrderMode = 'waiting' | 'workspace' | 'activity' | 'name' | 'state';
export type AgentGroupSortMode = 'wait' | 'recent' | 'name';
export type AgentMarksMode = 'color' | 'mono';
export type StatusIndicatorStyle = 'classic' | 'dots' | 'symbols';
export type WorkingStyleMode = 'wool' | 'spark' | 'minimal' | 'dot';
export type DefaultViewMode = 'auto' | 'chat' | 'terminal';
export type ThinkingDisplayMode = 'hidden' | 'folded' | 'expanded';
export type ChatWidthMode = 'narrow' | 'default' | 'wide' | 'full';
export type TerminalRendererMode = 'auto' | 'webgl2' | 'dom';
export type PredictiveEchoMode = 'off' | 'auto' | 'always';
export type KeyBarLayoutMode = 'lean' | 'full' | 'custom';
export type AlertDoneMode = 'off' | 'long' | 'always';
export type UsageCountMode = 'off' | 'used' | 'left';
export type UsageGlanceMode = 'session' | 'week';
export type LanguageCode = 'system' | 'en' | 'zh' | 'ja' | 'ko';

export type SettingsPageId =
	| 'appearance'
	| 'chat'
	| 'terminal'
	| 'alerts'
	| 'shortcuts'
	| 'agents'
	| 'permissions'
	| 'models'
	| 'usage'
	| 'runtime'
	| 'environments'
	| 'experimental'
	| 'about';

export interface ThemePaletteDef {
	id: string;
	name: string;
	mode: 'dark' | 'light';
	pair?: string;
	canvas: string;
	panel: string;
	elevated: string;
	hover: string;
	border: string;
	borderSubtle: string;
	ink: string;
	inkMuted: string;
	inkDim: string;
	accent: string;
	termBg: string;
	termFg: string;
}

export const BUILTIN_THEMES: ThemePaletteDef[] = [
	// Dark palettes
	{
		id: 'codex',
		name: 'Codex',
		mode: 'dark',
		pair: 'one-light',
		canvas: '#09090b',
		panel: '#111114',
		elevated: '#18181c',
		hover: '#222228',
		border: '#2e2e36',
		borderSubtle: '#1f1f25',
		ink: '#f4f4f5',
		inkMuted: '#a1a1aa',
		inkDim: '#71717a',
		accent: '#e4e4e7',
		termBg: '#09090b',
		termFg: '#f4f4f5'
	},
	{
		id: 'charcoal',
		name: 'Charcoal',
		mode: 'dark',
		pair: 'gruvbox-light',
		canvas: '#121212',
		panel: '#181818',
		elevated: '#212121',
		hover: '#2a2a2a',
		border: '#343434',
		borderSubtle: '#262626',
		ink: '#ececec',
		inkMuted: '#a3a3a3',
		inkDim: '#737373',
		accent: '#d4d4d4',
		termBg: '#121212',
		termFg: '#ececec'
	},
	{
		id: 'black',
		name: 'Pure Black',
		mode: 'dark',
		pair: 'one-light',
		canvas: '#000000',
		panel: '#080808',
		elevated: '#111111',
		hover: '#1a1a1a',
		border: '#262626',
		borderSubtle: '#171717',
		ink: '#fafafa',
		inkMuted: '#a1a1aa',
		inkDim: '#71717a',
		accent: '#ffffff',
		termBg: '#000000',
		termFg: '#fafafa'
	},
	{
		id: 'amber',
		name: 'Amber',
		mode: 'dark',
		pair: 'solarized-light',
		canvas: '#12100d',
		panel: '#191612',
		elevated: '#231e18',
		hover: '#2d261e',
		border: '#3b3126',
		borderSubtle: '#28221b',
		ink: '#f3eadc',
		inkMuted: '#b8aa96',
		inkDim: '#847866',
		accent: '#e5a95c',
		termBg: '#12100d',
		termFg: '#f3eadc'
	},
	{
		id: 'catppuccin',
		name: 'Catppuccin',
		mode: 'dark',
		pair: 'catppuccin-latte',
		canvas: '#1e1e2e',
		panel: '#181825',
		elevated: '#242438',
		hover: '#313244',
		border: '#45475a',
		borderSubtle: '#313244',
		ink: '#cdd6f4',
		inkMuted: '#a6adc8',
		inkDim: '#7f849c',
		accent: '#89b4fa',
		termBg: '#1e1e2e',
		termFg: '#cdd6f4'
	},
	{
		id: 'tokyo-night',
		name: 'Tokyo Night',
		mode: 'dark',
		pair: 'tokyo-night-day',
		canvas: '#1a1b26',
		panel: '#16161e',
		elevated: '#24283b',
		hover: '#292e42',
		border: '#3b4261',
		borderSubtle: '#292e42',
		ink: '#c0caf5',
		inkMuted: '#9aa5ce',
		inkDim: '#565f89',
		accent: '#7aa2f7',
		termBg: '#1a1b26',
		termFg: '#c0caf5'
	},
	{
		id: 'gruvbox',
		name: 'Gruvbox',
		mode: 'dark',
		pair: 'gruvbox-light',
		canvas: '#1d2021',
		panel: '#282828',
		elevated: '#32302f',
		hover: '#3c3836',
		border: '#504945',
		borderSubtle: '#3c3836',
		ink: '#ebdbb2',
		inkMuted: '#bdae93',
		inkDim: '#928374',
		accent: '#fabd2f',
		termBg: '#1d2021',
		termFg: '#ebdbb2'
	},
	{
		id: 'one-dark',
		name: 'One Dark',
		mode: 'dark',
		pair: 'one-light',
		canvas: '#21252b',
		panel: '#1b1f25',
		elevated: '#282c34',
		hover: '#323842',
		border: '#3e4451',
		borderSubtle: '#2c313c',
		ink: '#abb2bf',
		inkMuted: '#828997',
		inkDim: '#5c6370',
		accent: '#61afef',
		termBg: '#21252b',
		termFg: '#abb2bf'
	},
	{
		id: 'solarized',
		name: 'Solarized',
		mode: 'dark',
		pair: 'solarized-light',
		canvas: '#002b36',
		panel: '#073642',
		elevated: '#0b414f',
		hover: '#124c5c',
		border: '#245d6d',
		borderSubtle: '#0d4452',
		ink: '#93a1a1',
		inkMuted: '#839496',
		inkDim: '#586e75',
		accent: '#268bd2',
		termBg: '#002b36',
		termFg: '#93a1a1'
	},
	{
		id: 'kanagawa',
		name: 'Kanagawa',
		mode: 'dark',
		pair: 'kanagawa-lotus',
		canvas: '#1f1f28',
		panel: '#16161d',
		elevated: '#2a2a37',
		hover: '#363646',
		border: '#54546d',
		borderSubtle: '#2a2a37',
		ink: '#dcd7ba',
		inkMuted: '#c8c093',
		inkDim: '#727169',
		accent: '#7e9cd8',
		termBg: '#1f1f28',
		termFg: '#dcd7ba'
	},
	{
		id: 'rose-pine',
		name: 'Rosé Pine',
		mode: 'dark',
		pair: 'rose-pine-dawn',
		canvas: '#191724',
		panel: '#1f1d2e',
		elevated: '#26233a',
		hover: '#312e48',
		border: '#403d52',
		borderSubtle: '#26233a',
		ink: '#e0def4',
		inkMuted: '#908caa',
		inkDim: '#6e6a86',
		accent: '#ebbcba',
		termBg: '#191724',
		termFg: '#e0def4'
	},
	{
		id: 'dracula',
		name: 'Dracula',
		mode: 'dark',
		pair: 'one-light',
		canvas: '#282a36',
		panel: '#21222c',
		elevated: '#313444',
		hover: '#3b3e52',
		border: '#44475a',
		borderSubtle: '#343746',
		ink: '#f8f8f2',
		inkMuted: '#bdbfc9',
		inkDim: '#6272a4',
		accent: '#bd93f9',
		termBg: '#282a36',
		termFg: '#f8f8f2'
	},
	{
		id: 'nord',
		name: 'Nord',
		mode: 'dark',
		pair: 'one-light',
		canvas: '#2e3440',
		panel: '#272c36',
		elevated: '#3b4252',
		hover: '#434c5e',
		border: '#4c566a',
		borderSubtle: '#3b4252',
		ink: '#eceff4',
		inkMuted: '#d8dee9',
		inkDim: '#8892a4',
		accent: '#88c0d0',
		termBg: '#2e3440',
		termFg: '#eceff4'
	},
	{
		id: 'vesper',
		name: 'Vesper',
		mode: 'dark',
		pair: 'one-light',
		canvas: '#101010',
		panel: '#161616',
		elevated: '#1c1c1c',
		hover: '#262626',
		border: '#303030',
		borderSubtle: '#222222',
		ink: '#ffffff',
		inkMuted: '#a0a0a0',
		inkDim: '#6b6b6b',
		accent: '#ffc799',
		termBg: '#101010',
		termFg: '#ffffff'
	},
	// Light palettes
	{
		id: 'one-light',
		name: 'One Light',
		mode: 'light',
		pair: 'codex',
		canvas: '#fafafa',
		panel: '#f2f2f3',
		elevated: '#ffffff',
		hover: '#e6e6e9',
		border: '#d4d4d8',
		borderSubtle: '#e4e4e7',
		ink: '#18181b',
		inkMuted: '#52525b',
		inkDim: '#71717a',
		accent: '#18181b',
		termBg: '#ffffff',
		termFg: '#18181b'
	},
	{
		id: 'catppuccin-latte',
		name: 'Catppuccin Latte',
		mode: 'light',
		pair: 'catppuccin',
		canvas: '#eff1f5',
		panel: '#e6e9ef',
		elevated: '#ffffff',
		hover: '#dce0e8',
		border: '#bcc0cc',
		borderSubtle: '#ccd0da',
		ink: '#4c4f69',
		inkMuted: '#5c5f77',
		inkDim: '#6c6f85',
		accent: '#1e66f5',
		termBg: '#eff1f5',
		termFg: '#4c4f69'
	},
	{
		id: 'tokyo-night-day',
		name: 'Tokyo Night Day',
		mode: 'light',
		pair: 'tokyo-night',
		canvas: '#e1e2e7',
		panel: '#d5d6db',
		elevated: '#eef0f6',
		hover: '#c9cbd4',
		border: '#b4b5b9',
		borderSubtle: '#cfd1d8',
		ink: '#3760bf',
		inkMuted: '#6172b0',
		inkDim: '#848cb5',
		accent: '#2e7de9',
		termBg: '#e1e2e7',
		termFg: '#3760bf'
	},
	{
		id: 'gruvbox-light',
		name: 'Gruvbox Light',
		mode: 'light',
		pair: 'gruvbox',
		canvas: '#fbf1c7',
		panel: '#f2e5bc',
		elevated: '#f9f5d7',
		hover: '#ebdbb2',
		border: '#d5c4a1',
		borderSubtle: '#e2d2ad',
		ink: '#3c3836',
		inkMuted: '#504945',
		inkDim: '#7c6f64',
		accent: '#b57614',
		termBg: '#fbf1c7',
		termFg: '#3c3836'
	},
	{
		id: 'solarized-light',
		name: 'Solarized Light',
		mode: 'light',
		pair: 'solarized',
		canvas: '#fdf6e3',
		panel: '#eee8d5',
		elevated: '#fffbf0',
		hover: '#e4dec9',
		border: '#d3cbb8',
		borderSubtle: '#e6dfc9',
		ink: '#586e75',
		inkMuted: '#657b83',
		inkDim: '#839496',
		accent: '#268bd2',
		termBg: '#fdf6e3',
		termFg: '#586e75'
	},
	{
		id: 'kanagawa-lotus',
		name: 'Kanagawa Lotus',
		mode: 'light',
		pair: 'kanagawa',
		canvas: '#f2ecbc',
		panel: '#e7dba0',
		elevated: '#f7f3d4',
		hover: '#dfd39c',
		border: '#c7bd8b',
		borderSubtle: '#ded6a7',
		ink: '#545464',
		inkMuted: '#6e6d7a',
		inkDim: '#8a8980',
		accent: '#4d699b',
		termBg: '#f2ecbc',
		termFg: '#545464'
	},
	{
		id: 'rose-pine-dawn',
		name: 'Rosé Pine Dawn',
		mode: 'light',
		pair: 'rose-pine',
		canvas: '#faf4ed',
		panel: '#f2e9e1',
		elevated: '#fffaf3',
		hover: '#e9dfd6',
		border: '#dfdad9',
		borderSubtle: '#ece3db',
		ink: '#575279',
		inkMuted: '#797593',
		inkDim: '#9893a5',
		accent: '#d7827e',
		termBg: '#faf4ed',
		termFg: '#575279'
	}
];

export interface ShortcutDef {
	id: string;
	label: string;
	defaultKey: string;
	category: string;
}

export const DEFAULT_SHORTCUTS: ShortcutDef[] = [
	{ id: 'palette', label: 'Command palette', defaultKey: 'Mod+K', category: 'General' },
	{ id: 'settings', label: 'Open settings', defaultKey: 'Mod+Shift+,', category: 'General' },
	{ id: 'toggle-sidebar', label: 'Toggle sidebar', defaultKey: 'Mod+B', category: 'General' },
	{ id: 'find', label: 'Find in pane', defaultKey: 'Mod+Shift+F', category: 'Navigation' },
	{ id: 'toggle-view', label: 'Switch pane lens (Terminal / DAG / Files)', defaultKey: 'Mod+Shift+J', category: 'Navigation' },
	{ id: 'focus-input', label: 'Focus active terminal', defaultKey: 'Mod+Shift+E', category: 'Navigation' },
	{ id: 'new-tab', label: 'New tab', defaultKey: 'Mod+Shift+T', category: 'Tabs & Panes' },
	{ id: 'split-right', label: 'Split pane right', defaultKey: 'Mod+Shift+D', category: 'Tabs & Panes' },
	{ id: 'split-down', label: 'Split pane down', defaultKey: 'Mod+Shift+S', category: 'Tabs & Panes' },
	{ id: 'zoom-pane', label: 'Zoom / unzoom pane', defaultKey: 'Mod+Shift+Z', category: 'Tabs & Panes' },
	{ id: 'close-pane', label: 'Close active pane', defaultKey: 'Mod+Shift+W', category: 'Tabs & Panes' },
	{ id: 'previous-pane', label: 'Previous pane', defaultKey: 'Mod+Shift+ArrowUp', category: 'Navigation' },
	{ id: 'next-pane', label: 'Next pane', defaultKey: 'Mod+Shift+ArrowDown', category: 'Navigation' },
	{ id: 'previous-tab', label: 'Previous tab', defaultKey: 'Mod+Shift+[', category: 'Navigation' },
	{ id: 'next-tab', label: 'Next tab', defaultKey: 'Mod+Shift+]', category: 'Navigation' },
	{ id: 'scroll-up', label: 'Scroll up page', defaultKey: 'Mod+Shift+PageUp', category: 'Terminal' },
	{ id: 'scroll-down', label: 'Scroll down page', defaultKey: 'Mod+Shift+PageDown', category: 'Terminal' },
	{ id: 'new-session', label: 'New agent session', defaultKey: 'Mod+Shift+O', category: 'Agents' }
];

export interface AgentHarnessMeta {
	id: string;
	name: string;
	permissionModes: Array<{ value: string; label: string }>;
	skipValue: string;
	defaultModels: string[];
	efforts: string[];
}

export const AGENT_HARNESS_CATALOG: AgentHarnessMeta[] = [
	{
		id: 'codex',
		name: 'Codex',
		permissionModes: [
			{ value: 'default', label: 'Agent default' },
			{ value: 'readOnly', label: 'Read-only' },
			{ value: 'auto', label: 'Auto-approve workspace' },
			{ value: 'fullAccess', label: 'Full access (skip approvals)' }
		],
		skipValue: 'fullAccess',
		defaultModels: ['gpt-5.4', 'gpt-5.3-codex', 'o3', 'o4-mini'],
		efforts: ['low', 'medium', 'high', 'xhigh']
	},
	{
		id: 'claude',
		name: 'Claude Code',
		permissionModes: [
			{ value: 'default', label: 'Agent default' },
			{ value: 'acceptEdits', label: 'Accept edits' },
			{ value: 'plan', label: 'Plan mode' },
			{ value: 'dontAsk', label: "Don't ask" },
			{ value: 'bypassPermissions', label: 'Bypass permissions' }
		],
		skipValue: 'bypassPermissions',
		defaultModels: ['opus', 'sonnet', 'haiku'],
		efforts: ['low', 'medium', 'high', 'max']
	},
	{
		id: 'opencode',
		name: 'OpenCode',
		permissionModes: [
			{ value: 'default', label: 'Agent default' },
			{ value: 'auto', label: 'Run without asking' }
		],
		skipValue: 'auto',
		defaultModels: ['claude-sonnet-4', 'gpt-5.4', 'gemini-2.5-pro'],
		efforts: ['low', 'medium', 'high']
	},
	{
		id: 'grok',
		name: 'Grok Build',
		permissionModes: [
			{ value: 'default', label: 'Agent default' },
			{ value: 'auto', label: 'Auto-approve' },
			{ value: 'bypass', label: 'Always approve' }
		],
		skipValue: 'bypass',
		defaultModels: ['grok-4', 'grok-code-fast-1'],
		efforts: ['low', 'medium', 'high', 'xhigh']
	},
	{
		id: 'agy',
		name: 'Antigravity (AGY)',
		permissionModes: [
			{ value: 'default', label: 'Agent default' },
			{ value: 'auto', label: 'Auto-approve' }
		],
		skipValue: 'auto',
		defaultModels: ['gemini-neon-high', 'claude-opus-medium'],
		efforts: ['low', 'medium', 'high', 'xhigh']
	},
	{
		id: 'gemini',
		name: 'Gemini CLI',
		permissionModes: [
			{ value: 'default', label: 'Agent default' },
			{ value: 'auto', label: 'YOLO / auto-approve' }
		],
		skipValue: 'auto',
		defaultModels: ['gemini-2.5-pro', 'gemini-2.5-flash'],
		efforts: ['low', 'medium', 'high']
	}
];

export interface LatticeSettingsData {
	// Appearance
	themeMode: ThemeMode;
	darkTheme: string;
	lightTheme: string;
	customThemes: ThemePaletteDef[];
	markdownStyle: MarkdownStyle;
	uiFontSize: number; // 9..20
	uiFontFamily: string; // '' | 'system-ui' | '"Noto Sans"' | custom
	terminalFontFamily: string;
	terminalFontSize: number; // 9..22
	chatFontFamily: string;
	chatFontSize: number; // 9..24
	density: DensityMode;
	language: LanguageCode;
	sidebarRows: SidebarRowsMode;
	agentOrder: AgentOrderMode;
	agentGroups: boolean;
	agentGroupSort: AgentGroupSortMode;
	autoTabNames: boolean;
	sidebarFilter: boolean;
	sidebarPeek: boolean;
	sidebarContext: boolean;
	sidebarAgentTree: boolean;
	sidebarHideAgentsList: boolean;
	sidebarListSwitch: boolean;
	sidebarLists: 'all' | 'workspaces' | 'agents';
	foldHelpers: boolean;
	agentMarks: AgentMarksMode;
	statusIndicators: StatusIndicatorStyle;
	fileFontSize: number; // 9..24
	workingStyle: WorkingStyleMode;

	// Chat
	defaultView: DefaultViewMode;
	showThinking: ThinkingDisplayMode;
	chatWidth: ChatWidthMode;
	foldWork: boolean;
	enterSends: boolean;
	composerPasteSend: boolean;
	composerArtifacts: boolean;
	composerAttachLongPaste: boolean;
	showQuickReplies: boolean;
	quickReplies: string[];
	fileOpen: 'popup' | 'panel';
	webLinks: 'tab' | 'panel';
	wrapCode: boolean;
	editTextFiles: boolean;
	reopenFileOnReturn: boolean;
	filesPanel: boolean;
	reuseExternalLinkTab: boolean;
	voiceInput: 'auto' | 'on' | 'off';
	voiceLanguage: string;
	voiceEngine: 'auto' | 'browser' | 'server';
	autoSendQueued: boolean;

	// Terminal
	terminalInputMode: 'direct' | 'line';
	terminalSecretField: boolean;
	terminalWheelSpeed: number; // 1..10
	terminalScrollbackMb: 2 | 5 | 10 | 20 | 50;
	predictiveEcho: PredictiveEchoMode;
	predictiveEchoUnderline: boolean;
	terminalRenderer: TerminalRendererMode;
	keyBarLayout: KeyBarLayoutMode;
	terminalKeyboardOnRequest: boolean;
	terminalFoldKeyBar: boolean;
	terminalAttachButton: boolean;
	chatKeyRow: boolean;
	terminalDoubleTapPaste: boolean;
	keyBarHaptics: boolean;
	paneClipboard: boolean;
	terminalImages: boolean;

	// Alerts
	alertsOn: boolean;
	alertInput: boolean;
	alertPermission: boolean;
	alertDone: AlertDoneMode;
	alertError: boolean;
	alertSound: boolean;
	alertPcsOff: string[];

	// Shortcuts
	shortcutOverrides: Record<string, string>;

	// Agents, Permissions, Models, Usage
	agentPermissions: Record<string, string>;
	agentModels: Record<string, string>;
	agentEfforts: Record<string, string>;
	showUsage: UsageCountMode;
	usageGlance: UsageGlanceMode;
	hiddenUsageProviders: string[];

	// Connections & Runtime
	hiddenMachines: string[];
	showComputersInSidebar: boolean;
	pcLoadInFooter: boolean;
	keepScreenOn: boolean;
	restoreLostScreen: boolean;

	// Experimental
	agentNamedGroups: boolean;
	agentGroupNames: string[];
	agentLocks: boolean;
	codexDrag: boolean;
	composerBtw: boolean;
	opencodeParentEnds: boolean;
}

export const DEFAULT_SETTINGS: LatticeSettingsData = {
	themeMode: 'dark',
	darkTheme: 'codex',
	lightTheme: 'one-light',
	customThemes: [],
	markdownStyle: 'editorial',
	uiFontSize: 14,
	uiFontFamily: '',
	terminalFontFamily: "'Geist Mono', ui-monospace, SFMono-Regular, Menlo, monospace",
	terminalFontSize: 13,
	chatFontFamily: "'Geist Mono', ui-monospace, SFMono-Regular, Menlo, monospace",
	chatFontSize: 14,
	density: 'comfortable',
	language: 'system',
	sidebarRows: 'one',
	agentOrder: 'waiting',
	agentGroups: false,
	agentGroupSort: 'wait',
	autoTabNames: true,
	sidebarFilter: false,
	sidebarPeek: false,
	sidebarContext: false,
	sidebarAgentTree: false,
	sidebarHideAgentsList: false,
	sidebarListSwitch: false,
	sidebarLists: 'all',
	foldHelpers: false,
	agentMarks: 'color',
	statusIndicators: 'classic',
	fileFontSize: 13,
	workingStyle: 'wool',

	defaultView: 'auto',
	showThinking: 'folded',
	chatWidth: 'default',
	foldWork: true,
	enterSends: true,
	composerPasteSend: false,
	composerArtifacts: false,
	composerAttachLongPaste: true,
	showQuickReplies: false,
	quickReplies: ['continue', 'yes', 'no', 'commit and push', 'retry'],
	fileOpen: 'panel',
	webLinks: 'tab',
	wrapCode: false,
	editTextFiles: true,
	reopenFileOnReturn: false,
	filesPanel: false,
	reuseExternalLinkTab: false,
	voiceInput: 'off',
	voiceLanguage: 'auto',
	voiceEngine: 'auto',
	autoSendQueued: true,

	terminalInputMode: 'direct',
	terminalSecretField: false,
	terminalWheelSpeed: 1,
	terminalScrollbackMb: 10,
	predictiveEcho: 'off',
	predictiveEchoUnderline: true,
	terminalRenderer: 'auto',
	keyBarLayout: 'lean',
	terminalKeyboardOnRequest: false,
	terminalFoldKeyBar: false,
	terminalAttachButton: false,
	chatKeyRow: false,
	terminalDoubleTapPaste: false,
	keyBarHaptics: false,
	paneClipboard: true,
	terminalImages: true,

	alertsOn: true,
	alertInput: true,
	alertPermission: true,
	alertDone: 'long',
	alertError: false,
	alertSound: false,
	alertPcsOff: [],

	shortcutOverrides: {},

	agentPermissions: {},
	agentModels: {},
	agentEfforts: {},
	showUsage: 'left',
	usageGlance: 'session',
	hiddenUsageProviders: [],

	hiddenMachines: [],
	showComputersInSidebar: false,
	pcLoadInFooter: true,
	keepScreenOn: false,
	restoreLostScreen: true,

	agentNamedGroups: false,
	agentGroupNames: ['Core', 'Review'],
	agentLocks: false,
	codexDrag: false,
	composerBtw: false,
	opencodeParentEnds: false
};

const STORAGE_KEY = 'lattice:settings:v1';

const SHARED_KEYS: Array<keyof LatticeSettingsData> = [
	'themeMode',
	'darkTheme',
	'lightTheme',
	'customThemes',
	'markdownStyle',
	'language',
	'sidebarRows',
	'agentOrder',
	'autoTabNames',
	'agentMarks',
	'showThinking',
	'showQuickReplies',
	'quickReplies',
	'autoSendQueued',
	'agentPermissions',
	'agentModels',
	'agentEfforts',
	'showUsage',
	'usageGlance',
	'hiddenUsageProviders',
	'restoreLostScreen',
	'agentNamedGroups',
	'agentGroupNames',
	'agentLocks',
	'opencodeParentEnds'
];

function clamp(n: number, min: number, max: number): number {
	return Math.max(min, Math.min(max, Math.round(n)));
}

function loadStoredSettings(): LatticeSettingsData {
	if (typeof window === 'undefined') return { ...DEFAULT_SETTINGS };
	try {
		const raw = window.localStorage.getItem(STORAGE_KEY);
		const legacyTheme = window.localStorage.getItem('lattice-theme');
		const base: LatticeSettingsData = {
			...DEFAULT_SETTINGS,
			quickReplies: [...DEFAULT_SETTINGS.quickReplies],
			customThemes: [],
			alertPcsOff: [],
			shortcutOverrides: {},
			agentPermissions: {},
			agentModels: {},
			agentEfforts: {},
			hiddenUsageProviders: [],
			hiddenMachines: [],
			agentGroupNames: [...DEFAULT_SETTINGS.agentGroupNames]
		};
		if (legacyTheme === 'light' || legacyTheme === 'dark') {
			base.themeMode = legacyTheme;
		}
		if (!raw) return base;
		const parsed = JSON.parse(raw);
		if (!parsed || typeof parsed !== 'object') return base;
		const LEGACY_MONO_DEFAULT = 'D2Coding, "Cascadia Mono", ui-monospace, monospace';
		const resolvedTermFont =
			!parsed.terminalFontFamily || parsed.terminalFontFamily === LEGACY_MONO_DEFAULT
				? base.terminalFontFamily
				: String(parsed.terminalFontFamily);
		const resolvedChatFont =
			!parsed.chatFontFamily || parsed.chatFontFamily === LEGACY_MONO_DEFAULT
				? base.chatFontFamily
				: String(parsed.chatFontFamily);
		return {
			...base,
			...parsed,
			terminalFontFamily: resolvedTermFont,
			chatFontFamily: resolvedChatFont,
			uiFontSize: clamp(Number(parsed.uiFontSize) || base.uiFontSize, 9, 20),
			terminalFontSize: clamp(Number(parsed.terminalFontSize) || base.terminalFontSize, 9, 22),
			chatFontSize: clamp(Number(parsed.chatFontSize) || base.chatFontSize, 9, 24),
			fileFontSize: clamp(Number(parsed.fileFontSize) || base.fileFontSize, 9, 24),
			terminalWheelSpeed: clamp(Number(parsed.terminalWheelSpeed) || base.terminalWheelSpeed, 1, 10),
			quickReplies: Array.isArray(parsed.quickReplies)
				? parsed.quickReplies.map(String).slice(0, 12)
				: base.quickReplies,
			customThemes: Array.isArray(parsed.customThemes) ? parsed.customThemes.slice(0, 12) : []
		};
	} catch {
		return { ...DEFAULT_SETTINGS };
	}
}

class LatticeSettingsStore {
	data = $state<LatticeSettingsData>(loadStoredSettings());
	saveError = $state<string | null>(null);
	syncRevision = $state(0);
	private syncTimer: ReturnType<typeof setTimeout> | null = null;
	private systemDark = $state(true);
	private wakeLock: { release: () => Promise<void> } | null = null;
	private themeListeners = new Set<(mode: 'dark' | 'light') => void>();

	constructor() {
		if (typeof window !== 'undefined') {
			const mq = window.matchMedia('(prefers-color-scheme: dark)');
			this.systemDark = mq.matches;
			mq.addEventListener?.('change', (ev) => {
				this.systemDark = ev.matches;
				this.applyToDocument();
			});
			window.addEventListener('storage', (ev) => {
				if (ev.key === STORAGE_KEY) {
					this.data = loadStoredSettings();
					this.applyToDocument();
				}
			});
			this.applyToDocument();
			void this.pullSharedPreferences();
		}
	}

	get effectiveTheme(): 'dark' | 'light' {
		if (this.data.themeMode === 'system') return this.systemDark ? 'dark' : 'light';
		return this.data.themeMode;
	}

	get allThemes(): ThemePaletteDef[] {
		return [...BUILTIN_THEMES, ...this.data.customThemes];
	}

	get activePalette(): ThemePaletteDef {
		const mode = this.effectiveTheme;
		const id = mode === 'dark' ? this.data.darkTheme : this.data.lightTheme;
		return (
			this.allThemes.find((t) => t.id === id) ||
			BUILTIN_THEMES.find((t) => t.mode === mode) ||
			BUILTIN_THEMES[0]
		);
	}

	onEffectiveThemeChange(fn: (mode: 'dark' | 'light') => void): () => void {
		this.themeListeners.add(fn);
		return () => this.themeListeners.delete(fn);
	}

	update<K extends keyof LatticeSettingsData>(key: K, value: LatticeSettingsData[K]) {
		this.data = { ...this.data, [key]: value };
		this.persistLocal();
		this.applyToDocument();
		if (SHARED_KEYS.includes(key)) {
			this.scheduleServerSync();
		}
		if (key === 'keepScreenOn') {
			void this.syncWakeLock();
		}
	}

	patch(partial: Partial<LatticeSettingsData>) {
		this.data = { ...this.data, ...partial };
		this.persistLocal();
		this.applyToDocument();
		if (Object.keys(partial).some((k) => SHARED_KEYS.includes(k as keyof LatticeSettingsData))) {
			this.scheduleServerSync();
		}
		if ('keepScreenOn' in partial) {
			void this.syncWakeLock();
		}
	}

	pickPalette(themeId: string) {
		const def = this.allThemes.find((t) => t.id === themeId);
		if (!def) return;
		if (def.mode === 'dark') {
			const next: Partial<LatticeSettingsData> = { darkTheme: def.id };
			if (def.pair && this.data.lightTheme === DEFAULT_SETTINGS.lightTheme) {
				next.lightTheme = def.pair;
			}
			this.patch(next);
		} else {
			const next: Partial<LatticeSettingsData> = { lightTheme: def.id };
			if (def.pair && this.data.darkTheme === DEFAULT_SETTINGS.darkTheme) {
				next.darkTheme = def.pair;
			}
			this.patch(next);
		}
	}

	importCustomTheme(rawJson: string): { ok: true; theme: ThemePaletteDef } | { ok: false; error: string } {
		try {
			const parsed = JSON.parse(rawJson);
			const hex = (v: unknown, fb: string) =>
				typeof v === 'string' && /^#[0-9a-fA-F]{6}$/.test(v.trim()) ? v.trim() : fb;
			const name = String(parsed.name || parsed.scheme || 'Custom theme').trim().slice(0, 40);
			const id = `custom-${name.toLowerCase().replace(/[^a-z0-9]+/g, '-').slice(0, 24)}-${Date.now().toString(36).slice(-3)}`;
			const mode: 'dark' | 'light' = parsed.mode === 'light' || parsed.variant === 'light' ? 'light' : 'dark';
			// Supports either Lattice palette keys OR Base16 base00..base0F
			const theme: ThemePaletteDef = {
				id,
				name,
				mode,
				canvas: hex(parsed.canvas || parsed.base00, mode === 'dark' ? '#121216' : '#fafafa'),
				panel: hex(parsed.panel || parsed.base01, mode === 'dark' ? '#18181d' : '#f2f2f4'),
				elevated: hex(parsed.elevated || parsed.base02, mode === 'dark' ? '#202027' : '#ffffff'),
				hover: hex(parsed.hover || parsed.base02, mode === 'dark' ? '#2a2a33' : '#e6e6ea'),
				border: hex(parsed.border || parsed.base03, mode === 'dark' ? '#363642' : '#d4d4d8'),
				borderSubtle: hex(parsed.borderSubtle || parsed.base01, mode === 'dark' ? '#24242d' : '#e4e4e7'),
				ink: hex(parsed.ink || parsed.base05, mode === 'dark' ? '#f4f4f5' : '#18181b'),
				inkMuted: hex(parsed.inkMuted || parsed.base04, mode === 'dark' ? '#a1a1aa' : '#52525b'),
				inkDim: hex(parsed.inkDim || parsed.base03, mode === 'dark' ? '#71717a' : '#71717a'),
				accent: hex(parsed.accent || parsed.base0D, mode === 'dark' ? '#7aa2f7' : '#2563eb'),
				termBg: hex(parsed.termBg || parsed.canvas || parsed.base00, mode === 'dark' ? '#121216' : '#ffffff'),
				termFg: hex(parsed.termFg || parsed.ink || parsed.base05, mode === 'dark' ? '#f4f4f5' : '#18181b')
			};
			const next = [...this.data.customThemes, theme].slice(-12);
			this.patch({
				customThemes: next,
				...(mode === 'dark' ? { darkTheme: theme.id } : { lightTheme: theme.id })
			});
			return { ok: true, theme };
		} catch (err) {
			return { ok: false, error: err instanceof Error ? err.message : 'Invalid JSON theme file' };
		}
	}

	removeCustomTheme(id: string) {
		const next = this.data.customThemes.filter((t) => t.id !== id);
		const patch: Partial<LatticeSettingsData> = { customThemes: next };
		if (this.data.darkTheme === id) patch.darkTheme = DEFAULT_SETTINGS.darkTheme;
		if (this.data.lightTheme === id) patch.lightTheme = DEFAULT_SETTINGS.lightTheme;
		this.patch(patch);
	}

	skipAllAgentConfirmations() {
		const next: Record<string, string> = { ...this.data.agentPermissions };
		for (const h of AGENT_HARNESS_CATALOG) {
			next[h.id] = h.skipValue;
		}
		this.update('agentPermissions', next);
	}

	applyToDocument() {
		if (typeof document === 'undefined') return;
		const root = document.documentElement;
		const mode = this.effectiveTheme;
		const pal = this.activePalette;

		root.dataset.theme = mode;
		root.dataset.palette = pal.id;
		root.dataset.density = this.data.density;
		root.dataset.markdownStyle = this.data.markdownStyle;
		root.dataset.chatWidth = this.data.chatWidth;
		root.dataset.marks = this.data.agentMarks;
		root.dataset.workingStyle = this.data.workingStyle;
		root.style.colorScheme = mode;

		// Apply palette tokens onto the existing Tailwind v4 theme custom properties
		root.style.setProperty('--color-canvas', pal.canvas);
		root.style.setProperty('--color-panel', pal.panel);
		root.style.setProperty('--color-elevated', pal.elevated);
		root.style.setProperty('--color-hover', pal.hover);
		root.style.setProperty('--color-border-strong', pal.border);
		root.style.setProperty('--color-border-subtle', pal.borderSubtle);
		root.style.setProperty('--color-ink', pal.ink);
		root.style.setProperty('--color-ink-muted', pal.inkMuted);
		root.style.setProperty('--color-ink-dim', pal.inkDim);
		root.style.setProperty('--lattice-accent', pal.accent);
		root.style.setProperty('--lattice-term-bg', pal.termBg);
		root.style.setProperty('--lattice-term-fg', pal.termFg);

		// Typography tokens
		const uiSize = clamp(this.data.uiFontSize || 14, 9, 20);
		root.style.setProperty('--lattice-ui-font-size', `${uiSize}px`);
		root.style.setProperty('--lattice-ui-scale', `${(uiSize / 14).toFixed(4)}`);
		root.style.setProperty('--lattice-term-font-size', `${clamp(this.data.terminalFontSize || 13, 9, 22)}px`);
		root.style.setProperty('--lattice-term-font', this.data.terminalFontFamily || DEFAULT_SETTINGS.terminalFontFamily);
		root.style.setProperty('--lattice-chat-font-size', `${clamp(this.data.chatFontSize || 14, 9, 24)}px`);
		root.style.setProperty('--lattice-chat-font', this.data.chatFontFamily || DEFAULT_SETTINGS.chatFontFamily);
		root.style.setProperty('--lattice-file-font-size', `${clamp(this.data.fileFontSize || 13, 9, 24)}px`);
		if (this.data.uiFontFamily) {
			root.style.setProperty('--lattice-ui-font', this.data.uiFontFamily);
		} else {
			root.style.removeProperty('--lattice-ui-font');
		}

		try {
			window.localStorage.setItem('lattice-theme', mode);
		} catch {
			/* ignore */
		}
		for (const fn of this.themeListeners) {
			try {
				fn(mode);
			} catch {
				/* ignore */
			}
		}
	}

	private persistLocal() {
		if (typeof window === 'undefined') return;
		try {
			window.localStorage.setItem(STORAGE_KEY, JSON.stringify(this.data));
		} catch {
			/* ignore */
		}
	}

	private scheduleServerSync() {
		if (typeof window === 'undefined') return;
		if (this.syncTimer) clearTimeout(this.syncTimer);
		this.syncTimer = setTimeout(() => {
			this.syncTimer = null;
			void this.pushSharedPreferences();
		}, 500);
	}

	async pullSharedPreferences() {
		if (typeof window === 'undefined') return;
		try {
			const res = await fetch('/api/preferences');
			if (!res.ok) return;
			const body = await res.json();
			if (body?.preferences && typeof body.preferences === 'object') {
				this.syncRevision = Number(body.revision) || 0;
				const next: Partial<LatticeSettingsData> = {};
				for (const k of SHARED_KEYS) {
					if (k in body.preferences && body.preferences[k] !== undefined) {
						(next as Record<string, unknown>)[k] = body.preferences[k];
					}
				}
				if (Object.keys(next).length > 0) {
					this.data = { ...this.data, ...next };
					this.persistLocal();
					this.applyToDocument();
				}
			}
		} catch {
			/* offline — local settings stay active */
		}
	}

	async pushSharedPreferences() {
		if (typeof window === 'undefined') return;
		const payload: Record<string, unknown> = {};
		for (const k of SHARED_KEYS) {
			payload[k] = this.data[k];
		}
		try {
			const res = await fetch('/api/preferences', {
				method: 'PUT',
				headers: { 'content-type': 'application/json' },
				body: JSON.stringify({ preferences: payload })
			});
			if (!res.ok) throw new Error(`HTTP ${res.status}`);
			const body = await res.json().catch(() => ({}));
			if (typeof body?.revision === 'number') this.syncRevision = body.revision;
			this.saveError = null;
		} catch (err) {
			this.saveError = err instanceof Error ? err.message : 'Failed to sync preferences';
		}
	}

	applyRemotePreferences(prefs: Record<string, unknown>, revision?: number) {
		if (typeof revision === 'number' && revision <= this.syncRevision) return;
		if (typeof revision === 'number') this.syncRevision = revision;
		const next: Partial<LatticeSettingsData> = {};
		for (const k of SHARED_KEYS) {
			if (k in prefs && prefs[k] !== undefined) {
				(next as Record<string, unknown>)[k] = prefs[k];
			}
		}
		if (Object.keys(next).length > 0) {
			this.data = { ...this.data, ...next };
			this.persistLocal();
			this.applyToDocument();
		}
	}

	playAlertPreviewChime() {
		if (typeof window === 'undefined') return;
		try {
			const AudioCtx = window.AudioContext || (window as unknown as { webkitAudioContext: typeof AudioContext }).webkitAudioContext;
			if (!AudioCtx) return;
			const ctx = new AudioCtx();
			const osc = ctx.createOscillator();
			const gain = ctx.createGain();
			osc.type = 'sine';
			osc.frequency.setValueAtTime(587.33, ctx.currentTime);
			osc.frequency.exponentialRampToValueAtTime(880, ctx.currentTime + 0.11);
			gain.gain.setValueAtTime(0.08, ctx.currentTime);
			gain.gain.exponentialRampToValueAtTime(0.0001, ctx.currentTime + 0.28);
			osc.connect(gain);
			gain.connect(ctx.destination);
			osc.start();
			osc.stop(ctx.currentTime + 0.29);
		} catch {
			/* ignore autoplay restrictions */
		}
	}

	private async syncWakeLock() {
		if (typeof navigator === 'undefined') return;
		const wl = (navigator as Navigator & { wakeLock?: { request: (t: 'screen') => Promise<{ release: () => Promise<void> }> } }).wakeLock;
		if (!wl) return;
		if (this.data.keepScreenOn) {
			if (!this.wakeLock) {
				try {
					this.wakeLock = await wl.request('screen');
				} catch {
					/* ignore */
				}
			}
		} else if (this.wakeLock) {
			try {
				await this.wakeLock.release();
			} catch {
				/* ignore */
			}
			this.wakeLock = null;
		}
	}
}

export const latticeSettings = new LatticeSettingsStore();
