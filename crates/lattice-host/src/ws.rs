//! Pure-Rust RFC 6455 WebSocket handlers (`/ws/presence`, `/ws/raw`, `/ws`) for `lattice-host`.
//!
//! Bridges browser / Hub WebSocket connections directly to the daemon's `pty.sock` (or mTLS
//! `pty_tls_port`) using Lattice's native 16-byte `PtyFrame` binary protocol.

use lattice_ipc::{PtyFrame, PtyFrameType, connect_pty_stream};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

use crate::HostState;
use crate::http_ws::{
    HttpRequest, HttpResponse, WsMessage, read_ws_message, send_ws_upgrade_response,
    write_ws_binary, write_ws_frame, write_ws_text,
};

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

            if send_ws_upgrade_response(&mut stream, &ws_key).await.is_err() {
                return;
            }
            bridge_pty_ws(stream, state, seat_id, cols, rows, policy.panes_input).await;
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
    let attach = PtyFrame {
        frame_type: PtyFrameType::AuthAttach,
        flags: 0,
        stream_id: 1,
        payload: json!({
            "control_token": token,
            "seat_id": seat_id,
            "mode": "raw_pty",
            "cols": cols,
            "rows": rows,
        })
        .to_string()
        .into_bytes(),
    };
    if let Ok(enc) = attach.encode()
        && (pty_w.write_all(&enc).await.is_err() || pty_w.flush().await.is_err())
    {
        return;
    }

    let pty_to_ws = tokio::spawn(async move {
        while let Ok(frame) = PtyFrame::read_from(&mut pty_r).await {
            match frame.frame_type {
                PtyFrameType::AuthOk => {
                    let _ = write_ws_text(
                        &mut ws_w,
                        &json!({ "type": "attached", "seat_id": seat_id, "mode": "raw_pty" })
                            .to_string(),
                    )
                    .await;
                    let _ = write_ws_text(
                        &mut ws_w,
                        &json!({
                            "type": "init",
                            "cols": cols,
                            "rows": rows,
                            "owner": true,
                            "viewers": 1,
                            "data": "",
                        })
                        .to_string(),
                    )
                    .await;
                }
                PtyFrameType::PtyOutput => {
                    if write_ws_binary(&mut ws_w, &frame.payload).await.is_err() {
                        break;
                    }
                }
                PtyFrameType::StreamEof => {
                    let _ = write_ws_text(&mut ws_w, &json!({ "type": "eof" }).to_string()).await;
                    break;
                }
                PtyFrameType::Error => {
                    let msg = String::from_utf8_lossy(&frame.payload).to_string();
                    let _ = write_ws_text(
                        &mut ws_w,
                        &json!({ "type": "error", "message": msg }).to_string(),
                    )
                    .await;
                    break;
                }
                _ => {}
            }
        }
    });

    while let Ok(Some(msg)) = read_ws_message(&mut ws_r).await {
        match msg {
            WsMessage::Binary(data) if allow_write => {
                let frame = PtyFrame {
                    frame_type: PtyFrameType::PtyInput,
                    flags: 0,
                    stream_id: 1,
                    payload: data,
                };
                if let Ok(enc) = frame.encode()
                    && pty_w.write_all(&enc).await.is_err()
                {
                    break;
                }
            }
            WsMessage::Text(txt) => {
                if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                    let kind = v["type"].as_str().unwrap_or("");
                    if kind == "resize" && allow_write {
                        let c = v["cols"].as_u64().unwrap_or(cols as u64).clamp(10, 512) as u16;
                        let r = v["rows"].as_u64().unwrap_or(rows as u64).clamp(4, 256) as u16;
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
                    } else if kind == "input"
                        && allow_write
                        && let Some(data) = v["data"].as_str()
                    {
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
                } else if allow_write {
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
}
