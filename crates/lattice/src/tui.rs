use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use lattice_core::terminal::{ScreenSnapshot, TerminalColor};
use lattice_ipc::{
    ControlClient, PtyFrame, PtyFrameType, ScreenDiffPacket, decode_screen_diff_binary,
    decode_screen_snapshot_binary,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;
use tokio::sync::{Notify, mpsc};

use crate::graph_widget::{GraphHitBox, render_visual_graph};
use crate::theme::{THEMES, ThemePalette, theme_by_id};

const ORCHESTRATOR_SEAT_ID: &str = "orchestrator:main";
const PROVIDER_CHOICES: &[&str] = &["codex", "opencode", "claude", "agy", "mock"];
const AUTH_MODE_CHOICES: &[&str] = &["subscription", "endpoint"];
const WIRE_API_CHOICES: &[&str] = &["responses", "chat", "anthropic", "opencode"];
const ANIM_CHOICES: &[&str] = &["smooth", "subtle", "off"];

const RETENTION_CHOICES: &[u64] = &[30, 90, 365, 0];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsSection {
    General,
    Endpoints,
    Harnesses,
    Schedules,
    Traces,
}

impl SettingsSection {
    pub fn next(self) -> Self {
        match self {
            Self::General => Self::Endpoints,
            Self::Endpoints => Self::Harnesses,
            Self::Harnesses => Self::Schedules,
            Self::Schedules => Self::Traces,
            Self::Traces => Self::General,
        }
    }
    pub fn prev(self) -> Self {
        match self {
            Self::General => Self::Traces,
            Self::Endpoints => Self::General,
            Self::Harnesses => Self::Endpoints,
            Self::Schedules => Self::Harnesses,
            Self::Traces => Self::Schedules,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricsGroupBy {
    ByRun,
    ByBundle,
}

impl MetricsGroupBy {
    pub fn toggle(self) -> Self {
        match self {
            Self::ByRun => Self::ByBundle,
            Self::ByBundle => Self::ByRun,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::ByRun => "Runs",
            Self::ByBundle => "Bundles",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricsSort {
    Tokens,
    Latency,
    ToolCalls,
    Recent,
}

impl MetricsSort {
    pub const ALL: [MetricsSort; 4] = [
        MetricsSort::Tokens,
        MetricsSort::Latency,
        MetricsSort::ToolCalls,
        MetricsSort::Recent,
    ];

    pub fn next(self) -> Self {
        let i = Self::ALL.iter().position(|&s| s == self).unwrap_or(0);
        Self::ALL[(i + 1) % Self::ALL.len()]
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Tokens => "Tokens",
            Self::Latency => "Latency",
            Self::ToolCalls => "Tools",
            Self::Recent => "Recent",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavTab {
    Orchestrator,
    Graph,
    Catalog,
    Metrics,
    Memory,
    Settings,
}

impl NavTab {
    pub const ALL: [NavTab; 6] = [
        NavTab::Orchestrator,
        NavTab::Graph,
        NavTab::Catalog,
        NavTab::Metrics,
        NavTab::Memory,
        NavTab::Settings,
    ];

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&t| t == self).unwrap_or(0)
    }

    pub fn next(self) -> Self {
        Self::ALL[(self.index() + 1) % Self::ALL.len()]
    }

    pub fn prev(self) -> Self {
        Self::ALL[(self.index() + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphFocus {
    Sidebar,
    Canvas,
    LiveAgentPane,
}

#[derive(Debug, Clone)]
pub enum SidebarEntry {
    Run {
        run_idx: usize,
        run_id: String,
        label: String,
        status: String,
        done_count: usize,
        total_count: usize,
        collapsed: bool,
    },
    Task {
        run_idx: usize,
        run_id: String,
        label: String,
        status: String,
        tool_icon: Option<String>,
        seat_id: Option<String>,
        child_run_id: Option<String>,
        is_last: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentPaneView {
    LivePty,
    Transcript,
    Traces,
}

impl AgentPaneView {
    pub fn next(self) -> Self {
        match self {
            Self::LivePty => Self::Transcript,
            Self::Transcript => Self::Traces,
            Self::Traces => Self::LivePty,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogView {
    Blueprint,
    GraphPreview,
    SpecYaml,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModalMode {
    None,
    Help,
    LaunchBundle {
        bundle_id: String,
        version: Option<String>,
        harness_idx: usize,
        input_field: usize, // 0 = task, 1 = repo
        prompt_text: String,
        repo_path: String,
    },
    RenameBundle {
        bundle_id: String,
        version: Option<String>,
        new_name: String,
    },
    EscalationReply {
        record_id: String,
        question: String,
        answer: String,
    },
    SwapHarness {
        seat_id: String,
        harness_idx: usize,
    },
    Search {
        query: String,
        results: Vec<Value>,
    },
    ConfirmDeleteRun {
        run_id: String,
        label: String,
        status: String,
    },
    ConfirmDeleteBundle {
        bundle_id: String,
        version: Option<String>,
        name: String,
    },
    AddEndpoint {
        field: usize, // 0=id, 1=base_url, 2=wire_api, 3=api_key_env, 4=provider_name
        id: String,
        base_url: String,
        wire_api_idx: usize,
        api_key_env: String,
        provider_name: String,
    },
    AddHarnessProfile {
        field: usize, // 0=name, 1=provider, 2=auth_mode, 3=endpoint, 4=model, 5=native_profile
        name: String,
        provider_idx: usize,
        auth_mode_idx: usize,
        endpoint_idx: usize,
        model: String,
        native_profile: String,
    },
    EditOrchestratorModel {
        model: String,
    },
    Inbox {
        selected_idx: usize,
    },
    AddMemory {
        field: usize,
        scope_idx: usize,
        category_idx: usize,
        scope_key: String,
        title: String,
        content: String,
    },
    AddSchedule {
        field: usize,
        name: String,
        bundle_id: String,
        cron_expr: String,
        enabled: bool,
    },
}

pub struct TuiLaunchOptions {
    pub runtime_dir: PathBuf,
    pub data_dir: Option<PathBuf>,
    pub orchestrator_harness: Option<String>,
    pub auto_start: bool,
}

pub struct TuiApp {
    pub tab: NavTab,
    pub nav_focused: bool,
    pub tick: u64,
    pub ctrl_b_prefix: bool,

    // Persisted settings & active theme
    pub settings: Value,
    pub theme: ThemePalette,
    pub settings_section: SettingsSection,
    pub settings_idx: usize,
    pub endpoint_idx: usize,
    pub harness_profile_idx: usize,
    pub settings_tab_hitboxes: Vec<(Rect, SettingsSection)>,
    pub orch_profile_catalog: Option<Value>,

    // Daemon & Orchestrator PTY status
    pub daemon_info: Value,
    pub orchestrator: Value,
    pub orch_sidebar_open: bool,
    pub orch_sidebar_focused: bool,
    pub orch_sidebar_idx: usize,
    pub orch_sidebar_hitboxes: Vec<(Rect, usize, String)>,

    // Bundle Catalog (Tab 3)
    pub bundles: Vec<Value>,
    pub selected_bundle_idx: usize,
    pub selected_bundle_detail: Option<Value>,
    pub catalog_view: CatalogView,
    pub catalog_spec_scroll: u16,
    pub catalog_blueprint_hitbox: Option<Rect>,
    pub catalog_graph_hitbox: Option<Rect>,
    pub catalog_spec_hitbox: Option<Rect>,

    // Execution Graph (Tab 2) — sub-tabbed by runs + clickable into live agent Seat panes
    pub runs: Vec<Value>,
    pub last_seen_top_run_id: Option<String>,
    pub run_stack: Vec<String>,
    pub selected_run_idx: usize,
    pub selected_run_id: Option<String>,
    pub graph: Option<Value>,
    pub graph_focus: GraphFocus,
    pub selected_node_idx: usize,
    pub open_agent_seat_id: Option<String>,
    pub agent_pane_view: AgentPaneView,
    pub agent_transcripts: Vec<Value>,
    pub agent_scroll: u16,

    // Active PTY stream (either orchestrator:main OR open_agent_seat_id)
    pub pty_snapshot: Option<ScreenSnapshot>,
    pub pty_alive: bool,
    pub pty_vt_engine: Option<String>,
    pub last_pty_inner_size: (u16, u16),
    pub last_pty_connect_attempt: Option<Instant>,
    pub pty_inner_rect: Option<Rect>,
    pub pty_select_anchor: Option<(u16, u16)>,
    pub pty_select_end: Option<(u16, u16)>,
    pub pty_selecting: bool,
    pub mouse_capture_enabled: bool,

    // Inbox (Escalations & Approvals), Metrics, Memory, Schedules & Diagnostic Traces
    pub escalations: Vec<Value>,
    pub approvals: Vec<Value>,
    pub traces: Vec<Value>,
    pub trace_scroll: u16,
    pub memories: Vec<Value>,
    pub memory_scope_filter: Option<String>,
    pub memory_kind_filter: Option<String>,
    pub memory_search: String,
    pub memory_searching: bool,
    pub memory_idx: usize,
    pub memory_scope_hitboxes: Vec<(Rect, Option<String>)>,
    pub memory_kind_hitboxes: Vec<(Rect, Option<String>)>,
    pub schedules: Vec<Value>,
    pub schedule_idx: usize,
    pub metrics_group_by: MetricsGroupBy,
    pub metrics_sort: MetricsSort,
    pub metrics_bundle_idx: usize,
    pub metrics_ledger_idx: usize,
    pub metrics_ledger_scroll: usize,
    pub metrics_focus_ledger: bool,
    pub metrics_bundle_hitboxes: Vec<(Rect, usize)>,
    pub metrics_group_hitboxes: Vec<(Rect, MetricsGroupBy)>,
    pub metrics_sort_hitboxes: Vec<(Rect, MetricsSort)>,
    pub metrics_ledger_hitboxes: Vec<(Rect, usize, String)>,
    pub metrics_ledger_rect: Option<Rect>,

    // Clickable hitboxes refreshed every frame
    pub nav_hitboxes: Vec<(Rect, NavTab)>,
    pub inbox_hitbox: Option<Rect>,
    pub top_copy_hitbox: Option<Rect>,
    pub detach_hitbox: Option<Rect>,
    pub collapsed_runs: HashSet<String>,
    pub sidebar_selected_idx: usize,
    pub sidebar_scroll: usize,
    pub sidebar_hitboxes: Vec<(Rect, SidebarEntry)>,
    pub sidebar_cancel_hitbox: Option<Rect>,
    pub sidebar_delete_hitbox: Option<Rect>,
    pub graph_hitboxes: Vec<GraphHitBox>,
    pub agent_back_hitbox: Option<Rect>,
    pub agent_toggle_hitbox: Option<Rect>,
    pub agent_takeover_hitbox: Option<Rect>,
    pub agent_swap_hitbox: Option<Rect>,
    pub agent_copy_hitbox: Option<Rect>,
    pub agent_finish_hitbox: Option<Rect>,

    pub modal: ModalMode,
    pub status_banner: String,
    pub default_repo: String,
}

impl Default for TuiApp {
    fn default() -> Self {
        let cwd = std::env::current_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| ".".to_string());
        Self {
            tab: NavTab::Orchestrator,
            nav_focused: false,
            tick: 0,
            ctrl_b_prefix: false,
            settings: json!({
                "theme": "midnight_cyan",
                "orchestrator_harness": "codex",
                "orchestrator_model": "default",
                "orchestrator_reasoning_effort": "default",
                "worker_harness_override": "default",
                "animation_mode": "smooth",
                "default_bundle": Value::Null,
                "endpoints": [],
                "harness_profiles": [
                    { "name": "codex", "provider": "codex", "auth_mode": "subscription" },
                    { "name": "opencode", "provider": "opencode", "auth_mode": "subscription" },
                    { "name": "mock", "provider": "mock", "auth_mode": "subscription" }
                ]
            }),
            theme: theme_by_id("midnight_cyan"),
            settings_section: SettingsSection::General,
            settings_idx: 0,
            endpoint_idx: 0,
            harness_profile_idx: 0,
            settings_tab_hitboxes: Vec::new(),
            orch_profile_catalog: None,
            daemon_info: json!({}),
            orchestrator: json!({ "harness": "codex", "status": "live_pty", "pty_alive": false }),
            orch_sidebar_open: true,
            orch_sidebar_focused: false,
            orch_sidebar_idx: 0,
            orch_sidebar_hitboxes: Vec::new(),
            bundles: Vec::new(),
            selected_bundle_idx: 0,
            selected_bundle_detail: None,
            catalog_view: CatalogView::Blueprint,
            catalog_spec_scroll: 0,
            catalog_blueprint_hitbox: None,
            catalog_graph_hitbox: None,
            catalog_spec_hitbox: None,
            runs: Vec::new(),
            last_seen_top_run_id: None,
            run_stack: Vec::new(),
            selected_run_idx: 0,
            selected_run_id: None,
            graph: None,
            graph_focus: GraphFocus::Sidebar,
            selected_node_idx: 0,
            open_agent_seat_id: None,
            agent_pane_view: AgentPaneView::LivePty,
            agent_transcripts: Vec::new(),
            agent_scroll: 0,
            pty_snapshot: None,
            pty_alive: false,
            pty_vt_engine: None,
            last_pty_inner_size: (120, 34),
            last_pty_connect_attempt: None,
            pty_inner_rect: None,
            pty_select_anchor: None,
            pty_select_end: None,
            pty_selecting: false,
            mouse_capture_enabled: true,
            escalations: Vec::new(),
            approvals: Vec::new(),
            traces: Vec::new(),
            trace_scroll: 0,
            memories: Vec::new(),
            memory_scope_filter: None,
            memory_kind_filter: None,
            memory_search: String::new(),
            memory_searching: false,
            memory_idx: 0,
            memory_scope_hitboxes: Vec::new(),
            memory_kind_hitboxes: Vec::new(),
            schedules: Vec::new(),
            schedule_idx: 0,
            metrics_group_by: MetricsGroupBy::ByRun,
            metrics_sort: MetricsSort::Tokens,
            metrics_bundle_idx: 0,
            metrics_ledger_idx: 0,
            metrics_ledger_scroll: 0,
            metrics_focus_ledger: false,
            metrics_bundle_hitboxes: Vec::new(),
            metrics_group_hitboxes: Vec::new(),
            metrics_sort_hitboxes: Vec::new(),
            metrics_ledger_hitboxes: Vec::new(),
            metrics_ledger_rect: None,
            nav_hitboxes: Vec::new(),
            inbox_hitbox: None,
            top_copy_hitbox: None,
            detach_hitbox: None,
            collapsed_runs: HashSet::new(),
            sidebar_selected_idx: 0,
            sidebar_scroll: 0,
            sidebar_hitboxes: Vec::new(),
            sidebar_cancel_hitbox: None,
            sidebar_delete_hitbox: None,
            graph_hitboxes: Vec::new(),
            agent_back_hitbox: None,
            agent_toggle_hitbox: None,
            agent_takeover_hitbox: None,
            agent_swap_hitbox: None,
            agent_copy_hitbox: None,
            agent_finish_hitbox: None,
            modal: ModalMode::None,
            status_banner:
                "Live Orchestrator PTY active  │  [Shift+↑] Nav Bar  │  [Ctrl-b ←/→] Switch Tabs  │  [Ctrl-b d] Detach"
                    .to_string(),
            default_repo: cwd,
        }
    }
}

impl TuiApp {
    /// Flattens the Herdr-style Graph left sidebar tree (Bundle Runs + expanded Tasks).
    pub fn build_sidebar_entries(&self) -> Vec<SidebarEntry> {
        let mut entries = Vec::new();
        for (run_idx, r) in self.runs.iter().enumerate() {
            let run_id = r["run_id"].as_str().unwrap_or("").to_string();
            let raw_name = r["bundle_name"]
                .as_str()
                .filter(|s| !s.is_empty())
                .or_else(|| r["bundle_id"].as_str())
                .unwrap_or("run");
            let base_label = raw_name
                .strip_prefix("lattice.")
                .unwrap_or(raw_name);
            let label = match r["task_summary"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(ts) => format!("{base_label} · {ts}"),
                None => base_label.to_string(),
            };
            let status = r["status"].as_str().unwrap_or("queued").to_string();
            let tasks = r["tasks"].as_array();
            let is_coord_task = |t: &Value| {
                t["kind"].as_str() == Some("coordinator")
                    || t["step_id"].as_str() == Some("coordinator")
            };
            let total_count = tasks
                .map(|a| a.iter().filter(|t| !is_coord_task(t)).count())
                .unwrap_or(0);
            let done_count = tasks
                .map(|a| {
                    a.iter()
                        .filter(|t| {
                            !is_coord_task(t)
                                && matches!(t["status"].as_str(), Some("passed" | "completed"))
                        })
                        .count()
                })
                .unwrap_or(0);
            let collapsed = self.collapsed_runs.contains(&run_id);

            entries.push(SidebarEntry::Run {
                run_idx,
                run_id: run_id.clone(),
                label,
                status,
                done_count,
                total_count,
                collapsed,
            });

            if !collapsed && let Some(tlist) = tasks {
                let len = tlist.len();
                for (ti, task) in tlist.iter().enumerate() {
                    let tlabel = task["label"]
                        .as_str()
                        .or_else(|| task["step_id"].as_str())
                        .unwrap_or("task")
                        .to_string();
                    let tstatus = task["status"].as_str().unwrap_or("pending").to_string();
                    let tool_icon = task["active_tool_icon"].as_str().map(String::from);
                    let seat_id = task["seat_id"].as_str().map(String::from);
                    let child_run_id = task["child_run_id"].as_str().map(String::from);
                    entries.push(SidebarEntry::Task {
                        run_idx,
                        run_id: run_id.clone(),
                        label: tlabel,
                        status: tstatus,
                        tool_icon,
                        seat_id,
                        child_run_id,
                        is_last: ti + 1 == len,
                    });
                }
            }
        }
        entries
    }

    pub fn prompt_delete_selected_run(&mut self) {
        let target = self
            .selected_run_id
            .as_deref()
            .and_then(|rid| self.runs.iter().find(|r| r["run_id"].as_str() == Some(rid)))
            .or_else(|| self.runs.get(self.selected_run_idx));
        if let Some(r) = target {
            let rid = r["run_id"].as_str().unwrap_or("").to_string();
            if rid.is_empty() {
                return;
            }
            let raw_name = r["bundle_name"]
                .as_str()
                .filter(|s| !s.is_empty())
                .or_else(|| r["bundle_id"].as_str())
                .unwrap_or(&rid);
            let base_label = raw_name
                .strip_prefix("lattice.")
                .unwrap_or(raw_name);
            let label = match r["task_summary"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(ts) => format!("{base_label} · {ts}"),
                None => base_label.to_string(),
            };
            let status = r["status"].as_str().unwrap_or("unknown").to_string();
            self.modal = ModalMode::ConfirmDeleteRun {
                run_id: rid,
                label,
                status,
            };
        } else {
            self.status_banner = "No bundle run selected to delete.".to_string();
        }
    }

    /// Returns which Seat ID should currently be attached over `pty.sock`.
    pub fn active_pty_seat(&self) -> Option<String> {
        match self.tab {
            NavTab::Orchestrator => Some(ORCHESTRATOR_SEAT_ID.to_string()),
            NavTab::Graph if self.graph_focus == GraphFocus::LiveAgentPane => {
                self.open_agent_seat_id.clone()
            }
            _ => None,
        }
    }

    pub fn is_live_pty_forwarding(&self) -> bool {
        if self.nav_focused || self.modal != ModalMode::None {
            return false;
        }
        match self.tab {
            NavTab::Orchestrator => self.pty_alive && !self.orch_sidebar_focused,
            NavTab::Graph => {
                self.graph_focus == GraphFocus::LiveAgentPane
                    && self.agent_pane_view == AgentPaneView::LivePty
                    && self.pty_alive
            }
            _ => false,
        }
    }

    fn apply_settings_value(&mut self, val: &Value) {
        self.settings = val.clone();
        if let Some(tid) = val["theme"].as_str() {
            self.theme = theme_by_id(tid);
        }
    }

    pub fn harness_profile_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.settings["harness_profiles"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|p| p["name"].as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        for fallback in ["codex", "opencode", "mock"] {
            if !names.iter().any(|n| n == fallback) {
                names.push(fallback.to_string());
            }
        }
        names
    }

    pub fn worker_harness_choices(&self) -> Vec<String> {
        let mut out = vec!["default".to_string()];
        out.extend(self.harness_profile_names());
        out
    }

    pub fn endpoint_ids(&self) -> Vec<String> {
        self.settings["endpoints"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|e| e["id"].as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Dynamic model choices for the currently selected Orchestrator Harness profile.
    pub fn orchestrator_model_choices(&self) -> Vec<String> {
        let mut out = vec!["default".to_string()];
        let cur = self.settings["orchestrator_model"]
            .as_str()
            .unwrap_or("default")
            .trim();
        if let Some(cat) = &self.orch_profile_catalog
            && let Some(arr) = cat["models"].as_array()
        {
            for m in arr {
                if let Some(slug) = m["slug"].as_str()
                    && !slug.is_empty()
                    && !out.iter().any(|x| x == slug)
                {
                    out.push(slug.to_string());
                }
            }
        }
        if !cur.is_empty() && cur != "default" && !out.iter().any(|x| x == cur) {
            out.push(cur.to_string());
        }
        out
    }

    /// Dynamic reasoning-effort choices for the currently selected Orchestrator Harness + Model.
    pub fn orchestrator_effort_choices(&self) -> Vec<String> {
        let mut out = vec!["default".to_string()];
        let cur_model = self.settings["orchestrator_model"]
            .as_str()
            .unwrap_or("default")
            .trim();
        if let Some(cat) = &self.orch_profile_catalog {
            let arr_opt = if cur_model.is_empty() || cur_model == "default" {
                cat["default_efforts"].as_array()
            } else {
                cat["models"]
                    .as_array()
                    .and_then(|models| {
                        models
                            .iter()
                            .find(|m| m["slug"].as_str() == Some(cur_model))
                            .and_then(|m| m["efforts"].as_array())
                    })
                    .or_else(|| cat["default_efforts"].as_array())
            };
            if let Some(arr) = arr_opt {
                for e in arr {
                    if let Some(es) = e.as_str()
                        && !es.is_empty()
                        && !out.iter().any(|x| x == es)
                    {
                        out.push(es.to_string());
                    }
                }
            }
        }
        out
    }
}

struct PtyConnectionHandle {
    seat_id: String,
    last_sent_size: (u16, u16),
    input_tx: mpsc::UnboundedSender<Vec<u8>>,
    resize_tx: mpsc::UnboundedSender<(u16, u16)>,
    scroll_tx: mpsc::UnboundedSender<(i32, u16, u16)>,
    abort: tokio::task::AbortHandle,
}

enum PtyInbound {
    Snapshot(ScreenSnapshot),
    Diff(ScreenDiffPacket),
    Status {
        alive: bool,
        vt_engine: Option<String>,
    },
    Disconnected,
}

/// Bounded RPC helper for interactive TUI actions: never blocks longer than 3s, and
/// transparently reconnects once if the daemon restarted or the socket closed.
async fn ui_call(
    client: &mut ControlClient,
    runtime_dir: &Path,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    let timeout = Duration::from_secs(3);
    match client.call_with_timeout(method, params.clone(), timeout).await {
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

struct SyncQuery {
    tab: NavTab,
    selected_run_id: Option<String>,
    selected_bundle: Option<(String, Option<String>)>,
    open_agent_seat_id: Option<String>,
}

struct DaemonPollUpdate {
    daemon_info: Option<Value>,
    settings: Option<Value>,
    orch_profile_catalog: Option<Value>,
    orchestrator: Option<Value>,
    bundles: Option<Vec<Value>>,
    bundle_detail: Option<Value>,
    runs: Option<Vec<Value>>,
    escalations: Option<Vec<Value>>,
    approvals: Option<Vec<Value>>,
    graph: Option<Value>,
    agent_transcripts: Option<Vec<Value>>,
    traces: Option<Vec<Value>>,
    memories: Option<Vec<Value>>,
    schedules: Option<Vec<Value>>,
}

async fn connect_or_autostart(
    opts: &TuiLaunchOptions,
) -> Result<(ControlClient, bool), Box<dyn std::error::Error>> {
    if let Ok(client) = ControlClient::connect_and_auth_cli(&opts.runtime_dir, "tui").await {
        return Ok((client, false));
    }
    if !opts.auto_start {
        eprintln!(
            "Could not connect to latticed at {}.",
            opts.runtime_dir.display()
        );
        eprintln!("Start the daemon first (or omit --no-auto-start):");
        eprintln!("  latticed start --load-examples");
        return Err("latticed daemon is not running".into());
    }

    let daemon_bin = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("latticed")))
        .filter(|p| p.exists())
        .unwrap_or_else(|| PathBuf::from("latticed"));

    fs::create_dir_all(&opts.runtime_dir)?;
    let _ = fs::set_permissions(&opts.runtime_dir, fs::Permissions::from_mode(0o700));
    let log_path = opts.runtime_dir.join("latticed.log");
    let log_out = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let log_err = log_out.try_clone()?;

    let mut cmd = Command::new(&daemon_bin);
    cmd.arg("start")
        .arg("--runtime-dir")
        .arg(&opts.runtime_dir);
    if let Some(data_dir) = &opts.data_dir {
        cmd.arg("--data-dir").arg(data_dir);
    }
    if let Some(harness) = &opts.orchestrator_harness {
        cmd.arg("--orchestrator-harness").arg(harness);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(log_out))
        .stderr(Stdio::from(log_err));

    // Detach daemon cleanly into its own OS session so TUI detach never interrupts it (AT-02)
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }

    cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            format!(
                "Failed to auto-start '{}': executable not found. Install latticed next to the lattice binary or on PATH.",
                daemon_bin.display()
            )
        } else {
            format!(
                "Failed to auto-start '{}' (log: {}): {e}",
                daemon_bin.display(),
                log_path.display()
            )
        }
    })?;

    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if let Ok(client) = ControlClient::connect_and_auth_cli(&opts.runtime_dir, "tui").await {
            return Ok((client, true));
        }
    }

    Err(format!(
        "Timed out waiting for auto-started latticed at {} (check {})",
        opts.runtime_dir.display(),
        log_path.display()
    )
    .into())
}

pub async fn run_tui(opts: TuiLaunchOptions) -> Result<(), Box<dyn std::error::Error>> {
    let (mut client, auto_started) = connect_or_autostart(&opts).await?;

    let mut app = TuiApp::default();
    if let Ok(v) = client.call("settings.get", json!({})).await
        && let Some(r) = v.get("result")
    {
        app.apply_settings_value(r);
    }
    // Ensure Orchestrator live PTY is running if daemon was started without bootstrap
    let _ = client
        .call("orchestrator.bootstrap", json!({ "cols": 120, "rows": 34 }))
        .await;
    if auto_started {
        app.status_banner =
            "Auto-started latticed  │  [Shift+↑] Nav Bar  │  [Ctrl-b ←/→] Tabs  │  [Ctrl-b d] Detach"
                .to_string();
    }
    refresh_state(&mut client, &mut app).await;

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(
        stdout,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    )?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let (pty_tx, mut pty_rx) = mpsc::unbounded_channel::<PtyInbound>();
    let mut pty_conn: Option<PtyConnectionHandle> = None;

    let res = run_event_loop(
        &mut terminal,
        &mut client,
        &opts.runtime_dir,
        &mut app,
        &pty_tx,
        &mut pty_rx,
        &mut pty_conn,
    )
    .await;

    if let Some(conn) = pty_conn {
        conn.abort.abort();
    }

    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        DisableBracketedPaste,
        DisableMouseCapture,
        LeaveAlternateScreen
    )?;
    terminal.show_cursor()?;

    if let Err(err) = res {
        eprintln!("TUI exited with error: {err}");
    } else {
        println!(
            "Detached cleanly from latticed (live Orchestrator PTY & all Bundle Runs continue in background)."
        );
    }
    Ok(())
}

async fn run_event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    client: &mut ControlClient,
    runtime_dir: &Path,
    app: &mut TuiApp,
    pty_tx: &mpsc::UnboundedSender<PtyInbound>,
    pty_rx: &mut mpsc::UnboundedReceiver<PtyInbound>,
    pty_conn: &mut Option<PtyConnectionHandle>,
) -> Result<(), Box<dyn std::error::Error>> {
    // 1. Dedicated OS thread for zero-latency terminal input (0ms wakeup in tokio::select!)
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<Event>();
    let input_stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_flag = input_stop.clone();
    std::thread::spawn(move || {
        while !stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
            if event::poll(Duration::from_millis(25)).unwrap_or(false)
                && let Ok(ev) = event::read()
                && ev_tx.send(ev).is_err()
            {
                break;
            }
        }
    });

    // 2. Background daemon metadata poller (NEVER blocks keystrokes or PTY echo!)
    let (poll_tx, mut poll_rx) = mpsc::unbounded_channel::<DaemonPollUpdate>();
    let sync_query = std::sync::Arc::new(std::sync::Mutex::new(SyncQuery {
        tab: app.tab,
        selected_run_id: app.selected_run_id.clone(),
        selected_bundle: None,
        open_agent_seat_id: app.open_agent_seat_id.clone(),
    }));
    let sync_notify = std::sync::Arc::new(Notify::new());
    let bg_query = sync_query.clone();
    let bg_notify = sync_notify.clone();
    let bg_run_dir = runtime_dir.to_path_buf();
    // Instant (<1ms) bus.sock push subscriber so WebUI/CLI mutations wake the TUI immediately!
    let bus_notify = sync_notify.clone();
    let bus_sock_path = runtime_dir.join("bus.sock");
    let bus_events_task = tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        loop {
            if let Ok(stream) = tokio::net::UnixStream::connect(&bus_sock_path).await {
                let (rd, mut wr) = stream.into_split();
                let sub = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"events.subscribe\",\"params\":{}}\n";
                if wr.write_all(sub.as_bytes()).await.is_ok() {
                    let mut lines = BufReader::new(rd).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        if line.contains("\"session.event\"") {
                            bus_notify.notify_one();
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });
    let bg_task = tokio::spawn(async move {
        let mut bg_client: Option<ControlClient> =
            ControlClient::connect_and_auth_cli(&bg_run_dir, "tui")
                .await
                .ok();
        let mut last_activity = std::time::Instant::now();
        loop {
            // Adaptive cadence: 450ms while active, 1600ms safety sweep when idle (bus.sock wakes in <1ms)
            let wait_ms = if last_activity.elapsed() < Duration::from_secs(5) {
                450
            } else {
                1600
            };
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(wait_ms)) => {}
                _ = bg_notify.notified() => {
                    last_activity = std::time::Instant::now();
                }
            }
            if bg_client.is_none() {
                bg_client = ControlClient::connect_and_auth_cli(&bg_run_dir, "tui")
                    .await
                    .ok();
            }
            let Some(cli) = bg_client.as_mut() else {
                continue;
            };
            let q = {
                let g = bg_query.lock().unwrap();
                (
                    g.tab,
                    g.selected_run_id.clone(),
                    g.selected_bundle.clone(),
                    g.open_agent_seat_id.clone(),
                )
            };
            let (upd, healthy) = poll_daemon_once(cli, q.0, q.1, q.2, q.3).await;
            if !healthy {
                bg_client = None;
            }
            if poll_tx.send(upd).is_err() {
                break;
            }
        }
    });

    let mut anim_interval = tokio::time::interval(Duration::from_millis(120));
    anim_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Initial draw + PTY attach immediately
    terminal.draw(|f| draw_ui(f, app))?;
    sync_pty_attachment(runtime_dir, app, pty_tx, pty_conn);

    loop {
        let mut needs_draw = false;
        let mut should_exit = false;
        let mut mutated_daemon = false;

        tokio::select! {
            biased;
            // Priority 1: Instant keystroke & mouse handling (drain ALL queued events in batch!)
            maybe_ev = ev_rx.recv() => {
                let Some(first_ev) = maybe_ev else { break };
                let mut batch = vec![first_ev];
                while let Ok(more) = ev_rx.try_recv() {
                    batch.push(more);
                }
                for ev in batch {
                    match ev {
                        Event::Key(key) => {
                            if key.kind == KeyEventKind::Release {
                                continue;
                            }
                            let was_pty = app.is_live_pty_forwarding();
                            if handle_key(key, client, runtime_dir, app, pty_conn).await {
                                should_exit = true;
                                break;
                            }
                            if !was_pty
                                || !app.is_live_pty_forwarding()
                                || app.nav_focused
                                || app.ctrl_b_prefix
                            {
                                needs_draw = true;
                                if !was_pty || !app.is_live_pty_forwarding() {
                                    mutated_daemon = true;
                                }
                            }
                        }
                        Event::Mouse(mouse) => {
                            if matches!(mouse.kind, MouseEventKind::Moved) {
                                continue;
                            }
                            let is_click = matches!(mouse.kind, MouseEventKind::Down(_));
                            if handle_mouse(mouse, client, runtime_dir, app, pty_conn).await {
                                should_exit = true;
                                break;
                            }
                            if is_click {
                                mutated_daemon = true;
                            }
                            needs_draw = true;
                        }
                        Event::Paste(text) => {
                            if app.is_live_pty_forwarding()
                                && let Some(conn) = pty_conn.as_ref()
                            {
                                let mut bytes = Vec::with_capacity(text.len() + 12);
                                bytes.extend_from_slice(b"\x1b[200~");
                                bytes.extend_from_slice(text.as_bytes());
                                bytes.extend_from_slice(b"\x1b[201~");
                                let _ = conn.input_tx.send(bytes);
                            }
                        }
                        Event::Resize(_, _) => {
                            needs_draw = true;
                        }
                        _ => {}
                    }
                }
            }
            // Priority 2: Instant binary ScreenDiff / ScreenSnapshot from pty.sock!
            maybe_pty = pty_rx.recv() => {
                let Some(first_msg) = maybe_pty else { break };
                apply_pty_inbound(app, pty_conn, first_msg);
                while let Ok(more) = pty_rx.try_recv() {
                    apply_pty_inbound(app, pty_conn, more);
                }
                needs_draw = true;
            }
            // Priority 3: Background daemon state updates (dirty-only redraw: 0 wasted idle repaints!)
            maybe_upd = poll_rx.recv() => {
                if let Some(upd) = maybe_upd {
                    let mut changed = apply_daemon_update(app, upd);
                    while let Ok(more) = poll_rx.try_recv() {
                        if apply_daemon_update(app, more) {
                            changed = true;
                        }
                    }
                    if changed {
                        needs_draw = true;
                    }
                }
            }
            // Priority 4: Graph animation tick (only redraws when Graph tab is visible!)
            _ = anim_interval.tick() => {
                app.tick = app.tick.wrapping_add(1);
                if app.tab == NavTab::Graph && app.graph_focus != GraphFocus::LiveAgentPane {
                    needs_draw = true;
                }
            }
        }

        if should_exit {
            break;
        }

        // Update background query target if user changed tabs/runs/selection
        {
            let mut g = sync_query.lock().unwrap();
            g.tab = app.tab;
            g.selected_run_id = app.selected_run_id.clone();
            g.open_agent_seat_id = app.open_agent_seat_id.clone();
            g.selected_bundle = app.bundles.get(app.selected_bundle_idx).and_then(|b| {
                b["bundle_id"]
                    .as_str()
                    .map(|id| (id.to_string(), b["version"].as_str().map(String::from)))
            });
        }
        if mutated_daemon {
            sync_notify.notify_one();
        }

        if needs_draw {
            terminal.draw(|f| draw_ui(f, app))?;
            sync_pty_attachment(runtime_dir, app, pty_tx, pty_conn);
        }
    }

    input_stop.store(true, std::sync::atomic::Ordering::Relaxed);
    bus_events_task.abort();
    bg_task.abort();
    Ok(())
}

fn apply_pty_inbound(
    app: &mut TuiApp,
    pty_conn: &mut Option<PtyConnectionHandle>,
    msg: PtyInbound,
) {
    match msg {
        PtyInbound::Snapshot(snap) => app.pty_snapshot = Some(snap),
        PtyInbound::Diff(diff) => {
            if let Some(snap) = app.pty_snapshot.as_mut()
                && snap.cols == diff.cols
                && snap.rows == diff.rows
            {
                snap.cursor_x = diff.cursor_x;
                snap.cursor_y = diff.cursor_y;
                for dr in diff.dirty_rows {
                    let idx = dr.row as usize;
                    if idx < snap.grid.len() {
                        snap.grid[idx] = dr.cells;
                    }
                }
            }
        }
        PtyInbound::Status { alive, vt_engine } => {
            app.pty_alive = alive;
            if vt_engine.is_some() {
                app.pty_vt_engine = vt_engine;
            }
        }
        PtyInbound::Disconnected => {
            app.pty_alive = false;
            // Clear finished connection handle so sync_pty_attachment can auto-reattach
            // as soon as a newly-spawned replacement PTY (e.g. after harness switch) is live!
            if pty_conn
                .as_ref()
                .map(|c| c.abort.is_finished())
                .unwrap_or(false)
            {
                *pty_conn = None;
            }
        }
    }
}

async fn poll_daemon_once(
    client: &mut ControlClient,
    tab: NavTab,
    selected_run_id: Option<String>,
    selected_bundle: Option<(String, Option<String>)>,
    open_agent_seat_id: Option<String>,
) -> (DaemonPollUpdate, bool) {
    let mut upd = DaemonPollUpdate {
        daemon_info: None,
        settings: None,
        orch_profile_catalog: None,
        orchestrator: None,
        bundles: None,
        bundle_detail: None,
        runs: None,
        escalations: None,
        approvals: None,
        graph: None,
        agent_transcripts: None,
        traces: None,
        memories: None,
        schedules: None,
    };
    let poll_timeout = Duration::from_secs(2);
    if let Ok(v) = client
        .call_with_timeout("orchestrator.status", json!({}), poll_timeout)
        .await
    {
        upd.orchestrator = v.get("result").cloned();
    } else {
        return (upd, false);
    }
    if let Ok(v) = client
        .call_with_timeout("bundle.list", json!({ "limit": 50 }), poll_timeout)
        .await
        && let Some(arr) = v["result"]["runs"].as_array()
    {
        upd.runs = Some(arr.clone());
    }
    if let Ok(v) = client
        .call_with_timeout(
            "escalation.list",
            json!({ "status": "pending" }),
            poll_timeout,
        )
        .await
        && let Some(arr) = v["result"]["escalations"].as_array()
    {
        upd.escalations = Some(arr.clone());
    }
    if let Ok(v) = client
        .call_with_timeout(
            "approval.list",
            json!({ "status": "pending" }),
            poll_timeout,
        )
        .await
        && let Some(arr) = v["result"]["approvals"].as_array()
    {
        upd.approvals = Some(arr.clone());
    }
    if let Ok(v) = client
        .call_with_timeout("registry.list", json!({}), poll_timeout)
        .await
        && let Some(arr) = v["result"]["bundles"].as_array()
    {
        upd.bundles = Some(arr.clone());
    }

    match tab {
        NavTab::Settings => {
            if let Ok(v) = client
                .call_with_timeout("system.info", json!({}), poll_timeout)
                .await
            {
                upd.daemon_info = v.get("result").cloned();
            }
            if let Ok(v) = client
                .call_with_timeout("settings.get", json!({}), poll_timeout)
                .await
            {
                let cur_h = v["result"]["orchestrator_harness"]
                    .as_str()
                    .map(String::from);
                upd.settings = v.get("result").cloned();
                if let Ok(mv) = client
                    .call_with_timeout(
                        "harness.models",
                        json!({ "name": cur_h }),
                        poll_timeout,
                    )
                    .await
                {
                    upd.orch_profile_catalog = mv.get("result").cloned();
                }
            }
            if let Ok(v) = client
                .call_with_timeout("schedule.list", json!({}), poll_timeout)
                .await
                && let Some(arr) = v["result"]["schedules"].as_array()
            {
                upd.schedules = Some(arr.clone());
            }
            if let Ok(v) = client
                .call_with_timeout("trace.list", json!({}), poll_timeout)
                .await
                && let Some(arr) = v["result"]["traces"].as_array()
            {
                upd.traces = Some(arr.clone());
            }
        }
        NavTab::Catalog => {
            if let Some((bid, ver)) = selected_bundle
                && let Ok(det) = client
                    .call_with_timeout(
                        "registry.get",
                        json!({ "bundle_id": bid, "version": ver }),
                        poll_timeout,
                    )
                    .await
            {
                upd.bundle_detail = det.get("result").cloned();
            }
        }
        NavTab::Graph => {
            if let Some(ref rid) = selected_run_id
                && let Ok(v) = client
                    .call_with_timeout("bundle.graph.get", json!({ "run_id": rid }), poll_timeout)
                    .await
            {
                upd.graph = v.get("result").cloned();
            }
            if let Some(sid) = open_agent_seat_id {
                if let Ok(v) = client
                    .call_with_timeout(
                        "seat.transcript.list",
                        json!({ "seat_id": sid }),
                        poll_timeout,
                    )
                    .await
                    && let Some(arr) = v["result"]["entries"].as_array()
                {
                    upd.agent_transcripts = Some(arr.clone());
                }
                if let Some(ref rid) = selected_run_id
                    && let Ok(v) = client
                        .call_with_timeout("trace.list", json!({ "run_id": rid }), poll_timeout)
                        .await
                    && let Some(arr) = v["result"]["traces"].as_array()
                {
                    upd.traces = Some(arr.clone());
                }
            }
        }
        NavTab::Metrics => {
            if let Ok(v) = client
                .call_with_timeout("trace.list", json!({}), poll_timeout)
                .await
                && let Some(arr) = v["result"]["traces"].as_array()
            {
                upd.traces = Some(arr.clone());
            }
        }
        NavTab::Memory => {
            if let Ok(v) = client
                .call_with_timeout("settings.get", json!({}), poll_timeout)
                .await
            {
                upd.settings = v.get("result").cloned();
            }
            if let Ok(v) = client
                .call_with_timeout("memory.list", json!({ "limit": 200 }), poll_timeout)
                .await
                && let Some(arr) = v["result"]["memories"].as_array()
            {
                upd.memories = Some(arr.clone());
            }
        }
        NavTab::Orchestrator => {}
    }
    (upd, true)
}

fn apply_daemon_update(app: &mut TuiApp, upd: DaemonPollUpdate) -> bool {
    let mut changed = false;
    if let Some(v) = upd.daemon_info
        && app.daemon_info != v
    {
        app.daemon_info = v;
        changed = true;
    }
    if let Some(s) = upd.settings {
        app.apply_settings_value(&s);
    }
    if let Some(cat) = upd.orch_profile_catalog
        && app.orch_profile_catalog.as_ref() != Some(&cat)
    {
        app.orch_profile_catalog = Some(cat);
        changed = true;
    }
    if let Some(v) = upd.orchestrator
        && app.orchestrator != v
    {
        app.orchestrator = v;
        changed = true;
    }
    if let Some(arr) = upd.bundles
        && app.bundles != arr
    {
        app.bundles = arr;
        if !app.bundles.is_empty() && app.selected_bundle_idx >= app.bundles.len() {
            app.selected_bundle_idx = 0;
        }
        changed = true;
    }
    if let Some(det) = upd.bundle_detail
        && app.selected_bundle_detail.as_ref() != Some(&det)
    {
        app.selected_bundle_detail = Some(det);
        changed = true;
    }
    if let Some(arr) = upd.runs {
        let top_runs: Vec<Value> = arr
            .iter()
            .filter(|r| r["parent_run_id"].is_null())
            .cloned()
            .collect();
        let next_runs = if top_runs.is_empty() { arr } else { top_runs };
        if app.runs != next_runs {
            app.runs = next_runs;
            changed = true;
        }
        let newest = app
            .runs
            .first()
            .and_then(|r| r["run_id"].as_str().map(String::from));
        if newest.is_some()
            && newest != app.last_seen_top_run_id
            && app.run_stack.is_empty()
            && app.open_agent_seat_id.is_none()
        {
            app.last_seen_top_run_id = newest.clone();
            app.selected_run_id = newest;
            app.selected_run_idx = 0;
            app.selected_node_idx = 0;
            changed = true;
        } else if app.selected_run_id.is_none()
            && let Some(first) = app.runs.first()
        {
            app.selected_run_id = first["run_id"].as_str().map(String::from);
            app.selected_run_idx = 0;
            changed = true;
        }
    }
    if let Some(arr) = upd.escalations
        && app.escalations != arr
    {
        app.escalations = arr;
        changed = true;
    }
    if let Some(arr) = upd.approvals
        && app.approvals != arr
    {
        app.approvals = arr;
        changed = true;
    }
    if let Some(g) = upd.graph
        && app.graph.as_ref() != Some(&g)
    {
        app.graph = Some(g);
        changed = true;
    }
    if let Some(arr) = upd.agent_transcripts
        && app.agent_transcripts != arr
    {
        app.agent_transcripts = arr;
        changed = true;
    }
    if let Some(arr) = upd.traces
        && app.traces != arr
    {
        app.traces = arr;
        changed = true;
    }
    if let Some(arr) = upd.memories
        && app.memories != arr
    {
        app.memories = arr;
        changed = true;
    }
    if let Some(arr) = upd.schedules
        && app.schedules != arr
    {
        app.schedules = arr;
        changed = true;
    }
    changed
}

fn sync_pty_attachment(
    runtime_dir: &Path,
    app: &mut TuiApp,
    pty_tx: &mpsc::UnboundedSender<PtyInbound>,
    pty_conn: &mut Option<PtyConnectionHandle>,
) {
    // Drop any finished/closed connection handle so we cleanly reattach if the Seat PTY restarted.
    if pty_conn
        .as_ref()
        .map(|c| c.abort.is_finished())
        .unwrap_or(false)
    {
        *pty_conn = None;
    }

    let desired = app.active_pty_seat();
    let current = pty_conn.as_ref().map(|c| c.seat_id.clone());

    if desired == current {
        // Propagate live pane size changes cleanly to the attached PTY!
        if let Some(conn) = pty_conn.as_mut()
            && conn.last_sent_size != app.last_pty_inner_size
        {
            conn.last_sent_size = app.last_pty_inner_size;
            let _ = conn.resize_tx.send(app.last_pty_inner_size);
        }
        return;
    }

    if let Some(old) = pty_conn.take() {
        old.abort.abort();
    }
    app.pty_snapshot = None;
    app.pty_alive = false;
    app.pty_vt_engine = None;

    let Some(seat_id) = desired else {
        app.last_pty_connect_attempt = None;
        return;
    };

    // Avoid tight reconnect loops if a seat PTY is temporarily stopped/restarting
    if let Some(prev) = app.last_pty_connect_attempt
        && prev.elapsed() < Duration::from_millis(200)
    {
        return;
    }
    app.last_pty_connect_attempt = Some(Instant::now());

    let sock_path = runtime_dir.join("pty.sock");
    let token_path = runtime_dir.join("control.token");
    let Ok(token) = std::fs::read_to_string(&token_path) else {
        return;
    };
    let token = token.trim().to_string();

    let (cols, rows) = app.last_pty_inner_size;
    let (in_tx, mut in_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let (res_tx, mut res_rx) = mpsc::unbounded_channel::<(u16, u16)>();
    let (scroll_tx, mut scroll_rx) = mpsc::unbounded_channel::<(i32, u16, u16)>();
    let out_tx = pty_tx.clone();
    let seat_c = seat_id.clone();

    let handle = tokio::spawn(async move {
        let Ok(stream) = UnixStream::connect(&sock_path).await else {
            let _ = out_tx.send(PtyInbound::Disconnected);
            return;
        };
        let (mut reader, mut writer) = stream.into_split();
        let attach = PtyFrame {
            frame_type: PtyFrameType::AuthAttach,
            flags: 0,
            stream_id: 0,
            payload: serde_json::to_vec(&json!({
                "control_token": token,
                "seat_id": seat_c,
                "mode": "screen_state",
                "cols": cols.max(20),
                "rows": rows.max(8),
            }))
            .unwrap_or_default(),
        };
        let Ok(enc) = attach.encode() else {
            let _ = out_tx.send(PtyInbound::Disconnected);
            return;
        };
        if writer.write_all(&enc).await.is_err() {
            let _ = out_tx.send(PtyInbound::Disconnected);
            return;
        }
        let _ = writer.flush().await;

        loop {
            tokio::select! {
                frame = PtyFrame::read_from(&mut reader) => {
                    match frame {
                        Ok(f) => match f.frame_type {
                            PtyFrameType::AuthOk => {
                                if let Ok(v) = serde_json::from_slice::<Value>(&f.payload) {
                                    let alive = v["process_alive"].as_bool().unwrap_or(false);
                                    let vt_engine = v["vt_engine"].as_str().map(String::from);
                                    let _ = out_tx.send(PtyInbound::Status { alive, vt_engine });
                                }
                            }
                            PtyFrameType::ScreenSnapshot => {
                                let decoded = if (f.flags & 1) != 0 {
                                    decode_screen_snapshot_binary(&f.payload)
                                } else {
                                    serde_json::from_slice::<ScreenSnapshot>(&f.payload).ok()
                                };
                                if let Some(snap) = decoded {
                                    let _ = out_tx.send(PtyInbound::Snapshot(snap));
                                }
                            }
                            PtyFrameType::ScreenDiff => {
                                if let Some(diff) = decode_screen_diff_binary(&f.payload) {
                                    let _ = out_tx.send(PtyInbound::Diff(diff));
                                }
                            }
                            PtyFrameType::StreamEof => {
                                let _ = out_tx.send(PtyInbound::Status {
                                    alive: false,
                                    vt_engine: None,
                                });
                                break;
                            }
                            PtyFrameType::Error => break,
                            _ => {}
                        },
                        Err(_) => break,
                    }
                }
                maybe_in = in_rx.recv() => {
                    match maybe_in {
                        Some(bytes) => {
                            let f = PtyFrame {
                                frame_type: PtyFrameType::PtyInput,
                                flags: 0,
                                stream_id: 1,
                                payload: bytes,
                            };
                            if let Ok(enc) = f.encode() {
                                if writer.write_all(&enc).await.is_err() {
                                    break;
                                }
                                let _ = writer.flush().await;
                            }
                        }
                        None => break,
                    }
                }
                maybe_res = res_rx.recv() => {
                    match maybe_res {
                        Some((c, r)) => {
                            let mut p = Vec::with_capacity(4);
                            p.extend_from_slice(&c.max(20).to_be_bytes());
                            p.extend_from_slice(&r.max(8).to_be_bytes());
                            let f = PtyFrame {
                                frame_type: PtyFrameType::PtyResize,
                                flags: 0,
                                stream_id: 1,
                                payload: p,
                            };
                            if let Ok(enc) = f.encode() {
                                if writer.write_all(&enc).await.is_err() {
                                    break;
                                }
                                let _ = writer.flush().await;
                            }
                        }
                        None => break,
                    }
                }
                maybe_scroll = scroll_rx.recv() => {
                    match maybe_scroll {
                        Some((delta, col, row)) => {
                            let mut p = Vec::with_capacity(8);
                            p.extend_from_slice(&delta.to_be_bytes());
                            p.extend_from_slice(&col.to_be_bytes());
                            p.extend_from_slice(&row.to_be_bytes());
                            let f = PtyFrame {
                                frame_type: PtyFrameType::PtyScroll,
                                flags: 0,
                                stream_id: 1,
                                payload: p,
                            };
                            if let Ok(enc) = f.encode() {
                                if writer.write_all(&enc).await.is_err() {
                                    break;
                                }
                                let _ = writer.flush().await;
                            }
                        }
                        None => break,
                    }
                }
            }
        }
        let _ = out_tx.send(PtyInbound::Disconnected);
    });

    *pty_conn = Some(PtyConnectionHandle {
        seat_id,
        last_sent_size: (cols, rows),
        input_tx: in_tx,
        resize_tx: res_tx,
        scroll_tx,
        abort: handle.abort_handle(),
    });
}

async fn refresh_state(client: &mut ControlClient, app: &mut TuiApp) {
    if let Ok(v) = client.call("system.info", json!({})).await
        && let Some(r) = v.get("result")
    {
        app.daemon_info = r.clone();
    }
    if let Ok(v) = client.call("orchestrator.status", json!({})).await
        && let Some(r) = v.get("result")
    {
        app.orchestrator = r.clone();
    }
    if let Ok(v) = client.call("registry.list", json!({})).await
        && let Some(arr) = v["result"]["bundles"].as_array()
    {
        app.bundles = arr.clone();
        if !app.bundles.is_empty() && app.selected_bundle_idx >= app.bundles.len() {
            app.selected_bundle_idx = 0;
        }
        if app.tab == NavTab::Catalog
            && let Some(b) = app.bundles.get(app.selected_bundle_idx)
            && let Some(bid) = b["bundle_id"].as_str()
        {
            let ver = b["version"].as_str();
            if let Ok(det) = client
                .call("registry.get", json!({ "bundle_id": bid, "version": ver }))
                .await
            {
                app.selected_bundle_detail = det.get("result").cloned();
            }
        }
    }
    if let Ok(v) = client.call("bundle.list", json!({ "limit": 50 })).await
        && let Some(arr) = v["result"]["runs"].as_array()
    {
        // Only show top-level runs as tabs (nested child runs are opened by clicking nested nodes!)
        let top_runs: Vec<Value> = arr
            .iter()
            .filter(|r| r["parent_run_id"].is_null())
            .cloned()
            .collect();
        app.runs = if top_runs.is_empty() {
            arr.clone()
        } else {
            top_runs
        };

        let newest = app
            .runs
            .first()
            .and_then(|r| r["run_id"].as_str().map(String::from));
        if newest.is_some()
            && newest != app.last_seen_top_run_id
            && app.run_stack.is_empty()
            && app.open_agent_seat_id.is_none()
        {
            app.last_seen_top_run_id = newest.clone();
            app.selected_run_id = newest;
            app.selected_run_idx = 0;
            app.selected_node_idx = 0;
        } else if app.selected_run_id.is_none()
            && let Some(first) = app.runs.first()
        {
            app.selected_run_id = first["run_id"].as_str().map(String::from);
            app.selected_run_idx = 0;
        }
    }
    if let Ok(v) = client
        .call("escalation.list", json!({ "status": "pending" }))
        .await
        && let Some(arr) = v["result"]["escalations"].as_array()
    {
        app.escalations = arr.clone();
    }
    if let Ok(v) = client
        .call("approval.list", json!({ "status": "pending" }))
        .await
        && let Some(arr) = v["result"]["approvals"].as_array()
    {
        app.approvals = arr.clone();
    }

    if let Some(run_id) = app.selected_run_id.clone() {
        if let Ok(v) = client
            .call("bundle.graph.get", json!({ "run_id": run_id }))
            .await
            && let Some(g) = v.get("result")
        {
            app.graph = Some(g.clone());
            if let Some(nodes) = g["nodes"].as_array()
                && app.selected_node_idx >= nodes.len()
                && !nodes.is_empty()
            {
                app.selected_node_idx = 0;
            }
        }
    }

    if let Some(sid) = app.open_agent_seat_id.clone()
        && let Ok(v) = client
            .call("seat.transcript.list", json!({ "seat_id": sid }))
            .await
        && let Some(arr) = v["result"]["entries"].as_array()
    {
        app.agent_transcripts = arr.clone();
    }

    if matches!(app.tab, NavTab::Metrics | NavTab::Settings)
        && let Ok(v) = client.call("trace.list", json!({})).await
        && let Some(arr) = v["result"]["traces"].as_array()
    {
        app.traces = arr.clone();
    }
    if app.tab == NavTab::Memory
        && let Ok(v) = client.call("memory.list", json!({ "limit": 200 })).await
        && let Some(arr) = v["result"]["memories"].as_array()
    {
        app.memories = arr.clone();
    }
    if app.tab == NavTab::Settings
        && let Ok(v) = client.call("schedule.list", json!({})).await
        && let Some(arr) = v["result"]["schedules"].as_array()
    {
        app.schedules = arr.clone();
    }
}

async fn handle_mouse(
    mouse: MouseEvent,
    client: &mut ControlClient,
    runtime_dir: &Path,
    app: &mut TuiApp,
    pty_conn: &mut Option<PtyConnectionHandle>,
) -> bool {
    if app.modal != ModalMode::None {
        return false;
    }

    // Mouse wheel scrolling on Catalog Spec YAML view or Live Agent Transcript view
    if app.tab == NavTab::Catalog && app.catalog_view == CatalogView::SpecYaml {
        match mouse.kind {
            MouseEventKind::ScrollDown => {
                app.catalog_spec_scroll = app.catalog_spec_scroll.saturating_add(3);
                return false;
            }
            MouseEventKind::ScrollUp => {
                app.catalog_spec_scroll = app.catalog_spec_scroll.saturating_sub(3);
                return false;
            }
            _ => {}
        }
    }
    if app.tab == NavTab::Graph
        && app.graph_focus == GraphFocus::LiveAgentPane
        && matches!(
            app.agent_pane_view,
            AgentPaneView::Transcript | AgentPaneView::Traces
        )
    {
        match mouse.kind {
            MouseEventKind::ScrollDown => {
                app.agent_scroll = app.agent_scroll.saturating_add(3);
                return false;
            }
            MouseEventKind::ScrollUp => {
                app.agent_scroll = app.agent_scroll.saturating_sub(3);
                return false;
            }
            _ => {}
        }
    }
    if app.tab == NavTab::Settings && app.settings_section == SettingsSection::Traces {
        match mouse.kind {
            MouseEventKind::ScrollDown => {
                app.trace_scroll = app.trace_scroll.saturating_add(3);
                return false;
            }
            MouseEventKind::ScrollUp => {
                app.trace_scroll = app.trace_scroll.saturating_sub(3);
                return false;
            }
            _ => {}
        }
    }

    // Mouse wheel scrolling on Metrics Trace Ledger
    if app.tab == NavTab::Metrics {
        match mouse.kind {
            MouseEventKind::ScrollDown => {
                app.metrics_ledger_scroll = app.metrics_ledger_scroll.saturating_add(3);
                return false;
            }
            MouseEventKind::ScrollUp => {
                app.metrics_ledger_scroll = app.metrics_ledger_scroll.saturating_sub(3);
                return false;
            }
            _ => {}
        }
    }

    // Mouse wheel scrolling inside ANY Live PTY pane (Orchestrator, Coordinator, or Bundle Worker)
    // Routes to libghostty-vt 2 MiB scrollback (Codex) OR SGR mouse wheel (OpenCode/full-screen TUIs)!
    if matches!(
        mouse.kind,
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
    ) && let Some(r) = app.pty_inner_rect
        && hit(r, mouse.column, mouse.row)
    {
        if let Some(conn) = pty_conn.as_ref() {
            let delta = if matches!(mouse.kind, MouseEventKind::ScrollUp) {
                -3
            } else {
                3
            };
            let rel_col = mouse.column.saturating_sub(r.x).saturating_add(1);
            let rel_row = mouse.row.saturating_sub(r.y).saturating_add(1);
            let _ = conn.scroll_tx.send((delta, rel_col, rel_row));
        }
        return false;
    }

    // In-pane mouse drag-to-select & auto-copy inside any Live PTY pane
    // (Orchestrator, Bundle Coordinator, or any Bundle Worker Seat)
    if matches!(mouse.kind, MouseEventKind::Drag(MouseButton::Left)) {
        if app.pty_selecting
            && let Some(r) = app.pty_inner_rect
            && r.width > 0
            && r.height > 0
        {
            let clamped_x = mouse
                .column
                .clamp(r.x, r.x.saturating_add(r.width.saturating_sub(1)));
            let clamped_y = mouse
                .row
                .clamp(r.y, r.y.saturating_add(r.height.saturating_sub(1)));
            app.pty_select_end = Some((clamped_x - r.x, clamped_y - r.y));
        }
        return false;
    }
    if matches!(mouse.kind, MouseEventKind::Up(MouseButton::Left)) {
        if app.pty_selecting {
            app.pty_selecting = false;
            if let (Some(a), Some(b)) = (app.pty_select_anchor.take(), app.pty_select_end.take())
                && a != b
                && let Some(snap) = app.pty_snapshot.as_ref()
            {
                let text = extract_pty_selection(snap, a, b);
                if !text.is_empty() {
                    copy_to_clipboard(&text);
                    let line_n = text.lines().count().max(1);
                    app.status_banner = format!(
                        "Copied {} chars ({line_n} line{}) to clipboard (OSC 52)",
                        text.chars().count(),
                        if line_n == 1 { "" } else { "s" }
                    );
                }
            } else {
                app.pty_select_anchor = None;
                app.pty_select_end = None;
            }
        }
        return false;
    }

    if !matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
        return false;
    }
    app.pty_select_anchor = None;
    app.pty_select_end = None;
    app.pty_selecting = false;
    let col = mouse.column;
    let row = mouse.row;

    // 1. Top Nav Bar clicks (instant tab switching, Copy, Detach from anywhere!)
    for &(rect, target_tab) in &app.nav_hitboxes {
        if hit(rect, col, row) {
            app.tab = target_tab;
            app.nav_focused = false;
            if target_tab == NavTab::Graph {
                app.graph_focus = GraphFocus::Sidebar;
                app.open_agent_seat_id = None;
            }
            return false;
        }
    }
    if let Some(r) = app.inbox_hitbox
        && hit(r, col, row)
    {
        app.modal = ModalMode::Inbox { selected_idx: 0 };
        return false;
    }
    if let Some(r) = app.top_copy_hitbox
        && hit(r, col, row)
    {
        copy_active_view(app);
        return false;
    }
    if let Some(r) = app.detach_hitbox
        && hit(r, col, row)
    {
        return true;
    }

    // 2. Orchestrator tab left sidebar clicks (jump straight into that bundle's ★ Coordinator!)
    if app.tab == NavTab::Orchestrator {
        for (rect, run_idx, run_id) in app.orch_sidebar_hitboxes.clone() {
            if hit(rect, col, row) {
                app.selected_run_idx = run_idx;
                app.selected_run_id = Some(run_id.clone());
                app.selected_node_idx = 0;
                app.run_stack.clear();
                app.tab = NavTab::Graph;
                app.nav_focused = false;
                let interactive_sid = app
                    .runs
                    .get(run_idx)
                    .and_then(|r| r["interactive_seat_id"].as_str())
                    .map(String::from);
                let has_coord = app
                    .runs
                    .get(run_idx)
                    .and_then(|r| r["tasks"].as_array())
                    .map(|tasks| {
                        tasks.iter().any(|t| {
                            t["kind"].as_str() == Some("coordinator")
                                || t["step_id"].as_str() == Some("coordinator")
                        })
                    })
                    .unwrap_or(false);
                if let Some(isid) = interactive_sid {
                    open_graph_node(client, runtime_dir, app, pty_conn, Some(isid), None).await;
                } else if has_coord {
                    let coord_sid = format!("{run_id}:coordinator");
                    open_graph_node(client, runtime_dir, app, pty_conn, Some(coord_sid), None)
                        .await;
                } else {
                    app.open_agent_seat_id = None;
                    app.graph_focus = GraphFocus::Sidebar;
                }
                return false;
            }
        }
        // Clicking anywhere else in the Orchestrator tab focuses the live Orchestrator PTY
        app.orch_sidebar_focused = false;
    }

    // 3. Graph tab clicks: Herdr-style Left Sidebar (Bundles, Tasks, [x] Cancel, [d] Delete),
    //    Graph Node boxes (-> Live Agent Pane!), or Agent Header buttons
    if app.tab == NavTab::Graph {
        // Sidebar footer action buttons: [x] Cancel / [d] Delete
        if let Some(r) = app.sidebar_cancel_hitbox
            && hit(r, col, row)
        {
            if let Some(rid) = app.selected_run_id.clone() {
                match ui_call(client, runtime_dir, "bundle.cancel", json!({ "run_id": rid })).await
                {
                    Ok(resp) => {
                        app.status_banner =
                            format!("Cancelled run(s): {}", resp["result"]["cancelled_runs"]);
                    }
                    Err(e) => app.status_banner = format!("Cancel failed: {e}"),
                }
            }
            return false;
        }
        if let Some(r) = app.sidebar_delete_hitbox
            && hit(r, col, row)
        {
            app.prompt_delete_selected_run();
            return false;
        }

        // Sidebar tree rows (Bundle Run headers & indented Tasks)
        for (idx, (rect, entry)) in app.sidebar_hitboxes.clone().into_iter().enumerate() {
            if hit(rect, col, row) {
                app.sidebar_selected_idx = idx;
                match entry {
                    SidebarEntry::Run {
                        run_idx, run_id, ..
                    } => {
                        let already_selected =
                            app.selected_run_id.as_deref() == Some(run_id.as_str());
                        let clicked_chevron = col <= rect.x.saturating_add(2);
                        if already_selected || clicked_chevron {
                            if !app.collapsed_runs.remove(&run_id) {
                                app.collapsed_runs.insert(run_id.clone());
                            }
                        }
                        app.selected_run_idx = run_idx;
                        app.selected_run_id = Some(run_id);
                        app.selected_node_idx = 0;
                        app.run_stack.clear();
                        app.open_agent_seat_id = None;
                        app.graph_focus = GraphFocus::Sidebar;
                    }
                    SidebarEntry::Task {
                        run_idx,
                        run_id,
                        seat_id,
                        child_run_id,
                        ..
                    } => {
                        app.selected_run_idx = run_idx;
                        app.selected_run_id = Some(run_id);
                        app.run_stack.clear();
                        if seat_id.is_some() || child_run_id.is_some() {
                            open_graph_node(client, runtime_dir, app, pty_conn, seat_id, child_run_id).await;
                        } else {
                            app.open_agent_seat_id = None;
                            app.graph_focus = GraphFocus::Canvas;
                        }
                    }
                }
                return false;
            }
        }

        if app.graph_focus == GraphFocus::LiveAgentPane {
            if let Some(r) = app.agent_back_hitbox
                && hit(r, col, row)
            {
                app.open_agent_seat_id = None;
                app.graph_focus = GraphFocus::Canvas;
                return false;
            }
            if let Some(r) = app.agent_toggle_hitbox
                && hit(r, col, row)
            {
                app.agent_pane_view = app.agent_pane_view.next();
                app.agent_scroll = 0;
                return false;
            }
            if let Some(r) = app.agent_takeover_hitbox
                && hit(r, col, row)
                && let Some(sid) = app.open_agent_seat_id.clone()
            {
                let (c, rr) = app.last_pty_inner_size;
                match ui_call(
                    client,
                    runtime_dir,
                    "seat.open_live_tui",
                    json!({ "seat_id": sid, "cols": c, "rows": rr }),
                )
                .await
                {
                    Ok(_) => {
                        if let Some(old) = pty_conn.take() {
                            old.abort.abort();
                        }
                        app.last_pty_connect_attempt = None;
                        app.agent_pane_view = AgentPaneView::LivePty;
                        app.status_banner = format!("Opened live interactive agent PTY on {sid}");
                    }
                    Err(e) => {
                        app.status_banner = format!("Takeover failed: {e}");
                    }
                }
                return false;
            }
            if let Some(r) = app.agent_swap_hitbox
                && hit(r, col, row)
                && let Some(sid) = app.open_agent_seat_id.clone()
            {
                app.modal = ModalMode::SwapHarness {
                    seat_id: sid,
                    harness_idx: 0,
                };
                return false;
            }
            if let Some(r) = app.agent_copy_hitbox
                && hit(r, col, row)
            {
                copy_active_view(app);
                return false;
            }
            if let Some(r) = app.agent_finish_hitbox
                && hit(r, col, row)
                && let Some(sid) = app.open_agent_seat_id.clone()
                && let Some((rid, step_id)) = active_interactive_step_for_seat(app, &sid)
            {
                match ui_call(
                    client,
                    runtime_dir,
                    "bundle.finish_step",
                    json!({ "run_id": rid, "step_id": step_id }),
                )
                .await
                {
                    Ok(_) => {
                        app.status_banner =
                            format!("Finished interactive step '{step_id}' — advancing bundle graph.");
                        refresh_state(client, app).await;
                    }
                    Err(e) => {
                        app.status_banner = format!("Finish step failed: {e}");
                    }
                }
                return false;
            }
        } else {
            // Click directly onto ANY step node box in the 2D Visual Graph!
            for (idx, hb) in app.graph_hitboxes.clone().into_iter().enumerate() {
                if hit(hb.rect, col, row) {
                    app.selected_node_idx = idx;
                    open_graph_node(client, runtime_dir, app, pty_conn, hb.seat_id, hb.child_run_id).await;
                    return false;
                }
            }
        }
    }

    // 3. Catalog Blueprint / Graph Preview / Spec YAML view toggle clicks
    if app.tab == NavTab::Catalog {
        if let Some(r) = app.catalog_blueprint_hitbox
            && hit(r, col, row)
        {
            app.catalog_view = CatalogView::Blueprint;
            return false;
        }
        if let Some(r) = app.catalog_graph_hitbox
            && hit(r, col, row)
        {
            app.catalog_view = CatalogView::GraphPreview;
            return false;
        }
        if let Some(r) = app.catalog_spec_hitbox
            && hit(r, col, row)
        {
            app.catalog_view = CatalogView::SpecYaml;
            return false;
        }
    }

    // 3b. Metrics tab clicks (group pills, sort pills, run/bundle rows, trace ledger rows -> Graph!)
    if app.tab == NavTab::Metrics {
        for &(rect, grp) in &app.metrics_group_hitboxes {
            if hit(rect, col, row) {
                app.metrics_group_by = grp;
                app.metrics_bundle_idx = 0;
                app.metrics_ledger_idx = 0;
                app.metrics_ledger_scroll = 0;
                return false;
            }
        }
        for &(rect, sort_mode) in &app.metrics_sort_hitboxes {
            if hit(rect, col, row) {
                app.metrics_sort = sort_mode;
                app.metrics_ledger_scroll = 0;
                app.metrics_ledger_idx = 0;
                return false;
            }
        }
        for &(rect, bidx) in &app.metrics_bundle_hitboxes {
            if hit(rect, col, row) {
                app.metrics_bundle_idx = bidx;
                app.metrics_focus_ledger = false;
                app.metrics_ledger_scroll = 0;
                app.metrics_ledger_idx = 0;
                return false;
            }
        }
        for (rect, lidx, run_id) in app.metrics_ledger_hitboxes.clone() {
            if hit(rect, col, row) {
                if app.metrics_focus_ledger && app.metrics_ledger_idx == lidx && !run_id.is_empty() {
                    app.selected_run_id = Some(run_id);
                    app.run_stack.clear();
                    app.open_agent_seat_id = None;
                    app.graph_focus = GraphFocus::Canvas;
                    app.tab = NavTab::Graph;
                } else {
                    app.metrics_focus_ledger = true;
                    app.metrics_ledger_idx = lidx;
                }
                return false;
            }
        }
        if let Some(r) = app.metrics_ledger_rect
            && hit(r, col, row)
        {
            app.metrics_focus_ledger = true;
            return false;
        }
    }

    // 3c. Memory tab scope & kind filter pills
    if app.tab == NavTab::Memory {
        for (rect, sc) in app.memory_scope_hitboxes.clone() {
            if hit(rect, col, row) {
                app.memory_scope_filter = sc;
                app.memory_idx = 0;
                return false;
            }
        }
        for (rect, kd) in app.memory_kind_hitboxes.clone() {
            if hit(rect, col, row) {
                app.memory_kind_filter = kd;
                app.memory_idx = 0;
                return false;
            }
        }
    }

    // 4. Settings sub-tab clicks (General / Endpoints / Harnesses / Schedules / Traces)
    if app.tab == NavTab::Settings {
        for &(rect, sec) in &app.settings_tab_hitboxes {
            if hit(rect, col, row) {
                app.settings_section = sec;
                return false;
            }
        }
    }

    // 5. Left-button down inside any Live PTY pane begins drag-to-select & auto-copy
    if let Some(r) = app.pty_inner_rect
        && hit(r, col, row)
    {
        let rel = (col - r.x, row - r.y);
        app.pty_select_anchor = Some(rel);
        app.pty_select_end = Some(rel);
        app.pty_selecting = true;
        app.nav_focused = false;
        if app.tab == NavTab::Orchestrator {
            app.orch_sidebar_focused = false;
        }
        return false;
    }

    false
}

fn hit(r: Rect, x: u16, y: u16) -> bool {
    x >= r.x && x < r.x.saturating_add(r.width) && y >= r.y && y < r.y.saturating_add(r.height)
}

async fn open_graph_node(
    client: &mut ControlClient,
    runtime_dir: &Path,
    app: &mut TuiApp,
    pty_conn: &mut Option<PtyConnectionHandle>,
    seat_id: Option<String>,
    child_run_id: Option<String>,
) {
    if let Some(child_run) = child_run_id
        && let Some(parent_run) = app.selected_run_id.clone()
    {
        app.run_stack.push(parent_run);
        app.selected_run_id = Some(child_run.clone());
        app.selected_node_idx = 0;
        app.open_agent_seat_id = None;
        app.graph_focus = GraphFocus::Canvas;
        app.status_banner =
            format!("Drilled into nested child run {child_run} (Backspace to return).");
        return;
    }
    if let Some(sid) = seat_id {
        let switched = app.open_agent_seat_id.as_deref() != Some(sid.as_str());
        app.open_agent_seat_id = Some(sid.clone());
        app.agent_pane_view = AgentPaneView::LivePty;
        app.agent_scroll = 0;
        app.graph_focus = GraphFocus::LiveAgentPane;
        if switched {
            if let Some(old) = pty_conn.take() {
                old.abort.abort();
            }
            app.pty_snapshot = None;
            app.pty_alive = false;
            app.last_pty_connect_attempt = None;
        }
        // Ensure the ACTUAL designated coding-harness TUI is live on this Seat (force=false keeps
        // any already-running live PTY intact, e.g. Bundle Coordinator or resumed agent session!).
        let (c, r) = app.last_pty_inner_size;
        match ui_call(
            client,
            runtime_dir,
            "seat.open_live_tui",
            json!({ "seat_id": sid, "cols": c.max(80), "rows": r.max(24), "force": false }),
        )
        .await
        {
            Ok(resp) if resp.get("result").is_some() => {
                app.status_banner = format!(
                    "Live Harness Pane: {sid}  │  [Shift+↑ / Esc] Back to Graph  │  [Ctrl+t] PTY/Transcript  │  [Ctrl+o] Restart Harness"
                );
            }
            Ok(resp) => {
                app.status_banner = format!(
                    "Inspecting {sid} (live harness error: {})  │  [Ctrl+t] Transcript",
                    resp["error"]
                );
            }
            Err(e) => {
                app.status_banner = format!(
                    "Inspecting {sid} (live harness attach pending: {e})  │  [Ctrl+t] Transcript"
                );
            }
        }
    }
}

/// Returns `true` on clean detach (`AT-02`).
async fn handle_key(
    key: KeyEvent,
    client: &mut ControlClient,
    runtime_dir: &Path,
    app: &mut TuiApp,
    pty_conn: &mut Option<PtyConnectionHandle>,
) -> bool {
    // Prefix Ctrl-b navigation & detach (tmux/herdr ergonomics, works even inside live PTY!)
    if app.ctrl_b_prefix {
        app.ctrl_b_prefix = false;
        match key.code {
            KeyCode::Char('d') => return true,
            KeyCode::Up => {
                app.nav_focused = true;
                return false;
            }
            KeyCode::Left => {
                app.tab = app.tab.prev();
                app.nav_focused = false;
                return false;
            }
            KeyCode::Right => {
                app.tab = app.tab.next();
                app.nav_focused = false;
                return false;
            }
            KeyCode::Char('1') => {
                app.tab = NavTab::Orchestrator;
                app.nav_focused = false;
                return false;
            }
            KeyCode::Char('2') => {
                app.tab = NavTab::Graph;
                app.nav_focused = false;
                return false;
            }
            KeyCode::Char('3') => {
                app.tab = NavTab::Catalog;
                app.nav_focused = false;
                return false;
            }
            KeyCode::Char('4') => {
                app.tab = NavTab::Metrics;
                app.nav_focused = false;
                return false;
            }
            KeyCode::Char('5') => {
                app.tab = NavTab::Memory;
                app.nav_focused = false;
                return false;
            }
            KeyCode::Char('6') => {
                app.tab = NavTab::Settings;
                app.nav_focused = false;
                return false;
            }
            KeyCode::Char('i') => {
                app.modal = ModalMode::Inbox { selected_idx: 0 };
                app.nav_focused = false;
                return false;
            }
            KeyCode::Char('s') => {
                app.orch_sidebar_open = !app.orch_sidebar_open;
                return false;
            }
            KeyCode::Char('y') => {
                copy_active_view(app);
                return false;
            }
            KeyCode::Char('m') => {
                app.mouse_capture_enabled = !app.mouse_capture_enabled;
                let mut out = io::stdout();
                if app.mouse_capture_enabled {
                    let _ = execute!(out, EnableMouseCapture);
                    app.status_banner =
                        "Mouse capture ON (click tabs/nodes + drag-select inside PTY to copy)".to_string();
                } else {
                    let _ = execute!(out, DisableMouseCapture);
                    app.status_banner =
                        "Mouse capture OFF — use native terminal drag & Cmd+C ([Ctrl-b m] to re-enable)"
                            .to_string();
                }
                return false;
            }
            KeyCode::Char('b') => {
                // Pass literal Ctrl-b through to live PTY on double Ctrl-b
                if app.is_live_pty_forwarding()
                    && let Some(conn) = pty_conn
                {
                    let _ = conn.input_tx.send(vec![0x02]);
                }
                return false;
            }
            _ => return false,
        }
    }
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('b') {
        app.ctrl_b_prefix = true;
        app.status_banner =
            "Prefix Ctrl-b: [↑] Nav  [1-6] Tab  [i] Inbox  [y] Copy  [m] Mouse  [s] Sidebar  [d] Detach"
                .to_string();
        return false;
    }

    // Global arrow-based Nav shortcuts:
    // - Shift+Up (Mac-safe!), Alt+Up, and Ctrl+Up reach Top Nav from ANYWHERE (even inside live PTY).
    //   (macOS intercepts Ctrl+Up/Left/Right for Mission Control & Spaces.)
    if key.code == KeyCode::Up
        && key
            .modifiers
            .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT | KeyModifiers::CONTROL)
    {
        app.nav_focused = true;
        return false;
    }
    // Keyboard scrollback inside any Live PTY pane (Shift+PageUp / Shift+PageDown / Shift+Home / Shift+End)
    if app.is_live_pty_forwarding()
        && key.modifiers.contains(KeyModifiers::SHIFT)
        && let Some(conn) = pty_conn.as_ref()
    {
        let page = (app.last_pty_inner_size.1 as i32 / 2).max(5);
        match key.code {
            KeyCode::PageUp => {
                let _ = conn.scroll_tx.send((-page, 1, 1));
                return false;
            }
            KeyCode::PageDown => {
                let _ = conn.scroll_tx.send((page, 1, 1));
                return false;
            }
            KeyCode::Home => {
                let _ = conn.scroll_tx.send((i32::MIN, 1, 1));
                return false;
            }
            KeyCode::End => {
                let _ = conn.scroll_tx.send((i32::MAX, 1, 1));
                return false;
            }
            _ => {}
        }
    }
    // - Ctrl+Left/Right (Linux/Windows) and Alt+Left/Right (outside live PTY; preserved for word-jump in PTY)
    let global_lr_mod = key.modifiers.contains(KeyModifiers::CONTROL)
        || (key.modifiers.contains(KeyModifiers::ALT) && !app.is_live_pty_forwarding());
    if global_lr_mod && app.modal == ModalMode::None {
        match key.code {
            KeyCode::Left => {
                app.tab = app.tab.prev();
                app.nav_focused = false;
                return false;
            }
            KeyCode::Right => {
                app.tab = app.tab.next();
                app.nav_focused = false;
                return false;
            }
            _ => {}
        }
    }

    if app.modal != ModalMode::None {
        return handle_modal_key(key, client, runtime_dir, app).await;
    }

    // Top Nav Bar keyboard focus (`Left`/`Right` arrows switch tabs, `Down`/`Enter` enters tab!)
    if app.nav_focused {
        match key.code {
            KeyCode::Left | KeyCode::Char('h') => {
                app.tab = app.tab.prev();
            }
            KeyCode::Right | KeyCode::Char('l') => {
                app.tab = app.tab.next();
            }
            KeyCode::Char('1') => app.tab = NavTab::Orchestrator,
            KeyCode::Char('2') => app.tab = NavTab::Graph,
            KeyCode::Char('3') => app.tab = NavTab::Catalog,
            KeyCode::Char('4') => app.tab = NavTab::Metrics,
            KeyCode::Char('5') => app.tab = NavTab::Memory,
            KeyCode::Char('6') => app.tab = NavTab::Settings,
            KeyCode::Char('i') => {
                app.modal = ModalMode::Inbox { selected_idx: 0 };
                app.nav_focused = false;
            }
            KeyCode::Down | KeyCode::Enter | KeyCode::Esc => {
                app.nav_focused = false;
                if app.tab == NavTab::Graph && app.open_agent_seat_id.is_none() {
                    app.graph_focus = if !app.runs.is_empty() {
                        GraphFocus::Sidebar
                    } else {
                        GraphFocus::Canvas
                    };
                }
            }
            KeyCode::Char('q') => return true,
            KeyCode::Char('?') => app.modal = ModalMode::Help,
            _ => {}
        }
        return false;
    }

    // Direct live PTY passthrough for Orchestrator tab & Live Agent Pane
    match app.tab {
        NavTab::Orchestrator => {
            handle_orchestrator_key(key, client, runtime_dir, app, pty_conn).await
        }
        NavTab::Graph => handle_graph_key(key, client, runtime_dir, app, pty_conn).await,
        NavTab::Catalog => handle_catalog_key(key, client, runtime_dir, app).await,
        NavTab::Metrics => handle_metrics_key(key, app),
        NavTab::Memory => handle_memory_key(key, client, runtime_dir, app).await,
        NavTab::Settings => handle_settings_key(key, client, runtime_dir, app, pty_conn).await,
    }
}

/// Returns `true` when pressing `Left` inside a live PTY (e.g. Codex v0.177) would NOT move
/// the cursor left within user-typed text — specifically at the start of the prompt (`cursor_x <= 2`,
/// where Codex intercepts `←` to open its internal Agent Command Center) or on an empty placeholder
/// prompt line. Intercepting `←` here gives seamless Lattice TUI navigation without breaking text editing!
fn pty_left_escapes_to_lattice(snap: Option<&ScreenSnapshot>) -> bool {
    let Some(s) = snap else {
        return true;
    };
    if s.cursor_x <= 2 {
        return true;
    }
    if let Some(row) = s.grid.get(s.cursor_y as usize) {
        let line: String = row.iter().map(|c| c.text.as_str()).collect();
        if line.contains("Ask Codex to do anything") {
            return true;
        }
        let left_text: String = row
            .iter()
            .take(s.cursor_x as usize)
            .map(|c| c.text.as_str())
            .collect();
        let after_sep = left_text.rsplit('│').next().unwrap_or(&left_text).trim();
        if after_sep.is_empty() || matches!(after_sep, "›" | ">" | "$" | "%" | "#") {
            return true;
        }
    }
    // When Codex is actively working (or its internal sidebar is open), the terminal cursor may sit
    // away from the prompt row; if the visible prompt at the bottom is empty, escape cleanly to Lattice!
    let tail_start = s.grid.len().saturating_sub(8);
    let mut found_empty_prompt = false;
    let mut found_non_empty_prompt = false;
    for row in s.grid.iter().skip(tail_start) {
        let line: String = row.iter().map(|c| c.text.as_str()).collect();
        let pane_part = line.rsplit('│').next().unwrap_or(&line).trim();
        if let Some(rest) = pane_part.strip_prefix('›') {
            let rest_t = rest.trim();
            if rest_t.is_empty() || rest_t == "Ask Codex to do anything" {
                found_empty_prompt = true;
            } else {
                found_non_empty_prompt = true;
            }
        }
    }
    found_empty_prompt && !found_non_empty_prompt
}

async fn handle_orchestrator_key(
    key: KeyEvent,
    client: &mut ControlClient,
    runtime_dir: &Path,
    app: &mut TuiApp,
    pty_conn: &mut Option<PtyConnectionHandle>,
) -> bool {
    // Keyboard navigation when Orchestrator's Left Bundles Sidebar has focus
    if app.orch_sidebar_focused {
        if !app.orch_sidebar_open || app.runs.is_empty() {
            app.orch_sidebar_focused = false;
        } else {
            if app.orch_sidebar_idx >= app.runs.len() {
                app.orch_sidebar_idx = app.runs.len().saturating_sub(1);
            }
            match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    if app.orch_sidebar_idx == 0 {
                        app.orch_sidebar_focused = false;
                        app.nav_focused = true;
                    } else {
                        app.orch_sidebar_idx -= 1;
                    }
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if app.orch_sidebar_idx + 1 < app.runs.len() {
                        app.orch_sidebar_idx += 1;
                    }
                }
                KeyCode::Left => {
                    app.orch_sidebar_focused = false;
                    app.nav_focused = true;
                }
                KeyCode::Right | KeyCode::Esc => {
                    app.orch_sidebar_focused = false;
                }
                KeyCode::Enter => {
                    let run_idx = app.orch_sidebar_idx;
                    if let Some(r) = app.runs.get(run_idx).cloned() {
                        let run_id = r["run_id"].as_str().unwrap_or("").to_string();
                        app.selected_run_idx = run_idx;
                        app.selected_run_id = Some(run_id.clone());
                        app.selected_node_idx = 0;
                        app.run_stack.clear();
                        app.orch_sidebar_focused = false;
                        app.tab = NavTab::Graph;
                        app.nav_focused = false;
                        let interactive_sid = r["interactive_seat_id"].as_str().map(String::from);
                        let has_coord = r["tasks"]
                            .as_array()
                            .map(|tasks| {
                                tasks.iter().any(|t| {
                                    t["kind"].as_str() == Some("coordinator")
                                        || t["step_id"].as_str() == Some("coordinator")
                                })
                            })
                            .unwrap_or(false);
                        if let Some(isid) = interactive_sid {
                            open_graph_node(
                                client,
                                runtime_dir,
                                app,
                                pty_conn,
                                Some(isid),
                                None,
                            )
                            .await;
                        } else if has_coord {
                            let coord_sid = format!("{run_id}:coordinator");
                            open_graph_node(
                                client,
                                runtime_dir,
                                app,
                                pty_conn,
                                Some(coord_sid),
                                None,
                            )
                            .await;
                        } else {
                            app.open_agent_seat_id = None;
                            app.graph_focus = GraphFocus::Sidebar;
                        }
                    }
                }
                KeyCode::Char('q') => return true,
                _ => {}
            }
            return false;
        }
    }

    if !app.pty_alive {
        match key.code {
            KeyCode::Up => app.nav_focused = true,
            KeyCode::Left => {
                if app.orch_sidebar_open && !app.runs.is_empty() {
                    app.orch_sidebar_focused = true;
                } else {
                    app.nav_focused = true;
                }
            }
            KeyCode::Enter => {
                let (c, r) = app.last_pty_inner_size;
                match ui_call(
                    client,
                    runtime_dir,
                    "orchestrator.restart_pty",
                    json!({ "cols": c, "rows": r }),
                )
                .await
                {
                    Ok(_) => {
                        if let Some(old) = pty_conn.take() {
                            old.abort.abort();
                        }
                        app.last_pty_connect_attempt = None;
                        app.status_banner = "Restarted live Orchestrator PTY.".to_string();
                    }
                    Err(e) => {
                        app.status_banner = format!("Restart PTY failed: {e}");
                    }
                }
            }
            KeyCode::Char('q') => return true,
            _ => {}
        }
        return false;
    }

    // Intercept `Left` at empty/start-of-prompt (or Shift+Left anytime) so it navigates Lattice
    // instead of triggering Codex v0.177's internal "← for agents" Agent Command Center!
    if key.code == KeyCode::Left
        && (key.modifiers.contains(KeyModifiers::SHIFT)
            || (key.modifiers.is_empty()
                && pty_left_escapes_to_lattice(app.pty_snapshot.as_ref())))
    {
        if app.orch_sidebar_open && !app.runs.is_empty() {
            app.orch_sidebar_focused = true;
            app.status_banner =
                "Bundles Sidebar focused: [↑/↓] Select  [Enter] Open Coordinator  [→/Esc] Back to PTY  [←/↑] Nav Bar"
                    .to_string();
        } else {
            app.nav_focused = true;
        }
        return false;
    }

    if let Some(conn) = pty_conn {
        let bytes = encode_key_to_pty(key);
        if !bytes.is_empty() {
            let _ = conn.input_tx.send(bytes);
        }
    }
    false
}

async fn handle_graph_key(
    key: KeyEvent,
    client: &mut ControlClient,
    runtime_dir: &Path,
    app: &mut TuiApp,
    pty_conn: &mut Option<PtyConnectionHandle>,
) -> bool {
    match app.graph_focus {
        GraphFocus::LiveAgentPane => {
            // Controls available inside Live Agent Pane
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                match key.code {
                    KeyCode::Char('t') => {
                        app.agent_pane_view = app.agent_pane_view.next();
                        app.agent_scroll = 0;
                        return false;
                    }
                    KeyCode::Char('o') => {
                        if let Some(sid) = app.open_agent_seat_id.clone() {
                            let (c, r) = app.last_pty_inner_size;
                            match ui_call(
                                client,
                                runtime_dir,
                                "seat.open_live_tui",
                                json!({ "seat_id": sid, "cols": c, "rows": r }),
                            )
                            .await
                            {
                                Ok(_) => {
                                    if let Some(old) = pty_conn.take() {
                                        old.abort.abort();
                                    }
                                    app.last_pty_connect_attempt = None;
                                    app.agent_pane_view = AgentPaneView::LivePty;
                                    app.status_banner =
                                        format!("Opened live interactive agent PTY on {sid}");
                                }
                                Err(e) => {
                                    app.status_banner = format!("Takeover failed: {e}");
                                }
                            }
                        }
                        return false;
                    }
                    KeyCode::Char('s') => {
                        if let Some(sid) = app.open_agent_seat_id.clone() {
                            app.modal = ModalMode::SwapHarness {
                                seat_id: sid,
                                harness_idx: 0,
                            };
                        }
                        return false;
                    }
                    KeyCode::Char('f') => {
                        if let Some(sid) = app.open_agent_seat_id.clone()
                            && let Some((rid, step_id)) = active_interactive_step_for_seat(app, &sid)
                        {
                            match ui_call(
                                client,
                                runtime_dir,
                                "bundle.finish_step",
                                json!({ "run_id": rid, "step_id": step_id }),
                            )
                            .await
                            {
                                Ok(_) => {
                                    app.status_banner = format!(
                                        "Finished interactive step '{step_id}' — advancing bundle graph."
                                    );
                                    refresh_state(client, app).await;
                                }
                                Err(e) => {
                                    app.status_banner = format!("Finish step failed: {e}");
                                }
                            }
                            return false;
                        }
                    }
                    _ => {}
                }
            }

            if app.agent_pane_view == AgentPaneView::LivePty && app.pty_alive {
                if key.code == KeyCode::Esc {
                    app.open_agent_seat_id = None;
                    app.graph_focus = GraphFocus::Canvas;
                    return false;
                }
                // Intercept `Left` at empty/start-of-prompt (or Shift+Left anytime) so it returns
                // to the Graph Left Sidebar instead of opening Codex's internal Agent Command Center!
                if key.code == KeyCode::Left
                    && (key.modifiers.contains(KeyModifiers::SHIFT)
                        || (key.modifiers.is_empty()
                            && pty_left_escapes_to_lattice(app.pty_snapshot.as_ref())))
                {
                    app.open_agent_seat_id = None;
                    app.graph_focus = GraphFocus::Sidebar;
                    app.status_banner =
                        "Graph Sidebar focused: [↑/↓] Agents & Bundles  [Enter] Open/Fold  [→] Graph  [↑ at top] Nav Bar"
                            .to_string();
                    return false;
                }
                if let Some(conn) = pty_conn {
                    let bytes = encode_key_to_pty(key);
                    if !bytes.is_empty() {
                        let _ = conn.input_tx.send(bytes);
                    }
                }
                return false;
            }

            match key.code {
                KeyCode::Esc | KeyCode::Backspace => {
                    app.open_agent_seat_id = None;
                    app.graph_focus = GraphFocus::Canvas;
                }
                KeyCode::Char('t') => {
                    app.agent_pane_view = app.agent_pane_view.next();
                    app.agent_scroll = 0;
                }
                KeyCode::Char('o') => {
                    if let Some(sid) = app.open_agent_seat_id.clone() {
                        let (c, r) = app.last_pty_inner_size;
                        match ui_call(
                            client,
                            runtime_dir,
                            "seat.open_live_tui",
                            json!({ "seat_id": sid, "cols": c, "rows": r }),
                        )
                        .await
                        {
                            Ok(_) => {
                                if let Some(old) = pty_conn.take() {
                                    old.abort.abort();
                                }
                                app.last_pty_connect_attempt = None;
                                app.agent_pane_view = AgentPaneView::LivePty;
                                app.status_banner =
                                    format!("Opened live interactive agent PTY on {sid}");
                            }
                            Err(e) => {
                                app.status_banner = format!("Takeover failed: {e}");
                            }
                        }
                    }
                }
                KeyCode::Char('s') => {
                    if let Some(sid) = app.open_agent_seat_id.clone() {
                        app.modal = ModalMode::SwapHarness {
                            seat_id: sid,
                            harness_idx: 0,
                        };
                    }
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    app.agent_scroll = app.agent_scroll.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    app.agent_scroll = app.agent_scroll.saturating_add(1);
                }
                _ => {}
            }
            false
        }
        GraphFocus::Sidebar => {
            let entries = app.build_sidebar_entries();
            if !entries.is_empty() && app.sidebar_selected_idx >= entries.len() {
                app.sidebar_selected_idx = entries.len() - 1;
            }
            let sync_selected_run = |app: &mut TuiApp, entries: &[SidebarEntry]| {
                if let Some(entry) = entries.get(app.sidebar_selected_idx) {
                    let (ridx, rid) = match entry {
                        SidebarEntry::Run {
                            run_idx, run_id, ..
                        } => (*run_idx, run_id.clone()),
                        SidebarEntry::Task {
                            run_idx, run_id, ..
                        } => (*run_idx, run_id.clone()),
                    };
                    if app.selected_run_id.as_deref() != Some(rid.as_str()) {
                        app.selected_run_idx = ridx;
                        app.selected_run_id = Some(rid);
                        app.selected_node_idx = 0;
                        app.run_stack.clear();
                    }
                }
            };

            match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    if app.sidebar_selected_idx == 0 {
                        app.nav_focused = true;
                    } else {
                        app.sidebar_selected_idx -= 1;
                        sync_selected_run(app, &entries);
                    }
                    false
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if app.sidebar_selected_idx + 1 < entries.len() {
                        app.sidebar_selected_idx += 1;
                        sync_selected_run(app, &entries);
                    }
                    false
                }
                KeyCode::Right | KeyCode::Char('l') => {
                    app.graph_focus = GraphFocus::Canvas;
                    false
                }
                KeyCode::Char(' ') => {
                    if let Some(SidebarEntry::Run { run_id, .. }) =
                        entries.get(app.sidebar_selected_idx)
                    {
                        if !app.collapsed_runs.remove(run_id) {
                            app.collapsed_runs.insert(run_id.clone());
                        }
                    }
                    false
                }
                KeyCode::Enter => {
                    if let Some(entry) = entries.get(app.sidebar_selected_idx).cloned() {
                        match entry {
                            SidebarEntry::Run {
                                run_idx, run_id, ..
                            } => {
                                if !app.collapsed_runs.remove(&run_id) {
                                    app.collapsed_runs.insert(run_id.clone());
                                }
                                app.selected_run_idx = run_idx;
                                app.selected_run_id = Some(run_id);
                                app.selected_node_idx = 0;
                                app.run_stack.clear();
                                app.open_agent_seat_id = None;
                                app.graph_focus = GraphFocus::Sidebar;
                            }
                            SidebarEntry::Task {
                                run_idx,
                                run_id,
                                seat_id,
                                child_run_id,
                                ..
                            } => {
                                app.selected_run_idx = run_idx;
                                app.selected_run_id = Some(run_id);
                                app.run_stack.clear();
                                if seat_id.is_some() || child_run_id.is_some() {
                                    open_graph_node(client, runtime_dir, app, pty_conn, seat_id, child_run_id).await;
                                } else {
                                    app.graph_focus = GraphFocus::Canvas;
                                }
                            }
                        }
                    }
                    false
                }
                KeyCode::Char('x') => {
                    sync_selected_run(app, &entries);
                    if let Some(rid) = app.selected_run_id.clone() {
                        match ui_call(client, runtime_dir, "bundle.cancel", json!({ "run_id": rid }))
                            .await
                        {
                            Ok(resp) => {
                                app.status_banner = format!(
                                    "Cancelled run(s): {}",
                                    resp["result"]["cancelled_runs"]
                                );
                            }
                            Err(e) => app.status_banner = format!("Cancel failed: {e}"),
                        }
                    }
                    false
                }
                KeyCode::Char('d') | KeyCode::Delete => {
                    sync_selected_run(app, &entries);
                    app.prompt_delete_selected_run();
                    false
                }
                KeyCode::Char('n') | KeyCode::Char('+') => {
                    app.tab = NavTab::Catalog;
                    false
                }
                KeyCode::Char('/') => {
                    app.modal = ModalMode::Search {
                        query: String::new(),
                        results: Vec::new(),
                    };
                    false
                }
                KeyCode::Char('?') => {
                    app.modal = ModalMode::Help;
                    false
                }
                KeyCode::Char('q') => true,
                _ => false,
            }
        }
        GraphFocus::Canvas => match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                if app.selected_node_idx == 0 {
                    app.nav_focused = true;
                } else {
                    app.selected_node_idx -= 1;
                }
                false
            }
            KeyCode::Down | KeyCode::Char('j') => {
                let len = app.graph_hitboxes.len();
                if app.selected_node_idx + 1 < len {
                    app.selected_node_idx += 1;
                }
                false
            }
            KeyCode::Left | KeyCode::Char('h') => {
                if app.selected_node_idx == 0 {
                    app.graph_focus = GraphFocus::Sidebar;
                } else {
                    app.selected_node_idx -= 1;
                }
                false
            }
            KeyCode::Right | KeyCode::Char('l') => {
                let len = app.graph_hitboxes.len();
                if app.selected_node_idx + 1 < len {
                    app.selected_node_idx += 1;
                }
                false
            }
            KeyCode::Enter => {
                if let Some(hb) = app.graph_hitboxes.get(app.selected_node_idx).cloned() {
                    open_graph_node(client, runtime_dir, app, pty_conn, hb.seat_id, hb.child_run_id).await;
                }
                false
            }
            KeyCode::Backspace => {
                if let Some(parent) = app.run_stack.pop() {
                    app.selected_run_id = Some(parent.clone());
                    app.selected_node_idx = 0;
                    app.status_banner = format!("Returned to parent run {parent}.");
                } else {
                    app.graph_focus = GraphFocus::Sidebar;
                }
                false
            }
            KeyCode::Char('x') => {
                if let Some(rid) = app.selected_run_id.clone() {
                    match ui_call(client, runtime_dir, "bundle.cancel", json!({ "run_id": rid }))
                        .await
                    {
                        Ok(resp) => {
                            app.status_banner =
                                format!("Cancelled run(s): {}", resp["result"]["cancelled_runs"]);
                        }
                        Err(e) => app.status_banner = format!("Cancel failed: {e}"),
                    }
                }
                false
            }
            KeyCode::Char('d') | KeyCode::Delete => {
                app.prompt_delete_selected_run();
                false
            }
            KeyCode::Char('/') => {
                app.modal = ModalMode::Search {
                    query: String::new(),
                    results: Vec::new(),
                };
                false
            }
            KeyCode::Char('?') => {
                app.modal = ModalMode::Help;
                false
            }
            KeyCode::Char('q') => true,
            _ => false,
        },
    }
}

async fn handle_catalog_key(
    key: KeyEvent,
    client: &mut ControlClient,
    runtime_dir: &Path,
    app: &mut TuiApp,
) -> bool {
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => {
            if app.selected_bundle_idx == 0 {
                app.nav_focused = true;
            } else {
                app.selected_bundle_idx -= 1;
                app.catalog_spec_scroll = 0;
            }
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if app.selected_bundle_idx + 1 < app.bundles.len() {
                app.selected_bundle_idx += 1;
                app.catalog_spec_scroll = 0;
            }
        }
        KeyCode::Char('g') => {
            app.catalog_view = if app.catalog_view == CatalogView::GraphPreview {
                CatalogView::Blueprint
            } else {
                CatalogView::GraphPreview
            };
        }
        KeyCode::Char('v') => {
            app.catalog_view = if app.catalog_view == CatalogView::SpecYaml {
                CatalogView::Blueprint
            } else {
                CatalogView::SpecYaml
            };
            app.catalog_spec_scroll = 0;
        }
        KeyCode::Tab => {
            app.catalog_view = match app.catalog_view {
                CatalogView::Blueprint => CatalogView::GraphPreview,
                CatalogView::GraphPreview => CatalogView::SpecYaml,
                CatalogView::SpecYaml => CatalogView::Blueprint,
            };
            app.catalog_spec_scroll = 0;
        }
        KeyCode::PageDown | KeyCode::Char(']') | KeyCode::Char('J') => {
            if app.catalog_view == CatalogView::SpecYaml {
                app.catalog_spec_scroll = app.catalog_spec_scroll.saturating_add(10);
            }
        }
        KeyCode::PageUp | KeyCode::Char('[') | KeyCode::Char('K') => {
            if app.catalog_view == CatalogView::SpecYaml {
                app.catalog_spec_scroll = app.catalog_spec_scroll.saturating_sub(10);
            }
        }
        KeyCode::Char('r') => {
            if let Some(b) = app.bundles.get(app.selected_bundle_idx) {
                app.modal = ModalMode::RenameBundle {
                    bundle_id: b["bundle_id"].as_str().unwrap_or("").to_string(),
                    version: b["version"].as_str().map(String::from),
                    new_name: b["name"].as_str().unwrap_or("").to_string(),
                };
            }
        }
        KeyCode::Char('s') => {
            if let Some(b) = app.bundles.get(app.selected_bundle_idx) {
                let bid = b["bundle_id"].as_str().unwrap_or("").to_string();
                let currently_default = b["is_default"].as_bool().unwrap_or(false)
                    || app.settings["default_bundle"].as_str() == Some(bid.as_str());
                let target = if currently_default {
                    Value::Null
                } else {
                    json!(bid)
                };
                match ui_call(
                    client,
                    runtime_dir,
                    "registry.set_default",
                    json!({ "bundle_id": target }),
                )
                .await
                {
                    Ok(resp) if resp.get("result").is_some() => {
                        app.settings["default_bundle"] = resp["result"]["default_bundle"].clone();
                        for entry in &mut app.bundles {
                            let is_def = entry["bundle_id"].as_str()
                                == app.settings["default_bundle"].as_str();
                            entry["is_default"] = json!(is_def);
                        }
                        if currently_default {
                            app.status_banner = "Cleared default bundle.".to_string();
                        } else {
                            app.status_banner = format!("Default bundle set to '{bid}'.");
                        }
                    }
                    Ok(resp) => {
                        app.status_banner = format!("Set default failed: {}", resp["error"]);
                    }
                    Err(e) => app.status_banner = format!("IPC error: {e}"),
                }
            }
        }
        KeyCode::Char('d') | KeyCode::Delete => {
            if let Some(b) = app.bundles.get(app.selected_bundle_idx) {
                app.modal = ModalMode::ConfirmDeleteBundle {
                    bundle_id: b["bundle_id"].as_str().unwrap_or("").to_string(),
                    version: b["version"].as_str().map(String::from),
                    name: b["name"].as_str().unwrap_or("").to_string(),
                };
            }
        }
        KeyCode::Char('L') => {
            match ui_call(client, runtime_dir, "registry.register_examples", json!({})).await {
                Ok(resp) => {
                    app.status_banner = format!("Starter bundles synced: {}", resp["result"]);
                }
                Err(e) => app.status_banner = format!("Sync failed: {e}"),
            }
        }
        KeyCode::Enter => {
            if let Some(b) = app.bundles.get(app.selected_bundle_idx) {
                let def_worker = app.settings["worker_harness_override"]
                    .as_str()
                    .unwrap_or("default");
                let choices = app.worker_harness_choices();
                let h_idx = choices
                    .iter()
                    .position(|h| h == def_worker)
                    .unwrap_or(0);
                app.modal = ModalMode::LaunchBundle {
                    bundle_id: b["bundle_id"].as_str().unwrap_or("").to_string(),
                    version: b["version"].as_str().map(String::from),
                    harness_idx: h_idx,
                    input_field: 0,
                    prompt_text: String::new(),
                    repo_path: app.default_repo.clone(),
                };
            }
        }
        KeyCode::Char('?') => app.modal = ModalMode::Help,
        KeyCode::Char('q') => return true,
        _ => {}
    }
    false
}

fn handle_metrics_key(key: KeyEvent, app: &mut TuiApp) -> bool {
    let data = compute_metrics_dashboard(app);
    let max_left_idx = match app.metrics_group_by {
        MetricsGroupBy::ByRun => data.runs.len(),
        MetricsGroupBy::ByBundle => data.bundles.len(),
    };
    let max_ledger_idx = data.ledger.len().saturating_sub(1);

    match key.code {
        KeyCode::Tab | KeyCode::BackTab => {
            app.metrics_focus_ledger = !app.metrics_focus_ledger;
        }
        KeyCode::Right | KeyCode::Char('l') => {
            app.metrics_focus_ledger = true;
        }
        KeyCode::Left | KeyCode::Char('h') => {
            app.metrics_focus_ledger = false;
        }
        KeyCode::Up | KeyCode::Char('k') => {
            if app.metrics_focus_ledger {
                if app.metrics_ledger_idx == 0 {
                    app.nav_focused = true;
                } else {
                    app.metrics_ledger_idx -= 1;
                    if app.metrics_ledger_idx < app.metrics_ledger_scroll {
                        app.metrics_ledger_scroll = app.metrics_ledger_idx;
                    }
                }
            } else if app.metrics_bundle_idx == 0 {
                app.nav_focused = true;
            } else {
                app.metrics_bundle_idx -= 1;
                app.metrics_ledger_idx = 0;
                app.metrics_ledger_scroll = 0;
            }
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if app.metrics_focus_ledger {
                if !data.ledger.is_empty() && app.metrics_ledger_idx < max_ledger_idx {
                    app.metrics_ledger_idx += 1;
                }
            } else if app.metrics_bundle_idx < max_left_idx {
                app.metrics_bundle_idx += 1;
                app.metrics_ledger_idx = 0;
                app.metrics_ledger_scroll = 0;
            }
        }
        KeyCode::PageUp => {
            app.metrics_ledger_idx = app.metrics_ledger_idx.saturating_sub(10);
            app.metrics_ledger_scroll = app.metrics_ledger_scroll.saturating_sub(10);
        }
        KeyCode::PageDown => {
            app.metrics_ledger_idx = (app.metrics_ledger_idx + 10).min(max_ledger_idx);
            app.metrics_ledger_scroll = app.metrics_ledger_scroll.saturating_add(10);
        }
        KeyCode::Char('g') => {
            app.metrics_group_by = app.metrics_group_by.toggle();
            app.metrics_bundle_idx = 0;
            app.metrics_ledger_idx = 0;
            app.metrics_ledger_scroll = 0;
            app.status_banner = format!("Metrics view: By {}", app.metrics_group_by.label());
        }
        KeyCode::Char('s') => {
            app.metrics_sort = app.metrics_sort.next();
            app.metrics_ledger_idx = 0;
            app.metrics_ledger_scroll = 0;
            app.status_banner = format!("Metrics sorted by {}", app.metrics_sort.label());
        }
        KeyCode::Char('y') => {
            copy_active_view(app);
        }
        KeyCode::Enter => {
            if app.metrics_focus_ledger {
                if let Some(row) = data.ledger.get(app.metrics_ledger_idx)
                    && !row.run_id.is_empty()
                {
                    app.selected_run_id = Some(row.run_id.clone());
                    app.run_stack.clear();
                    app.open_agent_seat_id = None;
                    app.graph_focus = GraphFocus::Canvas;
                    app.tab = NavTab::Graph;
                }
            } else if app.metrics_group_by == MetricsGroupBy::ByRun && app.metrics_bundle_idx > 0 {
                if let Some(r) = data.runs.get(app.metrics_bundle_idx - 1) {
                    app.selected_run_id = Some(r.run_id.clone());
                    app.run_stack.clear();
                    app.open_agent_seat_id = None;
                    app.graph_focus = GraphFocus::Canvas;
                    app.tab = NavTab::Graph;
                }
            } else {
                app.metrics_focus_ledger = true;
            }
        }
        KeyCode::Char('?') => app.modal = ModalMode::Help,
        KeyCode::Char('q') => return true,
        _ => {}
    }
    false
}

const MEMORY_SCOPE_CHOICES: &[&str] = &["global", "bundle", "repo"];
const MEMORY_CATEGORY_CHOICES: &[&str] = &["episodic", "semantic", "procedural"];

fn active_interactive_step_for_seat(app: &TuiApp, seat_id: &str) -> Option<(String, String)> {
    for r in &app.runs {
        if r["interactive"].as_bool() == Some(true)
            && r["interactive_seat_id"].as_str() == Some(seat_id)
            && let (Some(rid), Some(sid)) = (
                r["run_id"].as_str(),
                r["interactive_step_id"].as_str(),
            )
        {
            return Some((rid.to_string(), sid.to_string()));
        }
    }
    None
}

fn filtered_memories(app: &TuiApp) -> Vec<&Value> {
    let q = app.memory_search.trim().to_ascii_lowercase();
    app.memories
        .iter()
        .filter(|m| {
            if let Some(ref sc) = app.memory_scope_filter
                && m["scope"].as_str() != Some(sc.as_str())
            {
                return false;
            }
            if let Some(ref kd) = app.memory_kind_filter
                && m["category"].as_str() != Some(kd.as_str())
            {
                return false;
            }
            if !q.is_empty() {
                let hay = format!(
                    "{} {} {} {}",
                    m["title"].as_str().unwrap_or(""),
                    m["content"].as_str().unwrap_or(""),
                    m["scope_key"].as_str().unwrap_or(""),
                    m["category"].as_str().unwrap_or("")
                )
                .to_ascii_lowercase();
                return hay.contains(&q);
            }
            true
        })
        .collect()
}

async fn handle_memory_key(
    key: KeyEvent,
    client: &mut ControlClient,
    runtime_dir: &Path,
    app: &mut TuiApp,
) -> bool {
    if app.memory_searching {
        match key.code {
            KeyCode::Esc => {
                app.memory_searching = false;
                app.memory_search.clear();
                app.memory_idx = 0;
            }
            KeyCode::Enter => {
                app.memory_searching = false;
                let q = app.memory_search.trim().to_string();
                if !q.is_empty()
                    && let Ok(resp) = ui_call(
                        client,
                        runtime_dir,
                        "memory.search",
                        json!({
                            "query": q,
                            "scope": app.memory_scope_filter,
                            "kind": app.memory_kind_filter,
                            "limit": 100
                        }),
                    )
                    .await
                    && let Some(arr) = resp["result"]["memories"].as_array()
                {
                    app.memories = arr.clone();
                    app.memory_idx = 0;
                }
            }
            KeyCode::Backspace => {
                app.memory_search.pop();
                app.memory_idx = 0;
            }
            KeyCode::Char(c) => {
                app.memory_search.push(c);
                app.memory_idx = 0;
            }
            _ => {}
        }
        return false;
    }

    let list_len = filtered_memories(app).len();
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => {
            if app.memory_idx == 0 {
                app.nav_focused = true;
            } else {
                app.memory_idx -= 1;
            }
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if app.memory_idx + 1 < list_len {
                app.memory_idx += 1;
            }
        }
        KeyCode::Left | KeyCode::Right => {
            let scopes: [Option<&str>; 4] = [None, Some("global"), Some("bundle"), Some("repo")];
            let cur = app.memory_scope_filter.as_deref();
            let pos = scopes.iter().position(|s| *s == cur).unwrap_or(0) as i32;
            let delta = if key.code == KeyCode::Left { -1 } else { 1 };
            let next = (pos + delta).rem_euclid(scopes.len() as i32) as usize;
            app.memory_scope_filter = scopes[next].map(String::from);
            app.memory_idx = 0;
        }
        KeyCode::Char('m') => {
            let kinds: [Option<&str>; 4] = [
                None,
                Some("episodic"),
                Some("semantic"),
                Some("procedural"),
            ];
            let cur = app.memory_kind_filter.as_deref();
            let pos = kinds.iter().position(|k| *k == cur).unwrap_or(0);
            let next = (pos + 1) % kinds.len();
            app.memory_kind_filter = kinds[next].map(String::from);
            app.memory_idx = 0;
        }
        KeyCode::Char('/') => {
            app.memory_searching = true;
            app.status_banner = "Search memories (Enter to run hybrid FTS5 search, Esc to clear)".to_string();
        }
        KeyCode::Char('e') => {
            let next = !app.settings["semantic_memory_enabled"]
                .as_bool()
                .unwrap_or(false);
            app.settings["semantic_memory_enabled"] = json!(next);
            match ui_call(
                client,
                runtime_dir,
                "settings.update",
                json!({ "semantic_memory_enabled": next }),
            )
            .await
            {
                Ok(_) => {
                    app.status_banner = format!(
                        "Semantic Memory {}.",
                        if next { "ENABLED (auto-recall & notable-event capture active)" } else { "DISABLED (AT-08 clean opt-out)" }
                    );
                }
                Err(e) => app.status_banner = format!("Toggle memory failed: {e}"),
            }
        }
        KeyCode::Char('a') | KeyCode::Char('n') | KeyCode::Char('+') => {
            app.modal = ModalMode::AddMemory {
                field: 0,
                scope_idx: 0,
                category_idx: 0,
                scope_key: String::new(),
                title: String::new(),
                content: String::new(),
            };
        }
        KeyCode::Char('p') => {
            let sel = filtered_memories(app).get(app.memory_idx).cloned().cloned();
            if let Some(m) = sel
                && let Some(mid) = m["memory_id"].as_str()
            {
                let next_pin = !m["pinned"].as_bool().unwrap_or(false);
                match ui_call(
                    client,
                    runtime_dir,
                    "memory.pin",
                    json!({ "memory_id": mid, "pinned": next_pin }),
                )
                .await
                {
                    Ok(_) => {
                        if let Ok(r) = ui_call(client, runtime_dir, "memory.list", json!({ "limit": 200 })).await
                            && let Some(arr) = r["result"]["memories"].as_array()
                        {
                            app.memories = arr.clone();
                        }
                        app.status_banner = if next_pin {
                            "Pinned memory (exempt from retention pruning).".to_string()
                        } else {
                            "Unpinned memory.".to_string()
                        };
                    }
                    Err(e) => app.status_banner = format!("Pin failed: {e}"),
                }
            }
        }
        KeyCode::Char('d') | KeyCode::Delete => {
            let sel = filtered_memories(app).get(app.memory_idx).cloned().cloned();
            if let Some(m) = sel
                && let Some(mid) = m["memory_id"].as_str()
            {
                match ui_call(client, runtime_dir, "memory.delete", json!({ "memory_id": mid })).await {
                    Ok(_) => {
                        app.memories.retain(|x| x["memory_id"].as_str() != Some(mid));
                        app.memory_idx = app.memory_idx.saturating_sub(1);
                        app.status_banner = format!("Deleted memory {mid}.");
                    }
                    Err(e) => app.status_banner = format!("Delete memory failed: {e}"),
                }
            }
        }
        KeyCode::Char('x') => {
            match ui_call(client, runtime_dir, "memory.prune", json!({})).await {
                Ok(resp) => {
                    let pruned = resp["result"]["pruned"].as_u64().unwrap_or(0);
                    if let Ok(r) = ui_call(client, runtime_dir, "memory.list", json!({ "limit": 200 })).await
                        && let Some(arr) = r["result"]["memories"].as_array()
                    {
                        app.memories = arr.clone();
                    }
                    app.status_banner = format!("Pruned {pruned} expired unpinned memory(s).");
                }
                Err(e) => app.status_banner = format!("Prune failed: {e}"),
            }
        }
        KeyCode::Char('y') => copy_active_view(app),
        KeyCode::Char('?') => app.modal = ModalMode::Help,
        KeyCode::Char('q') => return true,
        _ => {}
    }
    false
}

async fn handle_settings_key(
    key: KeyEvent,
    client: &mut ControlClient,
    runtime_dir: &Path,
    app: &mut TuiApp,
    pty_conn: &mut Option<PtyConnectionHandle>,
) -> bool {
    // Tab / Shift+Tab switches between General | Endpoints | Harnesses sub-tabs!
    if key.code == KeyCode::Tab {
        app.settings_section = app.settings_section.next();
        return false;
    }
    if key.code == KeyCode::BackTab {
        app.settings_section = app.settings_section.prev();
        return false;
    }

    match app.settings_section {
        SettingsSection::Endpoints => {
            let eps = app.settings["endpoints"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    if app.endpoint_idx == 0 {
                        app.nav_focused = true;
                    } else {
                        app.endpoint_idx -= 1;
                    }
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if app.endpoint_idx + 1 < eps.len() {
                        app.endpoint_idx += 1;
                    }
                }
                KeyCode::Char('a') | KeyCode::Char('n') | KeyCode::Char('+') => {
                    app.modal = ModalMode::AddEndpoint {
                        field: 0,
                        id: String::new(),
                        base_url: "https://".to_string(),
                        wire_api_idx: 0,
                        api_key_env: String::new(),
                        provider_name: String::new(),
                    };
                }
                KeyCode::Char('d') | KeyCode::Delete => {
                    if let Some(ep) = eps.get(app.endpoint_idx)
                        && let Some(eid) = ep["id"].as_str()
                    {
                        match ui_call(
                            client,
                            runtime_dir,
                            "endpoint.delete",
                            json!({ "id": eid }),
                        )
                        .await
                        {
                            Ok(resp) if resp.get("result").is_some() => {
                                if let Ok(s) =
                                    ui_call(client, runtime_dir, "settings.get", json!({})).await
                                    && let Some(r) = s.get("result")
                                {
                                    app.apply_settings_value(r);
                                }
                                app.endpoint_idx = app.endpoint_idx.saturating_sub(1);
                                app.status_banner = format!("Deleted endpoint '{eid}'.");
                            }
                            Ok(resp) => {
                                app.status_banner = format!("Delete failed: {}", resp["error"]);
                            }
                            Err(e) => app.status_banner = format!("IPC error: {e}"),
                        }
                    }
                }
                KeyCode::Char('?') => app.modal = ModalMode::Help,
                KeyCode::Char('q') => return true,
                _ => {}
            }
            return false;
        }
        SettingsSection::Harnesses => {
            let profiles = app.settings["harness_profiles"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    if app.harness_profile_idx == 0 {
                        app.nav_focused = true;
                    } else {
                        app.harness_profile_idx -= 1;
                    }
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if app.harness_profile_idx + 1 < profiles.len() {
                        app.harness_profile_idx += 1;
                    }
                }
                KeyCode::Char('a') | KeyCode::Char('n') | KeyCode::Char('+') => {
                    app.modal = ModalMode::AddHarnessProfile {
                        field: 0,
                        name: String::new(),
                        provider_idx: 0,
                        auth_mode_idx: 0,
                        endpoint_idx: 0,
                        model: String::new(),
                        native_profile: String::new(),
                    };
                }
                KeyCode::Char('d') | KeyCode::Delete => {
                    if let Some(p) = profiles.get(app.harness_profile_idx)
                        && let Some(pname) = p["name"].as_str()
                    {
                        match ui_call(
                            client,
                            runtime_dir,
                            "harness.delete",
                            json!({ "name": pname }),
                        )
                        .await
                        {
                            Ok(resp) if resp.get("result").is_some() => {
                                if let Ok(s) =
                                    ui_call(client, runtime_dir, "settings.get", json!({})).await
                                    && let Some(r) = s.get("result")
                                {
                                    app.apply_settings_value(r);
                                }
                                app.harness_profile_idx = app.harness_profile_idx.saturating_sub(1);
                                app.status_banner = format!("Deleted harness profile '{pname}'.");
                            }
                            Ok(resp) => {
                                app.status_banner = format!("Delete failed: {}", resp["error"]);
                            }
                            Err(e) => app.status_banner = format!("IPC error: {e}"),
                        }
                    }
                }
                KeyCode::Char('?') => app.modal = ModalMode::Help,
                KeyCode::Char('q') => return true,
                _ => {}
            }
            return false;
        }
        SettingsSection::Schedules => {
            match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    if app.schedule_idx == 0 {
                        app.nav_focused = true;
                    } else {
                        app.schedule_idx -= 1;
                    }
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if app.schedule_idx + 1 < app.schedules.len() {
                        app.schedule_idx += 1;
                    }
                }
                KeyCode::Char('c') => {
                    let next = !app.settings["cron_scheduler_enabled"]
                        .as_bool()
                        .unwrap_or(false);
                    app.settings["cron_scheduler_enabled"] = json!(next);
                    match ui_call(
                        client,
                        runtime_dir,
                        "settings.update",
                        json!({ "cron_scheduler_enabled": next }),
                    )
                    .await
                    {
                        Ok(_) => {
                            app.status_banner = format!(
                                "Optional Cron Scheduler {}.",
                                if next { "ENABLED" } else { "DISABLED (manual Run Now still available)" }
                            );
                        }
                        Err(e) => app.status_banner = format!("Toggle cron failed: {e}"),
                    }
                }
                KeyCode::Char('a') | KeyCode::Char('n') | KeyCode::Char('+') => {
                    app.modal = ModalMode::AddSchedule {
                        field: 0,
                        name: "Nightly Hotwash".to_string(),
                        bundle_id: "lattice.hotwash".to_string(),
                        cron_expr: "0 2 * * *".to_string(),
                        enabled: false,
                    };
                }
                KeyCode::Char(' ') | KeyCode::Enter => {
                    if let Some(s) = app.schedules.get(app.schedule_idx).cloned()
                        && let Some(sid) = s["schedule_id"].as_str()
                    {
                        let next_en = !s["enabled"].as_bool().unwrap_or(false);
                        match ui_call(
                            client,
                            runtime_dir,
                            "schedule.toggle",
                            json!({ "schedule_id": sid, "enabled": next_en }),
                        )
                        .await
                        {
                            Ok(_) => {
                                if let Ok(r) =
                                    ui_call(client, runtime_dir, "schedule.list", json!({})).await
                                    && let Some(arr) = r["result"]["schedules"].as_array()
                                {
                                    app.schedules = arr.clone();
                                }
                                app.status_banner = format!(
                                    "Schedule '{}' {}.",
                                    s["name"].as_str().unwrap_or(sid),
                                    if next_en { "enabled" } else { "disabled" }
                                );
                            }
                            Err(e) => app.status_banner = format!("Schedule toggle failed: {e}"),
                        }
                    }
                }
                KeyCode::Char('r') => {
                    if let Some(s) = app.schedules.get(app.schedule_idx).cloned()
                        && let Some(sid) = s["schedule_id"].as_str()
                    {
                        match ui_call(
                            client,
                            runtime_dir,
                            "schedule.run_now",
                            json!({ "schedule_id": sid }),
                        )
                        .await
                        {
                            Ok(resp) if resp.get("result").is_some() => {
                                let rid = resp["result"]["run_id"].as_str().unwrap_or("");
                                app.status_banner = format!(
                                    "Triggered '{}' manually -> run {rid}.",
                                    s["name"].as_str().unwrap_or(sid)
                                );
                            }
                            Ok(resp) => {
                                app.status_banner = format!("Run failed: {}", resp["error"]);
                            }
                            Err(e) => app.status_banner = format!("IPC error: {e}"),
                        }
                    }
                }
                KeyCode::Char('d') | KeyCode::Delete => {
                    if let Some(s) = app.schedules.get(app.schedule_idx).cloned()
                        && let Some(sid) = s["schedule_id"].as_str()
                    {
                        match ui_call(
                            client,
                            runtime_dir,
                            "schedule.delete",
                            json!({ "schedule_id": sid }),
                        )
                        .await
                        {
                            Ok(_) => {
                                app.schedules
                                    .retain(|x| x["schedule_id"].as_str() != Some(sid));
                                app.schedule_idx = app.schedule_idx.saturating_sub(1);
                                app.status_banner = format!("Deleted schedule {sid}.");
                            }
                            Err(e) => app.status_banner = format!("Delete failed: {e}"),
                        }
                    }
                }
                KeyCode::Char('?') => app.modal = ModalMode::Help,
                KeyCode::Char('q') => return true,
                _ => {}
            }
            return false;
        }
        SettingsSection::Traces => {
            match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    if app.trace_scroll == 0 {
                        app.nav_focused = true;
                    } else {
                        app.trace_scroll = app.trace_scroll.saturating_sub(1);
                    }
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    app.trace_scroll = app.trace_scroll.saturating_add(1);
                }
                KeyCode::PageUp => {
                    app.trace_scroll = app.trace_scroll.saturating_sub(10);
                }
                KeyCode::PageDown => {
                    app.trace_scroll = app.trace_scroll.saturating_add(10);
                }
                KeyCode::Char('/') => {
                    app.modal = ModalMode::Search {
                        query: String::new(),
                        results: Vec::new(),
                    };
                }
                KeyCode::Char('y') => copy_active_view(app),
                KeyCode::Char('?') => app.modal = ModalMode::Help,
                KeyCode::Char('q') => return true,
                _ => {}
            }
            return false;
        }
        SettingsSection::General => {}
    }

    const NUM_ITEMS: usize = 11;
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => {
            if app.settings_idx == 0 {
                app.nav_focused = true;
            } else {
                app.settings_idx -= 1;
            }
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if app.settings_idx + 1 < NUM_ITEMS {
                app.settings_idx += 1;
            }
        }
        KeyCode::Left | KeyCode::Right | KeyCode::Enter => {
            let delta: i32 = if key.code == KeyCode::Left { -1 } else { 1 };
            match app.settings_idx {
                0 => {
                    // Theme selector (live immediate update + persist!)
                    let cur_id = app.settings["theme"].as_str().unwrap_or("midnight_cyan");
                    let idx = THEMES.iter().position(|t| t.id == cur_id).unwrap_or(0) as i32;
                    let next = (idx + delta).rem_euclid(THEMES.len() as i32) as usize;
                    let new_theme = THEMES[next];
                    app.theme = new_theme;
                    app.settings["theme"] = json!(new_theme.id);
                    match ui_call(
                        client,
                        runtime_dir,
                        "settings.update",
                        json!({ "theme": new_theme.id }),
                    )
                    .await
                    {
                        Ok(_) => app.status_banner = format!("Theme set to {}", new_theme.label),
                        Err(e) => app.status_banner = format!("Theme save error: {e}"),
                    }
                }
                1 => {
                    // Orchestrator Harness — dynamically picks from ALL named Harness Profiles
                    // and reloads that profile's model & effort catalog!
                    let choices = app.harness_profile_names();
                    let cur = app.settings["orchestrator_harness"]
                        .as_str()
                        .unwrap_or("codex");
                    let idx = choices.iter().position(|h| h == cur).unwrap_or(0) as i32;
                    let next = (idx + delta).rem_euclid(choices.len() as i32) as usize;
                    let new_h = choices[next].clone();
                    app.settings["orchestrator_harness"] = json!(new_h);
                    app.orchestrator["harness"] = json!(new_h);
                    match ui_call(
                        client,
                        runtime_dir,
                        "settings.update",
                        json!({ "orchestrator_harness": new_h }),
                    )
                    .await
                    {
                        Ok(resp) => {
                            if let Some(saved) = resp.get("result") {
                                app.apply_settings_value(saved);
                            }
                            if let Ok(mv) = ui_call(
                                client,
                                runtime_dir,
                                "harness.models",
                                json!({ "name": new_h }),
                            )
                            .await
                                && let Some(cat) = mv.get("result")
                            {
                                app.orch_profile_catalog = Some(cat.clone());
                            }
                            if let Some(old) = pty_conn.take() {
                                old.abort.abort();
                            }
                            app.pty_snapshot = None;
                            app.pty_alive = false;
                            app.last_pty_connect_attempt = None;
                            app.status_banner = format!(
                                "Switched Orchestrator harness to '{new_h}' — live PTY starting..."
                            );
                        }
                        Err(e) => {
                            app.status_banner = format!("Failed to switch harness: {e}");
                        }
                    }
                }
                2 => {
                    // Orchestrator Model — Enter opens custom input modal, Left/Right cycles ONLY
                    // the models dynamically discovered for the active Orchestrator Harness profile!
                    let cur = app.settings["orchestrator_model"]
                        .as_str()
                        .unwrap_or("default")
                        .to_string();
                    if key.code == KeyCode::Enter {
                        app.modal = ModalMode::EditOrchestratorModel {
                            model: if cur == "default" { String::new() } else { cur },
                        };
                    } else {
                        let choices = app.orchestrator_model_choices();
                        let idx = choices.iter().position(|m| m == &cur).unwrap_or(0) as i32;
                        let next = (idx + delta).rem_euclid(choices.len().max(1) as i32) as usize;
                        let new_m = choices[next].clone();
                        app.settings["orchestrator_model"] = json!(new_m);
                        match ui_call(
                            client,
                            runtime_dir,
                            "settings.update",
                            json!({ "orchestrator_model": new_m }),
                        )
                        .await
                        {
                            Ok(resp) => {
                                if let Some(saved) = resp.get("result") {
                                    app.apply_settings_value(saved);
                                }
                                if let Some(old) = pty_conn.take() {
                                    old.abort.abort();
                                }
                                app.pty_snapshot = None;
                                app.pty_alive = false;
                                app.last_pty_connect_attempt = None;
                                app.status_banner = format!(
                                    "Orchestrator model set to '{new_m}' — live PTY restarting..."
                                );
                            }
                            Err(e) => {
                                app.status_banner = format!("Failed to update model: {e}");
                            }
                        }
                    }
                }
                3 => {
                    // Orchestrator Reasoning Effort — dynamically scoped to the active profile + model!
                    let choices = app.orchestrator_effort_choices();
                    if choices.len() <= 1 {
                        app.status_banner =
                            "Selected harness/model does not expose configurable reasoning efforts."
                                .to_string();
                    } else {
                        let cur = app.settings["orchestrator_reasoning_effort"]
                            .as_str()
                            .unwrap_or("default");
                        let idx = choices.iter().position(|e| e == cur).unwrap_or(0) as i32;
                        let next = (idx + delta).rem_euclid(choices.len() as i32) as usize;
                        let new_e = choices[next].clone();
                        app.settings["orchestrator_reasoning_effort"] = json!(new_e);
                        match ui_call(
                            client,
                            runtime_dir,
                            "settings.update",
                            json!({ "orchestrator_reasoning_effort": new_e }),
                        )
                        .await
                        {
                            Ok(resp) => {
                                if let Some(saved) = resp.get("result") {
                                    app.apply_settings_value(saved);
                                }
                                if let Some(old) = pty_conn.take() {
                                    old.abort.abort();
                                }
                                app.pty_snapshot = None;
                                app.pty_alive = false;
                                app.last_pty_connect_attempt = None;
                                app.status_banner = format!(
                                    "Orchestrator reasoning effort set to '{new_e}' — live PTY restarting..."
                                );
                            }
                            Err(e) => {
                                app.status_banner = format!("Failed to update effort: {e}");
                            }
                        }
                    }
                }
                4 => {
                    // Default Bundle (< none > or any registered bundle_id)
                    let mut choices: Vec<Option<String>> = vec![None];
                    for b in &app.bundles {
                        if let Some(bid) = b["bundle_id"].as_str()
                            && !choices.iter().any(|c| c.as_deref() == Some(bid))
                        {
                            choices.push(Some(bid.to_string()));
                        }
                    }
                    let cur = app.settings["default_bundle"]
                        .as_str()
                        .map(String::from);
                    let idx = choices.iter().position(|c| *c == cur).unwrap_or(0) as i32;
                    let next = (idx + delta).rem_euclid(choices.len() as i32) as usize;
                    let target = choices[next].clone();
                    match ui_call(
                        client,
                        runtime_dir,
                        "registry.set_default",
                        json!({ "bundle_id": target }),
                    )
                    .await
                    {
                        Ok(resp) if resp.get("result").is_some() => {
                            app.settings["default_bundle"] =
                                resp["result"]["default_bundle"].clone();
                            for entry in &mut app.bundles {
                                let is_def = entry["bundle_id"].as_str()
                                    == app.settings["default_bundle"].as_str();
                                entry["is_default"] = json!(is_def);
                            }
                            app.status_banner = match app.settings["default_bundle"].as_str() {
                                Some(bid) => format!("Default bundle set to '{bid}'."),
                                None => "Default bundle cleared.".to_string(),
                            };
                        }
                        Ok(resp) => {
                            app.status_banner = format!("Default bundle error: {}", resp["error"]);
                        }
                        Err(e) => app.status_banner = format!("Settings save error: {e}"),
                    }
                }
                5 => {
                    // Default Worker Harness — dynamically picks from `default` + ALL named Harness Profiles!
                    let choices = app.worker_harness_choices();
                    let cur = app.settings["worker_harness_override"]
                        .as_str()
                        .unwrap_or("default");
                    let idx = choices.iter().position(|h| h == cur).unwrap_or(0) as i32;
                    let next = (idx + delta).rem_euclid(choices.len() as i32) as usize;
                    let new_w = choices[next].clone();
                    app.settings["worker_harness_override"] = json!(new_w);
                    match ui_call(
                        client,
                        runtime_dir,
                        "settings.update",
                        json!({ "worker_harness_override": new_w }),
                    )
                    .await
                    {
                        Ok(_) => {
                            app.status_banner = format!("Default worker harness set to '{new_w}'");
                        }
                        Err(e) => app.status_banner = format!("Settings save error: {e}"),
                    }
                }
                6 => {
                    // Graph Animation speed
                    let cur = app.settings["animation_mode"]
                        .as_str()
                        .unwrap_or("smooth");
                    let idx = ANIM_CHOICES.iter().position(|&a| a == cur).unwrap_or(0) as i32;
                    let next = (idx + delta).rem_euclid(ANIM_CHOICES.len() as i32) as usize;
                    let new_a = ANIM_CHOICES[next];
                    app.settings["animation_mode"] = json!(new_a);
                    match ui_call(
                        client,
                        runtime_dir,
                        "settings.update",
                        json!({ "animation_mode": new_a }),
                    )
                    .await
                    {
                        Ok(_) => {
                            app.status_banner = format!("Graph animation mode set to '{new_a}'");
                        }
                        Err(e) => app.status_banner = format!("Settings save error: {e}"),
                    }
                }
                7 => {
                    // Semantic Memory opt-in toggle (CON-10 / AT-08)
                    let next = !app.settings["semantic_memory_enabled"]
                        .as_bool()
                        .unwrap_or(false);
                    app.settings["semantic_memory_enabled"] = json!(next);
                    match ui_call(
                        client,
                        runtime_dir,
                        "settings.update",
                        json!({ "semantic_memory_enabled": next }),
                    )
                    .await
                    {
                        Ok(_) => {
                            app.status_banner = format!(
                                "Semantic Memory {}.",
                                if next { "ENABLED" } else { "DISABLED" }
                            );
                        }
                        Err(e) => app.status_banner = format!("Settings save error: {e}"),
                    }
                }
                8 => {
                    // Memory Retention TTL (days; 0 = forever)
                    let cur = app.settings["memory_retention_days"].as_u64().unwrap_or(90);
                    let idx = RETENTION_CHOICES
                        .iter()
                        .position(|&d| d == cur)
                        .unwrap_or(1) as i32;
                    let next = (idx + delta).rem_euclid(RETENTION_CHOICES.len() as i32) as usize;
                    let new_days = RETENTION_CHOICES[next];
                    app.settings["memory_retention_days"] = json!(new_days);
                    match ui_call(
                        client,
                        runtime_dir,
                        "settings.update",
                        json!({ "memory_retention_days": new_days }),
                    )
                    .await
                    {
                        Ok(_) => {
                            app.status_banner = if new_days == 0 {
                                "Memory retention set to forever.".to_string()
                            } else {
                                format!("Memory retention set to {new_days} days.")
                            };
                        }
                        Err(e) => app.status_banner = format!("Settings save error: {e}"),
                    }
                }
                9 => {
                    // Optional Cron Scheduler toggle (off by default)
                    let next = !app.settings["cron_scheduler_enabled"]
                        .as_bool()
                        .unwrap_or(false);
                    app.settings["cron_scheduler_enabled"] = json!(next);
                    match ui_call(
                        client,
                        runtime_dir,
                        "settings.update",
                        json!({ "cron_scheduler_enabled": next }),
                    )
                    .await
                    {
                        Ok(_) => {
                            app.status_banner = format!(
                                "Optional Cron Scheduler {}.",
                                if next { "ENABLED" } else { "DISABLED" }
                            );
                        }
                        Err(e) => app.status_banner = format!("Settings save error: {e}"),
                    }
                }
                10 if key.code == KeyCode::Enter => {
                    let (c, r) = app.last_pty_inner_size;
                    match ui_call(
                        client,
                        runtime_dir,
                        "orchestrator.restart_pty",
                        json!({ "cols": c, "rows": r }),
                    )
                    .await
                    {
                        Ok(_) => {
                            if let Some(old) = pty_conn.take() {
                                old.abort.abort();
                            }
                            app.pty_snapshot = None;
                            app.pty_alive = false;
                            app.last_pty_connect_attempt = None;
                            app.tab = NavTab::Orchestrator;
                            app.status_banner = "Restarted live Orchestrator PTY.".to_string();
                        }
                        Err(e) => {
                            app.status_banner = format!("Restart PTY failed: {e}");
                        }
                    }
                }
                _ => {}
            }
        }
        KeyCode::Char('?') => app.modal = ModalMode::Help,
        KeyCode::Char('q') => return true,
        _ => {}
    }
    false
}

async fn handle_modal_key(
    key: KeyEvent,
    client: &mut ControlClient,
    runtime_dir: &Path,
    app: &mut TuiApp,
) -> bool {
    if key.code == KeyCode::Esc {
        app.modal = ModalMode::None;
        return false;
    }
    let worker_choices = app.worker_harness_choices();
    let swap_choices = app.harness_profile_names();
    let endpoint_ids = app.endpoint_ids();
    match &mut app.modal {
        ModalMode::Help => {
            if matches!(key.code, KeyCode::Enter | KeyCode::Char('q') | KeyCode::Char('?')) {
                app.modal = ModalMode::None;
            }
        }
        ModalMode::RenameBundle {
            bundle_id,
            version,
            new_name,
        } => match key.code {
            KeyCode::Backspace => {
                new_name.pop();
            }
            KeyCode::Char(c) => {
                new_name.push(c);
            }
            KeyCode::Enter => {
                let bid = bundle_id.clone();
                let ver = version.clone();
                let nm = new_name.trim().to_string();
                if !nm.is_empty() {
                    match ui_call(
                        client,
                        runtime_dir,
                        "registry.rename",
                        json!({ "bundle_id": bid, "version": ver, "name": nm }),
                    )
                    .await
                    {
                        Ok(resp) if resp.get("result").is_some() => {
                            app.status_banner = format!("Renamed {bid} -> '{nm}'");
                        }
                        Ok(resp) => {
                            app.status_banner = format!("Rename failed: {}", resp["error"]);
                        }
                        Err(e) => {
                            app.status_banner = format!("IPC error: {e}");
                        }
                    }
                }
                app.modal = ModalMode::None;
            }
            _ => {}
        },
        ModalMode::LaunchBundle {
            bundle_id,
            version,
            harness_idx,
            input_field,
            prompt_text,
            repo_path,
        } => match key.code {
            KeyCode::Left => {
                *harness_idx = if *harness_idx == 0 {
                    worker_choices.len().saturating_sub(1)
                } else {
                    *harness_idx - 1
                };
            }
            KeyCode::Right => {
                *harness_idx = (*harness_idx + 1) % worker_choices.len().max(1);
            }
            KeyCode::Tab => {
                *input_field = (*input_field + 1) % 2;
            }
            KeyCode::Backspace => {
                if *input_field == 0 {
                    prompt_text.pop();
                } else {
                    repo_path.pop();
                }
            }
            KeyCode::Char(c) => {
                if *input_field == 0 {
                    prompt_text.push(c);
                } else {
                    repo_path.push(c);
                }
            }
            KeyCode::Enter => {
                let bid = bundle_id.clone();
                let ver = version.clone();
                let chosen_h = worker_choices
                    .get(*harness_idx)
                    .cloned()
                    .unwrap_or_else(|| "default".to_string());
                let harness_override = if chosen_h == "default" {
                    Value::Null
                } else {
                    Value::String(chosen_h.clone())
                };
                let txt = if prompt_text.trim().is_empty() {
                    "Investigate repository architecture and summarize key files.".to_string()
                } else {
                    prompt_text.clone()
                };
                let inputs = json!({
                    "repo": repo_path.clone(),
                    "question": txt.clone(),
                    "requirements": txt.clone(),
                    "backend_spec": txt.clone(),
                    "tui_spec": txt.clone(),
                    "audit_question": txt,
                });
                match ui_call(
                    client,
                    runtime_dir,
                    "bundle.start",
                    json!({
                        "bundle_id": bid,
                        "version": ver,
                        "inputs": inputs,
                        "harness_override": harness_override,
                    }),
                )
                .await
                {
                    Ok(resp) if resp.get("result").is_some() => {
                        let rid = resp["result"]["run_id"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        app.selected_run_id = Some(rid.clone());
                        app.selected_node_idx = 0;
                        app.open_agent_seat_id = None;
                        app.tab = NavTab::Graph;
                        app.graph_focus = GraphFocus::Canvas;
                        app.status_banner = format!("Started {bid} (run={rid}, harness={chosen_h})");
                    }
                    Ok(resp) => {
                        app.status_banner = format!("Start failed: {}", resp["error"]);
                    }
                    Err(e) => {
                        app.status_banner = format!("IPC error: {e}");
                    }
                }
                app.modal = ModalMode::None;
            }
            _ => {}
        },
        ModalMode::EscalationReply {
            record_id,
            answer,
            ..
        } => match key.code {
            KeyCode::Backspace => {
                answer.pop();
            }
            KeyCode::Char(c) => {
                answer.push(c);
            }
            KeyCode::Enter => {
                let rid = record_id.clone();
                let ans = answer.clone();
                match ui_call(
                    client,
                    runtime_dir,
                    "escalation.respond",
                    json!({ "record_id": rid, "answer": ans }),
                )
                .await
                {
                    Ok(resp) if resp.get("result").is_some() => {
                        app.status_banner =
                            format!("Answered escalation {rid}; blocked Seat resumed.");
                    }
                    Ok(resp) => {
                        app.status_banner = format!("Escalation reply failed: {}", resp["error"]);
                    }
                    Err(e) => {
                        app.status_banner = format!("IPC error: {e}");
                    }
                }
                app.modal = ModalMode::None;
            }
            _ => {}
        },
        ModalMode::SwapHarness {
            seat_id,
            harness_idx,
        } => match key.code {
            KeyCode::Up | KeyCode::Left => {
                *harness_idx = if *harness_idx == 0 {
                    swap_choices.len().saturating_sub(1)
                } else {
                    *harness_idx - 1
                };
            }
            KeyCode::Down | KeyCode::Right => {
                *harness_idx = (*harness_idx + 1) % swap_choices.len().max(1);
            }
            KeyCode::Enter => {
                let sid = seat_id.clone();
                let target = swap_choices
                    .get(*harness_idx)
                    .cloned()
                    .unwrap_or_else(|| "codex".to_string());
                match ui_call(
                    client,
                    runtime_dir,
                    "seat.swap_harness",
                    json!({ "seat_id": sid, "to_harness": target }),
                )
                .await
                {
                    Ok(resp) if resp.get("result").is_some() => {
                        let tier = resp["result"]["fidelity_tier"]
                            .as_str()
                            .unwrap_or("unknown");
                        app.status_banner =
                            format!("Swapped {sid} -> {target} (fidelity_tier={tier})");
                    }
                    Ok(resp) => {
                        app.status_banner = format!("Swap failed: {}", resp["error"]);
                    }
                    Err(e) => {
                        app.status_banner = format!("IPC error: {e}");
                    }
                }
                app.modal = ModalMode::None;
            }
            _ => {}
        },
        ModalMode::Search { query, results } => match key.code {
            KeyCode::Backspace => {
                query.pop();
            }
            KeyCode::Char(c) => {
                query.push(c);
            }
            KeyCode::Enter => {
                let q = query.clone();
                if !q.trim().is_empty()
                    && let Ok(resp) = ui_call(
                        client,
                        runtime_dir,
                        "seat.transcript.query",
                        json!({ "query": q }),
                    )
                    .await
                    && let Some(hits) = resp["result"]["hits"].as_array()
                {
                    *results = hits.clone();
                }
            }
            _ => {}
        },
        ModalMode::ConfirmDeleteRun { run_id, label, .. } => match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                let rid = run_id.clone();
                let lbl = label.clone();
                match ui_call(
                    client,
                    runtime_dir,
                    "bundle.delete",
                    json!({ "run_id": rid }),
                )
                .await
                {
                    Ok(resp) if resp.get("result").is_some() => {
                        app.runs.retain(|r| r["run_id"].as_str() != Some(rid.as_str()));
                        app.collapsed_runs.remove(&rid);
                        if app
                            .open_agent_seat_id
                            .as_deref()
                            .map(|s| s.starts_with(&format!("{rid}:")))
                            .unwrap_or(false)
                        {
                            app.open_agent_seat_id = None;
                            app.graph_focus = GraphFocus::Sidebar;
                        }
                        if app.selected_run_id.as_deref() == Some(rid.as_str()) {
                            app.run_stack.clear();
                            app.selected_node_idx = 0;
                            if let Some(first) = app.runs.first() {
                                app.selected_run_idx = 0;
                                app.selected_run_id =
                                    first["run_id"].as_str().map(String::from);
                            } else {
                                app.selected_run_idx = 0;
                                app.selected_run_id = None;
                                app.graph = None;
                            }
                        }
                        let new_len = app.build_sidebar_entries().len();
                        if new_len == 0 {
                            app.sidebar_selected_idx = 0;
                        } else if app.sidebar_selected_idx >= new_len {
                            app.sidebar_selected_idx = new_len - 1;
                        }
                        app.status_banner = format!("Deleted bundle run '{lbl}' ({rid}).");
                    }
                    Ok(resp) => {
                        app.status_banner = format!("Delete failed: {}", resp["error"]);
                    }
                    Err(e) => {
                        app.status_banner = format!("IPC error: {e}");
                    }
                }
                app.modal = ModalMode::None;
            }
            KeyCode::Char('n') | KeyCode::Char('N') => {
                app.modal = ModalMode::None;
            }
            _ => {}
        },
        ModalMode::ConfirmDeleteBundle {
            bundle_id,
            version,
            name,
        } => match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                let bid = bundle_id.clone();
                let ver = version.clone();
                let nm = name.clone();
                match ui_call(
                    client,
                    runtime_dir,
                    "registry.delete",
                    json!({ "bundle_id": bid, "version": ver, "force": true }),
                )
                .await
                {
                    Ok(resp) if resp.get("result").is_some() => {
                        app.bundles.retain(|b| {
                            !(b["bundle_id"].as_str() == Some(bid.as_str())
                                && (ver.is_none() || b["version"].as_str() == ver.as_deref()))
                        });
                        if app.settings["default_bundle"].as_str() == Some(bid.as_str()) {
                            app.settings["default_bundle"] = Value::Null;
                        }
                        if app.bundles.is_empty() {
                            app.selected_bundle_idx = 0;
                            app.selected_bundle_detail = None;
                        } else if app.selected_bundle_idx >= app.bundles.len() {
                            app.selected_bundle_idx = app.bundles.len() - 1;
                        }
                        app.status_banner = format!("Removed bundle '{nm}' ({bid}) from catalog.");
                    }
                    Ok(resp) => {
                        app.status_banner = format!("Delete bundle failed: {}", resp["error"]);
                    }
                    Err(e) => app.status_banner = format!("IPC error: {e}"),
                }
                app.modal = ModalMode::None;
            }
            KeyCode::Char('n') | KeyCode::Char('N') => {
                app.modal = ModalMode::None;
            }
            _ => {}
        },
        ModalMode::AddEndpoint {
            field,
            id,
            base_url,
            wire_api_idx,
            api_key_env,
            provider_name,
        } => match key.code {
            KeyCode::Tab | KeyCode::Down => {
                *field = (*field + 1) % 5;
            }
            KeyCode::BackTab | KeyCode::Up => {
                *field = if *field == 0 { 4 } else { *field - 1 };
            }
            KeyCode::Left if *field == 2 => {
                *wire_api_idx = if *wire_api_idx == 0 {
                    WIRE_API_CHOICES.len() - 1
                } else {
                    *wire_api_idx - 1
                };
            }
            KeyCode::Right if *field == 2 => {
                *wire_api_idx = (*wire_api_idx + 1) % WIRE_API_CHOICES.len();
            }
            KeyCode::Backspace => match *field {
                0 => {
                    id.pop();
                }
                1 => {
                    base_url.pop();
                }
                3 => {
                    api_key_env.pop();
                }
                4 => {
                    provider_name.pop();
                }
                _ => {}
            },
            KeyCode::Char(c) => match *field {
                0 => id.push(c),
                1 => base_url.push(c),
                3 => api_key_env.push(c),
                4 => provider_name.push(c),
                _ => {}
            },
            KeyCode::Enter => {
                let eid = id.trim().to_string();
                let url = base_url.trim().to_string();
                let wire_api = WIRE_API_CHOICES
                    .get(*wire_api_idx)
                    .copied()
                    .unwrap_or("responses")
                    .to_string();
                let env_key = if api_key_env.trim().is_empty() {
                    Value::Null
                } else {
                    json!(api_key_env.trim())
                };
                let prov_name = if provider_name.trim().is_empty() {
                    Value::Null
                } else {
                    json!(provider_name.trim())
                };
                if eid.is_empty() || url.is_empty() {
                    app.status_banner =
                        "Endpoint ID and Base URL are required.".to_string();
                } else {
                    match ui_call(
                        client,
                        runtime_dir,
                        "endpoint.upsert",
                        json!({
                            "id": eid,
                            "label": eid,
                            "base_url": url,
                            "wire_api": wire_api,
                            "api_key_env": env_key,
                            "provider_name": prov_name,
                        }),
                    )
                    .await
                    {
                        Ok(resp) if resp.get("result").is_some() => {
                            if let Ok(s) =
                                ui_call(client, runtime_dir, "settings.get", json!({})).await
                                && let Some(r) = s.get("result")
                            {
                                app.apply_settings_value(r);
                            }
                            app.status_banner = format!("Saved inference endpoint '{eid}'.");
                            app.modal = ModalMode::None;
                        }
                        Ok(resp) => {
                            app.status_banner =
                                format!("Save endpoint failed: {}", resp["error"]);
                        }
                        Err(e) => app.status_banner = format!("IPC error: {e}"),
                    }
                }
            }
            _ => {}
        },
        ModalMode::AddHarnessProfile {
            field,
            name,
            provider_idx,
            auth_mode_idx,
            endpoint_idx,
            model,
            native_profile,
        } => match key.code {
            KeyCode::Tab | KeyCode::Down => {
                *field = (*field + 1) % 6;
            }
            KeyCode::BackTab | KeyCode::Up => {
                *field = if *field == 0 { 5 } else { *field - 1 };
            }
            KeyCode::Left => match *field {
                1 => {
                    *provider_idx = if *provider_idx == 0 {
                        PROVIDER_CHOICES.len() - 1
                    } else {
                        *provider_idx - 1
                    };
                }
                2 => {
                    *auth_mode_idx = if *auth_mode_idx == 0 {
                        AUTH_MODE_CHOICES.len() - 1
                    } else {
                        *auth_mode_idx - 1
                    };
                }
                3 => {
                    let count = endpoint_ids.len() + 1; // 0 = <none>, 1.. = registered endpoints
                    *endpoint_idx = if *endpoint_idx == 0 {
                        count - 1
                    } else {
                        *endpoint_idx - 1
                    };
                }
                _ => {}
            },
            KeyCode::Right => match *field {
                1 => {
                    *provider_idx = (*provider_idx + 1) % PROVIDER_CHOICES.len();
                }
                2 => {
                    *auth_mode_idx = (*auth_mode_idx + 1) % AUTH_MODE_CHOICES.len();
                }
                3 => {
                    let count = endpoint_ids.len() + 1;
                    *endpoint_idx = (*endpoint_idx + 1) % count;
                }
                _ => {}
            },
            KeyCode::Backspace => match *field {
                0 => {
                    name.pop();
                }
                4 => {
                    model.pop();
                }
                5 => {
                    native_profile.pop();
                }
                _ => {}
            },
            KeyCode::Char(c) => match *field {
                0 => name.push(c),
                4 => model.push(c),
                5 => native_profile.push(c),
                _ => {}
            },
            KeyCode::Enter => {
                let pname = name.trim().to_string();
                let provider = PROVIDER_CHOICES
                    .get(*provider_idx)
                    .copied()
                    .unwrap_or("codex")
                    .to_string();
                let auth_mode = AUTH_MODE_CHOICES
                    .get(*auth_mode_idx)
                    .copied()
                    .unwrap_or("subscription")
                    .to_string();
                let ep_id = if auth_mode == "endpoint" && *endpoint_idx > 0 {
                    endpoint_ids.get(*endpoint_idx - 1).cloned()
                } else {
                    None
                };
                let model_val = if model.trim().is_empty() {
                    Value::Null
                } else {
                    json!(model.trim())
                };
                let native_val = if native_profile.trim().is_empty() {
                    Value::Null
                } else {
                    json!(native_profile.trim())
                };
                if pname.is_empty() {
                    app.status_banner = "Profile name is required (e.g. codex-ravix).".to_string();
                } else if auth_mode == "endpoint" && ep_id.is_none() && native_profile.trim().is_empty()
                {
                    app.status_banner =
                        "Endpoint auth requires selecting an Endpoint or setting a Native Profile."
                            .to_string();
                } else {
                    match ui_call(
                        client,
                        runtime_dir,
                        "harness.upsert",
                        json!({
                            "name": pname,
                            "provider": provider,
                            "auth_mode": auth_mode,
                            "endpoint_id": ep_id,
                            "model": model_val,
                            "native_profile": native_val,
                            "extra_args": [],
                        }),
                    )
                    .await
                    {
                        Ok(resp) if resp.get("result").is_some() => {
                            if let Ok(s) =
                                ui_call(client, runtime_dir, "settings.get", json!({})).await
                                && let Some(r) = s.get("result")
                            {
                                app.apply_settings_value(r);
                            }
                            app.status_banner = format!("Saved harness profile '{pname}'.");
                            app.modal = ModalMode::None;
                        }
                        Ok(resp) => {
                            app.status_banner =
                                format!("Save harness failed: {}", resp["error"]);
                        }
                        Err(e) => app.status_banner = format!("IPC error: {e}"),
                    }
                }
            }
            _ => {}
        },
        ModalMode::EditOrchestratorModel { model } => match key.code {
            KeyCode::Backspace => {
                model.pop();
            }
            KeyCode::Char(c) => {
                model.push(c);
            }
            KeyCode::Enter => {
                let val = if model.trim().is_empty() {
                    "default".to_string()
                } else {
                    model.trim().to_string()
                };
                app.settings["orchestrator_model"] = json!(val);
                match ui_call(
                    client,
                    runtime_dir,
                    "settings.update",
                    json!({ "orchestrator_model": val }),
                )
                .await
                {
                    Ok(_) => {
                        app.status_banner = format!(
                            "Orchestrator model set to '{val}' — live PTY restarting..."
                        );
                    }
                    Err(e) => app.status_banner = format!("Failed to update model: {e}"),
                }
                app.modal = ModalMode::None;
            }
            _ => {}
        },
        ModalMode::Inbox { selected_idx } => {
            let esc_n = app.escalations.len();
            let total = esc_n + app.approvals.len();
            match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    *selected_idx = selected_idx.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if *selected_idx + 1 < total {
                        *selected_idx += 1;
                    }
                }
                KeyCode::Enter | KeyCode::Char('r') | KeyCode::Char('a') => {
                    if *selected_idx < esc_n {
                        if let Some(e) = app.escalations.get(*selected_idx).cloned() {
                            app.modal = ModalMode::EscalationReply {
                                record_id: e["record_id"].as_str().unwrap_or("").to_string(),
                                question: e["prompt"]["question"]
                                    .as_str()
                                    .unwrap_or("Clarification requested")
                                    .to_string(),
                                answer: String::new(),
                            };
                        }
                    } else if let Some(a) = app.approvals.get(*selected_idx - esc_n).cloned()
                        && let Some(rid) = a["record_id"].as_str()
                    {
                        match ui_call(
                            client,
                            runtime_dir,
                            "approval.resolve",
                            json!({
                                "record_id": rid,
                                "decision": "approved",
                                "note": "Approved from Lattice TUI Inbox"
                            }),
                        )
                        .await
                        {
                            Ok(_) => {
                                app.approvals.retain(|x| x["record_id"].as_str() != Some(rid));
                                app.status_banner = format!("Approved proposal {rid}.");
                            }
                            Err(e) => app.status_banner = format!("Approve failed: {e}"),
                        }
                    }
                }
                KeyCode::Char('x') | KeyCode::Char('d') => {
                    if *selected_idx >= esc_n
                        && let Some(a) = app.approvals.get(*selected_idx - esc_n).cloned()
                        && let Some(rid) = a["record_id"].as_str()
                    {
                        match ui_call(
                            client,
                            runtime_dir,
                            "approval.resolve",
                            json!({
                                "record_id": rid,
                                "decision": "rejected",
                                "note": "Rejected from Lattice TUI Inbox"
                            }),
                        )
                        .await
                        {
                            Ok(_) => {
                                app.approvals.retain(|x| x["record_id"].as_str() != Some(rid));
                                app.status_banner = format!("Rejected proposal {rid}.");
                            }
                            Err(e) => app.status_banner = format!("Reject failed: {e}"),
                        }
                    }
                }
                _ => {}
            }
        }
        ModalMode::AddMemory {
            field,
            scope_idx,
            category_idx,
            scope_key,
            title,
            content,
        } => match key.code {
            KeyCode::Tab | KeyCode::Down => *field = (*field + 1) % 5,
            KeyCode::BackTab | KeyCode::Up => *field = if *field == 0 { 4 } else { *field - 1 },
            KeyCode::Left => match *field {
                0 => {
                    *scope_idx = if *scope_idx == 0 {
                        MEMORY_SCOPE_CHOICES.len() - 1
                    } else {
                        *scope_idx - 1
                    };
                }
                1 => {
                    *category_idx = if *category_idx == 0 {
                        MEMORY_CATEGORY_CHOICES.len() - 1
                    } else {
                        *category_idx - 1
                    };
                }
                _ => {}
            },
            KeyCode::Right => match *field {
                0 => *scope_idx = (*scope_idx + 1) % MEMORY_SCOPE_CHOICES.len(),
                1 => *category_idx = (*category_idx + 1) % MEMORY_CATEGORY_CHOICES.len(),
                _ => {}
            },
            KeyCode::Backspace => match *field {
                2 => {
                    scope_key.pop();
                }
                3 => {
                    title.pop();
                }
                4 => {
                    content.pop();
                }
                _ => {}
            },
            KeyCode::Char(c) => match *field {
                2 => scope_key.push(c),
                3 => title.push(c),
                4 => content.push(c),
                _ => {}
            },
            KeyCode::Enter => {
                if title.trim().is_empty() || content.trim().is_empty() {
                    app.status_banner = "Memory title and content are required.".to_string();
                } else {
                    let scope = MEMORY_SCOPE_CHOICES[*scope_idx];
                    let cat = MEMORY_CATEGORY_CHOICES[*category_idx];
                    let sk = scope_key.trim().to_string();
                    let t_s = title.trim().to_string();
                    let c_s = content.trim().to_string();
                    match ui_call(
                        client,
                        runtime_dir,
                        "memory.add",
                        json!({
                            "scope": scope,
                            "scope_key": sk,
                            "category": cat,
                            "title": t_s,
                            "content": c_s,
                            "importance": 4,
                        }),
                    )
                    .await
                    {
                        Ok(resp) if resp.get("result").is_some() => {
                            if let Ok(r) = ui_call(
                                client,
                                runtime_dir,
                                "memory.list",
                                json!({ "limit": 200 }),
                            )
                            .await
                                && let Some(arr) = r["result"]["memories"].as_array()
                            {
                                app.memories = arr.clone();
                            }
                            app.status_banner = format!("Saved memory '{t_s}'.");
                            app.modal = ModalMode::None;
                        }
                        Ok(resp) => {
                            app.status_banner = format!("Save memory failed: {}", resp["error"]);
                        }
                        Err(e) => app.status_banner = format!("IPC error: {e}"),
                    }
                }
            }
            _ => {}
        },
        ModalMode::AddSchedule {
            field,
            name,
            bundle_id,
            cron_expr,
            enabled,
        } => match key.code {
            KeyCode::Tab | KeyCode::Down => *field = (*field + 1) % 4,
            KeyCode::BackTab | KeyCode::Up => *field = if *field == 0 { 3 } else { *field - 1 },
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') if *field == 3 => {
                *enabled = !*enabled;
            }
            KeyCode::Backspace => match *field {
                0 => {
                    name.pop();
                }
                1 => {
                    bundle_id.pop();
                }
                2 => {
                    cron_expr.pop();
                }
                _ => {}
            },
            KeyCode::Char(c) => match *field {
                0 => name.push(c),
                1 => bundle_id.push(c),
                2 => cron_expr.push(c),
                _ => {}
            },
            KeyCode::Enter => {
                let nm = name.trim().to_string();
                let bid = bundle_id.trim().to_string();
                let ce = cron_expr.trim().to_string();
                let en = *enabled;
                if nm.is_empty() || bid.is_empty() || ce.is_empty() {
                    app.status_banner = "Name, bundle ID, and cron expression are required.".to_string();
                } else {
                    match ui_call(
                        client,
                        runtime_dir,
                        "schedule.upsert",
                        json!({
                            "name": nm,
                            "bundle_id": bid,
                            "cron_expr": ce,
                            "enabled": en,
                            "inputs": { "window_hours": "24", "focus": "all" }
                        }),
                    )
                    .await
                    {
                        Ok(resp) if resp.get("result").is_some() => {
                            if let Ok(r) =
                                ui_call(client, runtime_dir, "schedule.list", json!({})).await
                                && let Some(arr) = r["result"]["schedules"].as_array()
                            {
                                app.schedules = arr.clone();
                            }
                            app.status_banner = format!("Saved schedule '{nm}' ({ce}).");
                            app.modal = ModalMode::None;
                        }
                        Ok(resp) => {
                            app.status_banner = format!("Save schedule failed: {}", resp["error"]);
                        }
                        Err(e) => app.status_banner = format!("IPC error: {e}"),
                    }
                }
            }
            _ => {}
        },
        ModalMode::None => {}
    }
    false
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
    match key.code {
        KeyCode::Char(c) => {
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                match c {
                    'a'..='z' | 'A'..='Z' => {
                        vec![(c.to_ascii_lowercase() as u8) - b'a' + 1]
                    }
                    ' ' | '@' => vec![0x00],
                    '[' => vec![0x1b],
                    '\\' => vec![0x1c],
                    ']' => vec![0x1d],
                    '^' => vec![0x1e],
                    '_' | '/' => vec![0x1f],
                    _ => c.to_string().into_bytes(),
                }
            } else if key.modifiers.contains(KeyModifiers::ALT) {
                let mut v = vec![0x1b];
                v.extend_from_slice(c.to_string().as_bytes());
                v
            } else {
                c.to_string().into_bytes()
            }
        }
        KeyCode::Enter => {
            if key.modifiers.contains(KeyModifiers::ALT)
                || key.modifiers.contains(KeyModifiers::SHIFT)
            {
                vec![0x1b, b'\r']
            } else {
                vec![b'\r']
            }
        }
        KeyCode::Backspace => {
            if key.modifiers.contains(KeyModifiers::ALT) {
                vec![0x1b, 0x7f]
            } else if key.modifiers.contains(KeyModifiers::CONTROL) {
                vec![0x17] // Ctrl-W word delete
            } else {
                vec![0x7f]
            }
        }
        KeyCode::Tab => vec![b'\t'],
        KeyCode::BackTab => b"\x1b[Z".to_vec(),
        KeyCode::Esc => vec![0x1b],
        KeyCode::Up => csi_arrow_or_nav(key.modifiers, b'A'),
        KeyCode::Down => csi_arrow_or_nav(key.modifiers, b'B'),
        KeyCode::Right => csi_arrow_or_nav(key.modifiers, b'C'),
        KeyCode::Left => csi_arrow_or_nav(key.modifiers, b'D'),
        KeyCode::Home => csi_arrow_or_nav(key.modifiers, b'H'),
        KeyCode::End => csi_arrow_or_nav(key.modifiers, b'F'),
        KeyCode::PageUp => b"\x1b[5~".to_vec(),
        KeyCode::PageDown => b"\x1b[6~".to_vec(),
        KeyCode::Delete => {
            let m = xterm_mod_code(key.modifiers);
            if m == 1 {
                b"\x1b[3~".to_vec()
            } else {
                format!("\x1b[3;{m}~").into_bytes()
            }
        }
        _ => Vec::new(),
    }
}

pub fn draw_ui(f: &mut Frame, app: &mut TuiApp) {
    app.pty_inner_rect = None;
    app.agent_copy_hitbox = None;
    app.agent_finish_hitbox = None;
    let outer = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(10),
            Constraint::Length(1),
        ])
        .split(f.area());

    draw_top_nav(f, outer[0], app);

    match app.tab {
        NavTab::Orchestrator => draw_orchestrator_tab(f, outer[1], app),
        NavTab::Graph => draw_graph_tab(f, outer[1], app),
        NavTab::Catalog => draw_catalog_tab(f, outer[1], app),
        NavTab::Metrics => draw_metrics_tab(f, outer[1], app),
        NavTab::Memory => draw_memory_tab(f, outer[1], app),
        NavTab::Settings => draw_settings_tab(f, outer[1], app),
    }

    draw_footer(f, outer[2], app);

    if app.modal != ModalMode::None {
        draw_modal(f, app);
    }
}

fn draw_top_nav(f: &mut Frame, area: Rect, app: &mut TuiApp) {
    let t = app.theme;
    app.nav_hitboxes.clear();
    app.inbox_hitbox = None;
    app.top_copy_hitbox = None;
    app.detach_hitbox = None;

    let mut x = area.x;
    let mut spans = Vec::new();

    let brand = " LATTICE ";
    spans.push(Span::styled(
        brand,
        Style::default()
            .bg(t.brand_bg)
            .fg(t.brand_fg)
            .add_modifier(Modifier::BOLD),
    ));
    x = x.saturating_add(brand.chars().count() as u16);

    let sep = if app.nav_focused { " ▶ " } else { " │ " };
    spans.push(Span::styled(
        sep,
        Style::default().fg(if app.nav_focused { t.warning } else { t.border_dim }),
    ));
    x = x.saturating_add(sep.chars().count() as u16);

    let labels: [(NavTab, String); 6] = [
        (NavTab::Orchestrator, "Orchestrator".to_string()),
        (NavTab::Graph, format!("Graph ({})", app.runs.len())),
        (NavTab::Catalog, format!("Catalog ({})", app.bundles.len())),
        (NavTab::Metrics, "Metrics".to_string()),
        (
            NavTab::Memory,
            if app.memories.is_empty() {
                "Memory".to_string()
            } else {
                format!("Memory ({})", app.memories.len())
            },
        ),
        (NavTab::Settings, "Settings".to_string()),
    ];

    for (tab, raw_label) in labels {
        let active = app.tab == tab;
        let text = if active && app.nav_focused {
            format!("◀ {raw_label} ▶")
        } else {
            format!(" {raw_label} ")
        };
        let w = text.chars().count() as u16;
        app.nav_hitboxes
            .push((Rect::new(x, area.y, w, 1), tab));
        let style = if active && app.nav_focused {
            Style::default()
                .bg(t.warning)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD)
        } else if active {
            Style::default()
                .bg(t.tab_active_bg)
                .fg(t.tab_active_fg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(t.muted)
        };
        spans.push(Span::styled(text, style));
        x = x.saturating_add(w);
        spans.push(Span::raw(" "));
        x = x.saturating_add(1);
    }

    // Right status badges (Orchestrator harness + clickable [Inbox !N], [Copy], [Detach])
    let orch_h = app.orchestrator["harness"].as_str().unwrap_or("codex");
    let orch_alive = app.orchestrator["pty_alive"].as_bool().unwrap_or(false);
    let badge = format!("│ {} {} ", if orch_alive { "●" } else { "○" }, orch_h);
    let pending_inbox = app.escalations.len() + app.approvals.len();
    let inbox_lbl = if pending_inbox > 0 {
        format!(" [Inbox !{pending_inbox}] ")
    } else {
        " [Inbox] ".to_string()
    };
    let copy_lbl = " [Copy] ";
    let detach_lbl = " [Detach] ";
    spans.push(Span::styled(
        badge.clone(),
        Style::default().fg(if orch_alive { t.success } else { t.warning }),
    ));
    x = x.saturating_add(badge.chars().count() as u16);

    let iw = inbox_lbl.chars().count() as u16;
    if x + iw <= area.x + area.width {
        app.inbox_hitbox = Some(Rect::new(x, area.y, iw, 1));
        let inbox_style = if pending_inbox > 0 {
            Style::default()
                .bg(t.warning)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(t.muted)
        };
        spans.push(Span::styled(inbox_lbl, inbox_style));
        x = x.saturating_add(iw);
    }

    let cw = copy_lbl.chars().count() as u16;
    if x + cw <= area.x + area.width {
        app.top_copy_hitbox = Some(Rect::new(x, area.y, cw, 1));
        spans.push(Span::styled(copy_lbl, Style::default().fg(t.accent)));
        x = x.saturating_add(cw);
    }

    let dw = detach_lbl.chars().count() as u16;
    if x + dw <= area.x + area.width {
        app.detach_hitbox = Some(Rect::new(x, area.y, dw, 1));
        spans.push(Span::styled(detach_lbl, Style::default().fg(t.muted)));
    }

    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// Tab 1: Herdr-style Left Active Bundles Sidebar + REAL Native Orchestrator TUI inside POSIX PTY!
fn draw_orchestrator_tab(f: &mut Frame, area: Rect, app: &mut TuiApp) {
    let t = app.theme;
    app.orch_sidebar_hitboxes.clear();

    let pty_area = if app.orch_sidebar_open && area.width >= 76 {
        let sidebar_w = if area.width >= 110 { 30 } else { 25 };
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(sidebar_w), Constraint::Min(40)])
            .split(area);
        draw_orchestrator_bundles_sidebar(f, cols[0], app);
        cols[1]
    } else {
        area
    };

    let harness = app.orchestrator["harness"].as_str().unwrap_or("codex");
    let alive = app.pty_alive || app.orchestrator["pty_alive"].as_bool().unwrap_or(false);
    let border_color = if app.nav_focused || app.orch_sidebar_focused {
        t.border_dim
    } else if alive {
        t.accent
    } else {
        t.warning
    };
    let vt_tag = app
        .pty_vt_engine
        .as_deref()
        .unwrap_or("libghostty-vt");
    let title = format!(
        " Orchestrator Seat — Live {harness} TUI ({}) • [Drag/^b y] Copy • [^b s] Sidebar ",
        if alive {
            format!("LIVE • {vt_tag}")
        } else {
            "STOPPED — [Enter] Restart".to_string()
        }
    );
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color));
    let inner = block.inner(pty_area);
    app.last_pty_inner_size = (inner.width.max(20), inner.height.max(8));
    app.pty_inner_rect = Some(inner);
    let sel = match (app.pty_select_anchor, app.pty_select_end) {
        (Some(a), Some(b)) if a != b => Some((a, b)),
        _ => None,
    };

    render_pty_screen(
        f,
        pty_area,
        block,
        app.pty_snapshot.as_ref(),
        !app.nav_focused && !app.orch_sidebar_focused && alive,
        sel,
        t,
    );
}

/// Herdr-style Left Sidebar on the Orchestrator pane showing active/recent Bundles and their status
/// (`Awaiting Input`, `Running`, `Complete`, `Failed/Cancelled`). Clicking any row jumps to its Graph!
fn draw_orchestrator_bundles_sidebar(f: &mut Frame, area: Rect, app: &mut TuiApp) {
    let t = app.theme;
    let sidebar_focused = app.orch_sidebar_focused && !app.nav_focused;
    let block = Block::default()
        .title(format!(" Bundles ({}) ", app.runs.len()))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(if sidebar_focused {
            t.accent
        } else {
            t.border_dim
        }));
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.height < 3 || inner.width < 10 {
        return;
    }

    // Collect run IDs that have pending Coordinator escalations (awaiting input!)
    let mut awaiting_runs: HashSet<String> = HashSet::new();
    for esc in &app.escalations {
        if let Some(rid) = esc["run_id"].as_str() {
            awaiting_runs.insert(rid.to_string());
        }
    }

    let mut running_n = 0usize;
    let mut awaiting_n = 0usize;
    let mut complete_n = 0usize;
    for r in &app.runs {
        let rid = r["run_id"].as_str().unwrap_or("");
        let st = r["status"].as_str().unwrap_or("queued");
        if st == "waiting" || awaiting_runs.contains(rid) {
            awaiting_n += 1;
        } else if matches!(st, "running" | "queued") {
            running_n += 1;
        } else if st == "completed" {
            complete_n += 1;
        }
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(2), Constraint::Min(1), Constraint::Length(1)])
        .split(inner);

    // Compact live status counter header
    let summary_line = Line::from(vec![
        Span::styled(format!(" ● {running_n} "), Style::default().fg(t.accent).add_modifier(Modifier::BOLD)),
        Span::styled(
            format!("◔ {awaiting_n} "),
            Style::default().fg(if awaiting_n > 0 { t.warning } else { t.muted }).add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!("✓ {complete_n}"), Style::default().fg(t.success)),
    ]);
    let divider = Line::from(Span::styled(
        "─".repeat(chunks[0].width as usize),
        Style::default().fg(t.border_dim),
    ));
    f.render_widget(Paragraph::new(vec![summary_line, divider]), chunks[0]);

    let list_area = chunks[1];
    if app.runs.is_empty() {
        f.render_widget(
            Paragraph::new(vec![
                Line::from(Span::styled(" No active bundles.", Style::default().fg(t.muted))),
                Line::from(Span::styled(" Delegate via chat or", Style::default().fg(t.border_dim))),
                Line::from(Span::styled(" Catalog [Ctrl-b 3].", Style::default().fg(t.border_dim))),
            ]),
            list_area,
        );
    } else {
        let max_w = list_area.width as usize;
        let mut lines: Vec<Line> = Vec::new();
        let mut y_off: u16 = 0;

        for (run_idx, r) in app.runs.iter().enumerate() {
            if y_off + 2 > list_area.height {
                break;
            }
            let rid = r["run_id"].as_str().unwrap_or("").to_string();
            let bname = r["bundle_name"]
                .as_str()
                .or_else(|| r["bundle_id"].as_str())
                .unwrap_or("bundle");
            let st = r["status"].as_str().unwrap_or("queued");
            let is_interactive = r["interactive"].as_bool() == Some(true);
            let is_awaiting = st == "waiting" || awaiting_runs.contains(&rid);
            let tasks = r["tasks"].as_array().cloned().unwrap_or_default();
            let step_tasks: Vec<&Value> = tasks
                .iter()
                .filter(|tk| {
                    tk["kind"].as_str() != Some("coordinator")
                        && tk["step_id"].as_str() != Some("coordinator")
                })
                .collect();
            let done_n = step_tasks
                .iter()
                .filter(|tk| matches!(tk["status"].as_str(), Some("passed" | "completed")))
                .count();
            let total_n = step_tasks.len();

            let (icon, badge, col) = if is_interactive {
                ("◔", "INTERACTIVE", t.warning)
            } else if is_awaiting {
                ("◔", "AWAITING INPUT", t.warning)
            } else {
                match st {
                    "running" | "queued" => ("●", "running", t.accent),
                    "completed" => ("✓", "complete", t.success),
                    "failed" => ("✗", "failed", t.danger),
                    "cancelled" => ("⊘", "cancelled", t.muted),
                    _ => ("○", st, t.muted),
                }
            };

            let progress = format!("{done_n}/{total_n}");
            let name_budget = max_w.saturating_sub(3 + progress.len() + 1);
            let short_name: String = bname.chars().take(name_budget).collect();
            let pad = max_w.saturating_sub(3 + short_name.chars().count() + progress.len());

            let is_sel = sidebar_focused && run_idx == app.orch_sidebar_idx;
            if is_sel {
                lines.push(Line::from(Span::styled(
                    format!("▶{icon} {short_name}{}{progress}", " ".repeat(pad)),
                    Style::default()
                        .bg(t.select_bg)
                        .fg(t.select_fg)
                        .add_modifier(Modifier::BOLD),
                )));
            } else {
                lines.push(Line::from(vec![
                    Span::styled(format!(" {icon} "), Style::default().fg(col).add_modifier(Modifier::BOLD)),
                    Span::styled(
                        short_name,
                        Style::default().fg(t.text).add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(" ".repeat(pad)),
                    Span::styled(progress, Style::default().fg(t.muted)),
                ]));
            }
            let task_desc = r["task_summary"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let mut sub_spans = vec![
                Span::raw("   "),
                Span::styled(
                    badge,
                    Style::default().fg(col).add_modifier(if is_awaiting {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
                ),
            ];
            if let Some(td) = task_desc {
                let avail = max_w.saturating_sub(3 + badge.chars().count() + 3);
                if avail >= 3 {
                    let short_td: String = td.chars().take(avail).collect();
                    sub_spans.push(Span::styled(" · ", Style::default().fg(t.border_dim)));
                    sub_spans.push(Span::styled(short_td, Style::default().fg(t.muted)));
                }
            }
            lines.push(Line::from(sub_spans));

            let row_rect = Rect::new(list_area.x, list_area.y + y_off, list_area.width, 2);
            app.orch_sidebar_hitboxes.push((row_rect, run_idx, rid));
            y_off = y_off.saturating_add(2);
        }

        f.render_widget(Paragraph::new(lines), list_area);
    }

    f.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "Click -> Coord • ^b s Hide",
            Style::default().fg(t.border_dim),
        ))),
        chunks[2],
    );
}

/// Tab 2: SEPARATE Execution Graph Tab — Herdr-style Left Sidebar (Bundles & Tasks tree)
/// + Right 2D Visual Execution Graph / Live Agent Session Pane!
fn draw_graph_tab(f: &mut Frame, area: Rect, app: &mut TuiApp) {
    let sidebar_w = if area.width >= 100 {
        32
    } else if area.width >= 72 {
        26
    } else {
        22
    };
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(sidebar_w), Constraint::Min(30)])
        .split(area);

    // 1. Left Sidebar (Herdr-style Bundles -> Tasks tree + clickable Cancel/Delete controls)
    draw_graph_sidebar(f, cols[0], app);

    // 2. Right Main Area: Either Live Agent Session Pane OR Actual 2D Execution Graph!
    if app.graph_focus == GraphFocus::LiveAgentPane
        && let Some(seat_id) = app.open_agent_seat_id.clone()
    {
        draw_live_agent_session_pane(f, cols[1], app, &seat_id);
        return;
    }

    let t = app.theme;
    let anim_mode = app.settings["animation_mode"]
        .as_str()
        .unwrap_or("smooth")
        .to_string();
    app.graph_hitboxes = render_visual_graph(
        f,
        cols[1],
        app.graph.as_ref(),
        app.selected_node_idx,
        app.tick,
        &anim_mode,
        !app.nav_focused && app.graph_focus == GraphFocus::Canvas,
        !app.run_stack.is_empty(),
        t,
    );
}

fn draw_graph_sidebar(f: &mut Frame, area: Rect, app: &mut TuiApp) {
    let t = app.theme;
    app.sidebar_hitboxes.clear();
    app.sidebar_cancel_hitbox = None;
    app.sidebar_delete_hitbox = None;

    let sidebar_focused = !app.nav_focused && app.graph_focus == GraphFocus::Sidebar;
    let border_col = if sidebar_focused {
        t.accent
    } else {
        t.border_dim
    };
    let block = Block::default()
        .title(format!(" Bundles ({}) ", app.runs.len()))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_col));
    let inner = block.inner(area);
    f.render_widget(block, area);

    if inner.width < 6 || inner.height < 3 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(2)])
        .split(inner);
    let list_area = chunks[0];
    let footer_area = chunks[1];

    let entries = app.build_sidebar_entries();
    if entries.is_empty() {
        let empty = Paragraph::new(vec![
            Line::from(""),
            Line::from(Span::styled(" No bundle runs yet.", Style::default().fg(t.muted))),
            Line::from(Span::styled(" Press [n] or open", Style::default().fg(t.muted))),
            Line::from(Span::styled(" Catalog to launch.", Style::default().fg(t.muted))),
        ]);
        f.render_widget(empty, list_area);
    } else {
        if app.sidebar_selected_idx >= entries.len() {
            app.sidebar_selected_idx = entries.len() - 1;
        }
        let view_h = list_area.height as usize;
        if app.sidebar_selected_idx < app.sidebar_scroll {
            app.sidebar_scroll = app.sidebar_selected_idx;
        } else if app.sidebar_selected_idx >= app.sidebar_scroll + view_h {
            app.sidebar_scroll = app.sidebar_selected_idx + 1 - view_h;
        }

        let max_w = list_area.width as usize;
        let mut lines = Vec::with_capacity(view_h);
        for (vis_row, (idx, entry)) in entries
            .iter()
            .enumerate()
            .skip(app.sidebar_scroll)
            .take(view_h)
            .enumerate()
        {
            let row_rect = Rect::new(list_area.x, list_area.y + vis_row as u16, list_area.width, 1);
            app.sidebar_hitboxes.push((row_rect, entry.clone()));

            let is_cursor = sidebar_focused && idx == app.sidebar_selected_idx;
            match entry {
                SidebarEntry::Run {
                    run_id,
                    label,
                    status,
                    done_count,
                    total_count,
                    collapsed,
                    ..
                } => {
                    let is_active_run = app.selected_run_id.as_deref() == Some(run_id.as_str());
                    let fold = if *collapsed { "▶" } else { "▼" };
                    let (sym, st_col) = match status.as_str() {
                        "running" => ("●", t.accent),
                        "waiting" => ("◔", t.warning),
                        "completed" => ("✓", t.success),
                        "failed" => ("✗", t.danger),
                        "cancelled" => ("⊘", t.muted),
                        _ => ("○", t.muted),
                    };
                    let progress = if *total_count > 0 {
                        format!(" {done_count}/{total_count}")
                    } else {
                        String::new()
                    };
                    let prefix = format!("{fold} {sym} ");
                    let budget = max_w
                        .saturating_sub(prefix.chars().count() + progress.chars().count());
                    let truncated: String = label.chars().take(budget).collect();
                    let pad = max_w.saturating_sub(
                        prefix.chars().count()
                            + truncated.chars().count()
                            + progress.chars().count(),
                    );

                    if is_cursor {
                        lines.push(Line::from(Span::styled(
                            format!("{prefix}{truncated}{}{progress}", " ".repeat(pad)),
                            Style::default()
                                .bg(t.select_bg)
                                .fg(t.select_fg)
                                .add_modifier(Modifier::BOLD),
                        )));
                    } else {
                        let name_style = if is_active_run {
                            Style::default().fg(t.text).add_modifier(Modifier::BOLD)
                        } else {
                            Style::default().fg(t.text)
                        };
                        lines.push(Line::from(vec![
                            Span::styled(format!("{fold} "), Style::default().fg(t.muted)),
                            Span::styled(format!("{sym} "), Style::default().fg(st_col)),
                            Span::styled(truncated, name_style),
                            Span::raw(" ".repeat(pad)),
                            Span::styled(progress, Style::default().fg(t.muted)),
                        ]));
                    }
                }
                SidebarEntry::Task {
                    label,
                    status,
                    tool_icon,
                    seat_id,
                    is_last,
                    ..
                } => {
                    let is_open_seat = seat_id.is_some() && app.open_agent_seat_id == *seat_id;
                    let branch = if *is_last { " └─ " } else { " ├─ " };
                    let (sym, st_col) = match status.as_str() {
                        "running" => (tool_icon.as_deref().unwrap_or("●"), t.accent),
                        "waiting" => ("◔", t.warning),
                        "passed" | "completed" => ("✓", t.success),
                        "rejected" => ("↺", t.cycle),
                        "failed" => ("✗", t.danger),
                        "cancelled" => ("⊘", t.muted),
                        _ => ("○", t.muted),
                    };
                    let prefix = format!("{branch}{sym} ");
                    let budget = max_w.saturating_sub(prefix.chars().count());
                    let truncated: String = label.chars().take(budget).collect();
                    let pad = max_w.saturating_sub(prefix.chars().count() + truncated.chars().count());

                    if is_cursor {
                        lines.push(Line::from(Span::styled(
                            format!("{prefix}{truncated}{}", " ".repeat(pad)),
                            Style::default()
                                .bg(t.select_bg)
                                .fg(t.select_fg)
                                .add_modifier(Modifier::BOLD),
                        )));
                    } else if is_open_seat {
                        lines.push(Line::from(vec![
                            Span::styled(branch, Style::default().fg(t.border_dim)),
                            Span::styled(format!("{sym} "), Style::default().fg(st_col)),
                            Span::styled(
                                truncated,
                                Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
                            ),
                        ]));
                    } else {
                        lines.push(Line::from(vec![
                            Span::styled(branch, Style::default().fg(t.border_dim)),
                            Span::styled(format!("{sym} "), Style::default().fg(st_col)),
                            Span::styled(truncated, Style::default().fg(t.muted)),
                        ]));
                    }
                }
            }
        }
        f.render_widget(Paragraph::new(lines), list_area);
    }

    // Sidebar 2-line footer with clickable [x] Cancel and [d] Delete buttons
    let cancel_txt = "[x] Cancel";
    let sep_txt = "  ";
    let delete_txt = "[d] Delete";
    let cw = cancel_txt.chars().count() as u16;
    let sw = sep_txt.chars().count() as u16;
    let dw = delete_txt.chars().count() as u16;
    if footer_area.width >= cw + sw + dw {
        app.sidebar_cancel_hitbox = Some(Rect::new(footer_area.x, footer_area.y, cw, 1));
        app.sidebar_delete_hitbox =
            Some(Rect::new(footer_area.x + cw + sw, footer_area.y, dw, 1));
    }
    let footer_lines = vec![
        Line::from(vec![
            Span::styled(cancel_txt, Style::default().fg(t.warning)),
            Span::raw(sep_txt),
            Span::styled(delete_txt, Style::default().fg(t.danger)),
        ]),
        Line::from(Span::styled(
            "[Enter] Fold/Open  [→] Graph",
            Style::default().fg(t.muted),
        )),
    ];
    f.render_widget(Paragraph::new(footer_lines), footer_area);
}

fn draw_live_agent_session_pane(f: &mut Frame, area: Rect, app: &mut TuiApp, seat_id: &str) {
    let t = app.theme;
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(6)])
        .split(area);

    // Clickable action strip on top of the Live Agent Pane!
    let mut x = rows[0].x;
    let mut spans = Vec::new();
    let back_txt = " ◀ Graph [Esc] ";
    let bw = back_txt.chars().count() as u16;
    app.agent_back_hitbox = Some(Rect::new(x, rows[0].y, bw, 1));
    spans.push(Span::styled(
        back_txt,
        Style::default()
            .bg(t.select_bg)
            .fg(t.select_fg)
            .add_modifier(Modifier::BOLD),
    ));
    x = x.saturating_add(bw);

    let interactive_step = active_interactive_step_for_seat(app, seat_id);

    let seat_short = seat_id.rsplit(':').next().unwrap_or(seat_id);
    let label = format!(" Seat: {seat_short} │ ");
    spans.push(Span::styled(
        label.clone(),
        Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
    ));
    x = x.saturating_add(label.chars().count() as u16);

    if interactive_step.is_some() {
        let fin_txt = " ✓ Finish [^f] ";
        let fw = fin_txt.chars().count() as u16;
        app.agent_finish_hitbox = Some(Rect::new(x, rows[0].y, fw, 1));
        spans.push(Span::styled(
            fin_txt,
            Style::default()
                .bg(t.success)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD),
        ));
        x = x.saturating_add(fw + 1);
        spans.push(Span::raw(" "));
    }

    let toggle_txt = match app.agent_pane_view {
        AgentPaneView::LivePty => "[PTY ^t]",
        AgentPaneView::Transcript => "[Log ^t]",
        AgentPaneView::Traces => "[Traces ^t]",
    };
    let tw = toggle_txt.chars().count() as u16;
    app.agent_toggle_hitbox = Some(Rect::new(x, rows[0].y, tw, 1));
    spans.push(Span::styled(toggle_txt, Style::default().fg(t.text)));
    x = x.saturating_add(tw + 1);
    spans.push(Span::raw(" "));

    let takeover_txt = "[Restart ^o]";
    let ow = takeover_txt.chars().count() as u16;
    app.agent_takeover_hitbox = Some(Rect::new(x, rows[0].y, ow, 1));
    spans.push(Span::styled(
        takeover_txt,
        Style::default().fg(t.success).add_modifier(Modifier::BOLD),
    ));
    x = x.saturating_add(ow + 1);
    spans.push(Span::raw(" "));

    let swap_txt = "[Swap ^s]";
    let sw = swap_txt.chars().count() as u16;
    app.agent_swap_hitbox = Some(Rect::new(x, rows[0].y, sw, 1));
    spans.push(Span::styled(swap_txt, Style::default().fg(t.cycle)));
    x = x.saturating_add(sw + 1);
    spans.push(Span::raw(" "));

    let copy_txt = "[Copy ^b y]";
    let cyw = copy_txt.chars().count() as u16;
    app.agent_copy_hitbox = Some(Rect::new(x, rows[0].y, cyw, 1));
    spans.push(Span::styled(
        copy_txt,
        Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
    ));

    f.render_widget(Paragraph::new(Line::from(spans)), rows[0]);

    let pane_title = if let Some((_, ref step_id)) = interactive_step {
        format!(
            " Interactive Step '{step_id}': {seat_id} • Chat live, click [Finish Step ^f] when done "
        )
    } else {
        format!(" Live Agent Session: {seat_id} • [Drag/^b y] Copy ")
    };
    let block = Block::default()
        .title(pane_title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(if app.nav_focused {
            t.border_dim
        } else if interactive_step.is_some() {
            t.warning
        } else {
            t.accent
        }));
    let inner = block.inner(rows[1]);
    app.last_pty_inner_size = (inner.width.max(20), inner.height.max(8));

    match app.agent_pane_view {
        AgentPaneView::LivePty => {
            app.pty_inner_rect = Some(inner);
            let sel = match (app.pty_select_anchor, app.pty_select_end) {
                (Some(a), Some(b)) if a != b => Some((a, b)),
                _ => None,
            };
            render_pty_screen(
                f,
                rows[1],
                block,
                app.pty_snapshot.as_ref(),
                !app.nav_focused && app.pty_alive,
                sel,
                t,
            );
        }
        AgentPaneView::Transcript => {
            let mut lines = Vec::new();
            for entry in &app.agent_transcripts {
                let seq = entry["seq"].as_i64().unwrap_or(0);
                let role = entry["role"].as_str().unwrap_or("assistant");
                let ts = entry["timestamp"].as_str().unwrap_or("");
                let col = match role {
                    "assistant" => t.success,
                    "user" => t.accent,
                    "event" => t.cycle,
                    _ => t.warning,
                };
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("#{seq} [{role}] "),
                        Style::default().fg(col).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(ts, Style::default().fg(t.muted)),
                ]));
                for l in entry["content_text"].as_str().unwrap_or("").lines() {
                    lines.push(Line::from(format!("  {l}")));
                }
                lines.push(Line::from(""));
            }
            if lines.is_empty() {
                lines.push(Line::from(Span::styled(
                    "  No persisted transcript entries for this Seat yet.",
                    Style::default().fg(t.muted),
                )));
            }
            f.render_widget(
                Paragraph::new(lines)
                    .wrap(Wrap { trim: false })
                    .scroll((app.agent_scroll, 0))
                    .block(block),
                rows[1],
            );
        }
        AgentPaneView::Traces => {
            let mut lines: Vec<Line> = Vec::new();
            let seat_spans: Vec<&Value> = app
                .traces
                .iter()
                .filter(|tr| tr["seat_id"].as_str() == Some(seat_id))
                .collect();
            if seat_spans.is_empty() {
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    format!("  No local OTel spans recorded yet for seat '{seat_id}'."),
                    Style::default().fg(t.muted),
                )));
                lines.push(Line::from(Span::styled(
                    "  (Completed agent turns appear here with tokens, tools, model, and latency.)",
                    Style::default().fg(t.border_dim),
                )));
            } else {
                let total_in: u64 = seat_spans
                    .iter()
                    .filter_map(|s| s["input_tokens"].as_u64())
                    .sum();
                let total_out: u64 = seat_spans
                    .iter()
                    .filter_map(|s| s["output_tokens"].as_u64())
                    .sum();
                let total_lat: u64 = seat_spans
                    .iter()
                    .filter_map(|s| s["latency_ms"].as_u64())
                    .sum();
                let total_tools: u64 = seat_spans
                    .iter()
                    .filter_map(|s| s["attributes"]["tool_calls"].as_u64())
                    .sum();
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("  Seat Summary: {} span(s)  │  ", seat_spans.len()),
                        Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!(
                            "Tokens: {} in / {} out  │  Tools: {}  │  Latency: {}",
                            format_compact_tokens(total_in),
                            format_compact_tokens(total_out),
                            if total_tools > 0 {
                                total_tools.to_string()
                            } else {
                                "—".to_string()
                            },
                            format_duration_ms(total_lat)
                        ),
                        Style::default().fg(t.text),
                    ),
                ]));
                lines.push(Line::from(""));
                for tr in seat_spans {
                    let st = tr["status"].as_str().unwrap_or("ok");
                    let st_col = if st == "ok" { t.success } else { t.danger };
                    let name = tr["name"].as_str().unwrap_or("span");
                    let agent = tr["agent"].as_str().unwrap_or("-");
                    let lat = tr["latency_ms"].as_u64().unwrap_or(0);
                    let tin = tr["input_tokens"].as_u64().unwrap_or(0);
                    let tout = tr["output_tokens"].as_u64().unwrap_or(0);
                    let tools = tr["attributes"]["tool_calls"].as_u64().unwrap_or(0);
                    let model = tr["attributes"]["model"].as_str().unwrap_or("-");
                    let ts = tr["started_at"].as_str().unwrap_or("");
                    lines.push(Line::from(vec![
                        Span::styled(
                            format!("  [{st}] "),
                            Style::default().fg(st_col).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!("{name} "),
                            Style::default().fg(t.text).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!(
                                "({agent} / {model})  {}in/{}out  {}t  {}  ",
                                format_compact_tokens(tin),
                                format_compact_tokens(tout),
                                tools,
                                format_duration_ms(lat)
                            ),
                            Style::default().fg(t.accent),
                        ),
                        Span::styled(ts, Style::default().fg(t.muted)),
                    ]));
                    if let Some(tb) = tr["attributes"]["tool_breakdown"].as_object()
                        && !tb.is_empty()
                    {
                        let summary: Vec<String> = tb
                            .iter()
                            .map(|(k, v)| {
                                format!(
                                    "{} {k}:{}",
                                    tool_category_icon(k),
                                    v.as_u64().unwrap_or(0)
                                )
                            })
                            .collect();
                        lines.push(Line::from(Span::styled(
                            format!("       Tools: {}", summary.join("  ")),
                            Style::default().fg(t.cycle),
                        )));
                    }
                }
            }
            f.render_widget(
                Paragraph::new(lines)
                    .wrap(Wrap { trim: false })
                    .scroll((app.agent_scroll, 0))
                    .block(block),
                rows[1],
            );
        }
    }
}

/// Tab 3: Bundle Catalog (Blueprint summary + `[v]` full Spec YAML viewer + `[r]` Rename!).
fn draw_catalog_tab(f: &mut Frame, area: Rect, app: &mut TuiApp) {
    let t = app.theme;
    app.catalog_blueprint_hitbox = None;
    app.catalog_spec_hitbox = None;
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(36), Constraint::Percentage(64)])
        .split(area);

    let items: Vec<ListItem> = if app.bundles.is_empty() {
        vec![
            ListItem::new("  Catalog is empty."),
            ListItem::new("  Import a bundle: lattice bundle import <file-or-url>"),
            ListItem::new("  Or press [L] to load starter examples."),
        ]
    } else {
        app.bundles
            .iter()
            .map(|b| {
                let bid = b["bundle_id"].as_str().unwrap_or("");
                let ver = b["version"].as_str().unwrap_or("");
                let name = b["name"].as_str().unwrap_or("");
                let is_def = b["is_default"].as_bool().unwrap_or(false)
                    || app.settings["default_bundle"].as_str() == Some(bid);
                let mut title_spans = vec![Span::styled(
                    format!(" {name}"),
                    Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
                )];
                if is_def {
                    title_spans.push(Span::styled(
                        "  ★ DEFAULT",
                        Style::default().fg(t.warning).add_modifier(Modifier::BOLD),
                    ));
                }
                ListItem::new(vec![
                    Line::from(title_spans),
                    Line::from(Span::styled(
                        format!("   {bid}@{ver}"),
                        Style::default().fg(t.muted),
                    )),
                ])
            })
            .collect()
    };

    let mut state = ListState::default();
    if !app.bundles.is_empty() {
        state.select(Some(app.selected_bundle_idx.min(app.bundles.len() - 1)));
    }
    let list = List::new(items)
        .block(
            Block::default()
                .title(" Catalog ([Enter] Run [r] Rename [s] Default [d] Delete) ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(if app.nav_focused {
                    t.border_dim
                } else {
                    t.accent
                })),
        )
        .highlight_style(Style::default().bg(t.select_bg).fg(t.select_fg));
    f.render_stateful_widget(list, cols[0], &mut state);

    let right_rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(6)])
        .split(cols[1]);

    // Clickable sub-tab strip: [ Blueprint ]  [ Graph (g) ]  [ Spec YAML (v) ]
    app.catalog_blueprint_hitbox = None;
    app.catalog_graph_hitbox = None;
    app.catalog_spec_hitbox = None;
    let mut sx = right_rows[0].x.saturating_add(1);
    let bp_lbl = " Blueprint ";
    let gr_lbl = " Graph (g) ";
    let sp_lbl = " Spec YAML (v) ";
    let bp_w = bp_lbl.chars().count() as u16;
    let gr_w = gr_lbl.chars().count() as u16;
    let sp_w = sp_lbl.chars().count() as u16;
    app.catalog_blueprint_hitbox = Some(Rect::new(sx, right_rows[0].y, bp_w, 1));
    sx = sx.saturating_add(bp_w + 2);
    app.catalog_graph_hitbox = Some(Rect::new(sx, right_rows[0].y, gr_w, 1));
    sx = sx.saturating_add(gr_w + 2);
    app.catalog_spec_hitbox = Some(Rect::new(sx, right_rows[0].y, sp_w, 1));

    let pill_style = |active: bool| {
        if active {
            Style::default()
                .bg(t.accent)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(t.muted)
        }
    };
    let bp_style = pill_style(app.catalog_view == CatalogView::Blueprint);
    let gr_style = pill_style(app.catalog_view == CatalogView::GraphPreview);
    let sp_style = pill_style(app.catalog_view == CatalogView::SpecYaml);
    let scroll_hint = match app.catalog_view {
        CatalogView::SpecYaml => "  │  [PgUp/PgDn / Wheel] Scroll Spec",
        CatalogView::GraphPreview => "  │  2D Preview • [Enter] Launch • [g/v/Tab] View",
        CatalogView::Blueprint => "  │  [g] Graph Preview • [v] Spec YAML",
    };
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::raw(" "),
            Span::styled(bp_lbl, bp_style),
            Span::raw("  "),
            Span::styled(gr_lbl, gr_style),
            Span::raw("  "),
            Span::styled(sp_lbl, sp_style),
            Span::styled(scroll_hint, Style::default().fg(t.border_dim)),
        ])),
        right_rows[0],
    );

    if app.catalog_view == CatalogView::GraphPreview {
        let preview_graph = app
            .selected_bundle_detail
            .as_ref()
            .and_then(synthesize_preview_graph);
        let _ = render_visual_graph(
            f,
            right_rows[1],
            preview_graph.as_ref(),
            usize::MAX,
            0,
            "off",
            false,
            false,
            t,
        );
        return;
    }

    if app.catalog_view == CatalogView::SpecYaml {
        let mut yaml_lines: Vec<Line> = Vec::new();
        if let Some(yaml_src) = app
            .selected_bundle_detail
            .as_ref()
            .and_then(|d| d["source_yaml"].as_str())
        {
            for (idx, raw_line) in yaml_src.lines().enumerate() {
                let lno = format!("{:>3} │ ", idx + 1);
                let trimmed = raw_line.trim_start();
                let line_style = if trimmed.starts_with('#') {
                    Style::default().fg(t.muted)
                } else if !raw_line.starts_with(' ') && raw_line.contains(':') {
                    Style::default().fg(t.warning).add_modifier(Modifier::BOLD)
                } else if trimmed.starts_with("instructions:")
                    || trimmed.starts_with("completion_criteria:")
                    || trimmed.starts_with("harness:")
                    || trimmed.starts_with("model:")
                    || trimmed.starts_with("reasoning_effort:")
                    || trimmed.starts_with("delegates:")
                {
                    Style::default().fg(t.success).add_modifier(Modifier::BOLD)
                } else if let Some((k, v)) = raw_line.split_once(':')
                    && !trimmed.starts_with("- ")
                {
                    yaml_lines.push(Line::from(vec![
                        Span::styled(lno, Style::default().fg(t.border_dim)),
                        Span::styled(format!("{k}:"), Style::default().fg(t.accent)),
                        Span::styled(v.to_string(), Style::default().fg(t.text)),
                    ]));
                    continue;
                } else {
                    Style::default().fg(t.text)
                };
                yaml_lines.push(Line::from(vec![
                    Span::styled(lno, Style::default().fg(t.border_dim)),
                    Span::styled(raw_line.to_string(), line_style),
                ]));
            }
        } else if let Some(def) = app
            .selected_bundle_detail
            .as_ref()
            .and_then(|d| d.get("definition"))
        {
            let pretty = serde_json::to_string_pretty(def).unwrap_or_default();
            for (idx, raw_line) in pretty.lines().enumerate() {
                yaml_lines.push(Line::from(vec![
                    Span::styled(
                        format!("{:>3} │ ", idx + 1),
                        Style::default().fg(t.border_dim),
                    ),
                    Span::styled(raw_line.to_string(), Style::default().fg(t.text)),
                ]));
            }
        } else {
            yaml_lines.push(Line::from(Span::styled(
                "  Select a bundle to inspect its full specification YAML.",
                Style::default().fg(t.muted),
            )));
        }

        let title = if let Some(b) = app.bundles.get(app.selected_bundle_idx) {
            format!(
                " Bundle Spec YAML: {}@{} (line +{}) ",
                b["bundle_id"].as_str().unwrap_or(""),
                b["version"].as_str().unwrap_or(""),
                app.catalog_spec_scroll + 1
            )
        } else {
            " Bundle Spec YAML ".to_string()
        };
        f.render_widget(
            Paragraph::new(yaml_lines)
                .scroll((app.catalog_spec_scroll, 0))
                .block(
                    Block::default()
                        .title(title)
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(t.accent)),
                ),
            right_rows[1],
        );
        return;
    }

    let mut lines: Vec<Line> = Vec::new();
    if let Some(b) = app.bundles.get(app.selected_bundle_idx) {
        lines.push(Line::from(Span::styled(
            format!(
                "{}  ({}@{})",
                b["name"].as_str().unwrap_or(""),
                b["bundle_id"].as_str().unwrap_or(""),
                b["version"].as_str().unwrap_or(""),
            ),
            Style::default().fg(t.warning).add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(""));
        lines.push(Line::from(format!(
            "Description: {}",
            b["description"].as_str().unwrap_or("")
        )));
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Invocation Criteria:",
            Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(format!(
            "  {}",
            b["invocation_criteria"].as_str().unwrap_or("").trim()
        )));

        if let Some(tags) = b["tags"].as_array() {
            let tstr: Vec<&str> = tags.iter().filter_map(|tg| tg.as_str()).collect();
            lines.push(Line::from(""));
            lines.push(Line::from(format!("Tags: {}", tstr.join(", "))));
        }

        if let Some(def) = app
            .selected_bundle_detail
            .as_ref()
            .and_then(|d| d.get("definition"))
        {
            if let Some(roles) = def["roles"].as_object() {
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    "Roles (Harness / Model / Effort):",
                    Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
                )));
                for (rname, rdef) in roles {
                    let h = rdef["harness"].as_str().unwrap_or("codex");
                    let m = rdef["model"].as_str().unwrap_or("default");
                    let effort = rdef["reasoning_effort"]
                        .as_str()
                        .map(|e| format!(" ({e})"))
                        .unwrap_or_default();
                    let fs_perm = rdef["permissions"]["filesystem"]
                        .as_str()
                        .unwrap_or("read_only");
                    let del_summary = rdef
                        .get("delegates")
                        .and_then(|v| v.as_object())
                        .filter(|d| !d.is_empty())
                        .map(|d| {
                            let parts: Vec<String> = d
                                .iter()
                                .map(|(dr, cfg)| {
                                    let mp = cfg
                                        .get("max_parallel")
                                        .and_then(|v| v.as_u64())
                                        .unwrap_or(4);
                                    format!("{dr}×{mp}")
                                })
                                .collect();
                            format!("  delegates=[{}]", parts.join(", "))
                        })
                        .unwrap_or_default();
                    lines.push(Line::from(format!(
                        "  • {rname:<11} {h} · {m}{effort}  [{fs_perm}]{del_summary}"
                    )));
                }
            }
            if let Some(steps) = def["graph"]["steps"].as_object() {
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    format!(
                        "Graph Steps (entry={}):",
                        def["graph"]["entry"].as_str().unwrap_or("")
                    ),
                    Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
                )));
                for (sid, sdef) in steps {
                    let kind = sdef["kind"].as_str().unwrap_or("agent");
                    lines.push(Line::from(format!("  • {sid:<18} <{kind}>")));
                }
            }
        }

        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "[Enter] Launch • [g] Graph • [v] Spec YAML • [s] Default • [r] Rename • [d] Delete",
            Style::default().fg(t.success),
        )));
    }

    f.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(
                Block::default()
                    .title(" Bundle Blueprint ")
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(t.border_dim)),
            ),
        right_rows[1],
    );
}

/// Builds a static preview `BundleGraphSnapshot` JSON directly from a registered bundle's
/// canonical `definition` so Catalog `[g]` renders the exact 2D execution topology before launch.
fn synthesize_preview_graph(detail: &Value) -> Option<Value> {
    let def = detail.get("definition")?;
    let graph = def.get("graph")?;
    let entry = graph["entry"].as_str().unwrap_or("").to_string();
    let steps = graph["steps"].as_object()?;
    let bundle_id = def["metadata"]["id"]
        .as_str()
        .or_else(|| detail["bundle_id"].as_str())
        .unwrap_or("bundle");
    let bundle_ver = def["metadata"]["version"]
        .as_str()
        .or_else(|| detail["version"].as_str())
        .unwrap_or("1.0.0");

    let mut nodes: Vec<Value> = Vec::new();
    let mut edges: Vec<Value> = Vec::new();
    let mut cycle_guards: Vec<Value> = Vec::new();

    for (sid, sdef) in steps {
        let kind = sdef["kind"].as_str().unwrap_or("agent");
        let seat = sdef["seat"].as_str().map(String::from);
        // Always push the top-level step node (required by render_visual_graph for parallel fork/join!)
        nodes.push(json!({
            "step_id": sid,
            "branch_id": "",
            "kind": kind,
            "status": "pending",
            "seat_id": seat,
            "child_run_id": Value::Null,
            "attempt_count": 0,
        }));
        if kind == "parallel"
            && let Some(branches) = sdef.get("branches").and_then(|v| v.as_object())
        {
            for (bid, bdef) in branches {
                let bkind = bdef["kind"].as_str().unwrap_or("agent");
                let bseat = bdef["seat"].as_str().map(String::from);
                nodes.push(json!({
                    "step_id": sid,
                    "branch_id": bid,
                    "kind": bkind,
                    "status": "pending",
                    "seat_id": bseat,
                    "child_run_id": Value::Null,
                    "attempt_count": 0,
                }));
            }
        }

        if let Some(trans) = sdef.get("transitions").and_then(|v| v.as_object()) {
            for (trigger, target_val) in trans {
                let (to_step, max_iter, on_exh) = match target_val {
                    Value::String(s) => (s.clone(), None, None),
                    Value::Object(m) => {
                        let t = m
                            .get("target")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let mi = m.get("max_iterations").and_then(|v| v.as_i64());
                        let oe = m.get("on_exhausted").and_then(|v| v.as_str()).map(String::from);
                        (t, mi, oe)
                    }
                    _ => continue,
                };
                if to_step.is_empty() || to_step.starts_with('$') {
                    continue;
                }
                let is_cycle = max_iter.is_some();
                edges.push(json!({
                    "from_step_id": sid,
                    "trigger": trigger,
                    "to_step_id": to_step,
                    "is_cycle": is_cycle,
                }));
                if let Some(mi) = max_iter {
                    cycle_guards.push(json!({
                        "source_step_id": sid,
                        "trigger": trigger,
                        "target_step_id": to_step,
                        "iterations": 0,
                        "max_iterations": mi,
                        "on_exhausted": on_exh.unwrap_or_else(|| "$escalate".to_string()),
                    }));
                }
            }
        }
    }

    Some(json!({
        "run_id": "preview",
        "bundle_id": bundle_id,
        "bundle_version": bundle_ver,
        "run_status": "preview",
        "entry_step_id": entry,
        "nodes": nodes,
        "edges": edges,
        "cycle_guards": cycle_guards,
    }))
}

struct BundleMetricRow {
    bundle_id: String,
    bundle_name: String,
    run_ids: HashSet<String>,
    active_runs: usize,
    failed_runs: usize,
    agent_turns: usize,
    ok_turns: usize,
    input_tokens: u64,
    output_tokens: u64,
    cached_input_tokens: u64,
    tool_calls: u64,
    total_latency_ms: u64,
    max_latency_ms: u64,
    wall_latency_sum_ms: u64,
    wall_latency_count: usize,
    cost_usd: Option<f64>,
}

impl BundleMetricRow {
    fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    fn avg_latency_ms(&self) -> u64 {
        if self.wall_latency_count > 0 {
            self.wall_latency_sum_ms / self.wall_latency_count as u64
        } else if self.agent_turns > 0 {
            self.total_latency_ms / self.agent_turns as u64
        } else {
            0
        }
    }
}

struct RunMetricRow {
    run_id: String,
    bundle_name: String,
    task_summary: String,
    created_at: String,
    date_key: String,
    time_hhmm: String,
    status: String,
    agent_turns: usize,
    input_tokens: u64,
    output_tokens: u64,
    tool_calls: u64,
    total_latency_ms: u64,
    wall_latency_ms: Option<u64>,
}

impl RunMetricRow {
    fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    fn display_latency_ms(&self) -> u64 {
        if let Some(w) = self.wall_latency_ms {
            w
        } else if self.agent_turns > 0 {
            self.total_latency_ms / self.agent_turns as u64
        } else {
            0
        }
    }

    fn label_with_task(&self) -> String {
        if self.task_summary.is_empty() {
            self.bundle_name.clone()
        } else {
            format!("{} · {}", self.bundle_name, self.task_summary)
        }
    }
}

fn split_rfc3339_date_time(ts: &str) -> (String, String) {
    // Expects e.g. "2026-12-11T17:18:43Z" -> ("2026-12-11", "17:18")
    if let Some((d, rest)) = ts.split_once('T') {
        let hhmm: String = rest.chars().take(5).collect();
        (d.to_string(), hhmm)
    } else if ts.len() >= 10 {
        (ts[..10].to_string(), "--:--".to_string())
    } else {
        ("Unknown".to_string(), "--:--".to_string())
    }
}

struct AgentSpanRow {
    run_id: String,
    run_time_hhmm: String,
    bundle_name: String,
    task_summary: String,
    step_label: String,
    agent: String,
    model: Option<String>,
    status: String,
    input_tokens: u64,
    output_tokens: u64,
    tool_calls: u64,
    latency_ms: u64,
    started_at: String,
}

impl AgentSpanRow {
    fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }
}

struct MetricsDashboardData {
    runs: Vec<RunMetricRow>,
    bundles: Vec<BundleMetricRow>,
    scope_label: String,
    selected_run_id: Option<String>,
    total_in: u64,
    total_out: u64,
    total_cached: u64,
    total_tools: u64,
    tool_breakdown: Vec<(String, u64)>,
    harness_tokens: Vec<(String, u64, usize)>,
    avg_latency_ms: u64,
    max_latency_ms: u64,
    p95_latency_ms: u64,
    run_count: usize,
    active_runs: usize,
    agent_turns: usize,
    ok_turns: usize,
    cost_usd: Option<f64>,
    live_tasks: Vec<(String, String, String)>,
    ledger: Vec<AgentSpanRow>,
}

fn format_compact_tokens(n: u64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.2}B", n as f64 / 1_000_000_000.0)
    } else if n >= 1_000_000 {
        format!("{:.2}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn format_duration_ms(ms: u64) -> String {
    if ms >= 3_600_000 {
        let h = ms / 3_600_000;
        let m = (ms % 3_600_000) / 60_000;
        format!("{h}h {m:02}m")
    } else if ms >= 60_000 {
        let m = ms / 60_000;
        let s = (ms % 60_000) / 1_000;
        format!("{m}m {s:02}s")
    } else if ms >= 1_000 {
        format!("{:.1}s", ms as f64 / 1_000.0)
    } else {
        format!("{ms}ms")
    }
}

fn tool_category_icon(kind: &str) -> &'static str {
    match kind {
        "bash" | "shell" => "⚙",
        "search" | "grep" | "glob" => "◎",
        "read" | "view" => "≡",
        "edit" | "write" => "✎",
        "mcp" => "✦",
        "lattice" => "◈",
        _ => "•",
    }
}

fn compact_model_label(model: &str) -> String {
    let base = model.rsplit('/').next().unwrap_or(model);
    let base = base.rsplit('.').next().unwrap_or(base);
    base.strip_prefix("gemini-4-")
        .or_else(|| base.strip_prefix("claude-"))
        .unwrap_or(base)
        .to_string()
}

fn unicode_bar(val: u64, max: u64, width: usize) -> (String, String) {
    if width == 0 {
        return (String::new(), String::new());
    }
    let filled = if max == 0 || val == 0 {
        0
    } else {
        (((val as f64 / max as f64) * width as f64).round() as usize).clamp(1, width)
    };
    ("█".repeat(filled), "░".repeat(width - filled))
}

fn resolve_bundle_display_name(app: &TuiApp, bundle_id: &str) -> String {
    if let Some(b) = app
        .bundles
        .iter()
        .find(|b| b["bundle_id"].as_str() == Some(bundle_id))
        && let Some(nm) = b["name"].as_str().filter(|s| !s.is_empty())
    {
        return nm.to_string();
    }
    if let Some(r) = app
        .runs
        .iter()
        .find(|r| r["bundle_id"].as_str() == Some(bundle_id))
        && let Some(nm) = r["bundle_name"].as_str().filter(|s| !s.is_empty())
    {
        return nm.to_string();
    }
    bundle_id
        .strip_prefix("user.")
        .or_else(|| bundle_id.strip_prefix("lattice."))
        .unwrap_or(bundle_id)
        .to_string()
}

fn compute_metrics_dashboard(app: &TuiApp) -> MetricsDashboardData {
    let mut bundle_map: BTreeMap<String, BundleMetricRow> = BTreeMap::new();
    let mut run_map: HashMap<String, RunMetricRow> = HashMap::new();

    // Seed from known runs (captures created_at timestamp + 1-2 word task_summary + live status)
    for r in &app.runs {
        let bid = r["bundle_id"].as_str().unwrap_or("unknown").to_string();
        let rid = r["run_id"].as_str().unwrap_or("").to_string();
        let st = r["status"].as_str().unwrap_or("completed").to_string();
        let bname = resolve_bundle_display_name(app, &bid);
        let task_summary = r["task_summary"]
            .as_str()
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        let created_at = r["created_at"].as_str().unwrap_or("").to_string();
        let (date_key, time_hhmm) = split_rfc3339_date_time(&created_at);

        if !rid.is_empty() {
            run_map.insert(
                rid.clone(),
                RunMetricRow {
                    run_id: rid.clone(),
                    bundle_name: bname.clone(),
                    task_summary,
                    created_at,
                    date_key,
                    time_hhmm,
                    status: st.clone(),
                    agent_turns: 0,
                    input_tokens: 0,
                    output_tokens: 0,
                    tool_calls: 0,
                    total_latency_ms: 0,
                    wall_latency_ms: None,
                },
            );
        }

        let row = bundle_map.entry(bid.clone()).or_insert_with(|| BundleMetricRow {
            bundle_name: bname,
            bundle_id: bid,
            run_ids: HashSet::new(),
            active_runs: 0,
            failed_runs: 0,
            agent_turns: 0,
            ok_turns: 0,
            input_tokens: 0,
            output_tokens: 0,
            cached_input_tokens: 0,
            tool_calls: 0,
            total_latency_ms: 0,
            max_latency_ms: 0,
            wall_latency_sum_ms: 0,
            wall_latency_count: 0,
            cost_usd: None,
        });
        if !rid.is_empty() {
            row.run_ids.insert(rid);
        }
        if matches!(st.as_str(), "running" | "queued" | "waiting") {
            row.active_runs += 1;
        } else if st == "failed" {
            row.failed_runs += 1;
        }
    }

    // Fold all persisted traces into per-bundle AND per-run aggregates
    for tr in &app.traces {
        let bid = tr["bundle_id"].as_str().unwrap_or("unknown").to_string();
        let rid = tr["run_id"].as_str().unwrap_or("").to_string();
        let kind = tr["kind"].as_str().unwrap_or("");
        let bname = resolve_bundle_display_name(app, &bid);
        let started_at = tr["started_at"].as_str().unwrap_or("").to_string();
        let lat = tr["latency_ms"].as_u64().unwrap_or(0);

        if !rid.is_empty() {
            let rrow = run_map.entry(rid.clone()).or_insert_with(|| {
                let (date_key, time_hhmm) = split_rfc3339_date_time(&started_at);
                RunMetricRow {
                    run_id: rid.clone(),
                    bundle_name: bname.clone(),
                    task_summary: String::new(),
                    created_at: started_at.clone(),
                    date_key,
                    time_hhmm,
                    status: "completed".to_string(),
                    agent_turns: 0,
                    input_tokens: 0,
                    output_tokens: 0,
                    tool_calls: 0,
                    total_latency_ms: 0,
                    wall_latency_ms: None,
                }
            });
            if rrow.created_at.is_empty() && !started_at.is_empty() {
                let (dk, hh) = split_rfc3339_date_time(&started_at);
                rrow.created_at = started_at.clone();
                rrow.date_key = dk;
                rrow.time_hhmm = hh;
            }
            if kind == "bundle" {
                rrow.wall_latency_ms = Some(lat);
            } else if kind == "agent" {
                rrow.agent_turns += 1;
                rrow.input_tokens = rrow
                    .input_tokens
                    .saturating_add(tr["input_tokens"].as_u64().unwrap_or(0));
                rrow.output_tokens = rrow
                    .output_tokens
                    .saturating_add(tr["output_tokens"].as_u64().unwrap_or(0));
                rrow.tool_calls = rrow
                    .tool_calls
                    .saturating_add(tr["attributes"]["tool_calls"].as_u64().unwrap_or(0));
                rrow.total_latency_ms = rrow.total_latency_ms.saturating_add(lat);
            }
        }

        let row = bundle_map.entry(bid.clone()).or_insert_with(|| BundleMetricRow {
            bundle_name: bname,
            bundle_id: bid,
            run_ids: HashSet::new(),
            active_runs: 0,
            failed_runs: 0,
            agent_turns: 0,
            ok_turns: 0,
            input_tokens: 0,
            output_tokens: 0,
            cached_input_tokens: 0,
            tool_calls: 0,
            total_latency_ms: 0,
            max_latency_ms: 0,
            wall_latency_sum_ms: 0,
            wall_latency_count: 0,
            cost_usd: None,
        });
        if !rid.is_empty() {
            row.run_ids.insert(rid);
        }
        if kind == "bundle" {
            row.wall_latency_sum_ms = row.wall_latency_sum_ms.saturating_add(lat);
            row.wall_latency_count += 1;
            continue;
        }
        if kind != "agent" {
            continue;
        }
        row.agent_turns += 1;
        if tr["status"].as_str() == Some("ok") {
            row.ok_turns += 1;
        }
        row.input_tokens = row
            .input_tokens
            .saturating_add(tr["input_tokens"].as_u64().unwrap_or(0));
        row.output_tokens = row
            .output_tokens
            .saturating_add(tr["output_tokens"].as_u64().unwrap_or(0));
        row.cached_input_tokens = row
            .cached_input_tokens
            .saturating_add(tr["attributes"]["cached_input_tokens"].as_u64().unwrap_or(0));
        row.tool_calls = row
            .tool_calls
            .saturating_add(tr["attributes"]["tool_calls"].as_u64().unwrap_or(0));
        row.total_latency_ms = row.total_latency_ms.saturating_add(lat);
        row.max_latency_ms = row.max_latency_ms.max(lat);
        if let Some(c) = tr["cost_usd"].as_f64() {
            row.cost_usd = Some(row.cost_usd.unwrap_or(0.0) + c);
        }
    }

    // Always order timestamp-grouped runs newest-first (created_at DESC)
    let mut runs: Vec<RunMetricRow> = run_map.into_values().collect();
    runs.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| b.run_id.cmp(&a.run_id))
    });

    // Quick lookup for run metadata when building ledger rows
    let run_meta: HashMap<String, (String, String)> = runs
        .iter()
        .map(|r| (r.run_id.clone(), (r.time_hhmm.clone(), r.task_summary.clone())))
        .collect();

    let mut bundles: Vec<BundleMetricRow> = bundle_map.into_values().collect();
    match app.metrics_sort {
        MetricsSort::Tokens => {
            bundles.sort_by(|a, b| b.total_tokens().cmp(&a.total_tokens()));
        }
        MetricsSort::Latency => {
            bundles.sort_by(|a, b| b.max_latency_ms.cmp(&a.max_latency_ms));
        }
        MetricsSort::ToolCalls => {
            bundles.sort_by(|a, b| b.tool_calls.cmp(&a.tool_calls));
        }
        MetricsSort::Recent => {
            bundles.sort_by(|a, b| {
                b.active_runs
                    .cmp(&a.active_runs)
                    .then(b.total_tokens().cmp(&a.total_tokens()))
            });
        }
    }

    let (selected_run_id, selected_bundle_id, scope_label) = match app.metrics_group_by {
        MetricsGroupBy::ByRun => {
            if app.metrics_bundle_idx > 0
                && let Some(r) = runs.get(app.metrics_bundle_idx - 1)
            {
                let lbl = format!("{} · {}", r.time_hhmm, r.label_with_task());
                (Some(r.run_id.clone()), None, lbl)
            } else {
                (None, None, "All Runs".to_string())
            }
        }
        MetricsGroupBy::ByBundle => {
            if app.metrics_bundle_idx > 0
                && let Some(b) = bundles.get(app.metrics_bundle_idx - 1)
            {
                (None, Some(b.bundle_id.clone()), b.bundle_name.clone())
            } else {
                (None, None, "All Bundles".to_string())
            }
        }
    };

    let mut total_in = 0u64;
    let mut total_out = 0u64;
    let mut total_cached = 0u64;
    let mut total_tools = 0u64;
    let mut tool_map: HashMap<String, u64> = HashMap::new();
    let mut harness_map: HashMap<String, (u64, usize)> = HashMap::new();
    let mut latencies: Vec<u64> = Vec::new();
    let mut scoped_runs: HashSet<String> = HashSet::new();
    let mut active_runs = 0usize;
    let mut agent_turns = 0usize;
    let mut ok_turns = 0usize;
    let mut cost_sum = 0.0f64;
    let mut any_cost = false;
    let mut ledger: Vec<AgentSpanRow> = Vec::new();
    let mut live_tasks: Vec<(String, String, String)> = Vec::new();

    for r in &app.runs {
        let bid = r["bundle_id"].as_str().unwrap_or("unknown");
        let rid = r["run_id"].as_str().unwrap_or("");
        if let Some(ref f_rid) = selected_run_id
            && rid != f_rid
        {
            continue;
        }
        if let Some(ref f_bid) = selected_bundle_id
            && bid != f_bid
        {
            continue;
        }
        if !rid.is_empty() {
            scoped_runs.insert(rid.to_string());
        }
        let st = r["status"].as_str().unwrap_or("");
        if matches!(st, "running" | "queued" | "waiting") {
            active_runs += 1;
            let bname = resolve_bundle_display_name(app, bid);
            let ts = r["task_summary"].as_str().map(str::trim).unwrap_or("");
            let full_bname = if ts.is_empty() {
                bname
            } else {
                format!("{bname} · {ts}")
            };
            if let Some(tasks) = r["tasks"].as_array() {
                for tk in tasks {
                    if tk["status"].as_str() == Some("running")
                        && tk["kind"].as_str() != Some("coordinator")
                    {
                        let step_lbl = tk["label"]
                            .as_str()
                            .or_else(|| tk["step_id"].as_str())
                            .unwrap_or("step")
                            .to_string();
                        let t_icon = tk["active_tool_icon"].as_str().unwrap_or("●");
                        let t_name = tk["active_tool"].as_str().unwrap_or("running");
                        live_tasks.push((full_bname.clone(), step_lbl, format!("{t_icon} {t_name}")));
                    }
                }
            }
        }
    }

    for tr in &app.traces {
        if tr["kind"].as_str() != Some("agent") {
            continue;
        }
        let bid = tr["bundle_id"].as_str().unwrap_or("unknown").to_string();
        let rid = tr["run_id"].as_str().unwrap_or("").to_string();
        if let Some(ref f_rid) = selected_run_id
            && &rid != f_rid
        {
            continue;
        }
        if let Some(ref f_bid) = selected_bundle_id
            && &bid != f_bid
        {
            continue;
        }
        if !rid.is_empty() {
            scoped_runs.insert(rid.clone());
        }
        let tin = tr["input_tokens"].as_u64().unwrap_or(0);
        let tout = tr["output_tokens"].as_u64().unwrap_or(0);
        let lat = tr["latency_ms"].as_u64().unwrap_or(0);
        let attrs = &tr["attributes"];
        let cached = attrs["cached_input_tokens"].as_u64().unwrap_or(0);
        let tools = attrs["tool_calls"].as_u64().unwrap_or(0);
        let status = tr["status"].as_str().unwrap_or("ok").to_string();
        let agent = tr["agent"].as_str().unwrap_or("-").to_string();
        let model = attrs["model"].as_str().map(String::from);

        agent_turns += 1;
        if status == "ok" {
            ok_turns += 1;
        }
        total_in = total_in.saturating_add(tin);
        total_out = total_out.saturating_add(tout);
        total_cached = total_cached.saturating_add(cached);
        total_tools = total_tools.saturating_add(tools);
        latencies.push(lat);
        if let Some(c) = tr["cost_usd"].as_f64() {
            cost_sum += c;
            any_cost = true;
        }
        if let Some(tb) = attrs["tool_breakdown"].as_object() {
            for (k, v) in tb {
                *tool_map.entry(k.clone()).or_insert(0) += v.as_u64().unwrap_or(0);
            }
        }
        let hkey = match &model {
            Some(m) if !m.is_empty() => format!("{agent}/{}", compact_model_label(m)),
            _ => agent.clone(),
        };
        let he = harness_map.entry(hkey).or_insert((0, 0));
        he.0 = he.0.saturating_add(tin.saturating_add(tout));
        he.1 += 1;

        let step_id = attrs["step_id"].as_str().unwrap_or("step");
        let branch_id = attrs["branch_id"].as_str().unwrap_or("");
        let role = attrs["role"].as_str().unwrap_or("");
        let step_label = if !branch_id.is_empty() {
            format!("{step_id}.{branch_id}")
        } else if !role.is_empty() && role != step_id {
            format!("{step_id} · {role}")
        } else {
            step_id.to_string()
        };
        let started_at = tr["started_at"].as_str().unwrap_or("").to_string();
        let (run_time_hhmm, task_summary) = run_meta
            .get(&rid)
            .cloned()
            .unwrap_or_else(|| (split_rfc3339_date_time(&started_at).1, String::new()));

        ledger.push(AgentSpanRow {
            run_id: rid,
            run_time_hhmm,
            bundle_name: resolve_bundle_display_name(app, &bid),
            task_summary,
            step_label,
            agent,
            model,
            status,
            input_tokens: tin,
            output_tokens: tout,
            tool_calls: tools,
            latency_ms: lat,
            started_at,
        });
    }

    match app.metrics_sort {
        MetricsSort::Tokens => ledger.sort_by(|a, b| b.total_tokens().cmp(&a.total_tokens())),
        MetricsSort::Latency => ledger.sort_by(|a, b| b.latency_ms.cmp(&a.latency_ms)),
        MetricsSort::ToolCalls => ledger.sort_by(|a, b| b.tool_calls.cmp(&a.tool_calls)),
        MetricsSort::Recent => ledger.sort_by(|a, b| b.started_at.cmp(&a.started_at)),
    }

    let avg_latency_ms = if !latencies.is_empty() {
        latencies.iter().sum::<u64>() / latencies.len() as u64
    } else {
        0
    };
    latencies.sort_unstable();
    let max_latency_ms = latencies.last().copied().unwrap_or(0);
    let p95_latency_ms = if latencies.is_empty() {
        0
    } else {
        let idx = ((latencies.len() as f64 * 0.95).ceil() as usize)
            .saturating_sub(1)
            .min(latencies.len() - 1);
        latencies[idx]
    };

    let mut tool_breakdown: Vec<(String, u64)> = tool_map.into_iter().collect();
    tool_breakdown.sort_by(|a, b| b.1.cmp(&a.1));

    let mut harness_tokens: Vec<(String, u64, usize)> = harness_map
        .into_iter()
        .map(|(k, (tok, n))| (k, tok, n))
        .collect();
    harness_tokens.sort_by(|a, b| b.1.cmp(&a.1));

    MetricsDashboardData {
        runs,
        bundles,
        scope_label,
        selected_run_id,
        total_in,
        total_out,
        total_cached,
        total_tools,
        tool_breakdown,
        harness_tokens,
        avg_latency_ms,
        max_latency_ms,
        p95_latency_ms,
        run_count: scoped_runs.len(),
        active_runs,
        agent_turns,
        ok_turns,
        cost_usd: if any_cost { Some(cost_sum) } else { None },
        live_tasks,
        ledger,
    }
}

fn format_metrics_markdown_report(app: &TuiApp) -> String {
    let d = compute_metrics_dashboard(app);
    let mut out = String::new();
    out.push_str(&format!("# Lattice Metrics Report — {}\n\n", d.scope_label));
    out.push_str(&format!(
        "- **Total Tokens:** {} (In: {}, Out: {})\n",
        format_compact_tokens(d.total_in + d.total_out),
        format_compact_tokens(d.total_in),
        format_compact_tokens(d.total_out),
    ));
    out.push_str(&format!("- **Tool Calls:** {}\n", d.tool_calls_label()));
    out.push_str(&format!(
        "- **Latency:** Avg {} · P95 {} · Max {}\n",
        format_duration_ms(d.avg_latency_ms),
        format_duration_ms(d.p95_latency_ms),
        format_duration_ms(d.max_latency_ms),
    ));
    out.push_str(&format!(
        "- **Runs / Turns:** {} runs ({} active) · {}/{} turns ok\n\n",
        d.run_count, d.active_runs, d.ok_turns, d.agent_turns
    ));
    out.push_str("## Runs by Timestamp\n| Date / Time | Bundle · Task | Status | Turns | Input | Output | Tools | Latency |\n|---|---|---|---:|---:|---:|---:|---:|\n");
    for r in &d.runs {
        out.push_str(&format!(
            "| {} {} | {} | {} | {} | {} | {} | {} | {} |\n",
            r.date_key,
            r.time_hhmm,
            r.label_with_task(),
            r.status,
            r.agent_turns,
            format_compact_tokens(r.input_tokens),
            format_compact_tokens(r.output_tokens),
            r.tool_calls,
            format_duration_ms(r.display_latency_ms()),
        ));
    }
    out.push_str("\n## Agent Spans\n| Status | Time | Bundle · Task | Step / Role | Harness | In / Out | Tools | Latency |\n|---|---|---|---|---|---:|---:|---:|\n");
    for row in d.ledger.iter().take(40) {
        let bt = if row.task_summary.is_empty() {
            row.bundle_name.clone()
        } else {
            format!("{} · {}", row.bundle_name, row.task_summary)
        };
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} / {} | {} | {} |\n",
            row.status,
            row.run_time_hhmm,
            bt,
            row.step_label,
            row.agent,
            format_compact_tokens(row.input_tokens),
            format_compact_tokens(row.output_tokens),
            row.tool_calls,
            format_duration_ms(row.latency_ms),
        ));
    }
    out
}

impl MetricsDashboardData {
    fn tool_calls_label(&self) -> String {
        if self.total_tools > 0 {
            self.total_tools.to_string()
        } else {
            "—".to_string()
        }
    }
}

/// Tab 4: Executive Metrics Dashboard — Tokens, Tool Calls, Latency & Run Health across all Bundles.
fn draw_metrics_tab(f: &mut Frame, area: Rect, app: &mut TuiApp) {
    let t = app.theme;
    app.metrics_bundle_hitboxes.clear();
    app.metrics_group_hitboxes.clear();
    app.metrics_sort_hitboxes.clear();
    app.metrics_ledger_hitboxes.clear();
    app.metrics_ledger_rect = None;

    let data = compute_metrics_dashboard(app);
    let left_len = match app.metrics_group_by {
        MetricsGroupBy::ByRun => data.runs.len(),
        MetricsGroupBy::ByBundle => data.bundles.len(),
    };
    if app.metrics_bundle_idx > left_len {
        app.metrics_bundle_idx = 0;
    }
    if !data.ledger.is_empty() && app.metrics_ledger_idx >= data.ledger.len() {
        app.metrics_ledger_idx = data.ledger.len() - 1;
    }

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(4), // Top 4 KPI summary cards
            Constraint::Length(1), // Scope + Sort pill bar
            Constraint::Min(10),   // Main 2-column dashboard
        ])
        .split(area);

    // ── 1. Top 4 KPI Summary Cards ──────────────────────────────────────────
    let kpis = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(25),
            Constraint::Percentage(25),
            Constraint::Percentage(25),
            Constraint::Percentage(25),
        ])
        .split(rows[0]);

    let total_tok = data.total_in.saturating_add(data.total_out);
    let cache_note = if data.total_cached > 0 && data.total_in > 0 {
        let pct = ((data.total_cached as f64 / data.total_in as f64) * 100.0).round() as u64;
        format!(" · {pct}% cached")
    } else {
        String::new()
    };
    let kpi_cards: [(&str, String, String, Color); 4] = [
        (
            " TOTAL TOKENS ",
            format_compact_tokens(total_tok),
            format!(
                "In {} · Out {}{cache_note}",
                format_compact_tokens(data.total_in),
                format_compact_tokens(data.total_out)
            ),
            t.accent,
        ),
        (
            " TOOL CALLS ",
            data.tool_calls_label(),
            if data.tool_breakdown.is_empty() {
                if data.agent_turns > 0 {
                    "tracked on new runs".to_string()
                } else {
                    "no spans yet".to_string()
                }
            } else {
                data.tool_breakdown
                    .iter()
                    .take(3)
                    .map(|(k, v)| format!("{} {k}:{v}", tool_category_icon(k)))
                    .collect::<Vec<_>>()
                    .join("  ")
            },
            t.cycle,
        ),
        (
            " TURN LATENCY ",
            if data.agent_turns > 0 {
                format!("Avg {}", format_duration_ms(data.avg_latency_ms))
            } else {
                "—".to_string()
            },
            format!(
                "P95 {} · Max {}",
                format_duration_ms(data.p95_latency_ms),
                format_duration_ms(data.max_latency_ms)
            ),
            t.warning,
        ),
        (
            " RUN HEALTH ",
            if data.agent_turns > 0 {
                let pct = ((data.ok_turns as f64 / data.agent_turns as f64) * 100.0).round() as u64;
                format!("{pct}% ok")
            } else {
                format!("{} runs", data.run_count)
            },
            format!(
                "{} run{} ({} active) · {}",
                data.run_count,
                if data.run_count == 1 { "" } else { "s" },
                data.active_runs,
                data.cost_usd
                    .map(|c| format!("${c:.3}"))
                    .unwrap_or_else(|| "cost —".to_string())
            ),
            t.success,
        ),
    ];

    for (idx, (title, big, sub, col)) in kpi_cards.into_iter().enumerate() {
        let card = Paragraph::new(vec![
            Line::from(Span::styled(
                format!(" {big}"),
                Style::default().fg(col).add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(format!(" {sub}"), Style::default().fg(t.muted))),
        ])
        .block(
            Block::default()
                .title(title)
                .borders(Borders::ALL)
                .border_style(Style::default().fg(t.border_dim)),
        );
        f.render_widget(card, kpis[idx]);
    }

    // ── 2. Group, Scope & Sort Control Strip ────────────────────────────────
    let mut cx = rows[1].x;
    let mut bar_spans = Vec::new();
    let grp_hdr = " View: ";
    bar_spans.push(Span::styled(grp_hdr, Style::default().fg(t.muted)));
    cx = cx.saturating_add(grp_hdr.chars().count() as u16);

    for grp in [MetricsGroupBy::ByRun, MetricsGroupBy::ByBundle] {
        let active = app.metrics_group_by == grp;
        let lbl = format!(" {} ", grp.label());
        let w = lbl.chars().count() as u16;
        app.metrics_group_hitboxes
            .push((Rect::new(cx, rows[1].y, w, 1), grp));
        let st = if active {
            Style::default()
                .bg(t.tab_active_bg)
                .fg(t.tab_active_fg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(t.muted)
        };
        bar_spans.push(Span::styled(lbl, st));
        bar_spans.push(Span::raw(" "));
        cx = cx.saturating_add(w + 1);
    }

    let sort_hdr = "│ Sort: ";
    bar_spans.push(Span::styled(sort_hdr, Style::default().fg(t.muted)));
    cx = cx.saturating_add(sort_hdr.chars().count() as u16);

    for sort_opt in MetricsSort::ALL {
        let active = app.metrics_sort == sort_opt;
        let lbl = format!(" {} ", sort_opt.label());
        let w = lbl.chars().count() as u16;
        app.metrics_sort_hitboxes
            .push((Rect::new(cx, rows[1].y, w, 1), sort_opt));
        let st = if active {
            Style::default()
                .bg(t.select_bg)
                .fg(t.select_fg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(t.muted)
        };
        bar_spans.push(Span::styled(lbl, st));
        bar_spans.push(Span::raw(" "));
        cx = cx.saturating_add(w + 1);
    }
    bar_spans.push(Span::styled(
        "│ [g] Group  [s] Sort  [Tab] Pane  [Enter] Graph  [^b y] Copy",
        Style::default().fg(t.border_dim),
    ));
    f.render_widget(Paragraph::new(Line::from(bar_spans)), rows[1]);

    // ── 3. Main 2-Column Dashboard ──────────────────────────────────────────
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(44), Constraint::Percentage(56)])
        .split(rows[2]);

    let left_rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(60), Constraint::Percentage(40)])
        .split(cols[0]);

    // 3a. Top Left: Timestamp-Grouped Runs OR Per-Bundle Breakdown
    let left_focused = !app.nav_focused && !app.metrics_focus_ledger;
    let left_title = match app.metrics_group_by {
        MetricsGroupBy::ByRun => format!(" Runs by Timestamp ({}) ", data.runs.len()),
        MetricsGroupBy::ByBundle => format!(" Bundles Breakdown ({}) ", data.bundles.len()),
    };
    let b_block = Block::default()
        .title(left_title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(if left_focused {
            t.accent
        } else {
            t.border_dim
        }));
    let b_inner = b_block.inner(left_rows[0]);
    f.render_widget(b_block, left_rows[0]);

    let mut b_lines: Vec<Line> = Vec::new();
    let inner_w = b_inner.width as usize;

    // Row 0: All Runs / All Bundles summary selector
    let all_sel = app.metrics_bundle_idx == 0;
    if b_inner.height >= 1 {
        app.metrics_bundle_hitboxes
            .push((Rect::new(b_inner.x, b_inner.y, b_inner.width, 1), 0));
    }
    let all_tok_sum: u64 = data.runs.iter().map(|r| r.total_tokens()).sum();
    let all_hdr_lbl = match app.metrics_group_by {
        MetricsGroupBy::ByRun => format!("All Runs ({})", data.runs.len()),
        MetricsGroupBy::ByBundle => format!("All Bundles ({}r)", data.runs.len()),
    };
    let all_txt = format!(
        "{}★ {all_hdr_lbl}  {}",
        if all_sel { "▶ " } else { "  " },
        format_compact_tokens(all_tok_sum)
    );
    b_lines.push(Line::from(Span::styled(
        format!("{:<width$}", all_txt, width = inner_w),
        if all_sel {
            Style::default()
                .bg(t.select_bg)
                .fg(t.select_fg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(t.text).add_modifier(Modifier::BOLD)
        },
    )));

    let mut cur_y = b_inner.y.saturating_add(1);
    let max_y = b_inner.y.saturating_add(b_inner.height);

    match app.metrics_group_by {
        MetricsGroupBy::ByRun => {
            let max_run_tok = data
                .runs
                .iter()
                .map(|r| r.total_tokens())
                .max()
                .unwrap_or(1)
                .max(1);
            let mut last_date: Option<&str> = None;
            for (idx, r) in data.runs.iter().enumerate() {
                let row_idx = idx + 1;
                // Date group header whenever the calendar day changes
                if last_date != Some(r.date_key.as_str()) {
                    if cur_y + 1 > max_y {
                        break;
                    }
                    last_date = Some(r.date_key.as_str());
                    let hdr = format!("  ── {} ", r.date_key);
                    let rule_len = inner_w.saturating_sub(hdr.chars().count());
                    b_lines.push(Line::from(Span::styled(
                        format!("{hdr}{}", "─".repeat(rule_len)),
                        Style::default().fg(t.border_dim),
                    )));
                    cur_y = cur_y.saturating_add(1);
                }
                if cur_y + 2 > max_y {
                    break;
                }
                let is_sel = app.metrics_bundle_idx == row_idx;
                app.metrics_bundle_hitboxes
                    .push((Rect::new(b_inner.x, cur_y, b_inner.width, 2), row_idx));

                let (glyph, gcol) = match r.status.as_str() {
                    "running" | "queued" | "waiting" => ("●", t.accent),
                    "failed" => ("✗", t.danger),
                    "cancelled" => ("⊘", t.muted),
                    _ => ("✓", t.success),
                };
                let tok_stat = format_compact_tokens(r.total_tokens());
                let prefix_len = 4 + r.time_hhmm.chars().count() + 1; // "  ● HH:MM "
                let name_budget = inner_w.saturating_sub(prefix_len + tok_stat.chars().count() + 1);
                let full_label = r.label_with_task();
                let short_lbl: String = full_label.chars().take(name_budget).collect();
                let pad = inner_w
                    .saturating_sub(prefix_len + short_lbl.chars().count() + tok_stat.chars().count());

                if is_sel {
                    b_lines.push(Line::from(Span::styled(
                        format!(
                            "▶ {glyph} {} {short_lbl}{}{tok_stat}",
                            r.time_hhmm,
                            " ".repeat(pad)
                        ),
                        Style::default()
                            .bg(t.select_bg)
                            .fg(t.select_fg)
                            .add_modifier(Modifier::BOLD),
                    )));
                } else {
                    b_lines.push(Line::from(vec![
                        Span::styled(
                            format!("  {glyph} "),
                            Style::default().fg(gcol).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(format!("{} ", r.time_hhmm), Style::default().fg(t.muted)),
                        Span::styled(
                            short_lbl,
                            Style::default().fg(t.text).add_modifier(Modifier::BOLD),
                        ),
                        Span::raw(" ".repeat(pad)),
                        Span::styled(tok_stat, Style::default().fg(t.accent)),
                    ]));
                }

                let meta = format!(
                    "  {}t · {} · {}",
                    r.agent_turns,
                    if r.tool_calls > 0 {
                        format!("{}⚙", r.tool_calls)
                    } else {
                        "—⚙".to_string()
                    },
                    format_duration_ms(r.display_latency_ms())
                );
                let bar_w = inner_w.saturating_sub(4 + meta.chars().count()).clamp(6, 24);
                let (filled, empty) = unicode_bar(r.total_tokens(), max_run_tok, bar_w);
                b_lines.push(Line::from(vec![
                    Span::raw("    "),
                    Span::styled(
                        filled,
                        Style::default().fg(if r.status == "running" {
                            t.accent
                        } else {
                            t.success
                        }),
                    ),
                    Span::styled(empty, Style::default().fg(t.border_dim)),
                    Span::styled(meta, Style::default().fg(t.muted)),
                ]));
                cur_y = cur_y.saturating_add(2);
            }
            if data.runs.is_empty() {
                b_lines.push(Line::from(""));
                b_lines.push(Line::from(Span::styled(
                    "  No bundle runs recorded yet.",
                    Style::default().fg(t.muted),
                )));
            }
        }
        MetricsGroupBy::ByBundle => {
            let max_bundle_tok = data
                .bundles
                .iter()
                .map(|b| b.total_tokens())
                .max()
                .unwrap_or(1)
                .max(1);
            for (idx, b) in data.bundles.iter().enumerate() {
                let row_idx = idx + 1;
                if cur_y + 2 > max_y {
                    break;
                }
                let is_sel = app.metrics_bundle_idx == row_idx;
                app.metrics_bundle_hitboxes
                    .push((Rect::new(b_inner.x, cur_y, b_inner.width, 2), row_idx));

                let (glyph, gcol) = if b.active_runs > 0 {
                    ("●", t.accent)
                } else if b.failed_runs > 0 {
                    ("✗", t.danger)
                } else {
                    ("✓", t.success)
                };
                let stats = format!(
                    "{}r · {} · {}",
                    b.run_ids.len(),
                    format_compact_tokens(b.total_tokens()),
                    format_duration_ms(b.avg_latency_ms())
                );
                let name_budget = inner_w.saturating_sub(4 + stats.chars().count() + 1);
                let short_name: String = b.bundle_name.chars().take(name_budget).collect();
                let pad =
                    inner_w.saturating_sub(4 + short_name.chars().count() + stats.chars().count());

                if is_sel {
                    b_lines.push(Line::from(Span::styled(
                        format!("▶ {glyph} {short_name}{}{stats}", " ".repeat(pad)),
                        Style::default()
                            .bg(t.select_bg)
                            .fg(t.select_fg)
                            .add_modifier(Modifier::BOLD),
                    )));
                } else {
                    b_lines.push(Line::from(vec![
                        Span::styled(
                            format!("  {glyph} "),
                            Style::default().fg(gcol).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            short_name,
                            Style::default().fg(t.text).add_modifier(Modifier::BOLD),
                        ),
                        Span::raw(" ".repeat(pad)),
                        Span::styled(stats, Style::default().fg(t.muted)),
                    ]));
                }

                let bar_w = inner_w.saturating_sub(18).clamp(8, 28);
                let (filled, empty) = unicode_bar(b.total_tokens(), max_bundle_tok, bar_w);
                let tools_s = if b.tool_calls > 0 {
                    format!("{}⚙", b.tool_calls)
                } else {
                    "—⚙".to_string()
                };
                b_lines.push(Line::from(vec![
                    Span::raw("    "),
                    Span::styled(
                        filled,
                        Style::default().fg(if b.active_runs > 0 {
                            t.accent
                        } else {
                            t.success
                        }),
                    ),
                    Span::styled(empty, Style::default().fg(t.border_dim)),
                    Span::styled(
                        format!("  {} turns · {tools_s}", b.agent_turns),
                        Style::default().fg(t.muted),
                    ),
                ]));
                cur_y = cur_y.saturating_add(2);
            }
            if data.bundles.is_empty() {
                b_lines.push(Line::from(""));
                b_lines.push(Line::from(Span::styled(
                    "  No bundle runs recorded yet.",
                    Style::default().fg(t.muted),
                )));
            }
        }
    }
    f.render_widget(Paragraph::new(b_lines), b_inner);

    // 3b. Bottom Left: Tool Calls & Harness Token Mix
    let mix_block = Block::default()
        .title(" Tool Calls & Harness Mix ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(t.border_dim));
    let mix_inner = mix_block.inner(left_rows[1]);
    f.render_widget(mix_block, left_rows[1]);

    let mut mix_lines: Vec<Line> = Vec::new();
    let mw = mix_inner.width as usize;
    let bar_w = mw.saturating_sub(24).clamp(6, 20);

    mix_lines.push(Line::from(Span::styled(
        " Tool Calls by Category",
        Style::default().fg(t.cycle).add_modifier(Modifier::BOLD),
    )));
    if data.tool_breakdown.is_empty() {
        mix_lines.push(Line::from(Span::styled(
            "  No tool-call telemetry in selected spans yet.",
            Style::default().fg(t.muted),
        )));
    } else {
        let max_t = data.tool_breakdown.first().map(|(_, v)| *v).unwrap_or(1).max(1);
        for (kind, cnt) in data.tool_breakdown.iter().take(4) {
            let (fl, em) = unicode_bar(*cnt, max_t, bar_w);
            mix_lines.push(Line::from(vec![
                Span::styled(
                    format!("  {} {:<8} ", tool_category_icon(kind), kind),
                    Style::default().fg(t.text),
                ),
                Span::styled(fl, Style::default().fg(t.cycle)),
                Span::styled(em, Style::default().fg(t.border_dim)),
                Span::styled(format!("  {cnt}"), Style::default().fg(t.muted)),
            ]));
        }
    }

    mix_lines.push(Line::from(""));
    mix_lines.push(Line::from(Span::styled(
        " Tokens by Harness / Model",
        Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
    )));
    if data.harness_tokens.is_empty() {
        mix_lines.push(Line::from(Span::styled(
            "  No agent spans yet.",
            Style::default().fg(t.muted),
        )));
    } else {
        let max_h = data.harness_tokens.first().map(|(_, v, _)| *v).unwrap_or(1).max(1);
        let h_lbl_w = 16usize;
        let h_bar_w = mw.saturating_sub(h_lbl_w + 17).clamp(6, 18);
        for (hname, toks, turns) in data.harness_tokens.iter().take(4) {
            let short_h: String = hname.chars().take(h_lbl_w).collect();
            let (fl, em) = unicode_bar(*toks, max_h, h_bar_w);
            mix_lines.push(Line::from(vec![
                Span::styled(format!("  {:<w$} ", short_h, w = h_lbl_w), Style::default().fg(t.text)),
                Span::styled(fl, Style::default().fg(t.accent)),
                Span::styled(em, Style::default().fg(t.border_dim)),
                Span::styled(
                    format!(" {} ({turns}t)", format_compact_tokens(*toks)),
                    Style::default().fg(t.muted),
                ),
            ]));
        }
    }
    f.render_widget(Paragraph::new(mix_lines), mix_inner);

    // 3c. Right Column: Scrollable Agent & Step Trace Ledger
    let ledger_focused = !app.nav_focused && app.metrics_focus_ledger;
    let l_block = Block::default()
        .title(format!(
            " Agent & Step Trace Ledger ({} turns • {}) ",
            data.ledger.len(),
            data.scope_label
        ))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(if ledger_focused {
            t.accent
        } else {
            t.border_dim
        }));
    let l_inner = l_block.inner(cols[1]);
    app.metrics_ledger_rect = Some(l_inner);
    f.render_widget(l_block, cols[1]);

    if l_inner.height < 3 || l_inner.width < 20 {
        return;
    }

    let mut l_lines: Vec<Line> = Vec::new();
    let lw = l_inner.width as usize;
    let show_run_prefix = data.selected_run_id.is_none();

    // Live in-flight indicator strip if any steps are currently running!
    let mut header_rows_used: u16 = 0;
    for (bname, step_lbl, tool_lbl) in data.live_tasks.iter().take(2) {
        l_lines.push(Line::from(vec![
            Span::styled(
                " ● LIVE ",
                Style::default()
                    .bg(t.accent)
                    .fg(Color::Black)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" {bname} · {step_lbl} "),
                Style::default().fg(t.text).add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("({tool_lbl})"), Style::default().fg(t.warning)),
        ]));
        header_rows_used += 1;
    }

    // Crisp aligned column header + thin rule
    let step_col_w = lw.saturating_sub(42).clamp(16, 36);
    l_lines.push(Line::from(Span::styled(
        format!(
            " St {:<sw$} {:<8} {:>13} {:>5} {:>8}",
            "Step / Role",
            "Harness",
            "In / Out",
            "Tools",
            "Latency",
            sw = step_col_w,
        ),
        Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
    )));
    l_lines.push(Line::from(Span::styled(
        "─".repeat(lw),
        Style::default().fg(t.border_dim),
    )));
    header_rows_used += 2;

    let visible_rows = l_inner.height.saturating_sub(header_rows_used) as usize;
    if data.ledger.is_empty() {
        l_lines.push(Line::from(Span::styled(
            "  No completed agent spans yet. Launch a bundle to populate live metrics.",
            Style::default().fg(t.muted),
        )));
    } else {
        // When viewing All Runs or By Bundle, group ledger rows by timestamped Run header
        // (newest run first, preserving user's chosen sort within each run!)
        let mut ordered_indices: Vec<usize> = Vec::with_capacity(data.ledger.len());
        if show_run_prefix {
            let mut seen_runs: HashSet<String> = HashSet::new();
            for r in &data.runs {
                let mut group: Vec<usize> = data
                    .ledger
                    .iter()
                    .enumerate()
                    .filter(|(_, row)| row.run_id == r.run_id)
                    .map(|(i, _)| i)
                    .collect();
                if !group.is_empty() {
                    seen_runs.insert(r.run_id.clone());
                    ordered_indices.append(&mut group);
                }
            }
            for (i, row) in data.ledger.iter().enumerate() {
                if !seen_runs.contains(&row.run_id) {
                    ordered_indices.push(i);
                }
            }
        } else {
            ordered_indices.extend(0..data.ledger.len());
        }

        // Flatten into visual items: optional RunGroupHeader + selectable SpanRow
        enum LedgerVis {
            RunHeader(String, String), // (time_hhmm, label)
            SpanRow(usize, usize),     // (visual_select_idx, ledger_idx)
        }
        let mut vis_items: Vec<LedgerVis> = Vec::new();
        let mut last_rid: Option<&str> = None;
        for (sel_i, &li) in ordered_indices.iter().enumerate() {
            let row = &data.ledger[li];
            if show_run_prefix && last_rid != Some(row.run_id.as_str()) {
                last_rid = Some(row.run_id.as_str());
                let lbl = if row.task_summary.is_empty() {
                    row.bundle_name.clone()
                } else {
                    format!("{} · {}", row.bundle_name, row.task_summary)
                };
                vis_items.push(LedgerVis::RunHeader(row.run_time_hhmm.clone(), lbl));
            }
            vis_items.push(LedgerVis::SpanRow(sel_i, li));
        }

        if app.metrics_ledger_idx >= ordered_indices.len() && !ordered_indices.is_empty() {
            app.metrics_ledger_idx = ordered_indices.len() - 1;
        }
        let max_scroll = vis_items.len().saturating_sub(visible_rows.max(1));
        if app.metrics_ledger_scroll > max_scroll {
            app.metrics_ledger_scroll = max_scroll;
        }

        for (offset, item) in vis_items
            .iter()
            .skip(app.metrics_ledger_scroll)
            .take(visible_rows)
            .enumerate()
        {
            let y = l_inner.y + header_rows_used + offset as u16;
            match item {
                LedgerVis::RunHeader(hhmm, lbl) => {
                    let hdr = format!(" ▾ {hhmm}  {lbl} ");
                    let rule_w = lw.saturating_sub(hdr.chars().count());
                    l_lines.push(Line::from(vec![
                        Span::styled(
                            format!(" ▾ {hhmm} "),
                            Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!(" {lbl} "),
                            Style::default().fg(t.text).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled("─".repeat(rule_w), Style::default().fg(t.border_dim)),
                    ]));
                }
                LedgerVis::SpanRow(sel_i, li) => {
                    let row = &data.ledger[*li];
                    app.metrics_ledger_hitboxes.push((
                        Rect::new(l_inner.x, y, l_inner.width, 1),
                        *sel_i,
                        row.run_id.clone(),
                    ));
                    let is_sel = ledger_focused && *sel_i == app.metrics_ledger_idx;

                    let (st_glyph, st_col) = if row.status == "ok" {
                        ("✓", t.success)
                    } else {
                        ("✗", t.danger)
                    };
                    let step_cell: String = row.step_label.chars().take(step_col_w).collect();
                    let harness_raw = match &row.model {
                        Some(m) if !m.is_empty() => compact_model_label(m),
                        _ => row.agent.clone(),
                    };
                    let harness_cell: String = harness_raw.chars().take(8).collect();
                    let tok_cell = format!(
                        "{}/{}",
                        format_compact_tokens(row.input_tokens),
                        format_compact_tokens(row.output_tokens)
                    );
                    let tools_cell = if row.tool_calls > 0 {
                        row.tool_calls.to_string()
                    } else {
                        "—".to_string()
                    };
                    let lat_cell = format_duration_ms(row.latency_ms);

                    if is_sel {
                        let full_line = format!(
                            "▶{st_glyph} {:<sw$} {:<8} {:>13} {:>5} {:>8}",
                            step_cell,
                            harness_cell,
                            tok_cell,
                            tools_cell,
                            lat_cell,
                            sw = step_col_w
                        );
                        l_lines.push(Line::from(Span::styled(
                            format!("{:<lw$}", full_line, lw = lw),
                            Style::default()
                                .bg(t.select_bg)
                                .fg(t.select_fg)
                                .add_modifier(Modifier::BOLD),
                        )));
                    } else {
                        l_lines.push(Line::from(vec![
                            Span::styled(
                                format!(" {st_glyph} "),
                                Style::default().fg(st_col).add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(
                                format!("{:<sw$} ", step_cell, sw = step_col_w),
                                Style::default().fg(t.text),
                            ),
                            Span::styled(
                                format!("{:<8} ", harness_cell),
                                Style::default().fg(t.accent),
                            ),
                            Span::styled(format!("{:>13} ", tok_cell), Style::default().fg(t.text)),
                            Span::styled(format!("{:>5} ", tools_cell), Style::default().fg(t.cycle)),
                            Span::styled(format!("{:>8}", lat_cell), Style::default().fg(t.warning)),
                        ]));
                    }
                }
            }
        }
    }

    f.render_widget(Paragraph::new(l_lines), l_inner);
}

/// Tab 5: Opt-in Long-Term Semantic Memory Explorer (CON-10 / AT-08).
fn draw_memory_tab(f: &mut Frame, area: Rect, app: &mut TuiApp) {
    let t = app.theme;
    app.memory_scope_hitboxes.clear();
    app.memory_kind_hitboxes.clear();

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(3), Constraint::Min(8)])
        .split(area);

    let enabled = app.settings["semantic_memory_enabled"]
        .as_bool()
        .unwrap_or(false);

    // Row 0: Status + Scope filter pills + shortcuts
    let mut cx = rows[0].x.saturating_add(1);
    let mut bar_spans: Vec<Span> = vec![Span::raw(" ")];
    let status_lbl = if enabled { " ● Memory ON " } else { " ○ Memory OFF [e] " };
    let sw = status_lbl.chars().count() as u16;
    bar_spans.push(Span::styled(
        status_lbl,
        if enabled {
            Style::default()
                .bg(t.success)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
                .bg(t.warning)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD)
        },
    ));
    cx = cx.saturating_add(sw + 2);
    bar_spans.push(Span::raw("  "));

    let scopes: [(Option<&str>, &str); 4] = [
        (None, "All"),
        (Some("global"), "Global"),
        (Some("bundle"), "Bundles"),
        (Some("repo"), "Repos"),
    ];
    for (sc, lbl) in scopes {
        let active = app.memory_scope_filter.as_deref() == sc;
        let txt = format!(" {lbl} ");
        let w = txt.chars().count() as u16;
        app.memory_scope_hitboxes
            .push((Rect::new(cx, rows[0].y, w, 1), sc.map(String::from)));
        let st = if active {
            Style::default()
                .bg(t.select_bg)
                .fg(t.select_fg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(t.muted)
        };
        bar_spans.push(Span::styled(txt, st));
        bar_spans.push(Span::raw(" "));
        cx = cx.saturating_add(w + 1);
    }

    let search_txt = if app.memory_searching {
        format!(" │ Search: {}█", app.memory_search)
    } else if !app.memory_search.is_empty() {
        format!(" │ Filter: '{}' [/]", app.memory_search)
    } else {
        " │ [m] Kind  [/] Search  [a] Add  [p] Pin  [d] Del  [x] Prune  [e] Toggle".to_string()
    };
    bar_spans.push(Span::styled(
        search_txt,
        Style::default().fg(if app.memory_searching { t.warning } else { t.border_dim }),
    ));

    // Row 1: Canonical 3-Form Memory Kind pills (All | Episodic | Semantic | Procedural)
    let mut kx = rows[0].x.saturating_add(1);
    let mut kind_spans: Vec<Span> = vec![Span::styled(" Form: ", Style::default().fg(t.muted))];
    kx = kx.saturating_add(6);
    let kinds: [(Option<&str>, &str, Color); 4] = [
        (None, "All Forms", t.text),
        (Some("episodic"), "Episodic", t.warning),
        (Some("semantic"), "Semantic", t.accent),
        (Some("procedural"), "Procedural", t.success),
    ];
    for (kd, lbl, col) in kinds {
        let active = app.memory_kind_filter.as_deref() == kd;
        let txt = format!(" {lbl} ");
        let w = txt.chars().count() as u16;
        app.memory_kind_hitboxes
            .push((Rect::new(kx, rows[0].y + 1, w, 1), kd.map(String::from)));
        let st = if active {
            Style::default()
                .bg(col)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(col)
        };
        kind_spans.push(Span::styled(txt, st));
        kind_spans.push(Span::raw(" "));
        kx = kx.saturating_add(w + 1);
    }
    kind_spans.push(Span::styled(
        " │ Episodic=events (14d) · Semantic=facts (90d) · Procedural=rules (180d)",
        Style::default().fg(t.border_dim),
    ));

    f.render_widget(
        Paragraph::new(vec![Line::from(bar_spans), Line::from(kind_spans)]),
        rows[0],
    );

    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(46), Constraint::Percentage(54)])
        .split(rows[1]);

    let list_len = filtered_memories(app).len();
    if list_len > 0 && app.memory_idx >= list_len {
        app.memory_idx = list_len - 1;
    }
    let list = filtered_memories(app);

    let items: Vec<ListItem> = list
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let sel = !app.nav_focused && i == app.memory_idx;
            let pin = if m["pinned"].as_bool().unwrap_or(false) { "★" } else { " " };
            let sc = m["scope"].as_str().unwrap_or("global");
            let cat = m["category"].as_str().unwrap_or("episodic");
            let title = m["title"].as_str().unwrap_or("(untitled)");
            let imp = m["importance"].as_i64().unwrap_or(3);
            let cat_col = match cat {
                "episodic" => t.warning,
                "semantic" => t.accent,
                "procedural" => t.success,
                _ => t.muted,
            };
            ListItem::new(Line::from(vec![
                Span::styled(
                    format!("{}{pin} ", if sel { "▶" } else { " " }),
                    Style::default().fg(t.warning).add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("[{sc:<6}] "), Style::default().fg(t.muted)),
                Span::styled(format!("{cat:<10} "), Style::default().fg(cat_col)),
                Span::styled(
                    title.to_string(),
                    Style::default().fg(t.text).add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("  (★{imp})"), Style::default().fg(t.border_dim)),
            ]))
        })
        .collect();

    let mut lstate = ListState::default();
    if !app.nav_focused && !list.is_empty() {
        lstate.select(Some(app.memory_idx));
    }
    let list_block = Block::default()
        .title(format!(" Semantic Memories ({}) ", list.len()))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(if app.nav_focused {
            t.border_dim
        } else {
            t.accent
        }));
    if items.is_empty() {
        f.render_widget(
            Paragraph::new(vec![
                Line::from(""),
                Line::from(Span::styled(
                    "  No semantic memories stored yet.",
                    Style::default().fg(t.muted),
                )),
                Line::from(Span::styled(
                    "  Press [e] to enable auto-recall/capture, or [a] to add a memory manually.",
                    Style::default().fg(t.border_dim),
                )),
                Line::from(Span::styled(
                    "  Hotwash / Post-Mortem runs also distill lessons here automatically.",
                    Style::default().fg(t.border_dim),
                )),
            ])
            .block(list_block),
            cols[0],
        );
    } else {
        f.render_stateful_widget(
            List::new(items)
                .block(list_block)
                .highlight_style(Style::default().bg(t.select_bg).fg(t.select_fg)),
            cols[0],
            &mut lstate,
        );
    }

    // Right column: Memory Inspector
    let detail_lines = if let Some(m) = list.get(app.memory_idx) {
        let title = m["title"].as_str().unwrap_or("");
        let scope = m["scope"].as_str().unwrap_or("global");
        let sk = m["scope_key"].as_str().unwrap_or("");
        let cat = m["category"].as_str().unwrap_or("lesson");
        let imp = m["importance"].as_i64().unwrap_or(3);
        let pinned = m["pinned"].as_bool().unwrap_or(false);
        let access = m["access_count"].as_i64().unwrap_or(0);
        let updated = m["updated_at"].as_str().unwrap_or("");
        let expires = m["expires_at"].as_str().unwrap_or("never");
        let src_run = m["source_run_id"].as_str().unwrap_or("-");
        let tags: Vec<&str> = m["tags"]
            .as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
            .unwrap_or_default();
        let mut out = vec![
            Line::from(Span::styled(
                format!("{}{}", if pinned { "★ " } else { "" }, title),
                Style::default().fg(t.warning).add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
            Line::from(format!(
                "  Scope:      {}{}",
                scope,
                if sk.is_empty() { String::new() } else { format!(" ({sk})") }
            )),
            Line::from(format!("  Category:   {cat}   │   Importance: {imp}/5")),
            Line::from(format!("  Recalls:    {access}   │   Pinned: {}", if pinned { "yes" } else { "no" })),
            Line::from(format!("  Source Run: {src_run}")),
            Line::from(format!("  Updated:    {updated}   │   Expires: {expires}")),
        ];
        if !tags.is_empty() {
            out.push(Line::from(format!("  Tags:       {}", tags.join(", "))));
        }
        out.push(Line::from(""));
        out.push(Line::from(Span::styled(
            "Content:",
            Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
        )));
        for line in m["content"].as_str().unwrap_or("").lines() {
            out.push(Line::from(format!("  {line}")));
        }
        out.push(Line::from(""));
        out.push(Line::from(Span::styled(
            "[p] Pin/Unpin  •  [d] Delete  •  [a] Add  •  [x] Prune  •  [^b y] Copy",
            Style::default().fg(t.success),
        )));
        out
    } else {
        vec![
            Line::from(Span::styled(
                "Derived Long-Term Memory (Stage 7 • CON-10)",
                Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
            Line::from("  • Global: standing preferences & operational lessons"),
            Line::from("  • Bundle: failure/rejection/retry lessons per bundle"),
            Line::from("  • Repo:   codebase conventions & gotchas per repo path"),
            Line::from(""),
            Line::from("  Hybrid local SQLite FTS5 + recency/importance scoring"),
            Line::from("  (plus cosine similarity when embeddings are stored)."),
            Line::from("  Strictly opt-in: disabling never breaks execution (AT-08)."),
        ]
    };
    f.render_widget(
        Paragraph::new(detail_lines)
            .wrap(Wrap { trim: false })
            .block(
                Block::default()
                    .title(" Memory Details ")
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(t.border_dim)),
            ),
        cols[1],
    );
}

/// Tab 5: Settings (General | Inference Endpoints | Named Harness Profiles).
fn draw_settings_tab(f: &mut Frame, area: Rect, app: &mut TuiApp) {
    let t = app.theme;
    app.settings_tab_hitboxes.clear();

    let outer = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(2), Constraint::Min(6)])
        .split(area);

    let ep_count = app.settings["endpoints"]
        .as_array()
        .map(|a| a.len())
        .unwrap_or(0);
    let hp_count = app.settings["harness_profiles"]
        .as_array()
        .map(|a| a.len())
        .unwrap_or(0);

    // Clickable Settings sub-tab bar (General | Endpoints | Harnesses | Schedules | Traces)
    let sub_tabs = [
        (SettingsSection::General, "General".to_string()),
        (SettingsSection::Endpoints, format!("Endpoints ({ep_count})")),
        (SettingsSection::Harnesses, format!("Harnesses ({hp_count})")),
        (
            SettingsSection::Schedules,
            format!("Schedules ({})", app.schedules.len()),
        ),
        (SettingsSection::Traces, "Traces".to_string()),
    ];
    let mut x = outer[0].x.saturating_add(1);
    let mut tab_spans: Vec<Span> = vec![Span::raw(" ")];
    for (sec, lbl) in sub_tabs {
        let active = app.settings_section == sec;
        let text = format!(" {lbl} ");
        let w = text.chars().count() as u16;
        app.settings_tab_hitboxes
            .push((Rect::new(x, outer[0].y, w, 1), sec));
        let st = if active {
            Style::default()
                .bg(t.accent)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(t.muted)
        };
        tab_spans.push(Span::styled(text, st));
        x = x.saturating_add(w);
        tab_spans.push(Span::raw("  "));
        x = x.saturating_add(2);
    }
    tab_spans.push(Span::styled(
        "│  [Tab] Switch Section  •  [↑] at top -> Top Nav Bar",
        Style::default().fg(t.border_dim),
    ));
    f.render_widget(Paragraph::new(Line::from(tab_spans)), outer[0]);

    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
        .split(outer[1]);

    match app.settings_section {
        SettingsSection::General => {
            let cur_theme = app.theme.label;
            let cur_orch = app.settings["orchestrator_harness"]
                .as_str()
                .unwrap_or("codex");
            let cur_orch_model = app.settings["orchestrator_model"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("default");
            let cur_orch_effort = app.settings["orchestrator_reasoning_effort"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("default");
            let cur_def_bundle = app.settings["default_bundle"]
                .as_str()
                .unwrap_or("none");
            let cur_worker = app.settings["worker_harness_override"]
                .as_str()
                .unwrap_or("default");
            let cur_anim = app.settings["animation_mode"]
                .as_str()
                .unwrap_or("smooth");

            let avail_models = app.orchestrator_model_choices();
            let avail_efforts = app.orchestrator_effort_choices();
            let effort_display = if avail_efforts.len() <= 1 {
                "< n/a >".to_string()
            } else {
                format!("< {cur_orch_effort} >")
            };
            let model_display = if avail_models.len() <= 1 {
                format!("< {cur_orch_model} >  [Enter]")
            } else {
                format!(
                    "< {cur_orch_model} >  ({} avail)",
                    avail_models.len().saturating_sub(1)
                )
            };

            let sem_mem_on = app.settings["semantic_memory_enabled"]
                .as_bool()
                .unwrap_or(false);
            let mem_ret = app.settings["memory_retention_days"]
                .as_u64()
                .unwrap_or(90);
            let ret_disp = if mem_ret == 0 {
                "< forever >".to_string()
            } else {
                format!("< {mem_ret} days >")
            };
            let cron_on = app.settings["cron_scheduler_enabled"]
                .as_bool()
                .unwrap_or(false);

            let rows_data = [
                ("Theme", format!("< {cur_theme} >")),
                ("Orchestrator Harness", format!("< {cur_orch} >")),
                ("Orchestrator Model", model_display),
                ("Orchestrator Effort", effort_display),
                ("Default Bundle", format!("< {cur_def_bundle} >")),
                ("Default Worker Harness", format!("< {cur_worker} >")),
                ("Graph Animation", format!("< {cur_anim} >")),
                (
                    "Semantic Memory",
                    format!("< {} >", if sem_mem_on { "ON" } else { "OFF" }),
                ),
                ("Memory Retention", ret_disp),
                (
                    "Cron Scheduler (Opt.)",
                    format!("< {} >", if cron_on { "ON" } else { "OFF" }),
                ),
                ("Orchestrator PTY", "[ Enter: Restart Live PTY ]".to_string()),
            ];

            let items: Vec<ListItem> = rows_data
                .iter()
                .enumerate()
                .map(|(i, (label, val))| {
                    let sel = !app.nav_focused && i == app.settings_idx;
                    let lead = if sel { "▶ " } else { "  " };
                    ListItem::new(Line::from(vec![
                        Span::styled(
                            format!("{lead}{label:<26}"),
                            Style::default()
                                .fg(if sel { t.text } else { t.muted })
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            val.clone(),
                            Style::default()
                                .fg(if sel { t.warning } else { t.accent })
                                .add_modifier(Modifier::BOLD),
                        ),
                    ]))
                })
                .collect();

            let mut state = ListState::default();
            if !app.nav_focused {
                state.select(Some(app.settings_idx));
            }
            let list = List::new(items)
                .block(
                    Block::default()
                        .title(" General Settings ([↑/↓] Select • [←/→] Change • Persisted) ")
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(if app.nav_focused {
                            t.border_dim
                        } else {
                            t.accent
                        })),
                )
                .highlight_style(Style::default().bg(t.select_bg).fg(t.select_fg));
            f.render_stateful_widget(list, cols[0], &mut state);

            let preview_lines = vec![
                Line::from(Span::styled(
                    format!("Active Theme: {}", app.theme.label),
                    Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(vec![
                    Span::raw("  Swatches: "),
                    Span::styled(" Accent ", Style::default().bg(t.accent).fg(Color::Black)),
                    Span::raw(" "),
                    Span::styled(" Success ", Style::default().bg(t.success).fg(Color::Black)),
                    Span::raw(" "),
                    Span::styled(" Warn ", Style::default().bg(t.warning).fg(Color::Black)),
                    Span::raw(" "),
                    Span::styled(" Cycle ", Style::default().bg(t.cycle).fg(Color::Black)),
                ]),
                Line::from(""),
                Line::from(Span::styled(
                    "Daemon & Routing Info:",
                    Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
                )),
                Line::from(format!(
                    "  PID:             {}",
                    app.daemon_info["pid"].as_i64().unwrap_or(0)
                )),
                Line::from(format!(
                    "  Protocol:        {}",
                    app.daemon_info["protocol_version"].as_str().unwrap_or("-")
                )),
                Line::from(format!(
                    "  Orch Profile:    {} (pid={:?})",
                    cur_orch,
                    app.orchestrator["pty_pid"].as_u64()
                )),
                Line::from(format!(
                    "  Orch Model:      {cur_orch_model} (effort={cur_orch_effort})"
                )),
                Line::from(format!(
                    "  Profile Efforts: {}",
                    if avail_efforts.len() <= 1 {
                        "none".to_string()
                    } else {
                        avail_efforts[1..].join(", ")
                    }
                )),
                Line::from(format!(
                    "  Endpoints:       {ep_count} registered"
                )),
                Line::from(format!(
                    "  Harnesses:       {hp_count} named profiles"
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "Tip: Press [Tab] to manage Endpoints & Named Harness Profiles.",
                    Style::default().fg(t.muted),
                )),
            ];
            f.render_widget(
                Paragraph::new(preview_lines)
                    .wrap(Wrap { trim: false })
                    .block(
                        Block::default()
                            .title(" Live Preview & System ")
                            .borders(Borders::ALL)
                            .border_style(Style::default().fg(t.border_dim)),
                    ),
                cols[1],
            );
        }
        SettingsSection::Endpoints => {
            let eps = app.settings["endpoints"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            if app.endpoint_idx >= eps.len() && !eps.is_empty() {
                app.endpoint_idx = eps.len() - 1;
            }
            let items: Vec<ListItem> = if eps.is_empty() {
                vec![ListItem::new(Line::from(Span::styled(
                    "  No custom inference endpoints yet. Press [a] to add one.",
                    Style::default().fg(t.muted),
                )))]
            } else {
                eps.iter()
                    .enumerate()
                    .map(|(i, ep)| {
                        let sel = !app.nav_focused && i == app.endpoint_idx;
                        let lead = if sel { "▶ " } else { "  " };
                        let eid = ep["id"].as_str().unwrap_or("?");
                        let wire = ep["wire_api"].as_str().unwrap_or("responses");
                        let url = ep["base_url"].as_str().unwrap_or("");
                        ListItem::new(Line::from(vec![
                            Span::styled(
                                format!("{lead}{eid:<18}"),
                                Style::default()
                                    .fg(if sel { t.text } else { t.accent })
                                    .add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(
                                format!("[{wire}] "),
                                Style::default().fg(t.warning),
                            ),
                            Span::styled(url.to_string(), Style::default().fg(t.muted)),
                        ]))
                    })
                    .collect()
            };

            let mut state = ListState::default();
            if !app.nav_focused && !eps.is_empty() {
                state.select(Some(app.endpoint_idx));
            }
            let list = List::new(items)
                .block(
                    Block::default()
                        .title(" Inference Endpoints ([a] Add • [d] Delete • SEC-04 env-var only) ")
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(if app.nav_focused {
                            t.border_dim
                        } else {
                            t.accent
                        })),
                )
                .highlight_style(Style::default().bg(t.select_bg).fg(t.select_fg));
            f.render_stateful_widget(list, cols[0], &mut state);

            let detail_lines = if let Some(ep) = eps.get(app.endpoint_idx) {
                let eid = ep["id"].as_str().unwrap_or("-");
                let url = ep["base_url"].as_str().unwrap_or("-");
                let wire = ep["wire_api"].as_str().unwrap_or("responses");
                let env_key = ep["api_key_env"].as_str().unwrap_or("<none>");
                let prov = ep["provider_name"].as_str().unwrap_or(eid);
                let env_set = ep["api_key_env"]
                    .as_str()
                    .map(|k| std::env::var(k).is_ok())
                    .unwrap_or(false);
                let env_badge = if ep["api_key_env"].is_null() {
                    "not required"
                } else if env_set {
                    "✓ present in shell env"
                } else {
                    "⚠ not set in current env"
                };
                vec![
                    Line::from(Span::styled(
                        format!("Endpoint: {eid}"),
                        Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
                    )),
                    Line::from(""),
                    Line::from(format!("  Base URL:       {url}")),
                    Line::from(format!("  Wire API:       {wire}")),
                    Line::from(format!("  API Key Env:    {env_key} ({env_badge})")),
                    Line::from(format!("  Provider Prefix:{prov}")),
                    Line::from(""),
                    Line::from(Span::styled(
                        "Security (SEC-04): Only the env var name is stored in settings.json.",
                        Style::default().fg(t.muted),
                    )),
                    Line::from(""),
                    Line::from(Span::styled(
                        "CLI Equivalent:",
                        Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
                    )),
                    Line::from(Span::styled(
                        format!("  lattice endpoint add {eid} --base-url {url} --wire-api {wire}"),
                        Style::default().fg(t.muted),
                    )),
                ]
            } else {
                vec![
                    Line::from(Span::styled(
                        "Register Inference Endpoints",
                        Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
                    )),
                    Line::from(""),
                    Line::from("Register custom OpenAI/Responses, Chat, Anthropic, or OpenCode"),
                    Line::from("endpoints (e.g. Ravix, local vLLM, enterprise gateway)."),
                    Line::from(""),
                    Line::from("Then press [Tab] -> Harnesses to bind a provider + endpoint into"),
                    Line::from("a named profile like 'codex-ravix' or 'opencode-ravix'."),
                    Line::from(""),
                    Line::from(Span::styled(
                        "Press [a] to add an endpoint now.",
                        Style::default().fg(t.warning).add_modifier(Modifier::BOLD),
                    )),
                ]
            };
            f.render_widget(
                Paragraph::new(detail_lines)
                    .wrap(Wrap { trim: false })
                    .block(
                        Block::default()
                            .title(" Endpoint Details ")
                            .borders(Borders::ALL)
                            .border_style(Style::default().fg(t.border_dim)),
                    ),
                cols[1],
            );
        }
        SettingsSection::Harnesses => {
            let profiles = app.settings["harness_profiles"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            if app.harness_profile_idx >= profiles.len() && !profiles.is_empty() {
                app.harness_profile_idx = profiles.len() - 1;
            }
            let items: Vec<ListItem> = profiles
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    let sel = !app.nav_focused && i == app.harness_profile_idx;
                    let lead = if sel { "▶ " } else { "  " };
                    let pname = p["name"].as_str().unwrap_or("?");
                    let prov = p["provider"].as_str().unwrap_or("?");
                    let auth = p["auth_mode"].as_str().unwrap_or("subscription");
                    let target = if auth == "endpoint" {
                        let ep = p["endpoint_id"].as_str().unwrap_or("native-profile");
                        format!("endpoint -> {ep}")
                    } else {
                        "subscription".to_string()
                    };
                    ListItem::new(Line::from(vec![
                        Span::styled(
                            format!("{lead}{pname:<20}"),
                            Style::default()
                                .fg(if sel { t.text } else { t.accent })
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!("{prov:<9} "),
                            Style::default().fg(t.success),
                        ),
                        Span::styled(
                            format!("[{target}]"),
                            Style::default().fg(if auth == "endpoint" {
                                t.warning
                            } else {
                                t.muted
                            }),
                        ),
                    ]))
                })
                .collect();

            let mut state = ListState::default();
            if !app.nav_focused && !profiles.is_empty() {
                state.select(Some(app.harness_profile_idx));
            }
            let list = List::new(items)
                .block(
                    Block::default()
                        .title(" Named Harness Profiles ([a] Add • [d] Delete • Usable Everywhere) ")
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(if app.nav_focused {
                            t.border_dim
                        } else {
                            t.accent
                        })),
                )
                .highlight_style(Style::default().bg(t.select_bg).fg(t.select_fg));
            f.render_stateful_widget(list, cols[0], &mut state);

            let detail_lines = if let Some(p) = profiles.get(app.harness_profile_idx) {
                let pname = p["name"].as_str().unwrap_or("-");
                let prov = p["provider"].as_str().unwrap_or("-");
                let auth = p["auth_mode"].as_str().unwrap_or("subscription");
                let ep_id = p["endpoint_id"].as_str().unwrap_or("<none>");
                let model = p["model"].as_str().unwrap_or("<provider default>");
                let native = p["native_profile"].as_str().unwrap_or("<none>");
                let is_builtin = matches!(pname, "codex" | "opencode" | "mock");
                let mode_desc = if auth == "subscription" {
                    "Uses native provider subscription login (scrubs custom BASE_URL overrides)."
                } else {
                    "Routes inference to registered endpoint and/or native CLI profile."
                };
                vec![
                    Line::from(Span::styled(
                        format!(
                            "Profile: {pname}{}",
                            if is_builtin { " (built-in)" } else { "" }
                        ),
                        Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
                    )),
                    Line::from(""),
                    Line::from(format!("  Provider:       {prov}")),
                    Line::from(format!("  Auth Mode:      {auth}")),
                    Line::from(format!("  Endpoint ID:    {ep_id}")),
                    Line::from(format!("  Model:          {model}")),
                    Line::from(format!("  Native Profile: {native}")),
                    Line::from(""),
                    Line::from(Span::styled(mode_desc, Style::default().fg(t.muted))),
                    Line::from(""),
                    Line::from(Span::styled(
                        "Use this name in:",
                        Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
                    )),
                    Line::from(format!("  • Settings -> Orchestrator / Default Worker")),
                    Line::from(format!("  • Bundle YAML -> roles.<role>.harness: {pname}")),
                    Line::from(format!("  • CLI -> lattice run start --harness {pname}")),
                ]
            } else {
                vec![Line::from("No harness profiles configured.")]
            };
            f.render_widget(
                Paragraph::new(detail_lines)
                    .wrap(Wrap { trim: false })
                    .block(
                        Block::default()
                            .title(" Harness Profile Details ")
                            .borders(Borders::ALL)
                            .border_style(Style::default().fg(t.border_dim)),
                    ),
                cols[1],
            );
        }
        SettingsSection::Schedules => {
            let cron_on = app.settings["cron_scheduler_enabled"]
                .as_bool()
                .unwrap_or(false);
            if !app.schedules.is_empty() && app.schedule_idx >= app.schedules.len() {
                app.schedule_idx = app.schedules.len() - 1;
            }
            let items: Vec<ListItem> = app
                .schedules
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    let sel = !app.nav_focused && i == app.schedule_idx;
                    let en = s["enabled"].as_bool().unwrap_or(false);
                    let nm = s["name"].as_str().unwrap_or("schedule");
                    let ce = s["cron_expr"].as_str().unwrap_or("");
                    let bid = s["bundle_id"].as_str().unwrap_or("");
                    ListItem::new(Line::from(vec![
                        Span::styled(
                            format!("{} {} ", if sel { "▶" } else { " " }, if en { "●" } else { "○" }),
                            Style::default().fg(if en { t.success } else { t.muted }),
                        ),
                        Span::styled(
                            format!("{nm:<22} "),
                            Style::default().fg(t.text).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(format!("{ce:<13} "), Style::default().fg(t.accent)),
                        Span::styled(bid.to_string(), Style::default().fg(t.muted)),
                    ]))
                })
                .collect();

            let mut state = ListState::default();
            if !app.nav_focused && !items.is_empty() {
                state.select(Some(app.schedule_idx));
            }
            let title = format!(
                " Optional Cron Schedules (Daemon Cron: {} [c]) • [a] Add • [Space] Toggle • [r] Run Now • [d] Del ",
                if cron_on { "ON" } else { "OFF" }
            );
            let block = Block::default()
                .title(title)
                .borders(Borders::ALL)
                .border_style(Style::default().fg(if app.nav_focused {
                    t.border_dim
                } else {
                    t.accent
                }));
            if items.is_empty() {
                f.render_widget(
                    Paragraph::new(vec![
                        Line::from(""),
                        Line::from(Span::styled(
                            "  No cron schedules configured (optional).",
                            Style::default().fg(t.muted),
                        )),
                        Line::from(Span::styled(
                            "  Press [a] to add a Nightly Hotwash / Post-Mortem schedule.",
                            Style::default().fg(t.success),
                        )),
                        Line::from(Span::styled(
                            "  Press [c] to enable/disable background cron execution.",
                            Style::default().fg(t.border_dim),
                        )),
                    ])
                    .block(block),
                    cols[0],
                );
            } else {
                f.render_stateful_widget(
                    List::new(items)
                        .block(block)
                        .highlight_style(Style::default().bg(t.select_bg).fg(t.select_fg)),
                    cols[0],
                    &mut state,
                );
            }

            let detail_lines = if let Some(s) = app.schedules.get(app.schedule_idx) {
                vec![
                    Line::from(Span::styled(
                        s["name"].as_str().unwrap_or("Schedule").to_string(),
                        Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
                    )),
                    Line::from(""),
                    Line::from(format!("  Schedule ID:  {}", s["schedule_id"].as_str().unwrap_or("-"))),
                    Line::from(format!("  Bundle:       {}", s["bundle_id"].as_str().unwrap_or("-"))),
                    Line::from(format!("  Cron (UTC):   {}", s["cron_expr"].as_str().unwrap_or("-"))),
                    Line::from(format!(
                        "  Enabled:      {}",
                        if s["enabled"].as_bool().unwrap_or(false) { "yes" } else { "no" }
                    )),
                    Line::from(format!(
                        "  Next Run:     {}",
                        s["next_run_at"].as_str().unwrap_or("-")
                    )),
                    Line::from(format!(
                        "  Last Run:     {} ({})",
                        s["last_run_at"].as_str().unwrap_or("never"),
                        s["last_run_id"].as_str().unwrap_or("-")
                    )),
                    Line::from(""),
                    Line::from(Span::styled(
                        if cron_on {
                            "Daemon Cron Scheduler is ON (checks due schedules every 30s)."
                        } else {
                            "Daemon Cron Scheduler is OFF — press [c] to enable automatic runs, or [r] to run on demand."
                        },
                        Style::default().fg(if cron_on { t.success } else { t.warning }),
                    )),
                ]
            } else {
                vec![
                    Line::from(Span::styled(
                        "Optional Automated Hotwash / Post-Mortem",
                        Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
                    )),
                    Line::from(""),
                    Line::from("  Cron scheduling is completely optional and OFF by default."),
                    Line::from("  When enabled, scheduled runs (like `lattice.hotwash`) audit"),
                    Line::from("  recent runs/traces, distill lessons into Semantic Memory,"),
                    Line::from("  write a Markdown post-mortem report, and queue bundle"),
                    Line::from("  improvement proposals into [Inbox] for your approval."),
                ]
            };
            f.render_widget(
                Paragraph::new(detail_lines)
                    .wrap(Wrap { trim: false })
                    .block(
                        Block::default()
                            .title(" Schedule Details ")
                            .borders(Borders::ALL)
                            .border_style(Style::default().fg(t.border_dim)),
                    ),
                cols[1],
            );
        }
        SettingsSection::Traces => {
            let mut trace_lines = Vec::new();
            if app.traces.is_empty() {
                trace_lines.push(Line::from(Span::styled(
                    "  No local OTel traces recorded yet.",
                    Style::default().fg(t.muted),
                )));
            } else {
                for tr in app.traces.iter().take(120) {
                    let st = tr["status"].as_str().unwrap_or("");
                    let st_col = if st == "ok" { t.success } else { t.danger };
                    let cost = tr["cost_usd"]
                        .as_f64()
                        .map(|c| format!("${c:.4}"))
                        .unwrap_or_else(|| "unknown".to_string());
                    let tok = match (tr["input_tokens"].as_u64(), tr["output_tokens"].as_u64()) {
                        (Some(i), Some(o)) => {
                            format!("{}/{}", format_compact_tokens(i), format_compact_tokens(o))
                        }
                        _ => "—".to_string(),
                    };
                    let tools = tr["attributes"]["tool_calls"].as_u64().unwrap_or(0);
                    trace_lines.push(Line::from(vec![
                        Span::styled(
                            format!(" [{st:<5}] "),
                            Style::default().fg(st_col).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!("{:<22} ", tr["name"].as_str().unwrap_or("")),
                            Style::default().fg(t.text),
                        ),
                        Span::styled(
                            format!("{:<10} ", tr["agent"].as_str().unwrap_or("-")),
                            Style::default().fg(t.accent),
                        ),
                        Span::styled(
                            format!("{:>8}  ", format_duration_ms(tr["latency_ms"].as_u64().unwrap_or(0))),
                            Style::default().fg(t.warning),
                        ),
                        Span::styled(format!("tok={tok:<13} "), Style::default().fg(t.text)),
                        Span::styled(format!("tools={tools:<3} "), Style::default().fg(t.cycle)),
                        Span::styled(
                            format!(
                                "cost={cost:<8} {}",
                                tr["started_at"].as_str().unwrap_or("")
                            ),
                            Style::default().fg(t.muted),
                        ),
                    ]));
                }
            }
            f.render_widget(
                Paragraph::new(trace_lines)
                    .scroll((app.trace_scroll, 0))
                    .block(
                        Block::default()
                            .title(format!(
                                " Diagnostic Local OTel Traces ({}) • [↑/↓] Scroll • [/] FTS5 Search • [^b y] Copy ",
                                app.traces.len()
                            ))
                            .borders(Borders::ALL)
                            .border_style(Style::default().fg(if app.nav_focused {
                                t.border_dim
                            } else {
                                t.accent
                            })),
                    ),
                outer[1],
            );
        }
    }
}

/// Zero-allocation direct Buffer PTY renderer (no Vec<Line>/Span/String clones per frame!).
fn render_pty_screen(
    f: &mut Frame,
    area: Rect,
    block: Block<'_>,
    snapshot: Option<&ScreenSnapshot>,
    show_cursor: bool,
    selection: Option<((u16, u16), (u16, u16))>,
    theme: ThemePalette,
) {
    let inner = block.inner(area);
    f.render_widget(block, area);

    let Some(snap) = snapshot else {
        let placeholder = Paragraph::new(vec![
            Line::from(""),
            Line::from(Span::styled(
                "  Connecting to live PTY stream over pty.sock...",
                Style::default().fg(theme.muted),
            )),
            Line::from(Span::styled(
                "  (Press [Shift+↑] to reach Nav Bar, [Enter] to restart if stopped, or [Ctrl+t] for Transcript)",
                Style::default().fg(theme.border_dim),
            )),
        ]);
        f.render_widget(placeholder, inner);
        return;
    };

    let norm_sel = selection.map(|(a, b)| normalize_selection(a, b));
    let buf = f.buffer_mut();
    let max_rows = (inner.height as usize).min(snap.grid.len());
    let max_cols = inner.width as usize;

    for (ry, row) in snap.grid.iter().take(max_rows).enumerate() {
        let y = inner.y + ry as u16;
        let row_cols = max_cols.min(row.len());
        for (cx, cell) in row.iter().take(row_cols).enumerate() {
            let x = inner.x + cx as u16;
            let in_sel = norm_sel
                .map(|(s, e)| cell_in_selection(cx as u16, ry as u16, s, e))
                .unwrap_or(false);
            let mut st = if in_sel {
                Style::default().bg(theme.select_bg).fg(theme.select_fg)
            } else {
                Style::default()
                    .fg(map_term_color(cell.fg))
                    .bg(map_term_color(cell.bg))
            };
            if cell.bold {
                st = st.add_modifier(Modifier::BOLD);
            }
            if cell.italic {
                st = st.add_modifier(Modifier::ITALIC);
            }
            if cell.underline {
                st = st.add_modifier(Modifier::UNDERLINED);
            }
            if cell.inverse && !in_sel {
                st = st.add_modifier(Modifier::REVERSED);
            }
            let target = &mut buf[(x, y)];
            if cell.text.is_empty() {
                target.set_symbol(" ");
            } else {
                target.set_symbol(&cell.text);
            }
            target.set_style(st);
        }
    }

    if show_cursor {
        let cx = inner.x.saturating_add(snap.cursor_x.min(inner.width.saturating_sub(1)));
        let cy = inner.y.saturating_add(snap.cursor_y.min(inner.height.saturating_sub(1)));
        f.set_cursor_position((cx, cy));
    }
}

fn normalize_selection(a: (u16, u16), b: (u16, u16)) -> ((u16, u16), (u16, u16)) {
    if (a.1, a.0) <= (b.1, b.0) {
        (a, b)
    } else {
        (b, a)
    }
}

fn cell_in_selection(col: u16, row: u16, start: (u16, u16), end: (u16, u16)) -> bool {
    if row < start.1 || row > end.1 {
        return false;
    }
    if start.1 == end.1 {
        col >= start.0 && col <= end.0
    } else if row == start.1 {
        col >= start.0
    } else if row == end.1 {
        col <= end.0
    } else {
        true
    }
}

fn extract_pty_selection(snap: &ScreenSnapshot, anchor: (u16, u16), end: (u16, u16)) -> String {
    let (start, finish) = normalize_selection(anchor, end);
    let mut lines = Vec::new();
    let max_row = (finish.1 as usize).min(snap.grid.len().saturating_sub(1));
    for ry in (start.1 as usize)..=max_row {
        let Some(row) = snap.grid.get(ry) else {
            continue;
        };
        let col_start = if ry == start.1 as usize {
            start.0 as usize
        } else {
            0
        };
        let col_end = if ry == finish.1 as usize {
            (finish.0 as usize).min(row.len().saturating_sub(1))
        } else {
            row.len().saturating_sub(1)
        };
        if col_start > col_end || col_start >= row.len() {
            lines.push(String::new());
            continue;
        }
        let mut buf = String::new();
        for cell in &row[col_start..=col_end] {
            if cell.text.is_empty() {
                buf.push(' ');
            } else {
                buf.push_str(&cell.text);
            }
        }
        lines.push(buf.trim_end().to_string());
    }
    lines.join("\n").trim_end().to_string()
}

fn extract_pty_all_text(snap: &ScreenSnapshot) -> String {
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
    while lines.last().map(|l| l.is_empty()).unwrap_or(false) {
        lines.pop();
    }
    while lines.first().map(|l| l.is_empty()).unwrap_or(false) {
        lines.remove(0);
    }
    lines.join("\n")
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Copies text to the user's clipboard via OSC 52 (reaches macOS/remote terminals over SSH/code-server!)
/// plus a non-blocking local clipboard fallback (`pbcopy`/`wl-copy`/`xclip`/`xsel`).
fn copy_to_clipboard(text: &str) {
    let encoded = base64_encode(text.as_bytes());
    let mut out = io::stdout();
    // Standard OSC 52 (`c` = system clipboard)
    let _ = write!(out, "\x1b]52;c;{encoded}\x07");
    if std::env::var_os("TMUX").is_some() {
        let _ = write!(out, "\x1bPtmux;\x1b\x1b]52;c;{encoded}\x07\x1b\\");
    }
    let _ = out.flush();

    // Non-blocking best-effort local clipboard fallback
    let owned = text.to_string();
    std::thread::spawn(move || {
        let candidates: &[(&str, &[&str])] = &[
            ("pbcopy", &[]),
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ];
        for (bin, args) in candidates {
            if let Ok(mut child) = Command::new(bin)
                .args(*args)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(owned.as_bytes());
                }
                if let Ok(st) = child.wait()
                    && st.success()
                {
                    break;
                }
            }
        }
    });
}

/// Universal full-view copy (`Ctrl-b y` or `[Copy]` button) across Orchestrator, Coordinator,
/// Bundle Worker Agents (Live PTY or Transcript), and Catalog Spec YAML.
fn copy_active_view(app: &mut TuiApp) {
    let (label, content) = match app.tab {
        NavTab::Orchestrator => {
            let txt = app
                .pty_snapshot
                .as_ref()
                .map(extract_pty_all_text)
                .unwrap_or_default();
            ("Orchestrator PTY", txt)
        }
        NavTab::Graph if app.graph_focus == GraphFocus::LiveAgentPane => {
            let seat_label = app
                .open_agent_seat_id
                .as_deref()
                .and_then(|s| s.rsplit(':').next())
                .unwrap_or("agent");
            match app.agent_pane_view {
                AgentPaneView::LivePty => {
                    let txt = app
                        .pty_snapshot
                        .as_ref()
                        .map(extract_pty_all_text)
                        .unwrap_or_default();
                    (
                        if seat_label == "coordinator" {
                            "Coordinator PTY"
                        } else {
                            "Agent PTY"
                        },
                        txt,
                    )
                }
                AgentPaneView::Transcript => {
                    let mut buf = String::new();
                    for entry in &app.agent_transcripts {
                        let seq = entry["seq"].as_i64().unwrap_or(0);
                        let role = entry["role"].as_str().unwrap_or("assistant");
                        let text = entry["content_text"].as_str().unwrap_or("");
                        buf.push_str(&format!("#{seq} [{role}]\n{text}\n\n"));
                    }
                    ("Agent Transcript", buf.trim_end().to_string())
                }
                AgentPaneView::Traces => {
                    let sid = app.open_agent_seat_id.as_deref().unwrap_or("");
                    let mut buf = format!("# Seat Traces: {sid}\n");
                    for tr in app.traces.iter().filter(|t| t["seat_id"].as_str() == Some(sid)) {
                        buf.push_str(&format!(
                            "- [{}] {} ({}) {}ms in={} out={} tools={}\n",
                            tr["status"].as_str().unwrap_or(""),
                            tr["name"].as_str().unwrap_or(""),
                            tr["agent"].as_str().unwrap_or("-"),
                            tr["latency_ms"].as_u64().unwrap_or(0),
                            tr["input_tokens"].as_u64().unwrap_or(0),
                            tr["output_tokens"].as_u64().unwrap_or(0),
                            tr["attributes"]["tool_calls"].as_u64().unwrap_or(0),
                        ));
                    }
                    ("Agent Traces", buf)
                }
            }
        }
        NavTab::Metrics => ("Metrics Report", format_metrics_markdown_report(app)),
        NavTab::Memory => {
            let txt = filtered_memories(app)
                .get(app.memory_idx)
                .map(|m| {
                    format!(
                        "# {} [{} | {}]\n\n{}",
                        m["title"].as_str().unwrap_or(""),
                        m["scope"].as_str().unwrap_or(""),
                        m["category"].as_str().unwrap_or(""),
                        m["content"].as_str().unwrap_or(""),
                    )
                })
                .unwrap_or_default();
            ("Memory", txt)
        }
        NavTab::Settings if app.settings_section == SettingsSection::Traces => {
            let mut buf = String::from("# Local OTel Traces\n");
            for tr in app.traces.iter().take(100) {
                buf.push_str(&format!(
                    "- [{}] {} agent={} {}ms in={} out={}\n",
                    tr["status"].as_str().unwrap_or(""),
                    tr["name"].as_str().unwrap_or(""),
                    tr["agent"].as_str().unwrap_or("-"),
                    tr["latency_ms"].as_u64().unwrap_or(0),
                    tr["input_tokens"].as_u64().unwrap_or(0),
                    tr["output_tokens"].as_u64().unwrap_or(0),
                ));
            }
            ("Diagnostic Traces", buf)
        }
        NavTab::Catalog => {
            let txt = app
                .selected_bundle_detail
                .as_ref()
                .and_then(|d| {
                    d["source_yaml"]
                        .as_str()
                        .map(String::from)
                        .or_else(|| {
                            d.get("definition")
                                .and_then(|def| serde_json::to_string_pretty(def).ok())
                        })
                })
                .unwrap_or_default();
            ("Bundle Spec", txt)
        }
        _ => ("Active View", String::new()),
    };

    if content.is_empty() {
        app.status_banner = format!("Nothing to copy in {label} right now.");
        return;
    }
    copy_to_clipboard(&content);
    let line_n = content.lines().count().max(1);
    app.status_banner = format!(
        "Copied {label} ({} chars, {line_n} line{}) to clipboard (OSC 52)",
        content.chars().count(),
        if line_n == 1 { "" } else { "s" }
    );
}

fn draw_footer(f: &mut Frame, area: Rect, app: &TuiApp) {
    let t = app.theme;
    let txt = if app.nav_focused {
        " NAV BAR FOCUSED: [←/→] Switch Tab   [↓ / Enter] Enter Tab   [q] Detach"
    } else {
        app.status_banner.as_str()
    };
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(
            format!(" {txt}"),
            Style::default().fg(if app.nav_focused { t.warning } else { t.muted }),
        ))),
        area,
    );
}

fn draw_modal(f: &mut Frame, app: &TuiApp) {
    let t = app.theme;
    let area = centered_rect(68, 56, f.area());
    f.render_widget(Clear, area);

    match &app.modal {
        ModalMode::Help => {
            let lines = vec![
                Line::from(Span::styled(
                    "Lattice Navigation & Controls",
                    Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from("  Shift+↑ / Option+↑    Focus Top Nav Bar from anywhere (Mac-safe; ↑ at top in non-PTY tabs)"),
                Line::from("  ← / → (on Nav Bar)    Switch Tabs (Orchestrator / Graph / Catalog / Metrics / Memory / Settings)"),
                Line::from("  Ctrl-b 1..6 / ^b i    Switch Tab (1–6) or open Inbox modal (^b i) for Escalations & Approvals"),
                Line::from("  Mouse Click           Click any Nav Tab, [Inbox], Sidebar Bundle/Task, or Graph Node Box"),
                Line::from("  Graph: [x] / [d]      Cancel running bundle ([x]) or Delete bundle run ([d] / Delete)"),
                Line::from("  Graph: Click / Enter  Open live agent session pane (Ctrl+t cycles PTY / Log / Per-Agent Traces)"),
                Line::from("  Catalog: [r]          Rename selected Agent Bundle in place"),
                Line::from("  Memory                Opt-in Semantic Memory ([e] Toggle, [/] Search, [a] Add, [p] Pin, [x] Prune)"),
                Line::from("  Settings              General, Endpoints, Harnesses, Optional Cron Schedules & Diagnostic Traces"),
                Line::from("  Scroll / Shift+PgUp   Scroll inside any live agent PTY (Orchestrator / Coord / Worker) or Transcript"),
                Line::from("  Drag inside PTY       Drag-select text in any agent PTY (Orchestrator / Coord / Worker) to auto-copy"),
                Line::from("  Ctrl-b y / [Copy]     Copy entire active agent PTY, Transcript, or Bundle Spec YAML (OSC 52)"),
                Line::from("  Ctrl-b m              Toggle mouse capture for native terminal selection (Cmd+C)"),
                Line::from("  Ctrl-b d              Detach cleanly without stopping daemon or live PTYs (AT-02)"),
                Line::from(""),
                Line::from("Press Esc or Enter to close."),
            ];
            f.render_widget(
                Paragraph::new(lines).block(
                    Block::default()
                        .title(" Help ")
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(t.accent)),
                ),
                area,
            );
        }
        ModalMode::RenameBundle {
            bundle_id,
            version,
            new_name,
        } => {
            let ver = version.as_deref().unwrap_or("latest");
            let lines = vec![
                Line::from(format!("Bundle: {bundle_id}@{ver}")),
                Line::from(""),
                Line::from(Span::styled(
                    format!("New Display Name: {new_name}█"),
                    Style::default().fg(t.warning).add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "[Enter] Save Name   [Esc] Cancel",
                    Style::default().fg(t.muted),
                )),
            ];
            f.render_widget(
                Paragraph::new(lines).block(
                    Block::default()
                        .title(" Rename Agent Bundle ")
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(t.warning)),
                ),
                area,
            );
        }
        ModalMode::LaunchBundle {
            bundle_id,
            version,
            harness_idx,
            input_field,
            prompt_text,
            repo_path,
        } => {
            let ver = version.as_deref().unwrap_or("latest");
            let choices = app.worker_harness_choices();
            let chosen = choices
                .get(*harness_idx)
                .map(|s| s.as_str())
                .unwrap_or("default");
            let f0 = if *input_field == 0 { "▶ Task/Prompt: " } else { "  Task/Prompt: " };
            let f1 = if *input_field == 1 { "▶ Repo Path:   " } else { "  Repo Path:   " };
            let lines = vec![
                Line::from(Span::styled(
                    format!("Bundle: {bundle_id}@{ver}"),
                    Style::default().fg(t.warning).add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(vec![
                    Span::raw("Harness (←/→): "),
                    Span::styled(
                        format!("< {chosen} >"),
                        Style::default().fg(t.success).add_modifier(Modifier::BOLD),
                    ),
                ]),
                Line::from(""),
                Line::from(format!("{f0}{prompt_text}█")),
                Line::from(format!("{f1}{repo_path}")),
                Line::from(""),
                Line::from(Span::styled(
                    "[Tab] Switch Field  [Enter] Launch & Open Graph Tab  [Esc] Cancel",
                    Style::default().fg(t.muted),
                )),
            ];
            f.render_widget(
                Paragraph::new(lines)
                    .wrap(Wrap { trim: false })
                    .block(
                        Block::default()
                            .title(" Launch Agent Bundle ")
                            .borders(Borders::ALL)
                            .border_style(Style::default().fg(t.success)),
                    ),
                area,
            );
        }
        ModalMode::EscalationReply {
            record_id,
            question,
            answer,
        } => {
            let lines = vec![
                Line::from(format!("Escalation ID: {record_id}")),
                Line::from(""),
                Line::from(Span::styled(
                    format!("Question: {question}"),
                    Style::default().fg(t.warning),
                )),
                Line::from(""),
                Line::from(format!("Your Answer: {answer}█")),
                Line::from(""),
                Line::from(Span::styled(
                    "[Enter] Send durable mailbox response & resume Seat  [Esc] Cancel",
                    Style::default().fg(t.muted),
                )),
            ];
            f.render_widget(
                Paragraph::new(lines)
                    .wrap(Wrap { trim: false })
                    .block(
                        Block::default()
                            .title(" Coordinator Escalation (AT-06) ")
                            .borders(Borders::ALL)
                            .border_style(Style::default().fg(t.warning)),
                    ),
                area,
            );
        }
        ModalMode::SwapHarness {
            seat_id,
            harness_idx,
        } => {
            let choices = app.harness_profile_names();
            let mut lines = vec![
                Line::from(format!("Swap harness on persistent Seat: {seat_id}")),
                Line::from(""),
            ];
            for (i, h) in choices.iter().enumerate() {
                let marker = if i == *harness_idx { "▶ " } else { "  " };
                lines.push(Line::from(format!("{marker}{h}")));
            }
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "[↑/↓] Select target harness  [Enter] Execute SwapHandoffPacket  [Esc] Cancel",
                Style::default().fg(t.muted),
            )));
            f.render_widget(
                Paragraph::new(lines).block(
                    Block::default()
                        .title(" Cross-Harness Seat Swap (AT-04) ")
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(t.cycle)),
                ),
                area,
            );
        }
        ModalMode::Search { query, results } => {
            let mut lines = vec![
                Line::from(format!("FTS5 Query: {query}█   ([Enter] Search, [Esc] Close)")),
                Line::from(""),
            ];
            if results.is_empty() {
                lines.push(Line::from(Span::styled(
                    "  (Type a keyword and press Enter)",
                    Style::default().fg(t.muted),
                )));
            } else {
                for hit in results.iter().take(12) {
                    let txt: String = hit["content_text"]
                        .as_str()
                        .unwrap_or("")
                        .chars()
                        .take(86)
                        .collect();
                    lines.push(Line::from(format!(
                        "  [{}] {}",
                        hit["seat_id"].as_str().unwrap_or(""),
                        txt
                    )));
                }
            }
            f.render_widget(
                Paragraph::new(lines)
                    .wrap(Wrap { trim: false })
                    .block(
                        Block::default()
                            .title(" Always-On SQLite FTS5 Search (CON-10) ")
                            .borders(Borders::ALL)
                            .border_style(Style::default().fg(t.accent)),
                    ),
                area,
            );
        }
        ModalMode::ConfirmDeleteRun {
            run_id,
            label,
            status,
        } => {
            let warn = if matches!(status.as_str(), "running" | "waiting" | "queued") {
                "This run is still active — deleting will stop its agents and cancel it first."
            } else {
                "This permanently removes the run, seats, transcripts, and artifacts."
            };
            let lines = vec![
                Line::from(Span::styled(
                    format!("Delete bundle run '{label}'?"),
                    Style::default().fg(t.danger).add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled(
                    format!("Run ID: {run_id}  (status: {status})"),
                    Style::default().fg(t.muted),
                )),
                Line::from(""),
                Line::from(Span::styled(warn, Style::default().fg(t.warning))),
                Line::from(""),
                Line::from(Span::styled(
                    "[y / Enter] Delete Permanently   [n / Esc] Cancel",
                    Style::default().fg(t.text).add_modifier(Modifier::BOLD),
                )),
            ];
            f.render_widget(
                Paragraph::new(lines).wrap(Wrap { trim: false }).block(
                    Block::default()
                        .title(" Confirm Delete Bundle Run ")
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(t.danger)),
                ),
                area,
            );
        }
        ModalMode::ConfirmDeleteBundle {
            bundle_id,
            version,
            name,
        } => {
            let ver = version.as_deref().unwrap_or("all versions");
            let lines = vec![
                Line::from(Span::styled(
                    format!("Remove bundle '{name}' from Catalog?"),
                    Style::default().fg(t.danger).add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled(
                    format!("Bundle: {bundle_id}@{ver}"),
                    Style::default().fg(t.muted),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "Removes this bundle from the local registry (and any runs referencing it).",
                    Style::default().fg(t.warning),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "[y / Enter] Remove Bundle   [n / Esc] Cancel",
                    Style::default().fg(t.text).add_modifier(Modifier::BOLD),
                )),
            ];
            f.render_widget(
                Paragraph::new(lines).wrap(Wrap { trim: false }).block(
                    Block::default()
                        .title(" Confirm Remove Bundle ")
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(t.danger)),
                ),
                area,
            );
        }
        ModalMode::AddEndpoint {
            field,
            id,
            base_url,
            wire_api_idx,
            api_key_env,
            provider_name,
        } => {
            let wire = WIRE_API_CHOICES
                .get(*wire_api_idx)
                .copied()
                .unwrap_or("responses");
            let mk = |idx: usize, label: &str, val: String, is_text: bool| {
                let active = *field == idx;
                let lead = if active { "▶ " } else { "  " };
                let cursor = if active && is_text { "█" } else { "" };
                Line::from(vec![
                    Span::styled(
                        format!("{lead}{label:<18}"),
                        Style::default()
                            .fg(if active { t.text } else { t.muted })
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("{val}{cursor}"),
                        Style::default().fg(if active { t.warning } else { t.accent }),
                    ),
                ])
            };
            let lines = vec![
                Line::from(Span::styled(
                    "Register Inference Endpoint (SEC-04: stores env var name only, never secrets)",
                    Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                mk(0, "Endpoint ID:", id.clone(), true),
                mk(1, "Base URL:", base_url.clone(), true),
                mk(2, "Wire API (←/→):", format!("< {wire} >"), false),
                mk(3, "API Key Env Var:", api_key_env.clone(), true),
                mk(4, "Provider Prefix:", provider_name.clone(), true),
                Line::from(""),
                Line::from(Span::styled(
                    "[Tab / ↑↓] Field  [←/→] Cycle Wire API  [Enter] Save  [Esc] Cancel",
                    Style::default().fg(t.muted),
                )),
            ];
            f.render_widget(
                Paragraph::new(lines).wrap(Wrap { trim: false }).block(
                    Block::default()
                        .title(" Add Inference Endpoint ")
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(t.accent)),
                ),
                area,
            );
        }
        ModalMode::AddHarnessProfile {
            field,
            name,
            provider_idx,
            auth_mode_idx,
            endpoint_idx,
            model,
            native_profile,
        } => {
            let prov = PROVIDER_CHOICES
                .get(*provider_idx)
                .copied()
                .unwrap_or("codex");
            let auth = AUTH_MODE_CHOICES
                .get(*auth_mode_idx)
                .copied()
                .unwrap_or("subscription");
            let ep_ids = app.endpoint_ids();
            let ep_display = if auth == "subscription" {
                "< n/a (subscription) >".to_string()
            } else if *endpoint_idx == 0 {
                "< none (use native profile) >".to_string()
            } else {
                let eid = ep_ids
                    .get(*endpoint_idx - 1)
                    .map(|s| s.as_str())
                    .unwrap_or("?");
                format!("< {eid} >")
            };
            let mk = |idx: usize, label: &str, val: String, is_text: bool| {
                let active = *field == idx;
                let lead = if active { "▶ " } else { "  " };
                let cursor = if active && is_text { "█" } else { "" };
                Line::from(vec![
                    Span::styled(
                        format!("{lead}{label:<20}"),
                        Style::default()
                            .fg(if active { t.text } else { t.muted })
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("{val}{cursor}"),
                        Style::default().fg(if active { t.warning } else { t.accent }),
                    ),
                ])
            };
            let lines = vec![
                Line::from(Span::styled(
                    "Create Named Harness Profile (e.g. codex-ravix, opencode-ravix)",
                    Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                mk(0, "Profile Name:", name.clone(), true),
                mk(1, "Provider (←/→):", format!("< {prov} >"), false),
                mk(2, "Auth Mode (←/→):", format!("< {auth} >"), false),
                mk(3, "Endpoint (←/→):", ep_display, false),
                mk(4, "Model (optional):", model.clone(), true),
                mk(5, "CLI Profile (-p):", native_profile.clone(), true),
                Line::from(""),
                Line::from(Span::styled(
                    "[Tab / ↑↓] Field  [←/→] Cycle Choice  [Enter] Save  [Esc] Cancel",
                    Style::default().fg(t.muted),
                )),
            ];
            f.render_widget(
                Paragraph::new(lines).wrap(Wrap { trim: false }).block(
                    Block::default()
                        .title(" Add Named Harness Profile ")
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(t.success)),
                ),
                area,
            );
        }
        ModalMode::EditOrchestratorModel { model } => {
            let lines = vec![
                Line::from(Span::styled(
                    "Set Orchestrator Model Override",
                    Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled(
                    "Leave blank for 'default' (inherits selected Harness Profile / CLI config).",
                    Style::default().fg(t.muted),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    format!("Model ID: {model}█"),
                    Style::default().fg(t.warning).add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "[Enter] Save & Restart Orchestrator PTY   [Esc] Cancel",
                    Style::default().fg(t.muted),
                )),
            ];
            f.render_widget(
                Paragraph::new(lines).wrap(Wrap { trim: false }).block(
                    Block::default()
                        .title(" Orchestrator Model ")
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(t.accent)),
                ),
                area,
            );
        }
        ModalMode::Inbox { selected_idx } => {
            let mut lines: Vec<Line> = Vec::new();
            let esc_n = app.escalations.len();
            let app_n = app.approvals.len();
            if esc_n == 0 && app_n == 0 {
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    "  Inbox is clear — no pending Coordinator escalations or Hotwash proposals.",
                    Style::default().fg(t.success),
                )));
            } else {
                if esc_n > 0 {
                    lines.push(Line::from(Span::styled(
                        format!(" Coordinator Escalations ({esc_n}) — [Enter / r] Reply:"),
                        Style::default().fg(t.warning).add_modifier(Modifier::BOLD),
                    )));
                    for (i, e) in app.escalations.iter().enumerate() {
                        let sel = *selected_idx == i;
                        let q = e["prompt"]["question"]
                            .as_str()
                            .unwrap_or("Clarification requested");
                        lines.push(Line::from(Span::styled(
                            format!(
                                "{} [{}] {}",
                                if sel { "▶" } else { " " },
                                e["record_id"].as_str().unwrap_or(""),
                                q
                            ),
                            if sel {
                                Style::default()
                                    .bg(t.select_bg)
                                    .fg(t.select_fg)
                                    .add_modifier(Modifier::BOLD)
                            } else {
                                Style::default().fg(t.text)
                            },
                        )));
                    }
                    lines.push(Line::from(""));
                }
                if app_n > 0 {
                    lines.push(Line::from(Span::styled(
                        format!(" Pending Proposals & Approvals ({app_n}) — [a / Enter] Approve  [x] Reject:"),
                        Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
                    )));
                    for (j, a) in app.approvals.iter().enumerate() {
                        let idx = esc_n + j;
                        let sel = *selected_idx == idx;
                        let title = a["prompt"]["title"]
                            .as_str()
                            .unwrap_or("Bundle Proposal");
                        let bid = a["prompt"]["bundle_id"].as_str().unwrap_or("-");
                        let rat = a["prompt"]["rationale"].as_str().unwrap_or("");
                        lines.push(Line::from(Span::styled(
                            format!(
                                "{} [{}] {title} ({bid})",
                                if sel { "▶" } else { " " },
                                a["record_id"].as_str().unwrap_or("")
                            ),
                            if sel {
                                Style::default()
                                    .bg(t.select_bg)
                                    .fg(t.select_fg)
                                    .add_modifier(Modifier::BOLD)
                            } else {
                                Style::default().fg(t.text)
                            },
                        )));
                        if !rat.is_empty() {
                            lines.push(Line::from(Span::styled(
                                format!("     {rat}"),
                                Style::default().fg(t.muted),
                            )));
                        }
                    }
                }
            }
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "[↑/↓] Select   [Enter/a] Respond or Approve   [x] Reject   [Esc] Close",
                Style::default().fg(t.muted),
            )));
            f.render_widget(
                Paragraph::new(lines).wrap(Wrap { trim: false }).block(
                    Block::default()
                        .title(format!(
                            " Inbox: Escalations ({esc_n}) & Approvals ({app_n}) "
                        ))
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(if esc_n + app_n > 0 {
                            t.warning
                        } else {
                            t.accent
                        })),
                ),
                area,
            );
        }
        ModalMode::AddMemory {
            field,
            scope_idx,
            category_idx,
            scope_key,
            title,
            content,
        } => {
            let sc = MEMORY_SCOPE_CHOICES[*scope_idx];
            let cat = MEMORY_CATEGORY_CHOICES[*category_idx];
            let f_style = |i: usize| {
                if *field == i {
                    Style::default().fg(t.warning).add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(t.text)
                }
            };
            let lines = vec![
                Line::from(Span::styled(
                    format!("  Scope [←/→]:     < {sc} >"),
                    f_style(0),
                )),
                Line::from(Span::styled(
                    format!("  Kind [←/→]:      < {cat} >"),
                    f_style(1),
                )),
                Line::from(Span::styled(
                    format!(
                        "  Scope Key:       {}{}",
                        scope_key,
                        if *field == 2 { "█" } else { "" }
                    ),
                    f_style(2),
                )),
                Line::from(Span::styled(
                    format!(
                        "  Title:           {}{}",
                        title,
                        if *field == 3 { "█" } else { "" }
                    ),
                    f_style(3),
                )),
                Line::from(Span::styled(
                    format!(
                        "  Content:         {}{}",
                        content,
                        if *field == 4 { "█" } else { "" }
                    ),
                    f_style(4),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "[Tab/↑/↓] Next Field   [←/→] Cycle   [Enter] Save Memory   [Esc] Cancel",
                    Style::default().fg(t.muted),
                )),
            ];
            f.render_widget(
                Paragraph::new(lines).wrap(Wrap { trim: false }).block(
                    Block::default()
                        .title(" Add Semantic Memory ")
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(t.accent)),
                ),
                area,
            );
        }
        ModalMode::AddSchedule {
            field,
            name,
            bundle_id,
            cron_expr,
            enabled,
        } => {
            let f_style = |i: usize| {
                if *field == i {
                    Style::default().fg(t.warning).add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(t.text)
                }
            };
            let lines = vec![
                Line::from(Span::styled(
                    format!("  Name:        {}{}", name, if *field == 0 { "█" } else { "" }),
                    f_style(0),
                )),
                Line::from(Span::styled(
                    format!(
                        "  Bundle ID:   {}{}",
                        bundle_id,
                        if *field == 1 { "█" } else { "" }
                    ),
                    f_style(1),
                )),
                Line::from(Span::styled(
                    format!(
                        "  Cron (UTC):  {}{}",
                        cron_expr,
                        if *field == 2 { "█" } else { "" }
                    ),
                    f_style(2),
                )),
                Line::from(Span::styled(
                    format!(
                        "  Enabled:     < {} >  (Space/←/→)",
                        if *enabled { "YES" } else { "NO" }
                    ),
                    f_style(3),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "  Examples: \"0 2 * * *\" (02:00 UTC daily), \"0 */6 * * *\", \"@daily\"",
                    Style::default().fg(t.border_dim),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "[Tab/↑/↓] Next Field   [Enter] Save Schedule   [Esc] Cancel",
                    Style::default().fg(t.muted),
                )),
            ];
            f.render_widget(
                Paragraph::new(lines).wrap(Wrap { trim: false }).block(
                    Block::default()
                        .title(" Add Optional Cron Schedule ")
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(t.accent)),
                ),
                area,
            );
        }
        ModalMode::None => {}
    }
}

fn map_term_color(c: TerminalColor) -> Color {
    match c {
        TerminalColor::Default => Color::Reset,
        TerminalColor::Indexed(i) => Color::Indexed(i),
        TerminalColor::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(popup_layout[1])[1]
}

pub fn default_tui_runtime(custom: Option<PathBuf>) -> PathBuf {
    custom.unwrap_or_else(lattice_ipc::default_runtime_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    fn render_to_string(app: &mut TuiApp) -> String {
        let backend = TestBackend::new(130, 36);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw_ui(f, app)).unwrap();
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..36 {
            for x in 0..130 {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn at10_multitab_orchestrator_pty_tabbed_graph_catalog_rename_and_settings() {
        let mut app = TuiApp::default();

        // 1. Default tab is live native Orchestrator PTY (NO custom chat box, NO tool activity box)
        let r1 = render_to_string(&mut app);
        assert!(r1.contains("Orchestrator Seat — Live codex TUI"));
        assert!(!r1.contains("Chat Input"));
        assert!(!r1.contains("Live Tool Activity"));

        // 2. Separate Graph tab with Herdr-style Left Sidebar (Bundles & Tasks) + 2D visual graph
        app.tab = NavTab::Graph;
        app.runs = vec![
            json!({
                "run_id": "run_1",
                "bundle_id": "lattice.coding-pcr",
                "bundle_name": "coding-pcr",
                "status": "running",
                "parent_run_id": null,
                "tasks": [
                    { "step_id": "plan", "label": "plan", "kind": "agent", "status": "passed", "seat_id": "run_1:planner" },
                    { "step_id": "implement", "label": "implement", "kind": "agent", "status": "running", "seat_id": "run_1:coder", "active_tool_icon": "⚙" },
                    { "step_id": "review", "label": "review", "kind": "agent", "status": "pending", "seat_id": "run_1:reviewer" }
                ]
            }),
            json!({
                "run_id": "run_2",
                "bundle_id": "lattice.single-agent-investigate",
                "bundle_name": "single-agent-investigate",
                "status": "completed",
                "parent_run_id": null,
                "tasks": [
                    { "step_id": "investigate", "label": "investigate", "kind": "agent", "status": "passed", "seat_id": "run_2:investigator" }
                ]
            }),
        ];
        app.graph = Some(json!({
            "run_id": "run_1",
            "bundle_id": "lattice.coding-pcr",
            "bundle_version": "1.0.0",
            "run_status": "running",
            "entry_step_id": "plan",
            "nodes": [
                { "step_id": "plan", "branch_id": "", "kind": "agent", "status": "passed", "seat_id": "run_1:planner", "child_run_id": null, "attempt_count": 1 },
                {
                    "step_id": "implement",
                    "branch_id": "",
                    "kind": "agent",
                    "status": "running",
                    "seat_id": "run_1:coder",
                    "child_run_id": null,
                    "attempt_count": 2,
                    "live_activity": {
                        "seat_id": "run_1:coder",
                        "phase": "tool",
                        "tool_kind": "bash",
                        "tool_detail": "cargo test",
                        "tool_seq": 3,
                        "updated_at": "2026-12-10T00:00:00Z"
                    }
                },
                { "step_id": "review", "branch_id": "", "kind": "agent", "status": "pending", "seat_id": "run_1:reviewer", "child_run_id": null, "attempt_count": 1 }
            ],
            "edges": [
                { "from_step_id": "plan", "trigger": "on_pass", "to_step_id": "implement", "is_cycle": false },
                { "from_step_id": "implement", "trigger": "on_pass", "to_step_id": "review", "is_cycle": false },
                { "from_step_id": "review", "trigger": "on_reject", "to_step_id": "implement", "is_cycle": true }
            ],
            "cycle_guards": [
                { "source_step_id": "review", "trigger": "on_reject", "target_step_id": "implement", "iterations": 1, "max_iterations": 3, "on_exhausted": "$escalate" }
            ]
        }));
        let r2 = render_to_string(&mut app);
        assert!(r2.contains("Bundles (2)"));
        assert!(r2.contains("● coding-pcr"));
        assert!(r2.contains("implement"));
        assert!(r2.contains("[x] Cancel"));
        assert!(r2.contains("[d] Delete"));
        assert!(r2.contains("⚙ bash #3"));
        assert!(r2.contains("↺1/3"));
        assert_eq!(app.graph_hitboxes.len(), 3);
        assert!(app.sidebar_hitboxes.len() >= 6);

        // 3. Catalog tab includes Rename action
        app.tab = NavTab::Catalog;
        app.bundles = vec![json!({
            "bundle_id": "lattice.coding-pcr",
            "version": "1.0.0",
            "name": "My Coding Flow",
            "description": "Isolated coding bundle",
            "invocation_criteria": "Use for code changes",
            "tags": ["coding"]
        })];
        let r3 = render_to_string(&mut app);
        assert!(r3.contains("[r] Rename"));
        assert!(r3.contains("My Coding Flow"));

        // 4. Settings tab includes live Theme control + Endpoints & Harnesses sub-tabs
        app.tab = NavTab::Settings;
        app.theme = theme_by_id("nord");
        app.settings["theme"] = json!("nord");
        let r4 = render_to_string(&mut app);
        assert!(r4.contains("Nord Frost"));
        assert!(r4.contains("Orchestrator Harness"));
        assert!(r4.contains("Endpoints (0)"));
        assert!(r4.contains("Harnesses (3)"));

        app.settings["endpoints"] = json!([{
            "id": "ravix",
            "label": "Ravix",
            "base_url": "https://ravix.example/v1",
            "wire_api": "responses",
            "api_key_env": "RAVIX_API_KEY",
            "provider_name": "ravix"
        }]);
        app.settings["harness_profiles"] = json!([
            { "name": "codex", "provider": "codex", "auth_mode": "subscription" },
            { "name": "codex-ravix", "provider": "codex", "auth_mode": "endpoint", "endpoint_id": "ravix", "model": "gpt-5.4" },
            { "name": "opencode", "provider": "opencode", "auth_mode": "subscription" },
            { "name": "mock", "provider": "mock", "auth_mode": "subscription" }
        ]);
        app.settings_section = SettingsSection::Endpoints;
        let r5 = render_to_string(&mut app);
        assert!(r5.contains("Endpoints (1)"));
        assert!(r5.contains("RAVIX_API_KEY"));

        app.settings_section = SettingsSection::Harnesses;
        let r6 = render_to_string(&mut app);
        assert!(r6.contains("Harnesses (4)"));
        assert!(r6.contains("codex-ravix"));
        assert!(r6.contains("endpoint -> ravix"));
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

        // Single-line forward & reverse drag
        assert_eq!(extract_pty_selection(&snap, (6, 0), (9, 0)), "beta");
        assert_eq!(extract_pty_selection(&snap, (9, 0), (6, 0)), "beta");

        // Multi-line selection trims trailing spaces cleanly
        assert_eq!(
            extract_pty_selection(&snap, (6, 0), (4, 2)),
            "beta gamma\nsecond line here\nthird"
        );
        // Full viewport text extraction
        assert_eq!(
            extract_pty_all_text(&snap),
            "alpha beta gamma\nsecond line here\nthird row"
        );
    }

    #[test]
    fn test_metrics_dashboard_renders_kpis_bundles_tools_and_ledger() {
        let mut app = TuiApp::default();
        app.tab = NavTab::Metrics;
        app.bundles = vec![json!({
            "bundle_id": "user.cheap-research",
            "version": "1.0.0",
            "name": "Cheap Research"
        })];
        app.runs = vec![json!({
            "run_id": "run_metrics_1",
            "bundle_id": "user.cheap-research",
            "bundle_name": "Cheap Research",
            "task_summary": "Auth Flow",
            "created_at": "2026-12-11T17:00:00Z",
            "status": "completed",
            "tasks": []
        })];
        app.traces = vec![
            json!({
                "kind": "agent",
                "bundle_id": "user.cheap-research",
                "run_id": "run_metrics_1",
                "agent": "CPE",
                "status": "ok",
                "latency_ms": 125000,
                "input_tokens": 1200000,
                "output_tokens": 8500,
                "cost_usd": null,
                "started_at": "2026-12-11T17:00:00Z",
                "attributes": {
                    "step_id": "research",
                    "branch_id": "codebase",
                    "role": "researcher",
                    "model": "gcp.gemini-4-hydrogen",
                    "tool_calls": 14,
                    "tool_breakdown": { "search": 9, "read": 5 }
                }
            }),
            json!({
                "kind": "agent",
                "bundle_id": "user.cheap-research",
                "run_id": "run_metrics_1",
                "agent": "CPE",
                "status": "ok",
                "latency_ms": 65000,
                "input_tokens": 500000,
                "output_tokens": 4200,
                "cost_usd": null,
                "started_at": "2026-12-11T17:02:00Z",
                "attributes": {
                    "step_id": "summarize",
                    "role": "summarizer",
                    "model": "gcp.gemini-4-neon",
                    "tool_calls": 3,
                    "tool_breakdown": { "read": 3 }
                }
            }),
        ];

        let rendered = render_to_string(&mut app);
        assert!(rendered.contains("TOTAL TOKENS"), "missing TOTAL TOKENS card:\n{rendered}");
        assert!(rendered.contains("1.71M"), "missing formatted total tokens:\n{rendered}");
        assert!(rendered.contains("TOOL CALLS"), "missing TOOL CALLS card:\n{rendered}");
        assert!(rendered.contains("17"), "missing tool call total:\n{rendered}");
        assert!(rendered.contains("2026-12-11"), "missing date group header:\n{rendered}");
        assert!(rendered.contains("17:00"), "missing run HH:MM timestamp:\n{rendered}");
        assert!(rendered.contains("Cheap Research · Auth Flow"), "missing bundle + 1-2 word task summary:\n{rendered}");
        assert!(rendered.contains("research.codebase"), "missing branch step row:\n{rendered}");
        assert!(rendered.contains("search"), "missing tool category breakdown:\n{rendered}");

        let report = format_metrics_markdown_report(&app);
        assert!(report.contains("# Lattice Metrics Report"));
        assert!(report.contains("Cheap Research"));
    }

    #[test]
    fn test_stage7_memory_inbox_schedules_and_traces_views() {
        let mut app = TuiApp::default();

        // 1. Memory tab renders scope pills, memory item, and details
        app.tab = NavTab::Memory;
        app.settings["semantic_memory_enabled"] = json!(true);
        app.memories = vec![json!({
            "memory_id": "mem_1",
            "scope": "repo",
            "scope_key": "/home/coder/ravixai/ravix-dev",
            "category": "convention",
            "title": "Use pnpm workspace",
            "content": "Always run pnpm test in Ravix.",
            "tags": ["build"],
            "importance": 4,
            "pinned": true,
            "access_count": 2,
            "updated_at": "2026-12-11T18:00:00Z"
        })];
        let rm = render_to_string(&mut app);
        assert!(rm.contains("Memory ON"));
        assert!(rm.contains("Use pnpm workspace"));
        assert!(rm.contains("[Inbox]"));
        assert!(!rm.contains("Escalations"));

        // 2. Pending Inbox badge + Inbox modal
        app.approvals = vec![json!({
            "record_id": "appr_1",
            "prompt": {
                "title": "Refine researcher prompt",
                "bundle_id": "user.cheap-research",
                "rationale": "Avoid redundant grep calls"
            }
        })];
        app.modal = ModalMode::Inbox { selected_idx: 0 };
        let ri = render_to_string(&mut app);
        assert!(ri.contains("[Inbox !1]"));
        assert!(ri.contains("Refine researcher prompt"));
        app.modal = ModalMode::None;

        // 3. Settings -> Schedules & Traces sub-tabs
        app.tab = NavTab::Settings;
        app.settings_section = SettingsSection::Schedules;
        app.schedules = vec![json!({
            "schedule_id": "sch_1",
            "name": "Nightly Hotwash",
            "bundle_id": "lattice.hotwash",
            "cron_expr": "0 2 * * *",
            "enabled": false,
            "next_run_at": "2026-12-12T02:00:00Z"
        })];
        let rs = render_to_string(&mut app);
        assert!(rs.contains("Schedules (1)"));
        assert!(rs.contains("Nightly Hotwash"));
        assert!(rs.contains("Daemon Cron: OFF"));

        app.settings_section = SettingsSection::Traces;
        app.traces = vec![json!({
            "seat_id": "run_1:coder",
            "status": "ok",
            "name": "lattice.agent.invoke",
            "agent": "CPE",
            "latency_ms": 4200,
            "input_tokens": 12000,
            "output_tokens": 450,
            "attributes": { "tool_calls": 5, "model": "gcp.gemini-4-neon" },
            "started_at": "2026-12-11T18:10:00Z"
        })];
        let rt = render_to_string(&mut app);
        assert!(rt.contains("Diagnostic Local OTel Traces"));
        assert!(rt.contains("lattice.agent.invoke"));

        // 4. Per-Agent Traces view inside Live Agent Session pane
        app.tab = NavTab::Graph;
        app.graph_focus = GraphFocus::LiveAgentPane;
        app.open_agent_seat_id = Some("run_1:coder".to_string());
        app.agent_pane_view = AgentPaneView::Traces;
        let ra = render_to_string(&mut app);
        assert!(ra.contains("[Traces ^t]"));
        assert!(ra.contains("Seat Summary: 1 span(s)"));
        assert!(ra.contains("12.0K in / 450 out"));
    }
}
