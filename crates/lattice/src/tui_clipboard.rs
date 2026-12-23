#![cfg_attr(not(unix), allow(dead_code, unused_imports, unreachable_code))]

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
#[cfg(unix)]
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardReadOutcome {
    Content(ClipboardContent),
    Empty,
    Denied,
    Unavailable { osc5522_supported: bool },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Osc5522ParseState {
    Incomplete,
    Denied(String),
    Unsupported(String),
    Complete(BTreeMap<String, Vec<u8>>),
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
    if cfg!(any(target_os = "macos", target_os = "windows")) {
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
#[allow(dead_code)]
pub fn write_clipboard(text: &str) -> Result<(), &'static str> {
    let seq = format_osc52_write(text, is_in_tmux())?;
    let _ = io::stdout().write_all(seq.as_bytes());
    let _ = io::stdout().flush();

    mirror_clipboard_native_async(text);
    Ok(())
}

/// Format an OSC 52 sequence (without touching stdout directly) AND mirror asynchronously
/// to the local native OS clipboard when a GUI display is reachable.
pub fn prepare_clipboard_osc52(text: &str) -> Result<String, &'static str> {
    let seq = format_osc52_write(text, is_in_tmux())?;
    mirror_clipboard_native_async(text);
    Ok(seq)
}

pub fn mirror_clipboard_native_async(text: &str) {
    if has_local_gui_display() {
        let owned = text.to_string();
        std::thread::spawn(move || {
            mirror_to_native_os_clipboard(&owned);
        });
    }
}

fn mirror_to_native_os_clipboard(text: &str) {
    let candidates: Vec<(&str, &[&str])> = if cfg!(target_os = "macos") {
        vec![("pbcopy", &[])]
    } else if cfg!(target_os = "windows") || env::var_os("WSL_DISTRO_NAME").is_some() {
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
        let mut command = Command::new(cmd);
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if cmd == "pbcopy" {
            command.env("LC_CTYPE", "UTF-8");
        }
        if let Ok(mut child) = command.spawn() {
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

/// Run a command with a strict wall-clock timeout, optional env overrides, and bounded stdout capture.
fn run_cmd_bounded_env(
    cmd: &str,
    args: &[&str],
    envs: &[(&str, &str)],
    timeout: Duration,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    let mut command = Command::new(cmd);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for (k, v) in envs {
        command.env(k, v);
    }
    let mut child = command.spawn().ok()?;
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

/// Run a command with a strict wall-clock timeout and bounded stdout capture.
fn run_cmd_bounded(cmd: &str, args: &[&str], timeout: Duration, max_bytes: usize) -> Option<Vec<u8>> {
    run_cmd_bounded_env(cmd, args, &[], timeout, max_bytes)
}

fn find_macos_pngpaste() -> Option<String> {
    for candidate in ["/opt/homebrew/bin/pngpaste", "/usr/local/bin/pngpaste"] {
        if Path::new(candidate).is_file() {
            return Some(candidate.to_string());
        }
    }
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let p = dir.join("pngpaste");
            if p.is_file() {
                return Some(p.display().to_string());
            }
        }
    }
    None
}

fn read_local_gui_clipboard() -> ClipboardContent {
    if !has_local_gui_display() {
        return ClipboardContent::Empty;
    }

    // 1. macOS FIRST (before X11 DISPLAY, so XQuartz never hijacks macOS native clipboard!)
    if cfg!(target_os = "macos") {
        // Fast native path if pngpaste is installed (Homebrew Apple Silicon, Intel, or PATH):
        // handles PNG/TIFF/JPEG -> PNG in ~5ms; if it fails, skip osascript completely.
        if let Some(pngpaste_bin) = find_macos_pngpaste() {
            if let Some(bytes) = run_cmd_bounded(
                &pngpaste_bin,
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
            if let Some(bytes) = run_cmd_bounded_env(
                "pbpaste",
                &[],
                &[("LC_CTYPE", "UTF-8")],
                Duration::from_millis(250),
                MAX_OSC52_BYTES * 4,
            ) && let Ok(text) = String::from_utf8(bytes)
                && !text.is_empty()
            {
                return ClipboardContent::Text(text);
            }
            return ClipboardContent::Empty;
        }

        // Without pngpaste: check pbpaste first (~4ms) so plain-text clipboards NEVER pay
        // a ~300ms osascript startup penalty (macOS screenshots / copied images have empty text).
        if let Some(bytes) = run_cmd_bounded_env(
            "pbpaste",
            &[],
            &[("LC_CTYPE", "UTF-8")],
            Duration::from_millis(250),
            MAX_OSC52_BYTES * 4,
        ) && let Ok(text) = String::from_utf8(bytes)
            && !text.is_empty()
        {
            return ClipboardContent::Text(text);
        }

        // JXA AppKit NSPasteboard fallback: fast-checks PNG/TIFF/JPEG pasteboard types and
        // converts TIFF/JPEG to PNG bytes written directly into a pre-created 0600 file.
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp_png = std::env::temp_dir().join(format!(
            "lattice-clip-{}-{nonce}.png",
            std::process::id()
        ));
        let created = {
            #[cfg(unix)]
            use std::os::unix::fs::OpenOptionsExt;
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            opts.mode(0o600);
            opts.open(&tmp_png).is_ok()
        };
        let jxa_script = concat!(
            "ObjC.import('AppKit'); ObjC.import('Foundation'); ",
            "function run(argv) { ",
            "var outPath = argv[0]; ",
            "var pb = $.NSPasteboard.generalPasteboard; ",
            "var png = pb.dataForType($('public.png')); ",
            "if (png && !png.isNil()) { return png.writeToFileAtomically($(outPath), false) ? 'OK' : ''; } ",
            "var raw = pb.dataForType($('public.tiff')); ",
            "if (!raw || raw.isNil()) raw = pb.dataForType($('public.jpeg')); ",
            "if (!raw || raw.isNil()) return ''; ",
            "var rep = $.NSBitmapImageRep.imageRepWithData(raw); ",
            "if (!rep || rep.isNil()) return ''; ",
            "var pngType = (typeof $.NSBitmapImageFileTypePNG !== 'undefined') ? $.NSBitmapImageFileTypePNG : 4; ",
            "var converted = rep.representationUsingTypeProperties(pngType, $.NSDictionary.dictionary); ",
            "if (!converted || converted.isNil()) return ''; ",
            "return converted.writeToFileAtomically($(outPath), false) ? 'OK' : ''; ",
            "}"
        );
        let tmp_str = tmp_png.to_string_lossy().into_owned();
        if created
            && let Some(out) = run_cmd_bounded(
                "osascript",
                &["-l", "JavaScript", "-e", jxa_script, "--", &tmp_str],
                Duration::from_millis(1200),
                64,
            )
            && String::from_utf8_lossy(&out).trim() == "OK"
            && let Ok(f) = fs::File::open(&tmp_png)
        {
            let mut bytes = Vec::new();
            let read_ok = std::io::Read::take(f, (MAX_CLIPBOARD_IMAGE_BYTES as u64) + 1)
                .read_to_end(&mut bytes)
                .is_ok();
            let _ = fs::remove_file(&tmp_png);
            if read_ok && !bytes.is_empty() && bytes.len() <= MAX_CLIPBOARD_IMAGE_BYTES {
                return ClipboardContent::Image {
                    mime: "image/png".to_string(),
                    bytes,
                };
            }
        }
        let _ = fs::remove_file(&tmp_png);
        return ClipboardContent::Empty;
    }

    // 1b. Native Windows (PowerShell Get-Clipboard)
    #[cfg(target_os = "windows")]
    {
        if let Some(bytes) = run_cmd_bounded(
            "powershell.exe",
            &["-NoProfile", "-NonInteractive", "-Command", "Get-Clipboard -Raw"],
            Duration::from_millis(800),
            MAX_OSC52_BYTES * 4,
        ) && let Ok(text) = String::from_utf8(bytes)
            && !text.is_empty()
        {
            return ClipboardContent::Text(text);
        }
        return ClipboardContent::Empty;
    }

    // 2. Wayland (wl-paste)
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

    // 3. X11 (xclip / xsel)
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

    // 4. WSL (check Windows clipboard image first via System.Windows.Forms, then text)
    if env::var_os("WSL_DISTRO_NAME").is_some() {
        let ps_img = "Add-Type -AssemblyName System.Windows.Forms; $img = [System.Windows.Forms.Clipboard]::GetImage(); if ($img -ne $null) { $ms = New-Object System.IO.MemoryStream; $img.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png); [Convert]::ToBase64String($ms.ToArray()) }";
        if let Some(b64_raw) = run_cmd_bounded(
            "powershell.exe",
            &["-NoProfile", "-Command", ps_img],
            Duration::from_millis(2000),
            MAX_CLIPBOARD_IMAGE_BYTES * 2,
        ) && let Some(bytes) = base64_decode(&b64_raw)
            && bytes.starts_with(b"\x89PNG")
        {
            return ClipboardContent::Image {
                mime: "image/png".to_string(),
                bytes,
            };
        }
        if let Some(bytes) = run_cmd_bounded(
            "powershell.exe",
            &["-NoProfile", "-Command", "Get-Clipboard"],
            Duration::from_millis(500),
            MAX_OSC52_BYTES * 4,
        ) && let Ok(text) = String::from_utf8(bytes)
        {
            let trimmed = text.trim_end_matches(&['\r', '\n'][..]).to_string();
            if !trimmed.is_empty() {
                return ClipboardContent::Text(trimmed);
            }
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

/// Parse Kitty/Ghostty OSC 5522 chunked read responses:
/// `\x1b]5522;type=read:status=DATA:mime=<b64>;<chunk_b64>\x1b\\` ... `status=DONE`.
///
/// Crucially decodes **each** `status=DATA` chunk independently (each <= 4096-byte raw chunk
/// is independently base64-encoded and typically ends with `=` / `==` padding!) and accumulates
/// decoded raw bytes per MIME type so multi-chunk images and multi-MIME replies never corrupt.
pub fn parse_osc5522_packets(buf: &[u8]) -> Osc5522ParseState {
    let mut pos = 0usize;
    let mut active_mime = String::from("text/plain");
    let mut buffers: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut total_decoded = 0usize;
    let mut finished = false;

    while let Some(rel) = find_subslice(&buf[pos..], b"\x1b]5522;") {
        let seq_start = pos + rel + 7;
        let rest = &buf[seq_start..];
        let Some((end, term_len)) = find_osc_terminator_with_len(rest) else {
            return Osc5522ParseState::Incomplete;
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
                        let decoded_mime = if mime_raw.contains('/') || mime_raw == "." {
                            mime_raw.to_string()
                        } else {
                            base64_decode(mime_raw.as_bytes())
                                .and_then(|b| String::from_utf8(b).ok())
                                .unwrap_or_else(|| mime_raw.to_string())
                        };
                        if !decoded_mime.is_empty() {
                            active_mime = decoded_mime;
                        }
                    }
                    if !data_bytes.is_empty()
                        && let Some(chunk) = base64_decode(data_bytes)
                        && total_decoded + chunk.len() <= MAX_CLIPBOARD_IMAGE_BYTES * 2
                    {
                        total_decoded += chunk.len();
                        buffers
                            .entry(active_mime.clone())
                            .or_default()
                            .extend_from_slice(&chunk);
                    }
                }
                "DONE" => {
                    finished = true;
                    break;
                }
                "EPERM" | "EACCES" | "DENIED" => {
                    return Osc5522ParseState::Denied(status.to_string());
                }
                s if s.starts_with('E') || s == "ERROR" => {
                    return Osc5522ParseState::Unsupported(s.to_string());
                }
                _ => {}
            }
        }
        pos = seq_start + end + term_len;
    }

    if finished {
        Osc5522ParseState::Complete(buffers)
    } else {
        Osc5522ParseState::Incomplete
    }
}

/// Select the highest-priority MIME type from an OSC 5522 MIME listing (`.` / `Lg==`),
/// preferring images over URIs over plain text.
pub fn pick_preferred_mime(available: &[&str]) -> Option<String> {
    const PRIORITY: &[&str] = &[
        "image/png",
        "image/x-png",
        "image/jpeg",
        "image/jpg",
        "image/webp",
        "image/gif",
        "image/bmp",
        "image/tiff",
        "text/uri-list",
        "text/plain;charset=utf-8",
        "text/plain; charset=utf-8",
        "text/plain",
        "UTF8_STRING",
    ];
    for wanted in PRIORITY {
        if let Some(found) = available
            .iter()
            .find(|m| m.trim().eq_ignore_ascii_case(wanted))
        {
            return Some(found.trim().to_string());
        }
    }
    // Fallback: any `image/*` or `text/plain*` offered by the terminal
    if let Some(img) = available
        .iter()
        .find(|m| m.trim().to_ascii_lowercase().starts_with("image/"))
    {
        return Some(img.trim().to_string());
    }
    available
        .iter()
        .find(|m| m.trim().to_ascii_lowercase().starts_with("text/plain"))
        .map(|m| m.trim().to_string())
}

fn select_clipboard_content_from_map(map: &BTreeMap<String, Vec<u8>>) -> ClipboardContent {
    let keys: Vec<&str> = map.keys().map(String::as_str).collect();
    let Some(chosen) = pick_preferred_mime(&keys) else {
        return ClipboardContent::Empty;
    };
    let Some(bytes) = map.get(&chosen) else {
        return ClipboardContent::Empty;
    };
    if bytes.is_empty() {
        return ClipboardContent::Empty;
    }
    let lower = chosen.to_ascii_lowercase();
    if lower.starts_with("image/") {
        if bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
            return ClipboardContent::Empty;
        }
        let norm_mime = if lower == "image/x-png" {
            "image/png".to_string()
        } else {
            lower
        };
        return ClipboardContent::Image {
            mime: norm_mime,
            bytes: bytes.clone(),
        };
    }
    if lower == "text/uri-list"
        && let Ok(uri_list) = String::from_utf8(bytes.clone())
    {
        for line in uri_list.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Some((path, mime)) = detect_dropped_image_file(trimmed)
                && let Ok(img_bytes) = fs::read(&path)
                && !img_bytes.is_empty()
            {
                return ClipboardContent::Image {
                    mime: mime.to_string(),
                    bytes: img_bytes,
                };
            }
            return ClipboardContent::Text(trimmed.to_string());
        }
    }
    match String::from_utf8(bytes.clone()) {
        Ok(s) if !s.is_empty() => ClipboardContent::Text(s),
        _ => ClipboardContent::Empty,
    }
}

/// Convenience wrapper for parsing a complete OSC 5522 stream directly into `ClipboardContent`.
#[cfg(test)]
pub fn parse_osc5522_stream(buf: &[u8]) -> Option<ClipboardContent> {
    match parse_osc5522_packets(buf) {
        Osc5522ParseState::Incomplete => None,
        Osc5522ParseState::Denied(_) | Osc5522ParseState::Unsupported(_) => {
            Some(ClipboardContent::Empty)
        }
        Osc5522ParseState::Complete(map) => Some(select_clipboard_content_from_map(&map)),
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn find_osc_terminator(buf: &[u8]) -> Option<usize> {
    find_osc_terminator_with_len(buf).map(|(i, _)| i)
}

fn find_osc_terminator_with_len(buf: &[u8]) -> Option<(usize, usize)> {
    for i in 0..buf.len() {
        if buf[i] == 0x07 {
            return Some((i, 1));
        }
        if buf[i] == 0x1b && i + 1 < buf.len() && buf[i + 1] == b'\\' {
            return Some((i, 2));
        }
    }
    None
}

/// Poll raw stdin fd (`0`) for terminal-protocol clipboard response bytes without blocking.
/// Aborts immediately if the user hits Ctrl+C (`0x03`) while a permission prompt is open.
#[cfg(unix)]
fn read_tty_until<F>(initial_timeout: Duration, active_timeout: Duration, mut check: F) -> Vec<u8>
where
    F: FnMut(&[u8]) -> bool,
{
    let fd = io::stdin().as_raw_fd();
    let max_wire_bytes = MAX_CLIPBOARD_IMAGE_BYTES * 2;
    let mut collected = Vec::with_capacity(8192);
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
            let mut tmp = [0u8; 16384];
            // SAFETY: stdin fd 0 is open and raw mode is active
            let n = unsafe { libc::read(fd, tmp.as_mut_ptr() as *mut libc::c_void, tmp.len()) };
            if n <= 0 {
                break;
            }
            let chunk = &tmp[..n as usize];
            // Immediate user cancel via Ctrl+C while waiting for a terminal permission dialog
            if chunk.contains(&0x03) {
                break;
            }
            saw_any = true;
            last_byte = Instant::now();
            let take = chunk.len().min(max_wire_bytes.saturating_sub(collected.len()));
            collected.extend_from_slice(&chunk[..take]);
            if check(&collected) {
                break;
            }
        }
    }
    collected
}

#[cfg(not(unix))]
fn read_tty_until<F>(_initial_timeout: Duration, _active_timeout: Duration, _check: F) -> Vec<u8>
where
    F: FnMut(&[u8]) -> bool,
{
    Vec::new()
}

fn format_osc5522_read(payload_b64: &str, in_tmux: bool) -> String {
    if in_tmux {
        format!("\x1bPtmux;\x1b\x1b]5522;type=read;{payload_b64}\x1b\x1b\\\x1b\\")
    } else {
        format!("\x1b]5522;type=read;{payload_b64}\x1b\\")
    }
}

static OSC5522_PROBED_UNSUPPORTED: AtomicBool = AtomicBool::new(false);

/// Query the user's outer terminal directly over the TTY (works over SSH in Ghostty 1.4+, Kitty,
/// WezTerm, iTerm2, Alacritty, and Windows Terminal — including PNG images via Kitty OSC 5522!).
fn query_terminal_clipboard(pause: &InputPauseHandle) -> ClipboardReadOutcome {
    #[cfg(not(unix))]
    {
        let _ = pause;
        return ClipboardReadOutcome::Unavailable {
            osc5522_supported: false,
        };
    }
    #[cfg(unix)]
    {
        // Only query if stdin is a real TTY and crossterm parked cleanly
        if !io::stdin().is_terminal() {
            return ClipboardReadOutcome::Unavailable {
                osc5522_supported: false,
            };
        }
        if !pause.pause(Duration::from_millis(60)) {
            pause.resume();
            return ClipboardReadOutcome::Unavailable {
                osc5522_supported: false,
            };
        }

        let result = query_terminal_clipboard_inner();
        pause.resume();
        result
    }
}

fn query_terminal_clipboard_inner() -> ClipboardReadOutcome {
    let in_tmux = is_in_tmux();
    let mut osc5522_supported = false;

    // 1. Kitty / Ghostty 1.4+ Clipboard Protocol (OSC 5522) — 2-phase spec-compliant read:
    //    Phase 1: probe available MIME types with `.` (`Lg==`), which terminals answer without prompting.
    //    Phase 2: request ONLY the highest-priority single MIME (e.g. `image/png`) with a generous
    //             timeout so the user can approve Ghostty's default `clipboard-read = ask` dialog!
    let try_5522 = (supports_kitty_osc5522() || is_ssh_session())
        && !OSC5522_PROBED_UNSUPPORTED.load(Ordering::Relaxed);

    if try_5522 {
        let probe_req = format_osc5522_read("Lg==", in_tmux);
        if io::stdout().write_all(probe_req.as_bytes()).is_ok() && io::stdout().flush().is_ok() {
            let mut probe_state = Osc5522ParseState::Incomplete;
            let probe_raw = read_tty_until(
                Duration::from_millis(320),
                Duration::from_millis(1500),
                |buf| {
                    let st = parse_osc5522_packets(buf);
                    if st != Osc5522ParseState::Incomplete {
                        probe_state = st;
                        return true;
                    }
                    false
                },
            );

            match probe_state {
                Osc5522ParseState::Denied(_) => return ClipboardReadOutcome::Denied,
                Osc5522ParseState::Complete(mime_map) => {
                    osc5522_supported = true;
                    let raw_list = mime_map
                        .get(".")
                        .or_else(|| mime_map.values().next())
                        .and_then(|b| std::str::from_utf8(b).ok())
                        .unwrap_or("");
                    let offered: Vec<&str> = raw_list.split_whitespace().collect();
                    if offered.is_empty() {
                        return ClipboardReadOutcome::Empty;
                    }
                    if let Some(chosen_mime) = pick_preferred_mime(&offered) {
                        let mime_b64 = base64_encode(chosen_mime.as_bytes());
                        let data_req = format_osc5522_read(&mime_b64, in_tmux);
                        if io::stdout().write_all(data_req.as_bytes()).is_ok()
                            && io::stdout().flush().is_ok()
                        {
                            let mut data_state = Osc5522ParseState::Incomplete;
                            let _ = read_tty_until(
                                // Generous initial wait so user can click Allow on Ghostty's `clipboard-read = ask` prompt
                                Duration::from_millis(8000),
                                Duration::from_millis(20000),
                                |buf| {
                                    let st = parse_osc5522_packets(buf);
                                    if st != Osc5522ParseState::Incomplete {
                                        data_state = st;
                                        return true;
                                    }
                                    false
                                },
                            );
                            match data_state {
                                Osc5522ParseState::Complete(data_map) => {
                                    let content = select_clipboard_content_from_map(&data_map);
                                    if content != ClipboardContent::Empty {
                                        return ClipboardReadOutcome::Content(content);
                                    }
                                    return ClipboardReadOutcome::Empty;
                                }
                                Osc5522ParseState::Denied(_) => {
                                    return ClipboardReadOutcome::Denied;
                                }
                                _ => {}
                            }
                        }
                    }
                }
                Osc5522ParseState::Unsupported(_) => {
                    // Terminal parsed OSC 5522 but rejected `.` — try direct `image/png` read once
                    osc5522_supported = true;
                    let direct_req = format_osc5522_read(&base64_encode(b"image/png"), in_tmux);
                    if io::stdout().write_all(direct_req.as_bytes()).is_ok()
                        && io::stdout().flush().is_ok()
                    {
                        let mut data_state = Osc5522ParseState::Incomplete;
                        let _ = read_tty_until(
                            Duration::from_millis(6000),
                            Duration::from_millis(15000),
                            |buf| {
                                let st = parse_osc5522_packets(buf);
                                if st != Osc5522ParseState::Incomplete {
                                    data_state = st;
                                    return true;
                                }
                                false
                            },
                        );
                        if let Osc5522ParseState::Complete(data_map) = data_state {
                            let content = select_clipboard_content_from_map(&data_map);
                            if content != ClipboardContent::Empty {
                                return ClipboardReadOutcome::Content(content);
                            }
                        } else if matches!(data_state, Osc5522ParseState::Denied(_)) {
                            return ClipboardReadOutcome::Denied;
                        }
                    }
                }
                Osc5522ParseState::Incomplete => {
                    // Check if terminal answered with OSC 52 instead
                    if let Some(text) = parse_osc52_response(&probe_raw)
                        && !text.is_empty()
                    {
                        return ClipboardReadOutcome::Content(ClipboardContent::Text(text));
                    }
                    if probe_raw.is_empty() {
                        OSC5522_PROBED_UNSUPPORTED.store(true, Ordering::Relaxed);
                    }
                }
            }
        }
    }

    // 2. Standard OSC 52 Read fallback (Ghostty <1.4, WezTerm, Kitty, iTerm2, Alacritty, Windows Terminal)
    let req = if in_tmux {
        "\x1bPtmux;\x1b\x1b]52;c;?\x07\x1b\\"
    } else {
        "\x1b]52;c;?\x1b\\"
    };
    if io::stdout().write_all(req.as_bytes()).is_ok() && io::stdout().flush().is_ok() {
        let mut found: Option<String> = None;
        let wait_ms = if supports_kitty_osc5522() { 1500 } else { 450 };
        let _ = read_tty_until(
            Duration::from_millis(wait_ms),
            Duration::from_millis(2000),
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
            return ClipboardReadOutcome::Content(ClipboardContent::Text(text));
        }
    }

    ClipboardReadOutcome::Unavailable { osc5522_supported }
}

/// Unified client clipboard read with rich diagnostic outcome:
/// 1. Local GUI clipboard (Wayland / X11 / macOS / WSL — image FIRST, then text, timeout-bounded).
/// 2. Terminal protocol over SSH / remote (Kitty/Ghostty OSC 5522 2-phase image+text -> OSC 52 text).
/// 3. Internal Lattice clipboard buffer fallback.
pub fn read_client_clipboard_detailed(
    pause: &InputPauseHandle,
    internal_fallback: Option<&str>,
) -> ClipboardReadOutcome {
    let local = read_local_gui_clipboard();
    if local != ClipboardContent::Empty {
        return ClipboardReadOutcome::Content(local);
    }
    let tty = query_terminal_clipboard(pause);
    if matches!(tty, ClipboardReadOutcome::Content(_)) {
        return tty;
    }
    if let Some(buf) = internal_fallback
        && !buf.is_empty()
    {
        return ClipboardReadOutcome::Content(ClipboardContent::Text(buf.to_string()));
    }
    tty
}

pub fn read_client_clipboard(
    pause: &InputPauseHandle,
    internal_fallback: Option<&str>,
) -> ClipboardContent {
    match read_client_clipboard_detailed(pause, internal_fallback) {
        ClipboardReadOutcome::Content(c) => c,
        _ => ClipboardContent::Empty,
    }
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
    let dir = runtime_dir.join("pasted-images");
    if let Ok(dm) = fs::symlink_metadata(&dir)
        && dm.file_type().is_symlink()
    {
        return Err("refusing symlinked pasted-images directory".to_string());
    }
    lattice_core::platform::ensure_private_dir(&dir)
        .map_err(|e| format!("create pasted-images dir: {e}"))?;
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let ext = mime_to_ext(mime);
    let path = dir.join(format!("paste-{ts}-{}.{ext}", std::process::id()));
    {
        let mut f = lattice_core::platform::open_private_new(&path)
            .map_err(|e| format!("create staged image: {e}"))?;
        f.write_all(bytes)
            .map_err(|e| format!("write staged image: {e}"))?;
        f.sync_all()
            .map_err(|e| format!("sync staged image: {e}"))?;
    }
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
    let candidate = unquoted
        .strip_prefix("file://localhost")
        .or_else(|| unquoted.strip_prefix("file://"))
        .unwrap_or(unquoted);
    let unescaped = percent_decode_path(&candidate.replace("\\ ", " "));
    let path = PathBuf::from(&unescaped);
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let mime = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "tiff" | "tif" => "image/tiff",
        _ => return None,
    };
    let meta = fs::symlink_metadata(&path).ok()?;
    if meta.file_type().is_symlink()
        || !meta.is_file()
        || meta.len() == 0
        || meta.len() > MAX_CLIPBOARD_IMAGE_BYTES as u64
    {
        return None;
    }
    // Verify genuine image magic bytes so arbitrary non-image files renamed to .png are never auto-uploaded.
    let mut hdr = [0u8; 12];
    let mut f = fs::File::open(&path).ok()?;
    let n = f.read(&mut hdr).ok()?;
    let magic_ok = match mime {
        "image/png" => n >= 4 && &hdr[..4] == b"\x89PNG",
        "image/jpeg" => n >= 3 && &hdr[..3] == b"\xFF\xD8\xFF",
        "image/gif" => n >= 4 && (&hdr[..4] == b"GIF8"),
        "image/webp" => n >= 12 && &hdr[..4] == b"RIFF" && &hdr[8..12] == b"WEBP",
        "image/bmp" => n >= 2 && &hdr[..2] == b"BM",
        "image/tiff" => n >= 4 && (&hdr[..4] == b"II*\0" || &hdr[..4] == b"MM\0*"),
        _ => false,
    };
    if !magic_ok {
        return None;
    }
    Some((path, mime))
}

fn percent_decode_path(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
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
    fn osc5522_stream_decodes_independently_padded_chunks_and_multi_mime() {
        // Real Ghostty/Kitty streams encode each <=4096-byte raw chunk separately, so every
        // 4096-byte chunk ends in `==` padding (`4096 % 3 == 1`)!
        let mut big_png = vec![0x89u8, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
        for i in 0..9500usize {
            big_png.push((i % 251) as u8);
        }
        let mime_png = base64_encode(b"image/png");
        let mime_txt = base64_encode(b"text/plain");
        let mut stream = String::from("\x1b]5522;type=read:status=OK\x1b\\");
        for chunk in big_png.chunks(4096) {
            let chunk_b64 = base64_encode(chunk);
            assert!(
                chunk.len() != 4096 || chunk_b64.ends_with("=="),
                "4096-byte chunks always carry == padding"
            );
            stream.push_str(&format!(
                "\x1b]5522;type=read:status=DATA:mime={mime_png};{chunk_b64}\x1b\\"
            ));
        }
        // Also interleave text/plain to verify per-MIME buffers never mix!
        let txt_b64 = base64_encode(b"fallback text");
        stream.push_str(&format!(
            "\x1b]5522;type=read:status=DATA:mime={mime_txt};{txt_b64}\x1b\\\
             \x1b]5522;type=read:status=DONE\x1b\\"
        ));
        assert_eq!(
            parse_osc5522_stream(stream.as_bytes()),
            Some(ClipboardContent::Image {
                mime: "image/png".to_string(),
                bytes: big_png,
            })
        );

        // Verify MIME discovery (`.` / `Lg==`) prefers image over text
        let dot_stream = format!(
            "\x1b]5522;type=read:status=OK\x1b\\\
             \x1b]5522;type=read:status=DATA:mime=Lg==;{}\x1b\\\
             \x1b]5522;type=read:status=DONE\x1b\\",
            base64_encode(b"text/plain text/html image/png")
        );
        let Osc5522ParseState::Complete(map) = parse_osc5522_packets(dot_stream.as_bytes()) else {
            panic!("expected complete MIME listing");
        };
        let list = std::str::from_utf8(map.get(".").unwrap()).unwrap();
        let offered: Vec<&str> = list.split_whitespace().collect();
        assert_eq!(pick_preferred_mime(&offered).as_deref(), Some("image/png"));

        // Verify permission denial is surfaced distinctly
        assert_eq!(
            parse_osc5522_packets(b"\x1b]5522;type=read:status=EPERM\x1b\\"),
            Osc5522ParseState::Denied("EPERM".to_string())
        );

        // Plain text stream still works cleanly
        let text_b64 = base64_encode(b"pasted over ssh!");
        let txt_stream = format!(
            "\x1b]5522;type=read:status=OK\x1b\\\
             \x1b]5522;type=read:status=DATA:mime={mime_txt};{text_b64}\x1b\\\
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
