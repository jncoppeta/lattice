//! One browser WebSocket corresponds to one `pty.sock` attach.
//! The daemon keeps the PTY. Closing this task only drops the attach.

use std::path::Path;

use lattice_core::terminal::{ScreenSnapshot, TerminalCell};
use lattice_ipc::{
    PtyFrame, PtyFrameType, decode_screen_diff_binary, decode_screen_snapshot_binary,
};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;
use tokio::sync::mpsc;

pub fn row_text(cells: &[TerminalCell]) -> String {
    let mut line = String::new();
    for cell in cells {
        line.push_str(&cell.text);
    }
    line
}

pub fn snapshot_value(snap: &ScreenSnapshot) -> Value {
    json!({
        "type": "snapshot",
        "cols": snap.cols,
        "rows": snap.rows,
        "cursor_x": snap.cursor_x,
        "cursor_y": snap.cursor_y,
        "lines": snap.grid.iter().map(|row| row_text(row)).collect::<Vec<_>>(),
    })
}

fn diff_value(buf: &[u8]) -> Option<Value> {
    let diff = decode_screen_diff_binary(buf)?;
    Some(json!({
        "type": "diff",
        "cols": diff.cols,
        "rows": diff.rows,
        "cursor_x": diff.cursor_x,
        "cursor_y": diff.cursor_y,
        "rows_changed": diff.dirty_rows.iter().map(|row| json!({
            "row": row.row,
            "text": row_text(&row.cells),
        })).collect::<Vec<_>>(),
    }))
}

pub async fn attach(
    runtime_dir: &Path,
    seat_id: &str,
    cols: u16,
    rows: u16,
    watch: bool,
    mut inbound: mpsc::Receiver<Value>,
    outbound: mpsc::Sender<String>,
) -> Result<(), String> {
    let token = std::fs::read_to_string(runtime_dir.join("control.token"))
        .map_err(|e| format!("read control.token: {e}"))?;
    let token = token.trim().to_string();
    let stream = UnixStream::connect(runtime_dir.join("pty.sock"))
        .await
        .map_err(|e| format!("connect pty.sock: {e}"))?;
    let (mut reader, mut writer) = stream.into_split();
    let hello = PtyFrame {
        frame_type: PtyFrameType::AuthAttach,
        flags: 0,
        stream_id: 0,
        payload: serde_json::to_vec(&json!({
            "control_token": token,
            "seat_id": seat_id,
            "mode": "screen_state",
            "cols": cols,
            "rows": rows,
        }))
        .map_err(|e| e.to_string())?,
    };
    writer
        .write_all(&hello.encode().map_err(|e| e.to_string())?)
        .await
        .map_err(|e| e.to_string())?;

    loop {
        tokio::select! {
            incoming = inbound.recv() => {
                let Some(msg) = incoming else { break };
                if watch {
                    continue;
                }
                let kind = msg.get("type").and_then(|v| v.as_str()).unwrap_or("");
                if kind == "resize" {
                    let cols = msg.get("cols").and_then(|v| v.as_u64()).unwrap_or(80) as u16;
                    let rows = msg.get("rows").and_then(|v| v.as_u64()).unwrap_or(24) as u16;
                    let frame = PtyFrame {
                        frame_type: PtyFrameType::PtyResize,
                        flags: 0,
                        stream_id: 1,
                        payload: vec![
                            (cols >> 8) as u8, cols as u8,
                            (rows >> 8) as u8, rows as u8,
                        ],
                    };
                    writer.write_all(&frame.encode().map_err(|e| e.to_string())?).await.map_err(|e| e.to_string())?;
                } else if kind == "input" || kind == "keys" {
                    let data = msg.get("data").and_then(|v| v.as_str()).unwrap_or("");
                    if data.len() > 64 * 1024 {
                        continue;
                    }
                    let frame = PtyFrame {
                        frame_type: PtyFrameType::PtyInput,
                        flags: 0,
                        stream_id: 1,
                        payload: data.as_bytes().to_vec(),
                    };
                    writer.write_all(&frame.encode().map_err(|e| e.to_string())?).await.map_err(|e| e.to_string())?;
                    writer.flush().await.map_err(|e| e.to_string())?;
                }
            }
            frame = PtyFrame::read_from(&mut reader) => {
                let frame = match frame {
                    Ok(frame) => frame,
                    Err(_) => break,
                };
                let text = match frame.frame_type {
                    PtyFrameType::AuthOk => json!({"type":"attached","seat_id": seat_id}).to_string(),
                    PtyFrameType::ScreenSnapshot => {
                        match decode_screen_snapshot_binary(&frame.payload) {
                            Some(snap) => snapshot_value(&snap).to_string(),
                            None => json!({"type":"error","message":"bad snapshot"}).to_string(),
                        }
                    }
                    PtyFrameType::ScreenDiff => {
                        match diff_value(&frame.payload) {
                            Some(v) => v.to_string(),
                            None => continue,
                        }
                    }
                    PtyFrameType::StreamEof => json!({"type":"eof"}).to_string(),
                    PtyFrameType::Error => {
                        let message = String::from_utf8_lossy(&frame.payload);
                        json!({"type":"error","message": message}).to_string()
                    }
                    PtyFrameType::PtyOutput => {
                        json!({"type":"output","data": String::from_utf8_lossy(&frame.payload)}).to_string()
                    }
                    _ => continue,
                };
                if outbound.send(text).await.is_err() {
                    break;
                }
                if frame.frame_type == PtyFrameType::StreamEof || frame.frame_type == PtyFrameType::Error {
                    break;
                }
            }
        }
    }
    Ok(())
}
