//! Hardened, zero-dependency HTTP/1.1 + RFC 6455 WebSocket framing over `tokio` + `ring`.
//!
//! Avoids pulling in unmaintained or high-churn third-party HTTP/WS stacks (zero CVEs, zero
//! HTTP/2 attack surface, bounded header/body/frame allocations).

use std::collections::HashMap;
use std::time::Duration;

use ring::digest::{Context, SHA1_FOR_LEGACY_USE_ONLY};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAX_HEADER_BYTES: usize = 32 * 1024;
pub const MAX_JSON_BODY_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_UPLOAD_BODY_BYTES: usize = 100 * 1024 * 1024;
pub const MAX_WS_FRAME_BYTES: usize = 4 * 1024 * 1024;
pub const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(15);
pub const KEEP_ALIVE_IDLE_TIMEOUT: Duration = Duration::from_secs(75);
pub const BODY_READ_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    pub query: String,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl HttpRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    pub fn query_param(&self, key: &str) -> Option<String> {
        for pair in self.query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            if percent_decode(k) == key {
                return Some(percent_decode(v));
            }
        }
        None
    }

    pub fn is_websocket_upgrade(&self) -> bool {
        self.header("upgrade")
            .is_some_and(|u| u.eq_ignore_ascii_case("websocket"))
            && self.header("sec-websocket-key").is_some()
    }
}

pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((h << 4) | l);
            i += 3;
            continue;
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub reason: &'static str,
    pub content_type: String,
    pub extra_headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn json(status: u16, value: &Value) -> Self {
        let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
        Self {
            status,
            reason: status_reason(status),
            content_type: "application/json; charset=utf-8".to_string(),
            extra_headers: Vec::new(),
            body,
        }
    }

    pub fn bytes(status: u16, content_type: impl Into<String>, body: Vec<u8>) -> Self {
        Self {
            status,
            reason: status_reason(status),
            content_type: content_type.into(),
            extra_headers: Vec::new(),
            body,
        }
    }

    pub fn with_header(mut self, k: impl Into<String>, v: impl Into<String>) -> Self {
        self.extra_headers.push((k.into(), v.into()));
        self
    }

    pub async fn write_to<W: AsyncWrite + Unpin>(&self, w: &mut W) -> std::io::Result<()> {
        self.write_to_with_keep_alive(w, false).await
    }

    pub async fn write_to_with_keep_alive<W: AsyncWrite + Unpin>(
        &self,
        w: &mut W,
        keep_alive: bool,
    ) -> std::io::Result<()> {
        let conn_hdr = if keep_alive {
            "Connection: keep-alive\r\nKeep-Alive: timeout=75\r\n"
        } else {
            "Connection: close\r\n"
        };
        let mut head = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n{}X-Content-Type-Options: nosniff\r\n",
            self.status,
            self.reason,
            self.content_type,
            self.body.len(),
            conn_hdr
        );
        for (k, v) in &self.extra_headers {
            head.push_str(k);
            head.push_str(": ");
            head.push_str(v);
            head.push_str("\r\n");
        }
        head.push_str("\r\n");
        w.write_all(head.as_bytes()).await?;
        w.write_all(&self.body).await?;
        w.flush().await
    }
}

pub fn status_reason(code: u16) -> &'static str {
    match code {
        101 => "Switching Protocols",
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        _ => "Status",
    }
}

/// Reads a single bounded HTTP/1.1 request from `stream` with Slowloris header/body timeouts
/// and a separate 75s idle timeout before the first byte of a keep-alive request arrives.
pub async fn read_http_request<R: AsyncRead + Unpin>(
    stream: &mut R,
) -> Result<Option<HttpRequest>, (u16, String)> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    // Wait up to KEEP_ALIVE_IDLE_TIMEOUT (75s > client pool idle timeout) for the FIRST byte so
    // the client always retires idle pooled sockets before the server sends FIN (preventing
    // half-open ECONNRESET races on high-concurrency keep-alive pools).
    let first_n = match tokio::time::timeout(KEEP_ALIVE_IDLE_TIMEOUT, stream.read(&mut chunk)).await
    {
        Ok(Ok(0)) => return Ok(None),
        Ok(Ok(n)) => n,
        Ok(Err(e)) => return Err((400, format!("read error: {e}"))),
        Err(_) => return Ok(None),
    };
    buf.extend_from_slice(&chunk[..first_n]);

    // Once the first byte has arrived, enforce strict 15s Slowloris HEADER_READ_TIMEOUT.
    let header_end = match tokio::time::timeout(HEADER_READ_TIMEOUT, async {
        loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                return Ok(Some(pos));
            }
            if buf.len() >= MAX_HEADER_BYTES {
                return Err((413, "HTTP headers exceed 32 KiB limit".to_string()));
            }
            let n = stream
                .read(&mut chunk)
                .await
                .map_err(|e| (400, format!("read error: {e}")))?;
            if n == 0 {
                return Err((400, "unexpected EOF while reading HTTP headers".to_string()));
            }
            buf.extend_from_slice(&chunk[..n]);
        }
    })
    .await
    {
        Ok(res) => res?,
        Err(_) => return Err((408, "HTTP header read timed out".to_string())),
    };
    let Some(header_end) = header_end else {
        return Ok(None);
    };

    let head_str = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = head_str.split("\r\n");
    let req_line = lines
        .next()
        .ok_or_else(|| (400, "empty HTTP request line".to_string()))?;
    let mut parts = req_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| (400, "missing HTTP method".to_string()))?
        .to_ascii_uppercase();
    let target = parts
        .next()
        .ok_or_else(|| (400, "missing HTTP target".to_string()))?;
    let (path, query) = target
        .split_once('?')
        .map(|(p, q)| (p.to_string(), q.to_string()))
        .unwrap_or_else(|| (target.to_string(), String::new()));

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            // Reject duplicate Host or Content-Length headers (HTTP Request Smuggling defense)
            if matches!(key.as_str(), "host" | "content-length") && headers.contains_key(&key) {
                return Err((400, format!("duplicate '{key}' header rejected")));
            }
            headers.insert(key, val);
        }
    }

    if headers.contains_key("content-length") && headers.contains_key("transfer-encoding") {
        return Err((
            400,
            "conflicting Content-Length and Transfer-Encoding headers rejected".to_string(),
        ));
    }

    let max_body = if path == "/api/fs/upload/raw" {
        MAX_UPLOAD_BODY_BYTES
    } else {
        MAX_JSON_BODY_BYTES
    };
    let mut body = buf[header_end + 4..].to_vec();

    if let Some(cl_raw) = headers.get("content-length") {
        let content_len: usize = cl_raw
            .trim()
            .parse()
            .map_err(|_| (400, "invalid Content-Length header".to_string()))?;
        if content_len > max_body {
            return Err((413, "request body exceeds maximum allowed size".to_string()));
        }
        if body.len() > content_len {
            body.truncate(content_len);
        }
        tokio::time::timeout(BODY_READ_TIMEOUT, async {
            while body.len() < content_len {
                let need = (content_len - body.len()).min(chunk.len());
                let n = stream
                    .read(&mut chunk[..need])
                    .await
                    .map_err(|e| (400, format!("body read error: {e}")))?;
                if n == 0 {
                    return Err((400, "unexpected EOF while reading HTTP body".to_string()));
                }
                body.extend_from_slice(&chunk[..n]);
            }
            Ok(())
        })
        .await
        .map_err(|_| (408, "HTTP body read timed out".to_string()))??;
    } else if headers
        .get("transfer-encoding")
        .is_some_and(|te| te.to_ascii_lowercase().contains("chunked"))
    {
        // Bounded chunked body assembly with strict Slowloris timeout
        tokio::time::timeout(BODY_READ_TIMEOUT, async {
            while !body.windows(5).any(|w| w == b"0\r\n\r\n") {
                if body.len() > max_body {
                    return Err((413, "chunked request body exceeds limit".to_string()));
                }
                let n = stream
                    .read(&mut chunk)
                    .await
                    .map_err(|e| (400, format!("chunked read error: {e}")))?;
                if n == 0 {
                    return Err((
                        400,
                        "unexpected EOF before chunked terminator".to_string(),
                    ));
                }
                body.extend_from_slice(&chunk[..n]);
            }
            Ok(())
        })
        .await
        .map_err(|_| (408, "HTTP chunked body read timed out".to_string()))??;
        body = decode_chunked(&body, max_body)?;
    }

    Ok(Some(HttpRequest {
        method,
        path,
        query,
        headers,
        body,
    }))
}

fn decode_chunked(raw: &[u8], max_body: usize) -> Result<Vec<u8>, (u16, String)> {
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut saw_terminator = false;
    while i < raw.len() {
        let Some(rel) = raw[i..].windows(2).position(|w| w == b"\r\n") else {
            return Err((400, "malformed chunked header".to_string()));
        };
        let size_str = String::from_utf8_lossy(&raw[i..i + rel]);
        let hex = size_str.split(';').next().unwrap_or("").trim();
        let len = usize::from_str_radix(hex, 16)
            .map_err(|_| (400, "invalid chunked size".to_string()))?;
        i += rel + 2;
        if len == 0 {
            saw_terminator = true;
            break;
        }
        if out.len().saturating_add(len) > max_body {
            return Err((413, "decoded chunked body exceeds limit".to_string()));
        }
        let end = i
            .checked_add(len)
            .ok_or_else(|| (400, "chunked length overflow".to_string()))?;
        if end + 2 > raw.len() || &raw[end..end + 2] != b"\r\n" {
            return Err((400, "truncated chunked payload".to_string()));
        }
        out.extend_from_slice(&raw[i..end]);
        i = end + 2;
    }
    if !saw_terminator {
        return Err((400, "missing chunked terminator".to_string()));
    }
    Ok(out)
}

// ── RFC 6455 WebSocket Handshake & Framing ──────────────────────────────────

const WS_GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

fn base64_encode_std(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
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

pub fn compute_ws_accept(sec_websocket_key: &str) -> String {
    let mut ctx = Context::new(&SHA1_FOR_LEGACY_USE_ONLY);
    ctx.update(sec_websocket_key.trim().as_bytes());
    ctx.update(WS_GUID);
    let digest = ctx.finish();
    base64_encode_std(digest.as_ref())
}

pub async fn send_ws_upgrade_response<W: AsyncWrite + Unpin>(
    w: &mut W,
    sec_websocket_key: &str,
) -> std::io::Result<()> {
    let accept = compute_ws_accept(sec_websocket_key);
    let resp = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    w.write_all(resp.as_bytes()).await?;
    w.flush().await
}

#[derive(Debug, Clone)]
pub enum WsMessage {
    Text(String),
    Binary(Vec<u8>),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close,
}

/// Reads a single RFC 6455 WebSocket frame (supporting masked client frames).
pub async fn read_ws_message<R: AsyncRead + Unpin>(r: &mut R) -> std::io::Result<Option<WsMessage>> {
    let mut hdr = [0u8; 2];
    match r.read_exact(&mut hdr).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let opcode = hdr[0] & 0x0f;
    let masked = (hdr[1] & 0x80) != 0;
    let mut len = (hdr[1] & 0x7f) as u64;
    if len == 126 {
        let mut ext = [0u8; 2];
        r.read_exact(&mut ext).await?;
        len = u16::from_be_bytes(ext) as u64;
    } else if len == 127 {
        let mut ext = [0u8; 8];
        r.read_exact(&mut ext).await?;
        len = u64::from_be_bytes(ext);
    }
    let len_usize = usize::try_from(len).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "WebSocket frame length overflow",
        )
    })?;
    if len_usize > MAX_WS_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "WebSocket frame exceeds 4 MiB cap",
        ));
    }
    let mask_key = if masked {
        let mut mk = [0u8; 4];
        r.read_exact(&mut mk).await?;
        Some(mk)
    } else {
        None
    };
    let mut payload = vec![0u8; len as usize];
    if !payload.is_empty() {
        r.read_exact(&mut payload).await?;
    }
    if let Some(mk) = mask_key {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mk[i & 3];
        }
    }
    match opcode {
        0x01 => Ok(Some(WsMessage::Text(
            String::from_utf8_lossy(&payload).into_owned(),
        ))),
        0x02 => Ok(Some(WsMessage::Binary(payload))),
        0x08 => Ok(Some(WsMessage::Close)),
        0x09 => Ok(Some(WsMessage::Ping(payload))),
        0x0A => Ok(Some(WsMessage::Pong(payload))),
        _ => Ok(Some(WsMessage::Binary(payload))),
    }
}

/// Writes an unmasked server-to-client RFC 6455 WebSocket frame.
pub async fn write_ws_frame<W: AsyncWrite + Unpin>(
    w: &mut W,
    opcode: u8,
    payload: &[u8],
) -> std::io::Result<()> {
    let mut frame = Vec::with_capacity(10 + payload.len());
    frame.push(0x80 | (opcode & 0x0f));
    let len = payload.len();
    if len < 126 {
        frame.push(len as u8);
    } else if len <= u16::MAX as usize {
        frame.push(126);
        frame.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        frame.push(127);
        frame.extend_from_slice(&(len as u64).to_be_bytes());
    }
    frame.extend_from_slice(payload);
    w.write_all(&frame).await?;
    w.flush().await
}

pub async fn write_ws_text<W: AsyncWrite + Unpin>(w: &mut W, text: &str) -> std::io::Result<()> {
    write_ws_frame(w, 0x01, text.as_bytes()).await
}

pub async fn write_ws_binary<W: AsyncWrite + Unpin>(w: &mut W, data: &[u8]) -> std::io::Result<()> {
    write_ws_frame(w, 0x02, data).await
}
