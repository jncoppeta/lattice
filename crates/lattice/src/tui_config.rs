use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusIndicatorStyle {
    Dots,
    Symbols,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentPanelSort {
    Grouped,
    Priority,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToastDelivery {
    Off,
    InApp,
    Terminal,
    System,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneBordersMode {
    Auto,
    Always,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollapsedSidebarMode {
    Compact,
    Hidden,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TuiConfig {
    pub theme: String,
    pub status_indicators: StatusIndicatorStyle,
    pub agent_panel_sort: AgentPanelSort,
    pub sidebar_width: u16,
    pub sidebar_collapsed: bool,
    pub sidebar_collapsed_mode: CollapsedSidebarMode,
    pub mobile_width_threshold: u16,
    pub pane_borders: PaneBordersMode,
    pub pane_scrollbars: bool,
    pub confirm_close: bool,
    pub prompt_new_tab_name: bool,
    pub prompt_new_workspace_name: bool,
    pub sound_enabled: bool,
    pub toast_delivery: ToastDelivery,
    pub copy_on_select: bool,
    pub mouse_scroll_lines: i32,
    /// Extensible Herdr-style prefix keybind overrides: `"<action>" -> "<key>"` (e.g. `"new_tab": "c"`).
    pub keybinds: HashMap<String, String>,
}

impl Default for TuiConfig {
    fn default() -> Self {
        Self {
            theme: "monochrome".to_string(),
            status_indicators: StatusIndicatorStyle::Symbols,
            agent_panel_sort: AgentPanelSort::Grouped,
            sidebar_width: 36,
            sidebar_collapsed: false,
            sidebar_collapsed_mode: CollapsedSidebarMode::Compact,
            mobile_width_threshold: 64,
            pane_borders: PaneBordersMode::Auto,
            pane_scrollbars: true,
            confirm_close: true,
            prompt_new_tab_name: true,
            prompt_new_workspace_name: false,
            sound_enabled: true,
            toast_delivery: ToastDelivery::Off,
            copy_on_select: true,
            mouse_scroll_lines: 3,
            keybinds: HashMap::new(),
        }
    }
}

pub fn config_path() -> PathBuf {
    if let Ok(explicit) = std::env::var("LATTICE_TUI_CONFIG")
        && !explicit.trim().is_empty()
    {
        return PathBuf::from(explicit);
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg).join("lattice").join("tui.json");
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home)
        .join(".config")
        .join("lattice")
        .join("tui.json")
}

pub fn load_tui_config() -> TuiConfig {
    let path = config_path();
    let Ok(text) = fs::read_to_string(&path) else {
        return TuiConfig::default();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

pub fn save_tui_config(cfg: &TuiConfig) {
    let path = config_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(cfg) {
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, json).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }
}
