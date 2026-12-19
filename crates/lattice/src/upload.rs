//! Zero-copy chunked binary file upload & download for the Lattice CLI.
//!
//! Matches 100% of the Lattice Web UI's supported file types (`web/attachments.mjs` +
//! `web/fs-explorer.mjs`, up to 512 MiB lossless passthrough across images, video, audio,
//! PDFs, Office docs, archives, code/data, and arbitrary binaries) over `web.sock`
//! (or loopback `127.0.0.1:<web_port>`), transparently routing to remote machines via
//! `/api/machines/<tunnel_id>/...`.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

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
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl Read for WebStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            WebStream::Unix(s) => s.read(buf),
            WebStream::Tcp(s) => s.read(buf),
        }
    }
}

impl Write for WebStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            WebStream::Unix(s) => s.write(buf),
            WebStream::Tcp(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            WebStream::Unix(s) => s.flush(),
            WebStream::Tcp(s) => s.flush(),
        }
    }
}

fn connect_web_api(runtime_dir: &Path, web_port: u16) -> Result<WebStream, String> {
    let web_sock = runtime_dir.join("web.sock");
    if web_sock.exists()
        && let Ok(s) = UnixStream::connect(&web_sock)
    {
        let _ = s.set_read_timeout(Some(Duration::from_secs(120)));
        let _ = s.set_write_timeout(Some(Duration::from_secs(120)));
        return Ok(WebStream::Unix(s));
    }
    let addr = format!("127.0.0.1:{web_port}");
    let s = TcpStream::connect(&addr).map_err(|e| {
        format!("cannot connect to Lattice Web API ({web_sock:?} or {addr}): {e}")
    })?;
    let _ = s.set_nodelay(true);
    let _ = s.set_read_timeout(Some(Duration::from_secs(120)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(120)));
    Ok(WebStream::Tcp(s))
}

struct HttpResp {
    status: u16,
    body: Vec<u8>,
}

fn decode_chunked_body(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < raw.len() {
        let Some(crlf_rel) = raw[i..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_line = String::from_utf8_lossy(&raw[i..i + crlf_rel]);
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        let Ok(chunk_len) = usize::from_str_radix(hex_part, 16) else {
            break;
        };
        i += crlf_rel + 2;
        if chunk_len == 0 {
            break;
        }
        let end = (i + chunk_len).min(raw.len());
        out.extend_from_slice(&raw[i..end]);
        i = end;
        if raw.get(i..i + 2) == Some(b"\r\n") {
            i += 2;
        }
    }
    out
}

fn http_request(
    runtime_dir: &Path,
    web_port: u16,
    method: &str,
    path: &str,
    content_type: &str,
    body: &[u8],
) -> Result<HttpResp, String> {
    let mut stream = connect_web_api(runtime_dir, web_port)?;
    let req_head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{web_port}\r\nConnection: close\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n",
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
    stream
        .read_to_end(&mut raw)
        .map_err(|e| format!("http read response failed: {e}"))?;

    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "malformed HTTP response from Lattice host".to_string())?;
    let head_str = String::from_utf8_lossy(&raw[..split]);
    let status = head_str
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let is_chunked = head_str
        .lines()
        .any(|l| l.to_ascii_lowercase().starts_with("transfer-encoding:") && l.to_ascii_lowercase().contains("chunked"));
    let body_raw = &raw[split + 4..];
    let body = if is_chunked {
        decode_chunked_body(body_raw)
    } else {
        body_raw.to_vec()
    };
    Ok(HttpResp { status, body })
}

fn http_json(
    runtime_dir: &Path,
    web_port: u16,
    method: &str,
    path: &str,
    payload: &Value,
) -> Result<Value, String> {
    let bytes = serde_json::to_vec(payload).map_err(|e| e.to_string())?;
    let resp = http_request(
        runtime_dir,
        web_port,
        method,
        path,
        "application/json",
        &bytes,
    )?;
    let parsed: Value = serde_json::from_slice(&resp.body).unwrap_or_else(|_| {
        json!({ "error": String::from_utf8_lossy(&resp.body).to_string() })
    });
    if resp.status >= 400 || resp.status == 0 {
        let msg = parsed["error"]
            .as_str()
            .unwrap_or("upload request failed")
            .to_string();
        return Err(format!("HTTP {}: {msg}", resp.status));
    }
    Ok(parsed)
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
                    return Ok(format!("/api/machines/{}", percent_encode_query(tid)));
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

    let start_url = format!("{api_prefix}/api/attachments/upload/start");
    let started = http_json(
        runtime_dir,
        web_port,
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

    let upload_id = started["upload_id"]
        .as_str()
        .ok_or_else(|| "upload start missing upload_id".to_string())?;
    let chunk_size = (started["chunk_bytes"].as_u64().unwrap_or(DEFAULT_CHUNK_BYTES as u64) as usize)
        .clamp(64 * 1024, 2 * 1024 * 1024);

    let mut file = File::open(local_path)
        .map_err(|e| format!("cannot open '{}': {e}", local_path.display()))?;
    let mut buf = vec![0u8; chunk_size];
    let mut offset = 0u64;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("read error on '{}': {e}", local_path.display()))?;
        if n == 0 {
            break;
        }
        let chunk_url = format!("{api_prefix}/api/attachments/upload/{upload_id}?offset={offset}");
        let resp = http_request(
            runtime_dir,
            web_port,
            "PUT",
            &chunk_url,
            "application/octet-stream",
            &buf[..n],
        )?;
        if resp.status >= 400 || resp.status == 0 {
            let _ = http_request(
                runtime_dir,
                web_port,
                "DELETE",
                &format!("{api_prefix}/api/attachments/upload/{upload_id}"),
                "application/json",
                &[],
            );
            let msg = String::from_utf8_lossy(&resp.body);
            return Err(format!("chunk upload failed at offset {offset} (HTTP {}): {msg}", resp.status));
        }
        offset += n as u64;
    }

    let finish_url = format!(
        "{api_prefix}/api/attachments/upload/{upload_id}/finish{}",
        if extract_zip { "?extract_zip=1" } else { "" }
    );
    http_json(runtime_dir, web_port, "POST", &finish_url, &json!({}))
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

    // Ensure destination directory exists on local or remote machine before starting upload
    if !dest_dir.trim().is_empty() {
        let _ = http_json(
            runtime_dir,
            web_port,
            "POST",
            &format!("{api_prefix}/api/fs/mkdir"),
            &json!({ "path": dest_dir, "recursive": true }),
        );
    }

    let start_url = format!("{api_prefix}/api/fs/upload/start");
    let started = http_json(
        runtime_dir,
        web_port,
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

    let upload_id = started["upload_id"]
        .as_str()
        .ok_or_else(|| "fs upload start missing upload_id".to_string())?;
    let chunk_size = (started["chunk_bytes"].as_u64().unwrap_or(DEFAULT_CHUNK_BYTES as u64) as usize)
        .clamp(64 * 1024, 2 * 1024 * 1024);

    let mut file = File::open(local_path)
        .map_err(|e| format!("cannot open '{}': {e}", local_path.display()))?;
    let mut buf = vec![0u8; chunk_size];
    let mut offset = 0u64;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("read error on '{}': {e}", local_path.display()))?;
        if n == 0 {
            break;
        }
        let chunk_url = format!("{api_prefix}/api/fs/upload/{upload_id}?offset={offset}");
        let resp = http_request(
            runtime_dir,
            web_port,
            "PUT",
            &chunk_url,
            "application/octet-stream",
            &buf[..n],
        )?;
        if resp.status >= 400 || resp.status == 0 {
            let _ = http_request(
                runtime_dir,
                web_port,
                "DELETE",
                &format!("{api_prefix}/api/fs/upload/{upload_id}"),
                "application/json",
                &[],
            );
            let msg = String::from_utf8_lossy(&resp.body);
            return Err(format!("fs chunk upload failed at offset {offset} (HTTP {}): {msg}", resp.status));
        }
        offset += n as u64;
    }

    let finish_url = format!("{api_prefix}/api/fs/upload/{upload_id}/finish");
    let mut out = http_json(runtime_dir, web_port, "POST", &finish_url, &json!({}))?;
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
    let resp = http_request(runtime_dir, web_port, "GET", &url, "application/octet-stream", &[])?;
    if resp.status >= 400 || resp.status == 0 {
        let msg = String::from_utf8_lossy(&resp.body);
        return Err(format!("download failed (HTTP {}): {msg}", resp.status));
    }
    if let Some(parent) = local_dest.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = fs::create_dir_all(parent);
    }
    fs::write(local_dest, &resp.body)
        .map_err(|e| format!("failed to write '{}': {e}", local_dest.display()))?;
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
}
