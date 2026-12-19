use std::env;
use std::path::{Path, PathBuf};
use std::time::Duration;

use lattice_core::terminal::{DirtyRow, ScreenSnapshot, TerminalCell, TerminalColor};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

pub const MAX_JSONRPC_LINE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_PTY_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;
pub const PTY_FRAME_MAGIC: u16 = 0x4C54; // "LT"
pub const PTY_FRAME_VERSION: u8 = 1;
pub const PTY_HEADER_LEN: usize = 16;

// Lattice JSON-RPC 2.0 application error codes (reference/socket-api.md §6)
pub const ERR_PARSE: i32 = -32700;
pub const ERR_METHOD_NOT_FOUND: i32 = -32601;
pub const ERR_INVALID_PARAMS: i32 = -32602;
pub const ERR_UNAUTHENTICATED: i32 = -32001;
pub const ERR_FORBIDDEN_SCOPE: i32 = -32002;
pub const ERR_SEAT_TOKEN_REVOKED: i32 = -32003;
pub const ERR_BUNDLE_VALIDATION_FAILED: i32 = -32010;
pub const ERR_VERSION_IMMUTABLE: i32 = -32011;
pub const ERR_CYCLE_LIMIT_EXCEEDED: i32 = -32012;
pub const ERR_NOT_FOUND: i32 = -32020;
pub const ERR_CONFLICT: i32 = -32021;
pub const ERR_PAYLOAD_TOO_LARGE: i32 = -32030;

#[derive(Debug, Error)]
pub enum IpcError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("payload exceeds maximum frame size ({0} bytes)")]
    PayloadTooLarge(usize),
    #[error("invalid binary frame magic: 0x{0:04x}")]
    InvalidMagic(u16),
    #[error("unsupported binary frame version: {0}")]
    UnsupportedVersion(u8),
    #[error("unknown binary frame type: 0x{0:02x}")]
    UnknownFrameType(u8),
    #[error("connection closed")]
    Closed,
    #[error("rpc timed out after {0}ms")]
    Timeout(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PtyFrameType {
    AuthAttach = 0x01,
    AuthOk = 0x02,
    PtyOutput = 0x03,
    PtyInput = 0x04,
    PtyResize = 0x05,
    ScreenSnapshot = 0x06,
    ScreenDiff = 0x07,
    StreamEof = 0x08,
    Error = 0x09,
    PtyScroll = 0x0A,
    /// Child-pane OSC 52 clipboard write forwarded up to attached TUI clients (UTF-8 payload).
    ClipboardWrite = 0x0B,
    /// Smart clipboard paste: daemon checks live DECSET 2004 bracketed-paste mode and sanitizes payload.
    PtyPaste = 0x0C,
}

impl TryFrom<u8> for PtyFrameType {
    type Error = IpcError;
    fn try_from(v: u8) -> Result<Self, IpcError> {
        match v {
            0x01 => Ok(Self::AuthAttach),
            0x02 => Ok(Self::AuthOk),
            0x03 => Ok(Self::PtyOutput),
            0x04 => Ok(Self::PtyInput),
            0x05 => Ok(Self::PtyResize),
            0x06 => Ok(Self::ScreenSnapshot),
            0x07 => Ok(Self::ScreenDiff),
            0x08 => Ok(Self::StreamEof),
            0x09 => Ok(Self::Error),
            0x0A => Ok(Self::PtyScroll),
            0x0B => Ok(Self::ClipboardWrite),
            0x0C => Ok(Self::PtyPaste),
            other => Err(IpcError::UnknownFrameType(other)),
        }
    }
}

/// 16-byte big-endian binary frame for `pty.sock` (`reference/socket-api.md` §3.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtyFrame {
    pub frame_type: PtyFrameType,
    pub flags: u16,
    pub stream_id: u32,
    pub payload: Vec<u8>,
}

impl PtyFrame {
    pub fn encode(&self) -> Result<Vec<u8>, IpcError> {
        if self.payload.len() > MAX_PTY_PAYLOAD_BYTES {
            return Err(IpcError::PayloadTooLarge(self.payload.len()));
        }
        let mut out = Vec::with_capacity(PTY_HEADER_LEN + self.payload.len());
        out.extend_from_slice(&PTY_FRAME_MAGIC.to_be_bytes());
        out.push(PTY_FRAME_VERSION);
        out.push(self.frame_type as u8);
        out.extend_from_slice(&self.flags.to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes()); // reserved
        out.extend_from_slice(&self.stream_id.to_be_bytes());
        out.extend_from_slice(&(self.payload.len() as u32).to_be_bytes());
        out.extend_from_slice(&self.payload);
        Ok(out)
    }

    pub async fn read_from<R: AsyncReadExt + Unpin>(reader: &mut R) -> Result<Self, IpcError> {
        let mut hdr = [0u8; PTY_HEADER_LEN];
        match reader.read_exact(&mut hdr).await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Err(IpcError::Closed),
            Err(e) => return Err(IpcError::Io(e)),
        }
        let magic = u16::from_be_bytes([hdr[0], hdr[1]]);
        if magic != PTY_FRAME_MAGIC {
            return Err(IpcError::InvalidMagic(magic));
        }
        let version = hdr[2];
        if version != PTY_FRAME_VERSION {
            return Err(IpcError::UnsupportedVersion(version));
        }
        let frame_type = PtyFrameType::try_from(hdr[3])?;
        let flags = u16::from_be_bytes([hdr[4], hdr[5]]);
        let stream_id = u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
        let len = u32::from_be_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]) as usize;
        if len > MAX_PTY_PAYLOAD_BYTES {
            return Err(IpcError::PayloadTooLarge(len));
        }
        let mut payload = vec![0u8; len];
        reader.read_exact(&mut payload).await?;
        Ok(Self {
            frame_type,
            flags,
            stream_id,
            payload,
        })
    }
}

// ============================================================================
// Compact binary codecs for ScreenSnapshot & ScreenDiff (zero JSON overhead!)
// ============================================================================
fn write_color(out: &mut Vec<u8>, c: TerminalColor) {
    match c {
        TerminalColor::Default => out.push(0),
        TerminalColor::Indexed(i) => {
            out.push(1);
            out.push(i);
        }
        TerminalColor::Rgb(r, g, b) => {
            out.push(2);
            out.push(r);
            out.push(g);
            out.push(b);
        }
    }
}

fn read_color(buf: &[u8], pos: &mut usize) -> Option<TerminalColor> {
    let tag = *buf.get(*pos)?;
    *pos += 1;
    match tag {
        0 => Some(TerminalColor::Default),
        1 => {
            let i = *buf.get(*pos)?;
            *pos += 1;
            Some(TerminalColor::Indexed(i))
        }
        2 => {
            let r = *buf.get(*pos)?;
            let g = *buf.get(*pos + 1)?;
            let b = *buf.get(*pos + 2)?;
            *pos += 3;
            Some(TerminalColor::Rgb(r, g, b))
        }
        _ => None,
    }
}

pub fn encode_row_binary(cells: &[TerminalCell], out: &mut Vec<u8>) {
    out.extend_from_slice(&(cells.len() as u16).to_be_bytes());
    for cell in cells {
        let mut flags = 0u8;
        if cell.bold {
            flags |= 1 << 0;
        }
        if cell.italic {
            flags |= 1 << 1;
        }
        if cell.underline {
            flags |= 1 << 2;
        }
        if cell.inverse {
            flags |= 1 << 3;
        }
        // Fast path: plain default-colored single ASCII char (very common -> 2 bytes!)
        let bytes = cell.text.as_bytes();
        if flags == 0
            && cell.fg == TerminalColor::Default
            && cell.bg == TerminalColor::Default
            && bytes.len() == 1
            && bytes[0] < 0x80
        {
            out.push(0x80 | bytes[0]);
            continue;
        }
        out.push(flags);
        write_color(out, cell.fg);
        write_color(out, cell.bg);
        let len = bytes.len().min(255);
        out.push(len as u8);
        out.extend_from_slice(&bytes[..len]);
    }
}

fn decode_row_binary(buf: &[u8], pos: &mut usize) -> Option<Vec<TerminalCell>> {
    if *pos + 2 > buf.len() {
        return None;
    }
    let count = u16::from_be_bytes([buf[*pos], buf[*pos + 1]]) as usize;
    *pos += 2;
    let mut row = Vec::with_capacity(count);
    for _ in 0..count {
        let head = *buf.get(*pos)?;
        *pos += 1;
        if (head & 0x80) != 0 {
            let ch = (head & 0x7F) as char;
            let mut s = String::with_capacity(1);
            s.push(ch);
            row.push(TerminalCell {
                text: s,
                fg: TerminalColor::Default,
                bg: TerminalColor::Default,
                bold: false,
                italic: false,
                underline: false,
                inverse: false,
            });
            continue;
        }
        let fg = read_color(buf, pos)?;
        let bg = read_color(buf, pos)?;
        let len = *buf.get(*pos)? as usize;
        *pos += 1;
        if *pos + len > buf.len() {
            return None;
        }
        let text = String::from_utf8_lossy(&buf[*pos..*pos + len]).into_owned();
        *pos += len;
        row.push(TerminalCell {
            text,
            fg,
            bg,
            bold: (head & 1) != 0,
            italic: (head & 2) != 0,
            underline: (head & 4) != 0,
            inverse: (head & 8) != 0,
        });
    }
    Some(row)
}

pub fn encode_screen_snapshot_binary(snap: &ScreenSnapshot) -> Vec<u8> {
    let mut out = Vec::with_capacity((snap.cols as usize * snap.rows as usize) + 64);
    out.extend_from_slice(&snap.cols.to_be_bytes());
    out.extend_from_slice(&snap.rows.to_be_bytes());
    out.extend_from_slice(&snap.cursor_x.to_be_bytes());
    out.extend_from_slice(&snap.cursor_y.to_be_bytes());
    out.extend_from_slice(&(snap.grid.len() as u16).to_be_bytes());
    for row in &snap.grid {
        encode_row_binary(row, &mut out);
    }
    out
}

pub fn decode_screen_snapshot_binary(buf: &[u8]) -> Option<ScreenSnapshot> {
    if buf.len() < 10 {
        return None;
    }
    let cols = u16::from_be_bytes([buf[0], buf[1]]);
    let rows = u16::from_be_bytes([buf[2], buf[3]]);
    let cursor_x = u16::from_be_bytes([buf[4], buf[5]]);
    let cursor_y = u16::from_be_bytes([buf[6], buf[7]]);
    let num_rows = u16::from_be_bytes([buf[8], buf[9]]) as usize;
    let mut pos = 10;
    let mut grid = Vec::with_capacity(num_rows);
    for _ in 0..num_rows {
        grid.push(decode_row_binary(buf, &mut pos)?);
    }
    Some(ScreenSnapshot {
        cols,
        rows,
        cursor_x,
        cursor_y,
        grid,
    })
}

pub struct ScreenDiffPacket {
    pub cols: u16,
    pub rows: u16,
    pub cursor_x: u16,
    pub cursor_y: u16,
    pub dirty_rows: Vec<DirtyRow>,
}

pub fn encode_screen_diff_binary(
    cols: u16,
    rows: u16,
    cursor_x: u16,
    cursor_y: u16,
    dirty_rows: &[(u16, Vec<u8>)],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(10 + dirty_rows.iter().map(|(_, b)| b.len() + 2).sum::<usize>());
    out.extend_from_slice(&cols.to_be_bytes());
    out.extend_from_slice(&rows.to_be_bytes());
    out.extend_from_slice(&cursor_x.to_be_bytes());
    out.extend_from_slice(&cursor_y.to_be_bytes());
    out.extend_from_slice(&(dirty_rows.len() as u16).to_be_bytes());
    for (row_idx, encoded_row) in dirty_rows {
        out.extend_from_slice(&row_idx.to_be_bytes());
        out.extend_from_slice(encoded_row);
    }
    out
}

pub fn decode_screen_diff_binary(buf: &[u8]) -> Option<ScreenDiffPacket> {
    if buf.len() < 10 {
        return None;
    }
    let cols = u16::from_be_bytes([buf[0], buf[1]]);
    let rows = u16::from_be_bytes([buf[2], buf[3]]);
    let cursor_x = u16::from_be_bytes([buf[4], buf[5]]);
    let cursor_y = u16::from_be_bytes([buf[6], buf[7]]);
    let count = u16::from_be_bytes([buf[8], buf[9]]) as usize;
    let mut pos = 10;
    let mut dirty_rows = Vec::with_capacity(count);
    for _ in 0..count {
        if pos + 2 > buf.len() {
            return None;
        }
        let row = u16::from_be_bytes([buf[pos], buf[pos + 1]]);
        pos += 2;
        let cells = decode_row_binary(buf, &mut pos)?;
        dirty_rows.push(DirtyRow { row, cells });
    }
    Some(ScreenDiffPacket {
        cols,
        rows,
        cursor_x,
        cursor_y,
        dirty_rows,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    pub id: Value,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

pub fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

pub fn jsonrpc_err(id: Value, code: i32, message: impl Into<String>, data: Option<Value>) -> Value {
    let mut err = json!({
        "code": code,
        "message": message.into(),
    });
    if let Some(d) = data {
        err["data"] = d;
    }
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": err
    })
}

/// Verifies kernel peer credentials (`SO_PEERCRED` on Linux, `getpeereid` on macOS).
pub fn verify_same_user_peer(stream: &UnixStream) -> Result<u32, IpcError> {
    let cred = stream.peer_cred()?;
    let my_uid = unsafe { libc::geteuid() };
    if cred.uid() != my_uid {
        return Err(IpcError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("peer uid {} != daemon euid {}", cred.uid(), my_uid),
        )));
    }
    Ok(cred.uid())
}

pub struct ControlClient {
    reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    writer: tokio::net::unix::OwnedWriteHalf,
    next_id: u64,
}

impl ControlClient {
    pub async fn connect_and_auth_cli(
        runtime_dir: &Path,
        role: &str,
    ) -> Result<Self, IpcError> {
        let sock_path = runtime_dir.join("control.sock");
        let token_path = runtime_dir.join("control.token");
        let token = std::fs::read_to_string(&token_path)?.trim().to_string();
        let stream = UnixStream::connect(&sock_path).await?;
        let (r, w) = stream.into_split();
        let mut client = Self {
            reader: BufReader::new(r),
            writer: w,
            next_id: 1,
        };
        let resp = client
            .call(
                "auth.hello",
                json!({
                    "protocol_version": lattice_core::PROTOCOL_VERSION,
                    "role": role,
                    "control_token": token,
                }),
            )
            .await?;
        if resp.get("error").is_some() {
            return Err(IpcError::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("auth.hello failed: {resp}"),
            )));
        }
        Ok(client)
    }

    pub async fn connect_adapter(
        runtime_dir: &Path,
        seat_id: &str,
        seat_token: &str,
    ) -> Result<Self, IpcError> {
        let sock_path = runtime_dir.join("control.sock");
        let stream = UnixStream::connect(&sock_path).await?;
        let (r, w) = stream.into_split();
        let mut client = Self {
            reader: BufReader::new(r),
            writer: w,
            next_id: 1,
        };
        let resp = client
            .call(
                "auth.hello",
                json!({
                    "protocol_version": lattice_core::PROTOCOL_VERSION,
                    "role": "adapter",
                    "seat_id": seat_id,
                    "seat_token": seat_token,
                }),
            )
            .await?;
        if resp.get("error").is_some() {
            return Err(IpcError::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("adapter auth.hello failed: {resp}"),
            )));
        }
        Ok(client)
    }

    pub async fn connect_raw(sock_path: &Path) -> Result<Self, IpcError> {
        let stream = UnixStream::connect(sock_path).await?;
        let (r, w) = stream.into_split();
        Ok(Self {
            reader: BufReader::new(r),
            writer: w,
            next_id: 1,
        })
    }

    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value, IpcError> {
        self.call_with_timeout(method, params, Duration::from_secs(8))
            .await
    }

    pub async fn call_with_timeout(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, IpcError> {
        let id = self.next_id;
        self.next_id += 1;
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let mut line = serde_json::to_string(&req)?;
        if line.len() > MAX_JSONRPC_LINE_BYTES {
            return Err(IpcError::PayloadTooLarge(line.len()));
        }
        line.push('\n');

        let ms = timeout.as_millis() as u64;
        tokio::time::timeout(timeout, async {
            self.writer.write_all(line.as_bytes()).await?;
            self.writer.flush().await?;

            let mut resp_line = String::new();
            let n = self.reader.read_line(&mut resp_line).await?;
            if n == 0 {
                return Err(IpcError::Closed);
            }
            Ok(serde_json::from_str(&resp_line)?)
        })
        .await
        .map_err(|_| IpcError::Timeout(ms))?
    }
}

pub fn default_runtime_dir() -> PathBuf {
    if let Ok(v) = env::var("LATTICE_RUNTIME_DIR")
        && !v.is_empty()
    {
        return PathBuf::from(v);
    }
    if let Some(dir) = live_runtime_dir() {
        return dir;
    }
    if let Ok(xdg) = env::var("XDG_RUNTIME_DIR")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg).join("lattice");
    }
    let uid = unsafe { libc::geteuid() };
    env::temp_dir().join(format!("lattice-{uid}"))
}

/// A runtime directory that already has a control socket, so a bare `lattice`
/// attaches to the daemon the web UI is using instead of spawning another one.
fn live_runtime_dir() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(state) = env::var("XDG_STATE_HOME")
        && !state.is_empty()
    {
        candidates.push(PathBuf::from(state).join("lattice/run"));
    }
    if let Ok(home) = env::var("HOME")
        && !home.is_empty()
    {
        candidates.push(PathBuf::from(home).join(".local/state/lattice/run"));
    }
    if let Ok(xdg) = env::var("XDG_RUNTIME_DIR")
        && !xdg.is_empty()
    {
        candidates.push(PathBuf::from(xdg).join("lattice"));
    }
    candidates
        .into_iter()
        .find(|dir| dir.join("control.sock").exists())
}

pub fn default_data_dir() -> PathBuf {
    if let Ok(v) = env::var("LATTICE_DATA_DIR")
        && !v.is_empty()
    {
        return PathBuf::from(v);
    }
    if let Ok(xdg) = env::var("XDG_DATA_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg).join("lattice");
    }
    if let Ok(home) = env::var("HOME") {
        #[cfg(target_os = "macos")]
        return PathBuf::from(home).join("Library/Application Support/Lattice");
        #[cfg(not(target_os = "macos"))]
        return PathBuf::from(home).join(".local/share/lattice");
    }
    PathBuf::from(".lattice-data")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pty_binary_frame_roundtrip() {
        let frame = PtyFrame {
            frame_type: PtyFrameType::PtyOutput,
            flags: 0x0001,
            stream_id: 42,
            payload: b"\x1b[32mhello\x1b[0m".to_vec(),
        };
        let encoded = frame.encode().unwrap();
        assert_eq!(&encoded[0..2], b"LT");
        assert_eq!(encoded.len(), PTY_HEADER_LEN + frame.payload.len());

        let mut cursor = std::io::Cursor::new(encoded);
        let decoded = PtyFrame::read_from(&mut cursor).await.unwrap();
        assert_eq!(decoded, frame);
    }

    #[test]
    fn binary_screen_snapshot_and_diff_roundtrip_and_size() {
        let mut grid = vec![
            vec![
                TerminalCell {
                    text: " ".to_string(),
                    fg: TerminalColor::Default,
                    bg: TerminalColor::Default,
                    bold: false,
                    italic: false,
                    underline: false,
                    inverse: false,
                };
                128
            ];
            36
        ];
        for (i, ch) in "Hello Ghostty".chars().enumerate() {
            grid[30][i].text = ch.to_string();
            grid[30][i].bold = i < 5;
            grid[30][i].fg = if i < 5 {
                TerminalColor::Rgb(120, 220, 140)
            } else {
                TerminalColor::Default
            };
        }
        let snap = ScreenSnapshot {
            cols: 128,
            rows: 36,
            cursor_x: 13,
            cursor_y: 30,
            grid: grid.clone(),
        };
        let json_bytes = serde_json::to_vec(&snap).unwrap();
        let bin_snap = encode_screen_snapshot_binary(&snap);
        let decoded_snap = decode_screen_snapshot_binary(&bin_snap).unwrap();
        assert_eq!(decoded_snap.cols, 128);
        assert_eq!(decoded_snap.rows, 36);
        assert_eq!(decoded_snap.cursor_x, 13);
        assert_eq!(decoded_snap.cursor_y, 30);
        assert_eq!(decoded_snap.grid[30][0].text, "H");
        assert!(decoded_snap.grid[30][0].bold);
        assert_eq!(decoded_snap.grid[30][0].fg, TerminalColor::Rgb(120, 220, 140));
        assert!(
            bin_snap.len() < json_bytes.len() / 50,
            "expected >=50x shrink: bin={} json={}",
            bin_snap.len(),
            json_bytes.len()
        );

        let mut row30_bin = Vec::new();
        encode_row_binary(&grid[30], &mut row30_bin);
        let bin_diff = encode_screen_diff_binary(128, 36, 13, 30, &[(30, row30_bin)]);
        let decoded_diff = decode_screen_diff_binary(&bin_diff).unwrap();
        assert_eq!(decoded_diff.dirty_rows.len(), 1);
        assert_eq!(decoded_diff.dirty_rows[0].row, 30);
        assert_eq!(decoded_diff.dirty_rows[0].cells[6].text, "G");
        eprintln!(
            "measured_frame_bytes: json_snapshot={} bin_snapshot={} bin_single_row_diff={}",
            json_bytes.len(),
            bin_snap.len(),
            bin_diff.len()
        );
        assert!(
            bin_diff.len() < 300,
            "single-row diff too large: {} bytes",
            bin_diff.len()
        );
    }
}
