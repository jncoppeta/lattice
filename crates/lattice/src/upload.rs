//! Zero-copy chunked binary file upload & download for the Lattice CLI.
//!
//! Matches 100% of the Lattice Web UI's supported file types (`web/attachments.mjs` +
//! `web/fs-explorer.mjs`, up to 512 MiB lossless passthrough across images, video, audio,
//! PDFs, Office docs, archives, code/data, and arbitrary binaries) over `web.sock`
//! (or loopback `127.0.0.1:<web_port>`), transparently routing to remote machines via
//! `/api/machines/<tunnel_id>/...`.

use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use lattice_ipc::tls::{
    build_mtls_client_config, load_client_pem_triplet, load_mtls_discovery, mtls_env_enabled,
    mtls_env_required,
};
use rustls_pki_types::ServerName;
use serde_json::{Value, json};

pub const MAX_ATTACHMENT_BYTES: u64 = 512 * 1024 * 1024;
const DEFAULT_CHUNK_BYTES: usize = 768 * 1024;

/// Complete Web UI MIME table (1:1 parity with `web/attachments.mjs` `EXT_TO_MIME`).
pub const SUPPORTED_TYPES: &[(&str, &str)] = &[
    // Images
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("gif", "image/gif"),
    ("webp", "image/webp"),
    ("svg", "image/svg+xml"),
    ("bmp", "image/bmp"),
    ("avif", "image/avif"),
    ("heic", "image/heic"),
    ("heif", "image/heif"),
    ("tiff", "image/tiff"),
    ("tif", "image/tiff"),
    ("ico", "image/x-icon"),
    // Documents & text
    ("pdf", "application/pdf"),
    ("txt", "text/plain"),
    ("log", "text/plain"),
    ("md", "text/markdown"),
    ("markdown", "text/markdown"),
    ("json", "application/json"),
    ("jsonl", "application/x-ndjson"),
    ("csv", "text/csv"),
    ("tsv", "text/tab-separated-values"),
    ("yaml", "text/yaml"),
    ("yml", "text/yaml"),
    ("toml", "application/toml"),
    ("xml", "application/xml"),
    ("html", "text/html"),
    ("htm", "text/html"),
    ("css", "text/css"),
    // Code
    ("js", "text/javascript"),
    ("mjs", "text/javascript"),
    ("cjs", "text/javascript"),
    ("jsx", "text/javascript"),
    ("ts", "text/typescript"),
    ("tsx", "text/typescript"),
    ("py", "text/x-python"),
    ("rs", "text/x-rust"),
    ("go", "text/x-go"),
    ("sh", "text/x-shellscript"),
    ("sql", "application/sql"),
    // Audio
    ("mp3", "audio/mpeg"),
    ("wav", "audio/wav"),
    ("ogg", "audio/ogg"),
    ("m4a", "audio/mp4"),
    ("aac", "audio/aac"),
    ("flac", "audio/flac"),
    ("opus", "audio/opus"),
    // Video
    ("mp4", "video/mp4"),
    ("m4v", "video/mp4"),
    ("mov", "video/quicktime"),
    ("webm", "video/webm"),
    ("mkv", "video/x-matroska"),
    ("avi", "video/x-msvideo"),
    ("3gp", "video/3gpp"),
    // Archives
    ("zip", "application/zip"),
    ("gz", "application/gzip"),
    ("tgz", "application/gzip"),
    ("tar", "application/x-tar"),
    ("7z", "application/x-7z-compressed"),
    // Office & binary data
    (
        "docx",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    ),
    (
        "xlsx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    ),
    (
        "pptx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    ),
    ("parquet", "application/vnd.apache.parquet"),
    ("sqlite", "application/x-sqlite3"),
    ("db", "application/x-sqlite3"),
];

pub fn mime_for_path(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    SUPPORTED_TYPES
        .iter()
        .find(|(e, _)| *e == ext)
        .map(|(_, m)| *m)
        .unwrap_or("application/octet-stream")
}

pub fn percent_encode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(b as char);
            }
            _ => {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    out
}

enum WebStream {
    #[cfg(unix)]
    Unix(UnixStream),
    Tcp(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Read for WebStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            WebStream::Unix(s) => s.read(buf),
            WebStream::Tcp(s) => s.read(buf),
            WebStream::Tls(s) => s.read(buf),
        }
    }
}

impl Write for WebStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            WebStream::Unix(s) => s.write(buf),
            WebStream::Tcp(s) => s.write(buf),
            WebStream::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            WebStream::Unix(s) => s.flush(),
            WebStream::Tcp(s) => s.flush(),
            WebStream::Tls(s) => s.flush(),
        }
    }
}

#[cfg(unix)]
fn verify_same_user_std_unix(stream: &UnixStream) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                &mut cred as *mut _ as *mut libc::c_void,
                &mut len,
            )
        };
        if rc != 0 {
            return Err("failed to query SO_PEERCRED on web.sock".into());
        }
        let my_uid = unsafe { libc::geteuid() };
        if cred.uid != my_uid {
            return Err(format!(
                "refusing web.sock owned by uid {} (expected {})",
                cred.uid, my_uid
            ));
        }
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
        if rc != 0 {
            return Err("failed to query getpeereid on web.sock".into());
        }
        let my_uid = unsafe { libc::geteuid() };
        if uid != my_uid {
            return Err(format!(
                "refusing web.sock owned by uid {} (expected {})",
                uid, my_uid
            ));
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = stream;
    Ok(())
}

/// Formats an HTTP error response body while preserving the exact server `error`
/// message and optional `policy_key` (e.g. `files_upload` / `files_download`).
fn format_http_error(context: Option<&str>, status: u16, body: &[u8]) -> String {
    let parsed: Option<Value> = serde_json::from_slice(body).ok();
    let msg = parsed
        .as_ref()
        .and_then(|v| v["error"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| {
            let raw = String::from_utf8_lossy(body).trim().to_string();
            if raw.is_empty() {
                "request failed".to_string()
            } else {
                raw
            }
        });
    let policy_suffix = parsed
        .as_ref()
        .and_then(|v| v["policy_key"].as_str())
        .map(str::trim)
        .filter(|pk| !pk.is_empty() && !msg.contains(*pk))
        .map(|pk| format!(" (policy_key={pk})"))
        .unwrap_or_default();
    match context {
        Some(ctx) => format!("{ctx} (HTTP {status}): {msg}{policy_suffix}"),
        None => format!("HTTP {status}: {msg}{policy_suffix}"),
    }
}

fn connect_web_mtls_with_cfg(
    port: u16,
    cfg: Arc<rustls::ClientConfig>,
) -> Result<WebStream, String> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(10))
        .map_err(|e| format!("cannot connect to Lattice Web mTLS API ({addr}): {e}"))?;
    let _ = tcp.set_nodelay(true);
    let _ = tcp.set_read_timeout(Some(Duration::from_secs(120)));
    let _ = tcp.set_write_timeout(Some(Duration::from_secs(120)));
    let server_name =
        ServerName::try_from("localhost").map_err(|e| format!("invalid TLS server name: {e}"))?;
    let conn = rustls::ClientConnection::new(cfg, server_name)
        .map_err(|e| format!("failed to initialize TLS 1.3 client connection: {e}"))?;
    let mut tls = rustls::StreamOwned::new(conn, tcp);
    tls.conn
        .complete_io(&mut tls.sock)
        .map_err(|e| format!("TLS 1.3 mTLS handshake to {addr} failed: {e}"))?;
    Ok(WebStream::Tls(Box::new(tls)))
}

fn connect_web_mtls(port: u16, tls_dir_override: Option<&Path>) -> Result<WebStream, String> {
    let (ca_pem, cert_pem, key_pem) = load_client_pem_triplet(tls_dir_override, "cli")?;
    let cfg = build_mtls_client_config(&ca_pem, &cert_pem, &key_pem)?;
    connect_web_mtls_with_cfg(port, cfg)
}

fn connect_web_api_with(
    runtime_dir: &Path,
    web_port: u16,
    env_enabled: bool,
    env_required: bool,
    tls_dir_override: Option<&Path>,
) -> Result<(WebStream, u16), String> {
    let disc = load_mtls_discovery(runtime_dir);
    let disc_required = disc.as_ref().is_some_and(|d| d.required);
    let fail_closed = env_required || disc_required;
    let mtls_port = disc
        .as_ref()
        .filter(|d| d.enabled)
        .and_then(|d| d.web_mtls_port)
        .filter(|&p| p > 0);

    // Fail closed when mTLS is required by env or mtls.json.
    if fail_closed {
        let Some(p) = mtls_port else {
            return Err(
                "mTLS is required, but web_mtls_port is not advertised in mtls.json (refusing plaintext fallback)"
                    .into(),
            );
        };
        return Ok((connect_web_mtls(p, tls_dir_override)?, p));
    }

    // Optional mTLS: attempt mTLS first, and safely fall back to primary transport on failure.
    if env_enabled || mtls_port.is_some() {
        if let Some(p) = mtls_port {
            match connect_web_mtls(p, tls_dir_override) {
                Ok(stream) => return Ok((stream, p)),
                Err(reason) => {
                    eprintln!(
                        "warning: mTLS handshake failed ({reason}); falling back to primary transport (127.0.0.1:{web_port})"
                    );
                }
            }
        } else {
            eprintln!(
                "warning: mTLS handshake failed (web_mtls_port is not advertised in mtls.json); falling back to primary transport (127.0.0.1:{web_port})"
            );
        }
    }

    #[cfg(unix)]
    {
        let web_sock = runtime_dir.join("web.sock");
        if web_sock.exists()
            && let Ok(s) = UnixStream::connect(&web_sock)
        {
            verify_same_user_std_unix(&s)?;
            let _ = s.set_read_timeout(Some(Duration::from_secs(120)));
            let _ = s.set_write_timeout(Some(Duration::from_secs(120)));
            return Ok((WebStream::Unix(s), web_port));
        }
    }
    let eff_port = {
        #[cfg(not(unix))]
        {
            lattice_ipc::load_local_endpoints(runtime_dir)
                .filter(|e| e.web_port > 0)
                .map(|e| e.web_port)
                .unwrap_or(web_port)
        }
        #[cfg(unix)]
        {
            web_port
        }
    };
    let addr = format!("127.0.0.1:{eff_port}");
    let s = TcpStream::connect(&addr).map_err(|e| {
        format!("cannot connect to Lattice Web API ({addr}): {e}")
    })?;
    let _ = s.set_nodelay(true);
    let _ = s.set_read_timeout(Some(Duration::from_secs(120)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(120)));
    Ok((WebStream::Tcp(s), eff_port))
}

fn connect_web_api(runtime_dir: &Path, web_port: u16) -> Result<(WebStream, u16), String> {
    connect_web_api_with(
        runtime_dir,
        web_port,
        mtls_env_enabled(),
        mtls_env_required(),
        None,
    )
}

struct HttpResp {
    status: u16,
    body: Vec<u8>,
}

fn decode_chunked_body(raw: &[u8], max_bytes: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut saw_terminator = false;
    while i < raw.len() {
        let Some(crlf_rel) = raw[i..].windows(2).position(|w| w == b"\r\n") else {
            return Err(
                "truncated chunked HTTP response: unexpected EOF while reading chunk size".into(),
            );
        };
        let size_line = String::from_utf8_lossy(&raw[i..i + crlf_rel]);
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        if hex_part.is_empty() || hex_part.len() > 16 {
            return Err("malformed chunked HTTP response: invalid chunk size".into());
        }
        let chunk_len = usize::from_str_radix(hex_part, 16).map_err(|_| {
            format!("malformed chunked HTTP response: invalid hex '{hex_part}'")
        })?;
        i += crlf_rel + 2;
        if chunk_len == 0 {
            // Consume optional trailer lines and require the terminating blank CRLF (0\r\n\r\n).
            let mut trailer_bytes = 0usize;
            loop {
                let Some(t_crlf) = raw[i..].windows(2).position(|w| w == b"\r\n") else {
                    return Err(
                        "truncated chunked HTTP response: missing terminating 0\\r\\n\\r\\n CRLF"
                            .into(),
                    );
                };
                i += t_crlf + 2;
                if t_crlf == 0 {
                    saw_terminator = true;
                    break;
                }
                trailer_bytes = trailer_bytes.saturating_add(t_crlf + 2);
                if trailer_bytes > MAX_HTTP_HEADER_BYTES {
                    return Err("chunked HTTP trailers exceeded maximum size".into());
                }
            }
            break;
        }
        if out.len().saturating_add(chunk_len) > max_bytes {
            return Err(format!(
                "chunked HTTP response exceeded maximum allowed size ({max_bytes} bytes)"
            ));
        }
        let Some(end) = i.checked_add(chunk_len) else {
            return Err("malformed chunked HTTP response: chunk size overflow".into());
        };
        if end > raw.len() {
            return Err(format!(
                "truncated chunked HTTP response: expected {chunk_len} chunk bytes, got {}",
                raw.len().saturating_sub(i)
            ));
        }
        out.extend_from_slice(&raw[i..end]);
        i = end;
        if raw.get(i..i + 2) != Some(b"\r\n") {
            return Err(
                "truncated or malformed chunked HTTP response: missing trailing CRLF after chunk"
                    .into(),
            );
        }
        i += 2;
    }
    if !saw_terminator {
        return Err(
            "truncated chunked HTTP response: missing terminating 0\\r\\n\\r\\n chunk".into(),
        );
    }
    Ok(out)
}

fn percent_encode_path_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    out
}

fn validate_safe_upload_id(raw: &str, label: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.is_empty()
        || s.len() > 128
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(format!("invalid remote {label} (rejected for safety)"));
    }
    Ok(s.to_string())
}

const MAX_UPLOAD_HTTP_RESP_BYTES: usize = 32 * 1024 * 1024; // 32 MiB cap for JSON/metadata
const MAX_DOWNLOAD_HTTP_RESP_BYTES: usize = (MAX_ATTACHMENT_BYTES as usize) + 64 * 1024;
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;

fn validate_http_request_parts(method: &str, path: &str, content_type: &str) -> Result<(), String> {
    if method.is_empty()
        || method.bytes().any(|b| !b.is_ascii_uppercase())
        || path.is_empty()
        || !path.starts_with('/')
        || path.bytes().any(|b| b <= 0x20 || b == 0x7f)
        || content_type
            .bytes()
            .any(|b| b == b'\r' || b == b'\n' || b == 0 || b < 0x20 || b == 0x7f)
    {
        return Err("refusing HTTP request with illegal CRLF/whitespace/control characters".into());
    }
    Ok(())
}

enum KeepAliveErr {
    Retryable(String),
    Fatal(String),
}

fn read_line_capped<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<usize, io::Error> {
    buf.clear();
    let n = reader
        .take((max_bytes as u64).saturating_add(1))
        .read_until(b'\n', buf)?;
    if buf.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("HTTP line exceeded {max_bytes} byte limit"),
        ));
    }
    Ok(n)
}

fn is_retryable_io_err(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
    )
}

fn read_keep_alive_response(
    reader: &mut BufReader<WebStream>,
    method: &str,
    max_resp_bytes: usize,
) -> Result<(HttpResp, bool /* server_close */), KeepAliveErr> {
    let mut line = Vec::with_capacity(256);
    let n = read_line_capped(reader, &mut line, 8 * 1024).map_err(|e| {
        if is_retryable_io_err(&e) {
            KeepAliveErr::Retryable(format!("http read status line failed: {e}"))
        } else {
            KeepAliveErr::Fatal(format!("http read status line failed: {e}"))
        }
    })?;
    if n == 0 {
        return Err(KeepAliveErr::Retryable(
            "keep-alive connection closed before response status line".into(),
        ));
    }
    let mut total_hdr_bytes = n;
    let status_line = String::from_utf8_lossy(&line);
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| {
            KeepAliveErr::Fatal("malformed HTTP response status line from Lattice host".into())
        })?;

    let mut is_chunked = false;
    let mut content_length: Option<usize> = None;
    let mut server_close = false;

    loop {
        let h_len = read_line_capped(reader, &mut line, 16 * 1024)
            .map_err(|e| KeepAliveErr::Fatal(format!("http read header failed: {e}")))?;
        if h_len == 0 {
            return Err(KeepAliveErr::Fatal(
                "unexpected EOF while reading HTTP response headers".into(),
            ));
        }
        total_hdr_bytes = total_hdr_bytes.saturating_add(h_len);
        if total_hdr_bytes > MAX_HTTP_HEADER_BYTES {
            return Err(KeepAliveErr::Fatal(format!(
                "HTTP response headers exceeded {MAX_HTTP_HEADER_BYTES} byte limit"
            )));
        }
        if line == b"\r\n" || line == b"\n" {
            break;
        }
        let trimmed = String::from_utf8_lossy(&line);
        let trimmed = trimmed.trim_end_matches(&['\r', '\n'][..]);
        if let Some((name, value)) = trimmed.split_once(':') {
            let key = name.trim();
            let val = value.trim();
            if key.eq_ignore_ascii_case("transfer-encoding") {
                if val
                    .split(',')
                    .any(|tok| tok.trim().eq_ignore_ascii_case("chunked"))
                {
                    is_chunked = true;
                }
            } else if key.eq_ignore_ascii_case("content-length") {
                let parsed = val.parse::<usize>().map_err(|_| {
                    KeepAliveErr::Fatal("malformed Content-Length header".into())
                })?;
                if parsed > max_resp_bytes {
                    return Err(KeepAliveErr::Fatal(format!(
                        "HTTP Content-Length exceeded maximum allowed size ({max_resp_bytes} bytes)"
                    )));
                }
                if let Some(prev) = content_length
                    && prev != parsed
                {
                    return Err(KeepAliveErr::Fatal(
                        "conflicting Content-Length headers rejected".into(),
                    ));
                }
                content_length = Some(parsed);
            } else if key.eq_ignore_ascii_case("connection")
                && val
                    .split(',')
                    .any(|tok| tok.trim().eq_ignore_ascii_case("close"))
            {
                server_close = true;
            }
        }
    }

    let body = if status == 204 || status == 304 || method == "HEAD" {
        Vec::new()
    } else if is_chunked {
        let mut out = Vec::new();
        loop {
            let sz_n = read_line_capped(reader, &mut line, 1024)
                .map_err(|e| KeepAliveErr::Fatal(format!("http read chunk size failed: {e}")))?;
            if sz_n == 0 {
                return Err(KeepAliveErr::Fatal(
                    "unexpected EOF while reading chunked HTTP body".into(),
                ));
            }
            let sz_str = String::from_utf8_lossy(&line);
            let hex_part = sz_str
                .trim_end_matches(&['\r', '\n'][..])
                .split(';')
                .next()
                .unwrap_or("")
                .trim();
            if hex_part.is_empty() || hex_part.len() > 16 {
                return Err(KeepAliveErr::Fatal(
                    "malformed chunked HTTP response: invalid chunk size".into(),
                ));
            }
            let chunk_len = usize::from_str_radix(hex_part, 16).map_err(|_| {
                KeepAliveErr::Fatal(format!(
                    "malformed chunked HTTP response: invalid hex '{hex_part}'"
                ))
            })?;
            if chunk_len == 0 {
                // Consume optional trailer lines until blank line so the stream stays aligned!
                let mut trailer_bytes = 0usize;
                loop {
                    let tn = read_line_capped(reader, &mut line, 8 * 1024).map_err(|e| {
                        KeepAliveErr::Fatal(format!("http read chunk trailer failed: {e}"))
                    })?;
                    if tn == 0 {
                        return Err(KeepAliveErr::Fatal(
                            "truncated chunked HTTP response: unexpected EOF before terminating CRLF"
                                .into(),
                        ));
                    }
                    if line == b"\r\n" || line == b"\n" {
                        break;
                    }
                    trailer_bytes = trailer_bytes.saturating_add(tn);
                    if trailer_bytes > MAX_HTTP_HEADER_BYTES {
                        return Err(KeepAliveErr::Fatal(
                            "chunked HTTP trailers exceeded maximum size".into(),
                        ));
                    }
                }
                break;
            }
            if out.len().saturating_add(chunk_len) > max_resp_bytes {
                return Err(KeepAliveErr::Fatal(format!(
                    "chunked HTTP response exceeded maximum allowed size ({max_resp_bytes} bytes)"
                )));
            }
            let start = out.len();
            out.resize(start + chunk_len, 0);
            reader
                .read_exact(&mut out[start..])
                .map_err(|e| KeepAliveErr::Fatal(format!("http read chunk payload failed: {e}")))?;
            let mut crlf = [0u8; 2];
            reader
                .read_exact(&mut crlf)
                .map_err(|e| KeepAliveErr::Fatal(format!("http read chunk CRLF failed: {e}")))?;
            if &crlf != b"\r\n" {
                return Err(KeepAliveErr::Fatal(
                    "malformed chunked HTTP response: missing trailing CRLF".into(),
                ));
            }
        }
        out
    } else if let Some(cl) = content_length {
        let mut buf = vec![0u8; cl];
        if cl > 0 {
            reader
                .read_exact(&mut buf)
                .map_err(|e| KeepAliveErr::Fatal(format!("http read body failed: {e}")))?;
        }
        buf
    } else {
        server_close = true;
        let mut buf = Vec::new();
        reader
            .take((max_resp_bytes as u64).saturating_add(1))
            .read_to_end(&mut buf)
            .map_err(|e| KeepAliveErr::Fatal(format!("http read body failed: {e}")))?;
        if buf.len() > max_resp_bytes {
            return Err(KeepAliveErr::Fatal(format!(
                "HTTP response exceeded maximum allowed size ({max_resp_bytes} bytes)"
            )));
        }
        buf
    };

    Ok((HttpResp { status, body }, server_close))
}

/// Persistent HTTP/1.1 keep-alive client reusing a single `WebStream` (Unix, TCP, or TLS 1.3 mTLS)
/// plus cached `Arc<rustls::ClientConfig>` across chunked upload requests, with transparent
/// 1-retry reconnect on stale EOF.
struct KeepAliveHttpClient {
    runtime_dir: PathBuf,
    web_port: u16,
    env_enabled: bool,
    env_required: bool,
    tls_dir_override: Option<PathBuf>,
    cached_tls_cfg: Option<Arc<rustls::ClientConfig>>,
    fallback_to_primary: bool,
    conn: Option<(BufReader<WebStream>, u16)>,
}

impl KeepAliveHttpClient {
    fn new(runtime_dir: &Path, web_port: u16) -> Self {
        Self {
            runtime_dir: runtime_dir.to_path_buf(),
            web_port,
            env_enabled: mtls_env_enabled(),
            env_required: mtls_env_required(),
            tls_dir_override: None,
            cached_tls_cfg: None,
            fallback_to_primary: false,
            conn: None,
        }
    }

    #[cfg(test)]
    fn with_mtls_context(
        runtime_dir: &Path,
        web_port: u16,
        env_enabled: bool,
        env_required: bool,
        tls_dir_override: Option<&Path>,
    ) -> Self {
        Self {
            runtime_dir: runtime_dir.to_path_buf(),
            web_port,
            env_enabled,
            env_required,
            tls_dir_override: tls_dir_override.map(Path::to_path_buf),
            cached_tls_cfg: None,
            fallback_to_primary: false,
            conn: None,
        }
    }

    fn is_fail_closed(&self) -> bool {
        self.env_required
            || load_mtls_discovery(&self.runtime_dir).is_some_and(|d| d.required)
    }

    fn connect_primary(&self) -> Result<(BufReader<WebStream>, u16), String> {
        #[cfg(unix)]
        {
            let web_sock = self.runtime_dir.join("web.sock");
            if web_sock.exists()
                && let Ok(s) = UnixStream::connect(&web_sock)
            {
                verify_same_user_std_unix(&s)?;
                let _ = s.set_read_timeout(Some(Duration::from_secs(120)));
                let _ = s.set_write_timeout(Some(Duration::from_secs(120)));
                return Ok((BufReader::new(WebStream::Unix(s)), self.web_port));
            }
        }
        let eff_port = {
            #[cfg(not(unix))]
            {
                lattice_ipc::load_local_endpoints(&self.runtime_dir)
                    .filter(|e| e.web_port > 0)
                    .map(|e| e.web_port)
                    .unwrap_or(self.web_port)
            }
            #[cfg(unix)]
            {
                self.web_port
            }
        };

        let addr = format!("127.0.0.1:{eff_port}");
        let s = TcpStream::connect(&addr).map_err(|e| {
            format!("cannot connect to Lattice Web API ({addr}): {e}")
        })?;
        let _ = s.set_nodelay(true);
        let _ = s.set_read_timeout(Some(Duration::from_secs(120)));
        let _ = s.set_write_timeout(Some(Duration::from_secs(120)));
        Ok((BufReader::new(WebStream::Tcp(s)), eff_port))
    }

    fn connect_mtls_cached(&mut self, port: u16) -> Result<WebStream, String> {
        let cfg = match self.cached_tls_cfg.as_ref() {
            Some(c) => Arc::clone(c),
            None => {
                let (ca_pem, cert_pem, key_pem) =
                    load_client_pem_triplet(self.tls_dir_override.as_deref(), "cli")?;
                let built = build_mtls_client_config(&ca_pem, &cert_pem, &key_pem)?;
                self.cached_tls_cfg = Some(Arc::clone(&built));
                built
            }
        };
        connect_web_mtls_with_cfg(port, cfg)
    }

    fn connect(&mut self) -> Result<(BufReader<WebStream>, u16), String> {
        let disc = load_mtls_discovery(&self.runtime_dir);
        let disc_required = disc.as_ref().is_some_and(|d| d.required);
        let fail_closed = self.env_required || disc_required;
        let mtls_port = disc
            .as_ref()
            .filter(|d| d.enabled)
            .and_then(|d| d.web_mtls_port)
            .filter(|&p| p > 0);

        if fail_closed {
            let Some(p) = mtls_port else {
                return Err(
                    "mTLS is required, but web_mtls_port is not advertised in mtls.json (refusing plaintext fallback)"
                        .into(),
                );
            };
            let stream = self.connect_mtls_cached(p)?;
            return Ok((BufReader::new(stream), p));
        }

        // Optional mTLS: try mTLS first; on handshake/connect failure fall back safely to primary transport.
        if !self.fallback_to_primary && (self.env_enabled || mtls_port.is_some()) {
            if let Some(p) = mtls_port {
                match self.connect_mtls_cached(p) {
                    Ok(stream) => return Ok((BufReader::new(stream), p)),
                    Err(reason) => {
                        self.cached_tls_cfg = None;
                        self.fallback_to_primary = true;
                        eprintln!(
                            "warning: mTLS handshake failed ({reason}); falling back to primary transport (127.0.0.1:{})",
                            self.web_port
                        );
                    }
                }
            } else {
                self.fallback_to_primary = true;
                eprintln!(
                    "warning: mTLS handshake failed (web_mtls_port is not advertised in mtls.json); falling back to primary transport (127.0.0.1:{})",
                    self.web_port
                );
            }
        }

        self.connect_primary()
    }

    fn request(
        &mut self,
        method: &str,
        path: &str,
        content_type: &str,
        body: &[u8],
        max_resp_bytes: usize,
    ) -> Result<HttpResp, String> {
        validate_http_request_parts(method, path, content_type)?;

        for attempt in 0..2 {
            let reused = self.conn.is_some();
            if self.conn.is_none() {
                self.conn = Some(self.connect()?);
            }
            let is_tls = matches!(
                self.conn.as_ref().map(|(r, _)| r.get_ref()),
                Some(WebStream::Tls(_))
            );
            let (reader, host_port) = self.conn.as_mut().unwrap();
            let req_head = format!(
                "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{host_port}\r\nConnection: keep-alive\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );

            let write_res: io::Result<()> = (|| {
                let w = reader.get_mut();
                w.write_all(req_head.as_bytes())?;
                if !body.is_empty() {
                    w.write_all(body)?;
                }
                w.flush()
            })();
            if let Err(e) = write_res {
                self.conn = None;
                if !reused && attempt == 0 && is_tls && !self.is_fail_closed() {
                    self.cached_tls_cfg = None;
                    self.fallback_to_primary = true;
                    eprintln!(
                        "warning: mTLS handshake failed ({e}); falling back to primary transport (127.0.0.1:{})",
                        self.web_port
                    );
                    continue;
                }
                if reused && attempt == 0 && is_retryable_io_err(&e) {
                    continue;
                }
                return Err(format!("http write failed: {e}"));
            }

            match read_keep_alive_response(reader, method, max_resp_bytes) {
                Ok((resp, server_close)) => {
                    if server_close {
                        self.conn = None;
                    }
                    return Ok(resp);
                }
                Err(KeepAliveErr::Retryable(msg)) => {
                    self.conn = None;
                    if !reused && attempt == 0 && is_tls && !self.is_fail_closed() {
                        self.cached_tls_cfg = None;
                        self.fallback_to_primary = true;
                        eprintln!(
                            "warning: mTLS handshake failed ({msg}); falling back to primary transport (127.0.0.1:{})",
                            self.web_port
                        );
                        continue;
                    }
                    if reused && attempt == 0 {
                        continue;
                    }
                    return Err(msg);
                }
                Err(KeepAliveErr::Fatal(msg)) => {
                    self.conn = None;
                    if !reused
                        && attempt == 0
                        && is_tls
                        && !self.is_fail_closed()
                        && msg.starts_with("http read status line failed:")
                    {
                        self.cached_tls_cfg = None;
                        self.fallback_to_primary = true;
                        eprintln!(
                            "warning: mTLS handshake failed ({msg}); falling back to primary transport (127.0.0.1:{})",
                            self.web_port
                        );
                        continue;
                    }
                    return Err(msg);
                }
            }
        }
        Err("keep-alive HTTP request failed after reconnect retry".into())
    }

    fn request_json(&mut self, method: &str, path: &str, payload: &Value) -> Result<Value, String> {
        let bytes = serde_json::to_vec(payload).map_err(|e| e.to_string())?;
        let resp = self.request(
            method,
            path,
            "application/json",
            &bytes,
            MAX_UPLOAD_HTTP_RESP_BYTES,
        )?;
        let parsed: Value = serde_json::from_slice(&resp.body).unwrap_or_else(|_| {
            json!({ "error": String::from_utf8_lossy(&resp.body).to_string() })
        });
        if resp.status >= 400 || resp.status == 0 {
            return Err(format_http_error(None, resp.status, &resp.body));
        }
        Ok(parsed)
    }
}

fn http_request(
    runtime_dir: &Path,
    web_port: u16,
    method: &str,
    path: &str,
    content_type: &str,
    body: &[u8],
) -> Result<HttpResp, String> {
    http_request_capped(
        runtime_dir,
        web_port,
        method,
        path,
        content_type,
        body,
        MAX_UPLOAD_HTTP_RESP_BYTES,
    )
}

fn http_request_capped(
    runtime_dir: &Path,
    web_port: u16,
    method: &str,
    path: &str,
    content_type: &str,
    body: &[u8],
    max_resp_bytes: usize,
) -> Result<HttpResp, String> {
    let (stream, effective_port) = connect_web_api(runtime_dir, web_port)?;
    http_request_on_stream(stream, effective_port, method, path, content_type, body, max_resp_bytes)
}

fn http_request_on_stream(
    mut stream: WebStream,
    host_port: u16,
    method: &str,
    path: &str,
    content_type: &str,
    body: &[u8],
    max_resp_bytes: usize,
) -> Result<HttpResp, String> {
    validate_http_request_parts(method, path, content_type)?;
    let req_head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{host_port}\r\nConnection: close\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    stream
        .write_all(req_head.as_bytes())
        .map_err(|e| format!("http write head failed: {e}"))?;
    if !body.is_empty() {
        stream
            .write_all(body)
            .map_err(|e| format!("http write body failed: {e}"))?;
    }
    stream
        .flush()
        .map_err(|e| format!("http flush failed: {e}"))?;

    let mut raw = Vec::new();
    let mut got_unexpected_eof = false;
    match (&mut stream)
        .take((max_resp_bytes as u64).saturating_add(1))
        .read_to_end(&mut raw)
    {
        Ok(_) => {}
        Err(e)
            if e.kind() == io::ErrorKind::UnexpectedEof
                && raw.windows(4).any(|w| w == b"\r\n\r\n") =>
        {
            // TLS peers sometimes omit close_notify after sending a framed body; only accept
            // this below if framing proves the full Content-Length or 0\r\n\r\n terminator arrived.
            got_unexpected_eof = true;
        }
        Err(e) => return Err(format!("http read response failed: {e}")),
    }
    if raw.len() > max_resp_bytes {
        return Err(format!(
            "HTTP response exceeded maximum allowed size ({max_resp_bytes} bytes)"
        ));
    }

    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "malformed HTTP response from Lattice host".to_string())?;
    let head_str = String::from_utf8_lossy(&raw[..split]);
    let mut lines = head_str.lines();
    let status = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| "malformed HTTP response status line from Lattice host".to_string())?;
    let mut is_chunked = false;
    let mut content_length: Option<usize> = None;
    for l in lines {
        if let Some((name, value)) = l.split_once(':') {
            let key = name.trim();
            let val = value.trim();
            if key.eq_ignore_ascii_case("transfer-encoding") {
                if val
                    .split(',')
                    .any(|tok| tok.trim().eq_ignore_ascii_case("chunked"))
                {
                    is_chunked = true;
                }
            } else if key.eq_ignore_ascii_case("content-length") {
                let parsed = val
                    .parse::<usize>()
                    .map_err(|_| "malformed Content-Length header".to_string())?;
                if parsed > max_resp_bytes {
                    return Err(format!(
                        "HTTP Content-Length exceeded maximum allowed size ({max_resp_bytes} bytes)"
                    ));
                }
                if let Some(prev) = content_length
                    && prev != parsed
                {
                    return Err("conflicting Content-Length headers rejected".into());
                }
                content_length = Some(parsed);
            }
        }
    }
    let body_raw = &raw[split + 4..];
    let body = if status == 204 || status == 304 || method == "HEAD" {
        Vec::new()
    } else if is_chunked {
        decode_chunked_body(body_raw, max_resp_bytes)?
    } else if let Some(cl) = content_length {
        if body_raw.len() < cl {
            return Err(format!(
                "truncated HTTP response: received {} of {cl} bytes (Content-Length){}",
                body_raw.len(),
                if got_unexpected_eof {
                    " (unexpected EOF)"
                } else {
                    ""
                }
            ));
        }
        body_raw[..cl].to_vec()
    } else {
        if got_unexpected_eof {
            return Err(
                "truncated HTTP response: unexpected EOF before stream end (no Content-Length)"
                    .into(),
            );
        }
        body_raw.to_vec()
    };
    Ok(HttpResp { status, body })
}

/// Resolve an optional machine ref (name, `m<id>`, label, or tunnel id) to its Web API route prefix:
/// `""` for local, or `"/api/machines/<tunnel_id>"` for a remote machine.
pub fn resolve_machine_api_prefix(
    runtime_dir: &Path,
    web_port: u16,
    machine_ref: Option<&str>,
) -> Result<String, String> {
    let Some(raw) = machine_ref.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(String::new());
    };
    let lower = raw.to_ascii_lowercase();
    if matches!(lower.as_str(), "local" | "self" | "." | "this" | "localhost") {
        return Ok(String::new());
    }
    let resp = http_request(runtime_dir, web_port, "GET", "/api/machines", "application/json", &[])?;
    if resp.status >= 400 {
        return Err(format!("failed to query /api/machines (HTTP {})", resp.status));
    }
    let val: Value = serde_json::from_slice(&resp.body).map_err(|e| e.to_string())?;
    if let Some(loc) = val.get("local") {
        for field in ["id", "code", "name", "label", "machine_id"] {
            if loc[field]
                .as_str()
                .is_some_and(|v| v.eq_ignore_ascii_case(raw))
            {
                return Ok(String::new());
            }
        }
    }
    if let Some(arr) = val["machines"].as_array() {
        for m in arr {
            let Some(tid) = m["id"].as_str() else { continue };
            for field in ["id", "code", "name", "label", "machine_id"] {
                if m[field]
                    .as_str()
                    .is_some_and(|v| v.eq_ignore_ascii_case(raw))
                {
                    return Ok(format!("/api/machines/{}", percent_encode_path_segment(tid)));
                }
            }
        }
    }
    Err(format!("unknown machine '{raw}' for file upload"))
}

/// Stream any file (up to 512 MiB, all Web UI MIME types) into `<pane cwd>/.lattice/attachments/`
/// on either local or remote machine using zero-copy chunked binary upload.
pub fn upload_attachment_chunked(
    runtime_dir: &Path,
    web_port: u16,
    api_prefix: &str,
    target: Option<&str>,
    cwd: Option<&str>,
    local_path: &Path,
    extract_zip: bool,
) -> Result<Value, String> {
    let meta = fs::metadata(local_path)
        .map_err(|e| format!("cannot read '{}': {e}", local_path.display()))?;
    if !meta.is_file() {
        return Err(format!("'{}' is not a regular file", local_path.display()));
    }
    let size = meta.len();
    if size > MAX_ATTACHMENT_BYTES {
        return Err(format!(
            "'{}' exceeds 512 MiB limit ({} bytes)",
            local_path.display(),
            size
        ));
    }
    let name = local_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file")
        .to_string();
    let content_type = mime_for_path(local_path);

    let mut client = KeepAliveHttpClient::new(runtime_dir, web_port);
    let start_url = format!("{api_prefix}/api/attachments/upload/start");
    let started = client.request_json(
        "POST",
        &start_url,
        &json!({
            "target": target.unwrap_or(""),
            "cwd": cwd.unwrap_or(""),
            "name": name,
            "content_type": content_type,
            "size": size,
            "extract_zip": extract_zip,
        }),
    )?;

    let upload_id = validate_safe_upload_id(
        started["upload_id"]
            .as_str()
            .ok_or_else(|| "upload start missing upload_id".to_string())?,
        "upload_id",
    )?;
    let chunk_size = (started["chunk_bytes"].as_u64().unwrap_or(DEFAULT_CHUNK_BYTES as u64) as usize)
        .clamp(64 * 1024, 2 * 1024 * 1024);

    let mut file = File::open(local_path)
        .map_err(|e| format!("cannot open '{}': {e}", local_path.display()))?;
    if !file
        .metadata()
        .map_err(|e| format!("cannot stat '{}': {e}", local_path.display()))?
        .is_file()
    {
        return Err(format!("'{}' is not a regular file", local_path.display()));
    }
    let mut buf = vec![0u8; chunk_size];
    let mut offset = 0u64;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("read error on '{}': {e}", local_path.display()))?;
        if n == 0 {
            break;
        }
        if offset.saturating_add(n as u64) > MAX_ATTACHMENT_BYTES {
            return Err(format!(
                "'{}' grew beyond 512 MiB upload limit",
                local_path.display()
            ));
        }
        let chunk_url = format!("{api_prefix}/api/attachments/upload/{upload_id}?offset={offset}");
        let resp = client.request(
            "PUT",
            &chunk_url,
            "application/octet-stream",
            &buf[..n],
            MAX_UPLOAD_HTTP_RESP_BYTES,
        )?;
        if resp.status >= 400 || resp.status == 0 {
            let _ = client.request(
                "DELETE",
                &format!("{api_prefix}/api/attachments/upload/{upload_id}"),
                "application/json",
                &[],
                MAX_UPLOAD_HTTP_RESP_BYTES,
            );
            return Err(format_http_error(
                Some(&format!("chunk upload failed at offset {offset}")),
                resp.status,
                &resp.body,
            ));
        }
        offset += n as u64;
    }

    let finish_url = format!(
        "{api_prefix}/api/attachments/upload/{upload_id}/finish{}",
        if extract_zip { "?extract_zip=1" } else { "" }
    );
    client.request_json("POST", &finish_url, &json!({}))
}

/// Stream any file (up to 512 MiB) directly into a filesystem directory on local or remote machine.
pub fn upload_fs_chunked(
    runtime_dir: &Path,
    web_port: u16,
    api_prefix: &str,
    dest_dir: &str,
    local_path: &Path,
    conflict: &str,
    extract_zip: bool,
) -> Result<Value, String> {
    let meta = fs::metadata(local_path)
        .map_err(|e| format!("cannot read '{}': {e}", local_path.display()))?;
    if !meta.is_file() {
        return Err(format!("'{}' is not a regular file", local_path.display()));
    }
    let size = meta.len();
    if size > MAX_ATTACHMENT_BYTES {
        return Err(format!(
            "'{}' exceeds 512 MiB limit ({} bytes)",
            local_path.display(),
            size
        ));
    }
    let name = local_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file")
        .to_string();
    let content_type = mime_for_path(local_path);

    let mut client = KeepAliveHttpClient::new(runtime_dir, web_port);

    // Ensure destination directory exists on local or remote machine before starting upload
    if !dest_dir.trim().is_empty() {
        let _ = client.request_json(
            "POST",
            &format!("{api_prefix}/api/fs/mkdir"),
            &json!({ "path": dest_dir, "recursive": true }),
        );
    }

    let start_url = format!("{api_prefix}/api/fs/upload/start");
    let started = client.request_json(
        "POST",
        &start_url,
        &json!({
            "dir": dest_dir,
            "name": name,
            "size": size,
            "conflict": conflict,
            "extract_zip": extract_zip,
        }),
    )?;

    let upload_id = validate_safe_upload_id(
        started["upload_id"]
            .as_str()
            .ok_or_else(|| "fs upload start missing upload_id".to_string())?,
        "upload_id",
    )?;
    let chunk_size = (started["chunk_bytes"].as_u64().unwrap_or(DEFAULT_CHUNK_BYTES as u64) as usize)
        .clamp(64 * 1024, 2 * 1024 * 1024);

    let mut file = File::open(local_path)
        .map_err(|e| format!("cannot open '{}': {e}", local_path.display()))?;
    if !file
        .metadata()
        .map_err(|e| format!("cannot stat '{}': {e}", local_path.display()))?
        .is_file()
    {
        return Err(format!("'{}' is not a regular file", local_path.display()));
    }
    let mut buf = vec![0u8; chunk_size];
    let mut offset = 0u64;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("read error on '{}': {e}", local_path.display()))?;
        if n == 0 {
            break;
        }
        if offset.saturating_add(n as u64) > MAX_ATTACHMENT_BYTES {
            return Err(format!(
                "'{}' grew beyond 512 MiB upload limit",
                local_path.display()
            ));
        }
        let chunk_url = format!("{api_prefix}/api/fs/upload/{upload_id}?offset={offset}");
        let resp = client.request(
            "PUT",
            &chunk_url,
            "application/octet-stream",
            &buf[..n],
            MAX_UPLOAD_HTTP_RESP_BYTES,
        )?;
        if resp.status >= 400 || resp.status == 0 {
            let _ = client.request(
                "DELETE",
                &format!("{api_prefix}/api/fs/upload/{upload_id}"),
                "application/json",
                &[],
                MAX_UPLOAD_HTTP_RESP_BYTES,
            );
            return Err(format_http_error(
                Some(&format!("fs chunk upload failed at offset {offset}")),
                resp.status,
                &resp.body,
            ));
        }
        offset += n as u64;
    }

    let finish_url = format!("{api_prefix}/api/fs/upload/{upload_id}/finish");
    let mut out = client.request_json("POST", &finish_url, &json!({}))?;
    if out.get("path").and_then(|v| v.as_str()).is_none()
        && let Some(ep) = out["entry"]["path"].as_str().or_else(|| out["dir"].as_str())
    {
        out["path"] = Value::String(ep.to_string());
    }
    if out.get("bytes").and_then(|v| v.as_u64()).is_none() {
        let bytes = out["size"]
            .as_u64()
            .or_else(|| out["entry"]["size"].as_u64())
            .unwrap_or(size);
        out["bytes"] = json!(bytes);
    }
    if out.get("content_type").and_then(|v| v.as_str()).is_none() {
        out["content_type"] = Value::String(content_type.to_string());
    }
    Ok(out)
}

/// Download any file from local or remote machine via `/api/fs/download`.
pub fn download_fs_file(
    runtime_dir: &Path,
    web_port: u16,
    api_prefix: &str,
    remote_path: &str,
    local_dest: &Path,
) -> Result<Value, String> {
    let url = format!(
        "{api_prefix}/api/fs/download?path={}",
        percent_encode_query(remote_path)
    );
    let resp = http_request_capped(
        runtime_dir,
        web_port,
        "GET",
        &url,
        "application/octet-stream",
        &[],
        MAX_DOWNLOAD_HTTP_RESP_BYTES,
    )?;
    if resp.status >= 400 || resp.status == 0 {
        return Err(format_http_error(
            Some("download failed"),
            resp.status,
            &resp.body,
        ));
    }
    if let Some(parent) = local_dest.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(meta) = fs::symlink_metadata(local_dest)
        && meta.file_type().is_symlink()
    {
        return Err(format!(
            "refusing to overwrite symlink '{}'",
            local_dest.display()
        ));
    }
    let parent = local_dest.parent().unwrap_or_else(|| Path::new("."));
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = parent.join(format!(
        ".lattice-dl-{}-{nonce}.tmp",
        std::process::id()
    ));
    {
        let mut f = lattice_core::platform::open_private_new(&tmp)
            .map_err(|e| format!("failed to create temp file for '{}': {e}", local_dest.display()))?;
        if let Err(e) = f.write_all(&resp.body) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("failed to write '{}': {e}", local_dest.display()));
        }
    }
    #[cfg(windows)]
    let _ = fs::remove_file(local_dest);
    fs::rename(&tmp, local_dest).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("failed to move downloaded file to '{}': {e}", local_dest.display())
    })?;
    Ok(json!({
        "ok": true,
        "remote_path": remote_path,
        "local_path": local_dest.display().to_string(),
        "bytes": resp.body.len(),
    }))
}

/// Split an explicit machine prefix from `m<id>:w:t:p` or `<target>@<machine>`.
pub fn split_target_machine(raw: &str) -> (Option<String>, String) {
    let s = raw.trim();
    if let Some(at) = s.rfind('@')
        && at > 0
        && at + 1 < s.len()
    {
        return (Some(s[at + 1..].to_string()), s[..at].to_string());
    }
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() == 4 {
        return (
            Some(parts[0].to_string()),
            format!("{}:{}:{}", parts[1], parts[2], parts[3]),
        );
    }
    (None, s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mime_lookup_covers_all_webui_media_and_document_types() {
        assert_eq!(mime_for_path(Path::new("shot.png")), "image/png");
        assert_eq!(mime_for_path(Path::new("clip.mp4")), "video/mp4");
        assert_eq!(mime_for_path(Path::new("voice.opus")), "audio/opus");
        assert_eq!(mime_for_path(Path::new("spec.pdf")), "application/pdf");
        assert_eq!(mime_for_path(Path::new("deck.pptx")), "application/vnd.openxmlformats-officedocument.presentationml.presentation");
        assert_eq!(mime_for_path(Path::new("data.parquet")), "application/vnd.apache.parquet");
        assert_eq!(mime_for_path(Path::new("bundle.7z")), "application/x-7z-compressed");
        assert_eq!(mime_for_path(Path::new("unknown.xyz")), "application/octet-stream");
    }

    #[test]
    fn split_target_machine_handles_immutable_mwtp_and_at_syntax() {
        assert_eq!(
            split_target_machine("m7k2:w4a9:t8x1:p5q2"),
            (Some("m7k2".into()), "w4a9:t8x1:p5q2".into())
        );
        assert_eq!(
            split_target_machine("reviewer@m3x9"),
            (Some("m3x9".into()), "reviewer".into())
        );
        assert_eq!(
            split_target_machine("w4a9:t8x1:p5q2"),
            (None, "w4a9:t8x1:p5q2".into())
        );
    }

    #[test]
    fn web_stream_tls_roundtrips_json_and_fails_closed() {
        use std::net::TcpListener;

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "lattice-upload-mtls-{}-{nonce}",
            std::process::id()
        ));
        let tls_dir = root.join("tls");
        let rt_dir = root.join("run");
        fs::create_dir_all(&rt_dir).unwrap();

        lattice_ipc::x509::init_pki_dir(
            &tls_dir,
            "upload-test",
            365,
            90,
            lattice_ipc::x509::KeyAlg::P256,
            true,
        )
        .unwrap();
        let (ca, cert, key) =
            lattice_ipc::tls::load_server_pem_triplet(Some(&tls_dir), "ui").unwrap();
        let srv_cfg = lattice_ipc::tls::build_mtls_server_config(&ca, &cert, &key).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mtls_port = listener.local_addr().unwrap().port();

        let srv_cfg_c = srv_cfg.clone();
        let server_thread = std::thread::spawn(move || {
            for idx in 0..2 {
                let (tcp, _) = listener.accept().unwrap();
                let conn = rustls::ServerConnection::new(srv_cfg_c.clone()).unwrap();
                let mut tls = rustls::StreamOwned::new(conn, tcp);
                let mut req_buf = [0u8; 2048];
                let _ = tls.read(&mut req_buf).unwrap();
                if idx == 0 {
                    let body = r#"{"ok":true,"transport":"tls13-mtls"}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    tls.write_all(resp.as_bytes()).unwrap();
                } else {
                    let chunk1 = r#"{"ok":true,"#;
                    let chunk2 = r#""chunked":true}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{chunk1}\r\n{:x}\r\n{chunk2}\r\n0\r\n\r\n",
                        chunk1.len(),
                        chunk2.len()
                    );
                    tls.write_all(resp.as_bytes()).unwrap();
                }
                tls.flush().unwrap();
                tls.conn.send_close_notify();
                let _ = tls.flush();
            }
        });

        let disc = lattice_ipc::tls::MtlsDiscovery {
            version: 1,
            enabled: true,
            required: true,
            pqc_required: false,
            min_tls_version: "TLSv1.3".into(),
            bind: "127.0.0.1".into(),
            control_tls_port: 14001,
            pty_tls_port: 14002,
            web_mtls_port: Some(mtls_port),
            unix_sockets_enabled: false,
            ca_fingerprint_sha256: "ca".into(),
            daemon_cert_fingerprint_sha256: "daemon".into(),
            daemon_cert_not_after: "2099-01-01T00:00:00Z".into(),
            pid: std::process::id(),
            updated_at: "2026-01-01T00:00:00Z".into(),
        };
        lattice_ipc::tls::write_mtls_discovery(&rt_dir, &disc).unwrap();

        // 1. Standard Content-Length JSON response over WebStream::Tls
        let (stream1, port1) =
            connect_web_api_with(&rt_dir, 3478, true, true, Some(&tls_dir)).unwrap();
        assert_eq!(port1, mtls_port);
        assert!(matches!(stream1, WebStream::Tls(_)));
        let resp1 = http_request_on_stream(
            stream1,
            port1,
            "GET",
            "/api/machines",
            "application/json",
            &[],
            MAX_UPLOAD_HTTP_RESP_BYTES,
        )
        .unwrap();
        assert_eq!(resp1.status, 200);
        let parsed1: Value = serde_json::from_slice(&resp1.body).unwrap();
        assert_eq!(parsed1["transport"], json!("tls13-mtls"));

        // 2. Chunked Transfer-Encoding JSON response over WebStream::Tls
        let (stream2, port2) =
            connect_web_api_with(&rt_dir, 3478, false, false, Some(&tls_dir)).unwrap();
        assert_eq!(port2, mtls_port);
        assert!(matches!(stream2, WebStream::Tls(_)));
        let resp2 = http_request_on_stream(
            stream2,
            port2,
            "GET",
            "/api/machines",
            "application/json",
            &[],
            MAX_UPLOAD_HTTP_RESP_BYTES,
        )
        .unwrap();
        assert_eq!(resp2.status, 200);
        let parsed2: Value = serde_json::from_slice(&resp2.body).unwrap();
        assert_eq!(parsed2["chunked"], json!(true));

        server_thread.join().unwrap();

        // 3. Fail closed when required=true and web_mtls_port is missing
        let bad_disc = lattice_ipc::tls::MtlsDiscovery {
            web_mtls_port: None,
            ..disc
        };
        lattice_ipc::tls::write_mtls_discovery(&rt_dir, &bad_disc).unwrap();
        let err = connect_web_api_with(&rt_dir, 3478, true, true, Some(&tls_dir));
        assert!(err.is_err(), "required mTLS without web_mtls_port must fail closed");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn keep_alive_http_client_reuses_tls_conn_and_retries_stale_eof() {
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "lattice-upload-keepalive-{}-{nonce}",
            std::process::id()
        ));
        let tls_dir = root.join("tls");
        let rt_dir = root.join("run");
        fs::create_dir_all(&rt_dir).unwrap();

        lattice_ipc::x509::init_pki_dir(
            &tls_dir,
            "upload-ka-test",
            365,
            90,
            lattice_ipc::x509::KeyAlg::P256,
            true,
        )
        .unwrap();
        let (ca, cert, key) =
            lattice_ipc::tls::load_server_pem_triplet(Some(&tls_dir), "ui").unwrap();
        let srv_cfg = lattice_ipc::tls::build_mtls_server_config(&ca, &cert, &key).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mtls_port = listener.local_addr().unwrap().port();
        let accepted_conns = Arc::new(AtomicUsize::new(0));
        let accepted_c = Arc::clone(&accepted_conns);

        let srv_cfg_c = srv_cfg.clone();
        let server_thread = std::thread::spawn(move || {
            let read_http_req = |tls: &mut rustls::StreamOwned<rustls::ServerConnection, TcpStream>| {
                let mut req_buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut header_end: Option<usize> = None;
                let mut content_len: usize = 0;
                loop {
                    let n = tls.read(&mut tmp).unwrap();
                    assert!(n > 0, "unexpected EOF while reading test HTTP request");
                    req_buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none()
                        && let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let hdrs = String::from_utf8_lossy(&req_buf[..pos]);
                        for line in hdrs.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse::<usize>().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && req_buf.len() >= end + content_len
                    {
                        break;
                    }
                }
            };

            // Connection 1: serves 2 keep-alive requests (Content-Length + chunked), then closes to simulate stale EOF
            {
                let (tcp, _) = listener.accept().unwrap();
                accepted_c.fetch_add(1, Ordering::SeqCst);
                let conn = rustls::ServerConnection::new(srv_cfg_c.clone()).unwrap();
                let mut tls = rustls::StreamOwned::new(conn, tcp);

                read_http_req(&mut tls);
                let b1 = r#"{"ok":true,"seq":1}"#;
                let r1 = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{b1}",
                    b1.len()
                );
                tls.write_all(r1.as_bytes()).unwrap();
                tls.flush().unwrap();

                read_http_req(&mut tls);
                let c1 = r#"{"ok":true,"#;
                let c2 = r#""seq":2}"#;
                let r2 = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: keep-alive\r\n\r\n{:x}\r\n{c1}\r\n{:x}\r\n{c2}\r\n0\r\n\r\n",
                    c1.len(),
                    c2.len()
                );
                tls.write_all(r2.as_bytes()).unwrap();
                tls.flush().unwrap();

                // Close without sending Connection: close -> client sees stale EOF on request 3 and retries transparently!
                tls.conn.send_close_notify();
                let _ = tls.flush();
            }

            // Connection 2: serves retried request 3
            {
                let (tcp, _) = listener.accept().unwrap();
                accepted_c.fetch_add(1, Ordering::SeqCst);
                let conn = rustls::ServerConnection::new(srv_cfg_c).unwrap();
                let mut tls = rustls::StreamOwned::new(conn, tcp);
                read_http_req(&mut tls);
                let b3 = r#"{"ok":true,"seq":3}"#;
                let r3 = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b3}",
                    b3.len()
                );
                tls.write_all(r3.as_bytes()).unwrap();
                tls.flush().unwrap();
            }
        });

        let disc = lattice_ipc::tls::MtlsDiscovery {
            version: 1,
            enabled: true,
            required: true,
            pqc_required: false,
            min_tls_version: "TLSv1.3".into(),
            bind: "127.0.0.1".into(),
            control_tls_port: 14001,
            pty_tls_port: 14002,
            web_mtls_port: Some(mtls_port),
            unix_sockets_enabled: false,
            ca_fingerprint_sha256: "ca".into(),
            daemon_cert_fingerprint_sha256: "daemon".into(),
            daemon_cert_not_after: "2099-01-01T00:00:00Z".into(),
            pid: std::process::id(),
            updated_at: "2026-01-01T00:00:00Z".into(),
        };
        lattice_ipc::tls::write_mtls_discovery(&rt_dir, &disc).unwrap();

        let mut client =
            KeepAliveHttpClient::with_mtls_context(&rt_dir, 3478, true, true, Some(&tls_dir));
        let r1 = client
            .request_json("PUT", "/api/attachments/upload/u1?offset=0", &json!({"a": 1}))
            .unwrap();
        assert_eq!(r1["seq"], json!(1));
        assert_eq!(accepted_conns.load(Ordering::SeqCst), 1);

        let r2 = client
            .request_json("PUT", "/api/attachments/upload/u1?offset=10", &json!({"a": 2}))
            .unwrap();
        assert_eq!(r2["seq"], json!(2));
        // Still reused connection #1!
        assert_eq!(accepted_conns.load(Ordering::SeqCst), 1);

        let r3 = client
            .request_json("PUT", "/api/attachments/upload/u1?offset=20", &json!({"a": 3}))
            .unwrap();
        assert_eq!(r3["seq"], json!(3));
        // Transparently reconnected once on stale EOF!
        assert_eq!(accepted_conns.load(Ordering::SeqCst), 2);

        server_thread.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn upload_optional_mtls_falls_back_to_primary_and_required_fails_closed() {
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "lattice-upload-mtls-fallback-{}-{nonce}",
            std::process::id()
        ));
        let pki_a = root.join("pki-a");
        let pki_b = root.join("pki-b");
        let rt_dir = root.join("run");
        fs::create_dir_all(&rt_dir).unwrap();

        lattice_ipc::x509::init_pki_dir(
            &pki_a,
            "upload-fb-a",
            365,
            90,
            lattice_ipc::x509::KeyAlg::P256,
            true,
        )
        .unwrap();
        lattice_ipc::x509::init_pki_dir(
            &pki_b,
            "upload-fb-b",
            365,
            90,
            lattice_ipc::x509::KeyAlg::P256,
            true,
        )
        .unwrap();

        let (ca_a, cert_a, key_a) =
            lattice_ipc::tls::load_server_pem_triplet(Some(&pki_a), "ui").unwrap();
        let srv_cfg_a = lattice_ipc::tls::build_mtls_server_config(&ca_a, &cert_a, &key_a).unwrap();

        // Live mTLS server presenting CA A (will reject CLI using CA B)
        let bad_tls_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let bad_tls_port = bad_tls_listener.local_addr().unwrap().port();
        let bad_tls_thread = std::thread::spawn(move || {
            for _ in 0..4 {
                if let Ok((tcp, _)) = bad_tls_listener.accept() {
                    let conn = rustls::ServerConnection::new(srv_cfg_a.clone()).unwrap();
                    let mut tls = rustls::StreamOwned::new(conn, tcp);
                    let _ = tls.conn.complete_io(&mut tls.sock);
                }
            }
        });

        // Primary plaintext HTTP server on primary_port
        let primary_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let primary_port = primary_listener.local_addr().unwrap().port();
        let primary_hits = Arc::new(AtomicUsize::new(0));
        let hits_c = Arc::clone(&primary_hits);
        let primary_thread = std::thread::spawn(move || {
            for _ in 0..2 {
                if let Ok((mut sock, _)) = primary_listener.accept() {
                    hits_c.fetch_add(1, Ordering::SeqCst);
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf);
                    let body = r#"{"ok":true,"transport":"primary"}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes());
                    let _ = sock.flush();
                }
            }
        });

        // 1. Optional mTLS (required: false) -> both connect_web_api_with & KeepAliveHttpClient safely fall back!
        let opt_disc = lattice_ipc::tls::MtlsDiscovery {
            version: 1,
            enabled: true,
            required: false,
            pqc_required: false,
            min_tls_version: "TLSv1.3".into(),
            bind: "127.0.0.1".into(),
            control_tls_port: 14001,
            pty_tls_port: 14002,
            web_mtls_port: Some(bad_tls_port),
            unix_sockets_enabled: true,
            ca_fingerprint_sha256: "ca".into(),
            daemon_cert_fingerprint_sha256: "daemon".into(),
            daemon_cert_not_after: "2099-01-01T00:00:00Z".into(),
            pid: std::process::id(),
            updated_at: "2026-01-01T00:00:00Z".into(),
        };
        lattice_ipc::tls::write_mtls_discovery(&rt_dir, &opt_disc).unwrap();

        let (stream, used_port) =
            connect_web_api_with(&rt_dir, primary_port, true, false, Some(&pki_b))
                .expect("optional mTLS connect_web_api_with must safely fall back");
        assert_eq!(used_port, primary_port);
        assert!(matches!(stream, WebStream::Tcp(_)));
        let resp = http_request_on_stream(
            stream,
            used_port,
            "GET",
            "/api/health",
            "application/json",
            &[],
            MAX_UPLOAD_HTTP_RESP_BYTES,
        )
        .unwrap();
        assert_eq!(resp.status, 200);

        let mut ka_opt =
            KeepAliveHttpClient::with_mtls_context(&rt_dir, primary_port, true, false, Some(&pki_b));
        let ka_resp = ka_opt
            .request_json("POST", "/api/attachments/upload/u1", &json!({"ok": true}))
            .expect("optional mTLS KeepAliveHttpClient must safely fall back");
        assert_eq!(ka_resp["transport"], json!("primary"));
        assert_eq!(primary_hits.load(Ordering::SeqCst), 2);

        // 2. Required mTLS (required: true) -> both MUST FAIL CLOSED and NEVER hit primary_port!
        let req_disc = lattice_ipc::tls::MtlsDiscovery {
            required: true,
            ..opt_disc
        };
        lattice_ipc::tls::write_mtls_discovery(&rt_dir, &req_disc).unwrap();

        assert!(
            connect_web_api_with(&rt_dir, primary_port, true, true, Some(&pki_b)).is_err(),
            "required mTLS connect_web_api_with must fail closed"
        );
        let mut ka_req =
            KeepAliveHttpClient::with_mtls_context(&rt_dir, primary_port, true, true, Some(&pki_b));
        assert!(
            ka_req
                .request_json("POST", "/api/attachments/upload/u2", &json!({"ok": true}))
                .is_err(),
            "required mTLS KeepAliveHttpClient must fail closed"
        );
        assert_eq!(
            primary_hits.load(Ordering::SeqCst),
            2,
            "fail-closed mTLS must never contact primary HTTP server"
        );

        primary_thread.join().unwrap();
        bad_tls_thread.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn format_http_error_preserves_403_policy_message_and_key() {
        let body = br#"{"error":"Blocked by Mesh RBAC policy: files_upload=off","policy_key":"files_upload"}"#;
        let msg = format_http_error(None, 403, body);
        assert!(msg.contains("HTTP 403"));
        assert!(msg.contains("files_upload=off"));

        let dl_body = br#"{"error":"Download denied by policy","policy_key":"files_download"}"#;
        let dl_msg = format_http_error(Some("download failed"), 403, dl_body);
        assert!(dl_msg.contains("HTTP 403"));
        assert!(dl_msg.contains("Download denied by policy"));
        assert!(dl_msg.contains("policy_key=files_download"));
    }

    #[test]
    fn decode_chunked_body_rejects_truncation_and_missing_terminator() {
        assert_eq!(
            decode_chunked_body(b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n", 1024).unwrap(),
            b"hello world"
        );
        // With trailer before final CRLF
        assert_eq!(
            decode_chunked_body(b"2\r\nok\r\n0\r\nX-Checksum: abc\r\n\r\n", 1024).unwrap(),
            b"ok"
        );
        // Missing terminating 0\r\n\r\n chunk
        assert!(decode_chunked_body(b"5\r\nhello\r\n", 1024).is_err());
        // Truncated 0\r\n without final \r\n
        assert!(decode_chunked_body(b"5\r\nhello\r\n0\r\n", 1024).is_err());
        // Truncated chunk payload
        assert!(decode_chunked_body(b"5\r\nhel", 1024).is_err());
        // Missing trailing CRLF after chunk payload
        assert!(decode_chunked_body(b"5\r\nhello0\r\n\r\n", 1024).is_err());
        // Empty input without 0\r\n\r\n
        assert!(decode_chunked_body(b"", 1024).is_err());
    }

    #[test]
    fn http_request_on_stream_rejects_truncated_content_length_and_chunked() {
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            // 1. Truncated Content-Length (declares 100 bytes, sends only 5)
            {
                let (mut s, _) = listener.accept().unwrap();
                let mut req = [0u8; 1024];
                let _ = s.read(&mut req);
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nhello",
                );
                let _ = s.flush();
            }
            // 2. Truncated chunked encoding (missing 0\r\n\r\n)
            {
                let (mut s, _) = listener.accept().unwrap();
                let mut req = [0u8; 1024];
                let _ = s.read(&mut req);
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n",
                );
                let _ = s.flush();
            }
            // 3. Complete Content-Length succeeds
            {
                let (mut s, _) = listener.accept().unwrap();
                let mut req = [0u8; 1024];
                let _ = s.read(&mut req);
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
                );
                let _ = s.flush();
            }
        });

        let s1 = WebStream::Tcp(TcpStream::connect(("127.0.0.1", port)).unwrap());
        let err1 = http_request_on_stream(
            s1,
            port,
            "GET",
            "/api/fs/download?path=a",
            "application/octet-stream",
            &[],
            MAX_DOWNLOAD_HTTP_RESP_BYTES,
        )
        .err()
        .expect("truncated Content-Length must fail loudly");
        assert!(err1.contains("truncated"), "unexpected error: {err1}");

        let s2 = WebStream::Tcp(TcpStream::connect(("127.0.0.1", port)).unwrap());
        let err2 = http_request_on_stream(
            s2,
            port,
            "GET",
            "/api/fs/download?path=b",
            "application/octet-stream",
            &[],
            MAX_DOWNLOAD_HTTP_RESP_BYTES,
        )
        .err()
        .expect("truncated chunked transfer must fail loudly");
        assert!(err2.contains("truncated"), "unexpected error: {err2}");

        let s3 = WebStream::Tcp(TcpStream::connect(("127.0.0.1", port)).unwrap());
        let ok = http_request_on_stream(
            s3,
            port,
            "GET",
            "/api/fs/download?path=c",
            "application/octet-stream",
            &[],
            MAX_DOWNLOAD_HTTP_RESP_BYTES,
        )
        .unwrap();
        assert_eq!(ok.status, 200);
        assert_eq!(ok.body, b"hello");

        srv.join().unwrap();
    }
}
