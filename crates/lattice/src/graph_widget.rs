#![allow(dead_code)]

use std::collections::{HashMap, HashSet, VecDeque};

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::{Block, Borders};
use serde_json::Value;

use crate::theme::ThemePalette;

const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const WAVE_FRAMES: &[&str] = &["▰▱▱▱", "▱▰▱▱", "▱▱▰▱", "▱▱▱▰", "▱▱▰▱", "▱▰▱▱"];
const PULSE_ARROWS: &[&str] = &["│", "┃", "▼", "◆"];

/// Clickable / selectable node region returned by `render_visual_graph` so clicking
/// any node box opens its live agent Seat pane (or nested child Bundle Run).
#[derive(Debug, Clone)]
pub struct GraphHitBox {
    pub rect: Rect,
    pub seat_id: Option<String>,
    pub child_run_id: Option<String>,
}

#[derive(Debug, Clone)]
struct GraphNodeInfo {
    step_id: String,
    branch_id: String,
    kind: String,
    status: String,
    seat_id: Option<String>,
    child_run_id: Option<String>,
    attempt_count: i64,
    tool_kind: Option<String>,
    tool_detail: Option<String>,
    tool_seq: u64,
}

#[derive(Debug, Clone)]
struct BoxPlacement {
    step_id: String,
    branch_id: String,
    rect: Rect,
}

/// Renders an ACTUAL 2D visual box-and-edge Execution Graph directly onto the Ratatui buffer.
/// Displays per-tool-call icons right inside active nodes, animated running borders/waves,
/// parallel fork/join lanes, cycle guard loop rails, and returns clickable `GraphHitBox`es.
#[allow(clippy::too_many_arguments)]
pub fn render_visual_graph(
    f: &mut Frame,
    area: Rect,
    graph: Option<&Value>,
    selected_node_idx: usize,
    tick: u64,
    animation_mode: &str,
    focused: bool,
    is_nested: bool,
    theme: ThemePalette,
) -> Vec<GraphHitBox> {
    let mut hitboxes = Vec::new();
    let border_style = if focused {
        Style::default().fg(theme.accent)
    } else {
        Style::default().fg(theme.border_dim)
    };

    let title = if let Some(g) = graph {
        let raw_bid = g["bundle_id"].as_str().unwrap_or("");
        let short_bid = raw_bid.strip_prefix("lattice.").unwrap_or(raw_bid);
        let ver = g["bundle_version"].as_str().unwrap_or("");
        let st = g["run_status"].as_str().unwrap_or("").to_uppercase();
        let nested_hint = if is_nested { " • [Bksp] Parent" } else { "" };
        if st == "PREVIEW" {
            format!(" Bundle Graph Preview: {short_bid}@{ver} • [Enter] Launch • [g] Blueprint ")
        } else {
            format!(" Execution Graph: {short_bid}@{ver} [{st}]{nested_hint} • Click or [Enter] node for Live Agent Pane ")
        }
    } else {
        " Execution Graph — No Bundle Runs Yet (Ask Orchestrator or Launch in Catalog) ".to_string()
    };

    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(border_style);
    let inner = block.inner(area);
    f.render_widget(block, area);

    if inner.width < 20 || inner.height < 6 {
        return hitboxes;
    }

    let buf = f.buffer_mut();
    let anim_tick = match animation_mode {
        "off" => 0,
        "subtle" => tick / 3,
        _ => tick,
    };

    let Some(g) = graph else {
        let msg = "No active Bundle Runs. Switch to Orchestrator or Catalog to start an Agent Bundle.";
        let x = inner.x + inner.width.saturating_sub(msg.chars().count() as u16) / 2;
        let y = inner.y + inner.height / 2;
        put_str(buf, x, y, msg, Style::default().fg(theme.muted));
        return hitboxes;
    };

    let raw_nodes = g["nodes"].as_array().cloned().unwrap_or_default();
    if raw_nodes.is_empty() {
        return hitboxes;
    }

    let nodes: Vec<GraphNodeInfo> = raw_nodes
        .iter()
        .map(|n| {
            let act = n.get("live_activity").filter(|v| !v.is_null());
            GraphNodeInfo {
                step_id: n["step_id"].as_str().unwrap_or("").to_string(),
                branch_id: n["branch_id"].as_str().unwrap_or("").to_string(),
                kind: n["kind"].as_str().unwrap_or("agent").to_string(),
                status: n["status"].as_str().unwrap_or("pending").to_string(),
                seat_id: n["seat_id"].as_str().map(String::from),
                child_run_id: n["child_run_id"].as_str().map(String::from),
                attempt_count: n["attempt_count"].as_i64().unwrap_or(0),
                tool_kind: act.and_then(|a| a["tool_kind"].as_str()).map(String::from),
                tool_detail: act.and_then(|a| a["tool_detail"].as_str()).map(String::from),
                tool_seq: act.and_then(|a| a["tool_seq"].as_u64()).unwrap_or(0),
            }
        })
        .collect();

    let mut top_map: HashMap<String, GraphNodeInfo> = HashMap::new();
    let mut branches_map: HashMap<String, Vec<GraphNodeInfo>> = HashMap::new();
    for n in &nodes {
        if n.branch_id.is_empty() {
            top_map.insert(n.step_id.clone(), n.clone());
        } else {
            branches_map
                .entry(n.step_id.clone())
                .or_default()
                .push(n.clone());
        }
    }

    // Topological ordering from entry_step_id + non-cycle edges
    let entry = g["entry_step_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| nodes[0].step_id.clone());

    let mut fwd_adj: HashMap<String, Vec<String>> = HashMap::new();
    if let Some(edges) = g["edges"].as_array() {
        for e in edges {
            if e["is_cycle"].as_bool().unwrap_or(false) {
                continue;
            }
            let from = e["from_step_id"].as_str().unwrap_or("").to_string();
            let to = e["to_step_id"].as_str().unwrap_or("").to_string();
            if !to.starts_with('$') && top_map.contains_key(&to) {
                fwd_adj.entry(from).or_default().push(to);
            }
        }
    }

    let mut ordered_steps: Vec<String> = Vec::new();
    let mut visited: HashSet<String> = HashSet::new();
    let mut q: VecDeque<String> = VecDeque::new();
    if top_map.contains_key(&entry) {
        q.push_back(entry.clone());
        visited.insert(entry);
    }
    while let Some(u) = q.pop_front() {
        ordered_steps.push(u.clone());
        if let Some(nbrs) = fwd_adj.get(&u) {
            for v in nbrs {
                if visited.insert(v.clone()) {
                    q.push_back(v.clone());
                }
            }
        }
    }
    let mut remaining: Vec<String> = top_map
        .keys()
        .filter(|k| !visited.contains(*k))
        .cloned()
        .collect();
    remaining.sort();
    ordered_steps.extend(remaining);

    // Build flat ordered list of clickable leaf nodes (matching exact visual layout order!)
    let mut selectable_keys: Vec<(String, String)> = Vec::new();
    for step_id in &ordered_steps {
        if let Some(node) = top_map.get(step_id) {
            if node.kind == "parallel"
                && let Some(branches) = branches_map.get(step_id)
                && !branches.is_empty()
            {
                for br in branches {
                    selectable_keys.push((br.step_id.clone(), br.branch_id.clone()));
                }
            } else {
                selectable_keys.push((node.step_id.clone(), String::new()));
            }
        }
    }
    let selected_key = if focused && !selectable_keys.is_empty() {
        Some(selectable_keys[selected_node_idx.min(selectable_keys.len() - 1)].clone())
    } else {
        None
    };

    let cycle_guards = g["cycle_guards"].as_array().cloned().unwrap_or_default();
    let right_gutter: u16 = if cycle_guards.is_empty() { 0 } else { 14 };
    let canvas_w = inner.width.saturating_sub(right_gutter).max(20);

    let total_rows = ordered_steps.len().max(1) as u16;
    let available_h = inner.height.saturating_sub(3);
    let box_h: u16 = if total_rows * 7 <= available_h {
        5
    } else if total_rows * 5 <= available_h {
        4
    } else {
        3
    };
    let edge_gap: u16 = if total_rows * (box_h + 2) <= available_h {
        2
    } else {
        1
    };

    // Legend strip on bottom row showing per-tool icon meanings clearly!
    let legend_y = inner.y + inner.height - 1;
    let legend = " Tool Icons: ⚙ bash  ✎ edit  ◎ search  ⚡ lattice  ◈ mcp  ∿ think  ✦ reply   │   Click node or ↑/↓ + Enter = Live Agent Pane ";
    put_str(
        buf,
        inner.x,
        legend_y,
        &truncate_str(legend, inner.width as usize),
        Style::default().fg(theme.muted),
    );

    let mut y = inner.y + 1;
    let mut placements: Vec<BoxPlacement> = Vec::new();
    let center_x = inner.x + canvas_w / 2;

    for (idx, step_id) in ordered_steps.iter().enumerate() {
        if y + box_h > legend_y {
            break;
        }
        let Some(node) = top_map.get(step_id) else {
            continue;
        };

        if idx > 0 && edge_gap > 0 {
            let edge_y_start = y.saturating_sub(edge_gap);
            let active_in = node.status == "running" || node.status == "waiting";
            draw_vertical_edge(buf, center_x, edge_y_start, edge_gap, active_in, anim_tick, theme);
        }

        if node.kind == "parallel"
            && let Some(branches) = branches_map.get(step_id)
            && !branches.is_empty()
        {
            let bcount = branches.len() as u16;
            let gap = 2u16;
            let total_gaps = gap * bcount.saturating_sub(1);
            let bw = ((canvas_w.saturating_sub(total_gaps + 4)) / bcount).clamp(14, 30);
            let row_w = bw * bcount + total_gaps;
            let start_x = inner.x + canvas_w.saturating_sub(row_w) / 2;

            let fork_y = y;
            let centers: Vec<u16> = (0..bcount)
                .map(|i| start_x + i * (bw + gap) + bw / 2)
                .collect();
            if centers.len() >= 2 {
                let left_c = *centers.first().unwrap();
                let right_c = *centers.last().unwrap();
                let fork_style = if node.status == "running" {
                    Style::default().fg(theme.accent)
                } else {
                    Style::default().fg(theme.border_dim)
                };
                for x in left_c..=right_c {
                    let ch = if x == left_c {
                        "┌"
                    } else if x == right_c {
                        "┐"
                    } else if x == center_x && centers.contains(&x) {
                        if idx > 0 { "┼" } else { "┬" }
                    } else if x == center_x {
                        if idx > 0 { "┴" } else { "─" }
                    } else if centers.contains(&x) {
                        "┬"
                    } else {
                        "─"
                    };
                    put_str(buf, x, fork_y, ch, fork_style);
                }
            }
            let by = (fork_y + 1).min(legend_y.saturating_sub(box_h));
            for (i, br) in branches.iter().enumerate() {
                let bx = start_x + (i as u16) * (bw + gap);
                let brect = Rect::new(bx, by, bw, box_h);
                let is_sel = selected_key
                    .as_ref()
                    .map(|(s, b)| s == &br.step_id && b == &br.branch_id)
                    .unwrap_or(false);
                draw_node_box(buf, brect, br, is_sel, anim_tick, theme);
                hitboxes.push(GraphHitBox {
                    rect: brect,
                    seat_id: br.seat_id.clone(),
                    child_run_id: br.child_run_id.clone(),
                });
                placements.push(BoxPlacement {
                    step_id: br.step_id.clone(),
                    branch_id: br.branch_id.clone(),
                    rect: brect,
                });
            }
            placements.push(BoxPlacement {
                step_id: step_id.clone(),
                branch_id: String::new(),
                rect: Rect::new(start_x, by, row_w, box_h),
            });

            let join_y = by + box_h;
            if idx + 1 < ordered_steps.len() && join_y < legend_y && centers.len() >= 2 {
                let left_c = *centers.first().unwrap();
                let right_c = *centers.last().unwrap();
                let j_style = if node.status == "passed" {
                    Style::default().fg(theme.success)
                } else {
                    Style::default().fg(theme.border_dim)
                };
                for x in left_c..=right_c {
                    let ch = if x == left_c {
                        "└"
                    } else if x == right_c {
                        "┘"
                    } else if x == center_x && centers.contains(&x) {
                        "┼"
                    } else if x == center_x {
                        "┬"
                    } else if centers.contains(&x) {
                        "┴"
                    } else {
                        "─"
                    };
                    put_str(buf, x, join_y, ch, j_style);
                }
                y = join_y + 1 + edge_gap;
            } else {
                y = by + box_h + edge_gap;
            }
        } else {
            let bw = canvas_w.saturating_sub(6).clamp(24, 44);
            let bx = inner.x + canvas_w.saturating_sub(bw) / 2;
            let rect = Rect::new(bx, y, bw, box_h);
            let is_sel = selected_key
                .as_ref()
                .map(|(s, b)| s == step_id && b.is_empty())
                .unwrap_or(false);
            draw_node_box(buf, rect, node, is_sel, anim_tick, theme);
            hitboxes.push(GraphHitBox {
                rect,
                seat_id: node.seat_id.clone(),
                child_run_id: node.child_run_id.clone(),
            });
            placements.push(BoxPlacement {
                step_id: step_id.clone(),
                branch_id: String::new(),
                rect,
            });
            y += box_h + edge_gap;
        }
    }

    // Terminal state badge ($complete / $fail / $escalate)
    let run_status = g["run_status"].as_str().unwrap_or("");
    let term_y = y.saturating_sub(edge_gap);
    if term_y < legend_y {
        let (label, color) = match run_status {
            "completed" => ("(✓ $complete)", theme.success),
            "failed" => ("(✗ $fail)", theme.danger),
            "cancelled" => ("(⊘ cancelled)", theme.border_dim),
            "waiting" => ("(◔ $escalate / waiting)", theme.warning),
            _ => ("(○ $complete)", theme.border_dim),
        };
        let lx = center_x.saturating_sub((label.chars().count() as u16) / 2);
        if edge_gap >= 2 && term_y > inner.y && term_y + 1 < legend_y {
            put_str(buf, center_x, term_y, "▼", Style::default().fg(color));
            put_str(
                buf,
                lx.max(inner.x),
                term_y + 1,
                label,
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            );
        } else {
            put_str(
                buf,
                lx.max(inner.x),
                term_y,
                label,
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            );
        }
    }

    // Cycle guard loop-back arcs on the right gutter (`review --on_reject--> implement ↺1/3`)
    if !cycle_guards.is_empty() && right_gutter >= 10 {
        let rail_x = inner.x + canvas_w + 2;
        for cg in &cycle_guards {
            let src = cg["source_step_id"].as_str().unwrap_or("");
            let tgt = cg["target_step_id"].as_str().unwrap_or("");
            let it = cg["iterations"].as_i64().unwrap_or(0);
            let max = cg["max_iterations"].as_i64().unwrap_or(0);

            let src_box = placements
                .iter()
                .find(|p| p.step_id == src && p.branch_id.is_empty());
            let tgt_box = placements
                .iter()
                .find(|p| p.step_id == tgt && p.branch_id.is_empty());
            if let (Some(sb), Some(tb)) = (src_box, tgt_box) {
                let sy = sb.rect.y + sb.rect.height / 2;
                let ty = tb.rect.y + tb.rect.height / 2;
                let top_y = sy.min(ty);
                let bot_y = sy.max(ty);

                let loop_color = if it >= max && max > 0 {
                    theme.danger
                } else if it > 0 {
                    if anim_tick % 4 < 2 {
                        theme.cycle
                    } else {
                        theme.warning
                    }
                } else {
                    theme.border_dim
                };
                let st = Style::default().fg(loop_color);

                let src_right = sb.rect.x + sb.rect.width;
                for x in src_right..rail_x {
                    put_str(buf, x, sy, "─", st);
                }
                put_str(buf, rail_x, sy, if sy >= ty { "┘" } else { "┐" }, st);

                for ry in (top_y + 1)..bot_y {
                    let ch = if it > 0
                        && anim_tick > 0
                        && ((bot_y - ry) as u64 == (anim_tick % (bot_y - top_y).max(1) as u64))
                    {
                        "▲"
                    } else {
                        "│"
                    };
                    put_str(buf, rail_x, ry, ch, st);
                }

                let tgt_right = tb.rect.x + tb.rect.width;
                put_str(buf, rail_x, ty, if sy >= ty { "┐" } else { "┘" }, st);
                for x in (tgt_right + 1)..rail_x {
                    put_str(buf, x, ty, "─", st);
                }
                if tgt_right < rail_x {
                    put_str(buf, tgt_right, ty, "◄", st.add_modifier(Modifier::BOLD));
                }

                let mid_y = (top_y + bot_y) / 2;
                let pill = format!(" ↺{it}/{max}");
                put_str(
                    buf,
                    (rail_x + 1).min(inner.x + inner.width.saturating_sub(1)),
                    mid_y,
                    &pill,
                    st.add_modifier(Modifier::BOLD),
                );
            }
        }
    }

    hitboxes
}

fn draw_vertical_edge(
    buf: &mut Buffer,
    x: u16,
    start_y: u16,
    len: u16,
    active: bool,
    tick: u64,
    theme: ThemePalette,
) {
    if len == 0 {
        return;
    }
    let style = if active {
        Style::default()
            .fg(theme.accent)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme.border_dim)
    };
    for dy in 0..len {
        let ch = if dy + 1 == len {
            if active && tick > 0 {
                PULSE_ARROWS[(tick as usize) % PULSE_ARROWS.len()]
            } else {
                "▼"
            }
        } else if active && (tick % 2 == 0) {
            "┃"
        } else {
            "│"
        };
        put_str(buf, x, start_y + dy, ch, style);
    }
}

/// Draws a single node box with status-specific border geometry, clickable hint,
/// and **distinct per-tool-call icon + animation** inside the node when active!
fn draw_node_box(
    buf: &mut Buffer,
    rect: Rect,
    node: &GraphNodeInfo,
    selected: bool,
    tick: u64,
    theme: ThemePalette,
) {
    if rect.width < 8 || rect.height < 3 {
        return;
    }

    let is_running = node.status == "running";
    let is_waiting = node.status == "waiting";

    // Per-tool-call icon & color embedded directly inside the graph node!
    let (accent, tool_icon, tool_label) = if is_running {
        match node.tool_kind.as_deref() {
            Some("bash") => (theme.warning, "⚙", "bash"),
            Some("edit") => (theme.cycle, "✎", "edit"),
            Some("search") => (theme.accent, "◎", "search"),
            Some("lattice") => (theme.success, "⚡", "lattice"),
            Some("mcp") => (theme.accent_secondary, "◈", "mcp"),
            Some("reply") => (theme.success, "✦", "reply"),
            Some("reasoning") => (theme.accent_secondary, "∿", "think"),
            _ => (theme.accent, "◈", "run"),
        }
    } else {
        match node.status.as_str() {
            "passed" | "completed" => (theme.success, "✓", "passed"),
            "waiting" => (theme.warning, "◔", "waiting"),
            "rejected" => (theme.cycle, "↺", "rejected"),
            "failed" => (theme.danger, "✗", "failed"),
            "cancelled" => (theme.border_dim, "⊘", "cancelled"),
            _ => (theme.border_dim, "○", "pending"),
        }
    };

    let (tl, tr, bl, br, hz, vt) = if is_running {
        if (tick + node.tool_seq) % 2 == 0 {
            ("╔", "╗", "╚", "╝", "═", "║")
        } else {
            ("┏", "┓", "┗", "┛", "═", "║")
        }
    } else if selected {
        ("┏", "┓", "┗", "┛", "━", "┃")
    } else {
        ("┌", "┐", "└", "┘", "─", "│")
    };

    let border_color = if selected && !is_running {
        theme.text
    } else if is_waiting && tick % 4 >= 2 {
        Color::LightYellow
    } else {
        accent
    };
    let bstyle = Style::default()
        .fg(border_color)
        .add_modifier(if is_running || selected {
            Modifier::BOLD
        } else {
            Modifier::empty()
        });

    let x0 = rect.x;
    let y0 = rect.y;
    let x1 = rect.x + rect.width - 1;
    let y1 = rect.y + rect.height - 1;

    put_str(buf, x0, y0, tl, bstyle);
    put_str(buf, x1, y0, tr, bstyle);
    put_str(buf, x0, y1, bl, bstyle);
    put_str(buf, x1, y1, br, bstyle);
    for x in (x0 + 1)..x1 {
        put_str(buf, x, y0, hz, bstyle);
        put_str(buf, x, y1, hz, bstyle);
    }
    for y in (y0 + 1)..y1 {
        put_str(buf, x0, y, vt, bstyle);
        put_str(buf, x1, y, vt, bstyle);
    }

    let inner_w = rect.width.saturating_sub(2) as usize;

    // Prominent per-tool-call badge stamped right onto the top border when running!
    if is_running && inner_w >= 10 {
        let badge = if node.tool_seq > 0 {
            format!(" {tool_icon} {tool_label} #{seq} ", seq = node.tool_seq)
        } else {
            format!(" {tool_icon} {tool_label} ")
        };
        let blen = badge.chars().count();
        if blen + 2 <= inner_w {
            let bx = x1.saturating_sub(blen as u16 + 1);
            put_str(
                buf,
                bx,
                y0,
                &badge,
                Style::default()
                    .bg(accent)
                    .fg(Color::Black)
                    .add_modifier(Modifier::BOLD),
            );
        }
    }

    // Animated wave on the bottom border of the active running node
    if is_running && inner_w >= 8 {
        let wave = WAVE_FRAMES[((tick as usize) + (node.tool_seq as usize)) % WAVE_FRAMES.len()];
        let tag = format!(" {wave} ");
        let tx = x0 + 1 + ((inner_w.saturating_sub(tag.chars().count())) / 2) as u16;
        put_str(
            buf,
            tx,
            y1,
            &tag,
            Style::default().fg(accent).add_modifier(Modifier::BOLD),
        );
    }

    // Row 1 inside box: spinner + tool icon + step name
    let name = if node.branch_id.is_empty() {
        node.step_id.as_str()
    } else {
        node.branch_id.as_str()
    };
    let lead = if is_running {
        let spin = SPINNER_FRAMES[(tick as usize) % SPINNER_FRAMES.len()];
        format!("{spin} {tool_icon}")
    } else {
        tool_icon.to_string()
    };
    let extra = if node.child_run_id.is_some() {
        " ↳"
    } else if node.attempt_count > 1 {
        " ↺"
    } else {
        ""
    };
    let header_line = truncate_str(&format!(" {lead} {name}{extra}"), inner_w);
    put_str(
        buf,
        x0 + 1,
        y0 + 1,
        &header_line,
        Style::default()
            .fg(if is_running || selected { theme.text } else { accent })
            .add_modifier(Modifier::BOLD),
    );

    // Row 2 inside box (height >= 4): live tool call detail OR role/seat info
    if rect.height >= 4 {
        let sub = if is_running {
            node.tool_detail
                .as_deref()
                .map(|d| format!(" {tool_icon} {d}"))
                .unwrap_or_else(|| format!(" {tool_icon} executing..."))
        } else if let Some(cr) = &node.child_run_id {
            format!(" nested: {cr}")
        } else if let Some(seat) = &node.seat_id {
            let role = seat.rsplit(':').next().unwrap_or(&node.kind);
            format!(" seat: {role}")
        } else {
            format!(" {}", node.kind)
        };
        put_str(
            buf,
            x0 + 1,
            y0 + 2,
            &truncate_str(&sub, inner_w),
            Style::default().fg(if is_running { accent } else { theme.muted }),
        );
    }

    // Row 3 inside box (height >= 5): subtle interactive prompt hint when selected
    if rect.height >= 5 {
        let hint = if node.child_run_id.is_some() {
            " [Click / Enter: Open Nested Graph]"
        } else if node.seat_id.is_some() {
            " [Click / Enter: Open Live Agent]"
        } else {
            ""
        };
        if !hint.is_empty() && (selected || is_running) {
            put_str(
                buf,
                x0 + 1,
                y0 + 3,
                &truncate_str(hint, inner_w),
                Style::default().fg(theme.border_dim),
            );
        }
    }
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if s.chars().count() <= max_chars {
        s.to_string()
    } else if max_chars <= 1 {
        "…".to_string()
    } else {
        let mut out: String = s.chars().take(max_chars - 1).collect();
        out.push('…');
        out
    }
}

fn put_str(buf: &mut Buffer, x: u16, y: u16, text: &str, style: Style) {
    let area = *buf.area();
    if y < area.y || y >= area.y + area.height {
        return;
    }
    let mut cx = x;
    for ch in text.chars() {
        if cx >= area.x + area.width {
            break;
        }
        if cx >= area.x {
            let cell = &mut buf[(cx, y)];
            cell.set_char(ch);
            cell.set_style(style);
        }
        cx = cx.saturating_add(1);
    }
}
