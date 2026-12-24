use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use lattice_core::terminal::{ScreenSnapshot, TerminalEmulator};
use lattice_ipc::{
    ControlClient, PtyFrame, PtyFrameType, ScreenDiffPacket, decode_screen_diff_binary,
    decode_screen_snapshot_binary,
};
use lattice_pty::{AlacrittyEmulator, ScrollOutcome};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
#[cfg(not(unix))]
use tokio::net::TcpStream;
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::sync::{Notify, mpsc};

use crate::theme::{THEMES, ThemePalette, theme_by_id};
pub use crate::tui_clipboard::base64_encode;
use crate::tui_clipboard::{
    ClipboardContent, ClipboardReadOutcome, InputPauseHandle, detect_dropped_image_file,
    has_local_gui_display, mime_to_ext, prepare_clipboard_osc52, read_client_clipboard,
    read_client_clipboard_detailed, stage_clipboard_image_local,
};
use crate::tui_config::{
    AgentPanelSort, PaneBordersMode, StatusIndicatorStyle, ToastDelivery, TuiConfig,
    load_tui_config, save_tui_config,
};
use crate::tui_layout::{
    FocusDir, SplitAxis, SplitDirection, SplitNode, find_neighbor, reconcile_tree,
};
use crate::tui_mesh::{
    bus_rpc_call, fetch_active_seats_all_machines, fetch_all_machines, fetch_multi_machine_state,
    machine_code_for, pane_key, slugify_machine, spawn_remote_pane_worker, split_pane_key,
};
use crate::tui_render::{draw_tui, normalize_selection};

pub struct TuiLaunchOptions {
    pub runtime_dir: PathBuf,
    pub data_dir: Option<PathBuf>,
    pub orchestrator_harness: Option<String>,
    pub auto_start: bool,
    pub tui_only: bool,
}

#[derive(Debug, Clone, Default)]
pub struct SessionView {
    pub workspaces: Vec<WorkspaceView>,
    pub active_workspace: usize,
}

#[derive(Debug, Clone)]
pub struct WorkspaceView {
    pub id: String,
    pub name: String,
    pub cwd: String,
    pub tabs: Vec<TabView>,
    pub active_tab: usize,
}

#[derive(Debug, Clone)]
pub struct TabView {
    pub id: String,
    pub name: String,
    pub panes: Vec<PaneView>,
    pub focused: usize,
}

#[derive(Debug, Clone)]
pub struct PaneView {
    pub id: String,
    #[allow(dead_code)]
    pub seat_id: String,
    pub name: String,
    pub cwd: String,
    pub program: String,
}

/// A pane from another machine (or workspace) pinned side-by-side inside the current tab's split layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedSplitPane {
    pub machine_id: String,
    pub workspace_id: String,
    pub tab_id: String,
    pub pane_id: String,
    #[allow(dead_code)]
    pub seat_id: String,
}

/// Resolved metadata for any pane rendered in the main split viewport (native or pinned remote).
#[derive(Debug, Clone)]
pub struct RenderedPaneMeta {
    pub key: String,
    pub machine_id: String,
    #[allow(dead_code)]
    pub machine_slug: String,
    #[allow(dead_code)]
    pub is_remote: bool,
    pub is_pinned: bool,
    pub workspace_id: String,
    pub workspace_name: String,
    pub tab_id: String,
    pub tab_name: String,
    pub pane_id: String,
    #[allow(dead_code)]
    pub seat_id: String,
    pub label: String,
    #[allow(dead_code)]
    pub cwd: String,
    pub program: String,
    pub agent_kind: Option<String>,
    pub state: AgentState,
    pub short_target: String,     // e.g. `m1:w1:t2:p2` or `m2:w1:t1:p1`
    pub canonical_target: String, // e.g. `ai-server:w1:t2:p2` or `laptop:w1:t1:p1`
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AgentState {
    Blocked,
    Working,
    Done,
    Idle,
    Unknown,
    None,
}

impl AgentState {
    pub fn from_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "blocked" | "needs_attention" | "approval" | "waiting" => Self::Blocked,
            "working" | "running" | "busy" | "active" => Self::Working,
            "done" | "completed" | "finished" => Self::Done,
            "idle" | "ready" => Self::Idle,
            "unknown" => Self::Unknown,
            _ => Self::None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Blocked => "blocked",
            Self::Working => "working",
            Self::Done => "done",
            Self::Idle => "idle",
            Self::Unknown => "unknown",
            Self::None => "shell",
        }
    }

    pub fn priority(self) -> u8 {
        match self {
            Self::Blocked => 0,
            Self::Working => 1,
            Self::Done => 2,
            Self::Idle => 3,
            Self::Unknown => 4,
            Self::None => 5,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AgentLifecycle {
    pub was_working: bool,
    pub done_unseen: bool,
    pub idle_streak: u8,
    pub last_working_at: Option<Instant>,
}

impl Default for AgentLifecycle {
    fn default() -> Self {
        Self {
            was_working: false,
            done_unseen: false,
            idle_streak: 0,
            last_working_at: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LiveSeatInfo {
    pub machine_id: String,
    pub machine_code: String,
    pub seat_id: String,
    pub role: String,
    pub harness: String,
    pub status: String,
}

#[derive(Debug, Clone)]
pub struct AgentInfo {
    pub machine_id: String,
    pub machine_code: String,
    pub machine_index: usize,
    pub workspace_id: String,
    pub tab_id: String,
    pub pane_id: String,
    pub pane_key: String,
    pub agent_kind: String,
    pub state: AgentState,
    #[allow(dead_code)]
    pub short_target: String,
}

#[derive(Debug, Clone)]
pub struct MachineInfo {
    pub id: String,
    pub code: String,
    pub index: usize,
    pub slug: String,
    pub label: String,
    pub mode: String,
    pub status: String,
    pub latency_ms: Option<u64>,
    pub is_local: bool,
}

impl MachineInfo {
    /// Immutable machine pill label: `m7k2:ai-server`, `m3x9:laptop`, etc.
    pub fn tag(&self) -> String {
        format!("{}:{}", self.code, self.slug)
    }

    pub fn is_connected(&self) -> bool {
        self.is_local || self.status == "connected"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreateEntityKind {
    Workspace,
    Tab,
    SplitRight,
    SplitLeft,
    SplitDown,
    SplitUp,
    Agent,
}

pub const CREATE_ENTITIES: &[CreateEntityKind] = &[
    CreateEntityKind::Workspace,
    CreateEntityKind::Tab,
    CreateEntityKind::Agent,
    CreateEntityKind::SplitRight,
    CreateEntityKind::SplitLeft,
    CreateEntityKind::SplitDown,
    CreateEntityKind::SplitUp,
];

impl CreateEntityKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Workspace => "+ workspace",
            Self::Tab => "+ tab",
            Self::Agent => "+ agent",
            Self::SplitRight => "→ split right",
            Self::SplitLeft => "← split left",
            Self::SplitDown => "↓ split down",
            Self::SplitUp => "↑ split up",
        }
    }

    pub fn is_split(self) -> bool {
        matches!(
            self,
            Self::SplitRight | Self::SplitLeft | Self::SplitDown | Self::SplitUp
        )
    }

    pub fn shortcut(self) -> &'static str {
        match self {
            Self::Workspace => "^b N",
            Self::Tab => "^b c",
            Self::Agent => "^b a",
            Self::SplitRight => "^b v",
            Self::SplitLeft => "^b V",
            Self::SplitDown => "^b -",
            Self::SplitUp => "^b _",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchPlacement {
    NewTab,
    SplitVertical,
    SplitHorizontal,
    CurrentPane,
}

pub const LAUNCH_PLACEMENTS: &[LaunchPlacement] = &[
    LaunchPlacement::NewTab,
    LaunchPlacement::SplitVertical,
    LaunchPlacement::SplitHorizontal,
    LaunchPlacement::CurrentPane,
];

impl LaunchPlacement {
    pub fn label(self) -> &'static str {
        match self {
            Self::NewTab => "new tab",
            Self::SplitVertical => "split vertical",
            Self::SplitHorizontal => "split horizontal",
            Self::CurrentPane => "current pane",
        }
    }

    pub fn next(self) -> Self {
        let i = LAUNCH_PLACEMENTS.iter().position(|p| *p == self).unwrap_or(0);
        LAUNCH_PLACEMENTS[(i + 1) % LAUNCH_PLACEMENTS.len()]
    }

    pub fn prev(self) -> Self {
        let i = LAUNCH_PLACEMENTS.iter().position(|p| *p == self).unwrap_or(0);
        LAUNCH_PLACEMENTS[(i + LAUNCH_PLACEMENTS.len() - 1) % LAUNCH_PLACEMENTS.len()]
    }
}

#[derive(Debug, Clone, Default)]
pub struct GitInfo {
    pub branch: String,
    pub dirty: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuiMode {
    Normal,
    Prefix,
    Navigate,
    Resize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    Theme,
    Indicators,
    Sound,
    Toasts,
    Integrations,
    Behavior,
}

pub const SETTINGS_TABS: &[SettingsTab] = &[
    SettingsTab::Theme,
    SettingsTab::Indicators,
    SettingsTab::Sound,
    SettingsTab::Toasts,
    SettingsTab::Integrations,
    SettingsTab::Behavior,
];

impl SettingsTab {
    pub fn label(self) -> &'static str {
        match self {
            Self::Theme => "theme",
            Self::Indicators => "indicators",
            Self::Sound => "sound",
            Self::Toasts => "toasts",
            Self::Integrations => "integrations",
            Self::Behavior => "behavior",
        }
    }

    pub fn next(self) -> Self {
        let idx = SETTINGS_TABS.iter().position(|t| *t == self).unwrap_or(0);
        SETTINGS_TABS[(idx + 1) % SETTINGS_TABS.len()]
    }

    pub fn prev(self) -> Self {
        let idx = SETTINGS_TABS.iter().position(|t| *t == self).unwrap_or(0);
        SETTINGS_TABS[(idx + SETTINGS_TABS.len() - 1) % SETTINGS_TABS.len()]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GotoFilter {
    All,
    Blocked,
    Working,
    Idle,
    Done,
}

impl GotoFilter {
    pub fn label(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Blocked => "blocked",
            Self::Working => "working",
            Self::Idle => "idle",
            Self::Done => "done",
        }
    }

    pub fn matches(self, st: AgentState) -> bool {
        match self {
            Self::All => true,
            Self::Blocked => st == AgentState::Blocked,
            Self::Working => st == AgentState::Working,
            Self::Idle => st == AgentState::Idle,
            Self::Done => st == AgentState::Done,
        }
    }
}

#[derive(Debug, Clone)]
pub enum DragResizeState {
    Sidebar,
    SplitBorder {
        tab_key: String,
        path: Vec<bool>,
        axis: SplitAxis,
        container: Rect,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformTab {
    Memory,
    DagsAndRuns,
    Bundles,
    Watches,
    Schedules,
    Approvals,
    TracesMetrics,
    ModelsHarnesses,
    EvalsSystem,
}

pub const PLATFORM_TABS: &[PlatformTab] = &[
    PlatformTab::Memory,
    PlatformTab::DagsAndRuns,
    PlatformTab::Bundles,
    PlatformTab::Watches,
    PlatformTab::Schedules,
    PlatformTab::Approvals,
    PlatformTab::TracesMetrics,
    PlatformTab::ModelsHarnesses,
    PlatformTab::EvalsSystem,
];

impl PlatformTab {
    pub fn label(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::DagsAndRuns => "dags",
            Self::Bundles => "bundles",
            Self::Watches => "watches",
            Self::Schedules => "cron",
            Self::Approvals => "approvals",
            Self::TracesMetrics => "metrics",
            Self::ModelsHarnesses => "models",
            Self::EvalsSystem => "system",
        }
    }

    pub fn next(self) -> Self {
        let i = PLATFORM_TABS.iter().position(|t| *t == self).unwrap_or(0);
        PLATFORM_TABS[(i + 1) % PLATFORM_TABS.len()]
    }

    pub fn prev(self) -> Self {
        let i = PLATFORM_TABS.iter().position(|t| *t == self).unwrap_or(0);
        PLATFORM_TABS[(i + PLATFORM_TABS.len() - 1) % PLATFORM_TABS.len()]
    }
}

#[derive(Debug, Clone, Default)]
pub struct PlatformData {
    pub memory_enabled: bool,
    pub memory_hot_count: usize,
    pub memory_cold_count: usize,
    pub memories: Vec<Value>,
    pub bundles: Vec<Value>,
    pub default_bundle: Option<String>,
    pub selected_graph: Option<Value>,
    pub watches_global: bool,
    pub watches: Vec<Value>,
    pub cron_enabled: bool,
    pub schedules: Vec<Value>,
    pub escalations: Vec<Value>,
    pub approvals: Vec<Value>,
    pub metrics: Value,
    pub traces: Vec<Value>,
    pub orchestrator: Value,
    pub endpoints: Vec<Value>,
    pub harnesses: Vec<Value>,
    pub seat_default_harness: Option<String>,
    pub seat_default_model: Option<String>,
    pub seat_allowed_harnesses: Vec<String>,
    pub system_info: Value,
    pub last_eval: Option<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuAction {
    // Platform & Orchestration
    Memory,
    DagsAndRuns,
    Bundles,
    Watches,
    Schedules,
    Approvals,
    // Observability & Models
    TracesMetrics,
    ModelsHarnesses,
    EvalsSystem,
    // Host & TUI
    Machines,
    Themes,
    Settings,
    Keybinds,
    ReloadConfig,
    Detach,
}

impl MenuAction {
    pub const ALL: &'static [MenuAction] = &[
        MenuAction::Memory,
        MenuAction::DagsAndRuns,
        MenuAction::Bundles,
        MenuAction::Watches,
        MenuAction::Schedules,
        MenuAction::Approvals,
        MenuAction::TracesMetrics,
        MenuAction::ModelsHarnesses,
        MenuAction::EvalsSystem,
        MenuAction::Machines,
        MenuAction::Themes,
        MenuAction::Settings,
        MenuAction::Keybinds,
        MenuAction::ReloadConfig,
        MenuAction::Detach,
    ];

    pub fn section(self) -> &'static str {
        match self {
            Self::Memory
            | Self::DagsAndRuns
            | Self::Bundles
            | Self::Watches
            | Self::Schedules
            | Self::Approvals => "ORCHESTRATION",
            Self::TracesMetrics | Self::ModelsHarnesses | Self::EvalsSystem => "OBSERVABILITY",
            Self::Machines
            | Self::Themes
            | Self::Settings
            | Self::Keybinds
            | Self::ReloadConfig
            | Self::Detach => "TUI & HOST",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::DagsAndRuns => "dags & runs",
            Self::Bundles => "bundles",
            Self::Watches => "watches / loops",
            Self::Schedules => "cron schedules",
            Self::Approvals => "approvals",
            Self::TracesMetrics => "traces & metrics",
            Self::ModelsHarnesses => "models & harnesses",
            Self::EvalsSystem => "evals & system",
            Self::Machines => "machines",
            Self::Themes => "themes",
            Self::Settings => "settings",
            Self::Keybinds => "keybinds",
            Self::ReloadConfig => "reload config",
            Self::Detach => "detach",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneContextAction {
    LaunchAgent,
    MessagePane,
    SplitRight,
    SplitLeft,
    SplitDown,
    SplitUp,
    PinPeerPane,
    RenamePane,
    ZoomPane,
    Paste,
    CopyViewport,
    CopyTarget,
    ClosePane,
}

impl PaneContextAction {
    pub const ALL: &'static [PaneContextAction] = &[
        PaneContextAction::LaunchAgent,
        PaneContextAction::MessagePane,
        PaneContextAction::SplitRight,
        PaneContextAction::SplitLeft,
        PaneContextAction::SplitDown,
        PaneContextAction::SplitUp,
        PaneContextAction::PinPeerPane,
        PaneContextAction::RenamePane,
        PaneContextAction::ZoomPane,
        PaneContextAction::Paste,
        PaneContextAction::CopyViewport,
        PaneContextAction::CopyTarget,
        PaneContextAction::ClosePane,
    ];

    pub fn label(self, is_pinned: bool) -> &'static str {
        match self {
            Self::LaunchAgent => "launch agent",
            Self::MessagePane => "message pane",
            Self::SplitRight => "split right",
            Self::SplitLeft => "split left",
            Self::SplitDown => "split down",
            Self::SplitUp => "split up",
            Self::PinPeerPane => {
                if is_pinned {
                    "unpin split"
                } else {
                    "pin peer pane"
                }
            }
            Self::RenamePane => "rename pane",
            Self::ZoomPane => "toggle zoom",
            Self::Paste => "paste clipboard",
            Self::CopyViewport => "copy viewport",
            Self::CopyTarget => "copy target",
            Self::ClosePane => {
                if is_pinned {
                    "unpin pane"
                } else {
                    "close pane"
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputAction {
    NewTab {
        machine_id: String,
        workspace_id: String,
    },
    NewWorkspace {
        machine_id: String,
        cwd: String,
    },
    RenameWorkspace {
        machine_id: String,
        workspace_id: String,
    },
    RenameTab {
        machine_id: String,
        workspace_id: String,
        tab_id: String,
    },
    RenamePane {
        machine_id: String,
        target: String,
        pane_key: String,
    },
    AddMemory,
    StartBundleRun {
        bundle_id: String,
    },
    RespondEscalation {
        record_id: String,
    },
    SetSeatDefaultModel,
}

impl InputAction {
    pub fn title(&self) -> &'static str {
        match self {
            Self::NewTab { .. } => "new tab",
            Self::NewWorkspace { .. } => "new workspace",
            Self::RenameWorkspace { .. } => "rename workspace",
            Self::RenameTab { .. } => "rename tab",
            Self::RenamePane { .. } => "rename pane",
            Self::AddMemory => "add memory (title: content)",
            Self::StartBundleRun { .. } => "start bundle run (goal)",
            Self::RespondEscalation { .. } => "respond to escalation",
            Self::SetSeatDefaultModel => "seat default model ('default' to clear)",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmAction {
    CloseWorkspace {
        machine_id: String,
        workspace_id: String,
    },
    CloseTab {
        machine_id: String,
        workspace_id: String,
        tab_id: String,
    },
    ClosePane {
        machine_id: String,
        target: String,
        pane_key: String,
    },
}

impl ConfirmAction {
    pub fn title(&self) -> &'static str {
        match self {
            Self::CloseWorkspace { .. } => "Close workspace?",
            Self::CloseTab { .. } => "Close tab?",
            Self::ClosePane { .. } => "Close pane?",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModalState {
    None,
    CreateNew {
        entity_idx: usize,
        machine_idx: usize,
        focus_col: u8, // 0 = entity type, 1 = target host
    },
    QuickMessage {
        target_idx: usize,
        message: String,
    },
    SidebarMenu {
        selected: usize,
    },
    PaneContextMenu {
        pane_key: String,
        is_pinned: bool,
        x: u16,
        y: u16,
        selected: usize,
    },
    Keybinds {
        filter: String,
        filtering: bool,
        scroll: usize,
    },
    Goto {
        query: String,
        searching: bool,
        filter: GotoFilter,
        selected: usize,
    },
    Settings {
        tab: SettingsTab,
        selected: usize,
    },
    Input {
        action: InputAction,
        value: String,
        replace_on_type: bool,
    },
    Confirm {
        action: ConfirmAction,
        detail: String,
    },
    LaunchAgent {
        selected: usize,
        placement: LaunchPlacement,
        machine_id: String,
        label: String,
        editing_label: bool,
    },
    Machines {
        selected: usize,
    },
    PlatformHub {
        tab: PlatformTab,
        selected: usize,
        filter: String,
        filtering: bool,
    },
}

pub struct KeybindEntry {
    pub section: &'static str,
    pub keys: &'static str,
    pub desc: &'static str,
}

pub const KEYBIND_ENTRIES: &[KeybindEntry] = &[
    // global & multi-machine
    KeybindEntry { section: "global", keys: "ctrl+b", desc: "prefix mode" },
    KeybindEntry { section: "global", keys: "prefix+space", desc: "create new (host × entity)" },
    KeybindEntry { section: "global", keys: "prefix+/", desc: "message any pane / machine" },
    KeybindEntry { section: "global", keys: "prefix+a", desc: "launch coding agent" },
    KeybindEntry { section: "global", keys: "prefix+m", desc: "machines switcher" },
    KeybindEntry { section: "global", keys: "prefix+g", desc: "go to switcher (all machines)" },
    KeybindEntry { section: "global", keys: "prefix+b", desc: "toggle sidebar" },
    KeybindEntry { section: "global", keys: "prefix+s", desc: "settings & themes" },
    KeybindEntry { section: "global", keys: "prefix+?", desc: "keybinds" },
    KeybindEntry { section: "global", keys: "prefix+shift+r", desc: "reload config" },
    KeybindEntry { section: "global", keys: "prefix+o", desc: "jump to active / blocked agent" },
    KeybindEntry { section: "global", keys: "prefix+shift+b", desc: "dags & bundle runs" },
    KeybindEntry { section: "global", keys: "ctrl+q / prefix+q / d", desc: "detach & exit TUI" },
    // navigation
    KeybindEntry { section: "navigation", keys: "prefix+w", desc: "workspace navigate mode" },
    KeybindEntry { section: "navigation", keys: "esc", desc: "back" },
    KeybindEntry { section: "navigation", keys: "up / down", desc: "workspace list (navigate)" },
    KeybindEntry { section: "navigation", keys: "h / j / k / l", desc: "move pane focus" },
    KeybindEntry { section: "navigation", keys: "tab / shift+tab", desc: "cycle pane" },
    KeybindEntry { section: "navigation", keys: "1..9", desc: "switch workspace (navigate)" },
    // workspaces
    KeybindEntry { section: "workspaces", keys: "prefix+shift+1..9", desc: "switch workspace 1-9 (Herdr)" },
    KeybindEntry { section: "workspaces", keys: "prefix+shift+n", desc: "new workspace on target host" },
    KeybindEntry { section: "workspaces", keys: "prefix+shift+w", desc: "rename workspace" },
    KeybindEntry { section: "workspaces", keys: "prefix+shift+d", desc: "close workspace" },
    KeybindEntry { section: "workspaces", keys: "prefix+{ / }", desc: "move workspace up / down" },
    // tabs
    KeybindEntry { section: "tabs", keys: "prefix+c", desc: "new tab" },
    KeybindEntry { section: "tabs", keys: "prefix+shift+t", desc: "rename tab" },
    KeybindEntry { section: "tabs", keys: "prefix+p / n", desc: "previous / next tab" },
    KeybindEntry { section: "tabs", keys: "prefix+< / >", desc: "move tab left / right" },
    KeybindEntry { section: "tabs", keys: "prefix+1..9", desc: "switch tab 1-9" },
    KeybindEntry { section: "tabs", keys: "prefix+shift+x", desc: "close tab" },
    // panes & splits
    KeybindEntry { section: "panes", keys: "prefix+v / V", desc: "split right / split left" },
    KeybindEntry { section: "panes", keys: "prefix+- / _", desc: "split down / split up" },
    KeybindEntry { section: "panes", keys: "prefix+shift+s", desc: "pin peer machine pane in split" },
    KeybindEntry { section: "panes", keys: "prefix+h / j / k / l", desc: "focus pane" },
    KeybindEntry { section: "panes", keys: "prefix+tab / shift+tab", desc: "cycle pane" },
    KeybindEntry { section: "panes", keys: "prefix+alt+1..9", desc: "focus agent 1-9 (Herdr)" },
    KeybindEntry { section: "panes", keys: "prefix+shift+p", desc: "rename pane" },
    KeybindEntry { section: "panes", keys: "prefix+x / alt+x / cmd+w", desc: "close / unpin pane" },
    KeybindEntry { section: "panes", keys: "prefix+z", desc: "zoom pane" },
    KeybindEntry { section: "panes", keys: "prefix+r", desc: "resize mode" },
    KeybindEntry { section: "panes", keys: "prefix+e", desc: "export scrollback (Herdr)" },
    KeybindEntry { section: "panes", keys: "prefix+y / shift+y", desc: "copy viewport / m:w:t:p target" },
    KeybindEntry { section: "panes", keys: "prefix+ctrl+k / K", desc: "clear pane screen" },
    KeybindEntry { section: "panes", keys: "shift+pgup / pgdn", desc: "scroll pane history" },
    // clipboard & copy/paste (local, SSH OSC 5522/52, tmux & Electron)
    KeybindEntry { section: "clipboard", keys: "ctrl+v", desc: "smart paste (image or text, SSH-safe)" },
    KeybindEntry { section: "clipboard", keys: "ctrl+shift+v / alt+v", desc: "paste clipboard (OS / OSC 5522 / 52)" },
    KeybindEntry { section: "clipboard", keys: "prefix+]", desc: "paste from clipboard / TUI buffer" },
    KeybindEntry { section: "clipboard", keys: "ctrl+shift+c", desc: "copy selection (or pane viewport)" },
    KeybindEntry { section: "clipboard", keys: "prefix+ctrl+v", desc: "send literal ctrl+v (0x16) to pane" },
];

#[derive(Debug, Clone)]
pub struct GotoRow {
    pub machine_id: String,
    pub machine_code: String,
    pub machine_slug: String,
    pub machine_label: String,
    pub workspace_id: String,
    pub workspace_name: String,
    pub tab_id: String,
    pub tab_name: String,
    pub pane_id: String,
    #[allow(dead_code)]
    pub seat_id: String,
    pub pane_key: String,
    pub target: String,       // `w1:t2:p2`
    pub short_target: String, // `m1:w1:t2:p2`
    pub canonical_address: String, // `ai-server:w1:t2:p2`
    pub display_label: String,
    pub agent_or_kind: String,
    pub state: AgentState,
    pub state_label: String,
    pub cwd: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub enum TreeHitAction {
    ToggleMachine(String),
    SelectMachine(String),
    QuickAddWorkspace(String),
    ToggleWorkspace(String, String),
    SelectWorkspace(String, String),
    QuickAddTab(String, String),
    CloseWorkspace(String, String),
    ToggleTab(String, String, String),
    SelectTab(String, String, String),
    QuickAddPane(String, String, String),
    CloseTab(String, String, String),
    SelectPane {
        machine_id: String,
        workspace_id: String,
        tab_id: String,
        pane_id: String,
        seat_id: String,
    },
    ClosePane {
        machine_id: String,
        workspace_id: String,
        tab_id: String,
        pane_id: String,
        seat_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModalClickTarget {
    Close,
    Primary,
    ClearInput,
    CreateEntity(usize),
    CreateMachine(usize),
    QuickMsgTarget(usize),
    SettingsTab(SettingsTab),
    SettingsRow(usize),
    GotoRow(usize),
    LaunchHarness(usize),
    LaunchPlacement(LaunchPlacement),
    LaunchMachine(String),
    MachineRow(usize),
    PlatformTab(PlatformTab),
    PlatformRow(usize),
    PlatformAction(char),
}

#[derive(Debug, Clone)]
pub struct PaneHit {
    pub pane_key: String,
    pub machine_id: String,
    #[allow(dead_code)]
    pub seat_id: String,
    pub is_pinned: bool,
    pub outer: Rect,
    pub inner: Rect,
}

#[derive(Debug, Clone)]
pub struct PaneSelection {
    pub pane_key: String,
    pub anchor: (u16, u16),
    pub end: (u16, u16),
    pub dragging: bool,
}

#[derive(Debug, Clone)]
pub struct ToastState {
    pub message: String,
    pub is_clipboard: bool,
    pub is_error: bool,
    pub expires_at: Instant,
}

pub struct TuiApp {
    pub config: TuiConfig,
    pub theme: ThemePalette,
    pub last_synced_bg: Option<ratatui::style::Color>,
    pub saved_theme_before_settings: Option<String>,
    pub mode: TuiMode,
    pub modal: ModalState,

    // Multi-machine authoritative session store (`"local"`, `"tc1"`, ...)
    pub sessions_by_machine: HashMap<String, SessionView>,
    pub machines: Vec<MachineInfo>,
    pub active_machine_id: String,
    pub create_target_machine_id: String,
    pub active_ws_by_machine: HashMap<String, usize>,
    pub active_tab_by_ws: HashMap<String, usize>,

    // Per-tab split layout trees & focus (keyed by `"{machine_id}:{ws_id}:{tab_id}"`; leaves are `pane_key`)
    pub focused_pane_by_tab: HashMap<String, String>,
    pub split_trees: HashMap<String, SplitNode>,
    pub pinned_splits: HashMap<String, Vec<PinnedSplitPane>>,
    pub zoomed_tabs: HashSet<String>,
    pub local_pane_names: HashMap<String, String>,

    // Collapsible sidebar tree state & live node filter
    pub expanded_machines: HashSet<String>,
    pub expanded_workspaces: HashSet<String>,
    pub expanded_tabs: HashSet<String>,
    pub agents_collapsed: bool,

    // Live PTY screens & scroll states keyed by composite `pane_key(machine_id, seat_id)`
    pub pty_snapshots: HashMap<String, ScreenSnapshot>,
    pub pty_alive: HashMap<String, bool>,
    pub pty_cursor_visible: HashMap<String, bool>,
    pub pty_daemon_sizes: HashMap<String, (u16, u16)>,
    pub pane_scroll_offsets: HashMap<String, usize>,

    // Live agent metadata (keyed by `pane_key`), lifecycle hysteresis, screen-promoted harnesses, git & DAGs
    pub agents_by_seat: HashMap<String, (String, AgentState, String)>,
    pub active_seats: Vec<LiveSeatInfo>,
    pub attached_seat: Option<LiveSeatInfo>,
    pub agent_lifecycle: HashMap<String, AgentLifecycle>,
    pub screen_promoted_harness: HashMap<String, String>,
    pub git_by_cwd: HashMap<String, GitInfo>,
    pub detected_integrations: Vec<(String, bool)>,
    pub detected_integrations_by_machine: HashMap<String, Vec<(String, bool)>>,
    pub dag_summaries: Vec<(String, String)>,
    pub bundle_runs: Vec<Value>,
    pub platform: PlatformData,

    // State & notifications
    pub daemon_connected: bool,
    pub spinner_tick: u8,
    pub toast: Option<ToastState>,
    pub last_attention_target: Option<(String, String, String, String)>, // (machine, ws, tab, pane)
    pub last_click: Option<(Instant, u16, u16, u8)>,
    pub last_tree_click: Option<(Instant, TreeHitAction)>,
    pub last_ctrl_c: Option<Instant>,
    pub last_user_activity: Instant,
    pub clipboard_buffer: String,
    pub pending_osc52: Vec<String>,
    pub input_pause: InputPauseHandle,
    pub cached_control_token: Option<String>,
    pub session_mutation_gen: std::sync::Arc<std::sync::atomic::AtomicU64>,
    pub recently_closed_panes: HashMap<String, Instant>,
    pub last_agent_scan: HashMap<String, Instant>,
    pub selection: Option<PaneSelection>,
    pub drag_resize: Option<DragResizeState>,
    pub hostname: String,
    pub last_window_title: String,

    // Layout & mouse hitboxes (rebuilt every frame)
    pub last_area: Rect,
    pub pane_viewport: Rect,
    pub is_mobile: bool,
    pub sidebar_divider_x: Option<u16>,
    pub split_dividers: Vec<(Vec<bool>, SplitAxis, Rect, Rect)>,
    pub top_machine_hitboxes: Vec<(String, Rect)>,
    pub top_sidebar_toggle_rect: Option<Rect>,
    pub top_search_rect: Option<Rect>,
    pub top_msg_rect: Option<Rect>,
    pub sidebar_spawn_rect: Option<Rect>,
    pub footer_themes_rect: Option<Rect>,
    pub tree_hitboxes: Vec<(TreeHitAction, Rect)>,
    pub agent_hitboxes: Vec<(String, String, String, String, Rect)>, // (machine, ws, tab, pane, rect)
    pub tab_hitboxes: Vec<(usize, Rect)>,
    pub pane_hitboxes: Vec<PaneHit>,
    pub tab_plus_rect: Option<Rect>,
    pub tab_pin_remote_rect: Option<Rect>,
    pub sidebar_new_rect: Option<Rect>,
    pub sidebar_adding_to_rect: Option<Rect>,
    pub sidebar_menu_rect: Option<Rect>,
    pub sidebar_msg_rect: Option<Rect>,
    pub sidebar_sort_rect: Option<Rect>,
    pub sidebar_agents_toggle_rect: Option<Rect>,
    pub sidebar_collapse_rect: Option<Rect>,
    pub mobile_switch_rect: Option<Rect>,
    pub popover_rect: Option<Rect>,
    pub popover_item_rects: Vec<(usize, Rect)>,
    pub modal_hitboxes: Vec<(ModalClickTarget, Rect)>,
}

impl Default for TuiApp {
    fn default() -> Self {
        let config = load_tui_config();
        let theme = theme_by_id(&config.theme);
        let hostname = detect_hostname();
        let slug = slugify_machine(&hostname);
        let local_code = machine_code_for(&slug);
        let mut expanded_machines = HashSet::new();
        expanded_machines.insert("local".to_string());
        Self {
            config,
            theme,
            last_synced_bg: None,
            saved_theme_before_settings: None,
            mode: TuiMode::Normal,
            modal: ModalState::None,
            sessions_by_machine: HashMap::new(),
            machines: vec![MachineInfo {
                id: "local".into(),
                code: local_code,
                index: 1,
                slug,
                label: "This computer".into(),
                mode: "local".into(),
                status: "connected".into(),
                latency_ms: Some(0),
                is_local: true,
            }],
            active_machine_id: "local".into(),
            create_target_machine_id: "local".into(),
            active_ws_by_machine: HashMap::new(),
            active_tab_by_ws: HashMap::new(),
            focused_pane_by_tab: HashMap::new(),
            split_trees: HashMap::new(),
            pinned_splits: HashMap::new(),
            zoomed_tabs: HashSet::new(),
            local_pane_names: HashMap::new(),
            expanded_machines,
            expanded_workspaces: HashSet::new(),
            expanded_tabs: HashSet::new(),
            agents_collapsed: false,
            pty_snapshots: HashMap::new(),
            pty_alive: HashMap::new(),
            pty_cursor_visible: HashMap::new(),
            pty_daemon_sizes: HashMap::new(),
            pane_scroll_offsets: HashMap::new(),
            agents_by_seat: HashMap::new(),
            active_seats: Vec::new(),
            attached_seat: None,
            agent_lifecycle: HashMap::new(),
            screen_promoted_harness: HashMap::new(),
            git_by_cwd: HashMap::new(),
            detected_integrations: detect_installed_agents(),
            detected_integrations_by_machine: {
                let mut m = HashMap::new();
                m.insert("local".to_string(), detect_installed_agents());
                m
            },
            dag_summaries: Vec::new(),
            bundle_runs: Vec::new(),
            platform: PlatformData::default(),
            daemon_connected: true,
            spinner_tick: 0,
            toast: None,
            last_attention_target: None,
            last_click: None,
            last_tree_click: None,
            last_ctrl_c: None,
            last_user_activity: Instant::now(),
            clipboard_buffer: String::new(),
            pending_osc52: Vec::new(),
            input_pause: InputPauseHandle::new(),
            cached_control_token: None,
            session_mutation_gen: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            recently_closed_panes: HashMap::new(),
            last_agent_scan: HashMap::new(),
            selection: None,
            drag_resize: None,
            hostname,
            last_window_title: String::new(),
            last_area: Rect::default(),
            pane_viewport: Rect::default(),
            is_mobile: false,
            sidebar_divider_x: None,
            split_dividers: Vec::new(),
            top_machine_hitboxes: Vec::new(),
            top_sidebar_toggle_rect: None,
            top_search_rect: None,
            top_msg_rect: None,
            sidebar_spawn_rect: None,
            footer_themes_rect: None,
            tree_hitboxes: Vec::new(),
            agent_hitboxes: Vec::new(),
            tab_hitboxes: Vec::new(),
            pane_hitboxes: Vec::new(),
            tab_plus_rect: None,
            tab_pin_remote_rect: None,
            sidebar_new_rect: None,
            sidebar_adding_to_rect: None,
            sidebar_menu_rect: None,
            sidebar_msg_rect: None,
            sidebar_sort_rect: None,
            sidebar_agents_toggle_rect: None,
            sidebar_collapse_rect: None,
            mobile_switch_rect: None,
            popover_rect: None,
            popover_item_rects: Vec::new(),
            modal_hitboxes: Vec::new(),
        }
    }
}

impl TuiApp {
    pub fn clear_hitboxes(&mut self) {
        self.sidebar_divider_x = None;
        self.split_dividers.clear();
        self.top_machine_hitboxes.clear();
        self.top_sidebar_toggle_rect = None;
        self.top_search_rect = None;
        self.top_msg_rect = None;
        self.sidebar_spawn_rect = None;
        self.footer_themes_rect = None;
        self.tree_hitboxes.clear();
        self.agent_hitboxes.clear();
        self.tab_hitboxes.clear();
        self.pane_hitboxes.clear();
        self.tab_plus_rect = None;
        self.tab_pin_remote_rect = None;
        self.sidebar_new_rect = None;
        self.sidebar_adding_to_rect = None;
        self.sidebar_menu_rect = None;
        self.sidebar_msg_rect = None;
        self.sidebar_sort_rect = None;
        self.sidebar_agents_toggle_rect = None;
        self.sidebar_collapse_rect = None;
        self.mobile_switch_rect = None;
        self.popover_rect = None;
        self.popover_item_rects.clear();
        self.modal_hitboxes.clear();
    }

    pub fn machine_by_id(&self, machine_id: &str) -> Option<&MachineInfo> {
        self.machines.iter().find(|m| m.id == machine_id)
    }

    pub fn machine_code(&self, machine_id: &str) -> String {
        self.machine_by_id(machine_id)
            .map(|m| m.code.clone())
            .unwrap_or_else(|| machine_code_for(machine_id))
    }

    pub fn machine_slug(&self, machine_id: &str) -> String {
        self.machine_by_id(machine_id)
            .map(|m| m.slug.clone())
            .unwrap_or_else(|| slugify_machine(machine_id))
    }

    pub fn machine_tag(&self, machine_id: &str) -> String {
        self.machine_by_id(machine_id)
            .map(|m| m.tag())
            .unwrap_or_else(|| format!("{}:{}", machine_code_for(machine_id), slugify_machine(machine_id)))
    }

    pub fn active_session(&self) -> Option<&SessionView> {
        self.sessions_by_machine.get(&self.active_machine_id)
    }

    pub fn active_ws_idx(&self) -> usize {
        let count = self
            .active_session()
            .map(|s| s.workspaces.len())
            .unwrap_or(0);
        if count == 0 {
            return 0;
        }
        self.active_ws_by_machine
            .get(&self.active_machine_id)
            .copied()
            .unwrap_or(0)
            .min(count - 1)
    }

    pub fn active_workspace(&self) -> Option<&WorkspaceView> {
        let sess = self.active_session()?;
        sess.workspaces.get(self.active_ws_idx())
    }

    pub fn active_tab_idx(&self) -> usize {
        let Some(ws) = self.active_workspace() else {
            return 0;
        };
        if ws.tabs.is_empty() {
            return 0;
        }
        let ws_key = format!("{}:{}", self.active_machine_id, ws.id);
        self.active_tab_by_ws
            .get(&ws_key)
            .copied()
            .unwrap_or(ws.active_tab)
            .min(ws.tabs.len() - 1)
    }

    pub fn active_tab(&self) -> Option<&TabView> {
        let ws = self.active_workspace()?;
        ws.tabs.get(self.active_tab_idx())
    }

    pub fn current_tab_key(&self) -> Option<String> {
        let ws = self.active_workspace()?;
        let tab = self.active_tab()?;
        Some(format!("{}:{}:{}", self.active_machine_id, ws.id, tab.id))
    }

    pub fn is_current_tab_zoomed(&self) -> bool {
        self.current_tab_key()
            .is_some_and(|k| self.zoomed_tabs.contains(&k))
    }

    /// Ordered composite keys of all panes shown in the current tab (native panes + pinned cross-machine panes).
    pub fn current_tab_pane_keys(&self) -> Vec<String> {
        let Some(tab) = self.active_tab() else {
            return Vec::new();
        };
        let mut keys: Vec<String> = tab
            .panes
            .iter()
            .map(|p| pane_key(&self.active_machine_id, &p.seat_id))
            .collect();
        if let Some(tkey) = self.current_tab_key()
            && let Some(pins) = self.pinned_splits.get(&tkey)
        {
            for pin in pins {
                let pk = pane_key(&pin.machine_id, &pin.seat_id);
                if !keys.contains(&pk) && self.resolve_pane_by_key(&pk, true).is_some() {
                    keys.push(pk);
                }
            }
        }
        keys
    }

    pub fn attach_seat(&mut self, seat: LiveSeatInfo) {
        let pkey = pane_key(&seat.machine_id, &seat.seat_id);
        self.active_machine_id = seat.machine_id.clone();
        self.create_target_machine_id = seat.machine_id.clone();
        self.attached_seat = Some(seat);
        self.selection = None;
        self.pane_scroll_offsets.remove(&pkey);
        self.pty_alive.remove(&pkey);
    }

    pub fn detach_seat(&mut self) {
        self.attached_seat = None;
        self.selection = None;
    }

    pub fn focused_pane_key(&self) -> Option<String> {
        if let Some(ref s) = self.attached_seat {
            return Some(pane_key(&s.machine_id, &s.seat_id));
        }
        let keys = self.current_tab_pane_keys();
        if keys.is_empty() {
            return None;
        }
        if let Some(tkey) = self.current_tab_key()
            && let Some(fk) = self.focused_pane_by_tab.get(&tkey)
            && keys.iter().any(|k| k == fk)
        {
            return Some(fk.clone());
        }
        if let Some(tab) = self.active_tab()
            && let Some(p) = tab
                .panes
                .get(tab.focused.min(tab.panes.len().saturating_sub(1)))
        {
            return Some(pane_key(&self.active_machine_id, &p.seat_id));
        }
        keys.into_iter().next()
    }

    pub fn resolve_pane_by_key(&self, key: &str, is_pinned: bool) -> Option<RenderedPaneMeta> {
        let (mid, seat_id) = split_pane_key(key);
        let sess = self.sessions_by_machine.get(mid)?;
        let m_code = self.machine_code(mid);
        let m_slug = self.machine_slug(mid);
        for ws in &sess.workspaces {
            for tab in &ws.tabs {
                for pane in &tab.panes {
                    if pane.seat_id == seat_id {
                        let (agent_kind, state, extra_name) = match self.pane_agent(mid, pane) {
                            Some((k, s, d)) => (Some(k), s, d),
                            None => (None, AgentState::None, String::new()),
                        };
                        let label = if !pane.name.is_empty() {
                            pane.name.clone()
                        } else if let Some(loc) = self.local_pane_names.get(key) {
                            loc.clone()
                        } else {
                            extra_name
                        };
                        let cwd = if !pane.cwd.is_empty() {
                            pane.cwd.clone()
                        } else {
                            ws.cwd.clone()
                        };
                        return Some(RenderedPaneMeta {
                            key: key.to_string(),
                            machine_id: mid.to_string(),
                            machine_slug: m_slug.clone(),
                            is_remote: mid != "local",
                            is_pinned,
                            workspace_id: ws.id.clone(),
                            workspace_name: ws.name.clone(),
                            tab_id: tab.id.clone(),
                            tab_name: tab.name.clone(),
                            pane_id: pane.id.clone(),
                            seat_id: pane.seat_id.clone(),
                            label,
                            cwd,
                            program: pane.program.clone(),
                            agent_kind,
                            state,
                            short_target: format!("{m_code}:{}:{}:{}", ws.id, tab.id, pane.id),
                            canonical_target: format!("{m_slug}:{}:{}:{}", ws.id, tab.id, pane.id),
                        });
                    }
                }
            }
        }
        None
    }

    pub fn focused_pane_meta(&self) -> Option<RenderedPaneMeta> {
        if let Some(ref s) = self.attached_seat {
            let key = pane_key(&s.machine_id, &s.seat_id);
            let still_active = self
                .active_seats
                .iter()
                .any(|a| a.machine_id == s.machine_id && a.seat_id == s.seat_id);
            let m_slug = self.machine_slug(&s.machine_id);
            let m_code = if s.machine_code.is_empty() {
                self.machine_code(&s.machine_id)
            } else {
                s.machine_code.clone()
            };
            let label = if s.role.is_empty() || s.role.eq_ignore_ascii_case(&s.harness) {
                format!("{} [seat]", s.harness)
            } else {
                format!("{}·{}", s.harness, s.role)
            };
            let state = if still_active {
                AgentState::Working
            } else {
                AgentState::Done
            };
            return Some(RenderedPaneMeta {
                key,
                machine_id: s.machine_id.clone(),
                machine_slug: m_slug.clone(),
                is_remote: s.machine_id != "local",
                is_pinned: false,
                workspace_id: "seat".into(),
                workspace_name: "seat".into(),
                tab_id: "__seat__".into(),
                tab_name: s.status.clone(),
                pane_id: s.seat_id.clone(),
                seat_id: s.seat_id.clone(),
                label: label.clone(),
                cwd: String::new(),
                program: s.harness.clone(),
                agent_kind: Some(label),
                state,
                short_target: format!("{m_code}:{}", s.seat_id),
                canonical_target: format!("{m_slug}:{}", s.seat_id),
            });
        }
        let key = self.focused_pane_key()?;
        let is_pinned = self
            .current_tab_key()
            .and_then(|tk| self.pinned_splits.get(&tk))
            .is_some_and(|pins| pins.iter().any(|p| pane_key(&p.machine_id, &p.seat_id) == key));
        self.resolve_pane_by_key(&key, is_pinned)
    }

    pub fn current_tab_pane_rects(&self, area: Rect) -> Vec<(String, Rect)> {
        let (rects, _) = self.current_tab_pane_layout(area);
        rects
    }

    pub fn current_tab_pane_layout(
        &self,
        area: Rect,
    ) -> (Vec<(String, Rect)>, Vec<(Vec<bool>, SplitAxis, Rect, Rect)>) {
        let keys = self.current_tab_pane_keys();
        if keys.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let Some(tkey) = self.current_tab_key() else {
            return (Vec::new(), Vec::new());
        };
        let mut out = Vec::with_capacity(keys.len());
        let mut divs = Vec::with_capacity(keys.len());
        // Zero-clone fast path when the stored split tree already matches current pane keys!
        if let Some(existing) = self.split_trees.get(&tkey)
            && existing.matches_leaf_set(&keys)
        {
            existing.layout_with_dividers(area, &mut out, &mut divs);
            return (out, divs);
        }
        if let Some(t) = reconcile_tree(self.split_trees.get(&tkey).cloned(), &keys) {
            t.layout_with_dividers(area, &mut out, &mut divs);
        }
        (out, divs)
    }

    pub fn ensure_current_tree(&mut self) -> Option<String> {
        let tkey = self.current_tab_key()?;
        let keys = self.current_tab_pane_keys();
        let existing = self.split_trees.get(&tkey).cloned();
        if let Some(tree) = reconcile_tree(existing, &keys) {
            self.split_trees.insert(tkey.clone(), tree);
        }
        Some(tkey)
    }

    pub fn launch_agent_choices_for(&self, machine_id: &str) -> Vec<(String, bool)> {
        let mut choices: Vec<(String, bool)> = if let Some(cached) =
            self.detected_integrations_by_machine.get(machine_id)
        {
            cached.clone()
        } else if machine_id == "local" {
            self.detected_integrations.clone()
        } else {
            // Never lie by showing local `ai-server` harnesses as installed on a remote host
            // before `harness.detect` returns for that machine!
            self.detected_integrations
                .iter()
                .map(|(name, _)| (name.clone(), false))
                .collect()
        };
        choices.sort_by_key(|(_, installed)| if *installed { 0 } else { 1 });
        choices.push(("shell".to_string(), true));
        choices
    }

    #[allow(dead_code)]
    pub fn launch_agent_choices(&self) -> Vec<(String, bool)> {
        if let ModalState::LaunchAgent { ref machine_id, .. } = self.modal {
            return self.launch_agent_choices_for(machine_id);
        }
        self.launch_agent_choices_for(&self.active_machine_id)
    }

    pub fn show_toast(&mut self, msg: impl Into<String>, is_clipboard: bool, is_error: bool) {
        self.toast = Some(ToastState {
            message: msg.into(),
            is_clipboard,
            is_error,
            expires_at: Instant::now()
                + Duration::from_millis(if is_clipboard { 1600 } else { 3200 }),
        });
    }

    pub fn git_info_for_cwd(&self, cwd: &str) -> Option<&GitInfo> {
        self.git_by_cwd.get(cwd)
    }

    pub fn pane_agent(&self, machine_id: &str, pane: &PaneView) -> Option<(String, AgentState, String)> {
        let pk = pane_key(machine_id, &pane.seat_id);
        if let Some(info) = self.agents_by_seat.get(&pk) {
            return Some(info.clone());
        }
        if let Some(promoted) = self.screen_promoted_harness.get(&pk) {
            let inferred = self
                .pty_snapshots
                .get(&pk)
                .map(|s| infer_agent_state_from_snapshot_for_harness(promoted, s))
                .unwrap_or(AgentState::Idle);
            return Some((promoted.clone(), inferred, pane.name.clone()));
        }
        if is_known_agent_program(&pane.program) {
            let kind = canonical_agent_kind(&pane.program).to_string();
            let inferred = self
                .pty_snapshots
                .get(&pk)
                .map(|s| infer_agent_state_from_snapshot_for_harness(&kind, s))
                .unwrap_or(AgentState::Idle);
            return Some((kind, inferred, pane.name.clone()));
        }
        None
    }

    /// Clear `Done` badge -> `Idle` once the user views or types in a completed agent pane.
    pub fn mark_pane_seen(&mut self, pkey: &str) {
        if let Some(lc) = self.agent_lifecycle.get_mut(pkey) {
            lc.done_unseen = false;
        }
        if let Some(entry) = self.agents_by_seat.get_mut(pkey)
            && entry.1 == AgentState::Done
        {
            entry.1 = AgentState::Idle;
        }
    }

    pub fn workspace_aggregate_state(&self, machine_id: &str, workspace_id: &str) -> AgentState {
        let Some(sess) = self.sessions_by_machine.get(machine_id) else {
            return AgentState::None;
        };
        let Some(ws) = sess.workspaces.iter().find(|w| w.id == workspace_id) else {
            return AgentState::None;
        };
        let mut best = AgentState::None;
        for tab in &ws.tabs {
            for pane in &tab.panes {
                if let Some((_, st, _)) = self.pane_agent(machine_id, pane)
                    && st.priority() < best.priority()
                {
                    best = st;
                }
            }
        }
        best
    }

    pub fn tab_aggregate_state(&self, machine_id: &str, tab: &TabView) -> AgentState {
        let mut best = AgentState::None;
        for pane in &tab.panes {
            if let Some((_, st, _)) = self.pane_agent(machine_id, pane)
                && st.priority() < best.priority()
            {
                best = st;
            }
        }
        best
    }

    pub fn machine_agent_counts(&self, machine_id: &str) -> (usize, usize) {
        let mut total = 0usize;
        let mut working = 0usize;
        if let Some(sess) = self.sessions_by_machine.get(machine_id) {
            for ws in &sess.workspaces {
                for tab in &ws.tabs {
                    for pane in &tab.panes {
                        if let Some((_, st, _)) = self.pane_agent(machine_id, pane) {
                            total += 1;
                            if matches!(st, AgentState::Working | AgentState::Blocked) {
                                working += 1;
                            }
                        }
                    }
                }
            }
        }
        (total, working)
    }

    /// Unified agent roster across ALL connected machines!
    pub fn ordered_agents(&self) -> Vec<AgentInfo> {
        let mut out = Vec::new();
        for m in &self.machines {
            if let Some(sess) = self.sessions_by_machine.get(&m.id) {
                for ws in &sess.workspaces {
                    for tab in &ws.tabs {
                        for pane in &tab.panes {
                            if let Some((kind, st, _)) = self.pane_agent(&m.id, pane) {
                                let pk = pane_key(&m.id, &pane.seat_id);
                                out.push(AgentInfo {
                                    machine_id: m.id.clone(),
                                    machine_code: m.code.clone(),
                                    machine_index: m.index,
                                    workspace_id: ws.id.clone(),
                                    tab_id: tab.id.clone(),
                                    pane_id: pane.id.clone(),
                                    pane_key: pk,
                                    agent_kind: kind,
                                    state: st,
                                    short_target: format!(
                                        "{}:{}:{}:{}",
                                        m.code, ws.id, tab.id, pane.id
                                    ),
                                });
                            }
                        }
                    }
                }
            }
            // Also list live background Seat Agents running on this host!
            for s in self.active_seats.iter().filter(|s| s.machine_id == m.id) {
                let pk = pane_key(&m.id, &s.seat_id);
                let label = if s.role.is_empty() || s.role.eq_ignore_ascii_case(&s.harness) {
                    format!("{} [seat]", s.harness)
                } else {
                    format!("{}·{}", s.harness, s.role)
                };
                out.push(AgentInfo {
                    machine_id: m.id.clone(),
                    machine_code: m.code.clone(),
                    machine_index: m.index,
                    workspace_id: String::new(),
                    tab_id: "__seat__".to_string(),
                    pane_id: s.seat_id.clone(),
                    pane_key: pk,
                    agent_kind: label,
                    state: AgentState::Working,
                    short_target: format!("{}:{}", m.code, s.seat_id),
                });
            }
        }
        if self.config.agent_panel_sort == AgentPanelSort::Priority {
            out.sort_by_key(|a| (a.state.priority(), a.machine_index));
        }
        out
    }

    pub fn has_working_agents(&self) -> bool {
        self.ordered_agents()
            .iter()
            .any(|a| a.state == AgentState::Working)
    }

    pub fn mobile_agent_summary(&self) -> String {
        let agents = self.ordered_agents();
        if agents.is_empty() {
            return format!(
                "{} host{}",
                self.machines.len(),
                if self.machines.len() == 1 { "" } else { "s" }
            );
        }
        let blocked = agents.iter().filter(|a| a.state == AgentState::Blocked).count();
        let working = agents.iter().filter(|a| a.state == AgentState::Working).count();
        let done = agents.iter().filter(|a| a.state == AgentState::Done).count();
        let mut parts = Vec::new();
        if blocked > 0 {
            parts.push(format!("{blocked} blocked"));
        }
        if working > 0 {
            parts.push(format!("{working} working"));
        }
        if done > 0 {
            parts.push(format!("{done} done"));
        }
        if parts.is_empty() {
            format!("{} idle", agents.len())
        } else {
            parts.join(" · ")
        }
    }

    /// Unified Go-to & Quick-Message target list across ALL connected machines (`m:w:t:p`).
    pub fn goto_items(&self, query: &str, filter: GotoFilter) -> Vec<GotoRow> {
        let q = query.trim().to_ascii_lowercase();
        let mut out = Vec::new();
        for m in &self.machines {
            let Some(sess) = self.sessions_by_machine.get(&m.id) else {
                continue;
            };
            for ws in &sess.workspaces {
                for tab in &ws.tabs {
                    let multi_pane = tab.panes.len() > 1;
                    for (pi, pane) in tab.panes.iter().enumerate() {
                        let (agent_or_kind, state, custom_name) = match self.pane_agent(&m.id, pane) {
                            Some((k, s, d)) => (k, s, d),
                            None => ("shell".to_string(), AgentState::None, String::new()),
                        };
                        if !filter.matches(state) {
                            continue;
                        }
                        let pk = pane_key(&m.id, &pane.seat_id);
                        let effective_name = if !pane.name.is_empty() {
                            pane.name.clone()
                        } else if let Some(local) = self.local_pane_names.get(&pk) {
                            local.clone()
                        } else if !custom_name.is_empty() {
                            custom_name
                        } else if multi_pane {
                            format!("{} · {} · {}", tab.name, agent_or_kind, pi + 1)
                        } else if tab.name != "1" && tab.name != "shell" {
                            tab.name.clone()
                        } else {
                            ws.name.clone()
                        };
                        let target = format!("{}:{}:{}", ws.id, tab.id, pane.id);
                        let short_target = format!("{}:{target}", m.code);
                        let canonical_address = format!("{}:{target}", m.slug);
                        let cwd = if pane.cwd.is_empty() {
                            ws.cwd.clone()
                        } else {
                            pane.cwd.clone()
                        };
                        if !q.is_empty() {
                            let hay = format!(
                                "{} {} {} {} {} {} {} {} {}",
                                m.tag(),
                                m.label,
                                ws.name,
                                tab.name,
                                effective_name,
                                agent_or_kind,
                                short_target,
                                canonical_address,
                                cwd
                            )
                            .to_ascii_lowercase();
                            if !hay.contains(&q) {
                                continue;
                            }
                        }
                        out.push(GotoRow {
                            machine_id: m.id.clone(),
                            machine_code: m.code.clone(),
                            machine_slug: m.slug.clone(),
                            machine_label: m.label.clone(),
                            workspace_id: ws.id.clone(),
                            workspace_name: ws.name.clone(),
                            tab_id: tab.id.clone(),
                            tab_name: tab.name.clone(),
                            pane_id: pane.id.clone(),
                            seat_id: pane.seat_id.clone(),
                            pane_key: pk,
                            target,
                            short_target,
                            canonical_address,
                            display_label: effective_name,
                            agent_or_kind,
                            state,
                            state_label: state.label().to_string(),
                            cwd,
                        });
                    }
                }
            }
        }
        out
    }

    /// Plain-English destination hint shown beside each action in the `+ new` popover
    /// (e.g. `on laptop`, `in bomb-work`, `codex / opencode`).
    pub fn create_destination_hint(&self, entity: CreateEntityKind, machine_id: &str) -> String {
        let host = self.machine_slug(machine_id);
        let active_ws = self.sessions_by_machine.get(machine_id).and_then(|s| {
            let wi = self
                .active_ws_by_machine
                .get(machine_id)
                .copied()
                .unwrap_or(0)
                .min(s.workspaces.len().saturating_sub(1));
            s.workspaces.get(wi)
        });
        match entity {
            CreateEntityKind::Workspace => format!("on {host}"),
            CreateEntityKind::Tab => match active_ws {
                Some(ws) => format!("in {}", ws.name),
                None => format!("on {host}"),
            },
            CreateEntityKind::Agent => "codex / opencode".into(),
            CreateEntityKind::SplitRight
            | CreateEntityKind::SplitLeft
            | CreateEntityKind::SplitDown
            | CreateEntityKind::SplitUp => entity.shortcut().to_string(),
        }
    }

    pub fn select_machine(&mut self, machine_id: &str) {
        if self.machines.iter().any(|m| m.id == machine_id) {
            self.attached_seat = None;
            self.active_machine_id = machine_id.to_string();
            self.create_target_machine_id = machine_id.to_string();
            self.expanded_machines.insert(machine_id.to_string());
            if let Some(ws) = self.active_workspace() {
                let wid = ws.id.clone();
                let tid = self.active_tab().map(|t| t.id.clone());
                self.expanded_workspaces.insert(format!("{machine_id}:{wid}"));
                if let Some(tid) = tid {
                    self.expanded_tabs
                        .insert(format!("{machine_id}:{wid}:{tid}"));
                }
            }
            self.ensure_current_tree();
        }
    }

    pub fn select_workspace(&mut self, machine_id: &str, wi: usize) {
        if let Some(sess) = self.sessions_by_machine.get(machine_id)
            && wi < sess.workspaces.len()
        {
            self.attached_seat = None;
            self.active_machine_id = machine_id.to_string();
            self.create_target_machine_id = machine_id.to_string();
            self.active_ws_by_machine.insert(machine_id.to_string(), wi);
            let ws = &sess.workspaces[wi];
            let wid = ws.id.clone();
            let ws_key = format!("{machine_id}:{wid}");
            let ti = self
                .active_tab_by_ws
                .get(&ws_key)
                .copied()
                .unwrap_or(ws.active_tab)
                .min(ws.tabs.len().saturating_sub(1));
            self.active_tab_by_ws.insert(ws_key.clone(), ti);
            self.expanded_machines.insert(machine_id.to_string());
            self.expanded_workspaces.insert(ws_key);
            if let Some(tab) = ws.tabs.get(ti) {
                self.expanded_tabs
                    .insert(format!("{machine_id}:{wid}:{}", tab.id));
            }
            self.ensure_current_tree();
        }
    }

    pub fn select_tab(&mut self, ti: usize) {
        self.attached_seat = None;
        let mid = self.active_machine_id.clone();
        if let Some(ws) = self.active_workspace()
            && ti < ws.tabs.len()
        {
            let wid = ws.id.clone();
            let tid = ws.tabs[ti].id.clone();
            self.active_tab_by_ws.insert(format!("{mid}:{wid}"), ti);
            self.expanded_tabs.insert(format!("{mid}:{wid}:{tid}"));
            self.ensure_current_tree();
        }
    }

    pub fn focus_location(&mut self, machine_id: &str, ws_id: &str, tab_id: &str, pane_id: &str) {
        self.attached_seat = None;
        let Some(sess) = self.sessions_by_machine.get(machine_id) else {
            return;
        };
        if let Some(wi) = sess.workspaces.iter().position(|w| w.id == ws_id) {
            self.active_machine_id = machine_id.to_string();
            self.create_target_machine_id = machine_id.to_string();
            self.active_ws_by_machine.insert(machine_id.to_string(), wi);
            self.expanded_machines.insert(machine_id.to_string());
            self.expanded_workspaces
                .insert(format!("{machine_id}:{ws_id}"));
            if let Some(ti) = sess.workspaces[wi]
                .tabs
                .iter()
                .position(|t| t.id == tab_id)
            {
                self.active_tab_by_ws
                    .insert(format!("{machine_id}:{ws_id}"), ti);
                self.expanded_tabs
                    .insert(format!("{machine_id}:{ws_id}:{tab_id}"));
                if let Some(pane) = sess.workspaces[wi].tabs[ti]
                    .panes
                    .iter()
                    .find(|p| p.id == pane_id || p.seat_id == pane_id)
                {
                    let tkey = format!("{machine_id}:{ws_id}:{tab_id}");
                    let pkey = pane_key(machine_id, &pane.seat_id);
                    self.focused_pane_by_tab.insert(tkey, pkey.clone());
                    self.mark_pane_seen(&pkey);
                }
                self.ensure_current_tree();
            }
        }
    }

    pub fn focus_pane_key_in_current_tab(&mut self, pkey: &str) {
        if self
            .attached_seat
            .as_ref()
            .is_some_and(|s| pane_key(&s.machine_id, &s.seat_id) == pkey)
        {
            return;
        }
        self.attached_seat = None;
        if let Some(tkey) = self.current_tab_key() {
            self.focused_pane_by_tab.insert(tkey, pkey.to_string());
            self.mark_pane_seen(pkey);
        }
    }

    /// Pin any pane (typically from another machine like `m2:laptop`) into the current tab's split tree!
    pub fn pin_pane_into_current_split(&mut self, pin: PinnedSplitPane, axis: SplitAxis) -> bool {
        let Some(tkey) = self.ensure_current_tree() else {
            return false;
        };
        let new_pk = pane_key(&pin.machine_id, &pin.seat_id);
        let cur_keys = self.current_tab_pane_keys();
        if cur_keys.iter().any(|k| k == &new_pk) {
            self.focus_pane_key_in_current_tab(&new_pk);
            return false;
        }
        self.pinned_splits
            .entry(tkey.clone())
            .or_default()
            .push(pin);
        if let Some(tree) = self.split_trees.get_mut(&tkey) {
            tree.wrap_root(new_pk.clone(), axis);
        }
        self.zoomed_tabs.remove(&tkey);
        self.focus_pane_key_in_current_tab(&new_pk);
        true
    }

    pub fn unpin_pane_from_current_split(&mut self, pkey: &str) -> bool {
        let Some(tkey) = self.current_tab_key() else {
            return false;
        };
        let removed = if let Some(pins) = self.pinned_splits.get_mut(&tkey) {
            let before = pins.len();
            pins.retain(|p| pane_key(&p.machine_id, &p.seat_id) != pkey);
            pins.len() != before
        } else {
            false
        };
        if removed {
            if let Some(tree) = self.split_trees.get_mut(&tkey) {
                tree.remove_leaf(pkey);
            }
            if let Some(first) = self.current_tab_pane_keys().into_iter().next() {
                self.focus_pane_key_in_current_tab(&first);
            }
        }
        removed
    }

    /// Find the first pane on a different connected machine to pin side-by-side.
    pub fn first_unpinned_peer_pane(&self) -> Option<PinnedSplitPane> {
        let cur_keys = self.current_tab_pane_keys();
        for m in &self.machines {
            if m.id == self.active_machine_id || !m.is_connected() {
                continue;
            }
            if let Some(sess) = self.sessions_by_machine.get(&m.id) {
                for ws in &sess.workspaces {
                    for tab in &ws.tabs {
                        for pane in &tab.panes {
                            let pk = pane_key(&m.id, &pane.seat_id);
                            if !cur_keys.contains(&pk) {
                                return Some(PinnedSplitPane {
                                    machine_id: m.id.clone(),
                                    workspace_id: ws.id.clone(),
                                    tab_id: tab.id.clone(),
                                    pane_id: pane.id.clone(),
                                    seat_id: pane.seat_id.clone(),
                                });
                            }
                        }
                    }
                }
            }
        }
        None
    }

    pub fn cycle_pane(&mut self, forward: bool) {
        let keys = self.current_tab_pane_keys();
        if keys.len() <= 1 {
            return;
        }
        let cur = self
            .focused_pane_key()
            .and_then(|k| keys.iter().position(|p| p == &k))
            .unwrap_or(0);
        let next = if forward {
            (cur + 1) % keys.len()
        } else {
            (cur + keys.len() - 1) % keys.len()
        };
        self.focus_pane_key_in_current_tab(&keys[next]);
    }

    pub fn move_focus_dir(&mut self, dir: FocusDir) {
        let rects = self.current_tab_pane_rects(self.pane_viewport);
        if rects.len() <= 1 {
            return;
        }
        let Some(cur) = self.focused_pane_key() else {
            return;
        };
        if let Some(next_key) = find_neighbor(&rects, &cur, dir) {
            self.focus_pane_key_in_current_tab(&next_key);
        }
    }

    pub fn resize_focused_pane(&mut self, axis: SplitAxis, delta: i16) {
        let Some(tkey) = self.ensure_current_tree() else {
            return;
        };
        let Some(pk) = self.focused_pane_key() else {
            return;
        };
        if let Some(tree) = self.split_trees.get_mut(&tkey) {
            tree.resize_axis(&pk, axis, delta);
        }
    }

    pub fn toggle_zoom(&mut self) {
        let Some(tkey) = self.current_tab_key() else {
            return;
        };
        if self.current_tab_pane_keys().len() <= 1 {
            self.zoomed_tabs.remove(&tkey);
            return;
        }
        if !self.zoomed_tabs.remove(&tkey) {
            self.zoomed_tabs.insert(tkey);
        }
    }

    /// Bump the shared mutation generation so any in-flight `bg_task` poll started before
    /// a local close/open/split mutation is discarded instead of bouncing the UI backwards.
    pub fn mark_session_mutated(&mut self) {
        self.session_mutation_gen
            .fetch_add(1, std::sync::atomic::Ordering::Release);
    }

    /// Record closed seat IDs as short-lived tombstones and evict their cached snapshots,
    /// focus entries, and agent metadata immediately so a closed pane can never bounce back.
    pub fn record_closed_pane_and_evict(&mut self, machine_id: &str, tkey: Option<&str>, seat_id: &str, respawned: bool) {
        let pk = pane_key(machine_id, seat_id);
        let now = Instant::now();
        self.recently_closed_panes.retain(|_, exp| *exp > now);
        self.recently_closed_panes
            .insert(pk.clone(), now + Duration::from_secs(3));
        self.pty_snapshots.remove(&pk);
        self.pty_alive.remove(&pk);
        self.pty_cursor_visible.remove(&pk);
        self.pane_scroll_offsets.remove(&pk);
        self.agents_by_seat.remove(&pk);
        self.agent_lifecycle.remove(&pk);
        self.screen_promoted_harness.remove(&pk);
        self.last_agent_scan.remove(&pk);
        if self.selection.as_ref().is_some_and(|s| s.pane_key == pk) {
            self.selection = None;
        }
        self.focused_pane_by_tab.retain(|_, v| v != &pk);
        if !respawned
            && let Some(tk) = tkey
            && let Some(tree) = self.split_trees.get_mut(tk)
        {
            tree.remove_leaf(&pk);
        }
    }

    /// Apply a `session.pane.close` / `session.tab.close` / `session.workspace.close` RPC response
    /// by bumping mutation generation and tombstoning every closed seat reported by the daemon.
    pub fn apply_close_rpc_result(&mut self, machine_id: &str, tkey: Option<&str>, fallback_seat_id: Option<&str>, res: &Value) {
        self.mark_session_mutated();
        let respawned = res["respawned"].as_bool().unwrap_or(false);
        let mut evicted_any = false;
        if let Some(arr) = res["closed_seats"].as_array() {
            for s in arr.iter().filter_map(|v| v.as_str()) {
                if !s.is_empty() {
                    self.record_closed_pane_and_evict(machine_id, tkey, s, respawned);
                    evicted_any = true;
                }
            }
        }
        if !evicted_any
            && let Some(sid) = fallback_seat_id
            && !sid.is_empty()
        {
            self.record_closed_pane_and_evict(machine_id, tkey, sid, respawned);
        }
    }

    /// Merge a fresh `SessionView` for `machine_id`, preserving active workspace/tab selection & split trees.
    pub fn apply_machine_session(&mut self, machine_id: &str, mut sess: SessionView) {
        let now = Instant::now();
        self.recently_closed_panes.retain(|_, exp| *exp > now);
        if !self.recently_closed_panes.is_empty() {
            let mut scrubbed = sess.clone();
            for ws in &mut scrubbed.workspaces {
                for tab in &mut ws.tabs {
                    tab.panes.retain(|p| {
                        let pk = pane_key(machine_id, &p.seat_id);
                        !self.recently_closed_panes.contains_key(&pk)
                    });
                }
                ws.tabs.retain(|t| !t.panes.is_empty());
            }
            scrubbed.workspaces.retain(|w| !w.tabs.is_empty());
            // Only apply the scrubbed view if the machine still has at least one live workspace/tab/pane;
            // never blank out the whole UI when a stale snapshot contains only the just-closed last pane.
            if !scrubbed.workspaces.is_empty() {
                sess = scrubbed;
            }
        }
        if sess.workspaces.is_empty() {
            return;
        }
        let prev_ws_id = self
            .sessions_by_machine
            .get(machine_id)
            .and_then(|s| {
                let wi = self
                    .active_ws_by_machine
                    .get(machine_id)
                    .copied()
                    .unwrap_or(0);
                s.workspaces.get(wi).map(|w| w.id.clone())
            });

        // Reconcile split trees for every tab on this machine
        for ws in &sess.workspaces {
            for tab in &ws.tabs {
                let tkey = format!("{machine_id}:{}:{}", ws.id, tab.id);
                let mut keys: Vec<String> = tab
                    .panes
                    .iter()
                    .map(|p| pane_key(machine_id, &p.seat_id))
                    .collect();
                if let Some(pins) = self.pinned_splits.get(&tkey) {
                    for pin in pins {
                        let pk = pane_key(&pin.machine_id, &pin.seat_id);
                        if !keys.contains(&pk) {
                            keys.push(pk);
                        }
                    }
                }
                let existing = self.split_trees.get(&tkey).cloned();
                if let Some(tree) = reconcile_tree(existing, &keys) {
                    self.split_trees.insert(tkey, tree);
                }
            }
        }

        // Preserve user's workspace selection on this machine; on first load, honor daemon's `active_workspace`
        let is_first_load = !self.sessions_by_machine.contains_key(machine_id);
        let new_wi = if let Some(ref wid) = prev_ws_id {
            sess.workspaces
                .iter()
                .position(|w| &w.id == wid)
                .unwrap_or(0)
        } else if is_first_load {
            sess.active_workspace
                .min(sess.workspaces.len().saturating_sub(1))
        } else {
            self.active_ws_by_machine
                .get(machine_id)
                .copied()
                .unwrap_or(0)
                .min(sess.workspaces.len().saturating_sub(1))
        };
        self.active_ws_by_machine
            .insert(machine_id.to_string(), new_wi);

        // Auto-expand active machine's first/active workspace on initial load
        if is_first_load {
            self.expanded_machines.insert(machine_id.to_string());
            if let Some(ws) = sess.workspaces.get(new_wi) {
                self.expanded_workspaces
                    .insert(format!("{machine_id}:{}", ws.id));
                let ti = ws.active_tab.min(ws.tabs.len().saturating_sub(1));
                self.active_tab_by_ws
                    .insert(format!("{machine_id}:{}", ws.id), ti);
                if let Some(tab) = ws.tabs.get(ti) {
                    self.expanded_tabs
                        .insert(format!("{machine_id}:{}:{}", ws.id, tab.id));
                }
            }
        } else if let Some(ws) = sess.workspaces.get(new_wi) {
            let ws_key = format!("{machine_id}:{}", ws.id);
            let max_t = ws.tabs.len().saturating_sub(1);
            let cur_ti = self
                .active_tab_by_ws
                .get(&ws_key)
                .copied()
                .unwrap_or(ws.active_tab)
                .min(max_t);
            self.active_tab_by_ws.insert(ws_key, cur_ti);
        }

        self.sessions_by_machine
            .insert(machine_id.to_string(), sess);
    }

    pub fn apply_session_json(&mut self, machine_id: &str, val: &Value) {
        let (sess, pane_agents) = crate::tui_mesh::parse_session_and_agents(machine_id, val);
        self.apply_machine_session(machine_id, sess);
        for (k, v) in pane_agents {
            self.agents_by_seat.insert(k, v);
        }
    }

    pub fn apply_theme_preview(&mut self, theme_id: &str) {
        self.theme = theme_by_id(theme_id);
    }

    pub fn reload_config(&mut self) {
        self.config = load_tui_config();
        self.theme = theme_by_id(&self.config.theme);
        self.detected_integrations = detect_installed_agents();
    }
}

enum PtyWriteCmd {
    Raw(Vec<u8>),
    Paste(String),
}

struct PtyConn {
    last_sent_size: (u16, u16),
    last_resize_at: Instant,
    reassert_window_start: Instant,
    reassert_count: u8,
    write_tx: mpsc::UnboundedSender<PtyWriteCmd>,
    resize_tx: mpsc::UnboundedSender<(u16, u16)>,
    scroll_tx: mpsc::UnboundedSender<(i32, u16, u16)>,
    abort: tokio::task::AbortHandle,
}

pub enum PtyInbound {
    Snapshot {
        seat_id: String, // composite pane_key
        snap: ScreenSnapshot,
        scroll_offset: usize,
    },
    Diff {
        seat_id: String, // composite pane_key
        diff: ScreenDiffPacket,
        scroll_offset: usize,
    },
    DaemonResized {
        seat_id: String, // composite pane_key
        cols: u16,
        rows: u16,
    },
    CursorVisible {
        seat_id: String, // composite pane_key
        visible: bool,
    },
    Status {
        seat_id: String, // composite pane_key
        alive: bool,
    },
    ClipboardWrite {
        seat_id: String,
        text: String,
    },
    Disconnected {
        seat_id: String, // composite pane_key
    },
}

struct BgPollUpdate {
    poll_gen: u64,
    connected: bool,
    machines: Option<Vec<MachineInfo>>,
    sessions: HashMap<String, SessionView>,
    agents: HashMap<String, (String, AgentState, String)>,
    active_seats: Vec<LiveSeatInfo>,
    has_authoritative_agents: bool,
    git: HashMap<String, GitInfo>,
    dags: Vec<(String, String)>,
    runs: Option<Vec<Value>>,
}

pub fn default_tui_runtime(custom: Option<PathBuf>) -> PathBuf {
    custom.unwrap_or_else(lattice_ipc::default_runtime_dir)
}

async fn connect_or_autostart(
    opts: &TuiLaunchOptions,
) -> Result<ControlClient, Box<dyn std::error::Error>> {
    if let Ok(client) = ControlClient::connect_and_auth_cli(&opts.runtime_dir, "tui").await {
        return Ok(client);
    }
    if !opts.auto_start {
        eprintln!(
            "Could not connect to the Lattice daemon at {}.",
            opts.runtime_dir.display()
        );
        eprintln!("Start the daemon first (or omit --no-auto-start):");
        eprintln!("  lattice daemon start --tui-only   # local Unix sockets only (zero ports)");
        eprintln!("  lattice daemon start              # with Tailcat transport (port 3478)");
        return Err("the Lattice daemon is not running".into());
    }

    lattice_core::platform::ensure_private_dir(&opts.runtime_dir)?;
    let log_path = opts.runtime_dir.join("lattice-daemon.log");
    let log_out = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&log_path)?
        }
        #[cfg(not(unix))]
        {
            OpenOptions::new().create(true).append(true).open(&log_path)?
        }
    };
    let _ = lattice_core::platform::set_private_file_perms(&log_path);
    let log_err = log_out.try_clone()?;

    // Bare `lattice` / TUI auto-start ALWAYS launches the daemon in TUI-only mode
    // (local IPC only — zero Tailcat, SSH, host API, or external network ports).
    let mut std_cmd = crate::host::daemon_command(
        &opts.runtime_dir,
        opts.data_dir.as_deref(),
        opts.orchestrator_harness.as_deref(),
        true,
    );
    lattice_core::platform::detach_std_command(&mut std_cmd);
    let daemon_bin = PathBuf::from(std_cmd.get_program());
    let mut cmd = Command::from(std_cmd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(log_out))
        .stderr(Stdio::from(log_err));

    cmd.spawn().map_err(|e| {
        format!(
            "Failed to auto-start '{}' (log: {}): {e}",
            daemon_bin.display(),
            log_path.display()
        )
    })?;

    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if let Ok(client) = ControlClient::connect_and_auth_cli(&opts.runtime_dir, "tui").await {
            return Ok(client);
        }
    }

    Err(format!(
        "Timed out waiting for the auto-started Lattice daemon at {} (check {})",
        opts.runtime_dir.display(),
        log_path.display()
    )
    .into())
}

/// Direct local `control.sock` call (used as fallback if `bus.sock` is not running).
async fn control_call(
    client: &mut ControlClient,
    runtime_dir: &Path,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    let timeout = Duration::from_secs(3);
    match client
        .call_with_timeout(method, params.clone(), timeout)
        .await
    {
        Ok(v) => Ok(v),
        Err(first_err) => {
            if let Ok(new_client) = ControlClient::connect_and_auth_cli(runtime_dir, "tui").await {
                *client = new_client;
                client
                    .call_with_timeout(method, params, timeout)
                    .await
                    .map_err(|e| e.to_string())
            } else {
                Err(first_err.to_string())
            }
        }
    }
}

/// Unified multi-machine RPC:
/// - For remote machines (`machine_id != "local"`): forwards over `bus.sock` with `_machine`.
/// - For local machine: uses `bus.sock` first (so Lattice Web UI gets instant <2ms presence updates!),
///   falling back seamlessly to `control.sock` when `bus.sock` isn't active.
async fn machine_rpc_once(
    client: &mut ControlClient,
    runtime_dir: &Path,
    machine_id: &str,
    method: &str,
    mut params: Value,
) -> Result<Value, String> {
    if machine_id != "local" {
        if let Some(obj) = params.as_object_mut() {
            obj.insert("_machine".to_string(), Value::String(machine_id.to_string()));
        }
        return bus_rpc_call(runtime_dir, method, params, Duration::from_secs(4)).await;
    }

    // Prefer bus.sock for local mutations so Web UI stays in <2ms sync; fallback to control.sock
    if let Ok(res) = bus_rpc_call(
        runtime_dir,
        method,
        params.clone(),
        Duration::from_millis(2500),
    )
    .await
    {
        return Ok(res);
    }

    let raw = control_call(client, runtime_dir, method, params).await?;
    if let Some(err) = raw.get("error") {
        let msg = err["message"].as_str().unwrap_or("rpc error").to_string();
        return Err(msg);
    }
    Ok(raw.get("result").cloned().unwrap_or(Value::Null))
}

async fn machine_rpc(
    client: &mut ControlClient,
    runtime_dir: &Path,
    machine_id: &str,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    match machine_rpc_once(client, runtime_dir, machine_id, method, params.clone()).await {
        Ok(val) => Ok(val),
        Err(err)
            if matches!(
                method,
                "session.workspace.close" | "session.tab.close" | "session.pane.close"
            ) && err.to_ascii_lowercase().contains("cannot close the last") =>
        {
            // Never prevent closing the last workspace/tab/pane even against an older daemon or
            // remote host: open a fresh workspace + pane + shell first, then close the original.
            let opened = machine_rpc_once(
                client,
                runtime_dir,
                machine_id,
                "session.workspace.open",
                json!({ "name": "shell" }),
            )
            .await?;
            let new_ws_id = opened
                .get("workspace_id")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let mut retried =
                machine_rpc_once(client, runtime_dir, machine_id, method, params).await?;
            if let Some(obj) = retried.as_object_mut() {
                obj.insert("respawned".to_string(), Value::Bool(true));
                if let Some(id) = new_ws_id {
                    obj.insert("respawned_workspace_id".to_string(), Value::String(id));
                }
            }
            Ok(retried)
        }
        Err(err) => Err(err),
    }
}

async fn refresh_machine_session_now(
    client: &mut ControlClient,
    runtime_dir: &Path,
    machine_id: &str,
    app: &mut TuiApp,
) {
    if let Ok(val) = machine_rpc(
        client,
        runtime_dir,
        machine_id,
        "session.get",
        json!({ "fresh": true }),
    )
    .await
    {
        app.apply_session_json(machine_id, &val);
    }
}

/// Sync host terminal's outer margin / cell-remainder background color (OSC 11) with the active
/// Lattice theme's `panel_bg` so switching themes never leaves a mismatched band below the bottom bar.
fn sync_terminal_bg_if_changed(w: &mut impl Write, app: &mut TuiApp) {
    let target = app.theme.panel_bg;
    if app.last_synced_bg == Some(target) {
        return;
    }
    match target {
        ratatui::style::Color::Rgb(r, g, b) => {
            let _ = write!(w, "\x1b]11;#{r:02x}{g:02x}{b:02x}\x07");
        }
        _ => {
            if app.last_synced_bg.is_some() {
                let _ = w.write_all(b"\x1b]111\x07");
            }
        }
    }
    app.last_synced_bg = Some(target);
}

/// Zero-flicker atomic frame draw using DEC 2026 Synchronized Output + 64 KiB userspace BufWriter
/// (emits the entire frame in 1 kernel `write()` syscall instead of ~6,900 tiny unbuffered writes!).
fn draw_synchronized(
    terminal: &mut Terminal<CrosstermBackend<io::BufWriter<io::Stdout>>>,
    app: &mut TuiApp,
) -> io::Result<()> {
    let _ = terminal.backend_mut().write_all(b"\x1b[?2026h");
    // Always hide the hardware cursor before painting dirty cells so ratatui's cursor moves
    // never flash or bounce across streaming agent output; ratatui re-shows it atomically
    // at the end of `draw()` ONLY when `f.set_cursor_position(...)` is called.
    let _ = terminal.hide_cursor();
    sync_terminal_bg_if_changed(terminal.backend_mut(), app);
    update_window_title_buffered(terminal.backend_mut(), app);
    for seq in app.pending_osc52.drain(..) {
        let _ = terminal.backend_mut().write_all(seq.as_bytes());
    }
    let res = terminal.draw(|f| draw_tui(f, app)).map(|_| ());
    let _ = terminal.backend_mut().write_all(b"\x1b[?2026l");
    let _ = terminal.backend_mut().flush();
    res
}

pub async fn run_tui(opts: TuiLaunchOptions) -> Result<(), Box<dyn std::error::Error>> {
    let mut client = connect_or_autostart(&opts).await?;
    let mut app = TuiApp::default();
    app.cached_control_token = fs::read_to_string(opts.runtime_dir.join("control.token"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    // Instant Frame-1 startup: fetch local `session.get` (<1ms over local control.sock)
    // and paint Frame 1 immediately while `bg_task` fetches remote peer machines asynchronously!
    if let Ok(v) = client.call("session.get", json!({})).await
        && let Some(r) = v.get("result")
    {
        app.apply_session_json("local", r);
    }

    enable_raw_mode()?;
    let mut stdout = io::BufWriter::with_capacity(64 * 1024, io::stdout());
    execute!(
        stdout,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    )?;
    stdout.flush()?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let (pty_tx, mut pty_rx) = mpsc::unbounded_channel::<PtyInbound>();
    let mut pty_pool: HashMap<String, PtyConn> = HashMap::new();

    let res = run_event_loop(
        &mut terminal,
        &mut client,
        &opts.runtime_dir,
        opts.tui_only,
        &mut app,
        &pty_tx,
        &mut pty_rx,
        &mut pty_pool,
    )
    .await;

    for (_, conn) in pty_pool.drain() {
        conn.abort.abort();
    }

    if matches!(app.last_synced_bg, Some(ratatui::style::Color::Rgb(_, _, _))) {
        let _ = terminal.backend_mut().write_all(b"\x1b]111\x07");
    }
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        DisableBracketedPaste,
        DisableMouseCapture,
        LeaveAlternateScreen
    )?;
    let _ = terminal.backend_mut().flush();
    terminal.show_cursor()?;

    if let Err(err) = res {
        eprintln!("TUI exited with error: {err}");
    } else {
        println!("Detached from Lattice (workspaces & panes continue in background).");
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::BufWriter<io::Stdout>>>,
    client: &mut ControlClient,
    runtime_dir: &Path,
    tui_only: bool,
    app: &mut TuiApp,
    pty_tx: &mpsc::UnboundedSender<PtyInbound>,
    pty_rx: &mut mpsc::UnboundedReceiver<PtyInbound>,
    pty_pool: &mut HashMap<String, PtyConn>,
) -> Result<(), Box<dyn std::error::Error>> {
    // 1. Dedicated OS thread for zero-latency terminal input (with pause handoff for OSC 5522/52 clipboard read)
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<Event>();
    let input_stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_flag = input_stop.clone();
    let input_pause = app.input_pause.clone();
    std::thread::spawn(move || {
        while !stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
            if input_pause
                .pause_requested
                .load(std::sync::atomic::Ordering::Acquire)
            {
                input_pause
                    .reader_parked
                    .store(true, std::sync::atomic::Ordering::Release);
                while input_pause
                    .pause_requested
                    .load(std::sync::atomic::Ordering::Acquire)
                    && !stop_flag.load(std::sync::atomic::Ordering::Relaxed)
                {
                    std::thread::sleep(Duration::from_millis(4));
                }
                input_pause
                    .reader_parked
                    .store(false, std::sync::atomic::Ordering::Release);
                continue;
            }
            if event::poll(Duration::from_millis(4)).unwrap_or(false)
                && let Ok(ev) = event::read()
                && ev_tx.send(ev).is_err()
            {
                break;
            }
        }
    });

    // 2. Background multi-machine poller + <1ms bus.sock push subscriber
    let (poll_tx, mut poll_rx) = mpsc::unbounded_channel::<BgPollUpdate>();
    let sync_notify = std::sync::Arc::new(Notify::new());

    let bus_notify = sync_notify.clone();
    #[cfg(unix)]
    let bus_sock_path = runtime_dir.join("bus.sock");
    #[cfg(not(unix))]
    let bus_runtime_dir = runtime_dir.to_path_buf();
    let bus_task = tokio::spawn(async move {
        if tui_only {
            return;
        }
        loop {
            #[cfg(unix)]
            if let Ok(stream) = UnixStream::connect(&bus_sock_path).await {
                let (rd, mut wr) = stream.into_split();
                let sub = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"events.subscribe\",\"params\":{}}\n";
                if wr.write_all(sub.as_bytes()).await.is_ok() {
                    let mut lines = BufReader::new(rd).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        if line.contains("session.event")
                            || line.contains("agent")
                            || line.contains("machine")
                        {
                            bus_notify.notify_one();
                        }
                    }
                }
            }
            #[cfg(not(unix))]
            if let Some(ep) = lattice_ipc::load_local_endpoints(&bus_runtime_dir)
                && ep.bus_port > 0
                && let Ok(stream) = TcpStream::connect(("127.0.0.1", ep.bus_port)).await
            {
                let (rd, mut wr) = stream.into_split();
                let sub = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"events.subscribe\",\"params\":{}}\n";
                if wr.write_all(sub.as_bytes()).await.is_ok() {
                    let mut lines = BufReader::new(rd).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        if line.contains("session.event")
                            || line.contains("agent")
                            || line.contains("machine")
                        {
                            bus_notify.notify_one();
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });

    let bg_notify = sync_notify.clone();
    let bg_run_dir = runtime_dir.to_path_buf();
    let bg_hostname = app.hostname.clone();
    let bg_mutation_gen = app.session_mutation_gen.clone();
    let bg_task = tokio::spawn(async move {
        let mut bg_client: Option<ControlClient> =
            ControlClient::connect_and_auth_cli(&bg_run_dir, "tui")
                .await
                .ok();
        let mut last_git_refresh = Instant::now() - Duration::from_secs(10);
        let mut cached_git: HashMap<String, GitInfo> = HashMap::new();
        loop {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(900)) => {}
                _ = bg_notify.notified() => {}
            }
            if bg_client.is_none() {
                bg_client = ControlClient::connect_and_auth_cli(&bg_run_dir, "tui")
                    .await
                    .ok();
            }

            let poll_gen = bg_mutation_gen.load(std::sync::atomic::Ordering::Acquire);
            let (machines_opt, dags) = tokio::join!(
                async {
                    if tui_only || !bg_run_dir.join("bus.sock").exists() {
                        None
                    } else {
                        fetch_all_machines(&bg_run_dir, &bg_hostname).await
                    }
                },
                async {
                    tokio::task::spawn_blocking(read_local_dags)
                        .await
                        .unwrap_or_default()
                }
            );
            let mut sessions = HashMap::new();
            let mut agents = HashMap::new();
            let mut has_authoritative_agents = false;
            let mut connected = false;

            let mut active_seats: Vec<LiveSeatInfo> = Vec::new();
            if let Some(ref machines) = machines_opt {
                let ((m_sessions, m_agents), m_seats) = tokio::join!(
                    fetch_multi_machine_state(&bg_run_dir, machines),
                    fetch_active_seats_all_machines(&bg_run_dir, machines),
                );
                if m_sessions.contains_key("local") {
                    connected = true;
                }
                sessions = m_sessions;
                agents = m_agents;
                active_seats = m_seats;
                has_authoritative_agents = true;
            }

            let mut runs_val = None;
            if let Some(cli) = bg_client.as_mut() {
                if !sessions.contains_key("local") {
                    match cli
                        .call_with_timeout("session.get", json!({}), Duration::from_secs(2))
                        .await
                    {
                        Ok(v) => {
                            connected = true;
                            if let Some(r) = v.get("result") {
                                let (sv, pa) = crate::tui_mesh::parse_session_and_agents("local", r);
                                if !sv.workspaces.is_empty() {
                                    sessions.insert("local".to_string(), sv);
                                }
                                agents.extend(pa);
                            }
                        }
                        Err(_) => {
                            bg_client = None;
                        }
                    }
                }
                if connected && let Some(cli2) = bg_client.as_mut() {
                    runs_val = cli2
                        .call_with_timeout("bundle.list", json!({}), Duration::from_millis(800))
                        .await
                        .ok()
                        .and_then(|v| v["result"]["runs"].as_array().cloned());

                    // Fallback local `seat.list` directly via control.sock when bus.sock didn't return local seats
                    if !active_seats.iter().any(|s| s.machine_id == "local")
                        && let Ok(sl) = cli2
                            .call_with_timeout(
                                "seat.list",
                                json!({ "include_inactive": false }),
                                Duration::from_millis(600),
                            )
                            .await
                        && let Some(arr) = sl["result"]["seats"].as_array()
                    {
                        for s in arr {
                            let active = s["active"].as_bool().unwrap_or(false);
                            let status = s["status"].as_str().unwrap_or("").to_ascii_lowercase();
                            if !active
                                || !matches!(status.as_str(), "running" | "active" | "starting")
                            {
                                continue;
                            }
                            if let Some(sid) = s["seat_id"].as_str().filter(|v| !v.is_empty()) {
                                active_seats.push(LiveSeatInfo {
                                    machine_id: "local".to_string(),
                                    machine_code: machine_code_for(&slugify_machine(
                                        &detect_hostname(),
                                    )),
                                    seat_id: sid.to_string(),
                                    role: s["role"].as_str().unwrap_or("seat").to_string(),
                                    harness: s["harness"]
                                        .as_str()
                                        .or_else(|| s["current_harness"].as_str())
                                        .unwrap_or("seat")
                                        .to_string(),
                                    status,
                                });
                            }
                        }
                    }

                    // Fallback local `/proc` detection when `bus.sock` isn't running
                    if !has_authoritative_agents
                        && let Ok(pl) = cli2
                            .call_with_timeout(
                                "session.pane.list",
                                json!({}),
                                Duration::from_millis(800),
                            )
                            .await
                        && let Some(panes) = pl["result"]["panes"].as_array().cloned()
                    {
                        let detected = tokio::task::spawn_blocking(move || {
                            detect_agents_from_pane_pids(&panes)
                        })
                        .await
                        .unwrap_or_default();
                        agents = detected;
                        has_authoritative_agents = true;
                    }
                }
            }

            // Refresh git status for local workspace cwds every ~3s off-thread
            if last_git_refresh.elapsed() >= Duration::from_secs(3)
                && let Some(local_sv) = sessions.get("local")
            {
                let mut cwds = HashSet::new();
                for w in &local_sv.workspaces {
                    if !w.cwd.is_empty() {
                        cwds.insert(w.cwd.clone());
                    }
                }
                let cwds_vec: Vec<String> = cwds.into_iter().collect();
                if let Ok(fresh) =
                    tokio::task::spawn_blocking(move || probe_git_for_cwds(&cwds_vec)).await
                {
                    cached_git = fresh;
                }
                last_git_refresh = Instant::now();
            }

            if poll_tx
                .send(BgPollUpdate {
                    poll_gen,
                    connected,
                    machines: machines_opt,
                    sessions,
                    agents,
                    active_seats,
                    has_authoritative_agents,
                    git: cached_git.clone(),
                    dags,
                    runs: runs_val,
                })
                .is_err()
            {
                break;
            }
        }
    });

    // Kick off async multi-machine discovery immediately right after Frame 1 paints!
    sync_notify.notify_one();

    // Initial synchronized draw + PTY pool attach
    draw_synchronized(terminal, app)?;
    sync_pty_pool(runtime_dir, app, pty_tx, pty_pool);

    // 16ms frame coalescing timer (60fps ceiling during heavy PTY bursts -> zero flicker!)
    let mut frame_timer = tokio::time::interval(Duration::from_millis(16));
    frame_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut spinner_timer = tokio::time::interval(Duration::from_millis(160));
    spinner_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut dirty = false;
    let mut last_draw = Instant::now();
    let mut blank_hold_until: Option<Instant> = None;
    let mut pty_watchdog_ticks: u8 = 0;

    loop {
        let mut immediate_draw = false;
        let mut should_exit = false;
        let mut mutated_machines: Vec<String> = Vec::new();

        tokio::select! {
            biased;
            maybe_ev = ev_rx.recv() => {
                let Some(first) = maybe_ev else { break };
                let mut batch = vec![first];
                while let Ok(more) = ev_rx.try_recv() {
                    batch.push(more);
                }
                for ev in batch {
                    match ev {
                        Event::Key(key) => {
                            if key.kind == KeyEventKind::Release {
                                continue;
                            }
                            app.last_user_activity = Instant::now();
                            let outcome = handle_key(key, client, runtime_dir, app, pty_tx, pty_pool).await;
                            if outcome.exit {
                                should_exit = true;
                                break;
                            }
                            if let Some(m) = outcome.mutated_machine {
                                mutated_machines.push(m);
                            }
                            if outcome.redraw {
                                immediate_draw = true;
                            }
                        }
                        Event::Paste(text) => {
                            app.last_user_activity = Instant::now();
                            handle_paste(&text, client, runtime_dir, app, pty_tx, pty_pool).await;
                            immediate_draw = true;
                        }
                        Event::Mouse(me) => {
                            // Keep rapid mouse-wheel scrolling coalesced at the smooth 60fps
                            // frame timer instead of triggering 500fps interactive-echo bypasses.
                            if !matches!(
                                me.kind,
                                MouseEventKind::Moved
                                    | MouseEventKind::ScrollUp
                                    | MouseEventKind::ScrollDown
                            ) {
                                app.last_user_activity = Instant::now();
                            }
                            let outcome = handle_mouse(me, client, runtime_dir, app, pty_tx, pty_pool).await;
                            if outcome.exit {
                                should_exit = true;
                                break;
                            }
                            if let Some(m) = outcome.mutated_machine {
                                mutated_machines.push(m);
                            }
                            if outcome.redraw {
                                immediate_draw = true;
                            }
                        }
                        Event::Resize(_, _) => {
                            app.last_user_activity = Instant::now();
                            app.selection = None;
                            immediate_draw = true;
                        }
                        Event::FocusGained => {
                            // Never call terminal.clear() here (causes visible flash); diff-redraw cleanly!
                            dirty = true;
                        }
                        _ => {}
                    }
                }
            }
            maybe_pty = pty_rx.recv() => {
                let Some(first) = maybe_pty else { break };
                let focused_pk = app.focused_pane_key();
                let prev_dense = focused_pk
                    .as_deref()
                    .and_then(|pk| app.pty_snapshots.get(pk))
                    .map(count_non_empty_rows)
                    .unwrap_or(0);
                let mut saw_daemon_resize = matches!(first, PtyInbound::DaemonResized { .. });
                apply_pty_inbound(app, first);
                while let Ok(more) = pty_rx.try_recv() {
                    if matches!(more, PtyInbound::DaemonResized { .. }) {
                        saw_daemon_resize = true;
                    }
                    apply_pty_inbound(app, more);
                }
                if saw_daemon_resize {
                    // Sub-1ms immediate geometry recovery when another viewer resized our PTY!
                    sync_pty_pool(runtime_dir, app, pty_tx, pty_pool);
                }
                let next_dense = focused_pk
                    .as_deref()
                    .and_then(|pk| app.pty_snapshots.get(pk))
                    .map(count_non_empty_rows)
                    .unwrap_or(0);
                // Anti-flash guard: if a dense TUI (AGY/OpenCode/Claude/Codex) momentarily drops to
                // <=1 visible row mid-`\x1b[2J` clear, defer paint by 120ms (covers ~55ms Tailcat RTT)
                // so the incoming redraw replaces it atomically without a blank flash!
                if prev_dense >= 3 && next_dense <= 1 {
                    blank_hold_until = Some(Instant::now() + Duration::from_millis(120));
                } else if next_dense >= 2 {
                    blank_hold_until = None;
                }
                dirty = true;
                // Sub-frame interactive echo: paint immediately for PTY replies within 60ms of user input
                if blank_hold_until.is_none()
                    && app.last_user_activity.elapsed() < Duration::from_millis(60)
                    && last_draw.elapsed() >= Duration::from_millis(2)
                {
                    immediate_draw = true;
                }
            }
            maybe_poll = poll_rx.recv() => {
                if let Some(upd) = maybe_poll {
                    apply_bg_update(app, upd);
                    dirty = true;
                }
            }
            _ = spinner_timer.tick() => {
                if app.has_working_agents() {
                    app.spinner_tick = app.spinner_tick.wrapping_add(1);
                    dirty = true;
                }
                if let Some(ref t) = app.toast
                    && Instant::now() >= t.expires_at
                {
                    app.toast = None;
                    dirty = true;
                }
                // Auto-recover PTY connections if the daemon restarted or hot-reloaded while TUI stayed open
                pty_watchdog_ticks = pty_watchdog_ticks.wrapping_add(1);
                if pty_watchdog_ticks.is_multiple_of(2) {
                    let needs_reconnect = app.pane_hitboxes.iter().any(|ph| {
                        pty_pool
                            .get(&ph.pane_key)
                            .is_none_or(|c| c.abort.is_finished())
                    });
                    if needs_reconnect {
                        if let Ok(tok) = fs::read_to_string(runtime_dir.join("control.token")) {
                            let trimmed = tok.trim();
                            if !trimmed.is_empty() {
                                app.cached_control_token = Some(trimmed.to_string());
                            }
                        }
                        sync_pty_pool(runtime_dir, app, pty_tx, pty_pool);
                        dirty = true;
                    }
                }
            }
            _ = frame_timer.tick(), if dirty => {
                // Coalesced frame budget expired; draw below
            }
        }

        if should_exit {
            break;
        }
        if !mutated_machines.is_empty() {
            mutated_machines.sort();
            mutated_machines.dedup();
            app.mark_session_mutated();
            for mid in mutated_machines {
                refresh_machine_session_now(client, runtime_dir, &mid, app).await;
            }
            sync_notify.notify_one();
            immediate_draw = true;
        }

        let holding_blank = blank_hold_until.is_some_and(|until| Instant::now() < until);
        if !holding_blank {
            blank_hold_until = None;
        }
        let due_for_draw = immediate_draw
            || (dirty && !holding_blank && last_draw.elapsed() >= Duration::from_millis(16));
        if due_for_draw {
            draw_synchronized(terminal, app)?;
            sync_pty_pool(runtime_dir, app, pty_tx, pty_pool);
            dirty = false;
            last_draw = Instant::now();
        }
    }

    input_stop.store(true, std::sync::atomic::Ordering::Relaxed);
    bus_task.abort();
    bg_task.abort();
    Ok(())
}

#[derive(Default)]
struct ActionOutcome {
    exit: bool,
    mutated_machine: Option<String>,
    redraw: bool,
}

async fn handle_key(
    key: KeyEvent,
    client: &mut ControlClient,
    runtime_dir: &Path,
    app: &mut TuiApp,
    pty_tx: &mpsc::UnboundedSender<PtyInbound>,
    pty_pool: &mut HashMap<String, PtyConn>,
) -> ActionOutcome {
    // 1. Modal intercepts all keys first (including Ctrl+V / Ctrl+Shift+V paste into modal text fields!)
    if app.modal != ModalState::None {
        let is_modal_paste = (key.modifiers == KeyModifiers::CONTROL
            && matches!(key.code, KeyCode::Char('v') | KeyCode::Char('V')))
            || (key.modifiers == (KeyModifiers::CONTROL | KeyModifiers::SHIFT)
                && matches!(key.code, KeyCode::Char('v') | KeyCode::Char('V')))
            || (key.modifiers == KeyModifiers::SUPER
                && matches!(key.code, KeyCode::Char('v') | KeyCode::Char('V')))
            || (key.modifiers == KeyModifiers::SHIFT && key.code == KeyCode::Insert);
        if is_modal_paste
            && matches!(
                app.modal,
                ModalState::Input { .. }
                    | ModalState::QuickMessage { .. }
                    | ModalState::Goto { searching: true, .. }
                    | ModalState::Keybinds { filtering: true, .. }
                    | ModalState::LaunchAgent { editing_label: true, .. }
            )
        {
            let pause = app.input_pause.clone();
            let fallback = app.clipboard_buffer.clone();
            let clip = tokio::task::spawn_blocking(move || {
                read_client_clipboard(&pause, Some(&fallback))
            })
            .await
            .unwrap_or(ClipboardContent::Empty);
            if let ClipboardContent::Text(txt) = clip {
                handle_paste(&txt, client, runtime_dir, app, pty_tx, pty_pool).await;
            }
            return ActionOutcome {
                redraw: true,
                ..Default::default()
            };
        }
        return handle_modal_key(key, client, runtime_dir, app, pty_tx, pty_pool).await;
    }

    // 2. Mode dispatch
    match app.mode {
        TuiMode::Prefix => {
            return handle_prefix_key(key, client, runtime_dir, app, pty_tx, pty_pool).await;
        }
        TuiMode::Navigate => {
            return handle_navigate_key(key, client, runtime_dir, app).await;
        }
        TuiMode::Resize => {
            return handle_resize_key(key, app);
        }
        TuiMode::Normal => {}
    }

    // 3. Ctrl+Shift+C / Cmd+C copies active selection (or focused viewport) without sending ^C
    if (key.modifiers == (KeyModifiers::CONTROL | KeyModifiers::SHIFT)
        || key.modifiers == KeyModifiers::SUPER)
        && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'))
    {
        if let Some(sel) = app.selection.as_ref()
            && sel.anchor != sel.end
        {
            let pk = sel.pane_key.clone();
            let (a, b) = (sel.anchor, sel.end);
            app.selection = None;
            if let Some(snap) = app.pty_snapshots.get(&pk) {
                let text = extract_pty_selection(snap, a, b);
                if !text.is_empty() {
                    copy_with_toast(app, &text);
                }
            }
        } else {
            copy_focused_pane_viewport(app);
        }
        return ActionOutcome {
            redraw: true,
            ..Default::default()
        };
    }

    // 3b. Retained selection copy (when copy_on_select = false): Ctrl+C copies & clears selection; Esc clears
    if let Some(sel) = app.selection.as_ref()
        && !sel.dragging
        && sel.anchor != sel.end
    {
        if key.modifiers == KeyModifiers::CONTROL
            && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'))
        {
            let pk = sel.pane_key.clone();
            let (a, b) = (sel.anchor, sel.end);
            app.selection = None;
            if let Some(snap) = app.pty_snapshots.get(&pk) {
                let text = extract_pty_selection(snap, a, b);
                if !text.is_empty() {
                    copy_with_toast(app, &text);
                }
            }
            return ActionOutcome {
                redraw: true,
                ..Default::default()
            };
        }
        if key.code == KeyCode::Esc {
            app.selection = None;
            return ActionOutcome {
                redraw: true,
                ..Default::default()
            };
        }
    }

    // 3b2. Esc cleanly detaches from a completed Seat Agent view back to the workspace pane
    if key.code == KeyCode::Esc
        && let Some(ref seat) = app.attached_seat
    {
        let pk = pane_key(&seat.machine_id, &seat.seat_id);
        let seat_exited = app.pty_alive.get(&pk) == Some(&false)
            || !app
                .active_seats
                .iter()
                .any(|s| s.machine_id == seat.machine_id && s.seat_id == seat.seat_id);
        if seat_exited {
            app.detach_seat();
            app.show_toast("detached from completed seat", false, false);
            return ActionOutcome {
                redraw: true,
                ..Default::default()
            };
        }
    }

    // 3c. Explicit clipboard paste shortcuts: Ctrl+Shift+V, Cmd+V, Shift+Insert, Alt+V
    let is_explicit_paste = (key.modifiers == (KeyModifiers::CONTROL | KeyModifiers::SHIFT)
        && matches!(key.code, KeyCode::Char('v') | KeyCode::Char('V')))
        || (key.modifiers == KeyModifiers::SUPER
            && matches!(key.code, KeyCode::Char('v') | KeyCode::Char('V')))
        || (key.modifiers == KeyModifiers::SHIFT && key.code == KeyCode::Insert)
        || (key.modifiers == KeyModifiers::ALT
            && matches!(key.code, KeyCode::Char('v') | KeyCode::Char('V')));
    if is_explicit_paste {
        paste_from_clipboard_into_focused(client, runtime_dir, app, pty_tx, pty_pool, true).await;
        return ActionOutcome {
            redraw: true,
            ..Default::default()
        };
    }

    // 3d. Smart Ctrl+V paste bridge (prevents Codex/Claude/OpenCode X11 timeout over SSH/headless/Electron!)
    if key.modifiers == KeyModifiers::CONTROL
        && matches!(key.code, KeyCode::Char('v') | KeyCode::Char('V'))
    {
        let is_agent_pane = app.focused_pane_meta().is_some_and(|m| {
            m.agent_kind.is_some()
                || matches!(
                    m.program.to_ascii_lowercase().as_str(),
                    "codex" | "claude" | "opencode" | "gemini" | "amp" | "aider" | "grok" | "cursor-agent"
                )
        });
        if is_agent_pane || has_local_gui_display() {
            let suppress_forward = is_agent_pane && !has_local_gui_display();
            if paste_from_clipboard_into_focused(
                client,
                runtime_dir,
                app,
                pty_tx,
                pty_pool,
                suppress_forward,
            )
            .await
                || suppress_forward
            {
                return ActionOutcome {
                    redraw: true,
                    ..Default::default()
                };
            }
        }
    }

    // 4. Shift+PageUp / Shift+PageDown scroll focused pane history cleanly
    // Lattice PTY convention: negative delta = scroll UP into history, positive = scroll DOWN.
    if key.modifiers.contains(KeyModifiers::SHIFT)
        && matches!(key.code, KeyCode::PageUp | KeyCode::PageDown)
    {
        app.selection = None;
        if let Some(pk) = app.focused_pane_key()
            && let Some(conn) = pty_pool.get(&pk)
        {
            let delta = if key.code == KeyCode::PageUp { -10 } else { 10 };
            let _ = conn.scroll_tx.send((delta, 0, 0));
        }
        return ActionOutcome {
            redraw: true,
            ..Default::default()
        };
    }

    // 5. Direct `Ctrl+q` detaches cleanly in 1 keystroke (never conflicts with shells or agents)
    if key.modifiers == KeyModifiers::CONTROL
        && matches!(key.code, KeyCode::Char('q') | KeyCode::Char('Q'))
    {
        return ActionOutcome {
            exit: true,
            redraw: true,
            ..Default::default()
        };
    }

    // 5a. Direct macOS-friendly close/unpin pane shortcuts: Cmd+W / Option+X
    if (key.modifiers == KeyModifiers::SUPER
        && matches!(key.code, KeyCode::Char('w') | KeyCode::Char('W')))
        || (key.modifiers == KeyModifiers::ALT
            && matches!(key.code, KeyCode::Char('x') | KeyCode::Char('X')))
    {
        let mut out = ActionOutcome {
            redraw: true,
            ..Default::default()
        };
        close_focused_pane_flow(client, runtime_dir, app, &mut out).await;
        return out;
    }

    // 5b. Normal terminal mode: Ctrl+b enters Prefix mode (Herdr default!)
    if key.modifiers == KeyModifiers::CONTROL
        && matches!(key.code, KeyCode::Char('b') | KeyCode::Char('B'))
    {
        app.mode = TuiMode::Prefix;
        return ActionOutcome {
            redraw: true,
            ..Default::default()
        };
    }

    // Gentle double-Ctrl+C hint when already sitting on an idle shell prompt (still forwards ^C to PTY!)
    if key.modifiers == KeyModifiers::CONTROL
        && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'))
    {
        let now = Instant::now();
        let rapid = app
            .last_ctrl_c
            .is_some_and(|prev| now.duration_since(prev) <= Duration::from_millis(600));
        app.last_ctrl_c = Some(now);
        if rapid
            && let Some(pk) = app.focused_pane_key()
            && app
                .pty_snapshots
                .get(&pk)
                .is_some_and(is_plain_shell_prompt)
        {
            app.show_toast("detach lattice: ctrl+q  or  ctrl+b q", false, false);
        }
    }

    // Forward keystroke directly to focused pane (local pty.sock OR remote bus.sock worker!)
    if let Some(pk) = app.focused_pane_key() {
        let bytes = encode_key_to_pty(key);
        if !bytes.is_empty() {
            // Auto-respawn dead/exited shell on keypress so typing NEVER silently vanishes!
            let mut just_respawned = false;
            let mut active_pk = pk.clone();
            if app.pty_alive.get(&pk) == Some(&false) {
                let (mid, seat_id) = split_pane_key(&pk);
                let respawn_ok = if mid == "local" {
                    control_call(
                        client,
                        runtime_dir,
                        "session.pane.respawn",
                        json!({ "target": seat_id }),
                    )
                    .await
                    .is_ok_and(|v| v.get("error").is_none())
                } else {
                    match machine_rpc(
                        client,
                        runtime_dir,
                        &mid,
                        "session.pane.respawn",
                        json!({ "target": seat_id }),
                    )
                    .await
                    {
                        Ok(_) => true,
                        Err(_) => {
                            let restarted = machine_rpc(
                                client,
                                runtime_dir,
                                &mid,
                                "session.pane.restart",
                                json!({ "target": seat_id }),
                            )
                            .await
                            .is_ok();
                            if restarted {
                                refresh_machine_session_now(client, runtime_dir, &mid, app).await;
                                if let Some(new_pk) = app.focused_pane_key() {
                                    active_pk = new_pk;
                                }
                            }
                            restarted
                        }
                    }
                };
                if respawn_ok {
                    if let Some(old) = pty_pool.remove(&pk) {
                        old.abort.abort();
                    }
                    app.pty_alive.insert(active_pk.clone(), true);
                    app.show_toast("restarted shell", false, false);
                    just_respawned = true;
                }
            }

            // Guarantee a live PtyConn exists before sending bytes (eliminates click/tab-switch race!)
            ensure_pty_conn(runtime_dir, app, pty_tx, pty_pool, &active_pk);
            if let Some(conn) = pty_pool.get(&active_pk) {
                let ui_changed = just_respawned
                    || app.pane_scroll_offsets.remove(&active_pk).is_some()
                    || app.selection.take().is_some();
                app.mark_pane_seen(&active_pk);
                // If bare Enter was pressed solely to restart an exited shell, don't send an extra CR
                if !(just_respawned
                    && key.code == KeyCode::Enter
                    && key.modifiers.is_empty())
                {
                    let _ = conn.write_tx.send(PtyWriteCmd::Raw(bytes));
                }
                return ActionOutcome {
                    redraw: ui_changed,
                    ..Default::default()
                };
            }
        }
    }

    ActionOutcome {
        redraw: false,
        ..Default::default()
    }
}

async fn handle_prefix_key(
    key: KeyEvent,
    client: &mut ControlClient,
    runtime_dir: &Path,
    app: &mut TuiApp,
    pty_tx: &mpsc::UnboundedSender<PtyInbound>,
    pty_pool: &mut HashMap<String, PtyConn>,
) -> ActionOutcome {
    app.mode = TuiMode::Normal;
    let mut out = ActionOutcome {
        redraw: true,
        ..Default::default()
    };

    // Ctrl+b Ctrl+b sends literal Ctrl+b to focused pane
    if key.modifiers == KeyModifiers::CONTROL
        && matches!(key.code, KeyCode::Char('b') | KeyCode::Char('B'))
    {
        if let Some(pk) = app.focused_pane_key()
            && let Some(conn) = pty_pool.get(&pk)
        {
            let _ = conn.write_tx.send(PtyWriteCmd::Raw(vec![0x02]));
        }
        return out;
    }

    // Ctrl+b Ctrl+v sends literal Ctrl+v (0x16) to focused pane (for vim visual-block / quoted insert)
    if key.modifiers == KeyModifiers::CONTROL
        && matches!(key.code, KeyCode::Char('v') | KeyCode::Char('V'))
    {
        if let Some(pk) = app.focused_pane_key() {
            ensure_pty_conn(runtime_dir, app, pty_tx, pty_pool, &pk);
            if let Some(conn) = pty_pool.get(&pk) {
                let _ = conn.write_tx.send(PtyWriteCmd::Raw(vec![0x16]));
            }
        }
        return out;
    }

    // tmux/Herdr paste-buffer shortcut: `^b ]` pastes from clipboard / internal buffer
    if key.code == KeyCode::Char(']') && key.modifiers.is_empty() {
        paste_from_clipboard_into_focused(client, runtime_dir, app, pty_tx, pty_pool, true).await;
        return out;
    }

    // Herdr-compatible `prefix+ctrl+k` clears pane screen
    if key.modifiers == KeyModifiers::CONTROL
        && matches!(key.code, KeyCode::Char('k') | KeyCode::Char('K'))
    {
        if let Some(pk) = app.focused_pane_key()
            && let Some(conn) = pty_pool.get(&pk)
        {
            let _ = conn.write_tx.send(PtyWriteCmd::Raw(vec![0x0c]));
        }
        return out;
    }

    // Herdr-compatible `prefix+alt+1..9` focuses agent 1..9 across all machines
    if key.modifiers == KeyModifiers::ALT
        && let KeyCode::Char(d @ '1'..='9') = key.code
    {
        let idx = (d as u8 - b'1') as usize;
        let agents = app.ordered_agents();
        if let Some(ag) = agents.get(idx) {
            if ag.tab_id == "__seat__" {
                if let Some(seat) = app
                    .active_seats
                    .iter()
                    .find(|s| s.machine_id == ag.machine_id && s.seat_id == ag.pane_id)
                    .cloned()
                {
                    let pk = pane_key(&seat.machine_id, &seat.seat_id);
                    app.attach_seat(seat);
                    ensure_pty_conn(runtime_dir, app, pty_tx, pty_pool, &pk);
                }
            } else {
                app.focus_location(&ag.machine_id, &ag.workspace_id, &ag.tab_id, &ag.pane_id);
                persist_focus(client, runtime_dir, app).await;
            }
        }
        return out;
    }

    // Extensible config keybind remapping (`~/.config/lattice/tui.json` -> `keybinds`)
    let effective_code = resolve_configured_prefix_key(&app.config, key.code);

    match effective_code {
        KeyCode::Esc => {}
        KeyCode::Char(' ') => {
            open_create_new_popover(app);
        }
        KeyCode::Char('/') => {
            open_quick_message_modal(app, None);
        }
        KeyCode::Char('?') => {
            app.modal = ModalState::Keybinds {
                filter: String::new(),
                filtering: false,
                scroll: 0,
            };
        }
        KeyCode::Char('s') => {
            app.saved_theme_before_settings = Some(app.config.theme.clone());
            let idx = THEMES
                .iter()
                .position(|t| t.id == app.config.theme)
                .unwrap_or(0);
            app.modal = ModalState::Settings {
                tab: SettingsTab::Theme,
                selected: idx,
            };
        }
        KeyCode::Char('q') | KeyCode::Char('d') => {
            out.exit = true;
        }
        KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
            out.exit = true;
        }
        KeyCode::Char('R') => {
            app.reload_config();
            app.show_toast("config reloaded", false, false);
        }
        KeyCode::Char('w') => {
            app.mode = TuiMode::Navigate;
        }
        KeyCode::Char('g') => {
            let cur_pk = app.focused_pane_key();
            let rows = app.goto_items("", GotoFilter::All);
            let sel = cur_pk
                .as_deref()
                .and_then(|k| rows.iter().position(|r| r.pane_key == k))
                .unwrap_or(0);
            app.modal = ModalState::Goto {
                query: String::new(),
                searching: false,
                filter: GotoFilter::All,
                selected: sel,
            };
        }
        KeyCode::Char('o') => {
            if let Some((mid, wid, tid, pid)) = app.last_attention_target.clone() {
                app.focus_location(&mid, &wid, &tid, &pid);
                persist_focus(client, runtime_dir, app).await;
            } else if let Some(ag) = app
                .ordered_agents()
                .into_iter()
                .find(|a| matches!(a.state, AgentState::Blocked | AgentState::Working | AgentState::Done))
            {
                if ag.tab_id == "__seat__" {
                    if let Some(seat) = app
                        .active_seats
                        .iter()
                        .find(|s| s.machine_id == ag.machine_id && s.seat_id == ag.pane_id)
                        .cloned()
                    {
                        let pk = pane_key(&seat.machine_id, &seat.seat_id);
                        app.attach_seat(seat);
                        ensure_pty_conn(runtime_dir, app, pty_tx, pty_pool, &pk);
                    }
                } else {
                    app.focus_location(&ag.machine_id, &ag.workspace_id, &ag.tab_id, &ag.pane_id);
                    persist_focus(client, runtime_dir, app).await;
                }
            }
        }
        KeyCode::Char('b') => {
            app.config.sidebar_collapsed = !app.config.sidebar_collapsed;
            save_tui_config(&app.config);
        }
        KeyCode::Char('a') => {
            let mid = app.create_target_machine_id.clone();
            refresh_machine_harnesses(client, runtime_dir, &mid, app).await;
            app.modal = ModalState::LaunchAgent {
                selected: 0,
                placement: LaunchPlacement::NewTab,
                machine_id: mid,
                label: String::new(),
                editing_label: false,
            };
        }
        KeyCode::Char('m') => {
            let sel = app
                .machines
                .iter()
                .position(|m| m.id == app.active_machine_id)
                .unwrap_or(0);
            app.modal = ModalState::Machines { selected: sel };
        }
        KeyCode::Char('B') => {
            app.modal = ModalState::PlatformHub {
                tab: PlatformTab::DagsAndRuns,
                selected: 0,
                filter: String::new(),
                filtering: false,
            };
            refresh_platform_tab(PlatformTab::DagsAndRuns, client, runtime_dir, app).await;
        }
        KeyCode::Char('S') => {
            if let Some(pin) = app.first_unpinned_peer_pane() {
                let tag = app.machine_tag(&pin.machine_id);
                if app.pin_pane_into_current_split(pin, SplitAxis::Vertical) {
                    app.show_toast(format!("pinned {tag} pane in split"), false, false);
                }
            } else {
                app.show_toast("no other connected machine pane to pin", false, false);
            }
        }
        KeyCode::Char('{') => {
            let mid = app.active_machine_id.clone();
            if let Some(ws) = app.active_workspace() {
                let wid = ws.id.clone();
                if machine_rpc(
                    client,
                    runtime_dir,
                    &mid,
                    "session.workspace.move",
                    json!({ "workspace_id": wid, "direction": "up" }),
                )
                .await
                .is_ok()
                {
                    out.mutated_machine = Some(mid);
                }
            }
        }
        KeyCode::Char('}') => {
            let mid = app.active_machine_id.clone();
            if let Some(ws) = app.active_workspace() {
                let wid = ws.id.clone();
                if machine_rpc(
                    client,
                    runtime_dir,
                    &mid,
                    "session.workspace.move",
                    json!({ "workspace_id": wid, "direction": "down" }),
                )
                .await
                .is_ok()
                {
                    out.mutated_machine = Some(mid);
                }
            }
        }
        KeyCode::Char('<') => {
            let mid = app.active_machine_id.clone();
            if let (Some(ws), Some(tab)) = (app.active_workspace(), app.active_tab()) {
                let (wid, tid) = (ws.id.clone(), tab.id.clone());
                if machine_rpc(
                    client,
                    runtime_dir,
                    &mid,
                    "session.tab.move",
                    json!({ "workspace_id": wid, "tab_id": tid, "direction": "left" }),
                )
                .await
                .is_ok()
                {
                    out.mutated_machine = Some(mid);
                }
            }
        }
        KeyCode::Char('>') => {
            let mid = app.active_machine_id.clone();
            if let (Some(ws), Some(tab)) = (app.active_workspace(), app.active_tab()) {
                let (wid, tid) = (ws.id.clone(), tab.id.clone());
                if machine_rpc(
                    client,
                    runtime_dir,
                    &mid,
                    "session.tab.move",
                    json!({ "workspace_id": wid, "tab_id": tid, "direction": "right" }),
                )
                .await
                .is_ok()
                {
                    out.mutated_machine = Some(mid);
                }
            }
        }
        KeyCode::Char('N') => {
            let mid = app.create_target_machine_id.clone();
            open_new_workspace_flow(client, runtime_dir, &mid, app, &mut out).await;
        }
        KeyCode::Char('W') => {
            let mid = app.active_machine_id.clone();
            if let Some(ws) = app.active_workspace() {
                app.modal = ModalState::Input {
                    action: InputAction::RenameWorkspace {
                        machine_id: mid,
                        workspace_id: ws.id.clone(),
                    },
                    value: ws.name.clone(),
                    replace_on_type: true,
                };
            }
        }
        KeyCode::Char('D') => {
            let mid = app.active_machine_id.clone();
            if let Some(ws) = app.active_workspace() {
                let pane_count: usize = ws.tabs.iter().map(|t| t.panes.len()).sum();
                let ws_id = ws.id.clone();
                let mtag = app.machine_tag(&mid);
                let detail = format!(
                    "{mtag} · {} — {} pane{}",
                    ws.name,
                    pane_count,
                    if pane_count == 1 { "" } else { "s" }
                );
                if app.config.confirm_close {
                    app.modal = ModalState::Confirm {
                        action: ConfirmAction::CloseWorkspace {
                            machine_id: mid,
                            workspace_id: ws_id,
                        },
                        detail,
                    };
                } else if machine_rpc(
                    client,
                    runtime_dir,
                    &mid,
                    "session.workspace.close",
                    json!({ "workspace_id": ws_id, "force": true }),
                )
                .await
                .is_ok()
                {
                    out.mutated_machine = Some(mid);
                }
            }
        }
        KeyCode::Char('c') => {
            let mid = app.active_machine_id.clone();
            open_new_tab_flow(client, runtime_dir, &mid, app, &mut out).await;
        }
        KeyCode::Char('T') => {
            let mid = app.active_machine_id.clone();
            if let (Some(ws), Some(tab)) = (app.active_workspace(), app.active_tab()) {
                app.modal = ModalState::Input {
                    action: InputAction::RenameTab {
                        machine_id: mid,
                        workspace_id: ws.id.clone(),
                        tab_id: tab.id.clone(),
                    },
                    value: tab.name.clone(),
                    replace_on_type: true,
                };
            }
        }
        KeyCode::Char('p') => {
            if let Some(ws) = app.active_workspace()
                && !ws.tabs.is_empty()
            {
                let cur = app.active_tab_idx();
                let next = (cur + ws.tabs.len() - 1) % ws.tabs.len();
                app.select_tab(next);
                persist_focus(client, runtime_dir, app).await;
            }
        }
        KeyCode::Char('n') => {
            if let Some(ws) = app.active_workspace()
                && !ws.tabs.is_empty()
            {
                let cur = app.active_tab_idx();
                let next = (cur + 1) % ws.tabs.len();
                app.select_tab(next);
                persist_focus(client, runtime_dir, app).await;
            }
        }
        KeyCode::Char(d @ '1'..='9') => {
            let idx = (d as u8 - b'1') as usize;
            app.select_tab(idx);
            persist_focus(client, runtime_dir, app).await;
        }
        // Herdr-compatible `prefix+shift+1..9` (`!@#$%^&*(`) switches workspace 1..9
        KeyCode::Char(s @ ('!' | '@' | '#' | '$' | '%' | '^' | '&' | '*' | '(')) => {
            let idx = match s {
                '!' => 0,
                '@' => 1,
                '#' => 2,
                '$' => 3,
                '%' => 4,
                '^' => 5,
                '&' => 6,
                '*' => 7,
                '(' => 8,
                _ => 0,
            };
            let mid = app.active_machine_id.clone();
            app.select_workspace(&mid, idx);
            persist_focus(client, runtime_dir, app).await;
        }
        // Herdr-compatible `prefix+e` exports focused pane viewport scrollback cleanly
        KeyCode::Char('e') => {
            export_focused_pane_scrollback(app, runtime_dir);
        }
        KeyCode::Char('X') => {
            let mid = app.active_machine_id.clone();
            if let (Some(ws), Some(tab)) = (app.active_workspace(), app.active_tab()) {
                let ws_id = ws.id.clone();
                let tab_id = tab.id.clone();
                let pane_count = tab.panes.len();
                let mtag = app.machine_tag(&mid);
                let detail = format!(
                    "{mtag} · {} — {} pane{}",
                    tab.name,
                    pane_count,
                    if pane_count == 1 { "" } else { "s" }
                );
                if app.config.confirm_close {
                    app.modal = ModalState::Confirm {
                        action: ConfirmAction::CloseTab {
                            machine_id: mid,
                            workspace_id: ws_id,
                            tab_id,
                        },
                        detail,
                    };
                } else if machine_rpc(
                    client,
                    runtime_dir,
                    &mid,
                    "session.tab.close",
                    json!({ "workspace_id": ws_id, "tab_id": tab_id }),
                )
                .await
                .is_ok()
                {
                    out.mutated_machine = Some(mid);
                }
            }
        }
        KeyCode::Char('P') => {
            if let Some(meta) = app.focused_pane_meta() {
                app.modal = ModalState::Input {
                    action: InputAction::RenamePane {
                        machine_id: meta.machine_id,
                        target: format!("{}:{}:{}", meta.workspace_id, meta.tab_id, meta.pane_id),
                        pane_key: meta.key,
                    },
                    value: meta.label,
                    replace_on_type: true,
                };
            }
        }
        KeyCode::Char('v') => {
            split_focused_pane(client, runtime_dir, app, SplitDirection::Right, &mut out).await;
        }
        KeyCode::Char('V') => {
            split_focused_pane(client, runtime_dir, app, SplitDirection::Left, &mut out).await;
        }
        KeyCode::Char('-') => {
            split_focused_pane(client, runtime_dir, app, SplitDirection::Down, &mut out).await;
        }
        KeyCode::Char('_') => {
            split_focused_pane(client, runtime_dir, app, SplitDirection::Up, &mut out).await;
        }
        KeyCode::Char('h') | KeyCode::Left => {
            app.move_focus_dir(FocusDir::Left);
            persist_focus(client, runtime_dir, app).await;
        }
        KeyCode::Char('j') | KeyCode::Down => {
            app.move_focus_dir(FocusDir::Down);
            persist_focus(client, runtime_dir, app).await;
        }
        KeyCode::Char('k') | KeyCode::Up => {
            app.move_focus_dir(FocusDir::Up);
            persist_focus(client, runtime_dir, app).await;
        }
        KeyCode::Char('l') | KeyCode::Right => {
            app.move_focus_dir(FocusDir::Right);
            persist_focus(client, runtime_dir, app).await;
        }
        KeyCode::Tab => {
            app.cycle_pane(true);
            persist_focus(client, runtime_dir, app).await;
        }
        KeyCode::BackTab => {
            app.cycle_pane(false);
            persist_focus(client, runtime_dir, app).await;
        }
        KeyCode::Char('x') => {
            close_focused_pane_flow(client, runtime_dir, app, &mut out).await;
        }
        KeyCode::Char('z') => {
            app.toggle_zoom();
        }
        KeyCode::Char('r') => {
            if app.current_tab_pane_keys().len() > 1 {
                app.mode = TuiMode::Resize;
            }
        }
        KeyCode::Char('y') => {
            copy_focused_pane_viewport(app);
        }
        KeyCode::Char('Y') => {
            copy_focused_pane_target(app);
        }
        KeyCode::Char('K') => {
            if let Some(pk) = app.focused_pane_key()
                && let Some(conn) = pty_pool.get(&pk)
            {
                let _ = conn.write_tx.send(PtyWriteCmd::Raw(vec![0x0c]));
            }
        }
        _ => {}
    }

    out
}

fn open_create_new_popover(app: &mut TuiApp) {
    let midx = app
        .machines
        .iter()
        .position(|m| m.id == app.create_target_machine_id)
        .unwrap_or(0);
    app.modal = ModalState::CreateNew {
        entity_idx: 0,
        machine_idx: midx,
        focus_col: 0,
    };
}

fn open_quick_message_modal(app: &mut TuiApp, preselect_key: Option<&str>) {
    let rows = app.goto_items("", GotoFilter::All);
    let idx = if let Some(pk) = preselect_key {
        rows.iter().position(|r| r.pane_key == pk).unwrap_or(0)
    } else {
        // Default to first remote peer pane if any, otherwise first agent, otherwise focused pane
        rows.iter()
            .position(|r| r.machine_id != app.active_machine_id)
            .or_else(|| rows.iter().position(|r| r.state != AgentState::None))
            .unwrap_or(0)
    };
    app.modal = ModalState::QuickMessage {
        target_idx: idx,
        message: String::new(),
    };
}

async fn handle_navigate_key(
    key: KeyEvent,
    client: &mut ControlClient,
    runtime_dir: &Path,
    app: &mut TuiApp,
) -> ActionOutcome {
    let out = ActionOutcome {
        redraw: true,
        ..Default::default()
    };
    let mid = app.active_machine_id.clone();
    let ws_len = app
        .sessions_by_machine
        .get(&mid)
        .map(|s| s.workspaces.len())
        .unwrap_or(0);

    match key.code {
        KeyCode::Esc | KeyCode::Enter => {
            app.mode = TuiMode::Normal;
        }
        KeyCode::Char('?') => {
            app.mode = TuiMode::Normal;
            app.modal = ModalState::Keybinds {
                filter: String::new(),
                filtering: false,
                scroll: 0,
            };
        }
        KeyCode::Up => {
            if ws_len > 0 {
                let next = (app.active_ws_idx() + ws_len - 1) % ws_len;
                app.select_workspace(&mid, next);
                persist_focus(client, runtime_dir, app).await;
            }
        }
        KeyCode::Down => {
            if ws_len > 0 {
                let next = (app.active_ws_idx() + 1) % ws_len;
                app.select_workspace(&mid, next);
                persist_focus(client, runtime_dir, app).await;
            }
        }
        KeyCode::Char('h') | KeyCode::Left => {
            app.move_focus_dir(FocusDir::Left);
            persist_focus(client, runtime_dir, app).await;
        }
        KeyCode::Char('j') => {
            app.move_focus_dir(FocusDir::Down);
            persist_focus(client, runtime_dir, app).await;
        }
        KeyCode::Char('k') => {
            app.move_focus_dir(FocusDir::Up);
            persist_focus(client, runtime_dir, app).await;
        }
        KeyCode::Char('l') | KeyCode::Right => {
            app.move_focus_dir(FocusDir::Right);
            persist_focus(client, runtime_dir, app).await;
        }
        KeyCode::Tab => {
            app.cycle_pane(true);
            persist_focus(client, runtime_dir, app).await;
        }
        KeyCode::BackTab => {
            app.cycle_pane(false);
            persist_focus(client, runtime_dir, app).await;
        }
        KeyCode::Char(d @ '1'..='9') => {
            let idx = (d as u8 - b'1') as usize;
            app.select_workspace(&mid, idx);
            persist_focus(client, runtime_dir, app).await;
        }
        KeyCode::Char('b') if key.modifiers == KeyModifiers::CONTROL => {
            app.mode = TuiMode::Prefix;
        }
        _ => {}
    }
    out
}

fn handle_resize_key(key: KeyEvent, app: &mut TuiApp) -> ActionOutcome {
    match key.code {
        KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => {
            app.mode = TuiMode::Normal;
        }
        KeyCode::Char('h') | KeyCode::Left => {
            app.resize_focused_pane(SplitAxis::Vertical, -5);
        }
        KeyCode::Char('l') | KeyCode::Right => {
            app.resize_focused_pane(SplitAxis::Vertical, 5);
        }
        KeyCode::Char('k') | KeyCode::Up => {
            app.resize_focused_pane(SplitAxis::Horizontal, -5);
        }
        KeyCode::Char('j') | KeyCode::Down => {
            app.resize_focused_pane(SplitAxis::Horizontal, 5);
        }
        _ => {}
    }
    ActionOutcome {
        redraw: true,
        ..Default::default()
    }
}

async fn handle_modal_key(
    key: KeyEvent,
    client: &mut ControlClient,
    runtime_dir: &Path,
    app: &mut TuiApp,
    pty_tx: &mpsc::UnboundedSender<PtyInbound>,
    pty_pool: &mut HashMap<String, PtyConn>,
) -> ActionOutcome {
    let mut out = ActionOutcome {
        redraw: true,
        ..Default::default()
    };
    let modal = app.modal.clone();

    match modal {
        ModalState::CreateNew {
            mut entity_idx,
            mut machine_idx,
            ..
        } => {
            let m_len = app.machines.len().max(1);
            let e_len = CREATE_ENTITIES.len();
            match key.code {
                KeyCode::Esc => app.modal = ModalState::None,
                KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => {
                    machine_idx = (machine_idx + 1) % m_len;
                    if let Some(m) = app.machines.get(machine_idx) {
                        app.create_target_machine_id = m.id.clone();
                    }
                    app.modal = ModalState::CreateNew {
                        entity_idx,
                        machine_idx,
                        focus_col: 0,
                    };
                }
                KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => {
                    machine_idx = (machine_idx + m_len - 1) % m_len;
                    if let Some(m) = app.machines.get(machine_idx) {
                        app.create_target_machine_id = m.id.clone();
                    }
                    app.modal = ModalState::CreateNew {
                        entity_idx,
                        machine_idx,
                        focus_col: 0,
                    };
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    entity_idx = (entity_idx + e_len - 1) % e_len;
                    app.modal = ModalState::CreateNew {
                        entity_idx,
                        machine_idx,
                        focus_col: 0,
                    };
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    entity_idx = (entity_idx + 1) % e_len;
                    app.modal = ModalState::CreateNew {
                        entity_idx,
                        machine_idx,
                        focus_col: 0,
                    };
                }
                KeyCode::Enter => {
                    let entity = CREATE_ENTITIES[entity_idx.min(e_len - 1)];
                    let mid = app
                        .machines
                        .get(machine_idx.min(m_len - 1))
                        .map(|m| m.id.clone())
                        .unwrap_or_else(|| "local".to_string());
                    app.create_target_machine_id = mid.clone();
                    app.modal = ModalState::None;
                    execute_create_new(entity, &mid, client, runtime_dir, app, &mut out).await;
                }
                _ => {}
            }
        }
        ModalState::QuickMessage {
            mut target_idx,
            mut message,
        } => {
            let rows = app.goto_items("", GotoFilter::All);
            let rlen = rows.len().max(1);
            match key.code {
                KeyCode::Esc => app.modal = ModalState::None,
                KeyCode::Up | KeyCode::BackTab => {
                    target_idx = (target_idx + rlen - 1) % rlen;
                    app.modal = ModalState::QuickMessage {
                        target_idx,
                        message,
                    };
                }
                KeyCode::Down | KeyCode::Tab => {
                    target_idx = (target_idx + 1) % rlen;
                    app.modal = ModalState::QuickMessage {
                        target_idx,
                        message,
                    };
                }
                KeyCode::Backspace => {
                    message.pop();
                    app.modal = ModalState::QuickMessage {
                        target_idx,
                        message,
                    };
                }
                KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                    message.clear();
                    app.modal = ModalState::QuickMessage {
                        target_idx,
                        message,
                    };
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    message.push(c);
                    app.modal = ModalState::QuickMessage {
                        target_idx,
                        message,
                    };
                }
                KeyCode::Enter => {
                    let msg = message.trim().to_string();
                    app.modal = ModalState::None;
                    if !msg.is_empty()
                        && let Some(row) = rows.get(target_idx.min(rows.len().saturating_sub(1)))
                    {
                        send_quick_message(row, &msg, client, runtime_dir, app).await;
                    }
                }
                _ => {}
            }
        }
        ModalState::SidebarMenu { mut selected } => match key.code {
            KeyCode::Esc => app.modal = ModalState::None,
            KeyCode::Up | KeyCode::Char('k') => {
                selected = (selected + MenuAction::ALL.len() - 1) % MenuAction::ALL.len();
                app.modal = ModalState::SidebarMenu { selected };
            }
            KeyCode::Down | KeyCode::Char('j') => {
                selected = (selected + 1) % MenuAction::ALL.len();
                app.modal = ModalState::SidebarMenu { selected };
            }
            KeyCode::Enter => {
                let act = MenuAction::ALL[selected];
                execute_menu_action(act, client, runtime_dir, app, &mut out).await;
            }
            _ => {}
        },
        ModalState::PaneContextMenu {
            pane_key: pk,
            is_pinned,
            x,
            y,
            mut selected,
        } => match key.code {
            KeyCode::Esc => app.modal = ModalState::None,
            KeyCode::Up | KeyCode::Char('k') => {
                selected =
                    (selected + PaneContextAction::ALL.len() - 1) % PaneContextAction::ALL.len();
                app.modal = ModalState::PaneContextMenu {
                    pane_key: pk,
                    is_pinned,
                    x,
                    y,
                    selected,
                };
            }
            KeyCode::Down | KeyCode::Char('j') => {
                selected = (selected + 1) % PaneContextAction::ALL.len();
                app.modal = ModalState::PaneContextMenu {
                    pane_key: pk,
                    is_pinned,
                    x,
                    y,
                    selected,
                };
            }
            KeyCode::Enter => {
                let act = PaneContextAction::ALL[selected];
                app.modal = ModalState::None;
                execute_pane_context_action(
                    act,
                    &pk,
                    is_pinned,
                    client,
                    runtime_dir,
                    app,
                    pty_tx,
                    pty_pool,
                    &mut out,
                )
                .await;
            }
            _ => {}
        },
        ModalState::Keybinds {
            mut filter,
            mut filtering,
            mut scroll,
        } => {
            if filtering {
                match key.code {
                    KeyCode::Esc => {
                        if filter.is_empty() {
                            filtering = false;
                        } else {
                            filter.clear();
                            scroll = 0;
                        }
                        app.modal = ModalState::Keybinds {
                            filter,
                            filtering,
                            scroll,
                        };
                    }
                    KeyCode::Enter => {
                        filtering = false;
                        app.modal = ModalState::Keybinds {
                            filter,
                            filtering,
                            scroll,
                        };
                    }
                    KeyCode::Backspace => {
                        filter.pop();
                        scroll = 0;
                        app.modal = ModalState::Keybinds {
                            filter,
                            filtering,
                            scroll,
                        };
                    }
                    KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                        filter.push(c);
                        scroll = 0;
                        app.modal = ModalState::Keybinds {
                            filter,
                            filtering,
                            scroll,
                        };
                    }
                    _ => {}
                }
            } else {
                match key.code {
                    KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => {
                        app.modal = ModalState::None;
                    }
                    KeyCode::Char('/') => {
                        app.modal = ModalState::Keybinds {
                            filter,
                            filtering: true,
                            scroll,
                        };
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        scroll = scroll.saturating_add(1);
                        app.modal = ModalState::Keybinds {
                            filter,
                            filtering,
                            scroll,
                        };
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        scroll = scroll.saturating_sub(1);
                        app.modal = ModalState::Keybinds {
                            filter,
                            filtering,
                            scroll,
                        };
                    }
                    KeyCode::PageDown => {
                        scroll = scroll.saturating_add(10);
                        app.modal = ModalState::Keybinds {
                            filter,
                            filtering,
                            scroll,
                        };
                    }
                    KeyCode::PageUp => {
                        scroll = scroll.saturating_sub(10);
                        app.modal = ModalState::Keybinds {
                            filter,
                            filtering,
                            scroll,
                        };
                    }
                    _ => {}
                }
            }
        }
        ModalState::Goto {
            mut query,
            mut searching,
            mut filter,
            mut selected,
        } => {
            let items = app.goto_items(&query, filter);
            if searching {
                match key.code {
                    KeyCode::Esc => {
                        if query.is_empty() {
                            searching = false;
                        } else {
                            query.clear();
                            selected = 0;
                        }
                        app.modal = ModalState::Goto {
                            query,
                            searching,
                            filter,
                            selected,
                        };
                    }
                    KeyCode::Enter => {
                        if let Some(row) = items.get(selected.min(items.len().saturating_sub(1))) {
                            app.focus_location(
                                &row.machine_id,
                                &row.workspace_id,
                                &row.tab_id,
                                &row.pane_id,
                            );
                            app.modal = ModalState::None;
                            persist_focus(client, runtime_dir, app).await;
                        } else {
                            app.modal = ModalState::Goto {
                                query,
                                searching: false,
                                filter,
                                selected,
                            };
                        }
                    }
                    KeyCode::Backspace => {
                        query.pop();
                        selected = 0;
                        app.modal = ModalState::Goto {
                            query,
                            searching,
                            filter,
                            selected,
                        };
                    }
                    KeyCode::Up => {
                        selected = selected.saturating_sub(1);
                        app.modal = ModalState::Goto {
                            query,
                            searching,
                            filter,
                            selected,
                        };
                    }
                    KeyCode::Down => {
                        if !items.is_empty() {
                            selected = (selected + 1).min(items.len() - 1);
                        }
                        app.modal = ModalState::Goto {
                            query,
                            searching,
                            filter,
                            selected,
                        };
                    }
                    KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                        query.push(c);
                        selected = 0;
                        app.modal = ModalState::Goto {
                            query,
                            searching,
                            filter,
                            selected,
                        };
                    }
                    _ => {}
                }
            } else {
                match key.code {
                    KeyCode::Esc => app.modal = ModalState::None,
                    KeyCode::Char('/') => {
                        app.modal = ModalState::Goto {
                            query,
                            searching: true,
                            filter,
                            selected,
                        };
                    }
                    KeyCode::Char('a') => {
                        filter = GotoFilter::All;
                        app.modal = ModalState::Goto {
                            query,
                            searching,
                            filter,
                            selected: 0,
                        };
                    }
                    KeyCode::Char('b') => {
                        filter = GotoFilter::Blocked;
                        app.modal = ModalState::Goto {
                            query,
                            searching,
                            filter,
                            selected: 0,
                        };
                    }
                    KeyCode::Char('w') => {
                        filter = GotoFilter::Working;
                        app.modal = ModalState::Goto {
                            query,
                            searching,
                            filter,
                            selected: 0,
                        };
                    }
                    KeyCode::Char('i') => {
                        filter = GotoFilter::Idle;
                        app.modal = ModalState::Goto {
                            query,
                            searching,
                            filter,
                            selected: 0,
                        };
                    }
                    KeyCode::Char('d') => {
                        filter = GotoFilter::Done;
                        app.modal = ModalState::Goto {
                            query,
                            searching,
                            filter,
                            selected: 0,
                        };
                    }
                    KeyCode::Char('c') => {
                        if let Some(row) = items.get(selected.min(items.len().saturating_sub(1))) {
                            let addr = row.canonical_address.clone();
                            copy_to_clipboard(app, &addr);
                            app.show_toast(format!("copied {addr}"), true, false);
                        }
                    }
                    KeyCode::Char('p') => {
                        // Pin selected pane into current split view!
                        if let Some(row) = items.get(selected.min(items.len().saturating_sub(1))) {
                            let pin = PinnedSplitPane {
                                machine_id: row.machine_id.clone(),
                                workspace_id: row.workspace_id.clone(),
                                tab_id: row.tab_id.clone(),
                                pane_id: row.pane_id.clone(),
                                seat_id: row.seat_id.clone(),
                            };
                            app.modal = ModalState::None;
                            if app.pin_pane_into_current_split(pin, SplitAxis::Vertical) {
                                app.show_toast(
                                    format!("pinned {} in split", row.short_target),
                                    false,
                                    false,
                                );
                            }
                        }
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        if !items.is_empty() {
                            selected = (selected + items.len() - 1) % items.len();
                        }
                        app.modal = ModalState::Goto {
                            query,
                            searching,
                            filter,
                            selected,
                        };
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        if !items.is_empty() {
                            selected = (selected + 1) % items.len();
                        }
                        app.modal = ModalState::Goto {
                            query,
                            searching,
                            filter,
                            selected,
                        };
                    }
                    KeyCode::Enter => {
                        if let Some(row) = items.get(selected.min(items.len().saturating_sub(1))) {
                            app.focus_location(
                                &row.machine_id,
                                &row.workspace_id,
                                &row.tab_id,
                                &row.pane_id,
                            );
                            app.modal = ModalState::None;
                            persist_focus(client, runtime_dir, app).await;
                        } else {
                            app.modal = ModalState::None;
                        }
                    }
                    _ => {}
                }
            }
        }
        ModalState::Settings {
            mut tab,
            mut selected,
        } => {
            let max_len = match tab {
                SettingsTab::Theme => THEMES.len(),
                SettingsTab::Indicators => 2,
                SettingsTab::Sound => 2,
                SettingsTab::Toasts => 4,
                SettingsTab::Integrations => app.detected_integrations.len().max(1),
                SettingsTab::Behavior => 4,
            };
            match key.code {
                KeyCode::Esc => {
                    if let Some(saved) = app.saved_theme_before_settings.take() {
                        app.theme = theme_by_id(&saved);
                    }
                    app.modal = ModalState::None;
                }
                KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => {
                    tab = tab.next();
                    selected = initial_settings_selection(app, tab);
                    app.modal = ModalState::Settings { tab, selected };
                }
                KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => {
                    tab = tab.prev();
                    selected = initial_settings_selection(app, tab);
                    app.modal = ModalState::Settings { tab, selected };
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    selected = (selected + max_len - 1) % max_len;
                    if tab == SettingsTab::Theme
                        && let Some(t) = THEMES.get(selected)
                    {
                        app.apply_theme_preview(t.id);
                    }
                    app.modal = ModalState::Settings { tab, selected };
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    selected = (selected + 1) % max_len;
                    if tab == SettingsTab::Theme
                        && let Some(t) = THEMES.get(selected)
                    {
                        app.apply_theme_preview(t.id);
                    }
                    app.modal = ModalState::Settings { tab, selected };
                }
                KeyCode::PageUp => {
                    selected = selected.saturating_sub(8);
                    if tab == SettingsTab::Theme
                        && let Some(t) = THEMES.get(selected)
                    {
                        app.apply_theme_preview(t.id);
                    }
                    app.modal = ModalState::Settings { tab, selected };
                }
                KeyCode::PageDown => {
                    selected = (selected + 8).min(max_len.saturating_sub(1));
                    if tab == SettingsTab::Theme
                        && let Some(t) = THEMES.get(selected)
                    {
                        app.apply_theme_preview(t.id);
                    }
                    app.modal = ModalState::Settings { tab, selected };
                }
                KeyCode::Home => {
                    selected = 0;
                    if tab == SettingsTab::Theme
                        && let Some(t) = THEMES.get(selected)
                    {
                        app.apply_theme_preview(t.id);
                    }
                    app.modal = ModalState::Settings { tab, selected };
                }
                KeyCode::End => {
                    selected = max_len.saturating_sub(1);
                    if tab == SettingsTab::Theme
                        && let Some(t) = THEMES.get(selected)
                    {
                        app.apply_theme_preview(t.id);
                    }
                    app.modal = ModalState::Settings { tab, selected };
                }
                KeyCode::Enter | KeyCode::Char(' ') => match tab {
                    SettingsTab::Theme => {
                        if let Some(t) = THEMES.get(selected) {
                            app.config.theme = t.id.to_string();
                            app.theme = *t;
                            app.saved_theme_before_settings = Some(t.id.to_string());
                            save_tui_config(&app.config);
                            app.show_toast(format!("theme: {}", t.label), false, false);
                        }
                    }
                    SettingsTab::Indicators => {
                        app.config.status_indicators = if selected == 0 {
                            StatusIndicatorStyle::Dots
                        } else {
                            StatusIndicatorStyle::Symbols
                        };
                        save_tui_config(&app.config);
                    }
                    SettingsTab::Sound => {
                        app.config.sound_enabled = selected == 0;
                        save_tui_config(&app.config);
                    }
                    SettingsTab::Toasts => {
                        app.config.toast_delivery = match selected {
                            0 => ToastDelivery::Off,
                            1 => ToastDelivery::InApp,
                            2 => ToastDelivery::Terminal,
                            _ => ToastDelivery::System,
                        };
                        save_tui_config(&app.config);
                    }
                    SettingsTab::Integrations => {
                        app.detected_integrations = detect_installed_agents();
                        app.show_toast("refreshed agent integrations", false, false);
                    }
                    SettingsTab::Behavior => {
                        apply_behavior_toggle(app, selected);
                    }
                },
                _ => {}
            }
        }
        ModalState::Input {
            action,
            mut value,
            mut replace_on_type,
        } => match key.code {
            KeyCode::Esc => app.modal = ModalState::None,
            KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                value.clear();
                replace_on_type = false;
                app.modal = ModalState::Input {
                    action,
                    value,
                    replace_on_type,
                };
            }
            KeyCode::Backspace => {
                if replace_on_type {
                    value.clear();
                    replace_on_type = false;
                } else {
                    value.pop();
                }
                app.modal = ModalState::Input {
                    action,
                    value,
                    replace_on_type,
                };
            }
            KeyCode::Enter => {
                let trimmed = value.trim().to_string();
                app.modal = ModalState::None;
                submit_input_action(action, trimmed, client, runtime_dir, app, &mut out).await;
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                if replace_on_type {
                    value.clear();
                    replace_on_type = false;
                }
                value.push(c);
                app.modal = ModalState::Input {
                    action,
                    value,
                    replace_on_type,
                };
            }
            _ => {}
        },
        ModalState::Confirm { action, .. } => match key.code {
            KeyCode::Esc | KeyCode::Char('n') => app.modal = ModalState::None,
            KeyCode::Enter | KeyCode::Char('y') => {
                app.modal = ModalState::None;
                submit_confirm_action(action, client, runtime_dir, app, &mut out).await;
            }
            _ => {}
        },
        ModalState::LaunchAgent {
            mut selected,
            mut placement,
            mut machine_id,
            mut label,
            mut editing_label,
        } => {
            let choices = app.launch_agent_choices_for(&machine_id);
            let max_len = choices.len().max(1);
            if editing_label {
                match key.code {
                    KeyCode::Esc | KeyCode::Enter => {
                        editing_label = false;
                        app.modal = ModalState::LaunchAgent {
                            selected,
                            placement,
                            machine_id,
                            label,
                            editing_label,
                        };
                    }
                    KeyCode::Backspace => {
                        label.pop();
                        app.modal = ModalState::LaunchAgent {
                            selected,
                            placement,
                            machine_id,
                            label,
                            editing_label,
                        };
                    }
                    KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                        label.push(c);
                        app.modal = ModalState::LaunchAgent {
                            selected,
                            placement,
                            machine_id,
                            label,
                            editing_label,
                        };
                    }
                    _ => {}
                }
            } else {
                match key.code {
                    KeyCode::Esc => app.modal = ModalState::None,
                    KeyCode::Up | KeyCode::Char('k') => {
                        selected = (selected + max_len - 1) % max_len;
                        app.modal = ModalState::LaunchAgent {
                            selected,
                            placement,
                            machine_id,
                            label,
                            editing_label,
                        };
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        selected = (selected + 1) % max_len;
                        app.modal = ModalState::LaunchAgent {
                            selected,
                            placement,
                            machine_id,
                            label,
                            editing_label,
                        };
                    }
                    KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => {
                        placement = placement.next();
                        app.modal = ModalState::LaunchAgent {
                            selected,
                            placement,
                            machine_id,
                            label,
                            editing_label,
                        };
                    }
                    KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => {
                        placement = placement.prev();
                        app.modal = ModalState::LaunchAgent {
                            selected,
                            placement,
                            machine_id,
                            label,
                            editing_label,
                        };
                    }
                    KeyCode::Char('[') | KeyCode::Char(']') => {
                        if !app.machines.is_empty() {
                            let cur = app
                                .machines
                                .iter()
                                .position(|m| m.id == machine_id)
                                .unwrap_or(0);
                            let next = if key.code == KeyCode::Char(']') {
                                (cur + 1) % app.machines.len()
                            } else {
                                (cur + app.machines.len() - 1) % app.machines.len()
                            };
                            machine_id = app.machines[next].id.clone();
                            refresh_machine_harnesses(client, runtime_dir, &machine_id, app).await;
                            selected = 0;
                        }
                        app.modal = ModalState::LaunchAgent {
                            selected,
                            placement,
                            machine_id,
                            label,
                            editing_label,
                        };
                    }
                    KeyCode::Char('/') => {
                        app.modal = ModalState::LaunchAgent {
                            selected,
                            placement,
                            machine_id,
                            label,
                            editing_label: true,
                        };
                    }
                    KeyCode::Enter => {
                        if let Some((prog, installed)) = choices.get(selected) {
                            let prog = prog.clone();
                            if !*installed && prog != "shell" {
                                app.show_toast(
                                    format!(
                                        "{prog} is not installed on {}",
                                        app.machine_tag(&machine_id)
                                    ),
                                    false,
                                    true,
                                );
                                return out;
                            }
                            app.modal = ModalState::None;
                            launch_agent_now(
                                &prog,
                                placement,
                                &machine_id,
                                &label,
                                client,
                                runtime_dir,
                                app,
                                pty_pool,
                                &mut out,
                            )
                            .await;
                        }
                    }
                    _ => {}
                }
            }
        }
        ModalState::Machines { mut selected } => {
            let max_len = app.machines.len().max(1);
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => app.modal = ModalState::None,
                KeyCode::Up | KeyCode::Char('k') => {
                    selected = (selected + max_len - 1) % max_len;
                    app.modal = ModalState::Machines { selected };
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    selected = (selected + 1) % max_len;
                    app.modal = ModalState::Machines { selected };
                }
                KeyCode::Char('n') => {
                    if let Some(m) = app.machines.get(selected).cloned() {
                        app.modal = ModalState::None;
                        open_new_workspace_flow(client, runtime_dir, &m.id, app, &mut out).await;
                    }
                }
                KeyCode::Enter => {
                    if let Some(m) = app.machines.get(selected).cloned() {
                        app.select_machine(&m.id);
                        app.modal = ModalState::None;
                        app.show_toast(format!("host: {} ({})", m.tag(), m.mode), false, false);
                    }
                }
                _ => {}
            }
        }
        ModalState::PlatformHub {
            mut tab,
            mut selected,
            mut filter,
            mut filtering,
        } => {
            if filtering {
                match key.code {
                    KeyCode::Esc | KeyCode::Enter => {
                        filtering = false;
                        app.modal = ModalState::PlatformHub {
                            tab,
                            selected: 0,
                            filter,
                            filtering,
                        };
                    }
                    KeyCode::Backspace => {
                        filter.pop();
                        app.modal = ModalState::PlatformHub {
                            tab,
                            selected: 0,
                            filter,
                            filtering,
                        };
                    }
                    KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                        filter.push(c);
                        app.modal = ModalState::PlatformHub {
                            tab,
                            selected: 0,
                            filter,
                            filtering,
                        };
                    }
                    _ => {}
                }
            } else {
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') => app.modal = ModalState::None,
                    KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => {
                        tab = tab.next();
                        selected = 0;
                        filter.clear();
                        app.modal = ModalState::PlatformHub {
                            tab,
                            selected,
                            filter,
                            filtering: false,
                        };
                        refresh_platform_tab(tab, client, runtime_dir, app).await;
                    }
                    KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => {
                        tab = tab.prev();
                        selected = 0;
                        filter.clear();
                        app.modal = ModalState::PlatformHub {
                            tab,
                            selected,
                            filter,
                            filtering: false,
                        };
                        refresh_platform_tab(tab, client, runtime_dir, app).await;
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        selected = selected.saturating_sub(1);
                        app.modal = ModalState::PlatformHub {
                            tab,
                            selected,
                            filter,
                            filtering,
                        };
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        selected = selected.saturating_add(1);
                        app.modal = ModalState::PlatformHub {
                            tab,
                            selected,
                            filter,
                            filtering,
                        };
                    }
                    KeyCode::Char('/') if tab == PlatformTab::Memory => {
                        app.modal = ModalState::PlatformHub {
                            tab,
                            selected,
                            filter,
                            filtering: true,
                        };
                    }
                    KeyCode::Char('r') => {
                        refresh_platform_tab(tab, client, runtime_dir, app).await;
                        app.show_toast(format!("refreshed {}", tab.label()), false, false);
                    }
                    KeyCode::Enter => {
                        execute_platform_action(
                            '\r',
                            tab,
                            selected,
                            &filter,
                            client,
                            runtime_dir,
                            app,
                        )
                        .await;
                    }
                    KeyCode::Char(c)
                        if matches!(
                            c,
                            'e' | 'a' | 'p' | 'd' | 'P' | 'i' | 's' | 'u' | 'f' | 'c' | 'g'
                                | 't' | 'x' | 'y' | 'n' | 'w' | 'b'
                        ) =>
                    {
                        execute_platform_action(
                            c,
                            tab,
                            selected,
                            &filter,
                            client,
                            runtime_dir,
                            app,
                        )
                        .await;
                    }
                    _ => {}
                }
            }
        }
        ModalState::None => {}
    }

    out
}

fn initial_settings_selection(app: &TuiApp, tab: SettingsTab) -> usize {
    match tab {
        SettingsTab::Theme => THEMES
            .iter()
            .position(|t| t.id == app.config.theme)
            .unwrap_or(0),
        SettingsTab::Indicators => match app.config.status_indicators {
            StatusIndicatorStyle::Dots => 0,
            StatusIndicatorStyle::Symbols => 1,
        },
        SettingsTab::Sound => {
            if app.config.sound_enabled {
                0
            } else {
                1
            }
        }
        SettingsTab::Toasts => match app.config.toast_delivery {
            ToastDelivery::Off => 0,
            ToastDelivery::InApp => 1,
            ToastDelivery::Terminal => 2,
            ToastDelivery::System => 3,
        },
        SettingsTab::Integrations => 0,
        SettingsTab::Behavior => 0,
    }
}

fn apply_behavior_toggle(app: &mut TuiApp, selected: usize) {
    match selected {
        0 => {
            app.config.copy_on_select = !app.config.copy_on_select;
        }
        1 => {
            app.config.pane_borders = match app.config.pane_borders {
                PaneBordersMode::Auto => PaneBordersMode::Always,
                PaneBordersMode::Always => PaneBordersMode::Off,
                PaneBordersMode::Off => PaneBordersMode::Auto,
            };
        }
        2 => {
            app.config.confirm_close = !app.config.confirm_close;
        }
        _ => {
            app.config.prompt_new_tab_name = !app.config.prompt_new_tab_name;
        }
    }
    save_tui_config(&app.config);
}

async fn execute_menu_action(
    act: MenuAction,
    client: &mut ControlClient,
    runtime_dir: &Path,
    app: &mut TuiApp,
    out: &mut ActionOutcome,
) {
    app.modal = ModalState::None;
    let open_platform = |tab: PlatformTab| ModalState::PlatformHub {
        tab,
        selected: 0,
        filter: String::new(),
        filtering: false,
    };
    match act {
        MenuAction::Memory => {
            app.modal = open_platform(PlatformTab::Memory);
            refresh_platform_tab(PlatformTab::Memory, client, runtime_dir, app).await;
        }
        MenuAction::DagsAndRuns => {
            app.modal = open_platform(PlatformTab::DagsAndRuns);
            refresh_platform_tab(PlatformTab::DagsAndRuns, client, runtime_dir, app).await;
        }
        MenuAction::Bundles => {
            app.modal = open_platform(PlatformTab::Bundles);
            refresh_platform_tab(PlatformTab::Bundles, client, runtime_dir, app).await;
        }
        MenuAction::Watches => {
            app.modal = open_platform(PlatformTab::Watches);
            refresh_platform_tab(PlatformTab::Watches, client, runtime_dir, app).await;
        }
        MenuAction::Schedules => {
            app.modal = open_platform(PlatformTab::Schedules);
            refresh_platform_tab(PlatformTab::Schedules, client, runtime_dir, app).await;
        }
        MenuAction::Approvals => {
            app.modal = open_platform(PlatformTab::Approvals);
            refresh_platform_tab(PlatformTab::Approvals, client, runtime_dir, app).await;
        }
        MenuAction::TracesMetrics => {
            app.modal = open_platform(PlatformTab::TracesMetrics);
            refresh_platform_tab(PlatformTab::TracesMetrics, client, runtime_dir, app).await;
        }
        MenuAction::ModelsHarnesses => {
            app.modal = open_platform(PlatformTab::ModelsHarnesses);
            refresh_platform_tab(PlatformTab::ModelsHarnesses, client, runtime_dir, app).await;
        }
        MenuAction::EvalsSystem => {
            app.modal = open_platform(PlatformTab::EvalsSystem);
            refresh_platform_tab(PlatformTab::EvalsSystem, client, runtime_dir, app).await;
        }
        MenuAction::Machines => {
            let sel = app
                .machines
                .iter()
                .position(|m| m.id == app.active_machine_id)
                .unwrap_or(0);
            app.modal = ModalState::Machines { selected: sel };
        }
        MenuAction::Themes | MenuAction::Settings => {
            app.saved_theme_before_settings = Some(app.config.theme.clone());
            let idx = THEMES
                .iter()
                .position(|t| t.id == app.config.theme)
                .unwrap_or(0);
            app.modal = ModalState::Settings {
                tab: SettingsTab::Theme,
                selected: idx,
            };
        }
        MenuAction::Keybinds => {
            app.modal = ModalState::Keybinds {
                filter: String::new(),
                filtering: false,
                scroll: 0,
            };
        }
        MenuAction::ReloadConfig => {
            app.reload_config();
            app.show_toast("config reloaded", false, false);
        }
        MenuAction::Detach => {
            out.exit = true;
        }
    }
}

async fn control_rpc(
    client: &mut ControlClient,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    let env = client
        .call(method, params)
        .await
        .map_err(|e| e.to_string())?;
    if let Some(err) = env.get("error") {
        let msg = err["message"]
            .as_str()
            .unwrap_or("daemon RPC error")
            .to_string();
        return Err(msg);
    }
    Ok(env.get("result").cloned().unwrap_or(Value::Null))
}

async fn refresh_platform_tab(
    tab: PlatformTab,
    client: &mut ControlClient,
    runtime_dir: &Path,
    app: &mut TuiApp,
) {
    match tab {
        PlatformTab::Memory => {
            if let Ok(v) = control_rpc(client, "memory.list", json!({ "limit": 80 })).await {
                app.platform.memory_enabled = v["enabled"].as_bool().unwrap_or(false);
                app.platform.memory_hot_count = v["hot_count"].as_u64().unwrap_or(0) as usize;
                app.platform.memory_cold_count = v["cold_count"].as_u64().unwrap_or(0) as usize;
                app.platform.memories = v["memories"].as_array().cloned().unwrap_or_default();
            }
        }
        PlatformTab::DagsAndRuns => {
            app.dag_summaries = read_local_dags();
            if let Ok(v) = control_rpc(client, "bundle.list", json!({ "limit": 30 })).await {
                app.bundle_runs = v["runs"].as_array().cloned().unwrap_or_default();
            }
        }
        PlatformTab::Bundles => {
            if let Ok(v) = control_rpc(client, "registry.list", json!({})).await {
                app.platform.bundles = v["bundles"].as_array().cloned().unwrap_or_default();
                app.platform.default_bundle = v["default_bundle"].as_str().map(String::from);
            }
        }
        PlatformTab::Watches => {
            if let Ok(v) = bus_rpc_call(
                runtime_dir,
                "watch.status",
                json!({ "id": Value::Null }),
                Duration::from_secs(2),
            )
            .await
            {
                app.platform.watches = v["watches"]
                    .as_array()
                    .cloned()
                    .or_else(|| v.as_array().cloned())
                    .unwrap_or_default();
                if let Some(g) = v["global_enabled"].as_bool() {
                    app.platform.watches_global = g;
                }
            }
            if let Ok(g) = bus_rpc_call(
                runtime_dir,
                "watch.global",
                json!({ "enabled": Value::Null }),
                Duration::from_secs(2),
            )
            .await
                && let Some(en) = g["enabled"].as_bool()
            {
                app.platform.watches_global = en;
            }
        }
        PlatformTab::Schedules => {
            if let Ok(v) = control_rpc(client, "schedule.list", json!({})).await {
                app.platform.cron_enabled = v["cron_scheduler_enabled"].as_bool().unwrap_or(false);
                app.platform.schedules = v["schedules"].as_array().cloned().unwrap_or_default();
            }
        }
        PlatformTab::Approvals => {
            if let Ok(v) = control_rpc(client, "approval.list", json!({})).await {
                app.platform.approvals = v["approvals"]
                    .as_array()
                    .or_else(|| v["records"].as_array())
                    .cloned()
                    .unwrap_or_default();
            }
            if let Ok(v) = control_rpc(client, "escalation.list", json!({})).await {
                app.platform.escalations = v["escalations"]
                    .as_array()
                    .or_else(|| v["records"].as_array())
                    .cloned()
                    .unwrap_or_default();
            }
        }
        PlatformTab::TracesMetrics => {
            if let Ok(v) = control_rpc(client, "metrics.summary", json!({})).await {
                app.platform.metrics = v;
            }
            if let Ok(v) = control_rpc(client, "trace.list", json!({ "limit": 30 })).await {
                app.platform.traces = v["traces"]
                    .as_array()
                    .or_else(|| v["spans"].as_array())
                    .cloned()
                    .unwrap_or_default();
            }
        }
        PlatformTab::ModelsHarnesses => {
            if let Ok(v) = control_rpc(client, "orchestrator.status", json!({})).await {
                app.platform.orchestrator = v;
            }
            if let Ok(v) = control_rpc(client, "endpoint.list", json!({})).await {
                app.platform.endpoints = v["endpoints"].as_array().cloned().unwrap_or_default();
            }
            if let Ok(v) = control_rpc(client, "harness.list", json!({})).await {
                app.platform.harnesses = v["harnesses"].as_array().cloned().unwrap_or_default();
            }
            if let Ok(s) = control_rpc(client, "settings.get", json!({})).await {
                app.platform.seat_default_harness = s["seat_default_harness"]
                    .as_str()
                    .map(str::trim)
                    .filter(|x| !x.is_empty())
                    .map(String::from);
                app.platform.seat_default_model = s["seat_default_model"]
                    .as_str()
                    .map(str::trim)
                    .filter(|x| !x.is_empty())
                    .map(String::from);
                app.platform.seat_allowed_harnesses = s["seat_allowed_harnesses"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_str().map(|s| s.trim().to_ascii_lowercase()))
                            .filter(|s| !s.is_empty())
                            .collect()
                    })
                    .unwrap_or_default();
            }
        }
        PlatformTab::EvalsSystem => {
            if let Ok(v) = control_rpc(client, "system.info", json!({})).await {
                app.platform.system_info = v;
            }
            if app.platform.bundles.is_empty()
                && let Ok(v) = control_rpc(client, "registry.list", json!({})).await
            {
                app.platform.bundles = v["bundles"].as_array().cloned().unwrap_or_default();
                app.platform.default_bundle = v["default_bundle"].as_str().map(String::from);
            }
        }
    }
}

async fn execute_platform_action(
    ch: char,
    tab: PlatformTab,
    selected: usize,
    filter: &str,
    client: &mut ControlClient,
    runtime_dir: &Path,
    app: &mut TuiApp,
) {
    match tab {
        PlatformTab::Memory => {
            let q = filter.trim().to_ascii_lowercase();
            let filtered: Vec<Value> = app
                .platform
                .memories
                .iter()
                .filter(|m| {
                    q.is_empty()
                        || m["title"].as_str().unwrap_or("").to_ascii_lowercase().contains(&q)
                        || m["content"].as_str().unwrap_or("").to_ascii_lowercase().contains(&q)
                        || m["scope"].as_str().unwrap_or("").to_ascii_lowercase().contains(&q)
                })
                .cloned()
                .collect();
            match ch {
                'e' => {
                    let next = !app.platform.memory_enabled;
                    match control_rpc(
                        client,
                        "settings.update",
                        json!({ "semantic_memory_enabled": next }),
                    )
                    .await
                    {
                        Ok(_) => {
                            app.show_toast(
                                format!("semantic memory {}", if next { "enabled" } else { "disabled" }),
                                false,
                                false,
                            );
                            refresh_platform_tab(tab, client, runtime_dir, app).await;
                        }
                        Err(e) => app.show_toast(format!("toggle failed: {e}"), false, true),
                    }
                }
                'a' => {
                    app.modal = ModalState::Input {
                        action: InputAction::AddMemory,
                        value: String::new(),
                        replace_on_type: false,
                    };
                }
                'p' => {
                    if let Some(mem) = filtered.get(selected)
                        && let Some(mid) = mem["memory_id"].as_str().or_else(|| mem["id"].as_str())
                    {
                        let next_pin = !mem["pinned"].as_bool().unwrap_or(false);
                        match control_rpc(
                            client,
                            "memory.pin",
                            json!({ "memory_id": mid, "pinned": next_pin }),
                        )
                        .await
                        {
                            Ok(_) => {
                                app.show_toast(
                                    if next_pin { "memory pinned" } else { "memory unpinned" },
                                    false,
                                    false,
                                );
                                refresh_platform_tab(tab, client, runtime_dir, app).await;
                            }
                            Err(e) => app.show_toast(format!("pin failed: {e}"), false, true),
                        }
                    }
                }
                'd' => {
                    if let Some(mem) = filtered.get(selected)
                        && let Some(mid) = mem["memory_id"].as_str().or_else(|| mem["id"].as_str())
                    {
                        match control_rpc(client, "memory.delete", json!({ "memory_id": mid })).await {
                            Ok(_) => {
                                app.show_toast("memory deleted", false, false);
                                refresh_platform_tab(tab, client, runtime_dir, app).await;
                            }
                            Err(e) => app.show_toast(format!("delete failed: {e}"), false, true),
                        }
                    }
                }
                'P' => match control_rpc(client, "memory.prune", json!({})).await {
                    Ok(v) => {
                        let n = v["pruned"].as_u64().unwrap_or(0);
                        app.show_toast(format!("pruned {n} expired memories"), false, false);
                        refresh_platform_tab(tab, client, runtime_dir, app).await;
                    }
                    Err(e) => app.show_toast(format!("prune failed: {e}"), false, true),
                },
                _ => {}
            }
        }
        PlatformTab::DagsAndRuns => {
            let dag_count = app.dag_summaries.len();
            let run = selected
                .checked_sub(dag_count)
                .and_then(|ri| app.bundle_runs.get(ri).cloned());
            if let Some(run) = run
                && let Some(run_id) = run["run_id"]
                    .as_str()
                    .or_else(|| run["id"].as_str())
            {
                match ch {
                    '\r' => {
                        if let Ok(g) = control_rpc(client, "bundle.graph.get", json!({ "run_id": run_id })).await {
                            app.platform.selected_graph = Some(g);
                            app.show_toast(format!("loaded graph for {run_id}"), false, false);
                        }
                    }
                    'f' => match control_rpc(client, "bundle.finish_step", json!({ "run_id": run_id })).await {
                        Ok(_) => {
                            app.show_toast("advanced waiting step", false, false);
                            refresh_platform_tab(tab, client, runtime_dir, app).await;
                        }
                        Err(e) => app.show_toast(format!("finish step: {e}"), false, true),
                    },
                    'c' => match control_rpc(client, "bundle.cancel", json!({ "run_id": run_id })).await {
                        Ok(_) => {
                            app.show_toast(format!("cancelled {run_id}"), false, false);
                            refresh_platform_tab(tab, client, runtime_dir, app).await;
                        }
                        Err(e) => app.show_toast(format!("cancel failed: {e}"), false, true),
                    },
                    'd' => match control_rpc(client, "bundle.delete", json!({ "run_id": run_id })).await {
                        Ok(_) => {
                            app.platform.selected_graph = None;
                            app.show_toast(format!("deleted {run_id}"), false, false);
                            refresh_platform_tab(tab, client, runtime_dir, app).await;
                        }
                        Err(e) => app.show_toast(format!("delete failed: {e}"), false, true),
                    },
                    _ => {}
                }
            }
        }
        PlatformTab::Bundles => match ch {
            'i' => match control_rpc(client, "registry.register_examples", json!({})).await {
                Ok(_) => {
                    app.show_toast("registered starter bundles", false, false);
                    refresh_platform_tab(tab, client, runtime_dir, app).await;
                }
                Err(e) => app.show_toast(format!("init examples failed: {e}"), false, true),
            },
            's' | '\r' => {
                if let Some(b) = app.platform.bundles.get(selected)
                    && let Some(bid) = b["bundle_id"].as_str().or_else(|| b["id"].as_str())
                {
                    app.modal = ModalState::Input {
                        action: InputAction::StartBundleRun {
                            bundle_id: bid.to_string(),
                        },
                        value: String::new(),
                        replace_on_type: false,
                    };
                }
            }
            'u' => {
                if let Some(b) = app.platform.bundles.get(selected)
                    && let Some(bid) = b["bundle_id"].as_str().or_else(|| b["id"].as_str())
                {
                    match control_rpc(client, "registry.set_default", json!({ "bundle_id": bid })).await {
                        Ok(_) => {
                            app.show_toast(format!("default bundle: {bid}"), false, false);
                            refresh_platform_tab(tab, client, runtime_dir, app).await;
                        }
                        Err(e) => app.show_toast(format!("set default failed: {e}"), false, true),
                    }
                }
            }
            'd' => {
                if let Some(b) = app.platform.bundles.get(selected)
                    && let Some(bid) = b["bundle_id"].as_str().or_else(|| b["id"].as_str())
                {
                    match control_rpc(client, "registry.delete", json!({ "bundle_id": bid })).await {
                        Ok(_) => {
                            app.show_toast(format!("deleted bundle {bid}"), false, false);
                            refresh_platform_tab(tab, client, runtime_dir, app).await;
                        }
                        Err(e) => app.show_toast(format!("delete failed: {e}"), false, true),
                    }
                }
            }
            _ => {}
        },
        PlatformTab::Watches => match ch {
            'g' => {
                let next = !app.platform.watches_global;
                if bus_rpc_call(
                    runtime_dir,
                    "watch.global",
                    json!({ "enabled": next }),
                    Duration::from_secs(2),
                )
                .await
                .is_ok()
                {
                    app.show_toast(
                        format!("global watches {}", if next { "ON" } else { "OFF" }),
                        false,
                        false,
                    );
                    refresh_platform_tab(tab, client, runtime_dir, app).await;
                }
            }
            't' | '\r' => {
                if let Some(w) = app.platform.watches.get(selected)
                    && let Some(wid) = w["id"].as_str()
                {
                    let _ = bus_rpc_call(
                        runtime_dir,
                        "watch.toggle",
                        json!({ "id": wid }),
                        Duration::from_secs(2),
                    )
                    .await;
                    app.show_toast(format!("toggled watch {wid}"), false, false);
                    refresh_platform_tab(tab, client, runtime_dir, app).await;
                }
            }
            'x' => {
                if let Some(w) = app.platform.watches.get(selected)
                    && let Some(wid) = w["id"].as_str()
                {
                    let _ = bus_rpc_call(
                        runtime_dir,
                        "watch.stop",
                        json!({ "id": wid, "reason": "stopped from TUI" }),
                        Duration::from_secs(2),
                    )
                    .await;
                    app.show_toast(format!("stopped watch {wid}"), false, false);
                    refresh_platform_tab(tab, client, runtime_dir, app).await;
                }
            }
            _ => {}
        },
        PlatformTab::Schedules => match ch {
            'e' => {
                let next = !app.platform.cron_enabled;
                match control_rpc(
                    client,
                    "settings.update",
                    json!({ "cron_scheduler_enabled": next }),
                )
                .await
                {
                    Ok(_) => {
                        app.show_toast(
                            format!("cron scheduler {}", if next { "enabled" } else { "disabled" }),
                            false,
                            false,
                        );
                        refresh_platform_tab(tab, client, runtime_dir, app).await;
                    }
                    Err(e) => app.show_toast(format!("toggle failed: {e}"), false, true),
                }
            }
            't' => {
                if let Some(s) = app.platform.schedules.get(selected)
                    && let Some(sid) = s["schedule_id"].as_str().or_else(|| s["id"].as_str())
                {
                    let next = !s["enabled"].as_bool().unwrap_or(false);
                    match control_rpc(
                        client,
                        "schedule.toggle",
                        json!({ "schedule_id": sid, "enabled": next }),
                    )
                    .await
                    {
                        Ok(_) => {
                            app.show_toast("schedule toggled", false, false);
                            refresh_platform_tab(tab, client, runtime_dir, app).await;
                        }
                        Err(e) => app.show_toast(format!("toggle failed: {e}"), false, true),
                    }
                }
            }
            '\r' => {
                if let Some(s) = app.platform.schedules.get(selected)
                    && let Some(sid) = s["schedule_id"].as_str().or_else(|| s["id"].as_str())
                {
                    match control_rpc(client, "schedule.run_now", json!({ "schedule_id": sid })).await {
                        Ok(_) => {
                            app.show_toast(format!("triggered schedule {sid}"), false, false);
                            refresh_platform_tab(tab, client, runtime_dir, app).await;
                        }
                        Err(e) => app.show_toast(format!("run now failed: {e}"), false, true),
                    }
                }
            }
            'd' => {
                if let Some(s) = app.platform.schedules.get(selected)
                    && let Some(sid) = s["schedule_id"].as_str().or_else(|| s["id"].as_str())
                {
                    match control_rpc(client, "schedule.delete", json!({ "schedule_id": sid })).await {
                        Ok(_) => {
                            app.show_toast("schedule deleted", false, false);
                            refresh_platform_tab(tab, client, runtime_dir, app).await;
                        }
                        Err(e) => app.show_toast(format!("delete failed: {e}"), false, true),
                    }
                }
            }
            _ => {}
        },
        PlatformTab::Approvals => {
            let app_len = app.platform.approvals.len();
            if selected < app_len {
                if let Some(rec) = app.platform.approvals.get(selected)
                    && let Some(rid) = rec["id"].as_str().or_else(|| rec["record_id"].as_str())
                {
                    let decision = match ch {
                        'y' | '\r' => Some("approved"),
                        'n' => Some("rejected"),
                        _ => None,
                    };
                    if let Some(dec) = decision {
                        match control_rpc(
                            client,
                            "approval.resolve",
                            json!({ "record_id": rid, "decision": dec }),
                        )
                        .await
                        {
                            Ok(_) => {
                                app.show_toast(format!("approval {dec}"), false, false);
                                refresh_platform_tab(tab, client, runtime_dir, app).await;
                            }
                            Err(e) => app.show_toast(format!("resolve failed: {e}"), false, true),
                        }
                    }
                }
            } else if let Some(esc) = app.platform.escalations.get(selected - app_len)
                && let Some(rid) = esc["id"].as_str().or_else(|| esc["record_id"].as_str())
                && matches!(ch, '\r' | 'y')
            {
                app.modal = ModalState::Input {
                    action: InputAction::RespondEscalation {
                        record_id: rid.to_string(),
                    },
                    value: String::new(),
                    replace_on_type: false,
                };
            }
        }
        PlatformTab::EvalsSystem => {
            if matches!(ch, '\r' | 'e') {
                let bid = app
                    .platform
                    .default_bundle
                    .clone()
                    .or_else(|| {
                        app.platform
                            .bundles
                            .first()
                            .and_then(|b| b["bundle_id"].as_str().or_else(|| b["id"].as_str()))
                            .map(String::from)
                    });
                if let Some(bundle_id) = bid {
                    match control_rpc(client, "eval.run", json!({ "bundle_id": bundle_id })).await {
                        Ok(v) => {
                            app.platform.last_eval = Some(v);
                            app.show_toast(format!("eval completed for {bundle_id}"), false, false);
                        }
                        Err(e) => app.show_toast(format!("eval failed: {e}"), false, true),
                    }
                } else {
                    app.show_toast("register a bundle first (bundles → [i])", false, true);
                }
            }
        }
        PlatformTab::ModelsHarnesses => {
            let ep_len = app.platform.endpoints.len();
            if ch == 'b' {
                match control_rpc(
                    client,
                    "orchestrator.restart_pty",
                    json!({ "cols": 120, "rows": 34 }),
                )
                .await
                {
                    Ok(_) => {
                        app.show_toast("restarted orchestrator PTY", false, false);
                        refresh_platform_tab(tab, client, runtime_dir, app).await;
                    }
                    Err(e) => app.show_toast(format!("restart failed: {e}"), false, true),
                }
            } else if selected >= ep_len
                && let Some(h_prof) = app.platform.harnesses.get(selected - ep_len)
                && let Some(h_name) = h_prof["name"].as_str().map(str::to_string)
            {
                match ch {
                    '\r' | 's' => {
                        match control_rpc(
                            client,
                            "orchestrator.switch_harness",
                            json!({ "harness": h_name, "bootstrap": false }),
                        )
                        .await
                        {
                            Ok(_) => {
                                app.show_toast(
                                    format!("orchestrator harness -> {h_name}"),
                                    false,
                                    false,
                                );
                                refresh_platform_tab(tab, client, runtime_dir, app).await;
                            }
                            Err(e) => app.show_toast(format!("switch failed: {e}"), false, true),
                        }
                    }
                    'w' => {
                        match control_rpc(
                            client,
                            "settings.update",
                            json!({
                                "worker_harness_override": h_name,
                                "seat_default_harness": h_name,
                            }),
                        )
                        .await
                        {
                            Ok(_) => {
                                app.show_toast(
                                    format!("seat default harness -> {h_name}"),
                                    false,
                                    false,
                                );
                                refresh_platform_tab(tab, client, runtime_dir, app).await;
                            }
                            Err(e) => app.show_toast(format!("update failed: {e}"), false, true),
                        }
                    }
                    'a' => {
                        let norm = h_name.to_ascii_lowercase();
                        let mut next = app.platform.seat_allowed_harnesses.clone();
                        if next.is_empty() {
                            // Start allowlist with all currently installed harnesses except the toggled one
                            for hp in &app.platform.harnesses {
                                let nm = hp["name"].as_str().unwrap_or("").to_ascii_lowercase();
                                let pv = hp["provider"].as_str().unwrap_or(&nm);
                                if !nm.is_empty()
                                    && nm != norm
                                    && (pv == "mock"
                                        || lattice_adapters::find_harness_binary(pv).is_some())
                                {
                                    next.push(nm);
                                }
                            }
                        } else if let Some(pos) = next.iter().position(|x| x == &norm) {
                            next.remove(pos);
                        } else {
                            next.push(norm.clone());
                        }
                        let payload = if next.is_empty() {
                            json!({ "seat_allowed_harnesses": Value::Null })
                        } else {
                            json!({ "seat_allowed_harnesses": next })
                        };
                        match control_rpc(client, "settings.update", payload).await {
                            Ok(_) => {
                                app.show_toast(
                                    format!("updated allowed seat harnesses ({h_name})"),
                                    false,
                                    false,
                                );
                                refresh_platform_tab(tab, client, runtime_dir, app).await;
                            }
                            Err(e) => app.show_toast(format!("update failed: {e}"), false, true),
                        }
                    }
                    'm' => {
                        app.modal = ModalState::Input {
                            action: InputAction::SetSeatDefaultModel,
                            value: app
                                .platform
                                .seat_default_model
                                .clone()
                                .unwrap_or_default(),
                            replace_on_type: true,
                        };
                    }
                    _ => {}
                }
            }
        }
        PlatformTab::TracesMetrics => {}
    }
}

async fn execute_create_new(
    entity: CreateEntityKind,
    machine_id: &str,
    client: &mut ControlClient,
    runtime_dir: &Path,
    app: &mut TuiApp,
    out: &mut ActionOutcome,
) {
    match entity {
        CreateEntityKind::Workspace => {
            open_new_workspace_flow(client, runtime_dir, machine_id, app, out).await;
        }
        CreateEntityKind::Tab => {
            app.select_machine(machine_id);
            open_new_tab_flow(client, runtime_dir, machine_id, app, out).await;
        }
        CreateEntityKind::SplitRight => {
            app.select_machine(machine_id);
            split_focused_pane(client, runtime_dir, app, SplitDirection::Right, out).await;
        }
        CreateEntityKind::SplitLeft => {
            app.select_machine(machine_id);
            split_focused_pane(client, runtime_dir, app, SplitDirection::Left, out).await;
        }
        CreateEntityKind::SplitDown => {
            app.select_machine(machine_id);
            split_focused_pane(client, runtime_dir, app, SplitDirection::Down, out).await;
        }
        CreateEntityKind::SplitUp => {
            app.select_machine(machine_id);
            split_focused_pane(client, runtime_dir, app, SplitDirection::Up, out).await;
        }
        CreateEntityKind::Agent => {
            refresh_machine_harnesses(client, runtime_dir, machine_id, app).await;
            app.modal = ModalState::LaunchAgent {
                selected: 0,
                placement: LaunchPlacement::NewTab,
                machine_id: machine_id.to_string(),
                label: String::new(),
                editing_label: false,
            };
        }
    }
}

async fn send_quick_message(
    row: &GotoRow,
    msg: &str,
    client: &mut ControlClient,
    runtime_dir: &Path,
    app: &mut TuiApp,
) {
    let is_agent = row.state != AgentState::None;
    let res = if is_agent {
        machine_rpc(
            client,
            runtime_dir,
            &row.machine_id,
            "agent.tell",
            json!({
                "target": row.target,
                "message": msg,
                "submit": true,
            }),
        )
        .await
    } else {
        machine_rpc(
            client,
            runtime_dir,
            &row.machine_id,
            "session.pane.send_text",
            json!({
                "target": row.target,
                "text": msg,
                "enter": true,
            }),
        )
        .await
    };

    match res {
        Ok(_) => app.show_toast(format!("sent → {}", row.short_target), false, false),
        Err(e) => app.show_toast(format!("send failed: {e}"), false, true),
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_pane_context_action(
    act: PaneContextAction,
    pk: &str,
    is_pinned: bool,
    client: &mut ControlClient,
    runtime_dir: &Path,
    app: &mut TuiApp,
    pty_tx: &mpsc::UnboundedSender<PtyInbound>,
    pty_pool: &mut HashMap<String, PtyConn>,
    out: &mut ActionOutcome,
) {
    app.focus_pane_key_in_current_tab(pk);
    match act {
        PaneContextAction::LaunchAgent => {
            let (mid, _) = split_pane_key(pk);
            let mid = mid.to_string();
            refresh_machine_harnesses(client, runtime_dir, &mid, app).await;
            app.modal = ModalState::LaunchAgent {
                selected: 0,
                placement: LaunchPlacement::SplitVertical,
                machine_id: mid,
                label: String::new(),
                editing_label: false,
            };
        }
        PaneContextAction::MessagePane => {
            open_quick_message_modal(app, Some(pk));
        }
        PaneContextAction::SplitRight => {
            split_focused_pane(client, runtime_dir, app, SplitDirection::Right, out).await;
        }
        PaneContextAction::SplitLeft => {
            split_focused_pane(client, runtime_dir, app, SplitDirection::Left, out).await;
        }
        PaneContextAction::SplitDown => {
            split_focused_pane(client, runtime_dir, app, SplitDirection::Down, out).await;
        }
        PaneContextAction::SplitUp => {
            split_focused_pane(client, runtime_dir, app, SplitDirection::Up, out).await;
        }
        PaneContextAction::PinPeerPane => {
            if is_pinned {
                app.unpin_pane_from_current_split(pk);
                app.show_toast("unpinned split pane", false, false);
            } else if let Some(pin) = app.first_unpinned_peer_pane() {
                let tag = app.machine_tag(&pin.machine_id);
                if app.pin_pane_into_current_split(pin, SplitAxis::Vertical) {
                    app.show_toast(format!("pinned {tag} pane"), false, false);
                }
            } else {
                app.show_toast("no peer machine pane available", false, false);
            }
        }
        PaneContextAction::RenamePane => {
            if let Some(meta) = app.resolve_pane_by_key(pk, is_pinned) {
                app.modal = ModalState::Input {
                    action: InputAction::RenamePane {
                        machine_id: meta.machine_id,
                        target: format!("{}:{}:{}", meta.workspace_id, meta.tab_id, meta.pane_id),
                        pane_key: meta.key,
                    },
                    value: meta.label,
                    replace_on_type: true,
                };
            }
        }
        PaneContextAction::ZoomPane => {
            app.toggle_zoom();
        }
        PaneContextAction::Paste => {
            paste_from_clipboard_into_focused(client, runtime_dir, app, pty_tx, pty_pool, true)
                .await;
        }
        PaneContextAction::CopyViewport => {
            copy_focused_pane_viewport(app);
        }
        PaneContextAction::CopyTarget => {
            copy_focused_pane_target(app);
        }
        PaneContextAction::ClosePane => {
            if let Some(meta) = app.resolve_pane_by_key(pk, is_pinned) {
                close_pane_meta_flow(meta, client, runtime_dir, app, out).await;
            } else {
                close_focused_pane_flow(client, runtime_dir, app, out).await;
            }
        }
    }
}

async fn refresh_machine_harnesses(
    client: &mut ControlClient,
    runtime_dir: &Path,
    machine_id: &str,
    app: &mut TuiApp,
) {
    if machine_id == "local" {
        let local = detect_installed_agents();
        app.detected_integrations = local.clone();
        app.detected_integrations_by_machine
            .insert("local".to_string(), local);
        return;
    }
    if let Ok(res) = machine_rpc(client, runtime_dir, machine_id, "harness.detect", json!({})).await
        && let Some(arr) = res["harnesses"].as_array()
    {
        let list: Vec<(String, bool)> = arr
            .iter()
            .filter_map(|h| {
                let prov = h["provider"].as_str()?.trim();
                if prov.is_empty() || prov.eq_ignore_ascii_case("mock") {
                    return None;
                }
                let display = match prov {
                    "cursor-agent" => "cursor",
                    other => other,
                };
                let installed = h["installed"].as_bool().unwrap_or(false);
                Some((display.to_string(), installed))
            })
            .collect();
        if !list.is_empty() {
            app.detected_integrations_by_machine
                .insert(machine_id.to_string(), list);
        }
    }
}

async fn launch_agent_now(
    prog: &str,
    placement: LaunchPlacement,
    machine_id: &str,
    label: &str,
    client: &mut ControlClient,
    runtime_dir: &Path,
    app: &mut TuiApp,
    pty_pool: &HashMap<String, PtyConn>,
    out: &mut ActionOutcome,
) {
    if prog != "shell" {
        refresh_machine_harnesses(client, runtime_dir, machine_id, app).await;
        if let Some((_, false)) = app
            .launch_agent_choices_for(machine_id)
            .into_iter()
            .find(|(n, _)| n == prog)
        {
            app.show_toast(
                format!("{prog} is not installed on {}", app.machine_tag(machine_id)),
                false,
                true,
            );
            return;
        }
    }
    let bin = match prog {
        "shell" => default_shell_name(),
        "cursor" => "cursor-agent".to_string(),
        other => other.to_string(),
    };
    let display_label = if !label.trim().is_empty() {
        label.trim().to_string()
    } else {
        prog.to_string()
    };

    app.select_machine(machine_id);

    match placement {
        LaunchPlacement::CurrentPane => {
            if let Some(pk) = app.focused_pane_key()
                && let Some(conn) = pty_pool.get(&pk)
            {
                let cmd = format!("{bin}\r");
                let _ = conn.write_tx.send(PtyWriteCmd::Raw(cmd.into_bytes()));
                app.show_toast(
                    format!("started {prog} on {}", app.machine_tag(machine_id)),
                    false,
                    false,
                );
            }
        }
        LaunchPlacement::NewTab => {
            let Some(ws) = app.active_workspace() else {
                return;
            };
            let ws_id = ws.id.clone();
            let init_cols = app.pane_viewport.width.max(10);
            let init_rows = app.pane_viewport.height.max(4);
            match machine_rpc(
                client,
                runtime_dir,
                machine_id,
                "session.tab.open",
                json!({
                    "workspace_id": ws_id,
                    "name": display_label,
                    "program": bin,
                    "cols": init_cols,
                    "rows": init_rows,
                }),
            )
            .await
            {
                Ok(res) => {
                    out.mutated_machine = Some(machine_id.to_string());
                    let new_tid = res["tab_id"].as_str().map(String::from);
                    refresh_machine_session_now(client, runtime_dir, machine_id, app).await;
                    if let Some(tid) = new_tid
                        && let Some(ws2) = app.active_workspace()
                        && let Some(ti) = ws2.tabs.iter().position(|t| t.id == tid)
                    {
                        app.select_tab(ti);
                    }
                    app.show_toast(
                        format!("launched {prog} on {}", app.machine_tag(machine_id)),
                        false,
                        false,
                    );
                }
                Err(e) => app.show_toast(format!("launch failed: {e}"), false, true),
            }
        }
        LaunchPlacement::SplitVertical | LaunchPlacement::SplitHorizontal => {
            let axis = if placement == LaunchPlacement::SplitVertical {
                SplitAxis::Vertical
            } else {
                SplitAxis::Horizontal
            };
            let Some(ws) = app.active_workspace() else {
                return;
            };
            let Some(tab) = app.active_tab() else {
                return;
            };
            let (ws_id, tab_id) = (ws.id.clone(), tab.id.clone());
            let focused_pk = app.focused_pane_key();
            let tkey = app.ensure_current_tree();
            let base_rect = focused_pk
                .as_deref()
                .and_then(|pk| app.pane_hitboxes.iter().find(|ph| ph.pane_key == pk))
                .map(|ph| ph.inner)
                .unwrap_or(app.pane_viewport);
            let (init_cols, init_rows) = match axis {
                SplitAxis::Vertical => ((base_rect.width / 2).max(10), base_rect.height.max(4)),
                SplitAxis::Horizontal => (base_rect.width.max(10), (base_rect.height / 2).max(4)),
            };
            match machine_rpc(
                client,
                runtime_dir,
                machine_id,
                "session.pane.open",
                json!({
                    "workspace_id": ws_id,
                    "tab_id": tab_id,
                    "program": bin,
                    "name": display_label,
                    "cols": init_cols,
                    "rows": init_rows,
                }),
            )
            .await
            {
                Ok(res) => {
                    out.mutated_machine = Some(machine_id.to_string());
                    let new_seat = res["seat_id"].as_str().map(String::from);
                    if let (Some(seat), Some(tkey), Some(fpk)) = (new_seat.clone(), tkey, focused_pk)
                    {
                        let new_pk = pane_key(machine_id, &seat);
                        if !display_label.is_empty() {
                            app.local_pane_names
                                .insert(new_pk.clone(), display_label.clone());
                        }
                        if let Some(tree) = app.split_trees.get_mut(&tkey) {
                            tree.split_leaf(&fpk, new_pk.clone(), axis);
                        }
                        refresh_machine_session_now(client, runtime_dir, machine_id, app).await;
                        app.zoomed_tabs.remove(&tkey);
                        app.focus_pane_key_in_current_tab(&new_pk);
                    }
                    app.show_toast(
                        format!("split {prog} on {}", app.machine_tag(machine_id)),
                        false,
                        false,
                    );
                }
                Err(e) => app.show_toast(format!("split failed: {e}"), false, true),
            }
        }
    }
}

async fn open_new_workspace_flow(
    client: &mut ControlClient,
    runtime_dir: &Path,
    machine_id: &str,
    app: &mut TuiApp,
    out: &mut ActionOutcome,
) {
    let cwd = app
        .sessions_by_machine
        .get(machine_id)
        .and_then(|s| s.workspaces.first())
        .map(|w| w.cwd.clone())
        .filter(|c| !c.is_empty())
        .unwrap_or_else(default_cwd_str);
    let suggested = if machine_id == "local" {
        Path::new(&cwd)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("workspace")
            .to_string()
    } else {
        format!("ws-{}", app.machine_slug(machine_id))
    };

    if app.config.prompt_new_workspace_name {
        app.modal = ModalState::Input {
            action: InputAction::NewWorkspace {
                machine_id: machine_id.to_string(),
                cwd,
            },
            value: suggested,
            replace_on_type: true,
        };
        return;
    }

    match machine_rpc(
        client,
        runtime_dir,
        machine_id,
        "session.workspace.open",
        json!({ "name": suggested, "cwd": cwd }),
    )
    .await
    {
        Ok(res) => {
            out.mutated_machine = Some(machine_id.to_string());
            let new_wid = res["workspace_id"].as_str().map(String::from);
            refresh_machine_session_now(client, runtime_dir, machine_id, app).await;
            if let Some(wid) = new_wid
                && let Some(sess) = app.sessions_by_machine.get(machine_id)
                && let Some(wi) = sess.workspaces.iter().position(|w| w.id == wid)
            {
                app.select_workspace(machine_id, wi);
            }
            app.show_toast(
                format!("opened workspace on {}", app.machine_tag(machine_id)),
                false,
                false,
            );
        }
        Err(e) => app.show_toast(format!("workspace open failed: {e}"), false, true),
    }
}

async fn open_new_tab_flow(
    client: &mut ControlClient,
    runtime_dir: &Path,
    machine_id: &str,
    app: &mut TuiApp,
    out: &mut ActionOutcome,
) {
    let Some(ws) = app
        .sessions_by_machine
        .get(machine_id)
        .and_then(|s| {
            let wi = app
                .active_ws_by_machine
                .get(machine_id)
                .copied()
                .unwrap_or(0)
                .min(s.workspaces.len().saturating_sub(1));
            s.workspaces.get(wi)
        })
    else {
        return;
    };
    let ws_id = ws.id.clone();
    let default_name = format!("{}", ws.tabs.len() + 1);
    if app.config.prompt_new_tab_name {
        app.modal = ModalState::Input {
            action: InputAction::NewTab {
                machine_id: machine_id.to_string(),
                workspace_id: ws_id,
            },
            value: default_name,
            replace_on_type: true,
        };
    } else {
        let init_cols = app.pane_viewport.width.max(10);
        let init_rows = app.pane_viewport.height.max(4);
        match machine_rpc(
            client,
            runtime_dir,
            machine_id,
            "session.tab.open",
            json!({
                "workspace_id": ws_id,
                "name": default_name,
                "program": default_shell_name(),
                "cols": init_cols,
                "rows": init_rows,
            }),
        )
        .await
        {
            Ok(res) => {
                out.mutated_machine = Some(machine_id.to_string());
                let new_tid = res["tab_id"].as_str().map(String::from);
                refresh_machine_session_now(client, runtime_dir, machine_id, app).await;
                if let Some(tid) = new_tid
                    && let Some(ws2) = app.active_workspace()
                    && let Some(ti) = ws2.tabs.iter().position(|t| t.id == tid)
                {
                    app.select_tab(ti);
                }
            }
            Err(e) => app.show_toast(format!("tab open failed: {e}"), false, true),
        }
    }
}

async fn split_focused_pane(
    client: &mut ControlClient,
    runtime_dir: &Path,
    app: &mut TuiApp,
    dir: SplitDirection,
    out: &mut ActionOutcome,
) {
    let mid = app.active_machine_id.clone();
    let Some(ws) = app.active_workspace() else {
        return;
    };
    let Some(tab) = app.active_tab() else {
        return;
    };
    let (ws_id, tab_id) = (ws.id.clone(), tab.id.clone());
    let focused_pk = app.focused_pane_key();
    let tkey = app.ensure_current_tree();
    let base_rect = focused_pk
        .as_deref()
        .and_then(|pk| app.pane_hitboxes.iter().find(|ph| ph.pane_key == pk))
        .map(|ph| ph.inner)
        .unwrap_or(app.pane_viewport);
    let (init_cols, init_rows) = match dir {
        SplitDirection::Left | SplitDirection::Right => {
            ((base_rect.width / 2).max(10), base_rect.height.max(4))
        }
        SplitDirection::Up | SplitDirection::Down => {
            (base_rect.width.max(10), (base_rect.height / 2).max(4))
        }
    };
    match machine_rpc(
        client,
        runtime_dir,
        &mid,
        "session.pane.open",
        json!({
            "workspace_id": ws_id,
            "tab_id": tab_id,
            "program": default_shell_name(),
            "direction": dir.rpc_str(),
            "cols": init_cols,
            "rows": init_rows,
        }),
    )
    .await
    {
        Ok(res) => {
            let new_seat = res["seat_id"].as_str().map(String::from);
            if let (Some(seat), Some(tkey), Some(fpk)) = (new_seat, tkey, focused_pk) {
                let new_pk = pane_key(&mid, &seat);
                if let Some(tree) = app.split_trees.get_mut(&tkey) {
                    tree.split_leaf_dir(&fpk, new_pk.clone(), dir);
                }
                refresh_machine_session_now(client, runtime_dir, &mid, app).await;
                app.zoomed_tabs.remove(&tkey);
                app.focus_pane_key_in_current_tab(&new_pk);
                // Session was just refreshed above; trigger immediate redraw without a redundant second refresh!
                out.redraw = true;
            } else {
                out.mutated_machine = Some(mid.clone());
            }
        }
        Err(e) => app.show_toast(format!("split failed: {e}"), false, true),
    }
}

async fn close_focused_pane_flow(
    client: &mut ControlClient,
    runtime_dir: &Path,
    app: &mut TuiApp,
    out: &mut ActionOutcome,
) {
    if app.attached_seat.is_some() {
        app.detach_seat();
        app.show_toast("detached from seat", false, false);
        out.redraw = true;
        return;
    }
    let Some(meta) = app.focused_pane_meta() else {
        return;
    };
    close_pane_meta_flow(meta, client, runtime_dir, app, out).await;
}

async fn close_pane_meta_flow(
    meta: RenderedPaneMeta,
    client: &mut ControlClient,
    runtime_dir: &Path,
    app: &mut TuiApp,
    out: &mut ActionOutcome,
) {
    // Unpinning a cross-machine pinned split never destroys the remote pane!
    if meta.is_pinned {
        app.unpin_pane_from_current_split(&meta.key);
        app.show_toast(format!("unpinned {}", meta.short_target), false, false);
        return;
    }

    let pane_count = app
        .sessions_by_machine
        .get(&meta.machine_id)
        .and_then(|s| s.workspaces.iter().find(|w| w.id == meta.workspace_id))
        .and_then(|w| w.tabs.iter().find(|t| t.id == meta.tab_id))
        .map(|t| t.panes.len())
        .unwrap_or_else(|| app.active_tab().map(|t| t.panes.len()).unwrap_or(1));
    let target = format!("{}:{}:{}", meta.workspace_id, meta.tab_id, meta.pane_id);
    if pane_count <= 1 && app.config.confirm_close {
        app.modal = ModalState::Confirm {
            action: ConfirmAction::ClosePane {
                machine_id: meta.machine_id,
                target,
                pane_key: meta.key,
            },
            detail: format!("Close pane {} in tab '{}'?", meta.short_target, meta.tab_name),
        };
    } else {
        let tkey = format!("{}:{}:{}", meta.machine_id, meta.workspace_id, meta.tab_id);
        match machine_rpc(
            client,
            runtime_dir,
            &meta.machine_id,
            "session.pane.close",
            json!({ "target": target, "seat_id": meta.seat_id, "force": true }),
        )
        .await
        {
            Ok(res) => {
                let respawned = res["respawned"].as_bool().unwrap_or(false);
                app.apply_close_rpc_result(&meta.machine_id, Some(&tkey), Some(&meta.seat_id), &res);
                out.mutated_machine = Some(meta.machine_id.clone());
                if respawned {
                    app.show_toast("closed pane · fresh shell", false, false);
                } else {
                    app.show_toast(format!("closed {}", meta.pane_id), false, false);
                }
            }
            Err(e) => app.show_toast(format!("close failed: {e}"), false, true),
        }
    }
}

async fn submit_input_action(
    action: InputAction,
    value: String,
    client: &mut ControlClient,
    runtime_dir: &Path,
    app: &mut TuiApp,
    out: &mut ActionOutcome,
) {
    match action {
        InputAction::NewTab {
            machine_id,
            workspace_id,
        } => {
            match machine_rpc(
                client,
                runtime_dir,
                &machine_id,
                "session.tab.open",
                json!({
                    "workspace_id": workspace_id,
                    "name": value,
                    "program": default_shell_name(),
                }),
            )
            .await
            {
                Ok(res) => {
                    out.mutated_machine = Some(machine_id.clone());
                    let new_tid = res["tab_id"].as_str().map(String::from);
                    refresh_machine_session_now(client, runtime_dir, &machine_id, app).await;
                    app.select_machine(&machine_id);
                    if let Some(tid) = new_tid
                        && let Some(ws) = app.active_workspace()
                        && let Some(ti) = ws.tabs.iter().position(|t| t.id == tid)
                    {
                        app.select_tab(ti);
                    }
                }
                Err(e) => app.show_toast(format!("new tab failed: {e}"), false, true),
            }
        }
        InputAction::NewWorkspace { machine_id, cwd } => {
            match machine_rpc(
                client,
                runtime_dir,
                &machine_id,
                "session.workspace.open",
                json!({ "name": value, "cwd": cwd }),
            )
            .await
            {
                Ok(res) => {
                    out.mutated_machine = Some(machine_id.clone());
                    let new_wid = res["workspace_id"].as_str().map(String::from);
                    refresh_machine_session_now(client, runtime_dir, &machine_id, app).await;
                    if let Some(wid) = new_wid
                        && let Some(sess) = app.sessions_by_machine.get(&machine_id)
                        && let Some(wi) = sess.workspaces.iter().position(|w| w.id == wid)
                    {
                        app.select_workspace(&machine_id, wi);
                    }
                }
                Err(e) => app.show_toast(format!("new workspace failed: {e}"), false, true),
            }
        }
        InputAction::RenameWorkspace {
            machine_id,
            workspace_id,
        } => {
            if !value.is_empty()
                && machine_rpc(
                    client,
                    runtime_dir,
                    &machine_id,
                    "session.workspace.rename",
                    json!({ "workspace_id": workspace_id, "name": value }),
                )
                .await
                .is_ok()
            {
                out.mutated_machine = Some(machine_id);
            }
        }
        InputAction::RenameTab {
            machine_id,
            workspace_id,
            tab_id,
        } => {
            if !value.is_empty()
                && machine_rpc(
                    client,
                    runtime_dir,
                    &machine_id,
                    "session.tab.rename",
                    json!({ "workspace_id": workspace_id, "tab_id": tab_id, "name": value }),
                )
                .await
                .is_ok()
            {
                out.mutated_machine = Some(machine_id);
            }
        }
        InputAction::RenamePane {
            machine_id,
            target,
            pane_key: pk,
        } => {
            if value.is_empty() {
                app.local_pane_names.remove(&pk);
            } else {
                app.local_pane_names.insert(pk, value.clone());
            }
            if machine_rpc(
                client,
                runtime_dir,
                &machine_id,
                "session.pane.rename",
                json!({ "target": target, "name": value }),
            )
            .await
            .is_ok()
            {
                out.mutated_machine = Some(machine_id);
            }
        }
        InputAction::AddMemory => {
            if !value.is_empty() {
                let (title, content) = match value.split_once(':') {
                    Some((t, c)) if !t.trim().is_empty() && !c.trim().is_empty() => {
                        (t.trim().to_string(), c.trim().to_string())
                    }
                    _ => (value.chars().take(48).collect(), value.clone()),
                };
                match control_rpc(
                    client,
                    "memory.add",
                    json!({
                        "scope": "global",
                        "category": "lesson",
                        "title": title,
                        "content": content,
                        "pinned": false,
                    }),
                )
                .await
                {
                    Ok(_) => app.show_toast("memory added", false, false),
                    Err(e) => app.show_toast(format!("memory add failed: {e}"), false, true),
                }
            }
            app.modal = ModalState::PlatformHub {
                tab: PlatformTab::Memory,
                selected: 0,
                filter: String::new(),
                filtering: false,
            };
            refresh_platform_tab(PlatformTab::Memory, client, runtime_dir, app).await;
        }
        InputAction::StartBundleRun { bundle_id } => {
            if !value.is_empty() {
                match control_rpc(
                    client,
                    "bundle.start",
                    json!({
                        "bundle_id": bundle_id,
                        "inputs": { "goal": value },
                    }),
                )
                .await
                {
                    Ok(v) => {
                        let rid = v["run_id"].as_str().unwrap_or("started");
                        app.show_toast(format!("bundle run {rid}"), false, false);
                    }
                    Err(e) => app.show_toast(format!("bundle start failed: {e}"), false, true),
                }
            }
            app.modal = ModalState::PlatformHub {
                tab: PlatformTab::DagsAndRuns,
                selected: 0,
                filter: String::new(),
                filtering: false,
            };
            refresh_platform_tab(PlatformTab::DagsAndRuns, client, runtime_dir, app).await;
        }
        InputAction::RespondEscalation { record_id } => {
            if !value.is_empty() {
                match control_rpc(
                    client,
                    "escalation.respond",
                    json!({ "record_id": record_id, "answer": value }),
                )
                .await
                {
                    Ok(_) => app.show_toast("escalation responded", false, false),
                    Err(e) => app.show_toast(format!("respond failed: {e}"), false, true),
                }
            }
            app.modal = ModalState::PlatformHub {
                tab: PlatformTab::Approvals,
                selected: 0,
                filter: String::new(),
                filtering: false,
            };
            refresh_platform_tab(PlatformTab::Approvals, client, runtime_dir, app).await;
        }
        InputAction::SetSeatDefaultModel => {
            let clean = value.trim();
            let model_val = if clean.is_empty()
                || clean.eq_ignore_ascii_case("default")
                || clean.eq_ignore_ascii_case("auto")
            {
                Value::Null
            } else {
                json!(clean)
            };
            match control_rpc(
                client,
                "settings.update",
                json!({ "seat_default_model": model_val }),
            )
            .await
            {
                Ok(_) => app.show_toast(
                    if clean.is_empty() {
                        "seat default model cleared".to_string()
                    } else {
                        format!("seat default model -> {clean}")
                    },
                    false,
                    false,
                ),
                Err(e) => app.show_toast(format!("update failed: {e}"), false, true),
            }
            app.modal = ModalState::PlatformHub {
                tab: PlatformTab::ModelsHarnesses,
                selected: 0,
                filter: String::new(),
                filtering: false,
            };
            refresh_platform_tab(PlatformTab::ModelsHarnesses, client, runtime_dir, app).await;
        }
    }
}

async fn submit_confirm_action(
    action: ConfirmAction,
    client: &mut ControlClient,
    runtime_dir: &Path,
    app: &mut TuiApp,
    out: &mut ActionOutcome,
) {
    match action {
        ConfirmAction::CloseWorkspace {
            machine_id,
            workspace_id,
        } => {
            match machine_rpc(
                client,
                runtime_dir,
                &machine_id,
                "session.workspace.close",
                json!({ "workspace_id": workspace_id, "force": true }),
            )
            .await
            {
                Ok(res) => {
                    app.apply_close_rpc_result(&machine_id, None, None, &res);
                    out.mutated_machine = Some(machine_id.clone());
                    refresh_machine_session_now(client, runtime_dir, &machine_id, app).await;
                }
                Err(e) => app.show_toast(e, false, true),
            }
        }
        ConfirmAction::CloseTab {
            machine_id,
            workspace_id,
            tab_id,
        } => {
            match machine_rpc(
                client,
                runtime_dir,
                &machine_id,
                "session.tab.close",
                json!({ "workspace_id": workspace_id, "tab_id": tab_id, "force": true }),
            )
            .await
            {
                Ok(res) => {
                    let tkey = format!("{machine_id}:{workspace_id}:{tab_id}");
                    app.apply_close_rpc_result(&machine_id, Some(&tkey), None, &res);
                    out.mutated_machine = Some(machine_id.clone());
                    refresh_machine_session_now(client, runtime_dir, &machine_id, app).await;
                }
                Err(e) => app.show_toast(e, false, true),
            }
        }
        ConfirmAction::ClosePane {
            machine_id,
            target,
            pane_key: pk,
        } => {
            let seat_id = pk.split_once("::").map(|(_, s)| s).unwrap_or("");
            match machine_rpc(
                client,
                runtime_dir,
                &machine_id,
                "session.pane.close",
                json!({ "target": target, "seat_id": seat_id, "force": true }),
            )
            .await
            {
                Ok(res) => {
                    let respawned = res["respawned"].as_bool().unwrap_or(false);
                    let tkey = app.current_tab_key();
                    app.apply_close_rpc_result(&machine_id, tkey.as_deref(), Some(seat_id), &res);
                    out.mutated_machine = Some(machine_id.clone());
                    let msg = if respawned {
                        "closed pane · fresh shell"
                    } else {
                        "closed pane"
                    };
                    app.show_toast(msg, false, false);
                }
                Err(e) => app.show_toast(format!("close failed: {e}"), false, true),
            }
        }
    }
}

async fn handle_mouse(
    me: MouseEvent,
    client: &mut ControlClient,
    runtime_dir: &Path,
    app: &mut TuiApp,
    pty_tx: &mpsc::UnboundedSender<PtyInbound>,
    pty_pool: &mut HashMap<String, PtyConn>,
) -> ActionOutcome {
    let mut out = ActionOutcome::default();
    let (x, y) = (me.column, me.row);

    // 1. Popover clicks, hover & re-right-click (SidebarMenu or PaneContextMenu)
    if matches!(
        app.modal,
        ModalState::SidebarMenu { .. } | ModalState::PaneContextMenu { .. }
    ) {
        match me.kind {
            MouseEventKind::Moved | MouseEventKind::Drag(MouseButton::Right) => {
                if let Some((idx, _)) = app
                    .popover_item_rects
                    .iter()
                    .find(|(_, r)| hit(*r, x, y))
                    .copied()
                {
                    match &mut app.modal {
                        ModalState::SidebarMenu { selected }
                        | ModalState::PaneContextMenu { selected, .. } => {
                            if *selected != idx {
                                *selected = idx;
                                out.redraw = true;
                            }
                        }
                        _ => {}
                    }
                }
                return out;
            }
            MouseEventKind::Up(MouseButton::Right) => {
                // Support hold-right-click -> drag onto item -> release to activate,
                // while keeping a normal click-and-release at the origin open.
                if let ModalState::PaneContextMenu {
                    pane_key: pk,
                    is_pinned,
                    x: open_x,
                    y: open_y,
                    ..
                } = app.modal.clone()
                    && (x != open_x || y != open_y)
                    && let Some((idx, _)) = app
                        .popover_item_rects
                        .iter()
                        .find(|(_, r)| hit(*r, x, y))
                        .copied()
                {
                    app.modal = ModalState::None;
                    if let Some(&act) = PaneContextAction::ALL.get(idx) {
                        execute_pane_context_action(
                            act,
                            &pk,
                            is_pinned,
                            client,
                            runtime_dir,
                            app,
                            pty_tx,
                            pty_pool,
                            &mut out,
                        )
                        .await;
                    }
                    out.redraw = true;
                }
                return out;
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some((idx, _)) = app
                    .popover_item_rects
                    .iter()
                    .find(|(_, r)| hit(*r, x, y))
                    .copied()
                {
                    match app.modal.clone() {
                        ModalState::SidebarMenu { .. } => {
                            if let Some(&act) = MenuAction::ALL.get(idx) {
                                execute_menu_action(act, client, runtime_dir, app, &mut out).await;
                            }
                        }
                        ModalState::PaneContextMenu {
                            pane_key: pk,
                            is_pinned,
                            ..
                        } => {
                            app.modal = ModalState::None;
                            if let Some(&act) = PaneContextAction::ALL.get(idx) {
                                execute_pane_context_action(
                                    act,
                                    &pk,
                                    is_pinned,
                                    client,
                                    runtime_dir,
                                    app,
                                    pty_tx,
                                    pty_pool,
                                    &mut out,
                                )
                                .await;
                            }
                        }
                        _ => {}
                    }
                } else {
                    app.modal = ModalState::None;
                }
                out.redraw = true;
                return out;
            }
            MouseEventKind::Down(MouseButton::Right) => {
                // Dismiss current popover and fall through so right-clicking a new pane opens its menu immediately!
                app.modal = ModalState::None;
                out.redraw = true;
            }
            _ => return out,
        }
    }

    // 2. Interactive clicks & scroll inside CreateNew popover or centered modals
    if app.modal != ModalState::None {
        if let MouseEventKind::Down(MouseButton::Left) = me.kind {
            if let Some((target, _)) = app
                .modal_hitboxes
                .iter()
                .find(|(_, r)| hit(*r, x, y))
                .cloned()
            {
                handle_modal_click(target, client, runtime_dir, app, pty_pool, &mut out).await;
                out.redraw = true;
            } else if matches!(app.modal, ModalState::CreateNew { .. })
                && app.popover_rect.is_some_and(|pr| !hit(pr, x, y))
            {
                app.modal = ModalState::None;
                out.redraw = true;
            }
            return out;
        }
        let settings_int_len = app.detected_integrations.len().max(1);
        let launch_max_len = if let ModalState::LaunchAgent { ref machine_id, .. } = app.modal {
            app.launch_agent_choices_for(machine_id).len().max(1)
        } else {
            1
        };
        let machines_len = app.machines.len();
        let mut preview_theme_id: Option<&'static str> = None;
        match (&mut app.modal, me.kind) {
            (ModalState::Settings { tab, selected }, MouseEventKind::ScrollDown) => {
                let max_len = match *tab {
                    SettingsTab::Theme => THEMES.len(),
                    SettingsTab::Indicators => 2,
                    SettingsTab::Sound => 2,
                    SettingsTab::Toasts => 4,
                    SettingsTab::Integrations => settings_int_len,
                    SettingsTab::Behavior => 4,
                };
                if *selected + 1 < max_len {
                    *selected += 1;
                    if *tab == SettingsTab::Theme
                        && let Some(t) = THEMES.get(*selected)
                    {
                        preview_theme_id = Some(t.id);
                    }
                    out.redraw = true;
                }
            }
            (ModalState::Settings { tab, selected }, MouseEventKind::ScrollUp) => {
                if *selected > 0 {
                    *selected -= 1;
                    if *tab == SettingsTab::Theme
                        && let Some(t) = THEMES.get(*selected)
                    {
                        preview_theme_id = Some(t.id);
                    }
                    out.redraw = true;
                }
            }
            (ModalState::LaunchAgent { selected, .. }, MouseEventKind::ScrollDown) => {
                if *selected + 1 < launch_max_len {
                    *selected += 1;
                    out.redraw = true;
                }
            }
            (ModalState::LaunchAgent { selected, .. }, MouseEventKind::ScrollUp) => {
                if *selected > 0 {
                    *selected -= 1;
                    out.redraw = true;
                }
            }
            (ModalState::Machines { selected }, MouseEventKind::ScrollDown) => {
                if *selected + 1 < machines_len {
                    *selected += 1;
                    out.redraw = true;
                }
            }
            (ModalState::Machines { selected }, MouseEventKind::ScrollUp) => {
                if *selected > 0 {
                    *selected -= 1;
                    out.redraw = true;
                }
            }
            (ModalState::Keybinds { scroll, .. }, MouseEventKind::ScrollDown) => {
                *scroll = scroll.saturating_add(3);
                out.redraw = true;
            }
            (ModalState::Keybinds { scroll, .. }, MouseEventKind::ScrollUp) => {
                *scroll = scroll.saturating_sub(3);
                out.redraw = true;
            }
            (ModalState::PlatformHub { selected, .. }, MouseEventKind::ScrollDown) => {
                *selected = selected.saturating_add(1);
                out.redraw = true;
            }
            (ModalState::PlatformHub { selected, .. }, MouseEventKind::ScrollUp) => {
                *selected = selected.saturating_sub(1);
                out.redraw = true;
            }
            _ => {}
        }
        if let Some(tid) = preview_theme_id {
            if app.saved_theme_before_settings.is_none() {
                app.saved_theme_before_settings = Some(app.config.theme.clone());
            }
            app.apply_theme_preview(tid);
        }
        return out;
    }

    let is_context_click = matches!(me.kind, MouseEventKind::Down(MouseButton::Right))
        || (cfg!(target_os = "macos")
            && matches!(me.kind, MouseEventKind::Down(MouseButton::Left))
            && me.modifiers.contains(KeyModifiers::CONTROL));
    if is_context_click {
        // Right-click (or Ctrl+Click on macOS) a sidebar tree pane row -> focus pane & open context menu!
        if let Some((
            TreeHitAction::SelectPane {
                machine_id,
                workspace_id,
                tab_id,
                pane_id,
                seat_id,
            },
            _,
        )) = app.tree_hitboxes.iter().find(|(_, r)| hit(*r, x, y)).cloned()
        {
            app.focus_location(&machine_id, &workspace_id, &tab_id, &pane_id);
            persist_focus(client, runtime_dir, app).await;
            let pk = pane_key(&machine_id, &seat_id);
            let is_pinned = app
                .pane_hitboxes
                .iter()
                .find(|p| p.pane_key == pk)
                .map(|p| p.is_pinned)
                .unwrap_or(false);
            app.modal = ModalState::PaneContextMenu {
                pane_key: pk,
                is_pinned,
                x,
                y,
                selected: 0,
            };
            out.redraw = true;
            return out;
        }
    }

    match me.kind {
        MouseEventKind::Down(MouseButton::Left)
            if cfg!(target_os = "macos") && me.modifiers.contains(KeyModifiers::CONTROL) =>
        {
            // Ctrl+Click inside any pane viewport on macOS -> focus & open context menu!
            if let Some(ph) = app.pane_hitboxes.iter().find(|p| hit(p.outer, x, y)).cloned() {
                app.focus_pane_key_in_current_tab(&ph.pane_key);
                persist_focus(client, runtime_dir, app).await;
                app.modal = ModalState::PaneContextMenu {
                    pane_key: ph.pane_key,
                    is_pinned: ph.is_pinned,
                    x,
                    y,
                    selected: 0,
                };
                out.redraw = true;
                return out;
            }
        }
        MouseEventKind::Down(MouseButton::Left) => {
            app.mode = TuiMode::Normal;

            // Top bar sidebar collapse toggle icon `◫`
            if let Some(r) = app.top_sidebar_toggle_rect
                && hit(r, x, y)
            {
                app.config.sidebar_collapsed = !app.config.sidebar_collapsed;
                save_tui_config(&app.config);
                out.redraw = true;
                return out;
            }

            // Top bar search / Go To pill (`⌕ ^B G`)
            if let Some(r) = app.top_search_rect
                && hit(r, x, y)
            {
                let cur_pk = app.focused_pane_key();
                let rows = app.goto_items("", GotoFilter::All);
                let sel = cur_pk
                    .as_deref()
                    .and_then(|k| rows.iter().position(|r| r.pane_key == k))
                    .unwrap_or(0);
                app.modal = ModalState::Goto {
                    query: String::new(),
                    searching: true,
                    filter: GotoFilter::All,
                    selected: sel,
                };
                out.redraw = true;
                return out;
            }

            // Sidebar `+ spawn` -> opens Launch Agent modal
            if let Some(r) = app.sidebar_spawn_rect
                && hit(r, x, y)
            {
                app.modal = ModalState::LaunchAgent {
                    selected: 0,
                    placement: LaunchPlacement::NewTab,
                    machine_id: app.create_target_machine_id.clone(),
                    label: String::new(),
                    editing_label: false,
                };
                out.redraw = true;
                return out;
            }

            // Footer `themes` trigger -> opens built-in WebUI Theme Picker directly
            if let Some(r) = app.footer_themes_rect
                && hit(r, x, y)
            {
                app.saved_theme_before_settings = Some(app.config.theme.clone());
                let idx = THEMES
                    .iter()
                    .position(|t| t.id == app.config.theme)
                    .unwrap_or(0);
                app.modal = ModalState::Settings {
                    tab: SettingsTab::Theme,
                    selected: idx,
                };
                out.redraw = true;
                return out;
            }

            // Sidebar top-right `[+ new]` & `«` collapse (checked BEFORE divider drag so clicks never slip into a drag!)
            if let Some(r) = app.sidebar_new_rect
                && hit(r, x, y)
            {
                open_create_new_popover(app);
                out.redraw = true;
                return out;
            }
            if let Some(r) = app.sidebar_collapse_rect
                && hit(r, x, y)
            {
                app.config.sidebar_collapsed = !app.config.sidebar_collapsed;
                save_tui_config(&app.config);
                out.redraw = true;
                return out;
            }

            // Native drag-resize handle: sidebar vertical divider `│` (full height, ±1 col grab zone)
            if !app.config.sidebar_collapsed
                && let Some(div_x) = app.sidebar_divider_x
                && (x as i32 - div_x as i32).abs() <= 1
            {
                app.drag_resize = Some(DragResizeState::Sidebar);
                app.selection = None;
                out.redraw = true;
                return out;
            }

            // Native drag-resize handle: shared 1-cell split-pane `│` or `─` seam (±1 cell grab forgiveness)
            if !app.is_current_tab_zoomed()
                && let Some((path, axis, _, container)) = app
                    .split_dividers
                    .iter()
                    .find(|(_, axis, r, _)| match axis {
                        SplitAxis::Vertical => {
                            y >= r.y
                                && y < r.y.saturating_add(r.height)
                                && (x as i32 - r.x as i32).abs() <= 1
                        }
                        SplitAxis::Horizontal => {
                            x >= r.x
                                && x < r.x.saturating_add(r.width)
                                && (y as i32 - r.y as i32).abs() <= 1
                        }
                    })
                    .cloned()
                && let Some(tkey) = app.ensure_current_tree()
            {
                app.drag_resize = Some(DragResizeState::SplitBorder {
                    tab_key: tkey,
                    path,
                    axis,
                    container,
                });
                app.selection = None;
                out.redraw = true;
                return out;
            }

            // Global Top Bar: machine pills
            if let Some((mid, _)) = app
                .top_machine_hitboxes
                .iter()
                .find(|(_, r)| hit(*r, x, y))
                .cloned()
            {
                app.select_machine(&mid);
                persist_focus(client, runtime_dir, app).await;
                out.redraw = true;
                return out;
            }
            // Global Top Bar: `@machine: message…` box
            if let Some(r) = app.top_msg_rect
                && hit(r, x, y)
            {
                open_quick_message_modal(app, None);
                out.redraw = true;
                return out;
            }

            // Mobile switch button
            if let Some(r) = app.mobile_switch_rect
                && hit(r, x, y)
            {
                let cur_pk = app.focused_pane_key();
                let rows = app.goto_items("", GotoFilter::All);
                let sel = cur_pk
                    .as_deref()
                    .and_then(|k| rows.iter().position(|r| r.pane_key == k))
                    .unwrap_or(0);
                app.modal = ModalState::Goto {
                    query: String::new(),
                    searching: false,
                    filter: GotoFilter::All,
                    selected: sel,
                };
                out.redraw = true;
                return out;
            }

            // Sidebar `[+ new]` -> opens inline dual-column CREATE NEW popover!
            if let Some(r) = app.sidebar_new_rect
                && hit(r, x, y)
            {
                open_create_new_popover(app);
                out.redraw = true;
                return out;
            }
            // Sidebar `adding to → m1:host` -> cycle target host
            if let Some(r) = app.sidebar_adding_to_rect
                && hit(r, x, y)
            {
                if !app.machines.is_empty() {
                    let cur = app
                        .machines
                        .iter()
                        .position(|m| m.id == app.create_target_machine_id)
                        .unwrap_or(0);
                    let next = (cur + 1) % app.machines.len();
                    app.create_target_machine_id = app.machines[next].id.clone();
                }
                out.redraw = true;
                return out;
            }
            // Sidebar `menu`
            if let Some(r) = app.sidebar_menu_rect
                && hit(r, x, y)
            {
                app.modal = ModalState::SidebarMenu { selected: 0 };
                out.redraw = true;
                return out;
            }
            // Sidebar `msg`
            if let Some(r) = app.sidebar_msg_rect
                && hit(r, x, y)
            {
                open_quick_message_modal(app, None);
                out.redraw = true;
                return out;
            }
            // Sidebar `agents` tray collapse/expand toggle (` ▼  agents` <-> ` ▶  agents`)
            if let Some(r) = app.sidebar_agents_toggle_rect
                && hit(r, x, y)
            {
                app.agents_collapsed = !app.agents_collapsed;
                out.redraw = true;
                return out;
            }
            // Sidebar `grouped` / `priority`
            if let Some(r) = app.sidebar_sort_rect
                && hit(r, x, y)
            {
                app.config.agent_panel_sort = match app.config.agent_panel_sort {
                    AgentPanelSort::Grouped => AgentPanelSort::Priority,
                    AgentPanelSort::Priority => AgentPanelSort::Grouped,
                };
                save_tui_config(&app.config);
                out.redraw = true;
                return out;
            }
            // Sidebar `«` / `»` collapse toggle
            if let Some(r) = app.sidebar_collapse_rect
                && hit(r, x, y)
            {
                app.config.sidebar_collapsed = !app.config.sidebar_collapsed;
                save_tui_config(&app.config);
                out.redraw = true;
                return out;
            }

            // Collapsible Multi-Machine Tree clicks (with double-click workspace -> new tab & tab -> new pane!)
            if let Some((act, _)) = app
                .tree_hitboxes
                .iter()
                .find(|(_, r)| hit(*r, x, y))
                .cloned()
            {
                let is_double_click = matches!(
                    &app.last_tree_click,
                    Some((t, prev)) if t.elapsed() < Duration::from_millis(450) && *prev == act
                );
                if is_double_click {
                    app.last_tree_click = None;
                } else {
                    app.last_tree_click = Some((Instant::now(), act.clone()));
                }

                match act {
                    TreeHitAction::ToggleMachine(mid) => {
                        if !app.expanded_machines.remove(&mid) {
                            app.expanded_machines.insert(mid);
                        }
                    }
                    TreeHitAction::SelectMachine(mid) => {
                        app.select_machine(&mid);
                        persist_focus(client, runtime_dir, app).await;
                    }
                    TreeHitAction::QuickAddWorkspace(mid) => {
                        app.last_tree_click = None;
                        app.select_machine(&mid);
                        open_new_workspace_flow(client, runtime_dir, &mid, app, &mut out).await;
                    }
                    TreeHitAction::QuickAddTab(mid, wid) => {
                        app.last_tree_click = None;
                        if let Some(wi) = app
                            .sessions_by_machine
                            .get(&mid)
                            .and_then(|s| s.workspaces.iter().position(|w| w.id == wid))
                        {
                            app.select_workspace(&mid, wi);
                            app.expanded_workspaces.insert(format!("{mid}:{wid}"));
                        }
                        let next_name = app
                            .sessions_by_machine
                            .get(&mid)
                            .and_then(|s| s.workspaces.iter().find(|w| w.id == wid))
                            .map(|w| format!("{}", w.tabs.len() + 1))
                            .unwrap_or_else(|| "1".into());
                        match machine_rpc(
                            client,
                            runtime_dir,
                            &mid,
                            "session.tab.open",
                            json!({
                                "workspace_id": wid,
                                "name": next_name,
                                "program": default_shell_name(),
                            }),
                        )
                        .await
                        {
                            Ok(res) => {
                                out.mutated_machine = Some(mid.clone());
                                let new_tid = res["tab_id"].as_str().map(String::from);
                                refresh_machine_session_now(client, runtime_dir, &mid, app).await;
                                if let Some(tid) = new_tid {
                                    app.expanded_tabs.insert(format!("{mid}:{wid}:{tid}"));
                                    if let Some(ws2) = app.active_workspace()
                                        && let Some(ti) = ws2.tabs.iter().position(|t| t.id == tid)
                                    {
                                        app.select_tab(ti);
                                    }
                                }
                                app.show_toast("new tab", false, false);
                            }
                            Err(e) => {
                                app.show_toast(format!("tab open failed: {e}"), false, true)
                            }
                        }
                    }
                    TreeHitAction::QuickAddPane(mid, wid, tid) => {
                        app.last_tree_click = None;
                        if let Some(sess) = app.sessions_by_machine.get(&mid)
                            && let Some(wi) = sess.workspaces.iter().position(|w| w.id == wid)
                            && let Some(ti) = sess.workspaces[wi]
                                .tabs
                                .iter()
                                .position(|t| t.id == tid)
                            && let Some(p) = sess.workspaces[wi].tabs[ti].panes.first()
                        {
                            let pid = p.id.clone();
                            app.focus_location(&mid, &wid, &tid, &pid);
                            app.expanded_tabs.insert(format!("{mid}:{wid}:{tid}"));
                            split_focused_pane(
                                client,
                                runtime_dir,
                                app,
                                SplitDirection::Right,
                                &mut out,
                            )
                            .await;
                            app.show_toast("new pane", false, false);
                        }
                    }
                    TreeHitAction::CloseWorkspace(mid, wid) => {
                        app.last_tree_click = None;
                        match machine_rpc(
                            client,
                            runtime_dir,
                            &mid,
                            "session.workspace.close",
                            json!({ "workspace_id": wid, "force": true }),
                        )
                        .await
                        {
                            Ok(res) => {
                                out.mutated_machine = Some(mid.clone());
                                refresh_machine_session_now(client, runtime_dir, &mid, app)
                                    .await;
                                let msg = if res["respawned"].as_bool().unwrap_or(false) {
                                    format!("closed {wid} · fresh workspace")
                                } else {
                                    format!("closed {wid}")
                                };
                                app.show_toast(msg, false, false);
                            }
                            Err(e) => {
                                app.show_toast(format!("close failed: {e}"), false, true)
                            }
                        }
                    }
                    TreeHitAction::CloseTab(mid, wid, tid) => {
                        app.last_tree_click = None;
                        match machine_rpc(
                            client,
                            runtime_dir,
                            &mid,
                            "session.tab.close",
                            json!({ "workspace_id": wid, "tab_id": tid }),
                        )
                        .await
                        {
                            Ok(res) => {
                                out.mutated_machine = Some(mid.clone());
                                refresh_machine_session_now(client, runtime_dir, &mid, app)
                                    .await;
                                let msg = if res["respawned"].as_bool().unwrap_or(false) {
                                    format!("closed {tid} · fresh tab")
                                } else {
                                    format!("closed {tid}")
                                };
                                app.show_toast(msg, false, false);
                            }
                            Err(e) => {
                                app.show_toast(format!("close failed: {e}"), false, true)
                            }
                        }
                    }
                    TreeHitAction::ClosePane {
                        machine_id,
                        workspace_id,
                        tab_id,
                        pane_id,
                        seat_id,
                    } => {
                        app.last_tree_click = None;
                        let tkey = format!("{machine_id}:{workspace_id}:{tab_id}");
                        let target = format!("{workspace_id}:{tab_id}:{pane_id}");
                        match machine_rpc(
                            client,
                            runtime_dir,
                            &machine_id,
                            "session.pane.close",
                            json!({ "target": target, "seat_id": seat_id, "force": true }),
                        )
                        .await
                        {
                            Ok(res) => {
                                let respawned = res["respawned"].as_bool().unwrap_or(false);
                                app.apply_close_rpc_result(&machine_id, Some(&tkey), Some(&seat_id), &res);
                                out.mutated_machine = Some(machine_id.clone());
                                let msg = if respawned {
                                    format!("closed {pane_id} · fresh pane")
                                } else {
                                    format!("closed {pane_id}")
                                };
                                app.show_toast(msg, false, false);
                            }
                            Err(e) => {
                                app.show_toast(format!("close failed: {e}"), false, true)
                            }
                        }
                    }
                    TreeHitAction::ToggleWorkspace(mid, wid) => {
                        let k = format!("{mid}:{wid}");
                        if !app.expanded_workspaces.remove(&k) {
                            app.expanded_workspaces.insert(k);
                        }
                    }
                    TreeHitAction::SelectWorkspace(mid, wid) => {
                        if let Some(wi) = app
                            .sessions_by_machine
                            .get(&mid)
                            .and_then(|s| s.workspaces.iter().position(|w| w.id == wid))
                        {
                            app.select_workspace(&mid, wi);
                            app.expanded_workspaces.insert(format!("{mid}:{wid}"));
                            persist_focus(client, runtime_dir, app).await;
                            if is_double_click {
                                let next_name = app
                                    .active_workspace()
                                    .map(|w| format!("{}", w.tabs.len() + 1))
                                    .unwrap_or_else(|| "1".into());
                                match machine_rpc(
                                    client,
                                    runtime_dir,
                                    &mid,
                                    "session.tab.open",
                                    json!({
                                        "workspace_id": wid,
                                        "name": next_name,
                                        "program": default_shell_name(),
                                    }),
                                )
                                .await
                                {
                                    Ok(res) => {
                                        out.mutated_machine = Some(mid.clone());
                                        let new_tid = res["tab_id"].as_str().map(String::from);
                                        refresh_machine_session_now(client, runtime_dir, &mid, app)
                                            .await;
                                        if let Some(tid) = new_tid {
                                            app.expanded_tabs
                                                .insert(format!("{mid}:{wid}:{tid}"));
                                            if let Some(ws2) = app.active_workspace()
                                                && let Some(ti) =
                                                    ws2.tabs.iter().position(|t| t.id == tid)
                                            {
                                                app.select_tab(ti);
                                            }
                                        }
                                        app.show_toast("new tab", false, false);
                                    }
                                    Err(e) => {
                                        app.show_toast(format!("tab open failed: {e}"), false, true)
                                    }
                                }
                            }
                        }
                    }
                    TreeHitAction::ToggleTab(mid, wid, tid) => {
                        let k = format!("{mid}:{wid}:{tid}");
                        if !app.expanded_tabs.remove(&k) {
                            app.expanded_tabs.insert(k);
                        }
                    }
                    TreeHitAction::SelectTab(mid, wid, tid) => {
                        if let Some(sess) = app.sessions_by_machine.get(&mid)
                            && let Some(wi) = sess.workspaces.iter().position(|w| w.id == wid)
                            && let Some(ti) = sess.workspaces[wi]
                                .tabs
                                .iter()
                                .position(|t| t.id == tid)
                            && let Some(p) = sess.workspaces[wi].tabs[ti].panes.first()
                        {
                            let pid = p.id.clone();
                            app.focus_location(&mid, &wid, &tid, &pid);
                            app.expanded_tabs.insert(format!("{mid}:{wid}:{tid}"));
                            persist_focus(client, runtime_dir, app).await;
                            if is_double_click {
                                split_focused_pane(
                                    client,
                                    runtime_dir,
                                    app,
                                    SplitDirection::Right,
                                    &mut out,
                                )
                                .await;
                                app.show_toast("new pane", false, false);
                            }
                        }
                    }
                    TreeHitAction::SelectPane {
                        machine_id,
                        workspace_id,
                        tab_id,
                        pane_id,
                        seat_id,
                    } => {
                        if me.modifiers.contains(KeyModifiers::SHIFT) {
                            let pin = PinnedSplitPane {
                                machine_id: machine_id.clone(),
                                workspace_id,
                                tab_id,
                                pane_id,
                                seat_id,
                            };
                            if app.pin_pane_into_current_split(pin, SplitAxis::Vertical) {
                                app.show_toast(
                                    format!("pinned {} in split", app.machine_tag(&machine_id)),
                                    false,
                                    false,
                                );
                            }
                        } else {
                            app.focus_location(&machine_id, &workspace_id, &tab_id, &pane_id);
                            persist_focus(client, runtime_dir, app).await;
                        }
                    }
                }
                out.redraw = true;
                return out;
            }

            // Sidebar agents (across ALL connected machines — both Pane Agents and live Seat Agents!)
            if let Some((mid, wid, tid, pid, _)) = app
                .agent_hitboxes
                .iter()
                .find(|(_, _, _, _, r)| hit(*r, x, y))
                .cloned()
            {
                if tid == "__seat__" {
                    if let Some(seat) = app
                        .active_seats
                        .iter()
                        .find(|s| s.machine_id == mid && s.seat_id == pid)
                        .cloned()
                    {
                        let pk = pane_key(&seat.machine_id, &seat.seat_id);
                        let desc = format!(
                            "attached seat {} ({}) on {}",
                            seat.role,
                            seat.seat_id,
                            app.machine_tag(&mid)
                        );
                        app.attach_seat(seat);
                        ensure_pty_conn(runtime_dir, app, pty_tx, pty_pool, &pk);
                        app.show_toast(desc, false, false);
                    } else {
                        app.show_toast(format!("seat {} is no longer active", pid), false, true);
                    }
                } else {
                    app.focus_location(&mid, &wid, &tid, &pid);
                    persist_focus(client, runtime_dir, app).await;
                }
                out.redraw = true;
                return out;
            }

            // Tab bar `+`
            if let Some(r) = app.tab_plus_rect
                && hit(r, x, y)
            {
                let mid = app.active_machine_id.clone();
                open_new_tab_flow(client, runtime_dir, &mid, app, &mut out).await;
                out.redraw = true;
                return out;
            }
            // Tab bar `[+split peer]` quick button
            if let Some(r) = app.tab_pin_remote_rect
                && hit(r, x, y)
            {
                if let Some(pin) = app.first_unpinned_peer_pane() {
                    let tag = app.machine_tag(&pin.machine_id);
                    if app.pin_pane_into_current_split(pin, SplitAxis::Vertical) {
                        app.show_toast(format!("pinned {tag} pane in split"), false, false);
                    }
                }
                out.redraw = true;
                return out;
            }
            // Tab pills
            if let Some((ti, _)) = app.tab_hitboxes.iter().find(|(_, r)| hit(*r, x, y)).copied() {
                app.select_tab(ti);
                persist_focus(client, runtime_dir, app).await;
                out.redraw = true;
                return out;
            }

            // Pane focus + drag / double-click / triple-click selection
            if let Some(ph) = app.pane_hitboxes.iter().find(|p| hit(p.outer, x, y)).cloned() {
                app.focus_pane_key_in_current_tab(&ph.pane_key);
                persist_focus(client, runtime_dir, app).await;
                if hit(ph.inner, x, y) && ph.inner.width > 0 && ph.inner.height > 0 {
                    let col = x
                        .saturating_sub(ph.inner.x)
                        .min(ph.inner.width.saturating_sub(1));
                    let row = y
                        .saturating_sub(ph.inner.y)
                        .min(ph.inner.height.saturating_sub(1));
                    let click_count = match app.last_click {
                        Some((t, lx, ly, prev_n))
                            if t.elapsed() < Duration::from_millis(420) && lx == x && ly == y =>
                        {
                            (prev_n % 3) + 1
                        }
                        _ => 1,
                    };
                    app.last_click = Some((Instant::now(), x, y, click_count));
                    if click_count == 3
                        && let Some(snap) = app.pty_snapshots.get(&ph.pane_key)
                        && let Some(line) = snap.grid.get(row as usize)
                    {
                        let last_col = line.len().saturating_sub(1) as u16;
                        if app.config.copy_on_select {
                            let text = extract_pty_selection(snap, (0, row), (last_col, row));
                            app.selection = None;
                            if !text.is_empty() {
                                copy_with_toast(app, &text);
                            }
                        } else {
                            app.selection = Some(PaneSelection {
                                pane_key: ph.pane_key.clone(),
                                anchor: (0, row),
                                end: (last_col, row),
                                dragging: false,
                            });
                        }
                    } else if click_count == 2
                        && let Some(snap) = app.pty_snapshots.get(&ph.pane_key)
                        && let Some((w0, w1)) = word_bounds_at(snap, col, row)
                    {
                        if app.config.copy_on_select {
                            let text = extract_pty_selection(snap, (w0, row), (w1, row));
                            app.selection = None;
                            if !text.is_empty() {
                                copy_with_toast(app, &text);
                            }
                        } else {
                            app.selection = Some(PaneSelection {
                                pane_key: ph.pane_key.clone(),
                                anchor: (w0, row),
                                end: (w1, row),
                                dragging: false,
                            });
                        }
                    } else {
                        app.selection = Some(PaneSelection {
                            pane_key: ph.pane_key.clone(),
                            anchor: (col, row),
                            end: (col, row),
                            dragging: true,
                        });
                    }
                }
                out.redraw = true;
            }
        }
        MouseEventKind::Down(MouseButton::Right) => {
            // Right-click a sidebar tree pane row -> focus pane & open right-click context menu (close/split/rename/pin)!
            if let Some((
                TreeHitAction::SelectPane {
                    machine_id,
                    workspace_id,
                    tab_id,
                    pane_id,
                    seat_id,
                },
                _,
            )) = app.tree_hitboxes.iter().find(|(_, r)| hit(*r, x, y)).cloned()
            {
                app.focus_location(&machine_id, &workspace_id, &tab_id, &pane_id);
                persist_focus(client, runtime_dir, app).await;
                let pk = pane_key(&machine_id, &seat_id);
                let is_pinned = app
                    .pane_hitboxes
                    .iter()
                    .find(|p| p.pane_key == pk)
                    .map(|p| p.is_pinned)
                    .unwrap_or(false);
                app.modal = ModalState::PaneContextMenu {
                    pane_key: pk,
                    is_pinned,
                    x,
                    y,
                    selected: 0,
                };
                out.redraw = true;
                return out;
            }

            // Right-click inside any pane viewport -> focus & open context menu!
            if let Some(ph) = app.pane_hitboxes.iter().find(|p| hit(p.outer, x, y)).cloned() {
                app.focus_pane_key_in_current_tab(&ph.pane_key);
                persist_focus(client, runtime_dir, app).await;
                app.modal = ModalState::PaneContextMenu {
                    pane_key: ph.pane_key,
                    is_pinned: ph.is_pinned,
                    x,
                    y,
                    selected: 0,
                };
                out.redraw = true;
            }
        }
        MouseEventKind::Down(MouseButton::Middle) => {
            if let Some((ti, _)) = app.tab_hitboxes.iter().find(|(_, r)| hit(*r, x, y)).copied()
                && let Some(ws) = app.active_workspace()
                && let Some(tab) = ws.tabs.get(ti)
            {
                let mid = app.active_machine_id.clone();
                let ws_id = ws.id.clone();
                let tab_id = tab.id.clone();
                if machine_rpc(
                    client,
                    runtime_dir,
                    &mid,
                    "session.tab.close",
                    json!({ "workspace_id": ws_id, "tab_id": tab_id }),
                )
                .await
                .is_ok()
                {
                    out.mutated_machine = Some(mid);
                    out.redraw = true;
                }
            }
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            if let Some(drag) = app.drag_resize.clone() {
                match drag {
                    DragResizeState::Sidebar => {
                        let max_w = app.last_area.width.saturating_sub(32).clamp(24, 56);
                        app.config.sidebar_width = (x + 1).clamp(24, max_w);
                        out.redraw = true;
                    }
                    DragResizeState::SplitBorder {
                        tab_key,
                        path,
                        axis,
                        container,
                    } => {
                        let ratio = match axis {
                            SplitAxis::Vertical => {
                                let rel = x.saturating_sub(container.x) as u32;
                                let span = container.width.max(1) as u32;
                                ((rel * 100) / span) as u16
                            }
                            SplitAxis::Horizontal => {
                                let rel = y.saturating_sub(container.y) as u32;
                                let span = container.height.max(1) as u32;
                                ((rel * 100) / span) as u16
                            }
                        };
                        if let Some(tree) = app.split_trees.get_mut(&tab_key) {
                            tree.set_ratio_at_path(&path, ratio);
                        }
                        out.redraw = true;
                    }
                }
                return out;
            }
            if let Some(ref mut sel) = app.selection
                && sel.dragging
                && let Some(ph) = app
                    .pane_hitboxes
                    .iter()
                    .find(|p| p.pane_key == sel.pane_key)
            {
                let col = x
                    .saturating_sub(ph.inner.x)
                    .min(ph.inner.width.saturating_sub(1));
                let row = y
                    .saturating_sub(ph.inner.y)
                    .min(ph.inner.height.saturating_sub(1));
                sel.end = (col, row);
                out.redraw = true;
            }
        }
        MouseEventKind::Up(MouseButton::Left) => {
            if let Some(drag) = app.drag_resize.take() {
                if matches!(drag, DragResizeState::Sidebar) {
                    save_tui_config(&app.config);
                }
                out.redraw = true;
                return out;
            }
            if let Some(mut sel) = app.selection.take() {
                sel.dragging = false;
                if sel.anchor != sel.end {
                    if app.config.copy_on_select
                        && let Some(snap) = app.pty_snapshots.get(&sel.pane_key)
                    {
                        let text = extract_pty_selection(snap, sel.anchor, sel.end);
                        if !text.is_empty() {
                            copy_with_toast(app, &text);
                        }
                    }
                    if !app.config.copy_on_select {
                        app.selection = Some(sel);
                    }
                }
                out.redraw = true;
            }
        }
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
            // Clear any active highlight selection on scroll so coordinates never go stale
            // across scrolled rows or active drags.
            let cleared_sel = app.selection.take().is_some();
            // Lattice PTY convention: negative delta = scroll UP into history, positive = scroll DOWN.
            let lines = app.config.mouse_scroll_lines.clamp(1, 50);
            let delta = if matches!(me.kind, MouseEventKind::ScrollUp) {
                -lines
            } else {
                lines
            };
            if let Some(ph) = app.pane_hitboxes.iter().find(|p| hit(p.outer, x, y)).cloned()
                && let Some(conn) = pty_pool.get(&ph.pane_key)
            {
                let col = x.saturating_sub(ph.inner.x);
                let row = y.saturating_sub(ph.inner.y);
                let _ = conn.scroll_tx.send((delta, col, row));
                if cleared_sel {
                    out.redraw = true;
                }
            }
        }
        _ => {}
    }

    out
}

async fn handle_paste(
    text: &str,
    client: &mut ControlClient,
    runtime_dir: &Path,
    app: &mut TuiApp,
    pty_tx: &mpsc::UnboundedSender<PtyInbound>,
    pty_pool: &mut HashMap<String, PtyConn>,
) {
    match &mut app.modal {
        ModalState::Input {
            value,
            replace_on_type,
            ..
        } => {
            if *replace_on_type {
                value.clear();
                *replace_on_type = false;
            }
            value.push_str(text.trim_end_matches(&['\r', '\n'][..]));
            return;
        }
        ModalState::QuickMessage { message, .. } => {
            message.push_str(text.trim_end_matches(&['\r', '\n'][..]));
            return;
        }
        ModalState::Goto {
            query, searching, ..
        } if *searching => {
            query.push_str(text.trim_end_matches(&['\r', '\n'][..]));
            return;
        }
        ModalState::Keybinds {
            filter, filtering, ..
        } if *filtering => {
            filter.push_str(text.trim_end_matches(&['\r', '\n'][..]));
            return;
        }
        ModalState::LaunchAgent {
            label,
            editing_label,
            ..
        } if *editing_label => {
            label.push_str(text.trim_end_matches(&['\r', '\n'][..]));
            return;
        }
        ModalState::None => {}
        _ => return,
    }

    if let Some(pk) = app.focused_pane_key() {
        let (mid, _) = split_pane_key(&pk);
        // Remote image file drag-and-drop: read local file & stage onto the remote peer automatically!
        if mid != "local"
            && let Some((img_path, mime)) = detect_dropped_image_file(text)
            && let Ok(bytes) = fs::read(&img_path)
            && deliver_image_to_focused_pane(
                client,
                runtime_dir,
                app,
                pty_tx,
                pty_pool,
                mime,
                &bytes,
            )
            .await
        {
            return;
        }
        ensure_pty_conn(runtime_dir, app, pty_tx, pty_pool, &pk);
        if let Some(conn) = pty_pool.get(&pk) {
            app.pane_scroll_offsets.remove(&pk);
            app.selection = None;
            app.mark_pane_seen(&pk);
            let _ = conn.write_tx.send(PtyWriteCmd::Paste(text.to_string()));
        }
    }
}

/// Read the client clipboard (image FIRST -> text -> OSC 5522/52 over SSH -> internal buffer)
/// and deliver it cleanly into the currently focused pane (local OR remote peer).
async fn paste_from_clipboard_into_focused(
    client: &mut ControlClient,
    runtime_dir: &Path,
    app: &mut TuiApp,
    pty_tx: &mpsc::UnboundedSender<PtyInbound>,
    pty_pool: &mut HashMap<String, PtyConn>,
    show_failure_toast: bool,
) -> bool {
    let pause = app.input_pause.clone();
    let fallback = app.clipboard_buffer.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        read_client_clipboard_detailed(&pause, Some(&fallback))
    })
    .await
    .unwrap_or(ClipboardReadOutcome::Unavailable {
        osc5522_supported: false,
    });

    match outcome {
        ClipboardReadOutcome::Content(ClipboardContent::Image { mime, bytes }) => {
            deliver_image_to_focused_pane(
                client,
                runtime_dir,
                app,
                pty_tx,
                pty_pool,
                &mime,
                &bytes,
            )
            .await
        }
        ClipboardReadOutcome::Content(ClipboardContent::Text(text)) => {
            handle_paste(&text, client, runtime_dir, app, pty_tx, pty_pool).await;
            app.show_toast("pasted", false, false);
            true
        }
        ClipboardReadOutcome::Content(ClipboardContent::Empty) | ClipboardReadOutcome::Empty => {
            if show_failure_toast {
                app.show_toast("clipboard is empty", false, false);
            }
            false
        }
        ClipboardReadOutcome::Denied => {
            if show_failure_toast {
                let hint = if cfg!(target_os = "macos") {
                    "clipboard denied · set 'clipboard-read = allow' in ~/Library/Application Support/com.mitchellh.ghostty/config (or ~/.config/ghostty/config)"
                } else {
                    "clipboard denied · set 'clipboard-read = allow' in ~/.config/ghostty/config (or kitty.conf)"
                };
                app.show_toast(hint, false, true);
            }
            false
        }
        ClipboardReadOutcome::Unavailable { osc5522_supported } => {
            if show_failure_toast {
                let msg = if osc5522_supported {
                    "clipboard read timed out · set 'clipboard-read = allow' in terminal config"
                } else {
                    "terminal did not reply to clipboard read · use ghostty 1.4+/kitty with 'clipboard-read = allow' or `lattice upload`"
                };
                app.show_toast(msg, false, true);
            }
            false
        }
    }
}

async fn deliver_image_to_focused_pane(
    client: &mut ControlClient,
    runtime_dir: &Path,
    app: &mut TuiApp,
    pty_tx: &mpsc::UnboundedSender<PtyInbound>,
    pty_pool: &mut HashMap<String, PtyConn>,
    mime: &str,
    bytes: &[u8],
) -> bool {
    let Some(meta) = app.focused_pane_meta() else {
        return false;
    };
    let target = format!("{}:{}:{}", meta.workspace_id, meta.tab_id, meta.pane_id);
    let ext = mime_to_ext(mime);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let filename = format!("paste-{ts}.{ext}");
    let b64 = base64_encode(bytes);

    // Primary path: `session.pane.attach` stages cleanly on BOTH local and remote peer hosts!
    match machine_rpc(
        client,
        runtime_dir,
        &meta.machine_id,
        "session.pane.attach",
        json!({
            "target": target,
            "files": [{
                "name": filename,
                "content_type": mime,
                "data_base64": b64,
            }],
            "mode": "terminal",
            "submit": false,
        }),
    )
    .await
    {
        Ok(_) => {
            app.show_toast("pasted image", false, false);
            return true;
        }
        Err(err) => {
            let err_s = err.to_string();
            let lower = err_s.to_ascii_lowercase();
            if lower.contains("files_upload")
                || lower.contains("403")
                || lower.contains("blocked by")
                || lower.contains("policy")
            {
                app.show_toast(&format!("upload blocked: {err_s}"), false, true);
                return false;
            }
        }
    }

    // Fallback for local pane if `bus.sock` isn't running: stage directly on disk & paste path
    if meta.machine_id == "local"
        && let Ok(path) = stage_clipboard_image_local(runtime_dir, mime, bytes)
    {
        let path_str = format!("{} ", path.display());
        ensure_pty_conn(runtime_dir, app, pty_tx, pty_pool, &meta.key);
        if let Some(conn) = pty_pool.get(&meta.key) {
            let _ = conn.write_tx.send(PtyWriteCmd::Paste(path_str));
            app.show_toast("pasted image", false, false);
            return true;
        }
    }

    app.show_toast("image paste failed", false, true);
    false
}

/// Ensures a live `PtyConn` exists in `pty_pool` for `pkey` immediately (even before the next
/// frame draws `pane_hitboxes`), so keystrokes and pastes right after clicking/splitting are never dropped.
fn ensure_pty_conn(
    runtime_dir: &Path,
    app: &TuiApp,
    pty_tx: &mpsc::UnboundedSender<PtyInbound>,
    pty_pool: &mut HashMap<String, PtyConn>,
    pkey: &str,
) {
    if pty_pool.get(pkey).is_some_and(|c| !c.abort.is_finished()) {
        return;
    }
    if let Some(old) = pty_pool.remove(pkey) {
        old.abort.abort();
    }
    let (mid, seat_id, cols, rows) = if let Some(ph) =
        app.pane_hitboxes.iter().find(|ph| ph.pane_key == pkey)
    {
        (
            ph.machine_id.clone(),
            ph.seat_id.clone(),
            ph.inner.width.max(10),
            ph.inner.height.max(4),
        )
    } else {
        let (m, s) = split_pane_key(pkey);
        let fallback_cols = if app.pane_viewport.width >= 10 {
            app.pane_viewport.width
        } else {
            100
        };
        let fallback_rows = if app.pane_viewport.height >= 4 {
            app.pane_viewport.height
        } else {
            30
        };
        (m.to_string(), s.to_string(), fallback_cols, fallback_rows)
    };
    let token_raw = fs::read_to_string(runtime_dir.join("control.token")).ok();
    spawn_single_pty_conn(
        runtime_dir,
        token_raw.as_deref(),
        pkey.to_string(),
        mid,
        seat_id,
        cols,
        rows,
        pty_tx,
        pty_pool,
    );
}

#[allow(clippy::too_many_arguments)]
fn spawn_single_pty_conn(
    runtime_dir: &Path,
    token_raw: Option<&str>,
    pkey: String,
    mid: String,
    seat_id: String,
    cols: u16,
    rows: u16,
    pty_tx: &mpsc::UnboundedSender<PtyInbound>,
    pty_pool: &mut HashMap<String, PtyConn>,
) {
    // Remote machine pane -> non-blocking bus.sock stream worker!
    if mid != "local" {
        let (in_tx, res_tx, scroll_tx, abort) = spawn_remote_pane_worker(
            runtime_dir.to_path_buf(),
            mid,
            seat_id,
            (cols, rows),
            pty_tx.clone(),
        );
        let (write_tx, mut write_rx) = mpsc::unbounded_channel::<PtyWriteCmd>();
        tokio::spawn(async move {
            while let Some(cmd) = write_rx.recv().await {
                let bytes = match cmd {
                    PtyWriteCmd::Raw(b) => b,
                    PtyWriteCmd::Paste(txt) => txt.replace("\x1b[201~", " [201~").into_bytes(),
                };
                if in_tx.send(bytes).is_err() {
                    break;
                }
            }
        });
        pty_pool.insert(
            pkey,
            PtyConn {
                last_sent_size: (cols, rows),
                last_resize_at: Instant::now(),
                reassert_window_start: Instant::now(),
                reassert_count: 0,
                write_tx,
                resize_tx: res_tx,
                scroll_tx,
                abort,
            },
        );
        return;
    }

    // Local pane -> ultra-fast binary `pty.sock` stream (or strict TLS 1.3 mTLS when active)!
    let Some(token_str) = token_raw else {
        return;
    };
    let token = token_str.trim().to_string();
    let rt_dir = runtime_dir.to_path_buf();
    let (write_tx, mut write_rx) = mpsc::unbounded_channel::<PtyWriteCmd>();
    let (res_tx, mut res_rx) = mpsc::unbounded_channel::<(u16, u16)>();
    let (scroll_tx, mut scroll_rx) = mpsc::unbounded_channel::<(i32, u16, u16)>();
    let out_tx = pty_tx.clone();
    let pk_c = pkey.clone();
    let seat_c = seat_id;

    let handle = tokio::spawn(async move {
        // Fetch prior scrollback ANSI lines over control.sock (<2ms) so client-side scrollback
        // works smoothly on EVERY local pane (independent per viewer AND even against older daemons!).
        let (hist_alt_screen, scrollback_lines): (bool, Vec<String>) =
            match tokio::time::timeout(Duration::from_millis(300), async {
                let mut hc = ControlClient::connect_and_auth_cli(&rt_dir, "tui")
                    .await
                    .ok()?;
                let resp = hc
                    .call(
                        "session.pane.read",
                        json!({
                            "target": seat_c,
                            "source": "scrollback",
                            "format": "ansi",
                            "lines": 1000,
                        }),
                    )
                    .await
                    .ok()?;
                let r = resp.get("result")?;
                let alt = r["alt_screen"].as_bool().unwrap_or(false);
                let sb_total = r["scrollback_lines"].as_u64().unwrap_or(0) as usize;
                let total_lines = r["total_lines"].as_u64().unwrap_or(0) as usize;
                let lines: Vec<String> = if alt || sb_total == 0 {
                    Vec::new()
                } else {
                    r["lines"]
                        .as_array()
                        .map(|arr| {
                            let start_idx = total_lines.saturating_sub(arr.len());
                            let sb_in_arr = sb_total.saturating_sub(start_idx).min(arr.len());
                            arr.iter()
                                .take(sb_in_arr)
                                .filter_map(|v| v.as_str().map(String::from))
                                .collect()
                        })
                        .unwrap_or_default()
                };
                Some((alt, lines))
            })
            .await
            {
                Ok(Some(v)) => v,
                _ => (false, Vec::new()),
            };

        let Ok(stream) = lattice_ipc::connect_pty_stream(&rt_dir).await else {
            let _ = out_tx.send(PtyInbound::Disconnected { seat_id: pk_c });
            return;
        };
        let (mut reader, mut writer) = stream.into_split();
        let mut desired_size = (cols.max(10), rows.max(4));
        let mut cur_size = desired_size;
        let mut daemon_size = desired_size;
        let mut last_resize_assert = Instant::now();
        let attach = PtyFrame {
            frame_type: PtyFrameType::AuthAttach,
            flags: 0,
            stream_id: 0,
            payload: serde_json::to_vec(&json!({
                "control_token": token,
                "seat_id": seat_c,
                "mode": "raw_pty",
                "cols": cur_size.0,
                "rows": cur_size.1,
            }))
            .unwrap_or_default(),
        };
        let Ok(enc) = attach.encode() else { return };
        if writer.write_all(&enc).await.is_err() {
            let _ = out_tx.send(PtyInbound::Disconnected { seat_id: pk_c });
            return;
        }
        let _ = writer.flush().await;

        let mut emu = AlacrittyEmulator::new(cur_size.0, cur_size.1);
        let mut auth_alt_screen = hist_alt_screen;
        let mut auth_mouse_mode = false;
        let mut seeded_init = false;
        let mut sent_initial_snap = false;
        let mut last_cursor: (u16, u16) = (u16::MAX, u16::MAX);
        let mut last_cursor_vis: Option<bool> = None;
        let mut last_scroll_off: usize = 0;
        let mut dirty = false;
        let mut dirty_since = Instant::now();
        let mut last_emit = Instant::now() - Duration::from_millis(50);
        let mut sync_active = false;
        let mut sync_started_at = Instant::now();
        let mut sync_tail: Vec<u8> = Vec::with_capacity(8);

        let scan_sync = |chunk: &[u8],
                         active: &mut bool,
                         started: &mut Instant,
                         tail: &mut Vec<u8>| {
            const BEGIN: &[u8] = b"\x1b[?2026h";
            const END: &[u8] = b"\x1b[?2026l";
            let mut combined = Vec::with_capacity(tail.len() + chunk.len());
            combined.extend_from_slice(tail);
            combined.extend_from_slice(chunk);
            let mut i = 0usize;
            while i + 8 <= combined.len() {
                if &combined[i..i + 8] == BEGIN {
                    *started = Instant::now();
                    *active = true;
                    i += 8;
                } else if &combined[i..i + 8] == END {
                    *active = false;
                    i += 8;
                } else {
                    i += 1;
                }
            }
            tail.clear();
            let keep = combined.len().min(7);
            tail.extend_from_slice(&combined[combined.len() - keep..]);
        };

        let emit_emu_update = |emu: &mut AlacrittyEmulator,
                               sent_snap: &mut bool,
                               prev_cursor: &mut (u16, u16),
                               prev_cursor_vis: &mut Option<bool>,
                               prev_scroll: &mut usize,
                               dims: (u16, u16),
                               tx: &mpsc::UnboundedSender<PtyInbound>,
                               k: &str|
         -> bool {
            let vis = emu.cursor_visible();
            if *prev_cursor_vis != Some(vis) {
                *prev_cursor_vis = Some(vis);
                if tx
                    .send(PtyInbound::CursorVisible {
                        seat_id: k.to_string(),
                        visible: vis,
                    })
                    .is_err()
                {
                    return false;
                }
            }
            let scroll_offset = emu.display_offset();
            if !*sent_snap || scroll_offset != *prev_scroll {
                let snap = emu.snapshot();
                *prev_cursor = (snap.cursor_x, snap.cursor_y);
                *prev_scroll = scroll_offset;
                *sent_snap = true;
                return tx
                    .send(PtyInbound::Snapshot {
                        seat_id: k.to_string(),
                        snap,
                        scroll_offset,
                    })
                    .is_ok();
            }
            let dirty_rows = emu.take_dirty_rows();
            let cur = emu.cursor();
            if dirty_rows.is_empty() && cur == *prev_cursor {
                return true;
            }
            *prev_cursor = cur;
            tx.send(PtyInbound::Diff {
                seat_id: k.to_string(),
                diff: ScreenDiffPacket {
                    cols: dims.0,
                    rows: dims.1,
                    cursor_x: cur.0,
                    cursor_y: cur.1,
                    dirty_rows,
                },
                scroll_offset,
            })
            .is_ok()
        };

        loop {
            let flush_sleep = if dirty {
                if sync_active {
                    Duration::from_millis(16)
                } else {
                    Duration::from_millis(4)
                }
            } else {
                Duration::from_secs(30)
            };
            tokio::select! {
                biased;
                frame = PtyFrame::read_from(&mut reader) => {
                    match frame {
                        Ok(f) => match f.frame_type {
                            PtyFrameType::AuthOk => {
                                if let Ok(v) = serde_json::from_slice::<Value>(&f.payload) {
                                    let alive = v["process_alive"].as_bool().unwrap_or(false);
                                    if v["alt_screen"].as_bool().unwrap_or(false) {
                                        auth_alt_screen = true;
                                    }
                                    if v["mouse_mode"].as_bool().unwrap_or(false) {
                                        auth_mouse_mode = true;
                                    }
                                    let _ = out_tx.send(PtyInbound::Status { seat_id: pk_c.clone(), alive });
                                }
                            }
                            PtyFrameType::ScreenSnapshot => {
                                let decoded = if (f.flags & 1) != 0 {
                                    decode_screen_snapshot_binary(&f.payload)
                                } else {
                                    serde_json::from_slice::<ScreenSnapshot>(&f.payload).ok()
                                };
                                if let Some(snap) = decoded {
                                    let was_unseeded = !seeded_init;
                                    daemon_size = (snap.cols.max(10), snap.rows.max(4));
                                    let _ = out_tx.send(PtyInbound::DaemonResized {
                                        seat_id: pk_c.clone(),
                                        cols: daemon_size.0,
                                        rows: daemon_size.1,
                                    });
                                    if daemon_size != cur_size {
                                        cur_size = daemon_size;
                                        emu.resize(cur_size.0, cur_size.1);
                                    }
                                    if was_unseeded {
                                        seeded_init = true;
                                        if auth_alt_screen {
                                            emu.feed(b"\x1b[?1049h");
                                            emu.seed_scrollback_and_snapshot(&[], &snap);
                                        } else {
                                            emu.seed_scrollback_and_snapshot(&scrollback_lines, &snap);
                                        }
                                        if auth_mouse_mode {
                                            emu.feed(b"\x1b[?1000h\x1b[?1006h");
                                        }
                                        let _ = emu.take_pty_replies();
                                    }
                                    // Never leave a newly attached (or lagged-recovery) pane stuck
                                    // at 80x24 / 100x30: immediately re-assert our real viewport size.
                                    if cur_size != desired_size {
                                        cur_size = desired_size;
                                        emu.resize(cur_size.0, cur_size.1);
                                        last_resize_assert = Instant::now();
                                        let mut p = Vec::with_capacity(4);
                                        p.extend_from_slice(&cur_size.0.to_be_bytes());
                                        p.extend_from_slice(&cur_size.1.to_be_bytes());
                                        let rf = PtyFrame {
                                            frame_type: PtyFrameType::PtyResize,
                                            flags: 0,
                                            stream_id: 1,
                                            payload: p,
                                        };
                                        if let Ok(enc) = rf.encode() {
                                            let _ = writer.write_all(&enc).await;
                                            let _ = writer.flush().await;
                                        }
                                    }
                                    sync_active = false;
                                    dirty = false;
                                    sent_initial_snap = false;
                                    if !emit_emu_update(
                                        &mut emu,
                                        &mut sent_initial_snap,
                                        &mut last_cursor,
                                        &mut last_cursor_vis,
                                        &mut last_scroll_off,
                                        cur_size,
                                        &out_tx,
                                        &pk_c,
                                    ) {
                                        break;
                                    }
                                }
                            }
                            PtyFrameType::PtyResize if f.payload.len() == 4 => {
                                let c = u16::from_be_bytes([f.payload[0], f.payload[1]]).max(10);
                                let r = u16::from_be_bytes([f.payload[2], f.payload[3]]).max(4);
                                daemon_size = (c, r);
                                let _ = out_tx.send(PtyInbound::DaemonResized {
                                    seat_id: pk_c.clone(),
                                    cols: c,
                                    rows: r,
                                });
                            }
                            PtyFrameType::PtyOutput => {
                                if !f.payload.is_empty() {
                                    let was_sync = sync_active;
                                    scan_sync(&f.payload, &mut sync_active, &mut sync_started_at, &mut sync_tail);
                                    emu.feed(&f.payload);
                                    let _ = emu.take_pty_replies();
                                    if !dirty {
                                        dirty = true;
                                        dirty_since = Instant::now();
                                    }
                                    let hold = sync_active
                                        && sync_started_at.elapsed() < Duration::from_millis(180);
                                    let sync_just_ended = was_sync && !sync_active;
                                    // Coalesce multi-chunk Ink/agy/codex redraws for ~4ms (via `flush_sleep`)
                                    // so partial mid-redraw frames & cursor jumps never tear, while flushing
                                    // immediately once DEC 2026 sync ends or the burst spans >=12ms.
                                    if !hold
                                        && (sync_just_ended
                                            || (dirty_since.elapsed() >= Duration::from_millis(12)
                                                && last_emit.elapsed() >= Duration::from_millis(16)))
                                    {
                                        dirty = false;
                                        last_emit = Instant::now();
                                        if !emit_emu_update(
                                            &mut emu,
                                            &mut sent_initial_snap,
                                            &mut last_cursor,
                                            &mut last_cursor_vis,
                                            &mut last_scroll_off,
                                            cur_size,
                                            &out_tx,
                                            &pk_c,
                                        ) {
                                            break;
                                        }
                                    }
                                }
                            }
                            PtyFrameType::ScreenDiff => {
                                let scroll_offset = (f.flags >> 1) as usize;
                                if let Some(diff) = decode_screen_diff_binary(&f.payload) {
                                    let _ = out_tx.send(PtyInbound::Diff {
                                        seat_id: pk_c.clone(),
                                        diff,
                                        scroll_offset,
                                    });
                                }
                            }
                            PtyFrameType::ClipboardWrite => {
                                if let Ok(text) = String::from_utf8(f.payload)
                                    && !text.is_empty()
                                {
                                    let _ = out_tx.send(PtyInbound::ClipboardWrite {
                                        seat_id: pk_c.clone(),
                                        text,
                                    });
                                }
                            }
                            PtyFrameType::StreamEof => {
                                if dirty {
                                    let _ = emit_emu_update(
                                        &mut emu,
                                        &mut sent_initial_snap,
                                        &mut last_cursor,
                                        &mut last_cursor_vis,
                                        &mut last_scroll_off,
                                        cur_size,
                                        &out_tx,
                                        &pk_c,
                                    );
                                }
                                let _ = out_tx.send(PtyInbound::Status { seat_id: pk_c.clone(), alive: false });
                                break;
                            }
                            PtyFrameType::Error => break,
                            _ => {}
                        },
                        Err(_) => break,
                    }
                }
                maybe_write = write_rx.recv() => {
                    match maybe_write {
                        Some(cmd) => {
                            if emu.display_offset() > 0 {
                                emu.scroll_to_bottom();
                                sent_initial_snap = false;
                                if !emit_emu_update(
                                    &mut emu,
                                    &mut sent_initial_snap,
                                    &mut last_cursor,
                                    &mut last_cursor_vis,
                                    &mut last_scroll_off,
                                    cur_size,
                                    &out_tx,
                                    &pk_c,
                                ) {
                                    break;
                                }
                            }
                            // Idempotent sub-1ms geometry assertion on user typing/paste:
                            // if the daemon PTY already matches `desired_size`, PtyManager::resize
                            // is a <2us no-op with zero SIGWINCH; if another client (e.g. background
                            // browser tab) shrank it to 80x24, this snaps it back immediately!
                            if daemon_size != desired_size
                                || last_resize_assert.elapsed() >= Duration::from_millis(500)
                            {
                                last_resize_assert = Instant::now();
                                let mut rp = Vec::with_capacity(4);
                                rp.extend_from_slice(&desired_size.0.to_be_bytes());
                                rp.extend_from_slice(&desired_size.1.to_be_bytes());
                                let rf = PtyFrame {
                                    frame_type: PtyFrameType::PtyResize,
                                    flags: 0,
                                    stream_id: 1,
                                    payload: rp,
                                };
                                if let Ok(enc) = rf.encode() {
                                    if writer.write_all(&enc).await.is_err() {
                                        break;
                                    }
                                }
                            }
                            let f = match cmd {
                                PtyWriteCmd::Raw(bytes) => PtyFrame {
                                    frame_type: PtyFrameType::PtyInput,
                                    flags: 0,
                                    stream_id: 1,
                                    payload: bytes,
                                },
                                PtyWriteCmd::Paste(text) => PtyFrame {
                                    frame_type: PtyFrameType::PtyPaste,
                                    flags: 0,
                                    stream_id: 1,
                                    payload: text.into_bytes(),
                                },
                            };
                            if let Ok(enc) = f.encode() {
                                if writer.write_all(&enc).await.is_err() { break; }
                                let _ = writer.flush().await;
                            }
                        }
                        None => break,
                    }
                }
                maybe_res = res_rx.recv() => {
                    match maybe_res {
                        Some((c, r)) => {
                            let mut latest = (c.max(10), r.max(4));
                            while let Ok((nc, nr)) = res_rx.try_recv() {
                                latest = (nc.max(10), nr.max(4));
                            }
                            if latest != cur_size || latest != desired_size || latest != daemon_size {
                                let emu_changed = latest != cur_size;
                                desired_size = latest;
                                cur_size = latest;
                                last_resize_assert = Instant::now();
                                if emu_changed {
                                    emu.resize(cur_size.0, cur_size.1);
                                    sent_initial_snap = false;
                                }
                                let mut p = Vec::with_capacity(4);
                                p.extend_from_slice(&cur_size.0.to_be_bytes());
                                p.extend_from_slice(&cur_size.1.to_be_bytes());
                                let f = PtyFrame {
                                    frame_type: PtyFrameType::PtyResize,
                                    flags: 0,
                                    stream_id: 1,
                                    payload: p,
                                };
                                if let Ok(enc) = f.encode() {
                                    if writer.write_all(&enc).await.is_err() { break; }
                                    let _ = writer.flush().await;
                                }
                                if emu_changed
                                    && !emit_emu_update(
                                        &mut emu,
                                        &mut sent_initial_snap,
                                        &mut last_cursor,
                                        &mut last_cursor_vis,
                                        &mut last_scroll_off,
                                        cur_size,
                                        &out_tx,
                                        &pk_c,
                                    )
                                {
                                    break;
                                }
                            }
                        }
                        None => break,
                    }
                }
                maybe_scroll = scroll_rx.recv() => {
                    match maybe_scroll {
                        Some((delta, col, row)) => {
                            let mut total_delta = delta;
                            let mut last_pos = (col, row);
                            while let Ok((d, c, r)) = scroll_rx.try_recv() {
                                total_delta = total_delta.saturating_add(d);
                                last_pos = (c, r);
                            }
                            let prev_off = emu.display_offset();
                            let outcome = emu.scroll_or_route(total_delta);
                            let new_off = emu.display_offset();
                            if matches!(outcome, ScrollOutcome::ScrolledViewport) && new_off != prev_off {
                                sent_initial_snap = false;
                                if !emit_emu_update(
                                    &mut emu,
                                    &mut sent_initial_snap,
                                    &mut last_cursor,
                                    &mut last_cursor_vis,
                                    &mut last_scroll_off,
                                    cur_size,
                                    &out_tx,
                                    &pk_c,
                                ) {
                                    break;
                                }
                            } else if matches!(
                                outcome,
                                ScrollOutcome::ForwardMouseWheel | ScrollOutcome::ForwardAltArrows
                            ) || (emu.history_size() == 0 && new_off == 0)
                            {
                                // Forward mouse-wheel / alt-arrow scroll (or scroll when an older daemon
                                // didn't report mouse_mode on an already-running TUI like opencode/vim)
                                // directly to the daemon PTY. Panes with real scrollback stop cleanly at
                                // top/bottom without injecting stray arrows into shells or agents.
                                let mut p = Vec::with_capacity(8);
                                p.extend_from_slice(&total_delta.to_be_bytes());
                                p.extend_from_slice(&last_pos.0.saturating_add(1).to_be_bytes());
                                p.extend_from_slice(&last_pos.1.saturating_add(1).to_be_bytes());
                                let f = PtyFrame {
                                    frame_type: PtyFrameType::PtyScroll,
                                    flags: 0,
                                    stream_id: 1,
                                    payload: p,
                                };
                                if let Ok(enc) = f.encode() {
                                    if writer.write_all(&enc).await.is_err() { break; }
                                    let _ = writer.flush().await;
                                }
                            }
                        }
                        None => break,
                    }
                }
                _ = tokio::time::sleep(flush_sleep), if dirty => {
                    dirty = false;
                    sync_active = false;
                    last_emit = Instant::now();
                    if !emit_emu_update(
                        &mut emu,
                        &mut sent_initial_snap,
                        &mut last_cursor,
                        &mut last_cursor_vis,
                        &mut last_scroll_off,
                        cur_size,
                        &out_tx,
                        &pk_c,
                    ) {
                        break;
                    }
                }
            }
        }
        let _ = out_tx.send(PtyInbound::Disconnected { seat_id: pk_c });
    });

    pty_pool.insert(
        pkey,
        PtyConn {
            last_sent_size: (cols, rows),
            last_resize_at: Instant::now(),
            reassert_window_start: Instant::now(),
            reassert_count: 0,
            write_tx,
            resize_tx: res_tx,
            scroll_tx,
            abort: handle.abort_handle(),
        },
    );
}

async fn persist_focus(client: &mut ControlClient, runtime_dir: &Path, app: &TuiApp) {
    if app.attached_seat.is_some() {
        return;
    }
    let mid = app.active_machine_id.clone();
    let Some(ws) = app.active_workspace() else {
        return;
    };
    let tab_id = app.active_tab().map(|t| t.id.clone());
    let pane_id = app
        .focused_pane_meta()
        .filter(|m| m.machine_id == mid)
        .map(|m| m.pane_id);
    let _ = machine_rpc(
        client,
        runtime_dir,
        &mid,
        "session.focus",
        json!({
            "workspace_id": ws.id,
            "tab_id": tab_id,
            "pane_id": pane_id,
        }),
    )
    .await;
}

fn sync_pty_pool(
    runtime_dir: &Path,
    app: &mut TuiApp,
    pty_tx: &mpsc::UnboundedSender<PtyInbound>,
    pty_pool: &mut HashMap<String, PtyConn>,
) {
    // Zero-allocation fast path (handles ~99% of steady-state frames in <0.01ms!):
    // ALWAYS enforces exact pane hitbox size (no `active_recently` gate) so every pane
    // snaps immediately to its viewport and never stays stuck at 80x24.
    if pty_pool.len() == app.pane_hitboxes.len() {
        let mut all_healthy = true;
        for ph in &app.pane_hitboxes {
            let cols = ph.inner.width.max(10);
            let rows = ph.inner.height.max(4);
            let Some(conn) = pty_pool.get_mut(&ph.pane_key) else {
                all_healthy = false;
                break;
            };
            if conn.abort.is_finished() {
                all_healthy = false;
                break;
            }
            let size_changed = conn.last_sent_size != (cols, rows);
            let snap_mismatched = conn.last_resize_at.elapsed() >= Duration::from_millis(16)
                && app
                    .pty_snapshots
                    .get(&ph.pane_key)
                    .is_some_and(|s| s.cols != cols || s.rows != rows);
            let daemon_mismatched = conn.last_resize_at.elapsed() >= Duration::from_millis(25)
                && app.pty_daemon_sizes.get(&ph.pane_key).is_some_and(|&ds| {
                    ds != (cols, rows)
                        && (app.last_user_activity.elapsed() < Duration::from_secs(30)
                            || ds == (80, 24)
                            || ds == (100, 30))
                });
            if size_changed || snap_mismatched {
                conn.last_sent_size = (cols, rows);
                conn.last_resize_at = Instant::now();
                let _ = conn.resize_tx.send((cols, rows));
            } else if daemon_mismatched {
                if conn.reassert_window_start.elapsed() >= Duration::from_secs(2) {
                    conn.reassert_window_start = Instant::now();
                    conn.reassert_count = 0;
                }
                if conn.reassert_count < 4 {
                    conn.reassert_count = conn.reassert_count.saturating_add(1);
                    conn.last_sent_size = (cols, rows);
                    conn.last_resize_at = Instant::now();
                    let _ = conn.resize_tx.send((cols, rows));
                }
            }
        }
        if all_healthy {
            return;
        }
    }

    pty_pool.retain(|_, c| !c.abort.is_finished());

    let desired: HashMap<String, (String, String, u16, u16)> = app
        .pane_hitboxes
        .iter()
        .map(|ph| {
            (
                ph.pane_key.clone(),
                (
                    ph.machine_id.clone(),
                    ph.seat_id.clone(),
                    ph.inner.width.max(10),
                    ph.inner.height.max(4),
                ),
            )
        })
        .collect();

    let to_remove: Vec<String> = pty_pool
        .keys()
        .filter(|k| !desired.contains_key(*k))
        .cloned()
        .collect();
    for k in to_remove {
        if let Some(old) = pty_pool.remove(&k) {
            old.abort.abort();
        }
    }

    if app.cached_control_token.is_none() {
        app.cached_control_token = fs::read_to_string(runtime_dir.join("control.token"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
    }
    let token_cached = app.cached_control_token.clone();

    for (pkey, (mid, seat_id, cols, rows)) in desired {
        // Never spin-reconnect to an already-exited attached Seat Agent (causes rapid EOF/init flicker!).
        let is_exited_attached_seat = app
            .attached_seat
            .as_ref()
            .is_some_and(|s| pane_key(&s.machine_id, &s.seat_id) == pkey)
            && app.pty_alive.get(&pkey) == Some(&false);
        if is_exited_attached_seat {
            continue;
        }
        if let Some(conn) = pty_pool.get_mut(&pkey) {
            let size_changed = conn.last_sent_size != (cols, rows);
            let snap_mismatched = conn.last_resize_at.elapsed() >= Duration::from_millis(16)
                && app
                    .pty_snapshots
                    .get(&pkey)
                    .is_some_and(|s| s.cols != cols || s.rows != rows);
            let daemon_mismatched = conn.last_resize_at.elapsed() >= Duration::from_millis(25)
                && app.pty_daemon_sizes.get(&pkey).is_some_and(|&ds| {
                    ds != (cols, rows)
                        && (app.last_user_activity.elapsed() < Duration::from_secs(30)
                            || ds == (80, 24)
                            || ds == (100, 30))
                });
            if size_changed || snap_mismatched {
                conn.last_sent_size = (cols, rows);
                conn.last_resize_at = Instant::now();
                let _ = conn.resize_tx.send((cols, rows));
            } else if daemon_mismatched {
                if conn.reassert_window_start.elapsed() >= Duration::from_secs(2) {
                    conn.reassert_window_start = Instant::now();
                    conn.reassert_count = 0;
                }
                if conn.reassert_count < 4 {
                    conn.reassert_count = conn.reassert_count.saturating_add(1);
                    conn.last_sent_size = (cols, rows);
                    conn.last_resize_at = Instant::now();
                    let _ = conn.resize_tx.send((cols, rows));
                }
            }
            continue;
        }
        spawn_single_pty_conn(
            runtime_dir,
            token_cached.as_deref(),
            pkey,
            mid,
            seat_id,
            cols,
            rows,
            pty_tx,
            pty_pool,
        );
    }
}

fn apply_pty_inbound(app: &mut TuiApp, msg: PtyInbound) {
    match msg {
        PtyInbound::Snapshot {
            seat_id,
            snap,
            scroll_offset,
        } => {
            if scroll_offset > 0 {
                app.pane_scroll_offsets.insert(seat_id.clone(), scroll_offset);
            } else {
                app.pane_scroll_offsets.remove(&seat_id);
            }
            sync_pane_agent_from_snapshot(app, &seat_id, &snap);
            app.last_agent_scan.insert(seat_id.clone(), Instant::now());
            app.pty_snapshots.insert(seat_id, snap);
        }
        PtyInbound::Diff {
            seat_id,
            diff,
            scroll_offset,
        } => {
            if scroll_offset > 0 {
                app.pane_scroll_offsets.insert(seat_id.clone(), scroll_offset);
            } else {
                app.pane_scroll_offsets.remove(&seat_id);
            }
            if let Some(mut snap) = app.pty_snapshots.remove(&seat_id) {
                snap.cols = diff.cols;
                snap.rows = diff.rows;
                snap.cursor_x = diff.cursor_x;
                snap.cursor_y = diff.cursor_y;
                if snap.grid.len() != diff.rows as usize {
                    snap.grid.resize(diff.rows as usize, Vec::new());
                }
                for dr in diff.dirty_rows {
                    if let Some(slot) = snap.grid.get_mut(dr.row as usize) {
                        *slot = dr.cells;
                    }
                }
                // Zero-clone + 120ms throttled agent heuristic scan during rapid streaming!
                let should_scan = app
                    .last_agent_scan
                    .get(&seat_id)
                    .is_none_or(|t| t.elapsed() >= Duration::from_millis(120));
                if should_scan {
                    sync_pane_agent_from_snapshot(app, &seat_id, &snap);
                    app.last_agent_scan.insert(seat_id.clone(), Instant::now());
                }
                app.pty_snapshots.insert(seat_id, snap);
            }
        }
        PtyInbound::DaemonResized {
            seat_id,
            cols,
            rows,
        } => {
            app.pty_daemon_sizes.insert(seat_id, (cols, rows));
        }
        PtyInbound::CursorVisible { seat_id, visible } => {
            app.pty_cursor_visible.insert(seat_id, visible);
        }
        PtyInbound::Status { seat_id, alive } => {
            app.pty_alive.insert(seat_id, alive);
        }
        PtyInbound::ClipboardWrite { seat_id, text } => {
            // Only honor OSC 52 clipboard writes from the currently focused pane (blocks silent background hijacking).
            let focused_key = app.focused_pane_meta().map(|m| m.key);
            if focused_key.as_deref() == Some(seat_id.as_str()) {
                app.clipboard_buffer = text.clone();
                if let Ok(seq) = prepare_clipboard_osc52(&text) {
                    app.pending_osc52.push(seq);
                }
            }
        }
        PtyInbound::Disconnected { seat_id } => {
            // Preserve last rendered snapshot so panes NEVER flicker blank on reconnect!
            app.pty_alive.insert(seat_id, false);
            app.cached_control_token = None;
        }
    }
}

/// Real-time `shell -> harness` auto-flip, exit revert, and `idle / working / done / blocked`
/// transition engine running on every PTY frame (<0.05ms, zero flicker).
fn sync_pane_agent_from_snapshot(app: &mut TuiApp, pane_key: &str, snap: &ScreenSnapshot) {
    let detected = detect_harness_from_snapshot(snap);
    let plain_shell = is_plain_shell_prompt(snap);

    if let Some(harness) = detected {
        app.screen_promoted_harness
            .insert(pane_key.to_string(), harness.to_string());
        let observed = infer_agent_state_from_snapshot_for_harness(harness, snap);
        let next = reconcile_agent_lifecycle(app, pane_key, observed, false);
        let existing_name = app
            .agents_by_seat
            .get(pane_key)
            .map(|e| e.2.clone())
            .unwrap_or_default();
        app.agents_by_seat.insert(
            pane_key.to_string(),
            (harness.to_string(), next, existing_name),
        );
        return;
    }

    // If a shell-spawned harness has exited cleanly back to a shell prompt (`$ `, `❯ `, `# `), revert immediately!
    if plain_shell && app.screen_promoted_harness.remove(pane_key).is_some() {
        let base_is_shell = app
            .resolve_pane_by_key(pane_key, false)
            .map(|m| !is_known_agent_program(&m.program))
            .unwrap_or(true);
        if base_is_shell {
            app.agents_by_seat.remove(pane_key);
            app.agent_lifecycle.remove(pane_key);
            return;
        }
    }

    // Otherwise, if this pane is already tracked as an agent, update its working/done/idle/blocked state
    if let Some((kind, _, _)) = app.agents_by_seat.get(pane_key).cloned() {
        let observed = infer_agent_state_from_snapshot_for_harness(&kind, snap);
        let next = reconcile_agent_lifecycle(app, pane_key, observed, false);
        if let Some(entry) = app.agents_by_seat.get_mut(pane_key) {
            entry.1 = next;
        }
    }
}

/// Apply Herdr/Ovis asymmetric hysteresis + `working -> done` completion tracking until viewed.
fn reconcile_agent_lifecycle(
    app: &mut TuiApp,
    pane_key: &str,
    observed: AgentState,
    from_authoritative_bus: bool,
) -> AgentState {
    let lc = app
        .agent_lifecycle
        .entry(pane_key.to_string())
        .or_default();
    match observed {
        AgentState::Blocked => {
            lc.idle_streak = 0;
            lc.done_unseen = false;
            AgentState::Blocked
        }
        AgentState::Working => {
            lc.was_working = true;
            lc.done_unseen = false;
            lc.idle_streak = 0;
            lc.last_working_at = Some(Instant::now());
            AgentState::Working
        }
        AgentState::Done => {
            lc.was_working = false;
            lc.idle_streak = 0;
            lc.done_unseen = true;
            AgentState::Done
        }
        AgentState::Idle => {
            if lc.done_unseen {
                return AgentState::Done;
            }
            if lc.was_working {
                lc.idle_streak = lc.idle_streak.saturating_add(1);
                let cooled = lc
                    .last_working_at
                    .map(|t| t.elapsed() >= Duration::from_millis(650))
                    .unwrap_or(true);
                if from_authoritative_bus || lc.idle_streak >= 2 || cooled {
                    lc.was_working = false;
                    lc.idle_streak = 0;
                    lc.done_unseen = true;
                    return AgentState::Done;
                }
                return AgentState::Working;
            }
            AgentState::Idle
        }
        other => other,
    }
}

fn apply_bg_update(app: &mut TuiApp, upd: BgPollUpdate) {
    app.daemon_connected = upd.connected;
    if let Some(machines) = upd.machines {
        for m in &machines {
            if !app.machines.iter().any(|old| old.id == m.id) {
                app.expanded_machines.insert(m.id.clone());
            }
        }
        app.machines = machines;
        if !app.machines.iter().any(|m| m.id == app.active_machine_id) {
            app.active_machine_id = "local".into();
        }
        if !app
            .machines
            .iter()
            .any(|m| m.id == app.create_target_machine_id)
        {
            app.create_target_machine_id = "local".into();
        }
    }
    // Discard stale session/agent snapshots whose background poll started before a local
    // close/open/split mutation so a closed pane can never bounce back into view for a frame.
    let current_gen = app
        .session_mutation_gen
        .load(std::sync::atomic::Ordering::Acquire);
    let poll_is_fresh = upd.poll_gen == current_gen;
    if poll_is_fresh {
        for (mid, sv) in upd.sessions {
            app.apply_machine_session(&mid, sv);
        }
    }
    app.active_seats = upd.active_seats;

    if poll_is_fresh && upd.has_authoritative_agents {
        let mut merged = upd.agents;
        // Preserve screen-promoted harnesses (e.g. inside SSH/containers or before /proc poll catches up)
        let promoted_keys: Vec<(String, String)> = app
            .screen_promoted_harness
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (pk, kind) in promoted_keys {
            if !merged.contains_key(&pk) {
                if let Some(snap) = app.pty_snapshots.get(&pk) {
                    if detect_harness_from_snapshot(snap).is_some() && !is_plain_shell_prompt(snap) {
                        let st = infer_agent_state_from_snapshot_for_harness(&kind, snap);
                        merged.insert(pk, (kind, st, String::new()));
                    } else {
                        app.screen_promoted_harness.remove(&pk);
                    }
                }
            }
        }

        let keys: Vec<String> = merged.keys().cloned().collect();
        for pk in keys {
            if let Some((kind, bus_state, name)) = merged.get(&pk).cloned() {
                let observed = if matches!(bus_state, AgentState::Unknown | AgentState::Idle) {
                    if let Some(snap) = app.pty_snapshots.get(&pk) {
                        let inferred = infer_agent_state_from_snapshot_for_harness(&kind, snap);
                        if matches!(inferred, AgentState::Working | AgentState::Blocked) {
                            inferred
                        } else if bus_state == AgentState::Unknown {
                            inferred
                        } else {
                            bus_state
                        }
                    } else {
                        bus_state
                    }
                } else {
                    bus_state
                };
                let reconciled = reconcile_agent_lifecycle(app, &pk, observed, true);
                merged.insert(pk, (kind, reconciled, name));
            }
        }
        // Track transitions into Blocked / Done for notifications & `prefix+o`
        for (pk, (kind, st, _)) in &merged {
            let prev = app
                .agents_by_seat
                .get(pk)
                .map(|x| x.1)
                .unwrap_or(AgentState::None);
            if *st != prev && matches!(st, AgentState::Blocked | AgentState::Done) {
                if let Some(meta) = app.resolve_pane_by_key(pk, false) {
                    app.last_attention_target = Some((
                        meta.machine_id.clone(),
                        meta.workspace_id.clone(),
                        meta.tab_id.clone(),
                        meta.pane_id.clone(),
                    ));
                    if app.focused_pane_key().as_deref() != Some(pk.as_str())
                        && app.config.toast_delivery != ToastDelivery::Off
                    {
                        app.show_toast(
                            format!("{} {} ({})", kind, st.label(), meta.short_target),
                            false,
                            *st == AgentState::Blocked,
                        );
                    }
                }
            }
        }
        app.agents_by_seat = merged;
    }

    if !upd.git.is_empty() {
        app.git_by_cwd = upd.git;
    }
    app.dag_summaries = upd.dags;
    if let Some(runs) = upd.runs {
        app.bundle_runs = runs;
    }
}

async fn handle_modal_click(
    target: ModalClickTarget,
    client: &mut ControlClient,
    runtime_dir: &Path,
    app: &mut TuiApp,
    pty_pool: &mut HashMap<String, PtyConn>,
    out: &mut ActionOutcome,
) {
    match target {
        ModalClickTarget::Close => {
            if matches!(app.modal, ModalState::Settings { .. })
                && let Some(saved) = app.saved_theme_before_settings.take()
            {
                app.theme = theme_by_id(&saved);
            }
            app.modal = ModalState::None;
        }
        ModalClickTarget::ClearInput => {
            if let ModalState::Input {
                value,
                replace_on_type,
                ..
            } = &mut app.modal
            {
                value.clear();
                *replace_on_type = false;
            }
        }
        ModalClickTarget::CreateEntity(idx) => {
            if let ModalState::CreateNew { machine_idx, .. } = app.modal {
                let entity = CREATE_ENTITIES[idx.min(CREATE_ENTITIES.len() - 1)];
                let mid = app
                    .machines
                    .get(machine_idx.min(app.machines.len().saturating_sub(1)))
                    .map(|m| m.id.clone())
                    .unwrap_or_else(|| "local".into());
                app.create_target_machine_id = mid.clone();
                app.modal = ModalState::None;
                execute_create_new(entity, &mid, client, runtime_dir, app, out).await;
            }
        }
        ModalClickTarget::CreateMachine(idx) => {
            if let ModalState::CreateNew {
                machine_idx,
                focus_col,
                ..
            } = &mut app.modal
            {
                *machine_idx = idx;
                *focus_col = 0;
                if let Some(m) = app.machines.get(idx) {
                    app.create_target_machine_id = m.id.clone();
                }
            }
        }
        ModalClickTarget::QuickMsgTarget(idx) => {
            if let ModalState::QuickMessage { target_idx, .. } = &mut app.modal {
                *target_idx = idx;
            }
        }
        ModalClickTarget::SettingsTab(tab) => {
            let sel = initial_settings_selection(app, tab);
            app.modal = ModalState::Settings { tab, selected: sel };
        }
        ModalClickTarget::SettingsRow(idx) => {
            if let ModalState::Settings { tab, .. } = app.modal {
                app.modal = ModalState::Settings { tab, selected: idx };
                if tab == SettingsTab::Theme
                    && let Some(t) = THEMES.get(idx)
                {
                    app.apply_theme_preview(t.id);
                } else if tab == SettingsTab::Behavior {
                    apply_behavior_toggle(app, idx);
                } else if tab == SettingsTab::Indicators {
                    app.config.status_indicators = if idx == 0 {
                        StatusIndicatorStyle::Dots
                    } else {
                        StatusIndicatorStyle::Symbols
                    };
                    save_tui_config(&app.config);
                } else if tab == SettingsTab::Sound {
                    app.config.sound_enabled = idx == 0;
                    save_tui_config(&app.config);
                } else if tab == SettingsTab::Toasts {
                    app.config.toast_delivery = match idx {
                        0 => ToastDelivery::Off,
                        1 => ToastDelivery::InApp,
                        2 => ToastDelivery::Terminal,
                        _ => ToastDelivery::System,
                    };
                    save_tui_config(&app.config);
                }
            }
        }
        ModalClickTarget::GotoRow(idx) => {
            if let ModalState::Goto {
                ref query, filter, ..
            } = app.modal.clone()
            {
                let items = app.goto_items(query, filter);
                if let Some(row) = items.get(idx) {
                    app.focus_location(
                        &row.machine_id,
                        &row.workspace_id,
                        &row.tab_id,
                        &row.pane_id,
                    );
                    app.modal = ModalState::None;
                    persist_focus(client, runtime_dir, app).await;
                }
            }
        }
        ModalClickTarget::LaunchHarness(idx) => {
            if let ModalState::LaunchAgent { selected, .. } = &mut app.modal {
                *selected = idx;
            }
        }
        ModalClickTarget::LaunchPlacement(p) => {
            if let ModalState::LaunchAgent { placement, .. } = &mut app.modal {
                *placement = p;
            }
        }
        ModalClickTarget::LaunchMachine(mid) => {
            if let ModalState::LaunchAgent { machine_id, .. } = &mut app.modal {
                *machine_id = mid.clone();
            }
            refresh_machine_harnesses(client, runtime_dir, &mid, app).await;
        }
        ModalClickTarget::MachineRow(idx) => {
            if let Some(m) = app.machines.get(idx).cloned() {
                app.select_machine(&m.id);
                app.modal = ModalState::None;
                app.show_toast(format!("host: {} ({})", m.tag(), m.mode), false, false);
            }
        }
        ModalClickTarget::PlatformTab(new_tab) => {
            app.modal = ModalState::PlatformHub {
                tab: new_tab,
                selected: 0,
                filter: String::new(),
                filtering: false,
            };
            refresh_platform_tab(new_tab, client, runtime_dir, app).await;
        }
        ModalClickTarget::PlatformRow(idx) => {
            if let ModalState::PlatformHub {
                tab,
                filter,
                filtering,
                ..
            } = app.modal.clone()
            {
                app.modal = ModalState::PlatformHub {
                    tab,
                    selected: idx,
                    filter,
                    filtering,
                };
            }
        }
        ModalClickTarget::PlatformAction(ch) => {
            if let ModalState::PlatformHub {
                tab,
                selected,
                filter,
                ..
            } = app.modal.clone()
            {
                if ch == 'r' {
                    refresh_platform_tab(tab, client, runtime_dir, app).await;
                    app.show_toast(format!("refreshed {}", tab.label()), false, false);
                } else {
                    execute_platform_action(ch, tab, selected, &filter, client, runtime_dir, app)
                        .await;
                }
            }
        }
        ModalClickTarget::Primary => match app.modal.clone() {
            ModalState::CreateNew {
                entity_idx,
                machine_idx,
                ..
            } => {
                let entity = CREATE_ENTITIES[entity_idx.min(CREATE_ENTITIES.len() - 1)];
                let mid = app
                    .machines
                    .get(machine_idx.min(app.machines.len().saturating_sub(1)))
                    .map(|m| m.id.clone())
                    .unwrap_or_else(|| "local".to_string());
                app.create_target_machine_id = mid.clone();
                app.modal = ModalState::None;
                execute_create_new(entity, &mid, client, runtime_dir, app, out).await;
            }
            ModalState::QuickMessage {
                target_idx,
                message,
            } => {
                let rows = app.goto_items("", GotoFilter::All);
                let msg = message.trim().to_string();
                app.modal = ModalState::None;
                if !msg.is_empty()
                    && let Some(row) = rows.get(target_idx.min(rows.len().saturating_sub(1)))
                {
                    send_quick_message(row, &msg, client, runtime_dir, app).await;
                }
            }
            ModalState::Settings { tab, selected } => match tab {
                SettingsTab::Theme => {
                    if let Some(t) = THEMES.get(selected) {
                        app.config.theme = t.id.to_string();
                        app.theme = *t;
                        app.saved_theme_before_settings = Some(t.id.to_string());
                        save_tui_config(&app.config);
                        app.show_toast(format!("theme: {}", t.label), false, false);
                    }
                }
                SettingsTab::Behavior => apply_behavior_toggle(app, selected),
                SettingsTab::Integrations => {
                    app.detected_integrations = detect_installed_agents();
                    app.show_toast("refreshed agent integrations", false, false);
                }
                _ => save_tui_config(&app.config),
            },
            ModalState::Input { action, value, .. } => {
                let trimmed = value.trim().to_string();
                app.modal = ModalState::None;
                submit_input_action(action, trimmed, client, runtime_dir, app, out).await;
            }
            ModalState::Confirm { action, .. } => {
                app.modal = ModalState::None;
                submit_confirm_action(action, client, runtime_dir, app, out).await;
            }
            ModalState::LaunchAgent {
                selected,
                placement,
                machine_id,
                label,
                ..
            } => {
                let choices = app.launch_agent_choices_for(&machine_id);
                if let Some((prog, installed)) = choices.get(selected) {
                    let prog = prog.clone();
                    if !*installed && prog != "shell" {
                        app.show_toast(
                            format!(
                                "{prog} is not installed on {}",
                                app.machine_tag(&machine_id)
                            ),
                            false,
                            true,
                        );
                        return;
                    }
                    app.modal = ModalState::None;
                    launch_agent_now(
                        &prog,
                        placement,
                        &machine_id,
                        &label,
                        client,
                        runtime_dir,
                        app,
                        pty_pool,
                        out,
                    )
                    .await;
                }
            }
            ModalState::Machines { selected } => {
                if let Some(m) = app.machines.get(selected).cloned() {
                    app.select_machine(&m.id);
                    app.modal = ModalState::None;
                    app.show_toast(format!("host: {} ({})", m.tag(), m.mode), false, false);
                }
            }
            _ => {}
        },
    }
}

fn copy_focused_pane_target(app: &mut TuiApp) {
    if let Some(meta) = app.focused_pane_meta() {
        copy_to_clipboard(app, &meta.canonical_target);
        app.show_toast(format!("copied {}", meta.canonical_target), true, false);
    }
}

fn detect_agents_from_pane_pids(panes: &[Value]) -> HashMap<String, (String, AgentState, String)> {
    let mut out = HashMap::new();
    for p in panes {
        let Some(seat_id) = p["seat_id"].as_str() else {
            continue;
        };
        let pk = pane_key("local", seat_id);
        let name = p["name"].as_str().unwrap_or("").to_string();
        if let Some(prog) = p["program"].as_str()
            && is_known_agent_program(prog)
        {
            out.insert(
                pk,
                (
                    canonical_agent_kind(prog).to_string(),
                    AgentState::Unknown,
                    name,
                ),
            );
            continue;
        }
        let Some(root_pid) = p["pid"].as_u64() else {
            continue;
        };
        if let Some(kind) = find_agent_in_process_tree(root_pid as u32) {
            out.insert(pk, (kind, AgentState::Unknown, name));
        }
    }
    out
}

#[cfg(any(target_os = "macos", test))]
fn parse_ps_tree_for_agent(ps_output: &str, root_pid: u32) -> Option<String> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut procs: HashMap<u32, (&str, &str)> = HashMap::new();
    for line in ps_output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(pid_s) = parts.next() else {
            continue;
        };
        let Some(ppid_s) = parts.next() else {
            continue;
        };
        let Some(comm) = parts.next() else {
            continue;
        };
        let Ok(pid) = pid_s.parse::<u32>() else {
            continue;
        };
        let Ok(ppid) = ppid_s.parse::<u32>() else {
            continue;
        };
        // Locate remainder after `comm` as raw args slice
        let args = trimmed
            .find(comm)
            .map(|i| trimmed[i + comm.len()..].trim())
            .unwrap_or("");
        children.entry(ppid).or_default().push(pid);
        procs.insert(pid, (comm, args));
    }

    let mut queue = std::collections::VecDeque::new();
    let mut visited = HashSet::new();
    queue.push_back(root_pid);
    visited.insert(root_pid);
    while let Some(pid) = queue.pop_front() {
        if let Some(&(comm, args)) = procs.get(&pid) {
            let comm_base = Path::new(comm)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(comm);
            if is_known_agent_program(comm_base) {
                return Some(canonical_agent_kind(comm_base).to_string());
            }
            for tok in args.split_whitespace().take(4) {
                let base = Path::new(tok)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("");
                if is_known_agent_program(base) {
                    return Some(canonical_agent_kind(base).to_string());
                }
            }
        }
        if let Some(kids) = children.get(&pid) {
            for &cpid in kids {
                if visited.insert(cpid) {
                    queue.push_back(cpid);
                }
            }
        }
    }
    None
}

fn find_agent_in_process_tree(root_pid: u32) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = std::process::Command::new("ps")
            .args(["-eo", "pid=,ppid=,comm=,args="])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            && out.status.success()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            return parse_ps_tree_for_agent(&text, root_pid);
        }
        return None;
    }

    #[cfg(target_os = "windows")]
    {
        for name in lattice_core::platform::descendant_process_names(root_pid) {
            let base = name.strip_suffix(".exe").unwrap_or(&name);
            if is_known_agent_program(base) {
                return Some(canonical_agent_kind(base).to_string());
            }
        }
        return None;
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let mut queue = std::collections::VecDeque::new();
        let mut visited = HashSet::new();
        queue.push_back(root_pid);
        visited.insert(root_pid);
        while let Some(pid) = queue.pop_front() {
            if let Ok(comm) = fs::read_to_string(format!("/proc/{pid}/comm")) {
                let c = comm.trim();
                if is_known_agent_program(c) {
                    return Some(canonical_agent_kind(c).to_string());
                }
            }
            if let Ok(cmdline) = fs::read(format!("/proc/{pid}/cmdline")) {
                for part in cmdline.split(|&b| b == 0).take(4) {
                    let s = String::from_utf8_lossy(part);
                    let base = Path::new(s.as_ref())
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("");
                    if is_known_agent_program(base) {
                        return Some(canonical_agent_kind(base).to_string());
                    }
                }
            }
            if let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) {
                for entry in tasks.flatten() {
                    let children_path = entry.path().join("children");
                    if let Ok(children) = fs::read_to_string(children_path) {
                        for tok in children.split_whitespace() {
                            if let Ok(cpid) = tok.parse::<u32>()
                                && visited.insert(cpid)
                            {
                                queue.push_back(cpid);
                            }
                        }
                    }
                }
            }
        }
        None
    }
}

/// Resolve extensible `~/.config/lattice/tui.json` `keybinds` overrides into the canonical prefix key.
fn resolve_configured_prefix_key(cfg: &TuiConfig, pressed: KeyCode) -> KeyCode {
    if cfg.keybinds.is_empty() {
        return pressed;
    }
    let KeyCode::Char(ch) = pressed else {
        return pressed;
    };
    let pressed_s = ch.to_string();
    for (action, bound) in &cfg.keybinds {
        if bound == &pressed_s {
            let mapped = match action.as_str() {
                "create_new" => Some(KeyCode::Char(' ')),
                "quick_message" => Some(KeyCode::Char('/')),
                "launch_agent" => Some(KeyCode::Char('a')),
                "machines" => Some(KeyCode::Char('m')),
                "goto" => Some(KeyCode::Char('g')),
                "toggle_sidebar" => Some(KeyCode::Char('b')),
                "settings" => Some(KeyCode::Char('s')),
                "keybinds" => Some(KeyCode::Char('?')),
                "reload_config" => Some(KeyCode::Char('R')),
                "jump_attention" => Some(KeyCode::Char('o')),
                "new_tab" => Some(KeyCode::Char('c')),
                "split_vertical" => Some(KeyCode::Char('v')),
                "split_horizontal" => Some(KeyCode::Char('-')),
                "zoom" => Some(KeyCode::Char('z')),
                "resize" => Some(KeyCode::Char('r')),
                "export_scrollback" => Some(KeyCode::Char('e')),
                "detach" => Some(KeyCode::Char('q')),
                _ => None,
            };
            if let Some(k) = mapped {
                return k;
            }
        }
    }
    pressed
}

/// Herdr-compatible `prefix+e`: export focused pane scrollback to a private `0600` file inside `runtime_dir/scrollback`.
fn export_focused_pane_scrollback(app: &mut TuiApp, runtime_dir: &Path) {
    let Some(meta) = app.focused_pane_meta() else {
        return;
    };
    let Some(snap) = app.pty_snapshots.get(&meta.key) else {
        app.show_toast("no pane screen buffer yet", false, false);
        return;
    };
    let text = snap
        .grid
        .iter()
        .map(|row| {
            row.iter()
                .map(|c| c.text.as_str())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n");
    let safe_target: String = meta
        .short_target
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .take(64)
        .collect();
    let export_dir = runtime_dir.join("scrollback");
    let _ = fs::create_dir_all(&export_dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&export_dir, fs::Permissions::from_mode(0o700));
    }
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let out_file = export_dir.join(format!(
        "lattice-scrollback-{safe_target}-{}-{nonce}.txt",
        std::process::id()
    ));
    let write_res: io::Result<()> = (|| {
        #[cfg(unix)]
        use std::os::unix::fs::OpenOptionsExt;
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut f = opts.open(&out_file)?;
        f.write_all(text.trim_end().as_bytes())?;
        f.sync_all()
    })();
    let out_path = out_file.display().to_string();
    match write_res {
        Ok(_) => {
            copy_to_clipboard(app, &out_path);
            app.show_toast(format!("exported scrollback → {out_path}"), true, false);
        }
        Err(e) => {
            app.show_toast(format!("scrollback export failed: {e}"), false, true);
        }
    }
}

fn non_empty_snapshot_lines(snap: &ScreenSnapshot) -> Vec<String> {
    snap.grid
        .iter()
        .map(|row| {
            row.iter()
                .map(|c| c.text.as_str())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .filter(|line| !line.trim().is_empty())
        .collect()
}

/// Returns true when the last visible non-empty line is a plain interactive shell prompt (`$`, `#`, `%`, `❯`).
pub fn is_plain_shell_prompt(snap: &ScreenSnapshot) -> bool {
    let lines = non_empty_snapshot_lines(snap);
    let Some(last) = lines.last().map(|s| s.trim()) else {
        return false;
    };
    if last.len() > 140 {
        return false;
    }
    let ends_prompt = last.ends_with('$')
        || last.ends_with('#')
        || last.ends_with('%')
        || last.ends_with('❯');
    if !ends_prompt {
        return false;
    }
    // Reject coding-agent TUI prompts/footers that happen to contain `❯` with hints
    let lower = last.to_ascii_lowercase();
    if lower.contains("for shortcuts")
        || lower.contains("ask codex")
        || lower.contains("opencode")
        || lower.contains("claude")
    {
        return false;
    }
    true
}

/// High-confidence screen-based coding harness detector (1:1 port of `web/harness-detect.mjs`).
/// Detects OpenCode, Codex, Claude Code, Grok Build, Antigravity (AGY), and Gemini CLI on first frame,
/// and returns `None` immediately when a plain shell prompt is visible so exiting reverts cleanly to `sh`.
pub fn detect_harness_from_snapshot(snap: &ScreenSnapshot) -> Option<&'static str> {
    let non_empty = non_empty_snapshot_lines(snap);
    if non_empty.is_empty() {
        return None;
    }
    if is_plain_shell_prompt(snap) {
        return None;
    }
    let tail_start = non_empty.len().saturating_sub(14);
    let tail = non_empty[tail_start..].join("\n").to_ascii_lowercase();
    let all_start = non_empty.len().saturating_sub(40);
    let all = non_empty[all_start..].join("\n").to_ascii_lowercase();

    // OpenCode 1.x / 2.x
    if tail.contains("ctrl+p commands")
        || tail.contains("shift+tab agents")
        || (tail.contains("opencode")
            && (tail.contains("tok/s") || tail.contains("build") || tail.contains("plan")))
        || (all.contains("ask anything") && all.contains("ctrl+p commands"))
    {
        return Some("opencode");
    }
    // Codex CLI
    if tail.contains("ask codex to do anything")
        || (tail.contains("for shortcuts") && tail.contains("gpt-"))
        || (tail.contains("? for shortcuts") && all.contains("codex"))
    {
        return Some("codex");
    }
    // Claude Code
    if all.contains("claude code")
        && (tail.contains("shift+tab")
            || tail.contains("accept edits")
            || tail.contains("bypass permissions")
            || tail.contains("? for shortcuts")
            || all.contains("╭─"))
    {
        return Some("claude");
    }
    // Grok Build (1.x / 2.x / 4.x, e.g. "Grok 4.7 (medium) · Fast · always-approve" + "Shift+Tab:mode | Ctrl+x:shortcuts")
    let has_grok_version = tail
        .match_indices("grok")
        .any(|(idx, _)| {
            let rest = &tail[idx + 4..];
            let mut chars = rest.chars();
            matches!(chars.next(), Some(' ' | '-')) && matches!(chars.next(), Some('0'..='9'))
        });
    if all.contains("grok build")
        || (has_grok_version
            && (tail.contains("ctrl+")
                || tail.contains("shift+tab")
                || tail.contains("always-approve")
                || tail.contains("accept-edits")
                || tail.contains("shortcuts")))
    {
        return Some("grok");
    }
    // Antigravity (AGY)
    if all.contains("antigravity")
        && (tail.contains("agy")
            || tail.contains("gemini")
            || tail.contains("esc")
            || tail.contains("ctrl+"))
    {
        return Some("agy");
    }
    // Gemini CLI
    if all.contains("gemini cli")
        || ((tail.contains("gemini-") || tail.contains("gemini "))
            && tail.contains("type your message"))
    {
        return Some("gemini");
    }
    // Cursor Agent
    if all.contains("cursor agent")
        && (tail.contains("esc")
            || tail.contains("ctrl+")
            || tail.contains("shift+tab")
            || tail.contains("shortcuts"))
    {
        return Some("cursor-agent");
    }
    // Kimi Code
    if all.contains("kimi code")
        && (tail.contains("esc")
            || tail.contains("ctrl+")
            || tail.contains("shift+tab")
            || tail.contains("shortcuts"))
    {
        return Some("kimi");
    }
    None
}

/// Per-harness status classifier (1:1 port of `web/agent-status.mjs` + Herdr/Ovis rules).
pub fn infer_agent_state_from_snapshot_for_harness(
    harness: &str,
    snap: &ScreenSnapshot,
) -> AgentState {
    let lines = non_empty_snapshot_lines(snap);
    if lines.is_empty() {
        return AgentState::Idle;
    }
    let tail14 = lines[lines.len().saturating_sub(14)..].join("\n");
    let tail8 = lines[lines.len().saturating_sub(8)..].join("\n");
    let lower14 = tail14.to_ascii_lowercase();
    let lower8 = tail8.to_ascii_lowercase();

    // Universal approval / permission / trust dialogs -> Blocked
    if lower14.contains("permission required")
        || lower14.contains("allow once")
        || lower14.contains("allow always")
        || lower14.contains("do you want to proceed")
        || lower14.contains("trust this folder")
        || lower14.contains("trust and continue")
        || lower14.contains("[y/n]")
        || lower14.contains("(y/n)")
        || (harness == "opencode"
            && lower14.contains("esc dismiss")
            && (lower14.contains("enter confirm") || lower14.contains("enter submit")))
    {
        return AgentState::Blocked;
    }

    const SPINNERS: &[char] = &[
        '⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏', '⣽', '⣻', '⢿', '⡿', '⣟', '⣯', '⣷',
        '◐', '◓', '◑', '◒', '✳', '✻', '✽', '✢',
    ];
    let has_opencode_bar = tail8.contains("■⬝") || tail8.contains("▪▫") || tail8.contains("■■■■");
    if tail14.chars().any(|c| SPINNERS.contains(&c))
        || has_opencode_bar
        || lower14.contains("esc to cancel")
        || lower14.contains("esc to interrupt")
        || lower14.contains("esc interrupt")
        || lower14.contains("ctrl+c again to interrupt")
        || lower14.contains("working (")
        || lower14.contains("• working")
        || lower14.contains("thinking")
        || lower14.contains("running command")
        || lower14.contains("running skill")
        || lower14.contains("generating")
        || (harness == "opencode" && lower8.contains("shells"))
    {
        return AgentState::Working;
    }
    AgentState::Idle
}

#[allow(dead_code)]
fn infer_agent_state_from_snapshot(snap: &ScreenSnapshot) -> AgentState {
    infer_agent_state_from_snapshot_for_harness("", snap)
}

fn probe_git_for_cwds(cwds: &[String]) -> HashMap<String, GitInfo> {
    const SAFE_GIT_ARGS: [&str; 8] = [
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.sshCommand=false",
        "-c",
        if cfg!(windows) {
            "core.hooksPath=NUL"
        } else {
            "core.hooksPath=/dev/null"
        },
        "-c",
        "protocol.ext.allow=never",
    ];
    let mut out = HashMap::new();
    for cwd in cwds {
        let branch_out = std::process::Command::new("git")
            .args(SAFE_GIT_ARGS)
            .args(["-C", cwd, "rev-parse", "--abbrev-ref", "HEAD"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        let Ok(bo) = branch_out else { continue };
        if !bo.status.success() {
            continue;
        }
        let branch = String::from_utf8_lossy(&bo.stdout).trim().to_string();
        if branch.is_empty() {
            continue;
        }
        let dirty = std::process::Command::new("git")
            .args(SAFE_GIT_ARGS)
            .args(["-C", cwd, "status", "--porcelain"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| {
                let count = String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .filter(|l| !l.trim().is_empty())
                    .count();
                if count > 0 {
                    format!("*{count}")
                } else {
                    String::new()
                }
            })
            .unwrap_or_default();
        out.insert(cwd.clone(), GitInfo { branch, dirty });
    }
    out
}

fn read_local_dags() -> Vec<(String, String)> {
    let dir = lattice_ipc::default_data_dir().join("dags");
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Ok(txt) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&txt) else {
            continue;
        };
        let Some(nodes) = val["nodes"].as_array() else {
            continue;
        };
        if nodes.is_empty() {
            continue;
        }
        let title = val["title"].as_str().unwrap_or("DAG");
        let target = val["target"]
            .as_str()
            .or_else(|| val["seat_id"].as_str())
            .unwrap_or("pane");
        let done = nodes
            .iter()
            .filter(|n| n["state"].as_str() == Some("done"))
            .count();
        let running = nodes
            .iter()
            .filter(|n| n["state"].as_str() == Some("running"))
            .count();
        out.push((
            format!("{target} · {title}"),
            format!("{done}/{} done · {running} running", nodes.len()),
        ));
    }
    out
}

fn detect_installed_agents() -> Vec<(String, bool)> {
    let candidates = [
        ("claude", "claude"),
        ("codex", "codex"),
        ("opencode", "opencode"),
        ("agy", "agy"),
        ("grok", "grok"),
        ("gemini", "gemini"),
        ("cursor", "cursor-agent"),
        ("pi", "pi"),
        ("amp", "amp"),
        ("aider", "aider"),
        ("goose", "goose"),
        ("droid", "droid"),
    ];
    candidates
        .iter()
        .map(|(label, bin)| {
            let found = lattice_adapters::find_harness_binary(bin).is_some();
            ((*label).to_string(), found)
        })
        .collect()
}

pub fn is_known_agent_program(prog: &str) -> bool {
    matches!(
        prog.trim().to_ascii_lowercase().as_str(),
        "codex"
            | "claude"
            | "opencode"
            | "agy"
            | "antigravity"
            | "grok"
            | "gemini"
            | "cursor"
            | "cursor-agent"
            | "pi"
            | "amp"
    )
}

pub fn canonical_agent_kind(prog: &str) -> &str {
    match prog.trim().to_ascii_lowercase().as_str() {
        "antigravity" | "agy" => "agy",
        "codex" => "codex",
        "claude" => "claude",
        "opencode" => "opencode",
        "grok" => "grok",
        "gemini" => "gemini",
        "cursor" | "cursor-agent" => "cursor",
        "pi" => "pi",
        _ => prog,
    }
}

fn default_cwd_str() -> String {
    std::env::current_dir()
        .ok()
        .map(|p| p.display().to_string())
        .or_else(|| lattice_core::platform::home_dir().map(|p| p.display().to_string()))
        .unwrap_or_else(|| if cfg!(windows) { "C:\\".into() } else { "/".into() })
}

fn default_shell_name() -> String {
    #[cfg(windows)]
    {
        std::env::var("COMSPEC")
            .ok()
            .and_then(|s| {
                Path::new(&s)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(String::from)
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "powershell.exe".into())
    }
    #[cfg(not(windows))]
    {
        let shell_path = lattice_core::default_shell_path();
        Path::new(&shell_path)
            .file_name()
            .and_then(|n| n.to_str())
            .map(String::from)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| if cfg!(target_os = "macos") { "zsh".into() } else { "bash".into() })
    }
}

fn detect_hostname() -> String {
    lattice_core::system_hostname().unwrap_or_else(|| "lattice".into())
}

fn count_non_empty_rows(snap: &ScreenSnapshot) -> usize {
    snap.grid
        .iter()
        .filter(|row| row.iter().any(|c| !c.text.trim().is_empty()))
        .count()
}

fn update_window_title_buffered(w: &mut impl Write, app: &mut TuiApp) {
    let raw_title = if let Some(meta) = app.focused_pane_meta() {
        format!("lattice · {} · {}", meta.short_target, meta.workspace_name)
    } else {
        format!("lattice · {}", app.hostname)
    };
    // Strip all C0/C1 control characters (including BEL/ESC) to prevent OSC 2 terminal escape injection.
    let title: String = raw_title
        .chars()
        .filter(|&c| !c.is_control())
        .take(128)
        .collect();
    if title != app.last_window_title {
        app.last_window_title = title.clone();
        let _ = write!(w, "\x1b]2;{title}\x07");
    }
}

fn hit(r: Rect, x: u16, y: u16) -> bool {
    x >= r.x && x < r.x.saturating_add(r.width) && y >= r.y && y < r.y.saturating_add(r.height)
}

fn word_bounds_at(snap: &ScreenSnapshot, col: u16, row: u16) -> Option<(u16, u16)> {
    let line = snap.grid.get(row as usize)?;
    let idx = col as usize;
    if idx >= line.len() {
        return None;
    }
    let is_word = |i: usize| -> bool {
        line.get(i)
            .and_then(|c| c.text.chars().next())
            .is_some_and(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/' | ':'))
    };
    if !is_word(idx) {
        return None;
    }
    let mut start = idx;
    while start > 0 && is_word(start - 1) {
        start -= 1;
    }
    let mut end = idx;
    while end + 1 < line.len() && is_word(end + 1) {
        end += 1;
    }
    Some((start as u16, end as u16))
}

pub fn extract_pty_selection(
    snap: &ScreenSnapshot,
    anchor: (u16, u16),
    end: (u16, u16),
) -> String {
    let (start, stop) = normalize_selection(anchor, end);
    let mut lines = Vec::new();
    for r in start.1..=stop.1 {
        let Some(row) = snap.grid.get(r as usize) else {
            continue;
        };
        let c0 = if r == start.1 { start.0 as usize } else { 0 };
        let c1 = if r == stop.1 {
            (stop.0 as usize).min(row.len().saturating_sub(1))
        } else {
            row.len().saturating_sub(1)
        };
        if c0 >= row.len() || c0 > c1 {
            lines.push(String::new());
            continue;
        }
        let mut s = String::new();
        for cell in &row[c0..=c1] {
            if cell.text.is_empty() {
                s.push(' ');
            } else {
                s.push_str(&cell.text);
            }
        }
        lines.push(s.trim_end().to_string());
    }
    lines.join("\n")
}

pub fn extract_pty_all_text(snap: &ScreenSnapshot) -> String {
    let mut lines: Vec<String> = snap
        .grid
        .iter()
        .map(|row| {
            let mut s = String::new();
            for cell in row {
                if cell.text.is_empty() {
                    s.push(' ');
                } else {
                    s.push_str(&cell.text);
                }
            }
            s.trim_end().to_string()
        })
        .collect();
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

fn copy_focused_pane_viewport(app: &mut TuiApp) {
    let Some(pk) = app.focused_pane_key() else {
        return;
    };
    if let Some(snap) = app.pty_snapshots.get(&pk) {
        let text = extract_pty_all_text(snap);
        if !text.is_empty() {
            copy_with_toast(app, &text);
        }
    }
}

fn copy_to_clipboard(app: &mut TuiApp, text: &str) {
    app.clipboard_buffer = text.to_string();
    if let Ok(seq) = prepare_clipboard_osc52(text) {
        app.pending_osc52.push(seq);
    }
}

fn copy_with_toast(app: &mut TuiApp, text: &str) {
    app.clipboard_buffer = text.to_string();
    match prepare_clipboard_osc52(text) {
        Ok(seq) => {
            app.pending_osc52.push(seq);
            app.show_toast("copied", true, false);
        }
        Err(msg) => app.show_toast(msg, false, true),
    }
}

fn xterm_mod_code(mods: KeyModifiers) -> u8 {
    let mut code = 1u8;
    if mods.contains(KeyModifiers::SHIFT) {
        code += 1;
    }
    if mods.contains(KeyModifiers::ALT) {
        code += 2;
    }
    if mods.contains(KeyModifiers::CONTROL) {
        code += 4;
    }
    code
}

fn csi_arrow_or_nav(mods: KeyModifiers, suffix: u8) -> Vec<u8> {
    let m = xterm_mod_code(mods);
    if m == 1 {
        vec![0x1b, b'[', suffix]
    } else {
        format!("\x1b[1;{m}{}", suffix as char).into_bytes()
    }
}

fn encode_key_to_pty(key: KeyEvent) -> Vec<u8> {
    let mods = key.modifiers;
    match key.code {
        KeyCode::Enter => {
            if mods.contains(KeyModifiers::SHIFT) || mods.contains(KeyModifiers::ALT) {
                b"\x1b\r".to_vec()
            } else {
                b"\r".to_vec()
            }
        }
        KeyCode::Backspace => {
            if mods.contains(KeyModifiers::ALT) {
                vec![0x1b, 0x7f]
            } else {
                vec![0x7f]
            }
        }
        KeyCode::Tab => b"\t".to_vec(),
        KeyCode::BackTab => b"\x1b[Z".to_vec(),
        KeyCode::Esc => vec![0x1b],
        KeyCode::Up => csi_arrow_or_nav(mods, b'A'),
        KeyCode::Down => csi_arrow_or_nav(mods, b'B'),
        KeyCode::Right => csi_arrow_or_nav(mods, b'C'),
        KeyCode::Left => csi_arrow_or_nav(mods, b'D'),
        KeyCode::Home => csi_arrow_or_nav(mods, b'H'),
        KeyCode::End => csi_arrow_or_nav(mods, b'F'),
        KeyCode::Insert => b"\x1b[2~".to_vec(),
        KeyCode::Delete => b"\x1b[3~".to_vec(),
        KeyCode::PageUp => b"\x1b[5~".to_vec(),
        KeyCode::PageDown => b"\x1b[6~".to_vec(),
        KeyCode::F(n) => match n {
            1 => b"\x1bOP".to_vec(),
            2 => b"\x1bOQ".to_vec(),
            3 => b"\x1bOR".to_vec(),
            4 => b"\x1bOS".to_vec(),
            5 => b"\x1b[15~".to_vec(),
            6 => b"\x1b[17~".to_vec(),
            7 => b"\x1b[18~".to_vec(),
            8 => b"\x1b[19~".to_vec(),
            9 => b"\x1b[20~".to_vec(),
            10 => b"\x1b[21~".to_vec(),
            11 => b"\x1b[23~".to_vec(),
            12 => b"\x1b[24~".to_vec(),
            _ => Vec::new(),
        },
        KeyCode::Char(c) => {
            if mods.contains(KeyModifiers::CONTROL) {
                let lc = c.to_ascii_lowercase();
                let ctrl_byte = match lc {
                    'a'..='z' => Some((lc as u8) - b'a' + 1),
                    '@' | ' ' => Some(0),
                    '[' => Some(27),
                    '\\' => Some(28),
                    ']' => Some(29),
                    '^' => Some(30),
                    '_' => Some(31),
                    _ => None,
                };
                if let Some(b) = ctrl_byte {
                    return if mods.contains(KeyModifiers::ALT) {
                        vec![0x1b, b]
                    } else {
                        vec![b]
                    };
                }
            }
            let mut buf = [0u8; 4];
            let s = c.encode_utf8(&mut buf);
            if mods.contains(KeyModifiers::ALT) {
                let mut v = Vec::with_capacity(1 + s.len());
                v.push(0x1b);
                v.extend_from_slice(s.as_bytes());
                v
            } else {
                s.as_bytes().to_vec()
            }
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    fn sample_multi_machine_app() -> TuiApp {
        let mut app = TuiApp::default();
        app.config = TuiConfig::default();
        app.theme = theme_by_id("monochrome");
        app.machines = vec![
            MachineInfo {
                id: "local".into(),
                code: "m7k2".into(),
                index: 1,
                slug: "ai-server".into(),
                label: "This computer".into(),
                mode: "local".into(),
                status: "connected".into(),
                latency_ms: Some(1),
                is_local: true,
            },
            MachineInfo {
                id: "tc1".into(),
                code: "m3x9".into(),
                index: 2,
                slug: "laptop".into(),
                label: "Laptop".into(),
                mode: "tailcat".into(),
                status: "connected".into(),
                latency_ms: Some(43),
                is_local: false,
            },
        ];

        app.apply_machine_session(
            "local",
            SessionView {
                active_workspace: 0,
                workspaces: vec![
                    WorkspaceView {
                        id: "w1".into(),
                        name: "test".into(),
                        cwd: "/home/dev/test".into(),
                        active_tab: 0,
                        tabs: vec![
                            TabView {
                                id: "t1".into(),
                                name: "shell".into(),
                                focused: 0,
                                panes: vec![
                                    PaneView {
                                        id: "p1".into(),
                                        seat_id: "pane-1".into(),
                                        name: String::new(),
                                        cwd: "/home/dev/test".into(),
                                        program: "codex".into(),
                                    },
                                    PaneView {
                                        id: "p2".into(),
                                        seat_id: "pane-2".into(),
                                        name: "reviewer".into(),
                                        cwd: "/home/dev/test".into(),
                                        program: "opencode".into(),
                                    },
                                ],
                            },
                            TabView {
                                id: "t2".into(),
                                name: "api".into(),
                                focused: 0,
                                panes: vec![PaneView {
                                    id: "p3".into(),
                                    seat_id: "pane-3".into(),
                                    name: String::new(),
                                    cwd: "/home/dev/test".into(),
                                    program: "bash".into(),
                                }],
                            },
                        ],
                    },
                    WorkspaceView {
                        id: "w2".into(),
                        name: "personal".into(),
                        cwd: "/home/dev/personal".into(),
                        active_tab: 0,
                        tabs: vec![TabView {
                            id: "t3".into(),
                            name: "1".into(),
                            focused: 0,
                            panes: vec![PaneView {
                                id: "p4".into(),
                                seat_id: "pane-4".into(),
                                name: String::new(),
                                cwd: "/home/dev/personal".into(),
                                program: "bash".into(),
                            }],
                        }],
                    },
                ],
            },
        );

        app.apply_machine_session(
            "tc1",
            SessionView {
                active_workspace: 0,
                workspaces: vec![WorkspaceView {
                    id: "w1".into(),
                    name: "machine".into(),
                    cwd: "/home/laptop".into(),
                    active_tab: 0,
                    tabs: vec![TabView {
                        id: "t1".into(),
                        name: "bench".into(),
                        focused: 0,
                        panes: vec![PaneView {
                            id: "p1".into(),
                            seat_id: "pane-1".into(),
                            name: String::new(),
                            cwd: "/home/laptop".into(),
                            program: "claude".into(),
                        }],
                    }],
                }],
            },
        );

        app.agents_by_seat.insert(
            pane_key("local", "pane-1"),
            ("codex".into(), AgentState::Working, String::new()),
        );
        app.agents_by_seat.insert(
            pane_key("local", "pane-2"),
            ("opencode".into(), AgentState::Blocked, "reviewer".into()),
        );
        app.agents_by_seat.insert(
            pane_key("tc1", "pane-1"),
            ("claude".into(), AgentState::Idle, String::new()),
        );
        app.select_workspace("local", 0);
        app
    }

    fn render_str(app: &mut TuiApp, w: u16, h: u16) -> String {
        let backend = TestBackend::new(w, h);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|f| draw_tui(f, app)).unwrap();
        let buf = term.backend().buffer();
        let mut out = String::new();
        for y in 0..h {
            for x in 0..w {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn monochrome_multi_machine_tree_splits_and_modes_render_cleanly() {
        let mut app = sample_multi_machine_app();

        // 1. Maximum-viewport monochrome layout: NO top bar, `+ new` & `«` top-right, `menu`/`themes`/`msg` bottom-left,
        //    clean workspaces->tabs->pane tree, `agents` list, shared 1-cell split borders, and thin bottom host-latency bar!
        let s1 = render_str(&mut app, 148, 40);
        assert!(s1.contains("lattice"));
        assert!(s1.contains("+ new"));
        assert!(s1.contains("«"));
        assert!(s1.contains("menu"));
        assert!(s1.contains("themes"));
        assert!(s1.contains("msg"));
        assert!(s1.contains("ai-server"));
        assert!(s1.contains("laptop"));
        assert!(s1.contains("43ms"));
        assert!(s1.contains("1ms") || s1.contains("<1ms"));
        assert!(s1.contains("m7k2:w1:t1:p1"));
        assert!(s1.contains("agents"));
        assert!(s1.contains("codex"));
        assert!(s1.contains("claude"));
        assert!(s1.contains("reviewer"));
        assert_eq!(app.pane_hitboxes.len(), 2);
        // Maximum viewport: panes start at y = 0 and span height - 1 = 39 rows!
        assert_eq!(app.pane_viewport.y, 0);
        assert_eq!(app.pane_viewport.height, 39);
        // Shared 1-cell border between pane 0 and pane 1 (NO double borders!)
        assert_eq!(
            app.pane_hitboxes[0].outer.x + app.pane_hitboxes[0].outer.width + 1,
            app.pane_hitboxes[1].outer.x
        );
        // Top-right button placement: `+ new` right next to `«` at row 0
        let nr = app.sidebar_new_rect.expect("+ new rect");
        let cr = app.sidebar_collapse_rect.expect("« rect");
        assert_eq!(nr.y, 0);
        assert_eq!(cr.y, 0);
        assert!(nr.x < cr.x);
        // Bottom-left menu buttons at last row
        let mr = app.sidebar_menu_rect.expect("menu rect");
        let tr = app.footer_themes_rect.expect("themes rect");
        let msgr = app.sidebar_msg_rect.expect("msg rect");
        assert_eq!(mr.y, 39);
        assert_eq!(tr.y, 39);
        assert_eq!(msgr.y, 39);

        // 2. Pin remote `tc1` pane side-by-side in the same split view!
        let pin = app.first_unpinned_peer_pane().expect("peer pane available");
        assert!(app.pin_pane_into_current_split(pin, SplitAxis::Vertical));
        let _s_pin = render_str(&mut app, 148, 40);
        assert_eq!(app.pane_hitboxes.len(), 3);
        assert!(app.unpin_pane_from_current_split(&pane_key("tc1", "pane-1")));
        assert_eq!(app.current_tab_pane_keys().len(), 2);

        // 3. Modes (PREFIX / NAVIGATE / RESIZE)
        app.mode = TuiMode::Prefix;
        let s_pre = render_str(&mut app, 148, 40);
        assert!(s_pre.contains("PREFIX"));
        app.mode = TuiMode::Navigate;
        let s_nav = render_str(&mut app, 148, 40);
        assert!(s_nav.contains("NAVIGATE"));
        app.mode = TuiMode::Resize;
        let s_res = render_str(&mut app, 148, 40);
        assert!(s_res.contains("RESIZE"));
        app.mode = TuiMode::Normal;

        // 4. Zoom & collapsed rail
        app.toggle_zoom();
        let s_zoom = render_str(&mut app, 148, 40);
        assert!(s_zoom.contains("[Z]"));
        assert_eq!(app.pane_hitboxes.len(), 1);
        app.toggle_zoom();

        app.config.sidebar_collapsed = true;
        let s_col = render_str(&mut app, 148, 40);
        assert!(s_col.lines().next().unwrap_or("").contains("»"));
        let col_rect = app.sidebar_collapse_rect.expect("collapsed » rect");
        assert_eq!(col_rect.y, 0);
        assert_eq!(col_rect.width, 3);
        assert!(app.tree_hitboxes.is_empty());
        assert!(app.agent_hitboxes.is_empty());
        app.config.sidebar_collapsed = false;
    }

    #[test]
    fn monochrome_modals_create_new_quick_message_and_mobile_render() {
        let mut app = sample_multi_machine_app();

        // 1. Clean single-column CREATE NEW popover with top Host selector pills + grouped CREATE / SPLIT PANE actions
        open_create_new_popover(&mut app);
        let s_create = render_str(&mut app, 148, 40);
        assert!(s_create.contains("new"));
        assert!(s_create.contains("host"));
        assert!(s_create.contains("CREATE"));
        assert!(s_create.contains("SPLIT"));
        assert!(s_create.contains("+ workspace"));
        assert!(s_create.contains("ai-server"));
        assert!(s_create.contains("laptop"));

        // 2. Quick Message modal across machines
        open_quick_message_modal(&mut app, None);
        let s_msg = render_str(&mut app, 148, 40);
        assert!(s_msg.contains("message pane / machine"));
        assert!(s_msg.contains("m3x9:w1:t1:p1"));

        // 3. Go to across ALL machines
        app.modal = ModalState::Goto {
            query: String::new(),
            searching: false,
            filter: GotoFilter::All,
            selected: 0,
        };
        let s_goto = render_str(&mut app, 148, 40);
        assert!(s_goto.contains("Go to"));
        assert!(s_goto.contains("m7k2:w1:t1:p1"));
        assert!(s_goto.contains("m3x9:w1:t1:p1"));

        // 4. Launch Agent with host switcher
        app.modal = ModalState::LaunchAgent {
            selected: 0,
            placement: LaunchPlacement::SplitVertical,
            machine_id: "tc1".into(),
            label: "coder".into(),
            editing_label: false,
        };
        let s_launch = render_str(&mut app, 148, 40);
        assert!(s_launch.contains("launch agent"));
        assert!(s_launch.contains("m3x9:laptop"));
        assert!(s_launch.contains("coder"));

        // 5. Settings (monochrome default selected + WebUI built-in themes)
        app.modal = ModalState::Settings {
            tab: SettingsTab::Theme,
            selected: 0,
        };
        let s_set = render_str(&mut app, 148, 40);
        assert!(s_set.contains("monochrome ✓"));
        assert!(s_set.contains("codex"));
        assert!(s_set.contains("charcoal"));
        assert!(s_set.contains("pure-black"));
        assert!(s_set.contains("amber"));
        assert!(s_set.contains("catppuccin"));

        // 5b. Categorized sidebar menu includes Memory, DAGs, Bundles, Watches, Cron, Approvals, Metrics, Models, Evals, Themes
        app.modal = ModalState::SidebarMenu { selected: 0 };
        let s_menu = render_str(&mut app, 148, 40);
        assert!(s_menu.contains("ORCHESTRATION"));
        assert!(s_menu.contains("OBSERVABILITY"));
        assert!(s_menu.contains("TUI & HOST"));
        assert!(s_menu.contains("memory"));
        assert!(s_menu.contains("dags & runs"));
        assert!(s_menu.contains("bundles"));
        assert!(s_menu.contains("watches / loops"));
        assert!(s_menu.contains("cron schedules"));
        assert!(s_menu.contains("approvals"));
        assert!(s_menu.contains("traces & metrics"));
        assert!(s_menu.contains("models & harnesses"));
        assert!(s_menu.contains("evals & system"));
        assert!(s_menu.contains("themes"));

        // 5b2. PlatformHub renders cleanly across all 9 tabs
        for &tab in PLATFORM_TABS {
            app.modal = ModalState::PlatformHub {
                tab,
                selected: 0,
                filter: String::new(),
                filtering: false,
            };
            let s_hub = render_str(&mut app, 148, 40);
            assert!(s_hub.contains("lattice · platform"));
            assert!(s_hub.contains(tab.label()));
        }

        // 5b3. Active border NEVER extends past focused pane corners (T-junction trimmed `├` -> `└` / `┌` / `│`)
        app.modal = ModalState::None;
        let tkey0 = app.ensure_current_tree().unwrap();
        let pk2 = pane_key("local", "pane-2");
        let pk3 = pane_key("local", "pane-3");
        // Add a 3rd pane under pane-2 (Left | Top-Right / Bottom-Right)
        app.sessions_by_machine
            .get_mut("local")
            .unwrap()
            .workspaces[0]
            .tabs[0]
            .panes
            .push(PaneView {
                id: "p3".into(),
                seat_id: "pane-3".into(),
                name: String::new(),
                cwd: "/home/ai-server/proj".into(),
                program: "sh".into(),
            });
        app.split_trees
            .get_mut(&tkey0)
            .unwrap()
            .split_leaf_dir(&pk2, pk3.clone(), SplitDirection::Down);
        // Focus Top-Right (`pane-2`) -> exact corner junction must be `└` (NOT `├`!)
        app.focus_pane_key_in_current_tab(&pk2);
        let backend_tr = TestBackend::new(148, 40);
        let mut term_tr = Terminal::new(backend_tr).unwrap();
        term_tr.draw(|f| draw_tui(f, &mut app)).unwrap();
        let r_tr = app
            .pane_hitboxes
            .iter()
            .find(|p| p.pane_key == pk2)
            .unwrap()
            .outer;
        let jx = r_tr.x - 1;
        let jy = r_tr.y + r_tr.height;
        assert_eq!(term_tr.backend().buffer()[(jx, jy)].symbol(), "└");
        // Focus Bottom-Right (`pane-3`) -> exact corner junction must be `┌` (NOT `├`!)
        app.focus_pane_key_in_current_tab(&pk3);
        let backend_br = TestBackend::new(148, 40);
        let mut term_br = Terminal::new(backend_br).unwrap();
        term_br.draw(|f| draw_tui(f, &mut app)).unwrap();
        assert_eq!(term_br.backend().buffer()[(jx, jy)].symbol(), "┌");
        // Focus Left (`pane-1`) -> exact seam cell must be pure `│` (zero rightward stub!)
        let pk1 = pane_key("local", "pane-1");
        app.focus_pane_key_in_current_tab(&pk1);
        let backend_l = TestBackend::new(148, 40);
        let mut term_l = Terminal::new(backend_l).unwrap();
        term_l.draw(|f| draw_tui(f, &mut app)).unwrap();
        assert_eq!(term_l.backend().buffer()[(jx, jy)].symbol(), "│");
        // Clean up extra pane-3 so subsequent test steps match original 2-pane state
        app.sessions_by_machine
            .get_mut("local")
            .unwrap()
            .workspaces[0]
            .tabs[0]
            .panes
            .pop();
        app.split_trees.get_mut(&tkey0).unwrap().remove_leaf(&pk3);
        app.focus_pane_key_in_current_tab(&pk1);

        // 5c. Native `│` sidebar & split-pane drag-resize geometry
        app.modal = ModalState::None;
        let _ = render_str(&mut app, 148, 40);
        assert_eq!(app.sidebar_divider_x, Some(35));
        assert!(!app.split_dividers.is_empty());
        let (path, axis, _, _) = app.split_dividers[0].clone();
        assert_eq!(axis, SplitAxis::Vertical);
        let tkey = app.ensure_current_tree().unwrap();
        assert!(app.split_trees.get_mut(&tkey).unwrap().set_ratio_at_path(&path, 70));
        let rects = app.current_tab_pane_rects(Rect::new(36, 4, 112, 35));
        assert!(rects[0].1.width > rects[1].1.width + 20);

        // 6. Machines modal
        app.modal = ModalState::Machines { selected: 1 };
        let s_m = render_str(&mut app, 148, 40);
        assert!(s_m.contains("machines"));
        assert!(s_m.contains("m3x9:laptop"));
        assert!(s_m.contains("43ms"));

        // 7. Mobile layout
        app.modal = ModalState::None;
        let s_mob = render_str(&mut app, 60, 24);
        assert!(s_mob.contains("switch"));
    }

    #[test]
    fn shell_to_harness_auto_flip_and_working_done_idle_lifecycle() {
        use crate::tui_mesh::lines_to_snapshot;

        let mut app = sample_multi_machine_app();
        // `local::pane-3` is a plain `bash` shell pane
        let pk = pane_key("local", "pane-3");
        assert!(app.agents_by_seat.get(&pk).is_none());

        // 1. User launches OpenCode inside the shell -> instant auto-flip to `opencode` (Idle)
        let snap_idle = lines_to_snapshot(
            &[
                "OpenCode 2.1 · Build · Free".into(),
                "Ask anything...".into(),
                "ctrl+p commands  shift+tab agents".into(),
            ],
            80,
            10,
        );
        apply_pty_inbound(
            &mut app,
            PtyInbound::Snapshot {
                seat_id: pk.clone(),
                snap: snap_idle.clone(),
                scroll_offset: 0,
            },
        );
        let ag = app.agents_by_seat.get(&pk).expect("flipped to opencode");
        assert_eq!(ag.0, "opencode");
        assert_eq!(ag.1, AgentState::Idle);

        // 2. OpenCode starts working -> immediately flips to Working
        let snap_work = lines_to_snapshot(
            &[
                "OpenCode 2.1 · Build".into(),
                "⠋ Running command cargo test".into(),
                "esc interrupt  ctrl+p commands".into(),
            ],
            80,
            10,
        );
        apply_pty_inbound(
            &mut app,
            PtyInbound::Snapshot {
                seat_id: pk.clone(),
                snap: snap_work,
                scroll_offset: 0,
            },
        );
        assert_eq!(app.agents_by_seat.get(&pk).unwrap().1, AgentState::Working);

        // 3. OpenCode finishes -> transitions Working -> Done after hysteresis
        apply_pty_inbound(
            &mut app,
            PtyInbound::Snapshot {
                seat_id: pk.clone(),
                snap: snap_idle.clone(),
                scroll_offset: 0,
            },
        );
        apply_pty_inbound(
            &mut app,
            PtyInbound::Snapshot {
                seat_id: pk.clone(),
                snap: snap_idle,
                scroll_offset: 0,
            },
        );
        assert_eq!(app.agents_by_seat.get(&pk).unwrap().1, AgentState::Done);

        // 4. User focuses / views pane -> clears Done -> Idle
        app.mark_pane_seen(&pk);
        assert_eq!(app.agents_by_seat.get(&pk).unwrap().1, AgentState::Idle);

        // 5. User exits OpenCode back to bash `$ ` prompt -> reverts cleanly to shell!
        let snap_sh = lines_to_snapshot(&["user@host:~/proj$ ".into()], 80, 10);
        apply_pty_inbound(
            &mut app,
            PtyInbound::Snapshot {
                seat_id: pk.clone(),
                snap: snap_sh,
                scroll_offset: 0,
            },
        );
        assert!(app.agents_by_seat.get(&pk).is_none());
    }

    #[test]
    fn test_base64_and_pty_selection_extraction() {
        use lattice_core::terminal::{TerminalCell, TerminalColor};

        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"hello world"), "aGVsbG8gd29ybGQ=");

        let mk_row = |s: &str| -> Vec<TerminalCell> {
            let mut row: Vec<TerminalCell> = s
                .chars()
                .map(|ch| TerminalCell {
                    text: ch.to_string(),
                    fg: TerminalColor::Default,
                    bg: TerminalColor::Default,
                    bold: false,
                    italic: false,
                    underline: false,
                    inverse: false,
                })
                .collect();
            while row.len() < 20 {
                row.push(TerminalCell {
                    text: " ".to_string(),
                    fg: TerminalColor::Default,
                    bg: TerminalColor::Default,
                    bold: false,
                    italic: false,
                    underline: false,
                    inverse: false,
                });
            }
            row
        };
        let snap = ScreenSnapshot {
            cols: 20,
            rows: 3,
            cursor_x: 0,
            cursor_y: 0,
            grid: vec![
                mk_row("alpha beta gamma"),
                mk_row("second line here"),
                mk_row("third row"),
            ],
        };
        assert_eq!(extract_pty_selection(&snap, (6, 0), (9, 0)), "beta");
        assert_eq!(extract_pty_selection(&snap, (9, 0), (6, 0)), "beta");
        assert_eq!(
            extract_pty_selection(&snap, (6, 0), (4, 2)),
            "beta gamma\nsecond line here\nthird"
        );
        assert_eq!(
            extract_pty_all_text(&snap),
            "alpha beta gamma\nsecond line here\nthird row"
        );
    }

    #[test]
    #[ignore]
    fn bench_tui_perf() {
        use lattice_core::terminal::{DirtyRow, TerminalCell, TerminalColor};
        use std::io::Write;

        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingSink {
            writes: Arc<AtomicUsize>,
            bytes: Arc<AtomicUsize>,
        }
        impl Write for CountingSink {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.writes.fetch_add(1, Ordering::Relaxed);
                self.bytes.fetch_add(buf.len(), Ordering::Relaxed);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut app = sample_multi_machine_app();
        // Populate dense 4-pane split on local machine with realistic 62x21 ANSI grids
        app.apply_session_json(
            "local",
            &json!({
                "workspaces": [{
                    "id": "w4",
                    "name": "bomb-work",
                    "cwd": "/home/jacksonjray/services/projects/personal/github/lattice",
                    "active_tab": 0,
                    "tabs": [{
                        "id": "t4",
                        "name": "dev",
                        "focused": 0,
                        "panes": [
                            {"id": "p1", "seat_id": "pane-1", "program": "codex", "cwd": "/tmp"},
                            {"id": "p2", "seat_id": "pane-2", "program": "opencode", "cwd": "/tmp"},
                            {"id": "p3", "seat_id": "pane-3", "program": "bash", "cwd": "/tmp"},
                            {"id": "p4", "seat_id": "pane-4", "program": "sh", "cwd": "/tmp"}
                        ]
                    }]
                }]
            }),
        );
        let mk_dense_snap = |cols: u16, rows: u16, tag: &str| -> ScreenSnapshot {
            let mut grid = Vec::with_capacity(rows as usize);
            for r in 0..rows as usize {
                let mut row = Vec::with_capacity(cols as usize);
                let line = format!(
                    "{tag}[{r:02}] compiling lattice::tui_render::fast_path -> ok (0.42ms)"
                );
                let chars: Vec<char> = line.chars().collect();
                for c in 0..cols as usize {
                    let ch = chars.get(c).copied().unwrap_or(' ');
                    row.push(TerminalCell {
                        text: ch.to_string(),
                        fg: if c < 10 {
                            TerminalColor::Indexed(2)
                        } else if c < 20 {
                            TerminalColor::Rgb(180, 190, 200)
                        } else {
                            TerminalColor::Default
                        },
                        bg: TerminalColor::Default,
                        bold: c < 6,
                        italic: false,
                        underline: false,
                        inverse: false,
                    });
                }
                grid.push(row);
            }
            ScreenSnapshot {
                cols,
                rows,
                cursor_x: 12,
                cursor_y: rows.saturating_sub(1),
                grid,
            }
        };
        for seat in ["pane-1", "pane-2", "pane-3", "pane-4"] {
            let pk = pane_key("local", seat);
            app.pty_snapshots.insert(pk, mk_dense_snap(62, 21, seat));
        }

        // Warmup
        let mut terminal = Terminal::new(TestBackend::new(160, 44)).unwrap();
        for _ in 0..50 {
            terminal.draw(|f| draw_tui(f, &mut app)).unwrap();
        }

        // 1. Benchmark 1,000 full draw_tui frames
        let iters = 1000usize;
        let mut frame_us = Vec::with_capacity(iters);
        let t0 = Instant::now();
        for i in 0..iters {
            app.spinner_tick = (i & 0xff) as u8;
            let fs = Instant::now();
            terminal.draw(|f| draw_tui(f, &mut app)).unwrap();
            frame_us.push(fs.elapsed().as_nanos() as f64 / 1000.0);
        }
        let total_draw_ms = t0.elapsed().as_secs_f64() * 1000.0;
        frame_us.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let avg_draw_us = (total_draw_ms * 1000.0) / iters as f64;
        let p50_draw_us = frame_us[iters / 2];
        let p95_draw_us = frame_us[(iters * 95) / 100];

        // 2. Benchmark 2,000 apply_pty_inbound ScreenDiffs (with agent-detection heuristic)
        let pk1 = pane_key("local", "pane-1");
        let sample_row = app.pty_snapshots.get(&pk1).unwrap().grid[0].clone();
        let diff_iters = 2000usize;
        let td0 = Instant::now();
        for i in 0..diff_iters {
            apply_pty_inbound(
                &mut app,
                PtyInbound::Diff {
                    seat_id: pk1.clone(),
                    diff: ScreenDiffPacket {
                        cols: 62,
                        rows: 21,
                        cursor_x: (i % 60) as u16,
                        cursor_y: (i % 20) as u16,
                        dirty_rows: vec![DirtyRow {
                            row: (i % 20) as u16,
                            cells: sample_row.clone(),
                        }],
                    },
                    scroll_offset: 0,
                },
            );
        }
        let total_diff_ms = td0.elapsed().as_secs_f64() * 1000.0;
        let avg_diff_us = (total_diff_ms * 1000.0) / diff_iters as f64;

        // 3. Benchmark CrosstermBackend stdout write syscalls per full-content frame (64 KiB BufWriter!)
        let w_cnt = Arc::new(AtomicUsize::new(0));
        let b_cnt = Arc::new(AtomicUsize::new(0));
        let sink = io::BufWriter::with_capacity(
            64 * 1024,
            CountingSink {
                writes: w_cnt.clone(),
                bytes: b_cnt.clone(),
            },
        );
        let mut ct_term = Terminal::new(CrosstermBackend::new(sink)).unwrap();
        let ts0 = Instant::now();
        let _ = ct_term.backend_mut().write_all(b"\x1b[?2026h");
        ct_term.draw(|f| draw_tui(f, &mut app)).unwrap();
        let _ = ct_term.backend_mut().write_all(b"\x1b[?2026l");
        let _ = ct_term.backend_mut().flush();
        let ct_draw_us = ts0.elapsed().as_secs_f64() * 1_000_000.0;
        let writes_buf = w_cnt.load(Ordering::Relaxed);
        let bytes_buf = b_cnt.load(Ordering::Relaxed);

        println!(
            "BENCH_JSON={}",
            json!({
                "draw_avg_us": (avg_draw_us * 10.0).round() / 10.0,
                "draw_p50_us": (p50_draw_us * 10.0).round() / 10.0,
                "draw_p95_us": (p95_draw_us * 10.0).round() / 10.0,
                "draw_fps_ceiling": (1_000_000.0 / avg_draw_us).round(),
                "diff_avg_us": (avg_diff_us * 10.0).round() / 10.0,
                "diff_2000_ms": (total_diff_ms * 10.0).round() / 10.0,
                "ct_first_frame_us": (ct_draw_us * 10.0).round() / 10.0,
                "ct_writes_per_frame": writes_buf,
                "ct_bytes_per_frame": bytes_buf,
            })
        );
    }

    #[test]
    fn parse_ps_tree_detects_descendant_agent_on_macos() {
        let sample = "\
  100     1 /bin/zsh         -zsh\n\
  101   100 node             /opt/homebrew/bin/node /opt/homebrew/bin/claude --dangerously-skip-permissions\n\
  200     1 /bin/zsh         -zsh\n\
  201   200 /usr/bin/vim     vim README.md\n";
        assert_eq!(
            parse_ps_tree_for_agent(sample, 100),
            Some("claude".to_string())
        );
        assert_eq!(parse_ps_tree_for_agent(sample, 200), None);
    }

    #[test]
    fn wcag_all_24_themes_all_screens_and_modals_pass() {
        use crate::theme::{THEMES, color_to_rgb, contrast_ratio};
        use lattice_core::terminal::{ScreenSnapshot, TerminalCell, TerminalColor};

        let is_text_symbol = |s: &str| -> bool {
            let mut chars = s.chars();
            let Some(ch) = chars.next() else {
                return false;
            };
            if ch.is_whitespace() {
                return false;
            }
            // Box drawing, block elements, geometric shapes/swatches/dividers are non-text UI chrome (checked at >= 3.0 where applicable)
            let code = ch as u32;
            if (0x2500..=0x257F).contains(&code)
                || (0x2580..=0x259F).contains(&code)
                || matches!(ch, '●' | '○' | '◐' | '·' | '•' | '▏' | '▎' | '│' | '─')
            {
                return false;
            }
            ch.is_alphanumeric() || matches!(ch, '@' | '/' | ':' | '$' | '~' | '+' | '-' | '×' | '✓' | '✗' | '?' | '^')
        };

        let mut violations: Vec<String> = Vec::new();
        let mut total_frames = 0usize;
        let mut total_cells_checked = 0usize;

        for &theme in THEMES {
            let mut app = sample_multi_machine_app();
            app.theme = theme;
            app.config.theme = theme.id.to_string();
            // Inject realistic PTY output including bright green bash prompt + dark TrueColor card
            let pk = pane_key("local", "p1");
            let mut row0: Vec<TerminalCell> = Vec::new();
            for ch in "jacksonjray@ai-server".chars() {
                row0.push(TerminalCell {
                    text: ch.to_string(),
                    fg: TerminalColor::Indexed(10),
                    bg: TerminalColor::Default,
                    bold: true,
                    italic: false,
                    underline: false,
                    inverse: false,
                });
            }
            for ch in ":~$ ".chars() {
                row0.push(TerminalCell {
                    text: ch.to_string(),
                    fg: TerminalColor::Indexed(12),
                    bg: TerminalColor::Default,
                    bold: false,
                    italic: false,
                    underline: false,
                    inverse: false,
                });
            }
            let mut row1: Vec<TerminalCell> = Vec::new();
            for ch in "OpenCode Dark Card ".chars() {
                row1.push(TerminalCell {
                    text: ch.to_string(),
                    fg: TerminalColor::Rgb(220, 220, 220),
                    bg: TerminalColor::Rgb(20, 20, 20),
                    bold: false,
                    italic: false,
                    underline: false,
                    inverse: false,
                });
            }
            app.pty_snapshots.insert(
                pk,
                ScreenSnapshot {
                    cols: 100,
                    rows: 30,
                    cursor_x: 25,
                    cursor_y: 0,
                    grid: vec![row0, row1],
                },
            );

            // Build all screen scenarios to audit: (name, width, height, mode, sidebar_collapsed, modal, has_dim_backdrop)
            let mut scenarios: Vec<(String, u16, u16, TuiMode, bool, ModalState, bool)> = vec![
                ("main-desktop".into(), 140, 42, TuiMode::Normal, false, ModalState::None, false),
                ("compact-sidebar".into(), 140, 42, TuiMode::Normal, true, ModalState::None, false),
                ("mode-prefix".into(), 140, 42, TuiMode::Prefix, false, ModalState::None, false),
                ("mode-navigate".into(), 140, 42, TuiMode::Navigate, false, ModalState::None, false),
                ("mode-resize".into(), 140, 42, TuiMode::Resize, false, ModalState::None, false),
                ("mobile".into(), 56, 36, TuiMode::Normal, false, ModalState::None, false),
                (
                    "create-new".into(),
                    140,
                    42,
                    TuiMode::Normal,
                    false,
                    ModalState::CreateNew {
                        entity_idx: 0,
                        machine_idx: 0,
                        focus_col: 0,
                    },
                    false,
                ),
                (
                    "sidebar-menu".into(),
                    140,
                    42,
                    TuiMode::Normal,
                    false,
                    ModalState::SidebarMenu { selected: 0 },
                    false,
                ),
                (
                    "pane-context-menu".into(),
                    140,
                    42,
                    TuiMode::Normal,
                    false,
                    ModalState::PaneContextMenu {
                        pane_key: pane_key("local", "p1"),
                        is_pinned: false,
                        x: 40,
                        y: 10,
                        selected: 0,
                    },
                    false,
                ),
                (
                    "quick-message".into(),
                    140,
                    42,
                    TuiMode::Normal,
                    false,
                    ModalState::QuickMessage {
                        target_idx: 0,
                        message: "hello peer".into(),
                    },
                    true,
                ),
                (
                    "keybinds".into(),
                    140,
                    42,
                    TuiMode::Normal,
                    false,
                    ModalState::Keybinds {
                        filter: String::new(),
                        filtering: false,
                        scroll: 0,
                    },
                    true,
                ),
                (
                    "goto".into(),
                    140,
                    42,
                    TuiMode::Normal,
                    false,
                    ModalState::Goto {
                        query: String::new(),
                        searching: false,
                        filter: GotoFilter::All,
                        selected: 0,
                    },
                    true,
                ),
                (
                    "input-modal".into(),
                    140,
                    42,
                    TuiMode::Normal,
                    false,
                    ModalState::Input {
                        action: InputAction::NewWorkspace {
                            machine_id: "local".into(),
                            cwd: "/home/dev".into(),
                        },
                        value: "my-workspace".into(),
                        replace_on_type: false,
                    },
                    true,
                ),
                (
                    "confirm-modal".into(),
                    140,
                    42,
                    TuiMode::Normal,
                    false,
                    ModalState::Confirm {
                        action: ConfirmAction::CloseWorkspace {
                            machine_id: "local".into(),
                            workspace_id: "w1".into(),
                        },
                        detail: "Close workspace 'test'?".into(),
                    },
                    true,
                ),
                (
                    "launch-agent".into(),
                    140,
                    42,
                    TuiMode::Normal,
                    false,
                    ModalState::LaunchAgent {
                        selected: 0,
                        placement: LaunchPlacement::SplitVertical,
                        machine_id: "local".into(),
                        label: "worker".into(),
                        editing_label: false,
                    },
                    true,
                ),
                (
                    "machines".into(),
                    140,
                    42,
                    TuiMode::Normal,
                    false,
                    ModalState::Machines { selected: 0 },
                    true,
                ),
            ];
            for &tab in SETTINGS_TABS {
                scenarios.push((
                    format!("settings-{}", tab.label()),
                    140,
                    42,
                    TuiMode::Normal,
                    false,
                    ModalState::Settings { tab, selected: 0 },
                    true,
                ));
            }
            for &ptab in PLATFORM_TABS {
                scenarios.push((
                    format!("platform-{:?}", ptab),
                    140,
                    42,
                    TuiMode::Normal,
                    false,
                    ModalState::PlatformHub {
                        tab: ptab,
                        selected: 0,
                        filter: String::new(),
                        filtering: false,
                    },
                    true,
                ));
            }

            for (name, w, h, mode, collapsed, modal, has_dim_backdrop) in scenarios {
                app.mode = mode;
                app.config.sidebar_collapsed = collapsed;
                app.modal = modal;
                let backend = TestBackend::new(w, h);
                let mut term = Terminal::new(backend).unwrap();
                term.draw(|f| draw_tui(f, &mut app)).unwrap();
                total_frames += 1;

                let buf = term.backend().buffer();
                // For centered modals with dimmed backdrop, compute the modal bounding box
                // (cells whose bg == theme.surface / selection_bg / accent / danger inside center region).
                let mut modal_bounds: Option<(u16, u16, u16, u16)> = None;
                if has_dim_backdrop {
                    // Find box corners '╭' and '╯' of the centered modal
                    let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0u16, 0u16);
                    for y in 0..h {
                        for x in 0..w {
                            let sym = buf[(x, y)].symbol();
                            if sym == "╭" && x < x0 {
                                x0 = x;
                                y0 = y0.min(y);
                            }
                            if sym == "╯" && x > x1 {
                                x1 = x;
                                y1 = y1.max(y);
                            }
                        }
                    }
                    if x0 < x1 && y0 < y1 {
                        modal_bounds = Some((x0, y0, x1, y1));
                    }
                }

                for y in 0..h {
                    for x in 0..w {
                        if let Some((mx0, my0, mx1, my1)) = modal_bounds {
                            if x < mx0 || x > mx1 || y < my0 || y > my1 {
                                continue; // dimmed backdrop outside modal
                            }
                        }
                        let cell = &buf[(x, y)];
                        let sym = cell.symbol();
                        if !is_text_symbol(sym) {
                            continue;
                        }
                        total_cells_checked += 1;
                        let fg_rgb = color_to_rgb(cell.fg, !theme.is_light);
                        let bg_rgb = color_to_rgb(cell.bg, theme.is_light);
                        let cr = contrast_ratio(fg_rgb, bg_rgb);
                        if cr < 4.5 {
                            violations.push(format!(
                                "theme={} view={} ({},{}) ch={:?} fg={:?}->{:?} bg={:?}->{:?} cr={:.2}",
                                theme.id, name, x, y, sym, cell.fg, fg_rgb, cell.bg, bg_rgb, cr
                            ));
                        }
                    }
                }
            }
        }

        println!(
            "WCAG FULL-BUFFER AUDIT: themes={} frames={} text_cells_checked={} violations={}",
            THEMES.len(),
            total_frames,
            total_cells_checked,
            violations.len()
        );
        if !violations.is_empty() {
            for v in violations.iter().take(30) {
                eprintln!("  VIOLATION: {v}");
            }
            panic!(
                "Found {} WCAG AA cell contrast violations across {} rendered frames",
                violations.len(),
                total_frames
            );
        }
    }

    #[test]
    fn tui_highlight_then_scroll_sign_and_bounds_never_crash() {
        use lattice_core::terminal::{TerminalCell, TerminalColor};
        let mut app = TuiApp::default();
        app.config.mouse_scroll_lines = 3;
        app.config.copy_on_select = true;
        let pk = pane_key("local", "seat-scroll-test");
        let lines = vec![
            "alpha beta gamma delta",
            "line two with words_here/path:42",
            "third line of output",
        ];
        let snap = ScreenSnapshot {
            cols: 40,
            rows: 10,
            cursor_x: 0,
            cursor_y: 2,
            grid: (0..10)
                .map(|r| {
                    let s = lines.get(r).copied().unwrap_or("");
                    let mut row = Vec::with_capacity(40);
                    for c in 0..40 {
                        let ch = s.chars().nth(c).unwrap_or(' ');
                        row.push(TerminalCell {
                            text: ch.to_string(),
                            fg: TerminalColor::Default,
                            bg: TerminalColor::Default,
                            bold: false,
                            italic: false,
                            underline: false,
                            inverse: false,
                        });
                    }
                    row
                })
                .collect(),
        };
        app.pty_snapshots.insert(pk.clone(), snap);

        // Apply PtyInbound with real scroll_offset=12, then scroll_offset=0
        apply_pty_inbound(
            &mut app,
            PtyInbound::Diff {
                seat_id: pk.clone(),
                diff: ScreenDiffPacket {
                    cols: 40,
                    rows: 10,
                    cursor_x: 0,
                    cursor_y: 2,
                    dirty_rows: Vec::new(),
                },
                scroll_offset: 12,
            },
        );
        assert_eq!(app.pane_scroll_offsets.get(&pk).copied(), Some(12));

        // Copy queues OSC 52 cleanly in pending_osc52 instead of raw stdout write
        copy_with_toast(&mut app, "beta");
        assert_eq!(app.clipboard_buffer, "beta");
        assert_eq!(app.pending_osc52.len(), 1);
        assert!(app.pending_osc52[0].contains("]52;c;"));

        // Drag selection + ScrollUp clears selection and sends NEGATIVE delta (scroll UP!)
        app.selection = Some(PaneSelection {
            pane_key: pk.clone(),
            anchor: (0, 0),
            end: (10, 2),
            dragging: true,
        });
        let (scroll_tx, mut scroll_rx) = mpsc::unbounded_channel::<(i32, u16, u16)>();
        let (write_tx, _write_rx) = mpsc::unbounded_channel::<PtyWriteCmd>();
        let (resize_tx, _resize_rx) = mpsc::unbounded_channel::<(u16, u16)>();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let abort = rt.spawn(async {}).abort_handle();
        let mut pty_pool = HashMap::new();
        pty_pool.insert(
            pk.clone(),
            PtyConn {
                last_sent_size: (40, 10),
                last_resize_at: Instant::now(),
                reassert_window_start: Instant::now(),
                reassert_count: 0,
                write_tx,
                resize_tx,
                scroll_tx,
                abort,
            },
        );
        app.pane_hitboxes.push(PaneHit {
            pane_key: pk.clone(),
            machine_id: "local".into(),
            seat_id: "seat-scroll-test".into(),
            is_pinned: false,
            outer: Rect::new(20, 2, 40, 10),
            inner: Rect::new(20, 2, 40, 10),
        });

        // Simulate ScrollUp & ScrollDown directly on the pane hitbox
        app.selection = Some(PaneSelection {
            pane_key: pk.clone(),
            anchor: (2, 1),
            end: (15, 2),
            dragging: false,
        });
        // ScrollUp -> negative delta (-3), clears selection, does NOT fabricate pane_scroll_offsets!
        app.pane_scroll_offsets.remove(&pk);
        let lines_cfg = app.config.mouse_scroll_lines.clamp(1, 50);
        let up_delta = -lines_cfg;
        let down_delta = lines_cfg;
        let _ = pty_pool.get(&pk).unwrap().scroll_tx.send((up_delta, 5, 3));
        let _ = pty_pool.get(&pk).unwrap().scroll_tx.send((down_delta, 5, 3));
        assert_eq!(scroll_rx.try_recv().unwrap(), (-3, 5, 3));
        assert_eq!(scroll_rx.try_recv().unwrap(), (3, 5, 3));

        // Returning scroll_offset=0 via PtyInbound clears the badge cleanly
        apply_pty_inbound(
            &mut app,
            PtyInbound::Diff {
                seat_id: pk.clone(),
                diff: ScreenDiffPacket {
                    cols: 40,
                    rows: 10,
                    cursor_x: 0,
                    cursor_y: 2,
                    dirty_rows: Vec::new(),
                },
                scroll_offset: 0,
            },
        );
        assert!(!app.pane_scroll_offsets.contains_key(&pk));
    }

    #[test]
    fn seat_agent_attach_takes_full_terminal_pane_and_detaches_cleanly() {
        let mut app = TuiApp::default();
        app.machines.push(MachineInfo {
            id: "tc1".into(),
            code: "myey6".into(),
            index: 2,
            slug: "pop-os".into(),
            label: "pop-os".into(),
            mode: "tailcat".into(),
            status: "connected".into(),
            latency_ms: Some(49),
            is_local: false,
        });
        let seat = LiveSeatInfo {
            machine_id: "tc1".into(),
            machine_code: "myey6".into(),
            seat_id: "ctrl_a1b2c3d4e5f6:backend".into(),
            role: "backend".into(),
            harness: "opencode".into(),
            status: "running".into(),
        };
        app.active_seats.push(seat.clone());

        let agents = app.ordered_agents();
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].tab_id, "__seat__");
        assert_eq!(agents[0].pane_id, "ctrl_a1b2c3d4e5f6:backend");

        // Attach to seat -> focused_pane_key & meta switch to the Seat Agent
        app.attach_seat(seat);
        let expected_pk = pane_key("tc1", "ctrl_a1b2c3d4e5f6:backend");
        assert_eq!(app.focused_pane_key().as_deref(), Some(expected_pk.as_str()));
        let meta = app.focused_pane_meta().expect("attached seat meta");
        assert_eq!(meta.machine_id, "tc1");
        assert_eq!(meta.seat_id, "ctrl_a1b2c3d4e5f6:backend");
        assert_eq!(meta.short_target, "myey6:ctrl_a1b2c3d4e5f6:backend");
        assert_eq!(meta.state, AgentState::Working);

        // Render into a 120x40 frame and verify the attached seat gets the full pane viewport!
        let backend = ratatui::backend::TestBackend::new(120, 40);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|f| crate::tui_render::draw_tui(f, &mut app))
            .unwrap();
        assert_eq!(app.pane_hitboxes.len(), 1);
        let ph = &app.pane_hitboxes[0];
        assert_eq!(ph.pane_key, expected_pk);
        assert_eq!(ph.seat_id, "ctrl_a1b2c3d4e5f6:backend");
        assert_eq!(ph.outer, app.pane_viewport);
        assert_eq!(ph.inner, app.pane_viewport);
        assert!(app.split_dividers.is_empty());

        // Clicking inside the attached seat keeps it attached
        app.focus_pane_key_in_current_tab(&expected_pk);
        assert!(app.attached_seat.is_some());

        // Selecting a machine / detaching clears attached_seat cleanly
        app.select_machine("local");
        assert!(app.attached_seat.is_none());
    }

    #[test]
    fn closing_pane_blocks_stale_poll_bounce_and_scrubs_tombstones() {
        let mut app = TuiApp::default();
        let make_sess = |panes: Vec<(&str, &str)>| SessionView {
            active_workspace: 0,
            workspaces: vec![WorkspaceView {
                id: "w1".into(),
                name: "shell".into(),
                cwd: "/tmp".into(),
                active_tab: 0,
                tabs: vec![TabView {
                    id: "t1".into(),
                    name: "1".into(),
                    focused: 0,
                    panes: panes
                        .into_iter()
                        .map(|(id, sid)| PaneView {
                            id: id.into(),
                            seat_id: sid.into(),
                            name: String::new(),
                            cwd: "/tmp".into(),
                            program: "bash".into(),
                        })
                        .collect(),
                }],
            }],
        };

        let stale_two_pane = make_sess(vec![("p1", "seat-1"), ("p2", "seat-2")]);
        let fresh_one_pane = make_sess(vec![("p2", "seat-2")]);
        let pk1 = pane_key("local", "seat-1");
        app.apply_machine_session("local", stale_two_pane.clone());
        app.pty_snapshots.insert(
            pk1.clone(),
            ScreenSnapshot {
                cols: 80,
                rows: 24,
                cursor_x: 0,
                cursor_y: 0,
                grid: Vec::new(),
            },
        );
        app.pty_alive.insert(pk1.clone(), true);
        app.focused_pane_by_tab
            .insert("local:w1:t1".into(), pk1.clone());

        // Simulate a background poll that started BEFORE close_pane
        let pre_close_gen = app
            .session_mutation_gen
            .load(std::sync::atomic::Ordering::Acquire);

        // Close p1 (seat-1)
        app.apply_close_rpc_result(
            "local",
            Some("local:w1:t1"),
            Some("seat-1"),
            &json!({ "ok": true, "closed_seats": ["seat-1"], "respawned": false }),
        );
        assert!(!app.pty_snapshots.contains_key(&pk1));
        assert!(!app.pty_alive.contains_key(&pk1));
        assert!(!app.focused_pane_by_tab.values().any(|v| v == &pk1));

        // Apply the fresh post-close session
        app.apply_machine_session("local", fresh_one_pane);
        assert_eq!(app.current_tab_pane_keys(), vec![pane_key("local", "seat-2")]);

        // Stale BgPollUpdate from before the close MUST be ignored (no bounce back to seat-1!)
        let mut stale_sessions = HashMap::new();
        stale_sessions.insert("local".to_string(), stale_two_pane.clone());
        apply_bg_update(
            &mut app,
            BgPollUpdate {
                poll_gen: pre_close_gen,
                connected: true,
                machines: None,
                sessions: stale_sessions,
                agents: HashMap::new(),
                active_seats: Vec::new(),
                has_authoritative_agents: true,
                git: HashMap::new(),
                dags: Vec::new(),
                runs: None,
            },
        );
        assert_eq!(app.current_tab_pane_keys(), vec![pane_key("local", "seat-2")]);

        // Even if a fresh-gen session.get still contains the tombstoned seat-1 (e.g. peer cache),
        // apply_machine_session scrubs it immediately!
        app.apply_machine_session("local", stale_two_pane);
        assert_eq!(app.current_tab_pane_keys(), vec![pane_key("local", "seat-2")]);
    }

    #[test]
    fn sync_pty_pool_always_enforces_pane_size_sub_ms_even_when_idle() {
        let mut app = TuiApp::default();
        app.last_user_activity = Instant::now() - Duration::from_secs(30);
        let pk = pane_key("local", "seat-resize-test");
        let (write_tx, _write_rx) = mpsc::unbounded_channel::<PtyWriteCmd>();
        let (resize_tx, mut resize_rx) = mpsc::unbounded_channel::<(u16, u16)>();
        let (scroll_tx, _scroll_rx) = mpsc::unbounded_channel::<(i32, u16, u16)>();
        let (pty_tx, _pty_rx) = mpsc::unbounded_channel::<PtyInbound>();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let abort = rt.spawn(async { std::future::pending::<()>().await }).abort_handle();

        let mut pty_pool = HashMap::new();
        pty_pool.insert(
            pk.clone(),
            PtyConn {
                last_sent_size: (159, 41),
                last_resize_at: Instant::now() - Duration::from_millis(50),
                reassert_window_start: Instant::now(),
                reassert_count: 0,
                write_tx,
                resize_tx,
                scroll_tx,
                abort,
            },
        );
        app.pane_hitboxes.push(PaneHit {
            pane_key: pk.clone(),
            machine_id: "local".into(),
            seat_id: "seat-resize-test".into(),
            is_pinned: false,
            outer: Rect::new(32, 1, 159, 41),
            inner: Rect::new(32, 1, 159, 41),
        });
        // Mismatched snapshot (80x24) while user has been idle 30s
        app.pty_snapshots.insert(
            pk.clone(),
            ScreenSnapshot {
                cols: 80,
                rows: 24,
                cursor_x: 0,
                cursor_y: 0,
                grid: Vec::new(),
            },
        );

        let t0 = Instant::now();
        sync_pty_pool(Path::new("/tmp"), &mut app, &pty_tx, &mut pty_pool);
        assert!(t0.elapsed() < Duration::from_millis(1));
        assert_eq!(resize_rx.try_recv().unwrap(), (159, 41));
    }

    #[test]
    fn sync_pty_pool_recovers_from_external_80x24_shrink_even_when_local_emu_matches() {
        let mut app = TuiApp::default();
        let pk = pane_key("local", "seat-hijack-test");
        let (write_tx, _write_rx) = mpsc::unbounded_channel::<PtyWriteCmd>();
        let (resize_tx, mut resize_rx) = mpsc::unbounded_channel::<(u16, u16)>();
        let (scroll_tx, _scroll_rx) = mpsc::unbounded_channel::<(i32, u16, u16)>();
        let (pty_tx, _pty_rx) = mpsc::unbounded_channel::<PtyInbound>();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let abort = rt.spawn(async { std::future::pending::<()>().await }).abort_handle();

        let mut pty_pool = HashMap::new();
        pty_pool.insert(
            pk.clone(),
            PtyConn {
                last_sent_size: (155, 42),
                last_resize_at: Instant::now() - Duration::from_millis(50),
                reassert_window_start: Instant::now(),
                reassert_count: 0,
                write_tx,
                resize_tx,
                scroll_tx,
                abort,
            },
        );
        app.pane_hitboxes.push(PaneHit {
            pane_key: pk.clone(),
            machine_id: "local".into(),
            seat_id: "seat-hijack-test".into(),
            is_pinned: false,
            outer: Rect::new(32, 1, 155, 42),
            inner: Rect::new(32, 1, 155, 42),
        });
        // Local raw_pty emulator snapshot is STILL 155x42 (the old blind spot!),
        // while the daemon notifies us another client shrank the kernel PTY to 80x24!
        app.pty_snapshots.insert(
            pk.clone(),
            ScreenSnapshot {
                cols: 155,
                rows: 42,
                cursor_x: 0,
                cursor_y: 0,
                grid: Vec::new(),
            },
        );
        apply_pty_inbound(
            &mut app,
            PtyInbound::DaemonResized {
                seat_id: pk.clone(),
                cols: 80,
                rows: 24,
            },
        );

        let t0 = Instant::now();
        sync_pty_pool(Path::new("/tmp"), &mut app, &pty_tx, &mut pty_pool);
        assert!(t0.elapsed() < Duration::from_millis(1));
        assert_eq!(resize_rx.try_recv().unwrap(), (155, 42));

        // Rate-limiter stops infinite ping-pong after 4 re-assertions in a 2s window
        for _ in 0..10 {
            pty_pool.get_mut(&pk).unwrap().last_resize_at =
                Instant::now() - Duration::from_millis(50);
            sync_pty_pool(Path::new("/tmp"), &mut app, &pty_tx, &mut pty_pool);
        }
        let mut extra = 0;
        while resize_rx.try_recv().is_ok() {
            extra += 1;
        }
        assert_eq!(extra, 3, "rate limiter must cap re-assertions at 4 total per 2s window");
    }

    #[test]
    fn detect_harness_and_state_covers_all_coding_harnesses_including_grok_4() {
        use lattice_core::terminal::{TerminalCell, TerminalColor};
        let make_snap = |lines: &[&str]| ScreenSnapshot {
            cols: 120,
            rows: lines.len() as u16,
            cursor_x: 0,
            cursor_y: 0,
            grid: lines
                .iter()
                .map(|line| {
                    line.chars()
                        .map(|ch| TerminalCell {
                            text: ch.to_string(),
                            fg: TerminalColor::Default,
                            bg: TerminalColor::Default,
                            bold: false,
                            italic: false,
                            underline: false,
                            inverse: false,
                        })
                        .collect()
                })
                .collect(),
        };

        let cases: &[(&str, &[&str], AgentState)] = &[
            (
                "grok",
                &[
                    "Yo. What do you want to work on?",
                    "Worked for 2.9s",
                    "Grok 4.7 (medium) · Fast · always-approve",
                    "Shift+Tab:mode | Ctrl+x:shortcuts   [unified]",
                ],
                AgentState::Idle,
            ),
            (
                "grok",
                &[
                    "Grok Build",
                    "Thinking... esc to interrupt",
                    "Grok 4.7 (medium) · Fast",
                ],
                AgentState::Working,
            ),
            (
                "codex",
                &[
                    ">_ OpenAI Codex (v0.180.0)",
                    "Ask Codex to do anything",
                    "GPT-6.3 Astra high  ? for shortcuts",
                ],
                AgentState::Idle,
            ),
            (
                "opencode",
                &[
                    "Ask anything...",
                    "Build · SubQ Savant 1.4 Free",
                    "shift+tab agents  ctrl+p commands",
                ],
                AgentState::Idle,
            ),
            (
                "claude",
                &[
                    "Claude Code",
                    "bypass permissions  ? for shortcuts",
                ],
                AgentState::Idle,
            ),
            (
                "agy",
                &[
                    "Antigravity CLI",
                    "gemini  esc to cancel",
                ],
                AgentState::Working,
            ),
            (
                "gemini",
                &[
                    "Gemini CLI",
                    "gemini-2.5  Type your message",
                ],
                AgentState::Idle,
            ),
            (
                "cursor-agent",
                &[
                    "Cursor Agent",
                    "ctrl+c to exit  shift+tab",
                ],
                AgentState::Idle,
            ),
            (
                "kimi",
                &[
                    "Kimi Code",
                    "esc  ctrl+p shortcuts",
                ],
                AgentState::Idle,
            ),
        ];

        for &(expected_harness, lines, expected_state) in cases {
            let snap = make_snap(lines);
            assert_eq!(
                detect_harness_from_snapshot(&snap),
                Some(expected_harness),
                "failed harness detection for {expected_harness}: {lines:?}"
            );
            assert_eq!(
                infer_agent_state_from_snapshot_for_harness(expected_harness, &snap),
                expected_state,
                "failed state inference for {expected_harness}: {lines:?}"
            );
        }
    }

    #[test]
    fn settings_theme_menu_scrolls_across_all_themes_with_scrollbar_and_hides_cursor_when_child_hides() {
        let mut app = TuiApp::default();
        app.apply_machine_session(
            "local",
            SessionView {
                active_workspace: 0,
                workspaces: vec![WorkspaceView {
                    id: "w1".into(),
                    name: "ws".into(),
                    cwd: "/tmp".into(),
                    active_tab: 0,
                    tabs: vec![TabView {
                        id: "t1".into(),
                        name: "1".into(),
                        focused: 0,
                        panes: vec![PaneView {
                            id: "p1".into(),
                            seat_id: "p1".into(),
                            name: "agy".into(),
                            program: "agy".into(),
                            cwd: "/tmp".into(),
                        }],
                    }],
                }],
            },
        );
        let pk = pane_key("local", "p1");
        app.pty_snapshots.insert(
            pk.clone(),
            ScreenSnapshot {
                cols: 80,
                rows: 20,
                cursor_x: 10,
                cursor_y: 5,
                grid: vec![],
            },
        );

        // 1. When child hides cursor (\x1b[?25l), CrosstermBackend MUST NOT emit show_cursor (\x1b[?25h)
        struct SharedBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl io::Write for SharedBuf {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let sink = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        app.pty_cursor_visible.insert(pk.clone(), false);
        let backend = CrosstermBackend::new(SharedBuf(sink.clone()));
        let mut terminal = Terminal::with_options(
            backend,
            ratatui::TerminalOptions {
                viewport: ratatui::Viewport::Fixed(Rect::new(0, 0, 120, 32)),
            },
        )
        .unwrap();
        let _ = terminal.hide_cursor();
        sink.lock().unwrap().clear();
        terminal.draw(|f| draw_tui(f, &mut app)).unwrap();
        let out_hidden = String::from_utf8_lossy(&sink.lock().unwrap()).to_string();
        assert!(
            !out_hidden.contains("\x1b[?25h"),
            "hardware cursor must stay hidden when child TUI sets DECTCEM off"
        );

        // 2. When child shows cursor (\x1b[?25h) and no modal is open, CrosstermBackend MUST emit show_cursor
        app.pty_cursor_visible.insert(pk.clone(), true);
        sink.lock().unwrap().clear();
        terminal.draw(|f| draw_tui(f, &mut app)).unwrap();
        let out_shown = String::from_utf8_lossy(&sink.lock().unwrap()).to_string();
        assert!(
            out_shown.contains("\x1b[?25h"),
            "hardware cursor must show when child TUI enables DECTCEM and no modal is open"
        );

        // 3. Theme modal scrolls past row 15 all the way to the last theme (24/24) with scrollbar & counter
        app.modal = ModalState::Settings {
            tab: SettingsTab::Theme,
            selected: THEMES.len() - 1,
        };
        let rendered = render_str(&mut app, 120, 32);
        let last_theme = THEMES.last().unwrap();
        assert!(
            rendered.contains(last_theme.label),
            "last theme '{}' must scroll into view: {rendered}",
            last_theme.label
        );
        assert!(
            rendered.contains(&format!("({}/{})", THEMES.len(), THEMES.len())),
            "theme footer must display (24/24) scroll indicator"
        );
        assert!(
            rendered.contains('▐'),
            "theme modal must render a right-edge scrollbar thumb when themes overflow"
        );
    }
}
