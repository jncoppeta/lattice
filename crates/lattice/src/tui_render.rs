use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

use lattice_core::terminal::{ScreenSnapshot, TerminalColor};

use crate::theme::{
    THEMES, ThemePalette, adapt_pty_colors_for_theme, blend_rgb, color_to_rgb,
    ensure_swatch_contrast,
};
use crate::tui::{
    AgentInfo, AgentState, CREATE_ENTITIES, ConfirmAction, GotoFilter, InputAction,
    KEYBIND_ENTRIES, KeybindEntry, LAUNCH_PLACEMENTS, LaunchPlacement, MenuAction,
    ModalClickTarget, ModalState, PLATFORM_TABS, PaneContextAction, PaneHit, PaneSelection,
    PlatformTab, SETTINGS_TABS, SettingsTab, TreeHitAction, TuiApp, TuiMode,
};
use crate::tui_config::{
    AgentPanelSort, CollapsedSidebarMode, PaneBordersMode, StatusIndicatorStyle, ToastDelivery,
};
use crate::tui_layout::SplitAxis;
use crate::tui_mesh::{pane_key, split_pane_key};

pub fn draw_tui(f: &mut Frame, app: &mut TuiApp) {
    let area = f.area();
    app.last_area = area;
    app.clear_hitboxes();

    if area.width < 12 || area.height < 6 {
        return;
    }

    let theme = app.theme;
    let is_mobile = area.width <= app.config.mobile_width_threshold;
    app.is_mobile = is_mobile;

    if is_mobile {
        fill_rect(f.buffer_mut(), area, ' ', Style::default().bg(theme.panel_bg));
        draw_mobile_layout(f, area, app);
    } else {
        // Desktop layout paints 100% of `area` (sidebar + pane canvas + bottom status footer)
        draw_desktop_layout(f, area, app);
    }

    // Overlays, popovers & modals
    match &app.modal {
        ModalState::None => {}
        ModalState::CreateNew { .. } => {
            draw_create_new_popover(f, area, app);
        }
        ModalState::SidebarMenu { .. } => {
            draw_sidebar_menu(f, area, app);
        }
        ModalState::PaneContextMenu { .. } => {
            draw_pane_context_menu(f, area, app);
        }
        _ => {
            dim_buffer(f.buffer_mut(), area, theme);
            draw_center_modal(f, area, app);
        }
    }

    draw_toasts(f, area, app);
}

/// Maximum-Viewport Desktop Layout:
/// - ZERO top nav bar, ZERO top tab bar, ZERO outer card!
/// - Single full-height Left Sidebar (`0..area.height`) with `+ new` & `«` top-right and `menu · themes · msg` bottom-left
/// - Full-viewport Right Pane Canvas (`0..area.height-1`) with shared 1-cell split borders (zero boxes-in-boxes)
/// - Single thin 1-row Machine Information Bar at bottom (`area.height-1`) showing host latency, target & key hints
fn draw_desktop_layout(f: &mut Frame, area: Rect, app: &mut TuiApp) {
    let theme = app.theme;

    let sidebar_w = compute_sidebar_width(app, area.width);
    let main_x = area.x + sidebar_w;
    let main_w = area.width.saturating_sub(sidebar_w);

    // 1. Single Full-Height Left Sidebar
    if sidebar_w > 0 {
        let sidebar_rect = Rect::new(area.x, area.y, sidebar_w, area.height);
        if app.config.sidebar_collapsed {
            draw_compact_sidebar(f, sidebar_rect, app);
        } else {
            draw_expanded_sidebar(f, sidebar_rect, app);
        }
    }

    if main_w == 0 {
        return;
    }

    // 2. Maximum-Viewport Pane Canvas (`rows 0..height-1`) + Thin 1-Row Bottom Info Bar (`row height-1`)
    let footer_h = if area.height >= 4 { 1 } else { 0 };
    let pane_h = area.height.saturating_sub(footer_h);
    let pane_area = Rect::new(main_x, area.y, main_w, pane_h);
    app.pane_viewport = pane_area;

    if pane_h > 0 {
        draw_pane_area(f, pane_area, app, theme.panel_bg);
    }

    // 3. Thin 1-Row Bottom Machine Information Bar (or Mode Bar)
    if footer_h > 0 {
        let footer_rect = Rect::new(main_x, area.y + area.height - 1, main_w, 1);
        if app.mode != TuiMode::Normal {
            draw_mode_bar(f, footer_rect, app, theme);
        } else {
            draw_status_footer(f, footer_rect, app, theme);
        }
    }
}

fn draw_mobile_layout(f: &mut Frame, area: Rect, app: &mut TuiApp) {
    let theme = app.theme;
    let buf = f.buffer_mut();

    let header_h = 2u16.min(area.height);
    let switch_w = 10u16.min(area.width / 3);
    let left_w = area.width.saturating_sub(switch_w);

    fill_rect(
        buf,
        Rect::new(area.x, area.y, left_w, header_h),
        ' ',
        Style::default().bg(theme.surface),
    );
    fill_rect(
        buf,
        Rect::new(area.x + left_w, area.y, switch_w, header_h),
        ' ',
        Style::default().bg(theme.selection_bg),
    );

    if let Some(ws) = app.active_workspace() {
        let mid = app.active_machine_id.clone();
        let ws_state = app.workspace_aggregate_state(&mid, &ws.id);
        let (glyph, gcol) = state_indicator(
            ws_state,
            app.config.status_indicators,
            theme,
            app.spinner_tick,
        );
        put_str(
            buf,
            area.x + 1,
            area.y,
            glyph,
            Style::default().fg(gcol).bg(theme.surface),
        );
        let title = format!("{} · {}", app.machine_tag(&mid), ws.name);
        let ws_name = truncate_str(&title, left_w.saturating_sub(14) as usize);
        put_str(
            buf,
            area.x + 3,
            area.y,
            &ws_name,
            Style::default()
                .fg(theme.text)
                .bg(theme.surface)
                .add_modifier(Modifier::BOLD),
        );

        let tab_count = ws.tabs.len().max(1);
        let tab_idx = app.active_tab_idx().min(tab_count - 1);
        let tab_name = ws
            .tabs
            .get(tab_idx)
            .map(|t| t.name.as_str())
            .unwrap_or("1");
        let zoom_mark = if app.is_current_tab_zoomed() { " Z" } else { "" };
        let tab_info = format!("{tab_name}{zoom_mark} · {}/{tab_count}", tab_idx + 1);
        let tx = area.x + left_w.saturating_sub(tab_info.chars().count() as u16 + 1);
        if tx > area.x + 3 + ws_name.chars().count() as u16 {
            put_str(
                buf,
                tx,
                area.y,
                &tab_info,
                Style::default().fg(theme.subtext_dim).bg(theme.surface),
            );
        }
    }

    if header_h >= 2 {
        let summary = app.mobile_agent_summary();
        put_str(
            buf,
            area.x + 1,
            area.y + 1,
            &truncate_str(&summary, left_w.saturating_sub(2) as usize),
            Style::default().fg(theme.subtext_dim).bg(theme.surface),
        );
    }

    for dy in 0..header_h {
        put_str(
            buf,
            area.x + left_w,
            area.y + dy,
            "│",
            Style::default().fg(theme.divider).bg(theme.selection_bg),
        );
    }
    let sy = if header_h >= 2 { area.y + 1 } else { area.y };
    put_str(
        buf,
        area.x + left_w + 2,
        sy,
        "switch",
        Style::default()
            .fg(theme.text)
            .bg(theme.selection_bg)
            .add_modifier(Modifier::BOLD),
    );
    app.mobile_switch_rect = Some(Rect::new(area.x + left_w, area.y, switch_w, header_h));

    let has_mode_bar = app.mode != TuiMode::Normal;
    let mode_h = if has_mode_bar && area.height > header_h + 1 {
        1
    } else {
        0
    };
    let pane_h = area.height.saturating_sub(header_h + mode_h);
    let pane_area = Rect::new(area.x, area.y + header_h, area.width, pane_h);
    app.pane_viewport = pane_area;

    if pane_h > 0 {
        draw_pane_area(f, pane_area, app, theme.panel_bg);
    }
    if mode_h > 0 {
        draw_mode_bar(
            f,
            Rect::new(area.x, area.y + area.height - 1, area.width, 1),
            app,
            theme,
        );
    }
}

pub fn compute_sidebar_width(app: &TuiApp, total_width: u16) -> u16 {
    if app.config.sidebar_collapsed {
        match app.config.sidebar_collapsed_mode {
            CollapsedSidebarMode::Compact => 4,
            CollapsedSidebarMode::Hidden => 0,
        }
    } else {
        app.config
            .sidebar_width
            .clamp(24, 56)
            .min(total_width.saturating_sub(32).max(24))
    }
}

/// Clean Herdr-Inspired Single Left Panel:
/// - Row 0: `spaces` / `lattice` left; `+ new` & `«` collapse side-by-side at top-right!
/// - Upper Tree: `machine -> workspace -> tab -> agent/pane` (clean spacing, ZERO inner vertical lines;
///   double-click workspace -> new tab, double-click tab -> new pane!)
/// - Lower Section: `agents` + `grouped`/`priority` sort toggle listing all live agents across machines
/// - Bottom-Left Row: `menu`, `themes`, `msg` cleanly anchored at bottom-left!
fn draw_expanded_sidebar(f: &mut Frame, area: Rect, app: &mut TuiApp) {
    let theme = app.theme;
    let buf = f.buffer_mut();
    fill_rect(buf, area, ' ', Style::default().bg(theme.sidebar_bg));

    let inner_w = area.width.saturating_sub(1);
    let div_x = area.x + inner_w;
    app.sidebar_divider_x = Some(div_x);
    let content_x = area.x + 1;
    let right_edge = div_x.saturating_sub(1);
    let inner_content_w = right_edge.saturating_sub(content_x);

    // Full-height draggable right seam `│` separating sidebar & panes
    let is_dragging_sidebar = matches!(app.drag_resize, Some(crate::tui::DragResizeState::Sidebar));
    let rail_col = if is_dragging_sidebar {
        theme.accent
    } else {
        theme.divider
    };
    for y in area.y..area.y + area.height {
        put_str(
            buf,
            div_x,
            y,
            "│",
            Style::default().fg(rail_col).bg(theme.sidebar_bg),
        );
    }

    // === TOP ROW (row 0): Brand left + `[+ new]` & `«` collapse side-by-side at top-right! ===
    let top_y = area.y;
    put_str(
        buf,
        content_x,
        top_y,
        "lattice",
        Style::default()
            .fg(theme.text)
            .bg(theme.sidebar_bg)
            .add_modifier(Modifier::BOLD),
    );

    // Collapse button `«` at far top-right
    let col_btn = " « ";
    let col_w = col_btn.chars().count() as u16;
    let col_x = div_x.saturating_sub(col_w);
    put_str(
        buf,
        col_x,
        top_y,
        col_btn,
        Style::default().fg(theme.subtext_dim).bg(theme.sidebar_bg),
    );
    app.sidebar_collapse_rect = Some(Rect::new(col_x, top_y, col_w, 1));

    // Creation button `+ new` immediately left of `«`!
    let is_create_open = matches!(app.modal, ModalState::CreateNew { .. });
    let new_btn = " + new ";
    let new_w = new_btn.chars().count() as u16;
    let new_x = col_x.saturating_sub(new_w + 1);
    if new_x > content_x + 8 {
        let new_bg = if is_create_open {
            theme.accent
        } else {
            theme.active_row_bg
        };
        let new_fg = if is_create_open {
            theme.accent_fg
        } else {
            theme.text
        };
        put_str(
            buf,
            new_x,
            top_y,
            new_btn,
            Style::default()
                .fg(new_fg)
                .bg(new_bg)
                .add_modifier(Modifier::BOLD),
        );
        app.sidebar_new_rect = Some(Rect::new(new_x, top_y, new_w, 1));
    }

    // Top subtle hairline at row 1
    let tree_start_y = if area.height >= 10 {
        let sep_y = area.y + 1;
        for x in area.x..div_x {
            put_str(
                buf,
                x,
                sep_y,
                "─",
                Style::default().fg(theme.divider).bg(theme.sidebar_bg),
            );
        }
        put_str(
            buf,
            div_x,
            sep_y,
            "┤",
            Style::default().fg(rail_col).bg(theme.sidebar_bg),
        );
        area.y + 2
    } else {
        area.y + 1
    };

    // === BOTTOM-LEFT ROW (row = area.height - 1): `menu  themes  msg` (flush with `panel_bg`) ===
    let bottom_bar_y = area.y + area.height.saturating_sub(1);
    let bar_bg = theme.panel_bg;
    fill_rect(
        buf,
        Rect::new(area.x, bottom_bar_y, inner_w, 1),
        ' ',
        Style::default().bg(bar_bg),
    );
    put_str(
        buf,
        div_x,
        bottom_bar_y,
        "│",
        Style::default().fg(rail_col).bg(bar_bg),
    );
    let mut bx = content_x;
    let menu_open = matches!(app.modal, ModalState::SidebarMenu { .. });
    let menu_lbl = " menu ";
    let menu_w = menu_lbl.chars().count() as u16;
    if bx + menu_w <= div_x {
        put_str(
            buf,
            bx,
            bottom_bar_y,
            menu_lbl,
            Style::default()
                .fg(if menu_open { theme.text } else { theme.subtext })
                .bg(if menu_open {
                    theme.selection_bg
                } else {
                    bar_bg
                })
                .add_modifier(if menu_open {
                    Modifier::BOLD
                } else {
                    Modifier::empty()
                }),
        );
        app.sidebar_menu_rect = Some(Rect::new(bx, bottom_bar_y, menu_w, 1));
        bx += menu_w + 1;
    }
    let themes_lbl = "themes";
    let themes_w = themes_lbl.chars().count() as u16;
    if bx + themes_w + 1 <= div_x {
        put_str(
            buf,
            bx,
            bottom_bar_y,
            themes_lbl,
            Style::default().fg(theme.muted).bg(bar_bg),
        );
        app.footer_themes_rect = Some(Rect::new(bx, bottom_bar_y, themes_w, 1));
        bx += themes_w + 2;
    }
    let msg_lbl = "msg";
    let msg_w = msg_lbl.chars().count() as u16;
    if bx + msg_w + 1 <= div_x {
        put_str(
            buf,
            bx,
            bottom_bar_y,
            msg_lbl,
            Style::default().fg(theme.muted).bg(bar_bg),
        );
        app.sidebar_msg_rect = Some(Rect::new(bx, bottom_bar_y, msg_w, 1));
    }

    // === LOWER SECTION: Collapsible `agents` tray (Herdr-clean, collapses to 1 row when toggled!) ===
    let agents = app.ordered_agents();
    let avail_body_h = bottom_bar_y.saturating_sub(tree_start_y);
    let agents_h: u16 = if app.agents_collapsed {
        2u16.min(avail_body_h) // hairline + 1-row ` ▶  agents ` header!
    } else {
        ((avail_body_h as usize * 32) / 100)
            .clamp(4, 12)
            .min(avail_body_h.saturating_sub(4) as usize) as u16
    };
    let split_y = bottom_bar_y.saturating_sub(agents_h);

    if split_y > tree_start_y + 1 && split_y < bottom_bar_y {
        for x in area.x..div_x {
            put_str(
                buf,
                x,
                split_y,
                "─",
                Style::default().fg(theme.divider).bg(theme.sidebar_bg),
            );
        }
        put_str(
            buf,
            div_x,
            split_y,
            "┤",
            Style::default().fg(rail_col).bg(theme.sidebar_bg),
        );

        let hdr_y = split_y + 1;
        if hdr_y < bottom_bar_y {
            let ag_btn = if app.agents_collapsed { "▶" } else { "▼" };
            put_str(
                buf,
                content_x,
                hdr_y,
                ag_btn,
                Style::default()
                    .fg(theme.subtext)
                    .bg(theme.sidebar_bg)
                    .add_modifier(Modifier::BOLD),
            );
            let hdr_label = if agents.is_empty() {
                "agents".to_string()
            } else {
                format!("agents ({})", agents.len())
            };
            let lbl_x = content_x + 2;
            put_str(
                buf,
                lbl_x,
                hdr_y,
                &hdr_label,
                Style::default().fg(theme.subtext).bg(theme.sidebar_bg),
            );
            let sort_lbl = match app.config.agent_panel_sort {
                AgentPanelSort::Grouped => "grouped",
                AgentPanelSort::Priority => "priority",
            };
            let sort_w = sort_lbl.chars().count() as u16;
            let sort_x = right_edge.saturating_sub(sort_w);
            let toggle_end = if !app.agents_collapsed && sort_x > lbl_x + hdr_label.len() as u16 + 2 {
                put_str(
                    buf,
                    sort_x,
                    hdr_y,
                    sort_lbl,
                    Style::default().fg(theme.subtext_dim).bg(theme.sidebar_bg),
                );
                app.sidebar_sort_rect = Some(Rect::new(sort_x, hdr_y, sort_w, 1));
                sort_x.saturating_sub(1)
            } else {
                div_x
            };
            // Generous click target across the entire ` ▼  agents ` header!
            app.sidebar_agents_toggle_rect = Some(Rect::new(
                area.x,
                hdr_y,
                toggle_end.saturating_sub(area.x),
                1,
            ));
        }

        if !app.agents_collapsed {
            let list_start_y = split_y + 2;
            let focused_pk = app.focused_pane_key();
            if agents.is_empty() {
                if list_start_y < bottom_bar_y {
                    put_str(
                        buf,
                        content_x + 1,
                        list_start_y,
                        &truncate_str(
                            "no active agents",
                            inner_content_w.saturating_sub(1) as usize,
                        ),
                        Style::default().fg(theme.muted).bg(theme.sidebar_bg),
                    );
                }
            } else {
                for (ai, ag) in agents.iter().enumerate() {
                    let ay = list_start_y + ai as u16;
                    if ay >= bottom_bar_y {
                        break;
                    }
                    let is_focused = focused_pk.as_deref() == Some(ag.pane_key.as_str());
                    let row_bg = if is_focused {
                        theme.active_row_bg
                    } else {
                        theme.sidebar_bg
                    };
                    let (glyph, gcol) = state_indicator(
                        ag.state,
                        app.config.status_indicators,
                        theme,
                        app.spinner_tick,
                    );
                    fill_rect(
                        buf,
                        Rect::new(area.x, ay, inner_w, 1),
                        ' ',
                        Style::default().bg(row_bg),
                    );
                    put_str(
                        buf,
                        content_x,
                        ay,
                        glyph,
                        Style::default().fg(gcol).bg(row_bg),
                    );
                    let right_str = if ag.tab_id == "__seat__" {
                        format!("{}:seat", ag.machine_code)
                    } else {
                        format!("{}:{}", ag.machine_code, ag.pane_id)
                    };
                    let right_w = right_str.chars().count() as u16;
                    let max_left = right_edge.saturating_sub(content_x + 2 + right_w + 1) as usize;
                    let state_hint = match ag.state {
                        AgentState::Working => " · work",
                        AgentState::Blocked => " · wait",
                        AgentState::Done => " · done",
                        AgentState::Idle => " · idle",
                        _ => "",
                    };
                    let left_text = if max_left >= ag.agent_kind.len() + state_hint.len() {
                        format!("{}{state_hint}", ag.agent_kind)
                    } else {
                        ag.agent_kind.clone()
                    };
                    put_str(
                        buf,
                        content_x + 2,
                        ay,
                        &truncate_str(&left_text, max_left),
                        Style::default()
                            .fg(if is_focused
                                || matches!(
                                    ag.state,
                                    AgentState::Working | AgentState::Blocked | AgentState::Done
                                )
                            {
                                theme.text
                            } else {
                                theme.subtext
                            })
                            .bg(row_bg),
                    );
                    put_str(
                        buf,
                        right_edge.saturating_sub(right_w),
                        ay,
                        &right_str,
                        Style::default().fg(theme.muted).bg(row_bg),
                    );
                    app.agent_hitboxes.push((
                        ag.machine_id.clone(),
                        ag.workspace_id.clone(),
                        ag.tab_id.clone(),
                        ag.pane_id.clone(),
                        Rect::new(area.x, ay, inner_w, 1),
                    ));
                }
            }
        }
    }

    // === UPPER TREE: Clean `machine -> workspace -> tab -> agent/pane` with large ` ▼ `/` ▶ ` toggles + right-side `+` / `×` quick actions! ===
    struct TreeRow {
        indent_off: u16,
        lead_glyph: String,
        lead_col: Color,
        primary: String,
        primary_style: Style,
        secondary: String,
        right_badge: String,
        right_style: Style,
        row_bg: Color,
        toggle_hit: Option<(u16, u16, TreeHitAction)>, // (x_abs, width, action)
        select_hit: Option<(u16, TreeHitAction)>,      // (x_abs, action)
        add_hit: Option<TreeHitAction>,                // `+` quick-create button
        close_hit: Option<TreeHitAction>,              // `×` quick-close button
        is_focus_anchor: bool,
    }

    let tree_vis_h = split_y.saturating_sub(tree_start_y) as usize;
    let active_mid = app.active_machine_id.as_str();
    let active_wid = app.active_workspace().map(|w| w.id.as_str());
    let active_tid = app.active_tab().map(|t| t.id.as_str());
    let focused_pk = app.focused_pane_key();

    let mut rows: Vec<TreeRow> = Vec::with_capacity(24);
    for (mi, m) in app.machines.iter().enumerate() {
        if mi > 0 {
            rows.push(TreeRow {
                indent_off: 0,
                lead_glyph: String::new(),
                lead_col: theme.muted,
                primary: String::new(),
                primary_style: Style::default().bg(theme.sidebar_bg),
                secondary: String::new(),
                right_badge: String::new(),
                right_style: Style::default().bg(theme.sidebar_bg),
                row_bg: theme.sidebar_bg,
                toggle_hit: None,
                select_hit: None,
                add_hit: None,
                close_hit: None,
                is_focus_anchor: false,
            });
        }

        let m_exp = app.expanded_machines.contains(&m.id);
        let is_m_active = m.id == active_mid;
        let m_chev = if m_exp { "▼" } else { "▶" };
        let m_badge = if !m.is_local {
            if let Some(ms) = m.latency_ms {
                format!("{ms}ms")
            } else {
                m.code.clone()
            }
        } else {
            m.code.clone()
        };
        let m_sel_x = content_x + 2;
        rows.push(TreeRow {
            indent_off: 0,
            lead_glyph: m_chev.into(),
            lead_col: if is_m_active || m.is_connected() {
                theme.subtext
            } else {
                theme.muted
            },
            primary: m.slug.clone(),
            primary_style: Style::default()
                .fg(if is_m_active || m.is_connected() {
                    theme.text
                } else {
                    theme.muted
                })
                .bg(theme.sidebar_bg)
                .add_modifier(Modifier::BOLD),
            secondary: if !m.is_local && m.is_connected() {
                "peer".into()
            } else {
                String::new()
            },
            right_badge: m_badge,
            right_style: Style::default().fg(theme.muted).bg(theme.sidebar_bg),
            row_bg: theme.sidebar_bg,
            toggle_hit: Some((area.x, m_sel_x.saturating_sub(area.x), TreeHitAction::ToggleMachine(m.id.clone()))),
            select_hit: Some((m_sel_x, TreeHitAction::SelectMachine(m.id.clone()))),
            add_hit: if m.is_connected() {
                Some(TreeHitAction::QuickAddWorkspace(m.id.clone()))
            } else {
                None
            },
            close_hit: None,
            is_focus_anchor: is_m_active && !m_exp,
        });

        if !m_exp {
            continue;
        }
        let Some(sess) = app.sessions_by_machine.get(&m.id) else {
            continue;
        };

        for ws in &sess.workspaces {
            let ws_key = format!("{}:{}", m.id, ws.id);
            let ws_exp = app.expanded_workspaces.contains(&ws_key);
            let is_ws_active = is_m_active && active_wid == Some(ws.id.as_str());
            let ws_bg = if is_ws_active && app.mode == TuiMode::Navigate {
                theme.selection_bg
            } else {
                theme.sidebar_bg
            };
            let ws_chev = if ws_exp { "▼" } else { "▶" };
            let ws_sel_x = content_x + 4;
            rows.push(TreeRow {
                indent_off: 2,
                lead_glyph: ws_chev.into(),
                lead_col: if is_ws_active {
                    theme.subtext
                } else {
                    theme.muted
                },
                primary: ws.name.clone(),
                primary_style: Style::default()
                    .fg(if is_ws_active {
                        theme.text
                    } else {
                        theme.subtext
                    })
                    .bg(ws_bg)
                    .add_modifier(if is_ws_active {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
                secondary: String::new(),
                right_badge: ws.id.clone(),
                right_style: Style::default().fg(theme.muted).bg(ws_bg),
                row_bg: ws_bg,
                toggle_hit: Some((
                    area.x,
                    ws_sel_x.saturating_sub(area.x),
                    TreeHitAction::ToggleWorkspace(m.id.clone(), ws.id.clone()),
                )),
                select_hit: Some((
                    ws_sel_x,
                    TreeHitAction::SelectWorkspace(m.id.clone(), ws.id.clone()),
                )),
                add_hit: Some(TreeHitAction::QuickAddTab(m.id.clone(), ws.id.clone())),
                close_hit: Some(TreeHitAction::CloseWorkspace(m.id.clone(), ws.id.clone())),
                is_focus_anchor: is_ws_active && !ws_exp,
            });

            if !ws_exp {
                continue;
            }

            // Tab rows (`SelectTab` — click focuses tab; `+` or double-click creates new pane; `×` closes tab!)
            for tab in &ws.tabs {
                let tab_key = format!("{}:{}:{}", m.id, ws.id, tab.id);
                let tab_exp = app.expanded_tabs.contains(&tab_key);
                let is_tab_active =
                    is_ws_active && active_tid == Some(tab.id.as_str());
                let tab_chev = if tab_exp { "▼" } else { "▶" };
                let tab_bg = theme.sidebar_bg;
                let tab_st = app.tab_aggregate_state(&m.id, tab);
                let tab_sec = if tab_st != AgentState::None && !tab_exp {
                    let (g, _) = state_indicator(
                        tab_st,
                        app.config.status_indicators,
                        theme,
                        app.spinner_tick,
                    );
                    if tab.panes.len() > 1 {
                        format!("{g} {}p", tab.panes.len())
                    } else {
                        g.to_string()
                    }
                } else if !tab_exp && tab.panes.len() > 1 {
                    format!("{}p", tab.panes.len())
                } else {
                    String::new()
                };
                let tab_sel_x = content_x + 6;
                rows.push(TreeRow {
                    indent_off: 4,
                    lead_glyph: tab_chev.into(),
                    lead_col: if is_tab_active {
                        theme.subtext
                    } else {
                        theme.muted
                    },
                    primary: tab.name.clone(),
                    primary_style: Style::default()
                        .fg(if is_tab_active {
                            theme.text
                        } else {
                            theme.subtext
                        })
                        .bg(tab_bg),
                    secondary: tab_sec,
                    right_badge: tab.id.clone(),
                    right_style: Style::default().fg(theme.muted).bg(tab_bg),
                    row_bg: tab_bg,
                    toggle_hit: Some((
                        area.x,
                        tab_sel_x.saturating_sub(area.x),
                        TreeHitAction::ToggleTab(m.id.clone(), ws.id.clone(), tab.id.clone()),
                    )),
                    select_hit: Some((
                        tab_sel_x,
                        TreeHitAction::SelectTab(m.id.clone(), ws.id.clone(), tab.id.clone()),
                    )),
                    add_hit: Some(TreeHitAction::QuickAddPane(
                        m.id.clone(),
                        ws.id.clone(),
                        tab.id.clone(),
                    )),
                    close_hit: Some(TreeHitAction::CloseTab(
                        m.id.clone(),
                        ws.id.clone(),
                        tab.id.clone(),
                    )),
                    is_focus_anchor: is_tab_active && !tab_exp,
                });

                if !tab_exp {
                    continue;
                }

                // Pane / Agent rows nested cleanly under each tab (`×` closes pane in 1 click!)
                for pane in &tab.panes {
                    let pk = pane_key(&m.id, &pane.seat_id);
                    let is_p_focused = focused_pk.as_deref() == Some(pk.as_str());
                    let p_bg = if is_p_focused {
                        theme.active_row_bg
                    } else {
                        theme.sidebar_bg
                    };
                    let (prog_label, glyph_str, glyph_col) = match app.pane_agent(&m.id, pane) {
                        Some((kind, st, custom_lbl)) => {
                            let (g, gc) = state_indicator(
                                st,
                                app.config.status_indicators,
                                theme,
                                app.spinner_tick,
                            );
                            let base = if !custom_lbl.is_empty()
                                && !custom_lbl.eq_ignore_ascii_case(&kind)
                            {
                                format!("{kind} ({custom_lbl})")
                            } else {
                                kind
                            };
                            let sh = match st {
                                AgentState::Working => format!("{base} · work"),
                                AgentState::Blocked => format!("{base} · wait"),
                                AgentState::Done => format!("{base} · done"),
                                _ => base,
                            };
                            (sh, g.to_string(), gc)
                        }
                        None => {
                            let lbl = if !pane.name.is_empty() {
                                pane.name.clone()
                            } else {
                                pane.program.clone()
                            };
                            (
                                lbl,
                                if is_p_focused { "●".into() } else { "·".into() },
                                if is_p_focused { theme.text } else { theme.muted },
                            )
                        }
                    };
                    rows.push(TreeRow {
                        indent_off: 6,
                        lead_glyph: glyph_str,
                        lead_col: glyph_col,
                        primary: prog_label,
                        primary_style: Style::default()
                            .fg(if is_p_focused {
                                theme.text
                            } else {
                                theme.subtext
                            })
                            .bg(p_bg)
                            .add_modifier(if is_p_focused {
                                Modifier::BOLD
                            } else {
                                Modifier::empty()
                            }),
                        secondary: String::new(),
                        right_badge: pane.id.clone(),
                        right_style: Style::default()
                            .fg(if is_p_focused {
                                theme.subtext
                            } else {
                                theme.muted
                            })
                            .bg(p_bg),
                        row_bg: p_bg,
                        toggle_hit: None,
                        select_hit: Some((
                            area.x,
                            TreeHitAction::SelectPane {
                                machine_id: m.id.clone(),
                                workspace_id: ws.id.clone(),
                                tab_id: tab.id.clone(),
                                pane_id: pane.id.clone(),
                                seat_id: pane.seat_id.clone(),
                            },
                        )),
                        add_hit: None,
                        close_hit: Some(TreeHitAction::ClosePane {
                            machine_id: m.id.clone(),
                            workspace_id: ws.id.clone(),
                            tab_id: tab.id.clone(),
                            pane_id: pane.id.clone(),
                            seat_id: pane.seat_id.clone(),
                        }),
                        is_focus_anchor: is_p_focused,
                    });
                }
            }
        }
    }

    // Auto-scroll tree so focused node is always visible
    let focus_idx = rows.iter().position(|r| r.is_focus_anchor).unwrap_or(0);
    let scroll_off = if tree_vis_h == 0 || rows.len() <= tree_vis_h {
        0
    } else if focus_idx >= tree_vis_h.saturating_sub(1) {
        (focus_idx + 2)
            .saturating_sub(tree_vis_h)
            .min(rows.len().saturating_sub(tree_vis_h))
    } else {
        0
    };

    // Fixed right-aligned action columns with generous 2-col breathing room between ID, `+`, and `×`!
    let close_x = div_x.saturating_sub(2);
    let add_x = close_x.saturating_sub(3);

    for (vi, row) in rows.iter().skip(scroll_off).take(tree_vis_h).enumerate() {
        let cy = tree_start_y + vi as u16;
        if row.row_bg != theme.sidebar_bg {
            fill_rect(
                buf,
                Rect::new(area.x, cy, inner_w, 1),
                ' ',
                Style::default().bg(row.row_bg),
            );
        }

        let badge_right = if row.add_hit.is_some() {
            add_x.saturating_sub(2)
        } else if row.close_hit.is_some() {
            close_x.saturating_sub(2)
        } else {
            right_edge
        };
        let badge_w = row.right_badge.chars().count() as u16;
        let rx = badge_right.saturating_sub(badge_w);
        let mut x = content_x + row.indent_off;
        if !row.lead_glyph.is_empty() {
            put_str(
                buf,
                x,
                cy,
                &row.lead_glyph,
                Style::default()
                    .fg(row.lead_col)
                    .bg(row.row_bg)
                    .add_modifier(if row.toggle_hit.is_some() {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            );
            x += row.lead_glyph.chars().count() as u16 + 1;
        }
        let max_pri = rx.saturating_sub(x + 1) as usize;
        if max_pri > 0 && !row.primary.is_empty() {
            let p_draw = truncate_str(&row.primary, max_pri);
            put_str(buf, x, cy, &p_draw, row.primary_style);
            x += p_draw.chars().count() as u16 + 1;
        }
        let max_sec = rx.saturating_sub(x + 1) as usize;
        if max_sec > 1 && !row.secondary.is_empty() {
            let s_draw = truncate_str(&row.secondary, max_sec);
            put_str(
                buf,
                x,
                cy,
                &s_draw,
                Style::default().fg(theme.muted).bg(row.row_bg),
            );
        }
        if !row.right_badge.is_empty() && rx < badge_right {
            put_str(buf, rx, cy, &row.right_badge, row.right_style);
        }

        // Right-aligned quick `+` (create) and `×` (close) buttons with forgiving 3-col hitboxes
        let mut action_start_x = div_x;
        if let Some(ref act) = row.add_hit
            && add_x > content_x + 8
        {
            put_str(
                buf,
                add_x,
                cy,
                "+",
                Style::default().fg(theme.subtext_dim).bg(row.row_bg),
            );
            let hx = add_x.saturating_sub(1);
            app.tree_hitboxes
                .push((act.clone(), Rect::new(hx, cy, 3, 1)));
            action_start_x = action_start_x.min(hx);
        }
        if let Some(ref act) = row.close_hit
            && close_x > content_x + 4
        {
            put_str(
                buf,
                close_x,
                cy,
                "×",
                Style::default()
                    .fg(if row.row_bg != theme.sidebar_bg {
                        theme.subtext
                    } else {
                        theme.muted
                    })
                    .bg(row.row_bg),
            );
            let hx = close_x.saturating_sub(1);
            app.tree_hitboxes
                .push((act.clone(), Rect::new(hx, cy, div_x.saturating_sub(hx), 1)));
            action_start_x = action_start_x.min(hx);
        }

        if let Some((tx, tw, ref act)) = row.toggle_hit {
            app.tree_hitboxes
                .push((act.clone(), Rect::new(tx, cy, tw, 1)));
        }
        if let Some((sx, ref act)) = row.select_hit {
            app.tree_hitboxes.push((
                act.clone(),
                Rect::new(sx, cy, action_start_x.saturating_sub(sx), 1),
            ));
        }
    }
}

fn draw_compact_sidebar(f: &mut Frame, area: Rect, app: &mut TuiApp) {
    let theme = app.theme;
    let buf = f.buffer_mut();
    fill_rect(buf, area, ' ', Style::default().bg(theme.sidebar_bg));

    let inner_w = area.width.saturating_sub(1);
    let div_x = area.x + inner_w;
    app.sidebar_divider_x = Some(div_x);

    for y in area.y..area.y + area.height {
        put_str(
            buf,
            div_x,
            y,
            "│",
            Style::default().fg(theme.divider).bg(theme.sidebar_bg),
        );
    }

    // Keep the expand icon ` » ` pinned at the very top (`row 0`) with the exact same
    // 3-col size as ` « ` when expanded — nothing else renders while collapsed!
    let exp_btn = " » ";
    let exp_w = exp_btn.chars().count() as u16;
    let exp_x = area.x + inner_w.saturating_sub(exp_w);
    put_str(
        buf,
        exp_x,
        area.y,
        exp_btn,
        Style::default().fg(theme.subtext_dim).bg(theme.sidebar_bg),
    );
    app.sidebar_collapse_rect = Some(Rect::new(area.x, area.y, inner_w.max(exp_w), 1));

    // Align bottom row flush with `panel_bg` and the right-hand thin info bar
    if area.height >= 2 {
        let bot_y = area.y + area.height - 1;
        let bar_bg = theme.panel_bg;
        fill_rect(
            buf,
            Rect::new(area.x, bot_y, inner_w, 1),
            ' ',
            Style::default().bg(bar_bg),
        );
        put_str(
            buf,
            div_x,
            bot_y,
            "│",
            Style::default().fg(theme.divider).bg(bar_bg),
        );
    }
}

/// Maximum-Viewport Split Pane Area with Shared 1-Cell Borders:
/// - Single pane (or zoomed): 100% edge-to-edge PTY canvas with ZERO borders & ZERO header bars!
/// - Split panes: panes share ONE single 1-cell border (`│` / `─` with crisp `┼`/`┬`/`┴`/`├`/`┤` intersections),
///   highlighting ONLY the seam segments touching the focused pane (no boxes-in-boxes!).
fn draw_pane_area(f: &mut Frame, area: Rect, app: &mut TuiApp, canvas_bg: Color) {
    let theme = app.theme;

    // Full-pane live PTY view when attached directly to a Seat Agent from the `agents` menu!
    if let Some(seat) = app.attached_seat.clone() {
        app.split_dividers.clear();
        if area.width == 0 || area.height == 0 {
            return;
        }
        let pkey = pane_key(&seat.machine_id, &seat.seat_id);
        app.pane_hitboxes.push(PaneHit {
            pane_key: pkey.clone(),
            machine_id: seat.machine_id.clone(),
            seat_id: seat.seat_id.clone(),
            is_pinned: false,
            outer: area,
            inner: area,
        });
        let show_cursor = app.modal == ModalState::None && app.mode == TuiMode::Normal;
        let child_cursor_vis = app.pty_cursor_visible.get(&pkey).copied().unwrap_or(true);
        let mut cursor_pos: Option<(u16, u16)> = None;
        let snap = app.pty_snapshots.get(&pkey);
        let sel = app.selection.as_ref().filter(|s| s.pane_key == pkey);
        let scrolled = app.pane_scroll_offsets.get(&pkey).copied().unwrap_or(0) > 0;

        if snap.is_some() {
            render_pty_grid(
                f.buffer_mut(),
                area,
                snap,
                sel,
                show_cursor && !scrolled && child_cursor_vis,
                theme,
                canvas_bg,
                &mut cursor_pos,
            );
            if scrolled && app.config.pane_scrollbars && area.width >= 4 && area.height >= 2 {
                let sx = area.x + area.width - 1;
                let off = app.pane_scroll_offsets.get(&pkey).copied().unwrap_or(0);
                let h = area.height as usize;
                let thumb_h = (h / 4).max(1);
                let max_off = 200usize;
                let ratio_from_bottom = (off.min(max_off) * h.saturating_sub(thumb_h)) / max_off;
                let thumb_start = h.saturating_sub(thumb_h).saturating_sub(ratio_from_bottom);
                for i in 0..h {
                    let sy = area.y + i as u16;
                    let is_thumb = i >= thumb_start && i < thumb_start + thumb_h;
                    put_str(
                        f.buffer_mut(),
                        sx,
                        sy,
                        "▐",
                        Style::default()
                            .fg(if is_thumb { theme.accent } else { theme.border_dim })
                            .bg(canvas_bg),
                    );
                }
                let badge = format!(" scroll +{off} ");
                let bx = area.x + area.width.saturating_sub(badge.chars().count() as u16 + 1);
                put_str(
                    f.buffer_mut(),
                    bx,
                    area.y,
                    &badge,
                    Style::default()
                        .fg(theme.text)
                        .bg(theme.selection_bg)
                        .add_modifier(Modifier::BOLD),
                );
            }
        } else {
            fill_rect(f.buffer_mut(), area, ' ', Style::default().bg(canvas_bg));
            let msg = format!(
                "Attaching to seat {} ({}) on {}...",
                seat.role,
                seat.seat_id,
                app.machine_tag(&seat.machine_id)
            );
            let msg_t = truncate_str(&msg, area.width.saturating_sub(2) as usize);
            let x = area.x + area.width.saturating_sub(msg_t.chars().count() as u16) / 2;
            let y = area.y + area.height / 2;
            put_str(
                f.buffer_mut(),
                x,
                y,
                &msg_t,
                Style::default().fg(theme.muted).bg(canvas_bg),
            );
        }

        if let Some((cx, cy)) = cursor_pos {
            f.set_cursor_position((cx, cy));
        }
        return;
    }

    let (layout_rects, split_divs) = app.current_tab_pane_layout(area);
    app.split_dividers = split_divs;
    if layout_rects.is_empty() {
        fill_rect(f.buffer_mut(), area, ' ', Style::default().bg(canvas_bg));
        let msg = "No open panes. Click + new or press Ctrl+b Space.";
        let x = area.x + area.width.saturating_sub(msg.chars().count() as u16) / 2;
        let y = area.y + area.height / 2;
        put_str(
            f.buffer_mut(),
            x,
            y,
            msg,
            Style::default().fg(theme.muted).bg(canvas_bg),
        );
        return;
    }

    let is_split = layout_rects.len() > 1;
    let is_zoomed = app.is_current_tab_zoomed() && is_split;
    let focused_pk = app.focused_pane_key();
    let pinned_set: Vec<String> = app
        .current_tab_key()
        .and_then(|tk| app.pinned_splits.get(&tk))
        .map(|pins| pins.iter().map(|p| pane_key(&p.machine_id, &p.seat_id)).collect())
        .unwrap_or_default();

    let draw_list: Vec<(String, Rect)> = if is_zoomed {
        if let Some(ref fk) = focused_pk {
            vec![(fk.clone(), area)]
        } else {
            vec![(layout_rects[0].0.clone(), area)]
        }
    } else {
        layout_rects
    };

    let show_cursor = app.modal == ModalState::None && app.mode == TuiMode::Normal;
    let mut cursor_pos: Option<(u16, u16)> = None;
    let mut focused_rect: Option<Rect> = None;

    for (pkey, rect) in &draw_list {
        if rect.width == 0 || rect.height == 0 {
            continue;
        }
        let is_focused = focused_pk.as_deref() == Some(pkey.as_str());
        if is_focused {
            focused_rect = Some(*rect);
        }
        let is_pinned = !pinned_set.is_empty() && pinned_set.iter().any(|k| k == pkey);
        let (mid, seat_id) = split_pane_key(pkey);

        app.pane_hitboxes.push(PaneHit {
            pane_key: pkey.clone(),
            machine_id: mid.to_string(),
            seat_id: seat_id.to_string(),
            is_pinned,
            outer: *rect,
            inner: *rect,
        });

        let snap = app.pty_snapshots.get(pkey);
        let sel = app
            .selection
            .as_ref()
            .filter(|s| s.pane_key == *pkey);
        let scrolled = app.pane_scroll_offsets.get(pkey).copied().unwrap_or(0) > 0;
        let child_cursor_vis = app.pty_cursor_visible.get(pkey).copied().unwrap_or(true);

        render_pty_grid(
            f.buffer_mut(),
            *rect,
            snap,
            sel,
            is_focused && show_cursor && !scrolled && child_cursor_vis,
            theme,
            canvas_bg,
            &mut cursor_pos,
        );

        // Scrollbar & scrollback badge when scrolled up
        if scrolled && app.config.pane_scrollbars && rect.width >= 4 && rect.height >= 2 {
            let sx = rect.x + rect.width - 1;
            let off = app.pane_scroll_offsets.get(pkey).copied().unwrap_or(0);
            let h = rect.height as usize;
            let thumb_h = (h / 4).max(1);
            let max_off = 200usize;
            let ratio_from_bottom = (off.min(max_off) * h.saturating_sub(thumb_h)) / max_off;
            let thumb_start = h.saturating_sub(thumb_h).saturating_sub(ratio_from_bottom);
            for i in 0..h {
                let sy = rect.y + i as u16;
                let is_thumb = i >= thumb_start && i < thumb_start + thumb_h;
                put_str(
                    f.buffer_mut(),
                    sx,
                    sy,
                    "▐",
                    Style::default()
                        .fg(if is_thumb { theme.accent } else { theme.border_dim })
                        .bg(canvas_bg),
                );
            }
            let badge = format!(" scroll +{off} ");
            let bx = rect.x + rect.width.saturating_sub(badge.chars().count() as u16 + 1);
            put_str(
                f.buffer_mut(),
                bx,
                rect.y,
                &badge,
                Style::default()
                    .fg(theme.text)
                    .bg(theme.selection_bg)
                    .add_modifier(Modifier::BOLD),
            );
        }
    }

    // Draw shared 1-cell split seams (`│`, `─`, `┼`, `┬`, `┴`, `├`, `┤`) with ZERO boxes-in-boxes!
    if is_split
        && !is_zoomed
        && app.config.pane_borders != PaneBordersMode::Off
        && !app.split_dividers.is_empty()
        && area.width > 0
        && area.height > 0
    {
        draw_shared_split_seams(
            f.buffer_mut(),
            area,
            &app.split_dividers,
            focused_rect,
            app.sidebar_divider_x,
            &app.drag_resize,
            theme,
            canvas_bg,
        );
    }

    if let Some((cx, cy)) = cursor_pos {
        f.set_cursor_position((cx, cy));
    }
}

/// Renders crisp single-cell shared split borders with exact box-drawing T-junctions & crosses (`┼`/`┬`/`┴`/`├`/`┤`)
/// and highlights only the seam segments bordering the focused pane (or actively dragged divider).
#[allow(clippy::too_many_arguments)]
fn draw_shared_split_seams(
    buf: &mut Buffer,
    area: Rect,
    dividers: &[(Vec<bool>, SplitAxis, Rect, Rect)],
    focused_rect: Option<Rect>,
    sidebar_div_x: Option<u16>,
    drag_resize: &Option<crate::tui::DragResizeState>,
    theme: ThemePalette,
    canvas_bg: Color,
) {
    use std::cell::RefCell;

    const UP: u8 = 1;
    const DOWN: u8 = 2;
    const LEFT: u8 = 4;
    const RIGHT: u8 = 8;

    let w = area.width as usize;
    let h = area.height as usize;
    let total = w * h;

    thread_local! {
        // Zero-alloc per-frame scratch: (mask, dragged_flag, touched_indices)
        static SEAM_SCRATCH: RefCell<(Vec<u8>, Vec<u8>, Vec<usize>)> =
            const { RefCell::new((Vec::new(), Vec::new(), Vec::new())) };
    }

    SEAM_SCRATCH.with(|cell| {
        let (mask, dragged, touched) = &mut *cell.borrow_mut();
        if mask.len() < total {
            mask.resize(total, 0);
            dragged.resize(total, 0);
        }
        touched.clear();

        let mark = |mask: &mut [u8], touched: &mut Vec<usize>, idx: usize, bits: u8| {
            if mask[idx] == 0 {
                touched.push(idx);
            }
            mask[idx] |= bits;
        };

        let active_drag_path = match drag_resize {
            Some(crate::tui::DragResizeState::SplitBorder { path, .. }) => Some(path.as_slice()),
            _ => None,
        };

        for (path, axis, seam, _) in dividers {
            let is_dragged = active_drag_path == Some(path.as_slice());
            match axis {
                SplitAxis::Vertical => {
                    if seam.x < area.x || seam.x >= area.x + area.width {
                        continue;
                    }
                    let gx = (seam.x - area.x) as usize;
                    let y0 = seam.y.max(area.y);
                    let y1 = seam.y.saturating_add(seam.height).min(area.y + area.height);
                    for y in y0..y1 {
                        let idx = (y - area.y) as usize * w + gx;
                        mark(mask, touched, idx, UP | DOWN);
                        if is_dragged {
                            dragged[idx] = 1;
                        }
                    }
                    if y0 > area.y {
                        let idx = (y0 - 1 - area.y) as usize * w + gx;
                        if mask[idx] != 0 {
                            mask[idx] |= DOWN;
                        }
                    }
                    if y1 < area.y + area.height {
                        let idx = (y1 - area.y) as usize * w + gx;
                        if mask[idx] != 0 {
                            mask[idx] |= UP;
                        }
                    }
                }
                SplitAxis::Horizontal => {
                    if seam.y < area.y || seam.y >= area.y + area.height {
                        continue;
                    }
                    let gy = (seam.y - area.y) as usize;
                    let x0 = seam.x.max(area.x);
                    let x1 = seam.x.saturating_add(seam.width).min(area.x + area.width);
                    let row_off = gy * w;
                    for x in x0..x1 {
                        let idx = row_off + (x - area.x) as usize;
                        mark(mask, touched, idx, LEFT | RIGHT);
                        if is_dragged {
                            dragged[idx] = 1;
                        }
                    }
                    if x0 > area.x {
                        let idx = row_off + (x0 - 1 - area.x) as usize;
                        if mask[idx] != 0 {
                            mask[idx] |= RIGHT;
                        }
                    }
                    if x1 < area.x + area.width {
                        let idx = row_off + (x1 - area.x) as usize;
                        if mask[idx] != 0 {
                            mask[idx] |= LEFT;
                        }
                    }
                }
            }
        }

        // Second pass: ensure T-junctions connect regardless of divider traversal order
        for (_, axis, seam, _) in dividers {
            match axis {
                SplitAxis::Vertical => {
                    if seam.x < area.x || seam.x >= area.x + area.width {
                        continue;
                    }
                    let gx = (seam.x - area.x) as usize;
                    let y0 = seam.y.max(area.y);
                    let y1 = seam.y.saturating_add(seam.height).min(area.y + area.height);
                    if y0 > area.y {
                        let idx = (y0 - 1 - area.y) as usize * w + gx;
                        if mask[idx] != 0 {
                            mask[idx] |= DOWN;
                        }
                    }
                    if y1 < area.y + area.height {
                        let idx = (y1 - area.y) as usize * w + gx;
                        if mask[idx] != 0 {
                            mask[idx] |= UP;
                        }
                    }
                }
                SplitAxis::Horizontal => {
                    if seam.y < area.y || seam.y >= area.y + area.height {
                        continue;
                    }
                    let gy = (seam.y - area.y) as usize;
                    let row_off = gy * w;
                    let x0 = seam.x.max(area.x);
                    let x1 = seam.x.saturating_add(seam.width).min(area.x + area.width);
                    if x0 > area.x {
                        let idx = row_off + (x0 - 1 - area.x) as usize;
                        if mask[idx] != 0 {
                            mask[idx] |= RIGHT;
                        }
                    } else if let Some(sdiv_x) = sidebar_div_x
                        && sdiv_x + 1 == area.x
                    {
                        put_str(
                            buf,
                            sdiv_x,
                            seam.y,
                            "├",
                            Style::default().fg(theme.divider).bg(theme.sidebar_bg),
                        );
                    }
                    if x1 < area.x + area.width {
                        let idx = row_off + (x1 - area.x) as usize;
                        if mask[idx] != 0 {
                            mask[idx] |= LEFT;
                        }
                    }
                }
            }
        }

        let focused_col = theme.accent;

        if let (Some(sdiv_x), Some(fr)) = (sidebar_div_x, focused_rect)
            && sdiv_x + 1 == area.x
            && fr.x == area.x
        {
            let y0 = fr.y.max(area.y);
            let y1 = fr.y.saturating_add(fr.height).min(area.y + area.height);
            for y in y0..y1 {
                put_str(
                    buf,
                    sdiv_x,
                    y,
                    "│",
                    Style::default().fg(focused_col).bg(theme.sidebar_bg),
                );
            }
            if fr.y > area.y {
                let gy_top = (fr.y - 1 - area.y) as usize;
                if (mask[gy_top * w] & (LEFT | RIGHT)) != 0 {
                    put_str(
                        buf,
                        sdiv_x,
                        fr.y - 1,
                        "┌",
                        Style::default().fg(focused_col).bg(theme.sidebar_bg),
                    );
                }
            }
            let bot_y = fr.y.saturating_add(fr.height);
            if bot_y < area.y + area.height {
                let gy_bot = (bot_y - area.y) as usize;
                if (mask[gy_bot * w] & (LEFT | RIGHT)) != 0 {
                    put_str(
                        buf,
                        sdiv_x,
                        bot_y,
                        "└",
                        Style::default().fg(focused_col).bg(theme.sidebar_bg),
                    );
                }
            }
        }

        // Iterate ONLY touched seam cells (O(perimeter) instead of O(w * h)!) and clear in-place!
        for &idx in touched.iter() {
            let m = mask[idx];
            let is_drag = dragged[idx] != 0;
            mask[idx] = 0;
            dragged[idx] = 0;
            if m == 0 {
                continue;
            }
            let gy = idx / w;
            let gx = idx - gy * w;
            let x = area.x + gx as u16;
            let y = area.y + gy as u16;
            let base_ch = match m {
                v if v == (UP | DOWN | LEFT | RIGHT) => "┼",
                v if v == (DOWN | LEFT | RIGHT) => "┬",
                v if v == (UP | LEFT | RIGHT) => "┴",
                v if v == (UP | DOWN | RIGHT) => "├",
                v if v == (UP | DOWN | LEFT) => "┤",
                v if v == (DOWN | RIGHT) => "┌",
                v if v == (DOWN | LEFT) => "┐",
                v if v == (UP | RIGHT) => "└",
                v if v == (UP | LEFT) => "┘",
                v if (v & (LEFT | RIGHT)) != 0 && (v & (UP | DOWN)) == 0 => "─",
                _ => "│",
            };

            let focused_glyph: Option<&'static str> = focused_rect.and_then(|fr| {
                let on_left = x + 1 == fr.x;
                let on_right = x == fr.x.saturating_add(fr.width);
                let in_y = y >= fr.y && y < fr.y.saturating_add(fr.height);
                let on_top = y + 1 == fr.y;
                let on_bot = y == fr.y.saturating_add(fr.height);
                let in_x = x >= fr.x && x < fr.x.saturating_add(fr.width);

                if (on_left || on_right) && in_y {
                    if (m & (UP | DOWN)) != 0 {
                        Some("│")
                    } else {
                        None
                    }
                } else if (on_top || on_bot) && in_x {
                    if (m & (LEFT | RIGHT)) != 0 {
                        Some("─")
                    } else {
                        None
                    }
                } else if (on_left || on_right) && (on_top || on_bot) {
                    let fmask = if on_left && on_top {
                        m & (DOWN | RIGHT)
                    } else if on_right && on_top {
                        m & (DOWN | LEFT)
                    } else if on_left && on_bot {
                        m & (UP | RIGHT)
                    } else {
                        m & (UP | LEFT)
                    };
                    match fmask {
                        v if v == (DOWN | RIGHT) => Some("┌"),
                        v if v == (DOWN | LEFT) => Some("┐"),
                        v if v == (UP | RIGHT) => Some("└"),
                        v if v == (UP | LEFT) => Some("┘"),
                        _ => None,
                    }
                } else {
                    None
                }
            });

            let (ch, fg) = if is_drag {
                (base_ch, theme.accent)
            } else if let Some(fch) = focused_glyph {
                (fch, focused_col)
            } else {
                (base_ch, theme.pane_border)
            };
            put_str(buf, x, y, ch, Style::default().fg(fg).bg(canvas_bg));
        }
    });
}

/// Thin 1-Row Bottom Machine Information Bar:
/// Left: active host + live RTT latency (`● ai-server · <1ms` / `⇄ laptop · 43ms`), peer latency pills,
///       focused immutable target (`mv48v:w4:t9:p20`), active program / agent state (+ `[Z]` if zoomed)
/// Right: compact key hints (`^b space new · ^b v/- split · ^b ? keys · ^q quit`)
fn draw_status_footer(f: &mut Frame, area: Rect, app: &mut TuiApp, theme: ThemePalette) {
    let buf = f.buffer_mut();
    let bar_bg = theme.panel_bg;
    fill_rect(buf, area, ' ', Style::default().bg(bar_bg));

    // Right-aligned compact key hints (leave generous room for host latency + target + agent state!)
    let hints = if area.width >= 136 {
        "^b space new · ^b v/V/-/_ split · ^b ? keys · ^q quit"
    } else if area.width >= 122 {
        "^b space new · ^b v/- split · ^b ? keys · ^q quit"
    } else if area.width >= 76 {
        "^b space new · ^b ? keys · ^q quit"
    } else {
        "^b ? · ^q"
    };
    let hints_w = hints.chars().count() as u16;
    let right_limit = area.x + area.width;
    let rx = if area.width > hints_w + 26 {
        let hx = right_limit.saturating_sub(hints_w + 1);
        put_str(
            buf,
            hx,
            area.y,
            hints,
            Style::default().fg(theme.muted).bg(bar_bg),
        );
        hx.saturating_sub(2)
    } else {
        right_limit.saturating_sub(1)
    };

    let mut lx = area.x + 1;

    // 1. Active Host + Live RTT Latency!
    if let Some(m) = app.machine_by_id(&app.active_machine_id) {
        let icon = if m.is_local {
            "●"
        } else if m.is_connected() {
            "⇄"
        } else {
            "○"
        };
        let lat_str = if !m.is_connected() {
            "offline".to_string()
        } else if m.is_local {
            match m.latency_ms {
                Some(0) | None => "<1ms".to_string(),
                Some(ms) => format!("{ms}ms"),
            }
        } else {
            m.latency_ms
                .map(|ms| format!("{ms}ms"))
                .unwrap_or_else(|| "peer".to_string())
        };
        let host_txt = format!("{icon} {} ", m.slug);
        let host_w = host_txt.chars().count() as u16;
        if lx + host_w < rx {
            put_str(
                buf,
                lx,
                area.y,
                &host_txt,
                Style::default()
                    .fg(theme.text)
                    .bg(bar_bg)
                    .add_modifier(Modifier::BOLD),
            );
            lx += host_w;
        }
        let lat_w = lat_str.chars().count() as u16;
        if lx + lat_w < rx {
            put_str(
                buf,
                lx,
                area.y,
                &lat_str,
                Style::default()
                    .fg(if m.is_connected() {
                        theme.subtext
                    } else {
                        theme.danger
                    })
                    .bg(bar_bg),
            );
            lx += lat_w;
        }
    }

    // 2. Other Connected Peer Latencies (clickable to switch host — zero MachineInfo clones!)
    let mut peer_hits: Vec<(String, Rect)> = Vec::new();
    for peer in app.machines.iter().filter(|m| m.id != app.active_machine_id) {
        let lat = if !peer.is_connected() {
            "off".to_string()
        } else if peer.is_local {
            "<1ms".to_string()
        } else {
            peer.latency_ms
                .map(|ms| format!("{ms}ms"))
                .unwrap_or_else(|| "peer".to_string())
        };
        let chunk = format!("{} {lat}", peer.slug);
        let cw = chunk.chars().count() as u16;
        if lx + 3 + cw >= rx {
            break;
        }
        put_str(
            buf,
            lx,
            area.y,
            " · ",
            Style::default().fg(theme.divider).bg(bar_bg),
        );
        lx += 3;
        put_str(
            buf,
            lx,
            area.y,
            &chunk,
            Style::default()
                .fg(if peer.is_connected() {
                    theme.subtext_dim
                } else {
                    theme.muted
                })
                .bg(bar_bg),
        );
        peer_hits.push((peer.id.clone(), Rect::new(lx, area.y, cw, 1)));
        lx += cw;
    }
    app.top_machine_hitboxes.extend(peer_hits);

    // 3. Focused Immutable Target + Active Program / Agent State (+ `[Z]` zoom badge)
    if let Some(meta) = app.focused_pane_meta() {
        let target_w = meta.short_target.chars().count() as u16;
        if lx + 3 + target_w < rx {
            put_str(
                buf,
                lx,
                area.y,
                " │ ",
                Style::default().fg(theme.divider).bg(bar_bg),
            );
            lx += 3;
            put_str(
                buf,
                lx,
                area.y,
                &meta.short_target,
                Style::default().fg(theme.subtext).bg(bar_bg),
            );
            lx += target_w;
        }

        let prog = meta.agent_kind.as_deref().unwrap_or(meta.program.as_str());
        let is_exited = app.pty_alive.get(&meta.key) == Some(&false);
        let state_str = if is_exited {
            format!("{prog} · exited (type to restart)")
        } else if meta.state != AgentState::None {
            format!("{prog} · {}", meta.state.label())
        } else {
            prog.to_string()
        };
        let zoom_tag = if app.is_current_tab_zoomed() {
            "[Z] "
        } else {
            ""
        };
        let full_prog = format!("{zoom_tag}{state_str}");
        let rem = rx.saturating_sub(lx + 3) as usize;
        if rem >= 2 {
            put_str(
                buf,
                lx,
                area.y,
                " · ",
                Style::default().fg(theme.divider).bg(bar_bg),
            );
            lx += 3;
            let drawn = truncate_str(&full_prog, rem);
            let fg = if is_exited {
                theme.warning
            } else if matches!(meta.state, AgentState::Working | AgentState::Blocked) {
                theme.text
            } else {
                theme.muted
            };
            put_str(buf, lx, area.y, &drawn, Style::default().fg(fg).bg(bar_bg));
        }
    } else if !app.daemon_connected && lx + 14 < rx {
        put_str(
            buf,
            lx + 2,
            area.y,
            "reconnecting…",
            Style::default().fg(theme.warning).bg(bar_bg),
        );
    }
}

fn draw_mode_bar(f: &mut Frame, area: Rect, app: &TuiApp, theme: ThemePalette) {
    let buf = f.buffer_mut();
    fill_rect(buf, area, ' ', Style::default().bg(theme.surface));

    let (badge, badge_bg, hints): (&str, Color, &[(&str, &str)]) = match app.mode {
        TuiMode::Prefix => (
            " PREFIX ",
            theme.accent,
            &[
                ("space", "create new"),
                ("/", "message"),
                ("a", "agent"),
                ("g", "go to"),
                ("v/-", "split"),
                ("S", "pin peer"),
                ("?", "keybinds"),
            ],
        ),
        TuiMode::Navigate => (
            " NAVIGATE ",
            theme.accent,
            &[
                ("esc", "back"),
                ("↑/↓", "workspace"),
                ("h/j/k/l", "pane"),
                ("tab", "cycle"),
                ("?", "keybinds"),
            ],
        ),
        TuiMode::Resize => (
            " RESIZE ",
            theme.cycle,
            &[("h/l", "width"), ("j/k", "height"), ("esc", "done")],
        ),
        TuiMode::Normal => return,
    };

    let mut x = area.x;
    put_str(
        buf,
        x,
        area.y,
        badge,
        Style::default()
            .fg(theme.accent_fg)
            .bg(badge_bg)
            .add_modifier(Modifier::BOLD),
    );
    x += badge.chars().count() as u16;

    for (i, (k, desc)) in hints.iter().enumerate() {
        if x + 4 >= area.x + area.width {
            break;
        }
        x += if i == 0 { 1 } else { 2 };
        put_str(
            buf,
            x,
            area.y,
            k,
            Style::default()
                .fg(theme.accent)
                .bg(theme.surface)
                .add_modifier(Modifier::BOLD),
        );
        x += k.chars().count() as u16 + 1;
        put_str(
            buf,
            x,
            area.y,
            desc,
            Style::default().fg(theme.muted).bg(theme.surface),
        );
        x += desc.chars().count() as u16;
    }
}

/// Clean, single-flow `+ new` popover:
/// - Top bar: clickable horizontal Host pills (`host  [ ● ai-server ]  ⇄ laptop 44ms`)
/// - Section 1 (`CREATE`): `+ workspace`, `+ tab`, `+ agent` with plain-English destination hints
/// - Section 2 (`SPLIT CURRENT PANE`): `→ split right`, `← split left`, `↓ split down`, `↑ split up` with shortcut hints
/// - One click on a host switches target host; one click on any action creates immediately!
fn draw_create_new_popover(f: &mut Frame, area: Rect, app: &mut TuiApp) {
    let ModalState::CreateNew {
        entity_idx,
        machine_idx,
        ..
    } = app.modal
    else {
        return;
    };
    let theme = app.theme;
    let machines = app.machines.clone();
    let sel_m_idx = machine_idx.min(machines.len().saturating_sub(1));
    let sel_mid = machines
        .get(sel_m_idx)
        .map(|m| m.id.as_str())
        .unwrap_or("local");

    // Layout rows inside box:
    //  +0: top border (` new `)
    //  +1: host pill strip (`host   [ ● ai-server ]  ⇄ laptop`)
    //  +2: hairline rule
    //  +3: `CREATE` section header
    //  +4..+6: workspace, tab, agent (3 rows)
    //  +7: hairline rule
    //  +8: `SPLIT PANE` section header (shows active tab context on selected host!)
    //  +9..+12: split right, split left, split down, split up (4 rows)
    //  +13: hairline rule
    //  +14: clean hint footer (`tab host · click or ↵ create · esc`)
    //  +15: bottom border
    let w = 44u16.min(area.width.saturating_sub(2));
    let h = 16u16.min(area.height.saturating_sub(2));

    let (x, y) = if let Some(nr) = app.sidebar_new_rect {
        let rx = nr
            .x
            .max(area.x + 1)
            .min(area.x + area.width.saturating_sub(w));
        let ry = if nr.y >= area.y + h {
            nr.y.saturating_sub(h)
        } else {
            (nr.y + nr.height).min(area.y + area.height.saturating_sub(h))
        };
        (rx, ry)
    } else {
        let c = centered_in(area, w, h);
        (c.x, c.y)
    };
    let rect = Rect::new(x, y, w, h);
    app.popover_rect = Some(rect);

    let buf = f.buffer_mut();
    fill_rect(buf, rect, ' ', Style::default().bg(theme.surface));
    draw_box(
        buf,
        rect,
        Style::default().fg(theme.pane_border).bg(theme.surface),
    );

    let inner_w = rect.width.saturating_sub(2);
    let right_x = rect.x + rect.width - 2;

    // Top border title
    put_str(
        buf,
        rect.x + 2,
        rect.y,
        " new ",
        Style::default()
            .fg(theme.text)
            .bg(theme.surface)
            .add_modifier(Modifier::BOLD),
    );

    // Row +1: Horizontal Host selector pills
    let host_y = rect.y + 1;
    put_str(
        buf,
        rect.x + 2,
        host_y,
        "host",
        Style::default().fg(theme.muted).bg(theme.surface),
    );
    let mut hx = rect.x + 8;
    for (i, m) in machines.iter().enumerate() {
        let is_sel = i == sel_m_idx;
        let icon = if m.is_local {
            "●"
        } else if m.is_connected() {
            "⇄"
        } else {
            "○"
        };
        let pill = format!(" {icon} {} ", m.slug);
        let pw = pill.chars().count() as u16;
        if hx + pw > right_x + 1 {
            break;
        }
        let st = if is_sel {
            Style::default()
                .fg(theme.accent_fg)
                .bg(theme.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.subtext).bg(theme.active_row_bg)
        };
        let r = Rect::new(hx, host_y, pw, 1);
        put_str(buf, hx, host_y, &pill, st);
        app.modal_hitboxes.push((ModalClickTarget::CreateMachine(i), r));
        hx += pw + 1;
    }

    let draw_rule = |buf: &mut Buffer, ry: u16| {
        if ry < rect.y + rect.height - 1 {
            for dx in rect.x + 1..rect.x + rect.width - 1 {
                put_str(
                    buf,
                    dx,
                    ry,
                    "─",
                    Style::default().fg(theme.divider).bg(theme.surface),
                );
            }
        }
    };

    // Row +2: divider under host pills
    draw_rule(buf, rect.y + 2);

    // Build unified vertical rows matching CREATE_ENTITIES order
    let active_split_ctx = app
        .sessions_by_machine
        .get(sel_mid)
        .and_then(|s| {
            let wi = app
                .active_ws_by_machine
                .get(sel_mid)
                .copied()
                .unwrap_or(0)
                .min(s.workspaces.len().saturating_sub(1));
            let ws = s.workspaces.get(wi)?;
            let ws_key = format!("{sel_mid}:{}", ws.id);
            let ti = app
                .active_tab_by_ws
                .get(&ws_key)
                .copied()
                .unwrap_or(ws.active_tab)
                .min(ws.tabs.len().saturating_sub(1));
            let tab = ws.tabs.get(ti)?;
            Some(format!("{} / {}", ws.name, tab.name))
        })
        .unwrap_or_default();

    let mut cy = rect.y + 3;
    let footer_rule_y = rect.y + rect.height.saturating_sub(3);
    let footer_y = rect.y + rect.height.saturating_sub(2);

    // Section 1 header: `CREATE`
    if cy < footer_rule_y {
        put_str(
            buf,
            rect.x + 2,
            cy,
            "CREATE",
            Style::default()
                .fg(theme.muted)
                .bg(theme.surface)
                .add_modifier(Modifier::BOLD),
        );
        cy += 1;
    }

    let mut drew_split_header = false;
    for (i, &entity) in CREATE_ENTITIES.iter().enumerate() {
        if entity.is_split() && !drew_split_header {
            drew_split_header = true;
            if cy < footer_rule_y {
                draw_rule(buf, cy);
                cy += 1;
            }
            if cy < footer_rule_y {
                put_str(
                    buf,
                    rect.x + 2,
                    cy,
                    "SPLIT PANE",
                    Style::default()
                        .fg(theme.muted)
                        .bg(theme.surface)
                        .add_modifier(Modifier::BOLD),
                );
                if !active_split_ctx.is_empty() {
                    let ctx_draw = truncate_str(&active_split_ctx, 20);
                    let cw = ctx_draw.chars().count() as u16;
                    if right_x.saturating_sub(cw) > rect.x + 14 {
                        put_str(
                            buf,
                            right_x.saturating_sub(cw),
                            cy,
                            &ctx_draw,
                            Style::default().fg(theme.muted).bg(theme.surface),
                        );
                    }
                }
                cy += 1;
            }
        }
        if cy >= footer_rule_y {
            break;
        }
        let is_sel = i == entity_idx;
        let row_bg = if is_sel {
            theme.selection_bg
        } else {
            theme.surface
        };
        let r = Rect::new(rect.x + 1, cy, inner_w, 1);
        fill_rect(buf, r, ' ', Style::default().bg(row_bg));
        if is_sel {
            put_str(
                buf,
                rect.x + 1,
                cy,
                "▎",
                Style::default().fg(theme.accent).bg(row_bg),
            );
        }
        put_str(
            buf,
            rect.x + 3,
            cy,
            entity.label(),
            Style::default()
                .fg(if is_sel { theme.text } else { theme.subtext })
                .bg(row_bg)
                .add_modifier(if is_sel {
                    Modifier::BOLD
                } else {
                    Modifier::empty()
                }),
        );
        let hint = app.create_destination_hint(entity, sel_mid);
        let hw = hint.chars().count() as u16;
        let hx_hint = right_x.saturating_sub(hw);
        if hx_hint > rect.x + 3 + entity.label().chars().count() as u16 + 1 {
            put_str(
                buf,
                hx_hint,
                cy,
                &hint,
                Style::default()
                    .fg(if is_sel { theme.subtext } else { theme.muted })
                    .bg(row_bg),
            );
        }
        app.modal_hitboxes.push((ModalClickTarget::CreateEntity(i), r));
        cy += 1;
    }

    // Bottom hairline + clean keyboard/mouse hint
    draw_rule(buf, footer_rule_y);
    if footer_y < rect.y + rect.height - 1 {
        put_str(
            buf,
            rect.x + 2,
            footer_y,
            &truncate_str("tab host · click or ↵ create · esc", inner_w.saturating_sub(2) as usize),
            Style::default().fg(theme.muted).bg(theme.surface),
        );
    }
}

fn draw_sidebar_menu(f: &mut Frame, area: Rect, app: &mut TuiApp) {
    let ModalState::SidebarMenu { selected } = app.modal else {
        return;
    };
    let theme = app.theme;
    let items = MenuAction::ALL;

    enum MenuRow {
        Header(&'static str),
        Rule,
        Item(usize, MenuAction),
    }

    let mut rows: Vec<MenuRow> = Vec::new();
    let mut last_sec: Option<&'static str> = None;
    for (i, &item) in items.iter().enumerate() {
        let sec = item.section();
        if last_sec != Some(sec) {
            if last_sec.is_some() {
                rows.push(MenuRow::Rule);
            }
            rows.push(MenuRow::Header(sec));
            last_sec = Some(sec);
        }
        rows.push(MenuRow::Item(i, item));
    }

    let w = 27u16.min(area.width.saturating_sub(2));
    let h = (rows.len() as u16 + 2).min(area.height.saturating_sub(2));
    let anchor = app
        .sidebar_menu_rect
        .unwrap_or_else(|| Rect::new(2, area.height.saturating_sub(1), 6, 1));
    let x = anchor.x.max(area.x + 1).min(area.x + area.width.saturating_sub(w));
    let y = anchor.y.saturating_sub(h).max(area.y + 1);
    let rect = Rect::new(x, y, w, h);
    app.popover_rect = Some(rect);

    let buf = f.buffer_mut();
    fill_rect(buf, rect, ' ', Style::default().bg(theme.surface));
    draw_box(buf, rect, Style::default().fg(theme.pane_border).bg(theme.surface));

    let inner_w = rect.width.saturating_sub(2);
    let right_x = rect.x + rect.width - 2;

    for (ri, r) in rows.iter().enumerate() {
        let ry = rect.y + 1 + ri as u16;
        if ry >= rect.y + rect.height - 1 {
            break;
        }
        match r {
            MenuRow::Rule => {
                for dx in rect.x + 1..rect.x + rect.width - 1 {
                    put_str(
                        buf,
                        dx,
                        ry,
                        "─",
                        Style::default().fg(theme.divider).bg(theme.surface),
                    );
                }
            }
            MenuRow::Header(sec) => {
                put_str(
                    buf,
                    rect.x + 2,
                    ry,
                    sec,
                    Style::default()
                        .fg(theme.muted)
                        .bg(theme.surface)
                        .add_modifier(Modifier::BOLD),
                );
            }
            MenuRow::Item(idx, item) => {
                let is_sel = *idx == selected;
                let row_bg = if is_sel { theme.selection_bg } else { theme.surface };
                let style = if is_sel {
                    Style::default()
                        .fg(theme.text)
                        .bg(row_bg)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme.subtext).bg(row_bg)
                };
                let row = Rect::new(rect.x + 1, ry, inner_w, 1);
                fill_rect(buf, row, ' ', style);
                if is_sel {
                    put_str(
                        buf,
                        rect.x + 1,
                        ry,
                        "▎",
                        Style::default().fg(theme.accent).bg(row_bg),
                    );
                }
                put_str(buf, rect.x + 3, ry, item.label(), style);

                // Subtle right-aligned status / count hint
                let badge: Option<String> = match item {
                    MenuAction::Memory => {
                        if !app.platform.memories.is_empty() {
                            Some(format!("{}", app.platform.memories.len()))
                        } else if app.platform.memory_enabled {
                            Some("on".into())
                        } else {
                            None
                        }
                    }
                    MenuAction::DagsAndRuns => {
                        let n = app.dag_summaries.len() + app.bundle_runs.len();
                        (n > 0).then(|| format!("{n}"))
                    }
                    MenuAction::Watches => {
                        let n = app.platform.watches.len();
                        (n > 0).then(|| format!("{n}"))
                    }
                    MenuAction::Approvals => {
                        let n = app.platform.approvals.len() + app.platform.escalations.len();
                        (n > 0).then(|| format!("{n}"))
                    }
                    MenuAction::Machines => Some(format!("{}", app.machines.len())),
                    MenuAction::Themes => Some(match app.theme.id {
                        "monochrome" => "mono".into(),
                        "monochrome-light" => "mono-lt".into(),
                        other => other.chars().take(10).collect(),
                    }),
                    MenuAction::Keybinds => Some("^b ?".into()),
                    MenuAction::Detach => Some("^q".into()),
                    _ => None,
                };
                if let Some(b) = badge {
                    let bw = b.chars().count() as u16;
                    let bx = right_x.saturating_sub(bw);
                    if bx > rect.x + 3 + item.label().len() as u16 {
                        put_str(
                            buf,
                            bx,
                            ry,
                            &b,
                            Style::default().fg(theme.muted).bg(row_bg),
                        );
                    }
                }
                app.popover_item_rects.push((*idx, row));
            }
        }
    }
}

fn draw_pane_context_menu(f: &mut Frame, area: Rect, app: &mut TuiApp) {
    let ModalState::PaneContextMenu {
        is_pinned,
        x,
        y,
        selected,
        ..
    } = app.modal
    else {
        return;
    };
    let theme = app.theme;
    let items = PaneContextAction::ALL;
    let w = 21u16;
    let h = items.len() as u16 + 2;
    let rx = x.min(area.x + area.width.saturating_sub(w));
    let ry = y.min(area.y + area.height.saturating_sub(h));
    let rect = Rect::new(rx, ry, w.min(area.width), h.min(area.height));
    app.popover_rect = Some(rect);

    let buf = f.buffer_mut();
    fill_rect(buf, rect, ' ', Style::default().bg(theme.surface));
    draw_box(buf, rect, Style::default().fg(theme.pane_border).bg(theme.surface));

    for (i, item) in items.iter().enumerate() {
        let row_y = rect.y + 1 + i as u16;
        if row_y >= rect.y + rect.height - 1 {
            break;
        }
        let is_sel = i == selected;
        let style = if is_sel {
            Style::default()
                .fg(theme.accent_fg)
                .bg(theme.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.text).bg(theme.surface)
        };
        let row = Rect::new(rect.x + 1, row_y, rect.width.saturating_sub(2), 1);
        fill_rect(buf, row, ' ', style);
        put_str(buf, rect.x + 2, row_y, item.label(is_pinned), style);
        app.popover_item_rects.push((i, row));
    }
}

fn draw_center_modal(f: &mut Frame, area: Rect, app: &mut TuiApp) {
    match &app.modal {
        ModalState::QuickMessage {
            target_idx,
            message,
        } => {
            draw_quick_message_modal(f, area, app, *target_idx, message.clone());
        }
        ModalState::Keybinds {
            filter,
            filtering,
            scroll,
        } => {
            draw_keybinds_modal(f, area, app, filter.clone(), *filtering, *scroll);
        }
        ModalState::Goto {
            query,
            searching,
            filter,
            selected,
        } => {
            draw_goto_modal(f, area, app, query.clone(), *searching, *filter, *selected);
        }
        ModalState::Settings { tab, selected } => {
            draw_settings_modal(f, area, app, *tab, *selected);
        }
        ModalState::Input { action, value, .. } => {
            draw_input_modal(f, area, app, action.clone(), value.clone());
        }
        ModalState::Confirm { action, detail } => {
            draw_confirm_modal(f, area, app, action.clone(), detail.clone());
        }
        ModalState::LaunchAgent {
            selected,
            placement,
            machine_id,
            label,
            editing_label,
        } => {
            draw_launch_agent_modal(
                f,
                area,
                app,
                *selected,
                *placement,
                machine_id.clone(),
                label.clone(),
                *editing_label,
            );
        }
        ModalState::Machines { selected } => {
            draw_machines_modal(f, area, app, *selected);
        }
        ModalState::PlatformHub {
            tab,
            selected,
            filter,
            filtering,
        } => {
            draw_platform_hub(f, area, app, *tab, *selected, filter.clone(), *filtering);
        }
        _ => {}
    }
}

fn draw_quick_message_modal(
    f: &mut Frame,
    area: Rect,
    app: &mut TuiApp,
    target_idx: usize,
    message: String,
) {
    let theme = app.theme;
    let w = 74u16.min(area.width.saturating_sub(4));
    let h = 16u16.min(area.height.saturating_sub(4));
    let rect = centered_in(area, w, h);
    let buf = f.buffer_mut();

    fill_rect(buf, rect, ' ', Style::default().bg(theme.surface));
    draw_box(buf, rect, Style::default().fg(theme.pane_border).bg(theme.surface));
    put_str(
        buf,
        rect.x + 1,
        rect.y,
        "─ message pane / machine ",
        Style::default()
            .fg(theme.accent)
            .bg(theme.surface)
            .add_modifier(Modifier::BOLD),
    );

    let inner_w = rect.width.saturating_sub(2);
    let rows = app.goto_items("", GotoFilter::All);
    let sel_clamped = target_idx.min(rows.len().saturating_sub(1));

    // Target list
    let list_y = rect.y + 1;
    let list_h = rect.height.saturating_sub(7) as usize;
    let off = if sel_clamped >= list_h {
        sel_clamped + 1 - list_h
    } else {
        0
    };
    for i in 0..list_h {
        let Some(row) = rows.get(off + i) else { break };
        let idx = off + i;
        let ry = list_y + i as u16;
        let is_sel = idx == sel_clamped;
        let st = if is_sel {
            Style::default()
                .fg(theme.text)
                .bg(theme.selection_bg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.subtext).bg(theme.surface)
        };
        let hit_r = Rect::new(rect.x + 1, ry, inner_w, 1);
        fill_rect(buf, hit_r, ' ', st);
        let (g, _) = state_indicator(
            row.state,
            app.config.status_indicators,
            theme,
            app.spinner_tick,
        );
        let left = format!(
            "{} {} {:<20} {}",
            if is_sel { "▸" } else { " " },
            g,
            truncate_str(&row.short_target, 20),
            truncate_str(&row.display_label, inner_w.saturating_sub(42) as usize)
        );
        put_str(buf, rect.x + 2, ry, &left, st);
        let right = format!("{} · {}", row.agent_or_kind, row.machine_slug);
        let rx = rect.x + rect.width - 2 - right.chars().count() as u16;
        if rx > rect.x + 24 {
            put_str(
                buf,
                rx,
                ry,
                &right,
                if is_sel {
                    st
                } else {
                    Style::default().fg(theme.muted).bg(theme.surface)
                },
            );
        }
        app.modal_hitboxes
            .push((ModalClickTarget::QuickMsgTarget(idx), hit_r));
    }

    // Message input bar
    let inp_rule_y = rect.y + rect.height - 5;
    for x in rect.x + 1..rect.x + rect.width - 1 {
        put_str(
            buf,
            x,
            inp_rule_y,
            "─",
            Style::default().fg(theme.border_dim).bg(theme.surface),
        );
    }

    let inp_y = rect.y + rect.height - 4;
    fill_rect(
        buf,
        Rect::new(rect.x + 1, inp_y, inner_w, 1),
        ' ',
        Style::default().bg(theme.selection_bg),
    );
    let prefix = rows
        .get(sel_clamped)
        .map(|r| format!(" @{} > ", r.short_target))
        .unwrap_or_else(|| " > ".to_string());
    let shown = format!("{prefix}{message}▏");
    put_str(
        buf,
        rect.x + 1,
        inp_y,
        &truncate_str(&shown, inner_w as usize),
        Style::default().fg(theme.text).bg(theme.selection_bg),
    );

    put_str(
        buf,
        rect.x + 2,
        rect.y + rect.height - 3,
        "↑↓/tab pick target across all machines · type message · enter send",
        Style::default().fg(theme.muted).bg(theme.surface),
    );

    let b1 = " ↵ send ";
    let b2 = " esc cancel ";
    let w1 = b1.chars().count() as u16;
    let w2 = b2.chars().count() as u16;
    let bx = rect.x + rect.width.saturating_sub(w1 + 3 + w2) / 2;
    let btn_y = rect.y + rect.height - 2;
    put_str(
        buf,
        bx,
        btn_y,
        b1,
        Style::default()
            .fg(theme.text)
            .bg(theme.selection_bg)
            .add_modifier(Modifier::BOLD),
    );
    app.modal_hitboxes
        .push((ModalClickTarget::Primary, Rect::new(bx, btn_y, w1, 1)));
    let cx = bx + w1 + 3;
    put_str(
        buf,
        cx,
        btn_y,
        b2,
        Style::default()
            .fg(theme.text)
            .bg(theme.selection_bg)
            .add_modifier(Modifier::BOLD),
    );
    app.modal_hitboxes
        .push((ModalClickTarget::Close, Rect::new(cx, btn_y, w2, 1)));
}

fn draw_keybinds_modal(
    f: &mut Frame,
    area: Rect,
    app: &mut TuiApp,
    filter: String,
    filtering: bool,
    scroll: usize,
) {
    let theme = app.theme;
    let w = 78u16.min(area.width.saturating_sub(4));
    let h = 24u16.min(area.height.saturating_sub(4));
    let rect = centered_in(area, w, h);
    let buf = f.buffer_mut();

    fill_rect(buf, rect, ' ', Style::default().bg(theme.surface));
    draw_box(buf, rect, Style::default().fg(theme.pane_border).bg(theme.surface));

    let inner_w = rect.width.saturating_sub(2);
    put_str(
        buf,
        rect.x + 2,
        rect.y + 1,
        "keybinds",
        Style::default()
            .fg(theme.text)
            .bg(theme.surface)
            .add_modifier(Modifier::BOLD),
    );
    let close_pill = " esc close ";
    let cx = rect.x + rect.width - 2 - close_pill.chars().count() as u16;
    put_str(
        buf,
        cx,
        rect.y + 1,
        close_pill,
        Style::default()
            .fg(theme.text)
            .bg(theme.selection_bg)
            .add_modifier(Modifier::BOLD),
    );
    app.modal_hitboxes.push((
        ModalClickTarget::Close,
        Rect::new(cx, rect.y + 1, close_pill.chars().count() as u16, 1),
    ));

    let filter_y = rect.y + 2;
    let filter_text = if filtering || !filter.is_empty() {
        format!(" / {filter}{}", if filtering { "▏" } else { "" })
    } else {
        " / press / to filter by command or shortcut".to_string()
    };
    put_str(
        buf,
        rect.x + 1,
        filter_y,
        &truncate_str(&filter_text, inner_w as usize),
        Style::default()
            .fg(if filtering || !filter.is_empty() {
                theme.text
            } else {
                theme.muted
            })
            .bg(theme.surface),
    );

    let q = filter.trim().to_ascii_lowercase();
    let mut rows: Vec<Option<(&'static str, Option<&'static KeybindEntry>)>> = Vec::new();
    let mut last_sec: Option<&str> = None;
    for entry in KEYBIND_ENTRIES {
        if !q.is_empty()
            && !entry.keys.to_ascii_lowercase().contains(&q)
            && !entry.desc.to_ascii_lowercase().contains(&q)
            && !entry.section.to_ascii_lowercase().contains(&q)
        {
            continue;
        }
        if last_sec != Some(entry.section) {
            if last_sec.is_some() {
                rows.push(None);
            }
            rows.push(Some((entry.section, None)));
            last_sec = Some(entry.section);
        }
        rows.push(Some((entry.section, Some(entry))));
    }

    let list_y = rect.y + 4;
    let list_h = rect.height.saturating_sub(7) as usize;
    let max_scroll = rows.len().saturating_sub(list_h);
    let off = scroll.min(max_scroll);

    for i in 0..list_h {
        let ry = list_y + i as u16;
        if let Some(row) = rows.get(off + i) {
            match row {
                None => {}
                Some((sec, None)) => {
                    put_str(
                        buf,
                        rect.x + 2,
                        ry,
                        sec,
                        Style::default()
                            .fg(theme.accent)
                            .bg(theme.surface)
                            .add_modifier(Modifier::BOLD),
                    );
                }
                Some((_, Some(entry))) => {
                    put_str(
                        buf,
                        rect.x + 2,
                        ry,
                        entry.keys,
                        Style::default()
                            .fg(theme.text)
                            .bg(theme.surface)
                            .add_modifier(Modifier::BOLD),
                    );
                    put_str(
                        buf,
                        rect.x + 28,
                        ry,
                        &truncate_str(entry.desc, inner_w.saturating_sub(29) as usize),
                        Style::default().fg(theme.subtext).bg(theme.surface),
                    );
                }
            }
        }
        if rows.len() > list_h {
            let thumb_h = ((list_h * list_h) / rows.len().max(1)).max(1);
            let thumb_y = if max_scroll == 0 {
                0
            } else {
                (off * list_h.saturating_sub(thumb_h)) / max_scroll
            };
            let is_thumb = i >= thumb_y && i < thumb_y + thumb_h;
            put_str(
                buf,
                rect.x + rect.width - 2,
                ry,
                "▐",
                Style::default()
                    .fg(if is_thumb {
                        theme.subtext_dim
                    } else {
                        theme.muted
                    })
                    .bg(theme.surface),
            );
        }
    }

    put_str(
        buf,
        rect.x + 2,
        rect.y + rect.height - 2,
        &truncate_str(
            "search / · scroll j/k/↑↓/pgup/pgdn · close esc/enter",
            inner_w.saturating_sub(2) as usize,
        ),
        Style::default().fg(theme.muted).bg(theme.surface),
    );
}

fn draw_goto_modal(
    f: &mut Frame,
    area: Rect,
    app: &mut TuiApp,
    query: String,
    searching: bool,
    filter: GotoFilter,
    selected: usize,
) {
    let theme = app.theme;
    let w = (area.width.saturating_sub(18))
        .clamp(54, 118)
        .min(area.width.saturating_sub(2));
    let h = area.height.saturating_sub(2).clamp(14, 36);
    let rect = centered_in(area, w, h);
    let buf = f.buffer_mut();

    fill_rect(buf, rect, ' ', Style::default().bg(theme.surface));
    draw_box(buf, rect, Style::default().fg(theme.pane_border).bg(theme.surface));
    put_str(
        buf,
        rect.x + 1,
        rect.y,
        "─ Go to (all machines · m:w:t:p) ",
        Style::default()
            .fg(theme.accent)
            .bg(theme.surface)
            .add_modifier(Modifier::BOLD),
    );

    let inner_w = rect.width.saturating_sub(2);
    let rows = app.goto_items(&query, filter);

    let search_y = rect.y + 1;
    let search_str = if searching || !query.is_empty() {
        format!(" / {query}{}", if searching { "▏" } else { "" })
    } else {
        " / search machines, agents, workspaces, or m:w:t:p".to_string()
    };
    put_str(
        buf,
        rect.x + 1,
        search_y,
        &truncate_str(&search_str, inner_w.saturating_sub(24) as usize),
        Style::default()
            .fg(if searching || !query.is_empty() {
                theme.text
            } else {
                theme.muted
            })
            .bg(theme.surface),
    );
    let count_label = match filter {
        GotoFilter::All => format!(
            "{} pane{}",
            rows.len(),
            if rows.len() == 1 { "" } else { "s" }
        ),
        other => format!("{} [{}]", rows.len(), other.label()),
    };
    let count_x = rect.x + rect.width - 1 - count_label.chars().count() as u16;
    put_str(
        buf,
        count_x,
        search_y,
        &count_label,
        Style::default().fg(theme.muted).bg(theme.surface),
    );

    let rule_y = rect.y + 2;
    for x in rect.x + 1..rect.x + rect.width - 1 {
        put_str(
            buf,
            x,
            rule_y,
            "─",
            Style::default().fg(theme.border_dim).bg(theme.surface),
        );
    }

    enum GotoLine {
        HostWsHeader {
            title: String,
            branch: String,
        },
        Item {
            idx: usize,
            is_last_in_group: bool,
        },
    }
    let mut lines: Vec<GotoLine> = Vec::new();
    for (idx, item) in rows.iter().enumerate() {
        let cur_group = (&item.machine_id, &item.workspace_id);
        let prev_group = idx
            .checked_sub(1)
            .and_then(|p| rows.get(p))
            .map(|r| (&r.machine_id, &r.workspace_id));
        if prev_group != Some(cur_group) {
            let branch = app
                .git_info_for_cwd(&item.cwd)
                .map(|g| {
                    if g.dirty.is_empty() {
                        g.branch.clone()
                    } else {
                        format!("{} {}", g.branch, g.dirty)
                    }
                })
                .unwrap_or_default();
            lines.push(GotoLine::HostWsHeader {
                title: format!(
                    "{}:{} / {}",
                    item.machine_code, item.machine_slug, item.workspace_name
                ),
                branch,
            });
        }
        let next_group = rows
            .get(idx + 1)
            .map(|r| (&r.machine_id, &r.workspace_id));
        lines.push(GotoLine::Item {
            idx,
            is_last_in_group: next_group != Some(cur_group),
        });
    }

    let list_y = rect.y + 3;
    let list_h = rect.height.saturating_sub(7) as usize;
    let sel_clamped = selected.min(rows.len().saturating_sub(1));
    let sel_line_pos = lines
        .iter()
        .position(|l| matches!(l, GotoLine::Item { idx, .. } if *idx == sel_clamped))
        .unwrap_or(0);
    let scroll_off = if sel_line_pos >= list_h {
        sel_line_pos + 1 - list_h
    } else {
        0
    };

    let focused_pk = app.focused_pane_key();

    for (vi, line) in lines.iter().skip(scroll_off).take(list_h).enumerate() {
        let ry = list_y + vi as u16;
        match line {
            GotoLine::HostWsHeader { title, branch } => {
                put_str(
                    buf,
                    rect.x + 2,
                    ry,
                    title,
                    Style::default()
                        .fg(theme.text)
                        .bg(theme.surface)
                        .add_modifier(Modifier::BOLD),
                );
                if !branch.is_empty() {
                    let bx = rect.x + rect.width - 2 - branch.chars().count() as u16;
                    put_str(
                        buf,
                        bx,
                        ry,
                        branch,
                        Style::default().fg(theme.subtext).bg(theme.surface),
                    );
                }
            }
            GotoLine::Item {
                idx,
                is_last_in_group,
            } => {
                let item = &rows[*idx];
                let is_sel = *idx == sel_clamped;
                let is_cur = focused_pk.as_deref() == Some(item.pane_key.as_str());
                let bg = if is_sel { theme.selection_bg } else { theme.surface };
                fill_rect(
                    buf,
                    Rect::new(rect.x + 1, ry, inner_w, 1),
                    ' ',
                    Style::default().bg(bg),
                );

                let branch_ch = if *is_last_in_group { "└─" } else { "├─" };
                let (glyph, gcol) = state_indicator(
                    item.state,
                    app.config.status_indicators,
                    theme,
                    app.spinner_tick,
                );
                let cur_mark = if is_cur { "◆ " } else { "" };

                let right_col_w = 40u16.min(inner_w / 2);
                let left_max = inner_w.saturating_sub(right_col_w + 10) as usize;
                let label = truncate_str(&item.display_label, left_max);
                app.modal_hitboxes.push((
                    ModalClickTarget::GotoRow(*idx),
                    Rect::new(rect.x + 1, ry, inner_w, 1),
                ));

                let right_str = format!(
                    "{:<19} {:<9} {}",
                    truncate_str(&item.short_target, 19),
                    truncate_str(&item.agent_or_kind, 9),
                    item.state_label
                );

                let right_x = rect.x + rect.width - 2 - right_col_w;
                if is_sel {
                    let sel_bg = theme.selection_bg;
                    let st = Style::default()
                        .fg(theme.text)
                        .bg(sel_bg)
                        .add_modifier(Modifier::BOLD);
                    fill_rect(buf, Rect::new(rect.x + 1, ry, inner_w, 1), ' ', st);
                    put_str(buf, rect.x + 1, ry, "▎", Style::default().fg(theme.accent).bg(sel_bg));
                    let row_left = format!(" {branch_ch} {cur_mark}{glyph} {label}");
                    put_str(buf, rect.x + 2, ry, &row_left, st);
                    put_str(
                        buf,
                        right_x,
                        ry,
                        &truncate_str(&right_str, right_col_w as usize),
                        Style::default().fg(theme.subtext).bg(sel_bg).add_modifier(Modifier::BOLD),
                    );
                } else {
                    put_str(
                        buf,
                        rect.x + 3,
                        ry,
                        branch_ch,
                        Style::default().fg(theme.muted).bg(bg),
                    );
                    let mut x = rect.x + 6;
                    if is_cur {
                        put_str(buf, x, ry, "◆ ", Style::default().fg(theme.accent).bg(bg));
                        x += 2;
                    }
                    put_str(buf, x, ry, glyph, Style::default().fg(gcol).bg(bg));
                    x += 2;
                    put_str(buf, x, ry, &label, Style::default().fg(theme.text).bg(bg));

                    put_str(
                        buf,
                        right_x,
                        ry,
                        &truncate_str(&right_str, right_col_w as usize),
                        Style::default().fg(theme.muted).bg(bg),
                    );
                }
            }
        }
    }

    let f1 = rect.y + rect.height - 4;
    let f2 = rect.y + rect.height - 3;
    let f3 = rect.y + rect.height - 2;
    if let Some(item) = rows.get(sel_clamped) {
        let breadcrumb = format!(
            "{} · {} / {} ({})",
            item.canonical_address, item.workspace_name, item.tab_name, item.machine_label
        );
        put_str(
            buf,
            rect.x + 2,
            f1,
            &truncate_str(&breadcrumb, inner_w.saturating_sub(2) as usize),
            Style::default().fg(theme.subtext).bg(theme.surface),
        );
        put_str(
            buf,
            rect.x + 2,
            f2,
            &truncate_str(&item.cwd, inner_w.saturating_sub(2) as usize),
            Style::default().fg(theme.muted).bg(theme.surface),
        );
    }
    put_str(
        buf,
        rect.x + 2,
        f3,
        &truncate_str(
            "↑↓/j/k rows · / search · a/b/w/i/d filter · p pin in split · c copy address · enter open",
            inner_w.saturating_sub(2) as usize,
        ),
        Style::default().fg(theme.muted).bg(theme.surface),
    );
}

fn draw_settings_modal(
    f: &mut Frame,
    area: Rect,
    app: &mut TuiApp,
    active_tab: SettingsTab,
    selected: usize,
) {
    let theme = app.theme;
    let w = 76u16.min(area.width.saturating_sub(4));
    let h = 23u16.min(area.height.saturating_sub(4));
    let rect = centered_in(area, w, h);
    let buf = f.buffer_mut();

    fill_rect(buf, rect, ' ', Style::default().bg(theme.surface));
    draw_box(buf, rect, Style::default().fg(theme.pane_border).bg(theme.surface));
    let inner_w = rect.width.saturating_sub(2);

    put_str(
        buf,
        rect.x + 2,
        rect.y + 1,
        "settings",
        Style::default()
            .fg(theme.text)
            .bg(theme.surface)
            .add_modifier(Modifier::BOLD),
    );

    let mut tx = rect.x + 2;
    let ty = rect.y + 2;
    for tab in SETTINGS_TABS {
        let is_active = *tab == active_tab;
        let pill = if is_active {
            format!("▎ {} ", tab.label())
        } else {
            format!("  {} ", tab.label())
        };
        let pw = pill.chars().count() as u16;
        let st = if is_active {
            Style::default()
                .fg(theme.text)
                .bg(theme.selection_bg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.subtext_dim).bg(theme.surface)
        };
        put_str(buf, tx, ty, &pill, st);
        if is_active {
            put_str(buf, tx, ty, "▎", Style::default().fg(theme.accent).bg(theme.selection_bg));
        }
        app.modal_hitboxes
            .push((ModalClickTarget::SettingsTab(*tab), Rect::new(tx, ty, pw, 1)));
        tx += pw + 1;
    }

    let rule_y = rect.y + 3;
    for x in rect.x + 1..rect.x + rect.width - 1 {
        put_str(
            buf,
            x,
            rule_y,
            "─",
            Style::default().fg(theme.divider).bg(theme.surface),
        );
    }

    let body_y = rect.y + 4;
    let body_h = rect.height.saturating_sub(7) as usize;

    match active_tab {
        SettingsTab::Theme => {
            let max_off = THEMES.len().saturating_sub(body_h);
            let off = if selected >= body_h {
                (selected + 1 - body_h).min(max_off)
            } else {
                0
            };
            let show_sb = THEMES.len() > body_h && inner_w > 24;
            let row_w = if show_sb { inner_w.saturating_sub(1) } else { inner_w };
            let thumb_h = if THEMES.is_empty() {
                1
            } else {
                ((body_h * body_h) / THEMES.len()).max(1).min(body_h)
            };
            let thumb_start = if max_off == 0 {
                0
            } else {
                (off * body_h.saturating_sub(thumb_h)) / max_off
            };
            for i in 0..body_h {
                let Some(t) = THEMES.get(off + i) else { break };
                let idx = off + i;
                let ry = body_y + i as u16;
                let is_sel = idx == selected;
                let is_cur = t.id == app.config.theme;
                let check = if is_cur { " ✓" } else { "" };
                let line = if is_sel {
                    format!("▎ {}{check}", t.label)
                } else {
                    format!("  {}{check}", t.label)
                };
                let row_bg = if is_sel {
                    theme.selection_bg
                } else {
                    theme.surface
                };
                let st = if is_sel {
                    Style::default()
                        .fg(theme.text)
                        .bg(row_bg)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme.subtext).bg(row_bg)
                };
                fill_rect(buf, Rect::new(rect.x + 1, ry, row_w, 1), ' ', st);
                put_str(
                    buf,
                    rect.x + 1,
                    ry,
                    &truncate_str(&line, row_w.saturating_sub(11) as usize),
                    st,
                );
                if is_sel {
                    put_str(
                        buf,
                        rect.x + 1,
                        ry,
                        "▎",
                        Style::default().fg(theme.accent).bg(row_bg),
                    );
                }
                let mode_tag = if t.is_light { "light" } else { "dark" };
                let tag_x = rect.x + row_w - mode_tag.len() as u16 - 3;
                if tag_x > rect.x + 16 {
                    let (swatch_ch, swatch_col) =
                        ensure_swatch_contrast(t.accent, row_bg, theme.text, theme.is_light);
                    put_str(
                        buf,
                        tag_x,
                        ry,
                        swatch_ch,
                        Style::default().fg(swatch_col).bg(row_bg),
                    );
                    put_str(
                        buf,
                        tag_x + 2,
                        ry,
                        mode_tag,
                        Style::default()
                            .fg(if is_sel { theme.subtext } else { theme.muted })
                            .bg(row_bg),
                    );
                }
                if show_sb {
                    let is_thumb = i >= thumb_start && i < thumb_start + thumb_h;
                    put_str(
                        buf,
                        rect.x + inner_w,
                        ry,
                        if is_thumb { "▐" } else { "│" },
                        Style::default()
                            .fg(if is_thumb { theme.accent } else { theme.border_dim })
                            .bg(theme.surface),
                    );
                }
                app.modal_hitboxes.push((
                    ModalClickTarget::SettingsRow(idx),
                    Rect::new(rect.x + 1, ry, row_w, 1),
                ));
            }
        }
        SettingsTab::Indicators => {
            put_str(
                buf,
                rect.x + 1,
                body_y,
                "agent status indicators",
                Style::default()
                    .fg(theme.text)
                    .bg(theme.surface)
                    .add_modifier(Modifier::BOLD),
            );
            put_str(
                buf,
                rect.x + 1,
                body_y + 1,
                "choose monochrome dots or distinct animated symbols",
                Style::default().fg(theme.subtext_dim).bg(theme.surface),
            );
            let opts = [
                (
                    "dots  ● ● ● ○ ·",
                    app.config.status_indicators == StatusIndicatorStyle::Dots,
                ),
                (
                    "distinct symbols  × ◐ ● ○ ·",
                    app.config.status_indicators == StatusIndicatorStyle::Symbols,
                ),
            ];
            for (i, (label, is_cur)) in opts.iter().enumerate() {
                let ry = body_y + 3 + i as u16;
                let is_sel = i == selected;
                let mark = if *is_cur { " ✓" } else { "" };
                let line = if is_sel {
                    format!(" ▸ {label}{mark}")
                } else {
                    format!("   {label}{mark}")
                };
                let st = if is_sel {
                    Style::default()
                        .fg(theme.accent_fg)
                        .bg(theme.accent)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme.text).bg(theme.surface)
                };
                fill_rect(buf, Rect::new(rect.x + 1, ry, inner_w, 1), ' ', st);
                put_str(buf, rect.x + 1, ry, &line, st);
                app.modal_hitboxes.push((
                    ModalClickTarget::SettingsRow(i),
                    Rect::new(rect.x + 1, ry, inner_w, 1),
                ));
            }
        }
        SettingsTab::Sound => {
            put_str(
                buf,
                rect.x + 1,
                body_y,
                "sound alerts",
                Style::default()
                    .fg(theme.text)
                    .bg(theme.surface)
                    .add_modifier(Modifier::BOLD),
            );
            put_str(
                buf,
                rect.x + 1,
                body_y + 1,
                "play sounds when agents change state in background",
                Style::default().fg(theme.subtext_dim).bg(theme.surface),
            );
            let opts = [
                ("on", app.config.sound_enabled),
                ("off", !app.config.sound_enabled),
            ];
            for (i, (label, is_cur)) in opts.iter().enumerate() {
                let ry = body_y + 3 + i as u16;
                let is_sel = i == selected;
                let mark = if *is_cur { " ✓" } else { "" };
                let line = if is_sel {
                    format!(" ▸ {label}{mark}")
                } else {
                    format!("   {label}{mark}")
                };
                let st = if is_sel {
                    Style::default()
                        .fg(theme.accent_fg)
                        .bg(theme.accent)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme.text).bg(theme.surface)
                };
                fill_rect(buf, Rect::new(rect.x + 1, ry, inner_w, 1), ' ', st);
                put_str(buf, rect.x + 1, ry, &line, st);
                app.modal_hitboxes.push((
                    ModalClickTarget::SettingsRow(i),
                    Rect::new(rect.x + 1, ry, inner_w, 1),
                ));
            }
        }
        SettingsTab::Toasts => {
            put_str(
                buf,
                rect.x + 1,
                body_y,
                "notification popups",
                Style::default()
                    .fg(theme.text)
                    .bg(theme.surface)
                    .add_modifier(Modifier::BOLD),
            );
            put_str(
                buf,
                rect.x + 1,
                body_y + 1,
                "choose where background popup notifications should appear",
                Style::default().fg(theme.subtext_dim).bg(theme.surface),
            );
            let opts = [
                ("off", ToastDelivery::Off),
                ("inside lattice", ToastDelivery::InApp),
                ("via terminal", ToastDelivery::Terminal),
                ("via system", ToastDelivery::System),
            ];
            for (i, (label, val)) in opts.iter().enumerate() {
                let ry = body_y + 3 + (i as u16) * 2;
                if ry >= rect.y + rect.height - 3 {
                    break;
                }
                let is_sel = i == selected;
                let mark = if app.config.toast_delivery == *val {
                    " ✓"
                } else {
                    ""
                };
                let line = if is_sel {
                    format!(" ▸ {label}{mark}")
                } else {
                    format!("   {label}{mark}")
                };
                let st = if is_sel {
                    Style::default()
                        .fg(theme.accent_fg)
                        .bg(theme.accent)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme.text).bg(theme.surface)
                };
                fill_rect(buf, Rect::new(rect.x + 1, ry, inner_w, 1), ' ', st);
                put_str(buf, rect.x + 1, ry, &line, st);
                app.modal_hitboxes.push((
                    ModalClickTarget::SettingsRow(i),
                    Rect::new(rect.x + 1, ry, inner_w, 1),
                ));
            }
        }
        SettingsTab::Behavior => {
            put_str(
                buf,
                rect.x + 1,
                body_y,
                "terminal & selection behavior",
                Style::default()
                    .fg(theme.text)
                    .bg(theme.surface)
                    .add_modifier(Modifier::BOLD),
            );
            put_str(
                buf,
                rect.x + 1,
                body_y + 1,
                "configure clipboard copy-on-select, pane borders, and prompts",
                Style::default().fg(theme.subtext_dim).bg(theme.surface),
            );
            let borders_label = match app.config.pane_borders {
                PaneBordersMode::Auto => "auto (splits only)",
                PaneBordersMode::Always => "always",
                PaneBordersMode::Off => "off",
            };
            let opts = [
                format!(
                    "copy on select       {}",
                    if app.config.copy_on_select {
                        "on"
                    } else {
                        "off (ctrl+c to copy)"
                    }
                ),
                format!("pane borders         {borders_label}"),
                format!(
                    "confirm close        {}",
                    if app.config.confirm_close { "on" } else { "off" }
                ),
                format!(
                    "prompt new tab name  {}",
                    if app.config.prompt_new_tab_name {
                        "on"
                    } else {
                        "off"
                    }
                ),
            ];
            for (i, label) in opts.iter().enumerate() {
                let ry = body_y + 3 + (i as u16) * 2;
                if ry >= rect.y + rect.height - 3 {
                    break;
                }
                let is_sel = i == selected;
                let line = if is_sel {
                    format!(" ▸ {label}")
                } else {
                    format!("   {label}")
                };
                let st = if is_sel {
                    Style::default()
                        .fg(theme.accent_fg)
                        .bg(theme.accent)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme.text).bg(theme.surface)
                };
                fill_rect(buf, Rect::new(rect.x + 1, ry, inner_w, 1), ' ', st);
                put_str(
                    buf,
                    rect.x + 1,
                    ry,
                    &truncate_str(&line, inner_w as usize),
                    st,
                );
                app.modal_hitboxes.push((
                    ModalClickTarget::SettingsRow(i),
                    Rect::new(rect.x + 1, ry, inner_w, 1),
                ));
            }
        }
        SettingsTab::Integrations => {
            put_str(
                buf,
                rect.x + 1,
                body_y,
                "agent integrations",
                Style::default()
                    .fg(theme.text)
                    .bg(theme.surface)
                    .add_modifier(Modifier::BOLD),
            );
            put_str(
                buf,
                rect.x + 1,
                body_y + 1,
                "detected coding agents available for live panes & session tracking",
                Style::default().fg(theme.subtext_dim).bg(theme.surface),
            );
            let avail_h = body_h.saturating_sub(3);
            let max_off = app.detected_integrations.len().saturating_sub(avail_h);
            let off = if selected >= avail_h {
                (selected + 1 - avail_h).min(max_off)
            } else {
                0
            };
            for i in 0..avail_h {
                let Some((name, installed)) = app.detected_integrations.get(off + i) else {
                    break;
                };
                let idx = off + i;
                let ry = body_y + 3 + i as u16;
                let is_sel = idx == selected;
                let (icon, status_txt, col) = if *installed {
                    ("✓", "installed", theme.success)
                } else {
                    ("–", "not found", theme.muted)
                };
                let st = if is_sel {
                    Style::default()
                        .fg(theme.accent_fg)
                        .bg(theme.accent)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme.text).bg(theme.surface)
                };
                fill_rect(buf, Rect::new(rect.x + 1, ry, inner_w, 1), ' ', st);
                if is_sel {
                    put_str(
                        buf,
                        rect.x + 2,
                        ry,
                        &format!("{icon} {name:<12} {status_txt}"),
                        st,
                    );
                } else {
                    put_str(
                        buf,
                        rect.x + 2,
                        ry,
                        icon,
                        Style::default().fg(col).bg(theme.surface),
                    );
                    put_str(
                        buf,
                        rect.x + 4,
                        ry,
                        &format!("{name:<12}"),
                        Style::default().fg(theme.text).bg(theme.surface),
                    );
                    put_str(
                        buf,
                        rect.x + 17,
                        ry,
                        status_txt,
                        Style::default().fg(col).bg(theme.surface),
                    );
                }
            }
        }
    }

    let hint_y = rect.y + rect.height - 3;
    let btn_y = rect.y + rect.height - 2;
    let hint_txt = if active_tab == SettingsTab::Theme {
        format!(
            "↑↓/scroll/pgup/pgdn select ({}/{}) · tab section",
            (selected + 1).min(THEMES.len()),
            THEMES.len()
        )
    } else {
        "↑↓/scroll select · tab section".to_string()
    };
    put_str(
        buf,
        rect.x + 2,
        hint_y,
        &truncate_str(&hint_txt, inner_w.saturating_sub(2) as usize),
        Style::default().fg(theme.subtext_dim).bg(theme.surface),
    );
    let apply_txt = if active_tab == SettingsTab::Integrations {
        " ↵ refresh "
    } else if active_tab == SettingsTab::Behavior {
        " ↵ toggle "
    } else {
        " ↵ apply "
    };
    let close_txt = " esc close ";
    let apply_w = apply_txt.chars().count() as u16;
    let close_w = close_txt.chars().count() as u16;
    let bx = rect.x + rect.width.saturating_sub(apply_w + 3 + close_w) / 2;
    put_str(
        buf,
        bx,
        btn_y,
        apply_txt,
        Style::default()
            .fg(theme.text)
            .bg(theme.selection_bg)
            .add_modifier(Modifier::BOLD),
    );
    app.modal_hitboxes
        .push((ModalClickTarget::Primary, Rect::new(bx, btn_y, apply_w, 1)));
    let cx = bx + apply_w + 3;
    put_str(
        buf,
        cx,
        btn_y,
        close_txt,
        Style::default()
            .fg(theme.text)
            .bg(theme.selection_bg)
            .add_modifier(Modifier::BOLD),
    );
    app.modal_hitboxes
        .push((ModalClickTarget::Close, Rect::new(cx, btn_y, close_w, 1)));
}

fn draw_input_modal(f: &mut Frame, area: Rect, app: &mut TuiApp, action: InputAction, value: String) {
    let theme = app.theme;
    let w = 58u16.min(area.width.saturating_sub(4));
    let h = 7u16.min(area.height.saturating_sub(2));
    let rect = centered_in(area, w, h);
    let buf = f.buffer_mut();

    fill_rect(buf, rect, ' ', Style::default().bg(theme.surface));
    draw_box(buf, rect, Style::default().fg(theme.pane_border).bg(theme.surface));

    let inner_w = rect.width.saturating_sub(2);
    let host_tag = match &action {
        InputAction::NewTab { machine_id, .. }
        | InputAction::NewWorkspace { machine_id, .. }
        | InputAction::RenameWorkspace { machine_id, .. }
        | InputAction::RenameTab { machine_id, .. }
        | InputAction::RenamePane { machine_id, .. } => app.machine_tag(machine_id),
        InputAction::AddMemory
        | InputAction::StartBundleRun { .. }
        | InputAction::RespondEscalation { .. }
        | InputAction::SetSeatDefaultModel => "platform".to_string(),
    };
    put_str(
        buf,
        rect.x + 2,
        rect.y + 1,
        &format!("{}  ·  {host_tag}", action.title()),
        Style::default()
            .fg(theme.text)
            .bg(theme.surface)
            .add_modifier(Modifier::BOLD),
    );

    let input_y = rect.y + 3;
    fill_rect(
        buf,
        Rect::new(rect.x + 1, input_y, inner_w, 1),
        ' ',
        Style::default().fg(theme.text).bg(theme.selection_bg),
    );
    let shown = format!(" {value}▏");
    put_str(
        buf,
        rect.x + 1,
        input_y,
        &truncate_str(&shown, inner_w as usize),
        Style::default().fg(theme.text).bg(theme.selection_bg),
    );

    let btn_y = rect.y + 4;
    let b1 = " ↵ save ";
    let b2 = " ^c clear ";
    let b3 = " esc cancel ";
    let w1 = b1.chars().count() as u16;
    let w2 = b2.chars().count() as u16;
    let w3 = b3.chars().count() as u16;
    let bw = w1 + 2 + w2 + 2 + w3;
    let mut bx = rect.x + rect.width.saturating_sub(bw) / 2;
    put_str(
        buf,
        bx,
        btn_y,
        b1,
        Style::default()
            .fg(theme.text)
            .bg(theme.selection_bg)
            .add_modifier(Modifier::BOLD),
    );
    app.modal_hitboxes
        .push((ModalClickTarget::Primary, Rect::new(bx, btn_y, w1, 1)));
    bx += w1 + 2;
    put_str(
        buf,
        bx,
        btn_y,
        b2,
        Style::default()
            .fg(theme.text)
            .bg(theme.selection_bg)
            .add_modifier(Modifier::BOLD),
    );
    app.modal_hitboxes
        .push((ModalClickTarget::ClearInput, Rect::new(bx, btn_y, w2, 1)));
    bx += w2 + 2;
    put_str(
        buf,
        bx,
        btn_y,
        b3,
        Style::default()
            .fg(theme.text)
            .bg(theme.selection_bg)
            .add_modifier(Modifier::BOLD),
    );
    app.modal_hitboxes
        .push((ModalClickTarget::Close, Rect::new(bx, btn_y, w3, 1)));
}

fn draw_confirm_modal(
    f: &mut Frame,
    area: Rect,
    app: &mut TuiApp,
    action: ConfirmAction,
    detail: String,
) {
    let theme = app.theme;
    let w = 64u16.min(area.width.saturating_sub(4));
    let h = 6u16.min(area.height.saturating_sub(2));
    let rect = centered_in(area, w, h);
    let buf = f.buffer_mut();

    fill_rect(buf, rect, ' ', Style::default().bg(theme.surface));
    draw_box(buf, rect, Style::default().fg(theme.danger).bg(theme.surface));

    let inner_w = rect.width.saturating_sub(2);
    put_str(
        buf,
        rect.x + 2,
        rect.y + 1,
        action.title(),
        Style::default()
            .fg(theme.danger)
            .bg(theme.surface)
            .add_modifier(Modifier::BOLD),
    );
    put_str(
        buf,
        rect.x + 2,
        rect.y + 2,
        &truncate_str(&detail, inner_w.saturating_sub(2) as usize),
        Style::default().fg(theme.text).bg(theme.surface),
    );

    let btn_y = rect.y + 4;
    let b1 = " ↵ confirm ";
    let b2 = " esc cancel ";
    let w1 = b1.chars().count() as u16;
    let w2 = b2.chars().count() as u16;
    let bx = rect.x + rect.width.saturating_sub(w1 + 3 + w2) / 2;
    put_str(
        buf,
        bx,
        btn_y,
        b1,
        Style::default()
            .fg(theme.accent_fg)
            .bg(theme.danger)
            .add_modifier(Modifier::BOLD),
    );
    app.modal_hitboxes
        .push((ModalClickTarget::Primary, Rect::new(bx, btn_y, w1, 1)));
    let cx = bx + w1 + 3;
    put_str(
        buf,
        cx,
        btn_y,
        b2,
        Style::default()
            .fg(theme.text)
            .bg(theme.selection_bg)
            .add_modifier(Modifier::BOLD),
    );
    app.modal_hitboxes
        .push((ModalClickTarget::Close, Rect::new(cx, btn_y, w2, 1)));
}

#[allow(clippy::too_many_arguments)]
fn draw_launch_agent_modal(
    f: &mut Frame,
    area: Rect,
    app: &mut TuiApp,
    selected: usize,
    placement: LaunchPlacement,
    machine_id: String,
    label: String,
    editing_label: bool,
) {
    let theme = app.theme;
    let w = 74u16.min(area.width.saturating_sub(4));
    let h = 22u16.min(area.height.saturating_sub(4));
    let rect = centered_in(area, w, h);
    let buf = f.buffer_mut();

    fill_rect(buf, rect, ' ', Style::default().bg(theme.surface));
    draw_box(buf, rect, Style::default().fg(theme.pane_border).bg(theme.surface));
    put_str(
        buf,
        rect.x + 1,
        rect.y,
        "─ launch agent ",
        Style::default()
            .fg(theme.accent)
            .bg(theme.surface)
            .add_modifier(Modifier::BOLD),
    );

    let inner_w = rect.width.saturating_sub(2);

    // Row 1: Target host selector pills (`host: [ m1:ai-server ] [ m2:laptop ]`)
    let hy = rect.y + 1;
    put_str(
        buf,
        rect.x + 2,
        hy,
        "host:",
        Style::default().fg(theme.muted).bg(theme.surface),
    );
    let mut hx = rect.x + 8;
    let machines = app.machines.clone();
    for m in &machines {
        let is_act = m.id == machine_id;
        let pill = format!(" {} ", m.tag());
        let pw = pill.chars().count() as u16;
        if hx + pw >= rect.x + rect.width - 1 {
            break;
        }
        let st = if is_act {
            Style::default()
                .fg(theme.accent_fg)
                .bg(theme.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.subtext_dim).bg(theme.selection_bg)
        };
        put_str(buf, hx, hy, &pill, st);
        app.modal_hitboxes.push((
            ModalClickTarget::LaunchMachine(m.id.clone()),
            Rect::new(hx, hy, pw, 1),
        ));
        hx += pw + 1;
    }

    // Row 2: Placement selector pills
    let py = rect.y + 2;
    let mut px = rect.x + 2;
    for p in LAUNCH_PLACEMENTS {
        let is_act = *p == placement;
        let pill = format!(" {} ", p.label());
        let pw = pill.chars().count() as u16;
        let st = if is_act {
            Style::default()
                .fg(theme.accent_fg)
                .bg(theme.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.subtext_dim).bg(theme.selection_bg)
        };
        if px + pw < rect.x + rect.width - 1 {
            put_str(buf, px, py, &pill, st);
            app.modal_hitboxes
                .push((ModalClickTarget::LaunchPlacement(*p), Rect::new(px, py, pw, 1)));
            px += pw + 1;
        }
    }

    // Row 3: Optional label
    let ly = rect.y + 3;
    let lbl_str = if editing_label || !label.is_empty() {
        format!(" label: {label}{}", if editing_label { "▏" } else { "" })
    } else {
        " / optional label (press / to name tab or pane)".to_string()
    };
    put_str(
        buf,
        rect.x + 1,
        ly,
        &truncate_str(&lbl_str, inner_w as usize),
        Style::default()
            .fg(if editing_label || !label.is_empty() {
                theme.text
            } else {
                theme.muted
            })
            .bg(theme.surface),
    );

    for x in rect.x + 1..rect.x + rect.width - 1 {
        put_str(
            buf,
            x,
            rect.y + 4,
            "─",
            Style::default().fg(theme.border_dim).bg(theme.surface),
        );
    }

    let choices = app.launch_agent_choices_for(&machine_id);
    let list_y = rect.y + 5;
    let list_h = rect.height.saturating_sub(8) as usize;
    let off = if selected >= list_h {
        (selected + 1 - list_h).min(choices.len().saturating_sub(list_h))
    } else {
        0
    };
    for i in 0..list_h {
        let Some((name, installed)) = choices.get(off + i) else {
            break;
        };
        let idx = off + i;
        let ry = list_y + i as u16;
        let is_sel = idx == selected;
        let (icon, status_txt, col) = if *installed {
            ("✓", "installed", theme.success)
        } else {
            ("–", "not found", theme.muted)
        };
        let st = if is_sel {
            Style::default()
                .fg(theme.text)
                .bg(theme.selection_bg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.subtext).bg(theme.surface)
        };
        fill_rect(buf, Rect::new(rect.x + 1, ry, inner_w, 1), ' ', st);
        if is_sel {
            put_str(
                buf,
                rect.x + 2,
                ry,
                &format!("▸ {icon} {name:<14} {status_txt}"),
                st,
            );
        } else {
            put_str(
                buf,
                rect.x + 4,
                ry,
                icon,
                Style::default().fg(col).bg(theme.surface),
            );
            put_str(
                buf,
                rect.x + 6,
                ry,
                &format!("{name:<14}"),
                Style::default().fg(theme.text).bg(theme.surface),
            );
            put_str(
                buf,
                rect.x + 21,
                ry,
                status_txt,
                Style::default().fg(col).bg(theme.surface),
            );
        }
        app.modal_hitboxes.push((
            ModalClickTarget::LaunchHarness(idx),
            Rect::new(rect.x + 1, ry, inner_w, 1),
        ));
    }

    put_str(
        buf,
        rect.x + 2,
        rect.y + rect.height - 3,
        "↑↓ harness · tab placement · [/] host · / label",
        Style::default().fg(theme.muted).bg(theme.surface),
    );
    let b1 = " ↵ launch ";
    let b2 = " esc cancel ";
    let w1 = b1.chars().count() as u16;
    let w2 = b2.chars().count() as u16;
    let bx = rect.x + rect.width.saturating_sub(w1 + 3 + w2) / 2;
    let btn_y = rect.y + rect.height - 2;
    put_str(
        buf,
        bx,
        btn_y,
        b1,
        Style::default()
            .fg(theme.text)
            .bg(theme.selection_bg)
            .add_modifier(Modifier::BOLD),
    );
    app.modal_hitboxes
        .push((ModalClickTarget::Primary, Rect::new(bx, btn_y, w1, 1)));
    let cx = bx + w1 + 3;
    put_str(
        buf,
        cx,
        btn_y,
        b2,
        Style::default()
            .fg(theme.text)
            .bg(theme.selection_bg)
            .add_modifier(Modifier::BOLD),
    );
    app.modal_hitboxes
        .push((ModalClickTarget::Close, Rect::new(cx, btn_y, w2, 1)));
}

fn draw_machines_modal(f: &mut Frame, area: Rect, app: &mut TuiApp, selected: usize) {
    let theme = app.theme;
    let w = 74u16.min(area.width.saturating_sub(4));
    let h = 16u16.min(area.height.saturating_sub(4));
    let rect = centered_in(area, w, h);
    let buf = f.buffer_mut();

    fill_rect(buf, rect, ' ', Style::default().bg(theme.surface));
    draw_box(buf, rect, Style::default().fg(theme.pane_border).bg(theme.surface));
    put_str(
        buf,
        rect.x + 1,
        rect.y,
        "─ machines (m:w:t:p) ",
        Style::default()
            .fg(theme.accent)
            .bg(theme.surface)
            .add_modifier(Modifier::BOLD),
    );

    let inner_w = rect.width.saturating_sub(2);
    let list_y = rect.y + 2;
    let list_h = rect.height.saturating_sub(6) as usize;
    let machines = app.machines.clone();
    for (i, m) in machines.iter().take(list_h).enumerate() {
        let ry = list_y + i as u16;
        let is_sel = i == selected;
        let is_cur = m.id == app.active_machine_id;
        let ws_count = app
            .sessions_by_machine
            .get(&m.id)
            .map(|s| s.workspaces.len())
            .unwrap_or(0);
        let (ag_total, ag_work) = app.machine_agent_counts(&m.id);
        let icon = if m.is_local {
            "●"
        } else if m.is_connected() {
            "⇄"
        } else {
            "○"
        };
        let lat = m
            .latency_ms
            .map(|ms| format!("{ms}ms"))
            .unwrap_or_else(|| "—".into());
        let check = if is_cur { " ✓" } else { "" };
        let st = if is_sel {
            Style::default()
                .fg(theme.text)
                .bg(theme.selection_bg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.subtext).bg(theme.surface)
        };
        fill_rect(buf, Rect::new(rect.x + 1, ry, inner_w, 1), ' ', st);
        let ag_txt = if ag_work > 0 {
            format!("{ag_total}ag/{ag_work}act")
        } else {
            format!("{ag_total}ag")
        };
        let right = format!("{ws_count}ws  {ag_txt:<9} {:<7} {:>5}", m.mode, lat);
        let rx = rect.x + rect.width - 2 - right.chars().count() as u16;
        let left_str = format!("{} {} ({}){check}", icon, m.tag(), m.label);
        if is_sel {
            put_str(buf, rect.x + 2, ry, &format!("▸ {left_str}"), st);
            put_str(buf, rx, ry, &right, st);
        } else {
            put_str(
                buf,
                rect.x + 4,
                ry,
                &left_str,
                Style::default()
                    .fg(if m.is_connected() {
                        theme.text
                    } else {
                        theme.muted
                    })
                    .bg(theme.surface),
            );
            put_str(
                buf,
                rx,
                ry,
                &right,
                Style::default().fg(theme.muted).bg(theme.surface),
            );
        }
        app.modal_hitboxes.push((
            ModalClickTarget::MachineRow(i),
            Rect::new(rect.x + 1, ry, inner_w, 1),
        ));
    }

    put_str(
        buf,
        rect.x + 2,
        rect.y + rect.height - 3,
        "↑↓ select · enter focus host · n new workspace on host",
        Style::default().fg(theme.muted).bg(theme.surface),
    );
    let b1 = " ↵ focus ";
    let b2 = " esc close ";
    let w1 = b1.chars().count() as u16;
    let w2 = b2.chars().count() as u16;
    let bx = rect.x + rect.width.saturating_sub(w1 + 3 + w2) / 2;
    let btn_y = rect.y + rect.height - 2;
    put_str(
        buf,
        bx,
        btn_y,
        b1,
        Style::default()
            .fg(theme.text)
            .bg(theme.selection_bg)
            .add_modifier(Modifier::BOLD),
    );
    app.modal_hitboxes
        .push((ModalClickTarget::Primary, Rect::new(bx, btn_y, w1, 1)));
    let cx = bx + w1 + 3;
    put_str(
        buf,
        cx,
        btn_y,
        b2,
        Style::default()
            .fg(theme.text)
            .bg(theme.selection_bg)
            .add_modifier(Modifier::BOLD),
    );
    app.modal_hitboxes
        .push((ModalClickTarget::Close, Rect::new(cx, btn_y, w2, 1)));
}

/// Unified, sleek Lattice Platform Hub covering all built-in non-chat/non-pane CLI features:
/// Memory, DAGs & Runs, Bundles, Watches, Cron Schedules, Approvals/Escalations,
/// Traces & Metrics, Models & Harnesses, and Evals & System Info.
fn draw_platform_hub(
    f: &mut Frame,
    area: Rect,
    app: &mut TuiApp,
    tab: PlatformTab,
    selected: usize,
    filter: String,
    filtering: bool,
) {
    let theme = app.theme;
    let w = 98u16.min(area.width.saturating_sub(4));
    let h = 28u16.min(area.height.saturating_sub(4));
    if w < 36 || h < 12 {
        return;
    }
    let rect = centered_in(area, w, h);
    let buf = f.buffer_mut();

    fill_rect(buf, rect, ' ', Style::default().bg(theme.surface));
    draw_box(buf, rect, Style::default().fg(theme.pane_border).bg(theme.surface));
    let inner_w = rect.width.saturating_sub(2);
    let right_limit = rect.x + rect.width - 2;

    // Row 1: Title + Refresh + Close pills
    put_str(
        buf,
        rect.x + 2,
        rect.y + 1,
        "lattice · platform",
        Style::default()
            .fg(theme.text)
            .bg(theme.surface)
            .add_modifier(Modifier::BOLD),
    );
    let close_pill = " esc close ";
    let close_w = close_pill.chars().count() as u16;
    let close_x = rect.x + rect.width - 2 - close_w;
    put_str(
        buf,
        close_x,
        rect.y + 1,
        close_pill,
        Style::default()
            .fg(theme.text)
            .bg(theme.selection_bg)
            .add_modifier(Modifier::BOLD),
    );
    app.modal_hitboxes.push((
        ModalClickTarget::Close,
        Rect::new(close_x, rect.y + 1, close_w, 1),
    ));

    let ref_pill = " r refresh ";
    let ref_w = ref_pill.chars().count() as u16;
    let ref_x = close_x.saturating_sub(ref_w + 1);
    if ref_x > rect.x + 22 {
        put_str(
            buf,
            ref_x,
            rect.y + 1,
            ref_pill,
            Style::default().fg(theme.subtext).bg(theme.active_row_bg),
        );
        app.modal_hitboxes.push((
            ModalClickTarget::PlatformAction('r'),
            Rect::new(ref_x, rect.y + 1, ref_w, 1),
        ));
    }

    // Row 2: Tab strip (clickable!)
    let tab_y = rect.y + 2;
    let mut tx = rect.x + 2;
    for &t in PLATFORM_TABS {
        let lbl = format!(" {} ", t.label());
        let lw = lbl.chars().count() as u16;
        if tx + lw > right_limit {
            break;
        }
        let is_active = t == tab;
        let st = if is_active {
            Style::default()
                .fg(theme.accent_fg)
                .bg(theme.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.subtext_dim).bg(theme.surface)
        };
        put_str(buf, tx, tab_y, &lbl, st);
        app.modal_hitboxes
            .push((ModalClickTarget::PlatformTab(t), Rect::new(tx, tab_y, lw, 1)));
        tx += lw + 1;
    }

    // Row 3: Hairline rule
    for x in rect.x + 1..rect.x + rect.width - 1 {
        put_str(
            buf,
            x,
            rect.y + 3,
            "─",
            Style::default().fg(theme.divider).bg(theme.surface),
        );
    }

    let body_y = rect.y + 4;
    let footer_rule_y = rect.y + rect.height - 3;
    let footer_y = rect.y + rect.height - 2;
    let body_h = footer_rule_y.saturating_sub(body_y) as usize;

    // Row struct for clean unified rendering of selectable items
    struct HubRow {
        left: String,
        right: String,
        badge_col: Color,
        selectable: bool,
        item_idx: usize,
    }

    let banner_left: String;
    let mut banner_right = String::new();
    let mut banner_col = theme.subtext;
    let mut rows: Vec<HubRow> = Vec::new();
    let mut actions: Vec<(char, &str)> = Vec::new();
    let mut detail_line = String::new();

    match tab {
        PlatformTab::Memory => {
            banner_left = if app.platform.memory_enabled {
                format!(
                    "● semantic memory: ON   (hot: {} · cold: {})",
                    app.platform.memory_hot_count, app.platform.memory_cold_count
                )
            } else {
                format!(
                    "○ semantic memory: OFF   (hot: {} · cold: {} · press [e] to enable)",
                    app.platform.memory_hot_count, app.platform.memory_cold_count
                )
            };
            banner_col = if app.platform.memory_enabled {
                theme.text
            } else {
                theme.muted
            };
            banner_right = if filtering || !filter.is_empty() {
                format!("/ {filter}{}", if filtering { "▏" } else { "" })
            } else {
                "press / to search".into()
            };
            let q = filter.trim().to_ascii_lowercase();
            let filtered: Vec<_> = app
                .platform
                .memories
                .iter()
                .filter(|m| {
                    q.is_empty()
                        || m["title"].as_str().unwrap_or("").to_ascii_lowercase().contains(&q)
                        || m["content"].as_str().unwrap_or("").to_ascii_lowercase().contains(&q)
                        || m["scope"].as_str().unwrap_or("").to_ascii_lowercase().contains(&q)
                        || m["tier"].as_str().unwrap_or("").to_ascii_lowercase().contains(&q)
                })
                .collect();
            for (i, m) in filtered.iter().enumerate() {
                let pin = if m["pinned"].as_bool().unwrap_or(false) { "★ " } else { "· " };
                let title = m["title"].as_str().unwrap_or("untitled");
                let scope = m["scope"].as_str().unwrap_or("global");
                let cat = m["category"].as_str().unwrap_or("lesson");
                let tier = m["tier"].as_str().unwrap_or("hot");
                let tier_tag = if tier == "cold" { " [cold]" } else { "" };
                rows.push(HubRow {
                    left: format!("{pin}{title}"),
                    right: format!("{scope} · {cat}{tier_tag}"),
                    badge_col: if tier == "cold" { theme.subtext } else { theme.muted },
                    selectable: true,
                    item_idx: i,
                });
            }
            if let Some(m) = filtered.get(selected.min(filtered.len().saturating_sub(1))) {
                detail_line = m["content"].as_str().unwrap_or("").replace('\n', " ");
            }
            if rows.is_empty() {
                rows.push(HubRow {
                    left: "  No stored memories yet. Press [a] to add a lesson or convention.".into(),
                    right: String::new(),
                    badge_col: theme.muted,
                    selectable: false,
                    item_idx: 0,
                });
            }
            actions = vec![
                ('e', if app.platform.memory_enabled { "e disable" } else { "e enable" }),
                ('a', "a add"),
                ('p', "p pin"),
                ('d', "d delete"),
                ('P', "P prune"),
            ];
        }
        PlatformTab::DagsAndRuns => {
            banner_left = format!(
                "live pane dags: {}   ·   bundle runs: {}",
                app.dag_summaries.len(),
                app.bundle_runs.len()
            );
            let mut idx = 0usize;
            for (title, detail) in &app.dag_summaries {
                rows.push(HubRow {
                    left: format!("◆ {title}"),
                    right: detail.clone(),
                    badge_col: theme.subtext,
                    selectable: true,
                    item_idx: idx,
                });
                idx += 1;
            }
            for run in &app.bundle_runs {
                let rid = run["run_id"]
                    .as_str()
                    .or_else(|| run["id"].as_str())
                    .unwrap_or("run");
                let bid = run["bundle_id"].as_str().unwrap_or("bundle");
                let st = run["status"].as_str().unwrap_or("unknown");
                rows.push(HubRow {
                    left: format!("▸ {bid}  ({rid})"),
                    right: st.to_string(),
                    badge_col: match st {
                        "running" | "active" => theme.warning,
                        "completed" | "passed" => theme.success,
                        "failed" | "cancelled" => theme.danger,
                        _ => theme.muted,
                    },
                    selectable: true,
                    item_idx: idx,
                });
                idx += 1;
            }
            if let Some(ref g) = app.platform.selected_graph
                && let Some(nodes) = g["nodes"].as_array()
            {
                let summary: Vec<String> = nodes
                    .iter()
                    .take(6)
                    .map(|n| {
                        format!(
                            "{}:{}",
                            n["id"].as_str().unwrap_or("?"),
                            n["status"].as_str().unwrap_or("?")
                        )
                    })
                    .collect();
                detail_line = format!("graph: {}", summary.join(" → "));
            }
            if rows.is_empty() {
                rows.push(HubRow {
                    left: "  No active DAGs or Bundle Runs. Run `lattice dag set` or start a bundle.".into(),
                    right: String::new(),
                    badge_col: theme.muted,
                    selectable: false,
                    item_idx: 0,
                });
            }
            actions = vec![
                ('\r', "↵ graph"),
                ('f', "f finish step"),
                ('c', "c cancel"),
                ('d', "d delete"),
            ];
        }
        PlatformTab::Bundles => {
            let def = app
                .platform
                .default_bundle
                .as_deref()
                .unwrap_or("none");
            banner_left = format!(
                "registered bundles: {}   ·   default: {def}",
                app.platform.bundles.len()
            );
            for (i, b) in app.platform.bundles.iter().enumerate() {
                let bid = b["bundle_id"]
                    .as_str()
                    .or_else(|| b["id"].as_str())
                    .unwrap_or("bundle");
                let name = b["display_name"]
                    .as_str()
                    .or_else(|| b["name"].as_str())
                    .unwrap_or(bid);
                let ver = b["version"].as_str().unwrap_or("1.0");
                let is_def = app.platform.default_bundle.as_deref() == Some(bid);
                rows.push(HubRow {
                    left: format!("{}{name}  ({bid})", if is_def { "★ " } else { "· " }),
                    right: format!("v{ver}{}", if is_def { " · default" } else { "" }),
                    badge_col: if is_def { theme.text } else { theme.muted },
                    selectable: true,
                    item_idx: i,
                });
            }
            if rows.is_empty() {
                rows.push(HubRow {
                    left: "  No Agent Bundles registered. Press [i] to seed the 3 built-in starter bundles.".into(),
                    right: String::new(),
                    badge_col: theme.muted,
                    selectable: false,
                    item_idx: 0,
                });
            }
            actions = vec![
                ('i', "i init examples"),
                ('s', "s start run"),
                ('u', "u set default"),
                ('d', "d delete"),
            ];
        }
        PlatformTab::Watches => {
            banner_left = format!(
                "{} global watches: {}   ({} jobs)",
                if app.platform.watches_global { "●" } else { "○" },
                if app.platform.watches_global { "ON" } else { "OFF" },
                app.platform.watches.len()
            );
            for (i, w) in app.platform.watches.iter().enumerate() {
                let wid = w["id"].as_str().unwrap_or("watch");
                let tgt = w["target"].as_str().unwrap_or("pane");
                let st = w["status"].as_str().unwrap_or("idle");
                let ticks = w["tick_count"].as_u64().unwrap_or(0);
                let prompt = w["prompt"].as_str().unwrap_or("");
                rows.push(HubRow {
                    left: format!("▸ {wid}  →  {tgt}   {}", truncate_str(prompt, 36)),
                    right: format!("{st} · tick {ticks}"),
                    badge_col: match st {
                        "running" | "active" => theme.success,
                        "paused" => theme.warning,
                        _ => theme.muted,
                    },
                    selectable: true,
                    item_idx: i,
                });
            }
            if rows.is_empty() {
                rows.push(HubRow {
                    left: "  No timed watches active. Start one from any shell with `lattice watch start`.".into(),
                    right: String::new(),
                    badge_col: theme.muted,
                    selectable: false,
                    item_idx: 0,
                });
            }
            actions = vec![
                ('g', "g global on/off"),
                ('t', "t toggle"),
                ('x', "x stop"),
            ];
        }
        PlatformTab::Schedules => {
            banner_left = format!(
                "{} cron scheduler: {}   ({} schedules)",
                if app.platform.cron_enabled { "●" } else { "○" },
                if app.platform.cron_enabled { "ON" } else { "OFF" },
                app.platform.schedules.len()
            );
            for (i, s) in app.platform.schedules.iter().enumerate() {
                let name = s["name"]
                    .as_str()
                    .or_else(|| s["id"].as_str())
                    .unwrap_or("schedule");
                let expr = s["cron_expr"]
                    .as_str()
                    .or_else(|| s["cron"].as_str())
                    .unwrap_or("* * * * *");
                let bid = s["bundle_id"].as_str().unwrap_or("");
                let en = s["enabled"].as_bool().unwrap_or(false);
                rows.push(HubRow {
                    left: format!("{} {name}   ({expr})  →  {bid}", if en { "●" } else { "○" }),
                    right: if en { "enabled".into() } else { "paused".into() },
                    badge_col: if en { theme.success } else { theme.muted },
                    selectable: true,
                    item_idx: i,
                });
            }
            if rows.is_empty() {
                rows.push(HubRow {
                    left: "  No cron schedules configured. Add via `lattice schedule add` (e.g. Hotwash).".into(),
                    right: String::new(),
                    badge_col: theme.muted,
                    selectable: false,
                    item_idx: 0,
                });
            }
            actions = vec![
                ('e', if app.platform.cron_enabled { "e disable cron" } else { "e enable cron" }),
                ('t', "t toggle"),
                ('\r', "↵ run now"),
                ('d', "d delete"),
            ];
        }
        PlatformTab::Approvals => {
            banner_left = format!(
                "approvals: {}   ·   coordinator escalations: {}",
                app.platform.approvals.len(),
                app.platform.escalations.len()
            );
            let mut idx = 0usize;
            for rec in &app.platform.approvals {
                let rid = rec["id"].as_str().or_else(|| rec["record_id"].as_str()).unwrap_or("app");
                let st = rec["status"].as_str().unwrap_or("pending");
                let msg = rec["summary"]
                    .as_str()
                    .or_else(|| rec["reason"].as_str())
                    .or_else(|| rec["action"].as_str())
                    .unwrap_or("approval request");
                rows.push(HubRow {
                    left: format!("▲ [approval] {msg}  ({rid})"),
                    right: st.to_string(),
                    badge_col: if st == "pending" { theme.warning } else { theme.muted },
                    selectable: true,
                    item_idx: idx,
                });
                idx += 1;
            }
            for esc in &app.platform.escalations {
                let rid = esc["id"].as_str().or_else(|| esc["record_id"].as_str()).unwrap_or("esc");
                let st = esc["status"].as_str().unwrap_or("pending");
                let q = esc["question"]
                    .as_str()
                    .or_else(|| esc["summary"].as_str())
                    .unwrap_or("coordinator escalation");
                rows.push(HubRow {
                    left: format!("◆ [escalation] {q}  ({rid})"),
                    right: st.to_string(),
                    badge_col: if st == "pending" { theme.danger } else { theme.muted },
                    selectable: true,
                    item_idx: idx,
                });
                idx += 1;
            }
            if rows.is_empty() {
                rows.push(HubRow {
                    left: "  All clear — zero pending approvals or escalations.".into(),
                    right: String::new(),
                    badge_col: theme.muted,
                    selectable: false,
                    item_idx: 0,
                });
            }
            actions = vec![('y', "y approve / respond"), ('n', "n reject")];
        }
        PlatformTab::TracesMetrics => {
            let t = &app.platform.metrics["totals"];
            let turns = t["agent_turns"].as_u64().unwrap_or(0);
            let tokens = t["total_tokens"].as_u64().unwrap_or(0);
            let cached = t["cached_input_tokens"].as_u64().unwrap_or(0);
            let tools = t["tool_calls"].as_u64().unwrap_or(0);
            let avg_ms = t["avg_latency_ms"].as_u64().unwrap_or(0);
            banner_left = format!(
                "turns: {turns}   ·   tokens: {tokens} (cached {cached})   ·   tools: {tools}   ·   avg: {avg_ms}ms"
            );
            if let Some(by_b) = app.platform.metrics["by_bundle"].as_array() {
                for (i, b) in by_b.iter().enumerate() {
                    let bid = b["bundle_id"].as_str().unwrap_or("bundle");
                    let tok = b["total_tokens"].as_u64().unwrap_or(0);
                    let trn = b["agent_turns"].as_u64().unwrap_or(0);
                    rows.push(HubRow {
                        left: format!("▸ bundle {bid}"),
                        right: format!("{trn} turns · {tok} tok"),
                        badge_col: theme.subtext,
                        selectable: true,
                        item_idx: i,
                    });
                }
            }
            if let Some(by_h) = app.platform.metrics["by_harness"].as_array() {
                for (i, h) in by_h.iter().enumerate() {
                    let hname = h["harness"].as_str().unwrap_or("harness");
                    let sp_cnt = h["spans"].as_u64().unwrap_or(0);
                    let tok = h["input_tokens"].as_u64().unwrap_or(0)
                        + h["output_tokens"].as_u64().unwrap_or(0);
                    rows.push(HubRow {
                        left: format!("▸ harness {hname}"),
                        right: format!("{sp_cnt} spans · {tok} tok"),
                        badge_col: theme.subtext,
                        selectable: true,
                        item_idx: i,
                    });
                }
            }
            for (i, sp) in app.platform.traces.iter().take(20).enumerate() {
                let name = sp["name"]
                    .as_str()
                    .or_else(|| sp["span_name"].as_str())
                    .unwrap_or("span");
                let hname = sp["harness"].as_str().unwrap_or("");
                let dur = sp["latency_ms"]
                    .as_u64()
                    .or_else(|| sp["duration_ms"].as_u64())
                    .unwrap_or(0);
                let st = sp["status"].as_str().unwrap_or("ok");
                let left = if hname.is_empty() {
                    format!("· {name}")
                } else {
                    format!("· [{hname}] {name}")
                };
                rows.push(HubRow {
                    left,
                    right: format!("{st} · {dur}ms"),
                    badge_col: theme.muted,
                    selectable: true,
                    item_idx: rows.len() + i,
                });
            }
            if rows.is_empty() {
                rows.push(HubRow {
                    left: "  No OTel traces recorded yet. Run a bundle or delegated agent task to populate.".into(),
                    right: String::new(),
                    badge_col: theme.muted,
                    selectable: false,
                    item_idx: 0,
                });
            }
        }
        PlatformTab::ModelsHarnesses => {
            let orch_h = app.platform.orchestrator["harness"]
                .as_str()
                .or_else(|| app.platform.orchestrator["orchestrator_harness"].as_str())
                .unwrap_or("default");
            let orch_st = app.platform.orchestrator["status"]
                .as_str()
                .unwrap_or("ready");
            let seat_def_h = app
                .platform
                .seat_default_harness
                .as_deref()
                .unwrap_or("auto");
            let seat_def_m = app
                .platform
                .seat_default_model
                .as_deref()
                .unwrap_or("default");
            let allowed_label = if app.platform.seat_allowed_harnesses.is_empty() {
                "all installed".to_string()
            } else {
                app.platform.seat_allowed_harnesses.join(",")
            };
            banner_left = format!(
                "orch: {orch_h} ({orch_st}) · seat: {seat_def_h}/{seat_def_m} · allowed: {allowed_label}  [w=seat default  m=model  a=allow]"
            );
            let mut idx = 0usize;
            for ep in &app.platform.endpoints {
                let name = ep["name"].as_str().or_else(|| ep["id"].as_str()).unwrap_or("endpoint");
                let url = ep["base_url"].as_str().unwrap_or("");
                rows.push(HubRow {
                    left: format!("⇄ [endpoint] {name}   {url}"),
                    right: ep["kind"].as_str().unwrap_or("openai").to_string(),
                    badge_col: theme.subtext,
                    selectable: true,
                    item_idx: idx,
                });
                idx += 1;
            }
            for h_prof in &app.platform.harnesses {
                let name = h_prof["name"].as_str().unwrap_or("harness");
                let name_lc = name.to_ascii_lowercase();
                let prov = h_prof["provider"].as_str().unwrap_or(name);
                let auth = h_prof["auth_mode"].as_str().unwrap_or("subscription");
                let is_orch = name == orch_h;
                let is_seat_def = app
                    .platform
                    .seat_default_harness
                    .as_deref()
                    .is_some_and(|d| d.eq_ignore_ascii_case(name));
                let installed = prov == "mock"
                    || lattice_adapters::find_harness_binary(prov).is_some();
                let allowed = app.platform.seat_allowed_harnesses.is_empty()
                    || app.platform.seat_allowed_harnesses.iter().any(|x| x == &name_lc);
                let marker = if is_orch {
                    "★"
                } else if is_seat_def {
                    "◆"
                } else if installed {
                    "✓"
                } else {
                    "·"
                };
                let badge = if is_orch && is_seat_def {
                    format!("ORCH+SEAT · {auth}")
                } else if is_orch {
                    format!("ORCH · {auth}")
                } else if is_seat_def {
                    format!("SEAT · {auth}")
                } else if installed && allowed {
                    format!("installed · {auth}")
                } else if installed {
                    format!("blocked · {auth}")
                } else {
                    format!("not found · {auth}")
                };
                rows.push(HubRow {
                    left: format!("{marker} [harness] {name}   provider: {prov}"),
                    right: badge,
                    badge_col: if is_orch {
                        theme.accent
                    } else if installed {
                        theme.success
                    } else {
                        theme.muted
                    },
                    selectable: true,
                    item_idx: idx,
                });
                idx += 1;
            }
            if rows.is_empty() {
                rows.push(HubRow {
                    left: "  No custom endpoints or harnesses. Add via `lattice endpoint` / `lattice harness`.".into(),
                    right: String::new(),
                    badge_col: theme.muted,
                    selectable: false,
                    item_idx: 0,
                });
            }
            actions = vec![
                ('s', "s orchestrator"),
                ('w', "w worker"),
                ('b', "b restart orch"),
                ('r', "r refresh"),
            ];
        }
        PlatformTab::EvalsSystem => {
            let ver = app.platform.system_info["version"]
                .as_str()
                .unwrap_or("0.1.0");
            let pid = app.platform.system_info["pid"].as_u64().unwrap_or(0);
            banner_left = format!("lattice v{ver}   ·   pid {pid}   ·   SEC-03 local guardrail evals");
            let mut idx = 0usize;
            if let Some(obj) = app.platform.system_info.as_object() {
                for (k, v) in obj.iter().take(8) {
                    let val_str = match v {
                        serde_json::Value::String(s) => s.clone(),
                        serde_json::Value::Bool(b) => if *b { "enabled".into() } else { "off".into() },
                        serde_json::Value::Number(n) => n.to_string(),
                        serde_json::Value::Array(a) => format!("{} items", a.len()),
                        _ => v.to_string(),
                    };
                    rows.push(HubRow {
                        left: format!("· {k}"),
                        right: truncate_str(&val_str, 46),
                        badge_col: theme.subtext,
                        selectable: true,
                        item_idx: idx,
                    });
                    idx += 1;
                }
            }
            if let Some(ref ev) = app.platform.last_eval {
                let passed = ev["passed"].as_bool().unwrap_or(false);
                detail_line = format!(
                    "last eval: {} — {}",
                    if passed { "PASSED ✓" } else { "ISSUES DETECTED" },
                    truncate_str(&ev.to_string(), 70)
                );
            }
            actions = vec![('\r', "↵ run SEC-03 eval")];
        }
    }

    // Banner row (`body_y`)
    fill_rect(
        buf,
        Rect::new(rect.x + 1, body_y, inner_w, 1),
        ' ',
        Style::default().bg(theme.active_row_bg),
    );
    let br_w = banner_right.chars().count() as u16;
    let bl_max = inner_w.saturating_sub(br_w + 4) as usize;
    put_str(
        buf,
        rect.x + 2,
        body_y,
        &truncate_str(&banner_left, bl_max),
        Style::default().fg(banner_col).bg(theme.active_row_bg),
    );
    if !banner_right.is_empty() && br_w + 3 < inner_w {
        put_str(
            buf,
            right_limit.saturating_sub(br_w),
            body_y,
            &banner_right,
            Style::default()
                .fg(if filtering { theme.text } else { theme.muted })
                .bg(theme.active_row_bg),
        );
    }

    // Scrollable list rows (`body_y + 2 .. footer_rule_y`)
    let has_detail = !detail_line.is_empty() && body_h >= 6;
    let list_y = body_y + 2;
    let list_h = body_h.saturating_sub(if has_detail { 4 } else { 2 });
    let total_sel = rows.iter().filter(|r| r.selectable).count();
    let sel_clamped = if total_sel == 0 {
        0
    } else {
        selected.min(total_sel - 1)
    };
    let scroll_off = if list_h == 0 || rows.len() <= list_h {
        0
    } else if sel_clamped >= list_h.saturating_sub(1) {
        (sel_clamped + 2)
            .saturating_sub(list_h)
            .min(rows.len().saturating_sub(list_h))
    } else {
        0
    };

    for (vi, row) in rows.iter().skip(scroll_off).take(list_h).enumerate() {
        let ry = list_y + vi as u16;
        let is_sel = row.selectable && row.item_idx == sel_clamped;
        let row_bg = if is_sel {
            theme.selection_bg
        } else {
            theme.surface
        };
        let r_rect = Rect::new(rect.x + 1, ry, inner_w, 1);
        fill_rect(buf, r_rect, ' ', Style::default().bg(row_bg));
        if is_sel {
            put_str(
                buf,
                rect.x + 1,
                ry,
                "▎",
                Style::default().fg(theme.accent).bg(row_bg),
            );
        }
        let rw = row.right.chars().count() as u16;
        let rx = right_limit.saturating_sub(rw);
        let max_l = rx.saturating_sub(rect.x + 4) as usize;
        put_str(
            buf,
            rect.x + 3,
            ry,
            &truncate_str(&row.left, max_l),
            Style::default()
                .fg(if is_sel { theme.text } else if row.selectable { theme.subtext } else { theme.muted })
                .bg(row_bg)
                .add_modifier(if is_sel { Modifier::BOLD } else { Modifier::empty() }),
        );
        if !row.right.is_empty() && rx > rect.x + 5 {
            put_str(
                buf,
                rx,
                ry,
                &row.right,
                Style::default()
                    .fg(if is_sel { theme.text } else { row.badge_col })
                    .bg(row_bg),
            );
        }
        if row.selectable {
            app.modal_hitboxes
                .push((ModalClickTarget::PlatformRow(row.item_idx), r_rect));
        }
    }

    if has_detail {
        let dy = footer_rule_y - 1;
        put_str(
            buf,
            rect.x + 2,
            dy,
            &truncate_str(&detail_line, inner_w.saturating_sub(2) as usize),
            Style::default().fg(theme.subtext_dim).bg(theme.surface),
        );
    }

    // Bottom hairline + clickable action pills
    for x in rect.x + 1..rect.x + rect.width - 1 {
        put_str(
            buf,
            x,
            footer_rule_y,
            "─",
            Style::default().fg(theme.divider).bg(theme.surface),
        );
    }
    let mut ax = rect.x + 2;
    for (ch, lbl) in &actions {
        let pill = format!(" {lbl} ");
        let pw = pill.chars().count() as u16;
        if ax + pw > right_limit.saturating_sub(18) {
            break;
        }
        put_str(
            buf,
            ax,
            footer_y,
            &pill,
            Style::default()
                .fg(theme.text)
                .bg(theme.active_row_bg)
                .add_modifier(Modifier::BOLD),
        );
        app.modal_hitboxes
            .push((ModalClickTarget::PlatformAction(*ch), Rect::new(ax, footer_y, pw, 1)));
        ax += pw + 1;
    }
    let nav_hint = "tab switch · ↑↓ select";
    let nh_w = nav_hint.chars().count() as u16;
    if right_limit.saturating_sub(nh_w) > ax + 1 {
        put_str(
            buf,
            right_limit.saturating_sub(nh_w),
            footer_y,
            nav_hint,
            Style::default().fg(theme.muted).bg(theme.surface),
        );
    }
}

fn draw_toasts(f: &mut Frame, area: Rect, app: &TuiApp) {
    let theme = app.theme;
    let buf = f.buffer_mut();

    if let Some(ref toast) = app.toast {
        let msg = format!(" {} ", toast.message);
        let tw = (msg.chars().count() as u16 + 2).min(area.width.saturating_sub(4));
        let tx = if toast.is_clipboard {
            area.x + area.width.saturating_sub(tw) / 2
        } else {
            area.x + area.width.saturating_sub(tw + 2)
        };
        let ty = area.y + area.height.saturating_sub(4);
        let rect = Rect::new(tx, ty, tw, 3.min(area.height));
        fill_rect(buf, rect, ' ', Style::default().bg(theme.surface));
        draw_box(
            buf,
            rect,
            Style::default()
                .fg(if toast.is_error {
                    theme.danger
                } else {
                    theme.accent
                })
                .bg(theme.surface),
        );
        put_str(
            buf,
            rect.x + 1,
            rect.y + 1,
            &truncate_str(&msg, rect.width.saturating_sub(2) as usize),
            Style::default()
                .fg(theme.text)
                .bg(theme.surface)
                .add_modifier(Modifier::BOLD),
        );
    }
}

fn render_pty_grid(
    buf: &mut Buffer,
    area: Rect,
    snap: Option<&ScreenSnapshot>,
    selection: Option<&PaneSelection>,
    draw_cursor: bool,
    theme: ThemePalette,
    canvas_bg: Color,
    cursor_out: &mut Option<(u16, u16)>,
) {
    let Some(snap) = snap else {
        fill_rect(buf, area, ' ', Style::default().bg(canvas_bg));
        return;
    };

    let buf_area = *buf.area();
    let buf_w = buf_area.width as usize;
    let x0 = area.x.max(buf_area.x);
    let y0 = area.y.max(buf_area.y);
    let x1 = area.x.saturating_add(area.width).min(buf_area.x + buf_area.width);
    let y1 = area.y.saturating_add(area.height).min(buf_area.y + buf_area.height);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    let norm_sel = selection.map(|s| normalize_selection(s.anchor, s.end));
    let default_fg = theme.text;
    let x_col_start = (x0 - area.x) as usize;
    let visible_cols = (x1 - x0) as usize;
    let buf_x_off = (x0 - buf_area.x) as usize;

    for sy in y0..y1 {
        let r = (sy - area.y) as usize;
        let row_base = (sy - buf_area.y) as usize * buf_w + buf_x_off;
        let Some(row_cells) = snap.grid.get(r) else {
            for dst in &mut buf.content[row_base..row_base + visible_cols] {
                if dst.symbol() != " " {
                    dst.set_symbol(" ");
                }
                dst.fg = default_fg;
                dst.bg = canvas_bg;
                dst.modifier = Modifier::empty();
            }
            continue;
        };
        let count = visible_cols.min(row_cells.len().saturating_sub(x_col_start));
        if count > 0 {
            let dst_slice = &mut buf.content[row_base..row_base + count];
            let src_slice = &row_cells[x_col_start..x_col_start + count];

            if norm_sel.is_none() {
                // Ultra-fast common path: zero selection checks, flat slice writes, single-byte set_char!
                for (dst, cell) in dst_slice.iter_mut().zip(src_slice.iter()) {
                    let ch = sanitize_pty_cell_symbol(&cell.text);
                    let cb = ch.as_bytes();
                    if cb.len() == 1 {
                        if cb[0] != b' ' {
                            dst.set_char(cb[0] as char);
                        } else if dst.symbol() != " " {
                            dst.set_symbol(" ");
                        }
                    } else {
                        dst.set_symbol(ch);
                    }
                    if matches!(cell.fg, TerminalColor::Default)
                        && matches!(cell.bg, TerminalColor::Default)
                        && !cell.bold
                        && !cell.italic
                        && !cell.underline
                        && !cell.inverse
                    {
                        dst.fg = default_fg;
                        dst.bg = canvas_bg;
                        dst.modifier = Modifier::empty();
                    } else {
                        let (fg, bg) = adapt_pty_colors_for_theme(
                            cell.fg,
                            cell.bg,
                            cell.inverse,
                            theme,
                            canvas_bg,
                        );
                        let mut m = Modifier::empty();
                        if cell.bold {
                            m |= Modifier::BOLD;
                        }
                        if cell.italic {
                            m |= Modifier::ITALIC;
                        }
                        if cell.underline {
                            m |= Modifier::UNDERLINED;
                        }
                        dst.fg = fg;
                        dst.bg = bg;
                        dst.modifier = m;
                    }
                }
            } else if let Some((start, end)) = norm_sel {
                for (i, (dst, cell)) in dst_slice.iter_mut().zip(src_slice.iter()).enumerate() {
                    let c = (x_col_start + i) as u16;
                    let (mut fg, mut bg) = adapt_pty_colors_for_theme(
                        cell.fg,
                        cell.bg,
                        cell.inverse,
                        theme,
                        canvas_bg,
                    );
                    if cell_in_selection(c, r as u16, start, end) {
                        fg = theme.accent_fg;
                        bg = theme.accent;
                    }
                    let mut m = Modifier::empty();
                    if cell.bold {
                        m |= Modifier::BOLD;
                    }
                    if cell.italic {
                        m |= Modifier::ITALIC;
                    }
                    if cell.underline {
                        m |= Modifier::UNDERLINED;
                    }
                    let ch = sanitize_pty_cell_symbol(&cell.text);
                    if ch != " " || dst.symbol() != " " {
                        dst.set_symbol(ch);
                    }
                    dst.fg = fg;
                    dst.bg = bg;
                    dst.modifier = m;
                }
            }
        }
        // Paint any remaining trailing columns beyond `row_cells.len()` with clean canvas_bg
        if count < visible_cols {
            for dst in &mut buf.content[row_base + count..row_base + visible_cols] {
                if dst.symbol() != " " {
                    dst.set_symbol(" ");
                }
                dst.fg = default_fg;
                dst.bg = canvas_bg;
                dst.modifier = Modifier::empty();
            }
        }
    }

    if draw_cursor {
        let cx = area.x + snap.cursor_x.min(area.width.saturating_sub(1));
        let cy = area.y + snap.cursor_y.min(area.height.saturating_sub(1));
        *cursor_out = Some((cx, cy));
    }
}

/// Sanitize raw PTY cell text so control codes, bidi overrides, zero-width combiners, or
/// fuzz/binary artifacts inside a pane can NEVER corrupt borders or misalign TUI columns.
#[inline(always)]
fn sanitize_pty_cell_symbol(raw: &str) -> &str {
    let bytes = raw.as_bytes();
    if bytes.len() == 1 {
        let b = bytes[0];
        return if (0x20..0x7f).contains(&b) { raw } else { " " };
    }
    if bytes.is_empty() {
        return " ";
    }
    sanitize_pty_cell_symbol_slow(raw)
}

#[cold]
fn sanitize_pty_cell_symbol_slow(raw: &str) -> &str {
    let Some(first) = raw.chars().next() else {
        return " ";
    };
    let code = first as u32;
    if code < 0x20
        || code == 0x7f
        || (0x80..=0x9f).contains(&code)
        || matches!(
            code,
            0x200b..=0x200f | 0x202a..=0x202e | 0x2066..=0x2069 | 0xfeff | 0xfffd
        )
    {
        return " ";
    }
    if raw.chars().count() > 1 && !raw.is_ascii() {
        return " ";
    }
    if code >= 0x1f000 {
        return " ";
    }
    raw
}

/// Animated monochrome-friendly status indicators (`◐◓◑◒` while working, `×` blocked, `●` done, `○` idle, `·` shell).
pub fn state_indicator(
    state: AgentState,
    style: StatusIndicatorStyle,
    theme: ThemePalette,
    spinner_tick: u8,
) -> (&'static str, Color) {
    const WORK_FRAMES: [&str; 4] = ["◐", "◓", "◑", "◒"];
    match style {
        StatusIndicatorStyle::Dots => match state {
            AgentState::Blocked => ("●", theme.danger),
            AgentState::Working => ("●", theme.warning),
            AgentState::Done => ("●", theme.success),
            AgentState::Idle => ("○", theme.subtext_dim),
            AgentState::Unknown | AgentState::None => ("·", theme.muted),
        },
        StatusIndicatorStyle::Symbols => match state {
            AgentState::Blocked => ("×", theme.danger),
            AgentState::Working => (WORK_FRAMES[(spinner_tick as usize) % 4], theme.warning),
            AgentState::Done => ("●", theme.success),
            AgentState::Idle => ("○", theme.subtext_dim),
            AgentState::Unknown | AgentState::None => ("·", theme.muted),
        },
    }
}

pub fn normalize_selection(a: (u16, u16), b: (u16, u16)) -> ((u16, u16), (u16, u16)) {
    if a.1 < b.1 || (a.1 == b.1 && a.0 <= b.0) {
        (a, b)
    } else {
        (b, a)
    }
}

pub fn cell_in_selection(col: u16, row: u16, start: (u16, u16), end: (u16, u16)) -> bool {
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

fn centered_in(area: Rect, w: u16, h: u16) -> Rect {
    let x = area.x + area.width.saturating_sub(w) / 2;
    let y = area.y + area.height.saturating_sub(h) / 2;
    Rect::new(x, y, w.min(area.width), h.min(area.height))
}

fn dim_buffer(buf: &mut Buffer, area: Rect, theme: ThemePalette) {
    if matches!(theme.panel_bg, Color::Reset) {
        for y in area.y..area.y + area.height {
            for x in area.x..area.x + area.width {
                let cell = &mut buf[(x, y)];
                cell.modifier.insert(Modifier::DIM);
            }
        }
        return;
    }
    // Softly blend foreground RGBs toward cell background instead of xterm SGR 2 DIM,
    // which washes out light-theme backdrops to near-invisible in browser terminals.
    let blend_factor = if theme.is_light { 0.30 } else { 0.36 };
    for y in area.y..area.y + area.height {
        for x in area.x..area.x + area.width {
            let cell = &mut buf[(x, y)];
            let fg_rgb = color_to_rgb(cell.fg, !theme.is_light);
            let bg_rgb = color_to_rgb(cell.bg, theme.is_light);
            let dimmed = blend_rgb(fg_rgb, bg_rgb, blend_factor);
            cell.fg = Color::Rgb(dimmed.0, dimmed.1, dimmed.2);
        }
    }
}

fn fill_rect(buf: &mut Buffer, rect: Rect, ch: char, style: Style) {
    let area = *buf.area();
    let x0 = rect.x.max(area.x);
    let y0 = rect.y.max(area.y);
    let x1 = rect.x.saturating_add(rect.width).min(area.x + area.width);
    let y1 = rect.y.saturating_add(rect.height).min(area.y + area.height);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let mut enc = [0u8; 4];
    let sym = ch.encode_utf8(&mut enc);
    let fg = style.fg.unwrap_or(Color::Reset);
    let bg = style.bg.unwrap_or(Color::Reset);
    let modifier = style.add_modifier;
    let buf_w = area.width as usize;
    let col_start = (x0 - area.x) as usize;
    let col_end = (x1 - area.x) as usize;
    for y in y0..y1 {
        let base = (y - area.y) as usize * buf_w;
        for cell in &mut buf.content[base + col_start..base + col_end] {
            if sym != " " || cell.symbol() != " " {
                cell.set_symbol(sym);
            }
            cell.fg = fg;
            cell.bg = bg;
            cell.modifier = modifier;
        }
    }
}

fn draw_box(buf: &mut Buffer, rect: Rect, style: Style) {
    if rect.width < 2 || rect.height < 2 {
        return;
    }
    let x0 = rect.x;
    let y0 = rect.y;
    let x1 = rect.x + rect.width - 1;
    let y1 = rect.y + rect.height - 1;

    put_str(buf, x0, y0, "╭", style);
    put_str(buf, x1, y0, "╮", style);
    put_str(buf, x0, y1, "╰", style);
    put_str(buf, x1, y1, "╯", style);
    for x in (x0 + 1)..x1 {
        put_str(buf, x, y0, "─", style);
        put_str(buf, x, y1, "─", style);
    }
    for y in (y0 + 1)..y1 {
        put_str(buf, x0, y, "│", style);
        put_str(buf, x1, y, "│", style);
    }
}

fn put_str(buf: &mut Buffer, x: u16, y: u16, text: &str, style: Style) {
    let area = *buf.area();
    if y < area.y || y >= area.y + area.height {
        return;
    }
    let row_base = (y - area.y) as usize * area.width as usize;
    let x_max = area.x + area.width;
    let mut cx = x;
    let mut enc = [0u8; 4];
    for ch in text.chars() {
        if cx >= x_max {
            break;
        }
        if cx >= area.x {
            let cell = &mut buf.content[row_base + (cx - area.x) as usize];
            cell.modifier.remove(Modifier::DIM);
            cell.set_symbol(ch.encode_utf8(&mut enc));
            cell.set_style(style);
        }
        cx = cx.saturating_add(1);
    }
}

pub fn truncate_str(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if s.chars().count() <= max_chars {
        s.to_string()
    } else if max_chars == 1 {
        "…".to_string()
    } else {
        let mut out: String = s.chars().take(max_chars - 1).collect();
        out.push('…');
        out
    }
}

#[allow(dead_code)]
fn _touch(_a: &AgentInfo) {}
