//! Pure-Rust RFC 6455 WebSocket handlers (`/ws/presence`, `/ws/raw`, `/ws`) for `lattice-host`.
//!
//! Bridges browser / Hub / Rust TUI WebSocket connections directly to the daemon's `pty.sock`
//! (or mTLS `pty_tls_port`) using Lattice's native 16-byte `PtyFrame` binary protocol.
//! Supports:
//! - Full-color `ScreenSnapshot` -> ANSI decode on initial attach AND `resync` (zero ghost cells)
//! - App-level `{"type":"ping"}` -> `{"type":"pong"}` + RFC-6455 Ping/Pong keepalive
//! - `resize`, `focus`, `observe`, `resync`, `input`/`keys`, `paste`, `scroll`, and `geometry` sync

use std::fmt::Write as _;

use lattice_core::terminal::{ScreenSnapshot, TerminalColor};
use lattice_ipc::{PtyFrame, PtyFrameType, connect_pty_stream, decode_screen_snapshot_binary};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

use crate::HostState;
use crate::http_ws::{
    HttpRequest, HttpResponse, WsMessage, read_ws_message, send_ws_upgrade_response,
    write_ws_binary, write_ws_frame, write_ws_text,
};

enum WsOut {
    Text(String),
    Binary(Vec<u8>),
    Pong(Vec<u8>),
}

/// Convert a binary/JSON `ScreenSnapshot` into a self-contained full-color ANSI replay sequence
/// wrapped in DEC 2026 Synchronized Output (`\x1b[?2026h`..`\x1b[?2026l`) with clear + exact cursor.
pub(crate) fn screen_snapshot_to_ansi(snap: &ScreenSnapshot) -> String {
    let mut out = String::with_capacity((snap.rows as usize) * (snap.cols as usize).min(256) * 2 + 64);
    out.push_str("\x1b[?2026h\x1b[0m\x1b[2J\x1b[H");

    let mut cur_fg = TerminalColor::Default;
    let mut cur_bg = TerminalColor::Default;
    let mut cur_bold = false;
    let mut cur_italic = false;
    let mut cur_underline = false;
    let mut cur_inverse = false;

    for (ri, row) in snap.grid.iter().enumerate() {
        if ri > 0 {
            out.push_str("\x1b[0m\r\n");
            cur_fg = TerminalColor::Default;
            cur_bg = TerminalColor::Default;
            cur_bold = false;
            cur_italic = false;
            cur_underline = false;
            cur_inverse = false;
        }
        // Trim trailing default-background spaces to keep init payloads compact & fast
        let mut end = row.len();
        while end > 0 {
            let c = &row[end - 1];
            if (c.text.is_empty() || c.text == " ")
                && matches!(c.bg, TerminalColor::Default)
                && !c.inverse
                && !c.underline
            {
                end -= 1;
            } else {
                break;
            }
        }
        for cell in &row[..end] {
            if cell.fg != cur_fg
                || cell.bg != cur_bg
                || cell.bold != cur_bold
                || cell.italic != cur_italic
                || cell.underline != cur_underline
                || cell.inverse != cur_inverse
            {
                out.push_str("\x1b[0");
                if cell.bold {
                    out.push_str(";1");
                }
                if cell.italic {
                    out.push_str(";3");
                }
                if cell.underline {
                    out.push_str(";4");
                }
                if cell.inverse {
                    out.push_str(";7");
                }
                match cell.fg {
                    TerminalColor::Default => {}
                    TerminalColor::Indexed(i) => {
                        let _ = write!(out, ";38;5;{i}");
                    }
                    TerminalColor::Rgb(r, g, b) => {
                        let _ = write!(out, ";38;2;{r};{g};{b}");
                    }
                }
                match cell.bg {
                    TerminalColor::Default => {}
                    TerminalColor::Indexed(i) => {
                        let _ = write!(out, ";48;5;{i}");
                    }
                    TerminalColor::Rgb(r, g, b) => {
                        let _ = write!(out, ";48;2;{r};{g};{b}");
                    }
                }
                out.push('m');
                cur_fg = cell.fg;
                cur_bg = cell.bg;
                cur_bold = cell.bold;
                cur_italic = cell.italic;
                cur_underline = cell.underline;
                cur_inverse = cell.inverse;
            }
            if cell.text.is_empty() {
                out.push(' ');
            } else {
                out.push_str(&cell.text);
            }
        }
    }

    let _ = write!(
        out,
        "\x1b[0m\x1b[{};{}H\x1b[?2026l",
        snap.cursor_y.saturating_add(1),
        snap.cursor_x.saturating_add(1)
    );
    out
}

/// Fetch a fresh full-color `ScreenSnapshot` from local `pty.sock` for `resync` in <1ms.
async fn fetch_fresh_snapshot(
    runtime_dir: &std::path::Path,
    token: &str,
    seat_id: &str,
) -> Option<ScreenSnapshot> {
    let mut stream = tokio::time::timeout(
        std::time::Duration::from_millis(800),
        connect_pty_stream(runtime_dir),
    )
    .await
    .ok()?
    .ok()?;
    let attach = PtyFrame {
        frame_type: PtyFrameType::AuthAttach,
        flags: 0,
        stream_id: 1,
        payload: json!({
            "control_token": token,
            "seat_id": seat_id,
            "mode": "screen_state",
        })
        .to_string()
        .into_bytes(),
    };
    let enc = attach.encode().ok()?;
    stream.write_all(&enc).await.ok()?;
    stream.flush().await.ok()?;

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(800);
    while tokio::time::Instant::now() < deadline {
        let frame = tokio::time::timeout(
            std::time::Duration::from_millis(400),
            PtyFrame::read_from(&mut stream),
        )
        .await
        .ok()?
        .ok()?;
        match frame.frame_type {
            PtyFrameType::ScreenSnapshot => {
                return if (frame.flags & 1) != 0 {
                    decode_screen_snapshot_binary(&frame.payload)
                } else {
                    serde_json::from_slice::<ScreenSnapshot>(&frame.payload).ok()
                };
            }
            PtyFrameType::Error | PtyFrameType::StreamEof => return None,
            _ => {}
        }
    }
    None
}

pub async fn handle_ws_upgrade<S>(mut stream: S, state: HostState, req: HttpRequest)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let Some(ws_key) = req.header("sec-websocket-key").map(String::from) else {
        let _ = HttpResponse::json(400, &json!({ "error": "missing Sec-WebSocket-Key" }))
            .write_to(&mut stream)
            .await;
        return;
    };

    match req.path.as_str() {
        "/ws/presence" => {
            if send_ws_upgrade_response(&mut stream, &ws_key).await.is_err() {
                return;
            }
            let _ = write_ws_text(
                &mut stream,
                &json!({
                    "type": "presence.ready",
                    "host": "lattice-rust-host",
                    "version": env!("CARGO_PKG_VERSION"),
                })
                .to_string(),
            )
            .await;
            while let Ok(Some(msg)) = read_ws_message(&mut stream).await {
                match msg {
                    WsMessage::Text(txt) => {
                        if txt.trim() == "ping" || txt.contains("\"ping\"") {
                            let _ = write_ws_text(&mut stream, &json!({ "type": "pong" }).to_string()).await;
                        }
                    }
                    WsMessage::Ping(p) => {
                        let _ = write_ws_frame(&mut stream, 0x0A, &p).await;
                    }
                    WsMessage::Close => break,
                    _ => {}
                }
            }
        }
        "/ws/raw" | "/ws" => {
            let policy = state.load_mesh_policy().await;
            if !policy.panes_view {
                let _ = HttpResponse::json(
                    403,
                    &json!({
                        "error": "Mesh RBAC policy 'panes_view' is disabled on this machine",
                        "policy_key": "panes_view",
                    }),
                )
                .write_to(&mut stream)
                .await;
                return;
            }
            let seat_id = req
                .query_param("seat_id")
                .or_else(|| req.query_param("seat"))
                .unwrap_or_default()
                .trim()
                .to_string();
            if seat_id.is_empty() {
                let _ = HttpResponse::json(400, &json!({ "error": "missing seat_id query parameter" }))
                    .write_to(&mut stream)
                    .await;
                return;
            }
            let cols = req
                .query_param("cols")
                .and_then(|v| v.parse::<u16>().ok())
                .unwrap_or(100)
                .clamp(10, 512);
            let rows = req
                .query_param("rows")
                .and_then(|v| v.parse::<u16>().ok())
                .unwrap_or(30)
                .clamp(4, 256);
            let observe = req
                .query_param("observe")
                .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

            if send_ws_upgrade_response(&mut stream, &ws_key).await.is_err() {
                return;
            }
            bridge_pty_ws(stream, state, seat_id, cols, rows, observe, policy.panes_input).await;
        }
        _ => {
            let _ = HttpResponse::json(404, &json!({ "error": "unknown WebSocket route" }))
                .write_to(&mut stream)
                .await;
        }
    }
}

async fn bridge_pty_ws<S>(
    stream: S,
    state: HostState,
    seat_id: String,
    cols: u16,
    rows: u16,
    initial_observe: bool,
    allow_write: bool,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut ws_r, mut ws_w) = tokio::io::split(stream);
    let token = match state.read_control_token() {
        Ok(t) => t,
        Err(e) => {
            let _ = write_ws_text(&mut ws_w, &json!({ "type": "error", "message": e }).to_string()).await;
            return;
        }
    };
    let pty_stream = match connect_pty_stream(&state.runtime_dir).await {
        Ok(s) => s,
        Err(e) => {
            let _ = write_ws_text(
                &mut ws_w,
                &json!({ "type": "error", "message": format!("pty connect failed: {e}") }).to_string(),
            )
            .await;
            return;
        }
    };
    let (mut pty_r, mut pty_w) = pty_stream.into_split();

    // Omit cols/rows when observe=1 so background viewers never resize an active PTY.
    let mut attach_payload = json!({
        "control_token": token,
        "seat_id": seat_id,
        "mode": "raw_pty",
    });
    if !initial_observe && allow_write {
        attach_payload["cols"] = json!(cols);
        attach_payload["rows"] = json!(rows);
    }
    let attach = PtyFrame {
        frame_type: PtyFrameType::AuthAttach,
        flags: 0,
        stream_id: 1,
        payload: attach_payload.to_string().into_bytes(),
    };
    if let Ok(enc) = attach.encode()
        && (pty_w.write_all(&enc).await.is_err() || pty_w.flush().await.is_err())
    {
        return;
    }

    let (ws_tx, mut ws_rx) = mpsc::unbounded_channel::<WsOut>();
    let ws_writer_task = tokio::spawn(async move {
        while let Some(item) = ws_rx.recv().await {
            let res = match item {
                WsOut::Text(t) => write_ws_text(&mut ws_w, &t).await,
                WsOut::Binary(b) => write_ws_binary(&mut ws_w, &b).await,
                WsOut::Pong(p) => write_ws_frame(&mut ws_w, 0x0A, &p).await,
            };
            if res.is_err() {
                break;
            }
        }
    });

    let pty_ws_tx = ws_tx.clone();
    let seat_c = seat_id.clone();
    let pty_to_ws = tokio::spawn(async move {
        let mut sent_init = false;
        let mut last_dims = (cols, rows);
        let mut auth_alt_screen = false;
        let mut auth_mouse_mode = false;
        while let Ok(frame) = PtyFrame::read_from(&mut pty_r).await {
            match frame.frame_type {
                PtyFrameType::AuthOk => {
                    if let Ok(v) = serde_json::from_slice::<Value>(&frame.payload) {
                        auth_alt_screen = v["alt_screen"].as_bool().unwrap_or(false);
                        auth_mouse_mode = v["mouse_mode"].as_bool().unwrap_or(false);
                    }
                    let _ = pty_ws_tx.send(WsOut::Text(
                        json!({
                            "type": "attached",
                            "seat_id": seat_c,
                            "mode": "raw_pty",
                            "alt_screen": auth_alt_screen,
                            "mouse_mode": auth_mouse_mode,
                        })
                        .to_string(),
                    ));
                }
                PtyFrameType::ScreenSnapshot => {
                    let decoded = if (frame.flags & 1) != 0 {
                        decode_screen_snapshot_binary(&frame.payload)
                    } else {
                        serde_json::from_slice::<ScreenSnapshot>(&frame.payload).ok()
                    };
                    if let Some(snap) = decoded {
                        let ansi = screen_snapshot_to_ansi(&snap);
                        last_dims = (snap.cols, snap.rows);
                        sent_init = true;
                        if pty_ws_tx
                            .send(WsOut::Text(
                                json!({
                                    "type": "init",
                                    "cols": snap.cols,
                                    "rows": snap.rows,
                                    "owner": !initial_observe,
                                    "viewers": 1,
                                    "alt_screen": auth_alt_screen,
                                    "mouse_mode": auth_mouse_mode,
                                    "data": ansi,
                                })
                                .to_string(),
                            ))
                            .is_err()
                        {
                            break;
                        }
                    }
                }
                PtyFrameType::PtyOutput => {
                    if !sent_init {
                        sent_init = true;
                        let _ = pty_ws_tx.send(WsOut::Text(
                            json!({
                                "type": "init",
                                "cols": last_dims.0,
                                "rows": last_dims.1,
                                "owner": !initial_observe,
                                "viewers": 1,
                                "alt_screen": auth_alt_screen,
                                "mouse_mode": auth_mouse_mode,
                                "data": "",
                            })
                            .to_string(),
                        ));
                    }
                    if pty_ws_tx.send(WsOut::Binary(frame.payload)).is_err() {
                        break;
                    }
                }
                PtyFrameType::PtyResize if frame.payload.len() == 4 => {
                    let c = u16::from_be_bytes([frame.payload[0], frame.payload[1]]);
                    let r = u16::from_be_bytes([frame.payload[2], frame.payload[3]]);
                    last_dims = (c, r);
                    let _ = pty_ws_tx.send(WsOut::Text(
                        json!({
                            "type": "geometry",
                            "cols": c,
                            "rows": r,
                        })
                        .to_string(),
                    ));
                }
                PtyFrameType::StreamEof => {
                    let _ = pty_ws_tx.send(WsOut::Text(json!({ "type": "eof" }).to_string()));
                    break;
                }
                PtyFrameType::Error => {
                    let msg = String::from_utf8_lossy(&frame.payload).to_string();
                    let _ = pty_ws_tx.send(WsOut::Text(
                        json!({ "type": "error", "message": msg }).to_string(),
                    ));
                    break;
                }
                _ => {}
            }
        }
    });

    let mut observe = initial_observe;
    let mut cur_dims = (cols, rows);
    while let Ok(Some(msg)) = read_ws_message(&mut ws_r).await {
        match msg {
            WsMessage::Ping(p) => {
                let _ = ws_tx.send(WsOut::Pong(p));
            }
            WsMessage::Binary(data) if allow_write => {
                observe = false;
                let frame = PtyFrame {
                    frame_type: PtyFrameType::PtyInput,
                    flags: 0,
                    stream_id: 1,
                    payload: data,
                };
                if let Ok(enc) = frame.encode() {
                    if pty_w.write_all(&enc).await.is_err() {
                        break;
                    }
                    let _ = pty_w.flush().await;
                }
            }
            WsMessage::Text(txt) => {
                if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                    let kind = v["type"].as_str().unwrap_or("");
                    match kind {
                        "ping" => {
                            let _ = ws_tx.send(WsOut::Text(json!({ "type": "pong" }).to_string()));
                        }
                        "observe" => {
                            observe = v["observe"].as_bool().unwrap_or(true);
                        }
                        "focus" => {
                            observe = false;
                            if allow_write
                                && let (Some(c), Some(r)) = (v["cols"].as_u64(), v["rows"].as_u64())
                            {
                                let c = c.clamp(10, 512) as u16;
                                let r = r.clamp(4, 256) as u16;
                                if (c, r) != cur_dims {
                                    cur_dims = (c, r);
                                    let mut pl = Vec::with_capacity(4);
                                    pl.extend_from_slice(&c.to_be_bytes());
                                    pl.extend_from_slice(&r.to_be_bytes());
                                    let frame = PtyFrame {
                                        frame_type: PtyFrameType::PtyResize,
                                        flags: 0,
                                        stream_id: 1,
                                        payload: pl,
                                    };
                                    if let Ok(enc) = frame.encode() {
                                        let _ = pty_w.write_all(&enc).await;
                                        let _ = pty_w.flush().await;
                                    }
                                }
                                let _ = ws_tx.send(WsOut::Text(
                                    json!({
                                        "type": "geometry",
                                        "cols": cur_dims.0,
                                        "rows": cur_dims.1,
                                        "owner": true,
                                    })
                                    .to_string(),
                                ));
                            }
                        }
                        "resync" => {
                            if allow_write
                                && !observe
                                && let (Some(c), Some(r)) = (v["cols"].as_u64(), v["rows"].as_u64())
                            {
                                let c = c.clamp(10, 512) as u16;
                                let r = r.clamp(4, 256) as u16;
                                if (c, r) != cur_dims {
                                    cur_dims = (c, r);
                                    let mut pl = Vec::with_capacity(4);
                                    pl.extend_from_slice(&c.to_be_bytes());
                                    pl.extend_from_slice(&r.to_be_bytes());
                                    let frame = PtyFrame {
                                        frame_type: PtyFrameType::PtyResize,
                                        flags: 0,
                                        stream_id: 1,
                                        payload: pl,
                                    };
                                    if let Ok(enc) = frame.encode() {
                                        let _ = pty_w.write_all(&enc).await;
                                        let _ = pty_w.flush().await;
                                    }
                                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                                }
                            }
                            if let Some(snap) =
                                fetch_fresh_snapshot(&state.runtime_dir, &token, &seat_id).await
                            {
                                cur_dims = (snap.cols, snap.rows);
                                let ansi = screen_snapshot_to_ansi(&snap);
                                let _ = ws_tx.send(WsOut::Text(
                                    json!({
                                        "type": "init",
                                        "cols": snap.cols,
                                        "rows": snap.rows,
                                        "owner": !observe,
                                        "viewers": 1,
                                        "data": ansi,
                                    })
                                    .to_string(),
                                ));
                            } else {
                                let _ = ws_tx.send(WsOut::Text(
                                    json!({
                                        "type": "geometry",
                                        "cols": cur_dims.0,
                                        "rows": cur_dims.1,
                                        "owner": !observe,
                                    })
                                    .to_string(),
                                ));
                            }
                        }
                        "resize" if allow_write => {
                            if observe && v["claim"].as_bool() != Some(true) {
                                continue;
                            }
                            observe = false;
                            let c = v["cols"].as_u64().unwrap_or(cur_dims.0 as u64).clamp(10, 512) as u16;
                            let r = v["rows"].as_u64().unwrap_or(cur_dims.1 as u64).clamp(4, 256) as u16;
                            cur_dims = (c, r);
                            let mut pl = Vec::with_capacity(4);
                            pl.extend_from_slice(&c.to_be_bytes());
                            pl.extend_from_slice(&r.to_be_bytes());
                            let frame = PtyFrame {
                                frame_type: PtyFrameType::PtyResize,
                                flags: 0,
                                stream_id: 1,
                                payload: pl,
                            };
                            if let Ok(enc) = frame.encode() {
                                let _ = pty_w.write_all(&enc).await;
                                let _ = pty_w.flush().await;
                            }
                            let _ = ws_tx.send(WsOut::Text(
                                json!({
                                    "type": "geometry",
                                    "cols": c,
                                    "rows": r,
                                    "owner": true,
                                })
                                .to_string(),
                            ));
                        }
                        "input" | "keys" if allow_write => {
                            observe = false;
                            if let Some(data) = v["data"].as_str() {
                                let frame = PtyFrame {
                                    frame_type: PtyFrameType::PtyInput,
                                    flags: 0,
                                    stream_id: 1,
                                    payload: data.as_bytes().to_vec(),
                                };
                                if let Ok(enc) = frame.encode() {
                                    let _ = pty_w.write_all(&enc).await;
                                    let _ = pty_w.flush().await;
                                }
                            }
                        }
                        "paste" if allow_write => {
                            observe = false;
                            if let Some(data) = v["data"].as_str() {
                                let frame = PtyFrame {
                                    frame_type: PtyFrameType::PtyPaste,
                                    flags: 0,
                                    stream_id: 1,
                                    payload: data.as_bytes().to_vec(),
                                };
                                if let Ok(enc) = frame.encode() {
                                    let _ = pty_w.write_all(&enc).await;
                                    let _ = pty_w.flush().await;
                                }
                            }
                        }
                        "scroll" if allow_write => {
                            let delta = v["delta"].as_i64().unwrap_or(0).clamp(-100, 100) as i32;
                            let col = v["col"].as_u64().unwrap_or(0).clamp(0, 512) as u16;
                            let row = v["row"].as_u64().unwrap_or(0).clamp(0, 256) as u16;
                            let mut pl = Vec::with_capacity(8);
                            pl.extend_from_slice(&delta.to_be_bytes());
                            pl.extend_from_slice(&col.to_be_bytes());
                            pl.extend_from_slice(&row.to_be_bytes());
                            let frame = PtyFrame {
                                frame_type: PtyFrameType::PtyScroll,
                                flags: 0,
                                stream_id: 1,
                                payload: pl,
                            };
                            if let Ok(enc) = frame.encode() {
                                let _ = pty_w.write_all(&enc).await;
                                let _ = pty_w.flush().await;
                            }
                        }
                        _ => {}
                    }
                } else if allow_write {
                    observe = false;
                    let frame = PtyFrame {
                        frame_type: PtyFrameType::PtyInput,
                        flags: 0,
                        stream_id: 1,
                        payload: txt.into_bytes(),
                    };
                    if let Ok(enc) = frame.encode() {
                        let _ = pty_w.write_all(&enc).await;
                        let _ = pty_w.flush().await;
                    }
                }
            }
            WsMessage::Close => break,
            _ => {}
        }
    }

    pty_to_ws.abort();
    ws_writer_task.abort();
}
