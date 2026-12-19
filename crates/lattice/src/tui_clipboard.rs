use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Maximum OSC 52 payload size (100 KiB, matching Ovis / xterm.js safe ceiling).
pub const MAX_OSC52_BYTES: usize = 100 * 1024;
/// Maximum clipboard image size we will stage/upload (16 MiB).
pub const MAX_CLIPBOARD_IMAGE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardContent {
    Image { mime: String, bytes: Vec<u8> },
    Text(String),
    Empty,
}

/// Coordinates brief, race-free handoff of stdin between the crossterm input thread
/// and terminal-protocol clipboard queries (`OSC 5522` / `OSC 52` read).
#[derive(Clone, Default)]
pub struct InputPauseHandle {
    pub pause_requested: Arc<AtomicBool>,
    pub reader_parked: Arc<AtomicBool>,
}

impl InputPauseHandle {
    pub fn new() -> Self {
        Self::default()
    }

    /// Ask the crossterm reader thread to park and wait briefly until it acknowledges.
    pub fn pause(&self, max_wait: Duration) -> bool {
        self.pause_requested.store(true, Ordering::Release);
        let deadline = Instant::now() + max_wait;
        while Instant::now() < deadline {
            if self.reader_parked.load(Ordering::Acquire) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        self.reader_parked.load(Ordering::Acquire)
    }

    pub fn resume(&self) {
        self.pause_requested.store(false, Ordering::Release);
    }
}

pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub fn base64_decode(input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut val: u32 = 0;
    let mut bits: i32 = -8;
    for &b in input {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            break;
        }
        let d = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a' + 26) as u32,
            b'0'..=b'9' => (b - b'0' + 52) as u32,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        val = (val << 6) | d;
        bits += 6;
        if bits >= 0 {
            out.push(((val >> bits) & 0xff) as u8);
            bits -= 8;
        }
    }
    Some(out)
}

pub fn is_ssh_session() -> bool {
    env::var_os("SSH_CONNECTION").is_some()
        || env::var_os("SSH_CLIENT").is_some()
        || env::var_os("SSH_TTY").is_some()
}

pub fn is_in_tmux() -> bool {
    env::var_os("TMUX").is_some_and(|v| !v.is_empty())
}

pub fn supports_kitty_osc5522() -> bool {
    let term = env::var("TERM").unwrap_or_default().to_ascii_lowercase();
    let prog = env::var("TERM_PROGRAM")
        .unwrap_or_default()
        .to_ascii_lowercase();
    term.contains("ghostty")
        || term.contains("kitty")
        || prog.contains("ghostty")
        || prog.contains("kitty")
        || env::var_os("KITTY_WINDOW_ID").is_some()
        || env::var_os("GHOSTTY_RESOURCES_DIR").is_some()
}

pub fn has_local_gui_display() -> bool {
    if cfg!(target_os = "macos") {
        return !is_ssh_session();
    }
    if env::var_os("WSL_DISTRO_NAME").is_some() {
        return true;
    }
    if is_ssh_session() {
        return false;
    }
    env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
        || env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
}

/// Format an OSC 52 write sequence (with automatic tmux DCS passthrough when inside tmux).
pub fn format_osc52_write(text: &str, in_tmux: bool) -> Result<String, &'static str> {
    if text.len() > MAX_OSC52_BYTES {
        return Err("selection exceeds clipboard limit");
    }
    let encoded = base64_encode(text.as_bytes());
    if in_tmux {
        Ok(format!("\x1bPtmux;\x1b\x1b]52;c;{encoded}\x07\x1b\\"))
    } else {
        Ok(format!("\x1b]52;c;{encoded}\x07"))
    }
}

/// Copy text to the user's clipboard:
/// 1. Always emits OSC 52 (with tmux DCS passthrough when nested) — works over SSH,
///    mosh, Ghostty, Kitty, WezTerm, iTerm2, Windows Terminal, and Electron/Ovis.
/// 2. Mirrors asynchronously in a detached thread to native OS clipboard when a local
///    GUI display is reachable (never blocks the TUI event loop on xclip!).
pub fn write_clipboard(text: &str) -> Result<(), &'static str> {
    let seq = format_osc52_write(text, is_in_tmux())?;
    let _ = io::stdout().write_all(seq.as_bytes());
    let _ = io::stdout().flush();

    if has_local_gui_display() {
        let owned = text.to_string();
        std::thread::spawn(move || {
            mirror_to_native_os_clipboard(&owned);
        });
    }
    Ok(())
}

fn mirror_to_native_os_clipboard(text: &str) {
    let candidates: Vec<(&str, &[&str])> = if cfg!(target_os = "macos") {
        vec![("pbcopy", &[])]
    } else if env::var_os("WSL_DISTRO_NAME").is_some() {
        vec![("clip.exe", &[])]
    } else if env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty()) {
        vec![("wl-copy", &[])]
    } else if env::var_os("DISPLAY").is_some_and(|v| !v.is_empty()) {
        vec![
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ]
    } else {
        Vec::new()
    };

    for (cmd, args) in candidates {
        if let Ok(mut child) = Command::new(cmd)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            // Wait up to 350ms so a dead X11 server or forked xclip never leaks/hangs
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(350) {
                if let Ok(Some(_)) = child.try_wait() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            break;
        }
    }
}

/// Run a command with a strict wall-clock timeout and bounded stdout capture.
fn run_cmd_bounded(cmd: &str, args: &[&str], timeout: Duration, max_bytes: usize) -> Option<Vec<u8>> {
    let mut child = Command::new(cmd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        while let Ok(n) = stdout.read(&mut chunk) {
            if n == 0 {
                break;
            }
            let avail = max_bytes.saturating_sub(buf.len());
            if avail == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n.min(avail)]);
        }
        let _ = tx.send(buf);
    });

    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            if !status.success() {
                return None;
            }
            return rx.recv_timeout(Duration::from_millis(100)).ok();
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(8));
    }
}

fn read_local_gui_clipboard() -> ClipboardContent {
    if !has_local_gui_display() {
        return ClipboardContent::Empty;
    }

    // 1. Wayland (wl-paste)
    if env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty()) {
        if let Some(types_raw) =
            run_cmd_bounded("wl-paste", &["--list-types"], Duration::from_millis(250), 8192)
            && let Ok(types) = std::str::from_utf8(&types_raw)
        {
            for mime in ["image/png", "image/jpeg", "image/webp", "image/gif"] {
                if types.lines().any(|l| l.trim() == mime)
                    && let Some(bytes) = run_cmd_bounded(
                        "wl-paste",
                        &["--type", mime],
                        Duration::from_millis(1500),
                        MAX_CLIPBOARD_IMAGE_BYTES,
                    )
                    && !bytes.is_empty()
                {
                    return ClipboardContent::Image {
                        mime: mime.to_string(),
                        bytes,
                    };
                }
            }
        }
        if let Some(bytes) = run_cmd_bounded(
            "wl-paste",
            &["--no-newline"],
            Duration::from_millis(250),
            MAX_OSC52_BYTES * 4,
        ) && let Ok(text) = String::from_utf8(bytes)
            && !text.is_empty()
        {
            return ClipboardContent::Text(text);
        }
        return ClipboardContent::Empty;
    }

    // 2. X11 (xclip / xsel)
    if env::var_os("DISPLAY").is_some_and(|v| !v.is_empty()) {
        if let Some(targets_raw) = run_cmd_bounded(
            "xclip",
            &["-selection", "clipboard", "-t", "TARGETS", "-o"],
            Duration::from_millis(250),
            8192,
        ) && let Ok(targets) = std::str::from_utf8(&targets_raw)
        {
            for mime in ["image/png", "image/jpeg", "image/webp", "image/gif"] {
                if targets.lines().any(|l| l.trim() == mime)
                    && let Some(bytes) = run_cmd_bounded(
                        "xclip",
                        &["-selection", "clipboard", "-t", mime, "-o"],
                        Duration::from_millis(1500),
                        MAX_CLIPBOARD_IMAGE_BYTES,
                    )
                    && !bytes.is_empty()
                {
                    return ClipboardContent::Image {
                        mime: mime.to_string(),
                        bytes,
                    };
                }
            }
        }
        for (cmd, args) in [
            ("xclip", &["-selection", "clipboard", "-o"][..]),
            ("xsel", &["--clipboard", "--output"][..]),
        ] {
            if let Some(bytes) =
                run_cmd_bounded(cmd, args, Duration::from_millis(250), MAX_OSC52_BYTES * 4)
                && let Ok(text) = String::from_utf8(bytes)
                && !text.is_empty()
            {
                return ClipboardContent::Text(text);
            }
        }
        return ClipboardContent::Empty;
    }

    // 3. macOS
    if cfg!(target_os = "macos") {
        if let Some(bytes) = run_cmd_bounded(
            "pngpaste",
            &["-"],
            Duration::from_millis(1000),
            MAX_CLIPBOARD_IMAGE_BYTES,
        ) && !bytes.is_empty()
        {
            return ClipboardContent::Image {
                mime: "image/png".to_string(),
                bytes,
            };
        }
        if let Some(bytes) =
            run_cmd_bounded("pbpaste", &[], Duration::from_millis(250), MAX_OSC52_BYTES * 4)
            && let Ok(text) = String::from_utf8(bytes)
            && !text.is_empty()
        {
            return ClipboardContent::Text(text);
        }
        return ClipboardContent::Empty;
    }

    // 4. WSL
    if env::var_os("WSL_DISTRO_NAME").is_some()
        && let Some(bytes) = run_cmd_bounded(
            "powershell.exe",
            &["-NoProfile", "-Command", "Get-Clipboard"],
            Duration::from_millis(500),
            MAX_OSC52_BYTES * 4,
        )
        && let Ok(text) = String::from_utf8(bytes)
    {
        let trimmed = text.trim_end_matches(&['\r', '\n'][..]).to_string();
        if !trimmed.is_empty() {
            return ClipboardContent::Text(trimmed);
        }
    }

    ClipboardContent::Empty
}

/// Parse an OSC 52 response sequence (`\x1b]52;<sel>;<base64>(\x07|\x1b\\)`).
pub fn parse_osc52_response(buf: &[u8]) -> Option<String> {
    let start = find_subslice(buf, b"\x1b]52;")?;
    let rest = &buf[start + 5..];
    let end = find_osc_terminator(rest)?;
    let body = &rest[..end];
    let sep = body.iter().position(|&b| b == b';')?;
    let encoded = &body[sep + 1..];
    if encoded.is_empty() || encoded == b"?" {
        return None;
    }
    let decoded = base64_decode(encoded)?;
    if decoded.len() > MAX_OSC52_BYTES * 4 {
        return None;
    }
    String::from_utf8(decoded).ok()
}

/// Parse Kitty OSC 5522 chunked read responses (`\x1b]5522;type=read:status=DATA:mime=<b64>;<b64>\x1b\\`
/// terminated by `status=DONE` or `status=EPERM`/`status=EINVAL`).
/// Returns `Some(ClipboardContent)` once a terminal status (`DONE` / error) is observed,
/// or `None` if still waiting for more chunks.
pub fn parse_osc5522_stream(buf: &[u8]) -> Option<ClipboardContent> {
    let mut pos = 0usize;
    let mut active_mime: Option<String> = None;
    let mut payload_b64: Vec<u8> = Vec::new();
    let mut finished = false;

    while let Some(rel) = find_subslice(&buf[pos..], b"\x1b]5522;") {
        let seq_start = pos + rel + 7;
        let rest = &buf[seq_start..];
        let Some(end) = find_osc_terminator(rest) else {
            // Incomplete OSC 5522 frame still arriving
            return None;
        };
        let body = &rest[..end];
        let (meta_bytes, data_bytes) = match body.iter().position(|&b| b == b';') {
            Some(i) => (&body[..i], &body[i + 1..]),
            None => (body, &[][..]),
        };
        if let Ok(meta) = std::str::from_utf8(meta_bytes) {
            let mut status = "";
            let mut mime_raw = "";
            for part in meta.split(':') {
                if let Some((k, v)) = part.split_once('=') {
                    match k {
                        "status" => status = v,
                        "mime" => mime_raw = v,
                        _ => {}
                    }
                }
            }
            match status {
                "DATA" => {
                    if !mime_raw.is_empty() {
                        let decoded_mime = if mime_raw.contains('/') {
                            mime_raw.to_string()
                        } else {
                            base64_decode(mime_raw.as_bytes())
                                .and_then(|b| String::from_utf8(b).ok())
                                .unwrap_or_else(|| mime_raw.to_string())
                        };
                        if active_mime.is_none() {
                            active_mime = Some(decoded_mime);
                        }
                    }
                    if payload_b64.len() + data_bytes.len() <= MAX_CLIPBOARD_IMAGE_BYTES * 2 {
                        payload_b64.extend_from_slice(data_bytes);
                    }
                }
                "DONE" => {
                    finished = true;
                    break;
                }
                s if s.starts_with('E') || s == "DENIED" || s == "ERROR" => {
                    return Some(ClipboardContent::Empty);
                }
                _ => {}
            }
        }
        pos = seq_start + end + 1;
    }

    if !finished {
        return None;
    }
    if payload_b64.is_empty() {
        return Some(ClipboardContent::Empty);
    }
    let decoded = base64_decode(&payload_b64)?;
    let mime = active_mime.unwrap_or_else(|| "text/plain".to_string());
    if mime.starts_with("image/") {
        if decoded.is_empty() || decoded.len() > MAX_CLIPBOARD_IMAGE_BYTES {
            return Some(ClipboardContent::Empty);
        }
        Some(ClipboardContent::Image {
            mime,
            bytes: decoded,
        })
    } else {
        match String::from_utf8(decoded) {
            Ok(s) if !s.is_empty() => Some(ClipboardContent::Text(s)),
            _ => Some(ClipboardContent::Empty),
        }
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn find_osc_terminator(buf: &[u8]) -> Option<usize> {
    for i in 0..buf.len() {
        if buf[i] == 0x07 {
            return Some(i);
        }
        if buf[i] == 0x1b && i + 1 < buf.len() && buf[i + 1] == b'\\' {
            return Some(i);
        }
    }
    None
}

/// Poll raw stdin fd (`0`) for terminal-protocol clipboard response bytes without blocking.
fn read_tty_until<F>(initial_timeout: Duration, active_timeout: Duration, mut check: F) -> Vec<u8>
where
    F: FnMut(&[u8]) -> bool,
{
    let fd = io::stdin().as_raw_fd();
    let mut collected = Vec::with_capacity(4096);
    let mut saw_any = false;
    let start = Instant::now();
    let mut last_byte = start;

    loop {
        let elapsed = start.elapsed();
        let limit = if saw_any { active_timeout } else { initial_timeout };
        if elapsed >= limit {
            break;
        }
        if saw_any && last_byte.elapsed() >= Duration::from_millis(120) && check(&collected) {
            break;
        }
        let rem_ms = limit
            .saturating_sub(elapsed)
            .as_millis()
            .min(40) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: valid stack pollfd for stdin fd 0
        let rc = unsafe { libc::poll(&mut pfd, 1, rem_ms) };
        if rc <= 0 {
            continue;
        }
        if (pfd.revents & libc::POLLIN) != 0 {
            let mut tmp = [0u8; 8192];
            // SAFETY: stdin fd 0 is open and raw mode is active
            let n = unsafe { libc::read(fd, tmp.as_mut_ptr() as *mut libc::c_void, tmp.len()) };
            if n <= 0 {
                break;
            }
            saw_any = true;
            last_byte = Instant::now();
            let take = (n as usize).min(MAX_CLIPBOARD_IMAGE_BYTES.saturating_sub(collected.len()));
            collected.extend_from_slice(&tmp[..take]);
            if check(&collected) {
                break;
            }
        }
    }
    collected
}

/// Query the user's outer terminal directly over the TTY (works over SSH in Ghostty, Kitty,
/// WezTerm, iTerm2, Alacritty, and Windows Terminal — including PNG images via Kitty OSC 5522!).
fn query_terminal_clipboard(pause: &InputPauseHandle) -> ClipboardContent {
    // Only query if stdin is a real TTY and crossterm parked cleanly
    // SAFETY: isatty on fd 0
    if unsafe { libc::isatty(io::stdin().as_raw_fd()) } == 0 {
        return ClipboardContent::Empty;
    }
    if !pause.pause(Duration::from_millis(60)) {
        pause.resume();
        return ClipboardContent::Empty;
    }

    let result = query_terminal_clipboard_inner();
    pause.resume();
    result
}

fn query_terminal_clipboard_inner() -> ClipboardContent {
    let in_tmux = is_in_tmux();

    // 1. Kitty Clipboard Protocol (OSC 5522) — supports PNG/JPEG/WebP images AND text over SSH!
    if supports_kitty_osc5522() && !in_tmux {
        let mimes_b64 = base64_encode(b"image/png image/jpeg image/webp text/plain");
        let req = format!("\x1b]5522;type=read;{mimes_b64}\x1b\\");
        if io::stdout().write_all(req.as_bytes()).is_ok() && io::stdout().flush().is_ok() {
            let mut parsed: Option<ClipboardContent> = None;
            let raw = read_tty_until(
                Duration::from_millis(220),
                Duration::from_millis(2800),
                |buf| {
                    if let Some(res) = parse_osc5522_stream(buf) {
                        parsed = Some(res);
                        return true;
                    }
                    false
                },
            );
            if let Some(content) = parsed
                && content != ClipboardContent::Empty
            {
                return content;
            }
            if let Some(text) = parse_osc52_response(&raw)
                && !text.is_empty()
            {
                return ClipboardContent::Text(text);
            }
        }
    }

    // 2. Standard OSC 52 Read fallback (Ghostty, WezTerm, Kitty, iTerm2, Alacritty, Windows Terminal)
    let req = if in_tmux {
        "\x1bPtmux;\x1b\x1b]52;c;?\x07\x1b\\"
    } else {
        "\x1b]52;c;?\x1b\\"
    };
    if io::stdout().write_all(req.as_bytes()).is_ok() && io::stdout().flush().is_ok() {
        let mut found: Option<String> = None;
        let _ = read_tty_until(
            Duration::from_millis(220),
            Duration::from_millis(900),
            |buf| {
                if let Some(s) = parse_osc52_response(buf) {
                    found = Some(s);
                    return true;
                }
                false
            },
        );
        if let Some(text) = found
            && !text.is_empty()
        {
            return ClipboardContent::Text(text);
        }
    }

    ClipboardContent::Empty
}

/// Unified client clipboard read:
/// 1. Local GUI clipboard (Wayland / X11 / macOS / WSL — image FIRST, then text, timeout-bounded).
/// 2. Terminal protocol over SSH / remote (Kitty OSC 5522 image+text -> OSC 52 text).
/// 3. Internal Lattice clipboard buffer fallback.
pub fn read_client_clipboard(
    pause: &InputPauseHandle,
    internal_fallback: Option<&str>,
) -> ClipboardContent {
    let local = read_local_gui_clipboard();
    if local != ClipboardContent::Empty {
        return local;
    }
    let tty = query_terminal_clipboard(pause);
    if tty != ClipboardContent::Empty {
        return tty;
    }
    if let Some(buf) = internal_fallback
        && !buf.is_empty()
    {
        return ClipboardContent::Text(buf.to_string());
    }
    ClipboardContent::Empty
}

pub fn mime_to_ext(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => "png",
    }
}

/// Stage clipboard image bytes cleanly on disk (`$XDG_STATE_HOME/lattice/pasted-images/`).
pub fn stage_clipboard_image_local(
    runtime_dir: &Path,
    mime: &str,
    bytes: &[u8],
) -> Result<PathBuf, String> {
    if bytes.is_empty() {
        return Err("empty clipboard image".to_string());
    }
    if bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        return Err("clipboard image exceeds 16 MiB limit".to_string());
    }
    let state_root = runtime_dir
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    let dir = state_root.join("pasted-images");
    fs::create_dir_all(&dir).map_err(|e| format!("create pasted-images dir: {e}"))?;
    let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let ext = mime_to_ext(mime);
    let path = dir.join(format!("paste-{ts}-{}.{ext}", std::process::id()));
    fs::write(&path, bytes).map_err(|e| format!("write staged image: {e}"))?;
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    Ok(path)
}

/// Detect whether a bracketed terminal paste is a dropped/pasted local image file path
/// (handles quotes, backslash-escaped spaces, and `file://` URIs, matching Herdr).
pub fn detect_dropped_image_file(pasted_text: &str) -> Option<(PathBuf, &'static str)> {
    let trimmed = pasted_text.trim();
    if trimmed.is_empty() || trimmed.contains('\n') || trimmed.contains('\r') {
        return None;
    }
    let unquoted = if (trimmed.starts_with('\'') && trimmed.ends_with('\'') && trimmed.len() >= 2)
        || (trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2)
    {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    };
    let candidate = unquoted.strip_prefix("file://").unwrap_or(unquoted);
    let unescaped = candidate.replace("\\ ", " ");
    let path = PathBuf::from(&unescaped);
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let mime = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        _ => return None,
    };
    let meta = fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_CLIPBOARD_IMAGE_BYTES as u64 {
        return None;
    }
    Some((path, mime))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_roundtrip_text_and_binary() {
        let samples: &[&[u8]] = &[
            b"",
            b"a",
            b"ab",
            b"abc",
            b"hello world from lattice!",
            &[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0xff],
        ];
        for sample in samples {
            let enc = base64_encode(sample);
            let dec = base64_decode(enc.as_bytes()).expect("valid base64");
            assert_eq!(dec.as_slice(), *sample);
        }
    }

    #[test]
    fn osc52_format_handles_normal_tmux_and_limit() {
        let plain = format_osc52_write("hi", false).unwrap();
        assert_eq!(plain, "\x1b]52;c;aGk=\x07");

        let tmux = format_osc52_write("hi", true).unwrap();
        assert_eq!(tmux, "\x1bPtmux;\x1b\x1b]52;c;aGk=\x07\x1b\\");

        let huge = "x".repeat(MAX_OSC52_BYTES + 1);
        assert!(format_osc52_write(&huge, false).is_err());
    }

    #[test]
    fn osc52_response_parses_bel_and_st_and_ignores_query() {
        assert_eq!(
            parse_osc52_response(b"\x1b]52;c;aGVsbG8=\x07").as_deref(),
            Some("hello")
        );
        assert_eq!(
            parse_osc52_response(b"noise\x1b]52;c;d29ybGQ=\x1b\\").as_deref(),
            Some("world")
        );
        assert_eq!(parse_osc52_response(b"\x1b]52;c;?\x07"), None);
    }

    #[test]
    fn osc5522_stream_decodes_chunked_png_and_text() {
        let png_bytes = vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3, 4];
        let b64 = base64_encode(&png_bytes);
        let mid = b64.len() / 2;
        let mime_b64 = base64_encode(b"image/png");
        let stream = format!(
            "\x1b]5522;type=read:status=OK\x1b\\\
             \x1b]5522;type=read:status=DATA:mime={mime_b64};{}\x1b\\\
             \x1b]5522;type=read:status=DATA;{}\x1b\\\
             \x1b]5522;type=read:status=DONE\x1b\\",
            &b64[..mid],
            &b64[mid..]
        );
        assert_eq!(
            parse_osc5522_stream(stream.as_bytes()),
            Some(ClipboardContent::Image {
                mime: "image/png".to_string(),
                bytes: png_bytes,
            })
        );

        let text_b64 = base64_encode(b"pasted over ssh!");
        let txt_mime = base64_encode(b"text/plain");
        let txt_stream = format!(
            "\x1b]5522;type=read:status=OK\x1b\\\
             \x1b]5522;type=read:status=DATA:mime={txt_mime};{text_b64}\x1b\\\
             \x1b]5522;type=read:status=DONE\x1b\\"
        );
        assert_eq!(
            parse_osc5522_stream(txt_stream.as_bytes()),
            Some(ClipboardContent::Text("pasted over ssh!".to_string()))
        );
    }

    #[test]
    fn dropped_image_file_detection_handles_quotes_and_file_uri() {
        let tmp = std::env::temp_dir().join(format!("lattice test img {}.png", std::process::id()));
        fs::write(&tmp, [0x89, 0x50, 0x4e, 0x47]).unwrap();

        let quoted = format!("'{}'", tmp.display());
        let (p1, m1) = detect_dropped_image_file(&quoted).expect("quoted path");
        assert_eq!(p1, tmp);
        assert_eq!(m1, "image/png");

        let uri = format!("file://{}", tmp.display());
        let (p2, m2) = detect_dropped_image_file(&uri).expect("file URI");
        assert_eq!(p2, tmp);
        assert_eq!(m2, "image/png");

        let escaped = tmp.display().to_string().replace(' ', "\\ ");
        let (p3, _) = detect_dropped_image_file(&escaped).expect("escaped spaces");
        assert_eq!(p3, tmp);

        assert!(detect_dropped_image_file("hello world").is_none());
        let _ = fs::remove_file(&tmp);
    }
}
