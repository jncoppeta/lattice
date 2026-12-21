pub mod pairing;
pub mod pqc;
pub mod tls;
pub mod x509;

use std::env;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use lattice_core::terminal::{DirtyRow, ScreenSnapshot, TerminalCell, TerminalColor};
use rustls_pki_types::ServerName;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf};
use tokio::net::TcpStream;
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio_rustls::TlsConnector;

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
        Self::read_from_capped(reader, MAX_PTY_PAYLOAD_BYTES).await
    }

    pub async fn read_from_capped<R: AsyncReadExt + Unpin>(
        reader: &mut R,
        max_payload_bytes: usize,
    ) -> Result<Self, IpcError> {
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
        let cap = max_payload_bytes.min(MAX_PTY_PAYLOAD_BYTES);
        if len > cap {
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

/// Constant-time byte slice comparison (prevents timing side-channels on tokens/hashes).
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    lattice_core::constant_time_eq(a, b)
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

const MAX_BINARY_SCREEN_COLS: usize = 512;
const MAX_BINARY_SCREEN_ROWS: usize = 256;

fn decode_row_binary(buf: &[u8], pos: &mut usize) -> Option<Vec<TerminalCell>> {
    if *pos + 2 > buf.len() {
        return None;
    }
    let count = u16::from_be_bytes([buf[*pos], buf[*pos + 1]]) as usize;
    *pos += 2;
    let remaining = buf.len().saturating_sub(*pos);
    if count > MAX_BINARY_SCREEN_COLS || count > remaining {
        return None;
    }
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
    if num_rows > MAX_BINARY_SCREEN_ROWS || num_rows > (buf.len().saturating_sub(pos)) / 2 {
        return None;
    }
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
    if count > MAX_BINARY_SCREEN_ROWS || count > (buf.len().saturating_sub(pos)) / 4 {
        return None;
    }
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

/// Local loopback TCP endpoint discovery written atomically to `<runtime_dir>/endpoints.json`
/// on non-Unix platforms (Windows) where Unix domain sockets are unavailable.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LocalEndpointsDiscovery {
    #[serde(default)]
    pub control_port: u16,
    #[serde(default)]
    pub pty_port: u16,
    #[serde(default)]
    pub bus_port: u16,
    #[serde(default)]
    pub web_port: u16,
    #[serde(default)]
    pub pid: u32,
}

pub fn load_local_endpoints(runtime_dir: &Path) -> Option<LocalEndpointsDiscovery> {
    let path = runtime_dir.join("endpoints.json");
    let raw = std::fs::read_to_string(&path).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn write_local_endpoints(
    runtime_dir: &Path,
    endpoints: &LocalEndpointsDiscovery,
) -> std::io::Result<()> {
    let path = runtime_dir.join("endpoints.json");
    let bytes = serde_json::to_vec_pretty(endpoints)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    lattice_core::platform::write_private_atomic(&path, &bytes)
}

/// Verifies kernel peer credentials (`SO_PEERCRED` on Linux, `getpeereid` on macOS).
#[cfg(unix)]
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

/// Unified local IPC stream supporting same-user Unix domain sockets (Unix),
/// token-authenticated loopback TCP (Windows), or strict TLS 1.3 mTLS over loopback TCP.
pub enum IpcStream {
    #[cfg(unix)]
    Unix(UnixStream),
    Tcp(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl IpcStream {
    pub fn into_split(self) -> (tokio::io::ReadHalf<Self>, tokio::io::WriteHalf<Self>) {
        tokio::io::split(self)
    }
}

impl AsyncRead for IpcStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            #[cfg(unix)]
            IpcStream::Unix(s) => Pin::new(s).poll_read(cx, buf),
            IpcStream::Tcp(s) => Pin::new(s).poll_read(cx, buf),
            IpcStream::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for IpcStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            #[cfg(unix)]
            IpcStream::Unix(s) => Pin::new(s).poll_write(cx, buf),
            IpcStream::Tcp(s) => Pin::new(s).poll_write(cx, buf),
            IpcStream::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            #[cfg(unix)]
            IpcStream::Unix(s) => Pin::new(s).poll_flush(cx),
            IpcStream::Tcp(s) => Pin::new(s).poll_flush(cx),
            IpcStream::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            #[cfg(unix)]
            IpcStream::Unix(s) => Pin::new(s).poll_shutdown(cx),
            IpcStream::Tcp(s) => Pin::new(s).poll_shutdown(cx),
            IpcStream::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

fn ipc_perm_err(msg: impl Into<String>) -> IpcError {
    IpcError::Io(std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        msg.into(),
    ))
}

async fn connect_mtls_loopback_with_triplet(
    port: u16,
    ca_pem: &[u8],
    cert_pem: &[u8],
    key_pem: &[u8],
) -> Result<IpcStream, IpcError> {
    let cfg = tls::build_mtls_client_config(ca_pem, cert_pem, key_pem).map_err(ipc_perm_err)?;
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let tcp = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(addr))
        .await
        .map_err(|_| IpcError::Timeout(5_000))??;
    let _ = tcp.set_nodelay(true);
    let server_name = ServerName::try_from("localhost").map_err(|e| ipc_perm_err(e.to_string()))?;
    let connector = TlsConnector::from(cfg);
    let tls_stream =
        tokio::time::timeout(Duration::from_secs(5), connector.connect(server_name, tcp))
            .await
            .map_err(|_| IpcError::Timeout(5_000))??;
    Ok(IpcStream::Tls(Box::new(tls_stream)))
}

async fn connect_ipc_endpoint(
    runtime_dir: &Path,
    sock_name: &str,
    role_stem: &str,
    port_of: fn(&tls::MtlsDiscovery) -> u16,
) -> Result<IpcStream, IpcError> {
    let disc = tls::load_mtls_discovery(runtime_dir);
    let env_required = tls::mtls_env_required();
    let env_enabled = tls::mtls_env_enabled();
    let disc_requires_mtls = disc
        .as_ref()
        .is_some_and(|d| d.required || !d.unix_sockets_enabled);

    if env_required || disc_requires_mtls {
        let Some(d) = disc.as_ref().filter(|d| d.enabled && port_of(d) > 0) else {
            return Err(ipc_perm_err(
                "mTLS is required, but daemon mtls.json is missing, disabled, or has port 0",
            ));
        };
        let (ca, cert, key) =
            tls::load_client_pem_triplet(None, role_stem).map_err(ipc_perm_err)?;
        return connect_mtls_loopback_with_triplet(port_of(d), &ca, &cert, &key).await;
    }

    if env_enabled {
        let Some(d) = disc.as_ref().filter(|d| d.enabled && port_of(d) > 0) else {
            return Err(ipc_perm_err(
                "LATTICE_MTLS=1 is set, but daemon is not advertising an active mTLS endpoint in mtls.json",
            ));
        };
        let (ca, cert, key) =
            tls::load_client_pem_triplet(None, role_stem).map_err(ipc_perm_err)?;
        return connect_mtls_loopback_with_triplet(port_of(d), &ca, &cert, &key).await;
    }

    if let Some(d) = disc.as_ref().filter(|d| d.enabled && port_of(d) > 0)
        && let Ok((ca, cert, key)) = tls::load_client_pem_triplet(None, role_stem)
    {
        return connect_mtls_loopback_with_triplet(port_of(d), &ca, &cert, &key).await;
    }

    #[cfg(unix)]
    {
        let sock_path = runtime_dir.join(sock_name);
        let stream = UnixStream::connect(&sock_path).await?;
        verify_same_user_peer(&stream)?;
        Ok(IpcStream::Unix(stream))
    }
    #[cfg(not(unix))]
    {
        let eps = load_local_endpoints(runtime_dir).ok_or_else(|| {
            IpcError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!(
                    "daemon endpoints.json not found in {}",
                    runtime_dir.display()
                ),
            ))
        })?;
        let port = match sock_name {
            "pty.sock" => eps.pty_port,
            _ => eps.control_port,
        };
        if port == 0 {
            return Err(IpcError::Io(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                format!("no active loopback port for {sock_name} in endpoints.json"),
            )));
        }
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let tcp = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(addr))
            .await
            .map_err(|_| IpcError::Timeout(5_000))??;
        let _ = tcp.set_nodelay(true);
        Ok(IpcStream::Tcp(tcp))
    }
}

/// Connects to the daemon PTY binary stream using the fail-closed mTLS / Unix socket decision matrix.
pub async fn connect_pty_stream(runtime_dir: &Path) -> Result<IpcStream, IpcError> {
    connect_ipc_endpoint(runtime_dir, "pty.sock", "cli", |d| d.pty_tls_port).await
}

pub struct ControlClient {
    reader: BufReader<tokio::io::ReadHalf<IpcStream>>,
    writer: tokio::io::WriteHalf<IpcStream>,
    next_id: u64,
}

impl ControlClient {
    pub async fn connect_and_auth_cli(
        runtime_dir: &Path,
        role: &str,
    ) -> Result<Self, IpcError> {
        let token_path = runtime_dir.join("control.token");
        let token = std::fs::read_to_string(&token_path)?.trim().to_string();
        let stream =
            connect_ipc_endpoint(runtime_dir, "control.sock", role, |d| d.control_tls_port)
                .await?;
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
        let stream =
            connect_ipc_endpoint(runtime_dir, "control.sock", "cli", |d| d.control_tls_port)
                .await?;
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

    #[cfg(unix)]
    pub async fn connect_raw(sock_path: &Path) -> Result<Self, IpcError> {
        let stream = UnixStream::connect(sock_path).await?;
        let (r, w) = IpcStream::Unix(stream).into_split();
        Ok(Self {
            reader: BufReader::new(r),
            writer: w,
            next_id: 1,
        })
    }

    pub async fn connect_raw_tcp(port: u16) -> Result<Self, IpcError> {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let stream = TcpStream::connect(addr).await?;
        let _ = stream.set_nodelay(true);
        let (r, w) = IpcStream::Tcp(stream).into_split();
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

            let mut resp_bytes = Vec::new();
            let n = (&mut self.reader)
                .take((MAX_JSONRPC_LINE_BYTES + 1) as u64)
                .read_until(b'\n', &mut resp_bytes)
                .await?;
            if n == 0 {
                return Err(IpcError::Closed);
            }
            if resp_bytes.len() > MAX_JSONRPC_LINE_BYTES {
                return Err(IpcError::PayloadTooLarge(resp_bytes.len()));
            }
            let resp_line = String::from_utf8(resp_bytes).map_err(|e| {
                IpcError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    e.to_string(),
                ))
            })?;
            Ok(serde_json::from_str(&resp_line)?)
        })
        .await
        .map_err(|_| IpcError::Timeout(ms))?
    }
}

/// Maximum byte length (including trailing NUL) of `sockaddr_un.sun_path`.
/// Darwin/macOS limits `sun_path` to 104 bytes; Linux allows 108 bytes.
#[cfg(target_os = "macos")]
pub const MAX_UNIX_SOCKET_PATH_LEN: usize = 104;
#[cfg(not(target_os = "macos"))]
pub const MAX_UNIX_SOCKET_PATH_LEN: usize = 108;

/// Validates that `path` fits strictly within the OS `sockaddr_un.sun_path` limit
/// (`< 104` bytes on macOS, `< 108` bytes on Linux, leaving space for the NUL terminator).
pub fn validate_unix_socket_path(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let len = path.as_os_str().as_bytes().len();
        if len >= MAX_UNIX_SOCKET_PATH_LEN {
            return Err(format!(
                "Unix socket path '{}' is {} bytes, which exceeds the OS sun_path limit (< {} bytes); set LATTICE_RUNTIME_DIR to a shorter directory (e.g. /tmp/lattice-<uid>)",
                path.display(),
                len,
                MAX_UNIX_SOCKET_PATH_LEN
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Verifies that `dir` (if it already exists) is a real directory (not a symlink),
/// owned by `uid`, and has `0o700` permissions (tightening mode to `0o700` if needed).
#[cfg(all(unix, any(target_os = "macos", test)))]
fn verify_runtime_dir_safety(dir: &Path, uid: u32, must_exist: bool) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != uid {
                return false;
            }
            if (meta.permissions().mode() & 0o777) != 0o700 {
                if std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).is_err() {
                    return false;
                }
                match std::fs::symlink_metadata(dir) {
                    Ok(m2)
                        if !m2.file_type().is_symlink()
                            && m2.is_dir()
                            && m2.uid() == uid
                            && (m2.permissions().mode() & 0o777) == 0o700 => {}
                    _ => return false,
                }
            }
            true
        }
        Err(e) if !must_exist && e.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

fn dir_has_live_daemon_pid(dir: &Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(dir.join("daemon.pid")) else {
        return false;
    };
    let Ok(pid) = raw.trim().parse::<u32>() else {
        return false;
    };
    if pid <= 1 {
        return false;
    }
    lattice_core::platform::pid_is_alive(pid)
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
    #[cfg(unix)]
    {
        let uid = unsafe { libc::geteuid() };
        #[cfg(target_os = "macos")]
        {
            // Short, deterministic across Terminal, SSH, and launchd, safely under macOS's 104-byte sun_path limit.
            let candidate = PathBuf::from(format!("/tmp/lattice-{uid}"));
            if verify_runtime_dir_safety(&candidate, uid, false) {
                return candidate;
            }
            return env::temp_dir().join(format!("lattice-{uid}"));
        }
        #[cfg(not(target_os = "macos"))]
        {
            if let Ok(xdg) = env::var("XDG_RUNTIME_DIR")
                && !xdg.is_empty()
            {
                return PathBuf::from(xdg).join("lattice");
            }
            env::temp_dir().join(format!("lattice-{uid}"))
        }
    }
    #[cfg(not(unix))]
    {
        lattice_core::platform::state_dir()
            .join("lattice")
            .join("run")
    }
}

/// A runtime directory that already has a live daemon, so a bare `lattice`
/// attaches to the daemon the web UI / service is using instead of spawning another one.
/// Prefers a directory whose `control.sock` (or loopback/mTLS port) actually connects over bare `.exists()`,
/// falling back to a directory with a live `daemon.pid`.
fn live_runtime_dir() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if !candidates.contains(&p) {
            candidates.push(p);
        }
    };
    if let Ok(state) = env::var("XDG_STATE_HOME")
        && !state.is_empty()
    {
        push_unique(PathBuf::from(state).join("lattice/run"));
    }
    push_unique(lattice_core::platform::state_dir().join("lattice").join("run"));
    if let Some(home) = lattice_core::platform::home_dir() {
        push_unique(home.join(".local/state/lattice/run"));
    }
    #[cfg(unix)]
    {
        let uid = unsafe { libc::geteuid() };
        if let Ok(xdg) = env::var("XDG_RUNTIME_DIR")
            && !xdg.is_empty()
        {
            push_unique(PathBuf::from(xdg).join("lattice"));
        }
        push_unique(PathBuf::from(format!("/tmp/lattice-{uid}")));
        push_unique(env::temp_dir().join(format!("lattice-{uid}")));
    }
    #[cfg(not(unix))]
    {
        push_unique(env::temp_dir().join("lattice-run"));
    }

    // Only inspect existing, non-symlink directories (owned by current user on Unix).
    let safe_candidates: Vec<PathBuf> = candidates
        .into_iter()
        .filter(|dir| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let uid = unsafe { libc::geteuid() };
                std::fs::symlink_metadata(dir)
                    .map(|m| !m.file_type().is_symlink() && m.is_dir() && m.uid() == uid)
                    .unwrap_or(false)
            }
            #[cfg(not(unix))]
            {
                std::fs::symlink_metadata(dir)
                    .map(|m| !m.file_type().is_symlink() && m.is_dir())
                    .unwrap_or(false)
            }
        })
        .collect();

    // Pass 1: prefer a directory whose control.sock, endpoints.json, or mTLS control port actually connects.
    for dir in &safe_candidates {
        #[cfg(unix)]
        {
            let sock = dir.join("control.sock");
            if sock.exists() && std::os::unix::net::UnixStream::connect(&sock).is_ok() {
                return Some(dir.clone());
            }
        }
        if let Some(eps) = load_local_endpoints(dir)
            && eps.control_port > 0
        {
            let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, eps.control_port));
            if std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(150)).is_ok() {
                return Some(dir.clone());
            }
        }
        if let Some(disc) = tls::load_mtls_discovery(dir)
            && disc.enabled
            && disc.control_tls_port > 0
        {
            let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, disc.control_tls_port));
            if std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(150)).is_ok() {
                return Some(dir.clone());
            }
        }
    }

    // Pass 2: fall back to a directory with a socket/discovery file and a live daemon PID.
    safe_candidates.into_iter().find(|dir| {
        let has_endpoint = dir.join("control.sock").exists()
            || load_local_endpoints(dir).is_some_and(|e| e.control_port > 0)
            || tls::load_mtls_discovery(dir).is_some_and(|d| d.enabled && d.control_tls_port > 0);
        has_endpoint && dir_has_live_daemon_pid(dir)
    })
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
    #[cfg(target_os = "macos")]
    if let Some(home) = lattice_core::platform::home_dir() {
        return home.join("Library/Application Support/Lattice");
    }
    lattice_core::platform::data_dir().join("lattice")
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

    #[test]
    fn x509_p256_and_ed25519_pki_init_inspect_validate_and_issue_to_dir() {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;
        use x509::{
            CertRole, KeyAlg, generate_ca, init_pki_dir, inspect_cert_pem, issue_leaf,
            issue_to_dir, validate_mtls_bundle,
        };

        for alg in [KeyAlg::P256, KeyAlg::Ed25519] {
            let ca = generate_ca("Lattice Test CA", 3650, alg).unwrap();
            let ca_meta = inspect_cert_pem(&ca.cert_pem).unwrap();
            assert!(ca_meta.is_ca);
            assert!(!ca_meta.expired);
            assert_eq!(ca_meta.subject_cn, "Lattice Test CA");
            assert_eq!(ca_meta.fingerprint_sha256, ca.fingerprint_sha256);
            validate_mtls_bundle(&ca.cert_pem, &ca.cert_pem, &ca.key_pem, CertRole::Ca).unwrap();

            let srv = issue_leaf(
                &ca.cert_pem,
                &ca.key_pem,
                "lattice-daemon.test",
                CertRole::Server,
                &["daemon.internal".to_string()],
                &["10.0.0.5".parse().unwrap()],
                365,
                alg,
            )
            .unwrap();
            let srv_meta =
                validate_mtls_bundle(&ca.cert_pem, &srv.cert_pem, &srv.key_pem, CertRole::Server)
                    .unwrap();
            assert!(!srv_meta.is_ca);
            assert_eq!(srv_meta.subject_cn, "lattice-daemon.test");

            let cli = issue_leaf(
                &ca.cert_pem,
                &ca.key_pem,
                "lattice-cli.test",
                CertRole::Client,
                &[],
                &[],
                365,
                alg,
            )
            .unwrap();
            let cli_meta =
                validate_mtls_bundle(&ca.cert_pem, &cli.cert_pem, &cli.key_pem, CertRole::Client)
                    .unwrap();
            assert!(!cli_meta.is_ca);
            assert_eq!(cli_meta.subject_cn, "lattice-cli.test");

            let peer = issue_leaf(
                &ca.cert_pem,
                &ca.key_pem,
                "lattice-ui.test",
                CertRole::Peer,
                &[],
                &[],
                365,
                alg,
            )
            .unwrap();
            validate_mtls_bundle(&ca.cert_pem, &peer.cert_pem, &peer.key_pem, CertRole::Peer)
                .unwrap();

            // Key mismatch must fail validate_mtls_bundle
            assert!(
                validate_mtls_bundle(&ca.cert_pem, &srv.cert_pem, &cli.key_pem, CertRole::Server)
                    .is_err()
            );

            // init_pki_dir + issue_to_dir
            let tmp = tempfile::tempdir().unwrap();
            let pki_dir = tmp.path().join("pki");
            let res = init_pki_dir(&pki_dir, "node-1", 3650, 365, alg, false).unwrap();
            assert_eq!(res.files.len(), 8);
            #[cfg(unix)]
            {
                assert_eq!(
                    std::fs::metadata(&pki_dir).unwrap().permissions().mode() & 0o777,
                    0o700
                );
                assert_eq!(
                    std::fs::metadata(pki_dir.join("ca.key"))
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o600
                );
            }
            // Re-init without force must fail
            assert!(init_pki_dir(&pki_dir, "node-1", 3650, 365, alg, false).is_err());

            // issue_to_dir must copy ca.crt + write peer cert/key, NEVER ca.key
            let out_dir = tmp.path().join("remote-peer");
            let issued = issue_to_dir(
                &pki_dir,
                "worker-a",
                CertRole::Client,
                &[],
                &[],
                90,
                alg,
                &out_dir,
            )
            .unwrap();
            assert!(out_dir.join("ca.crt").exists());
            assert!(out_dir.join("worker-a.crt").exists());
            assert!(out_dir.join("worker-a.key").exists());
            assert!(
                !out_dir.join("ca.key").exists(),
                "issue_to_dir MUST NEVER copy ca.key!"
            );
            assert_eq!(issued.subject_cn, "worker-a");
        }
    }

    #[tokio::test]
    async fn tls13_mtls_loopback_handshake_wrong_ca_and_no_client_cert_rejection() {
        use std::sync::Arc;
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;
        use x509::{CertRole, KeyAlg, generate_ca, issue_leaf};

        for alg in [KeyAlg::P256, KeyAlg::Ed25519] {
            let ca_a = generate_ca("Lattice CA A", 365, alg).unwrap();
            let srv_a = issue_leaf(
                &ca_a.cert_pem,
                &ca_a.key_pem,
                "daemon.a",
                CertRole::Peer,
                &[],
                &[],
                30,
                alg,
            )
            .unwrap();
            let cli_a = issue_leaf(
                &ca_a.cert_pem,
                &ca_a.key_pem,
                "cli.a",
                CertRole::Client,
                &[],
                &[],
                30,
                alg,
            )
            .unwrap();

            let ca_b = generate_ca("Lattice CA B", 365, alg).unwrap();
            let cli_b = issue_leaf(
                &ca_b.cert_pem,
                &ca_b.key_pem,
                "cli.b",
                CertRole::Client,
                &[],
                &[],
                30,
                alg,
            )
            .unwrap();

            let server_cfg = tls::build_mtls_server_config(
                ca_a.cert_pem.as_bytes(),
                srv_a.cert_pem.as_bytes(),
                srv_a.key_pem.as_bytes(),
            )
            .unwrap();
            let acceptor = TlsAcceptor::from(server_cfg);

            // 1. Valid TLS 1.3 mTLS loopback handshake
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let acc_ok = acceptor.clone();
            let server_task = tokio::spawn(async move {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut stream = acc_ok.accept(tcp).await.unwrap();
                assert_eq!(
                    stream.get_ref().1.protocol_version(),
                    Some(rustls::ProtocolVersion::TLSv1_3)
                );
                let mut buf = [0u8; 4];
                stream.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf, b"ping");
                stream.write_all(b"pong").await.unwrap();
                stream.flush().await.unwrap();
            });

            let cli_cfg = tls::build_mtls_client_config(
                ca_a.cert_pem.as_bytes(),
                cli_a.cert_pem.as_bytes(),
                cli_a.key_pem.as_bytes(),
            )
            .unwrap();
            let tcp = TcpStream::connect(addr).await.unwrap();
            let mut client_stream = TlsConnector::from(cli_cfg)
                .connect(ServerName::try_from("localhost").unwrap(), tcp)
                .await
                .unwrap();
            assert_eq!(
                client_stream.get_ref().1.protocol_version(),
                Some(rustls::ProtocolVersion::TLSv1_3)
            );
            client_stream.write_all(b"ping").await.unwrap();
            client_stream.flush().await.unwrap();
            let mut reply = [0u8; 4];
            client_stream.read_exact(&mut reply).await.unwrap();
            assert_eq!(&reply, b"pong");
            server_task.await.unwrap();

            // 2. Wrong-CA client certificate MUST be rejected by server
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let acc_bad_ca = acceptor.clone();
            let server_reject = tokio::spawn(async move {
                let (tcp, _) = listener.accept().await.unwrap();
                acc_bad_ca.accept(tcp).await.is_err()
            });
            // Client trusts CA A (so it accepts server A), but presents cert signed by CA B
            let bad_cli_cfg = tls::build_mtls_client_config(
                ca_a.cert_pem.as_bytes(),
                cli_b.cert_pem.as_bytes(),
                cli_b.key_pem.as_bytes(),
            )
            .unwrap();
            let tcp = TcpStream::connect(addr).await.unwrap();
            let cli_res = TlsConnector::from(bad_cli_cfg)
                .connect(ServerName::try_from("localhost").unwrap(), tcp)
                .await;
            if let Ok(mut s) = cli_res {
                // In TLS 1.3, client finishes handshake before server sends CertificateVerify alert;
                // reading from the stream observes the server's alert!
                let mut b = [0u8; 1];
                assert!(s.read(&mut b).await.is_err() || s.read(&mut b).await.unwrap() == 0);
            }
            assert!(
                server_reject.await.unwrap(),
                "server MUST reject client signed by untrusted CA"
            );

            // 3. Client WITHOUT client certificate MUST be rejected by server
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let acc_no_cert = acceptor.clone();
            let server_reject_nocert = tokio::spawn(async move {
                let (tcp, _) = listener.accept().await.unwrap();
                acc_no_cert.accept(tcp).await.is_err()
            });
            let mut roots = rustls::RootCertStore::empty();
            use rustls_pki_types::pem::PemObject;
            for c in rustls_pki_types::CertificateDer::pem_slice_iter(ca_a.cert_pem.as_bytes()) {
                roots.add(c.unwrap()).unwrap();
            }
            let provider = tls::ring_crypto_provider();
            let no_cert_cfg = Arc::new(
                rustls::ClientConfig::builder_with_provider(provider)
                    .with_protocol_versions(&[&rustls::version::TLS13])
                    .unwrap()
                    .with_root_certificates(roots)
                    .with_no_client_auth(),
            );
            let tcp = TcpStream::connect(addr).await.unwrap();
            let no_cert_res = TlsConnector::from(no_cert_cfg)
                .connect(ServerName::try_from("localhost").unwrap(), tcp)
                .await;
            if let Ok(mut s) = no_cert_res {
                let mut b = [0u8; 1];
                assert!(s.read(&mut b).await.is_err() || s.read(&mut b).await.unwrap() == 0);
            }
            assert!(
                server_reject_nocert.await.unwrap(),
                "server MUST reject client without a client certificate"
            );

            // 4. TLS 1.2-only client MUST be rejected by strict TLS 1.3 server
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let acc_tls12 = acceptor.clone();
            let server_reject_tls12 = tokio::spawn(async move {
                let (tcp, _) = listener.accept().await.unwrap();
                acc_tls12.accept(tcp).await.is_err()
            });
            let mut roots12 = rustls::RootCertStore::empty();
            for c in rustls_pki_types::CertificateDer::pem_slice_iter(ca_a.cert_pem.as_bytes()) {
                roots12.add(c.unwrap()).unwrap();
            }
            let certs12: Vec<_> =
                rustls_pki_types::CertificateDer::pem_slice_iter(cli_a.cert_pem.as_bytes())
                    .map(|c| c.unwrap())
                    .collect();
            let key12 =
                rustls_pki_types::PrivateKeyDer::from_pem_slice(cli_a.key_pem.as_bytes()).unwrap();
            let tls12_cfg = Arc::new(
                rustls::ClientConfig::builder_with_provider(tls::ring_crypto_provider())
                    .with_protocol_versions(&[&rustls::version::TLS12])
                    .unwrap()
                    .with_root_certificates(roots12)
                    .with_client_auth_cert(certs12, key12)
                    .unwrap(),
            );
            let tcp = TcpStream::connect(addr).await.unwrap();
            let tls12_res = TlsConnector::from(tls12_cfg)
                .connect(ServerName::try_from("localhost").unwrap(), tcp)
                .await;
            assert!(
                tls12_res.is_err(),
                "TLS 1.2 client MUST be rejected by TLS 1.3-only server"
            );
            assert!(
                server_reject_tls12.await.unwrap(),
                "server MUST reject TLS 1.2 handshake"
            );
        }
    }

    #[test]
    fn mtls_discovery_roundtrip_and_symlink_rejection() {
        use tls::{MtlsDiscovery, load_mtls_discovery, remove_mtls_discovery, write_mtls_discovery};

        let tmp = tempfile::tempdir().unwrap();
        let disc = MtlsDiscovery {
            version: 1,
            enabled: true,
            required: false,
            pqc_required: false,
            min_tls_version: "1.3".to_string(),
            bind: "127.0.0.1".to_string(),
            control_tls_port: 41234,
            pty_tls_port: 41235,
            web_mtls_port: Some(8443),
            unix_sockets_enabled: true,
            ca_fingerprint_sha256: "a".repeat(64),
            daemon_cert_fingerprint_sha256: "b".repeat(64),
            daemon_cert_not_after: "2030-01-01T00:00:00Z".to_string(),
            pid: 12345,
            updated_at: "2026-12-20T00:00:00Z".to_string(),
        };

        write_mtls_discovery(tmp.path(), &disc).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(tmp.path().join("mtls.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        let loaded = load_mtls_discovery(tmp.path()).unwrap();
        assert_eq!(loaded, disc);

        // Verify `pqc_required: true` round-trips and legacy JSON without `pqc_required` defaults to false.
        let pqc_disc = MtlsDiscovery {
            pqc_required: true,
            ..disc.clone()
        };
        write_mtls_discovery(tmp.path(), &pqc_disc).unwrap();
        assert_eq!(load_mtls_discovery(tmp.path()).unwrap(), pqc_disc);

        let mut legacy_val = serde_json::to_value(&pqc_disc).unwrap();
        legacy_val.as_object_mut().unwrap().remove("pqc_required");
        let legacy_parsed: MtlsDiscovery = serde_json::from_value(legacy_val).unwrap();
        assert!(!legacy_parsed.pqc_required);

        remove_mtls_discovery(tmp.path());
        assert!(load_mtls_discovery(tmp.path()).is_none());

        // Symlink rejection on mtls.json
        #[cfg(unix)]
        {
            let target = tmp.path().join("target.json");
            std::fs::write(&target, serde_json::to_vec(&disc).unwrap()).unwrap();
            std::os::unix::fs::symlink(&target, tmp.path().join("mtls.json")).unwrap();
            assert!(
                load_mtls_discovery(tmp.path()).is_none(),
                "load_mtls_discovery must reject symlinks"
            );
            assert!(
                write_mtls_discovery(tmp.path(), &disc).is_err(),
                "write_mtls_discovery must reject symlinks"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn validate_unix_socket_path_enforces_os_sun_path_limit() {
        let short = PathBuf::from("/tmp/lattice-1000/control.sock");
        assert!(validate_unix_socket_path(&short).is_ok());

        let exact_limit = PathBuf::from(format!("/{}", "a".repeat(MAX_UNIX_SOCKET_PATH_LEN - 1)));
        assert_eq!(exact_limit.as_os_str().len(), MAX_UNIX_SOCKET_PATH_LEN);
        let err = validate_unix_socket_path(&exact_limit).unwrap_err();
        assert!(err.contains("sun_path limit"), "unexpected error: {err}");

        let under_limit = PathBuf::from(format!("/{}", "a".repeat(MAX_UNIX_SOCKET_PATH_LEN - 2)));
        assert_eq!(under_limit.as_os_str().len(), MAX_UNIX_SOCKET_PATH_LEN - 1);
        assert!(validate_unix_socket_path(&under_limit).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn verify_runtime_dir_safety_rejects_symlink_and_enforces_0700() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let uid = unsafe { libc::geteuid() };

        // Real directory with overly permissive mode gets tightened to 0o700
        let real_dir = tmp.path().join("run-dir");
        std::fs::create_dir(&real_dir).unwrap();
        std::fs::set_permissions(&real_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(verify_runtime_dir_safety(&real_dir, uid, true));
        let mode = std::fs::symlink_metadata(&real_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);

        // Symlinked directory must be rejected
        let link_dir = tmp.path().join("run-link");
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
        assert!(!verify_runtime_dir_safety(&link_dir, uid, false));
    }
}
