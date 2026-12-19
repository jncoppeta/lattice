use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use alacritty_terminal::event::{Event as AlacEvent, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll as AlacScroll};
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::cell::Flags as AlacFlags;
use alacritty_terminal::term::{Config as AlacConfig, Term, TermDamage, TermMode};
use alacritty_terminal::vte::ansi::{
    Color as AlacColor, NamedColor, Processor as AlacProcessor, Rgb as AlacRgb,
};
use lattice_core::terminal::{
    DirtyRow, ScreenSnapshot, TerminalCell, TerminalColor, TerminalEmulator,
};
use lattice_ipc::{
    PtyFrame, PtyFrameType, encode_row_binary, encode_screen_diff_binary,
    encode_screen_snapshot_binary, verify_same_user_peer,
};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde::{Deserialize, Serialize};
use serde_json::json;
use thiserror::Error;
use tokio::io::AsyncWriteExt;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, watch};

#[cfg(feature = "ghostty")]
pub mod ghostty;
#[cfg(feature = "ghostty")]
pub use ghostty::GhosttyEmulator;

#[cfg(feature = "ghostty")]
type ActiveEmulator = GhosttyEmulator;
#[cfg(not(feature = "ghostty"))]
type ActiveEmulator = AlacrittyEmulator;

/// Returns the active VT emulator engine compiled into `lattice-pty`.
pub fn emulator_engine_name() -> &'static str {
    #[cfg(feature = "ghostty")]
    {
        "libghostty-vt"
    }
    #[cfg(not(feature = "ghostty"))]
    {
        "alacritty_terminal"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollOutcome {
    ScrolledViewport,
    ForwardMouseWheel,
    ForwardAltArrows,
    NoOp,
}

#[derive(Debug, Error)]
pub enum PtyError {
    #[error("pty error: {0}")]
    Pty(String),
    #[error("seat '{0}' has no active PTY")]
    SeatNotFound(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

// ============================================================================
// AlacrittyEmulator: v1 pure-Rust TerminalEmulator implementation (ADR-0019)
// ============================================================================
#[derive(Clone, Copy)]
struct GridSize {
    cols: usize,
    rows: usize,
}

impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

#[derive(Clone, Default)]
struct PtyReplyListener {
    pending_writes: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl PtyReplyListener {
    fn drain(&self) -> Vec<Vec<u8>> {
        let mut q = self.pending_writes.lock().unwrap();
        std::mem::take(&mut *q)
    }
}

impl EventListener for PtyReplyListener {
    fn send_event(&self, event: AlacEvent) {
        match event {
            // Answer terminal capability / cursor position queries (DSR \x1b[6n, DA1 \x1b[c, etc.)
            // Required by interactive full-screen TUIs like `codex` and `opencode`!
            AlacEvent::PtyWrite(text) => {
                self.pending_writes
                    .lock()
                    .unwrap()
                    .push(text.into_bytes());
            }
            // Answer OSC 10/11 foreground/background color queries immediately so TUIs don't stall
            AlacEvent::ColorRequest(index, formatter) => {
                let rgb = if index == NamedColor::Background as usize {
                    AlacRgb { r: 16, g: 18, b: 24 }
                } else {
                    AlacRgb { r: 230, g: 235, b: 245 }
                };
                let reply = formatter(rgb);
                self.pending_writes
                    .lock()
                    .unwrap()
                    .push(reply.into_bytes());
            }
            _ => {}
        }
    }
}

pub struct AlacrittyEmulator {
    term: Term<PtyReplyListener>,
    listener: PtyReplyListener,
    processor: AlacProcessor,
    cols: u16,
    rows: u16,
}

impl AlacrittyEmulator {
    pub fn new(cols: u16, rows: u16) -> Self {
        let size = GridSize {
            cols: cols.max(1) as usize,
            rows: rows.max(1) as usize,
        };
        let listener = PtyReplyListener::default();
        Self {
            term: Term::new(AlacConfig::default(), &size, listener.clone()),
            listener,
            processor: AlacProcessor::new(),
            cols: cols.max(1),
            rows: rows.max(1),
        }
    }

    pub fn take_pty_replies(&self) -> Vec<Vec<u8>> {
        self.listener.drain()
    }

    pub fn scroll_or_route(&mut self, delta: i32) -> ScrollOutcome {
        let mode = *self.term.mode();
        if delta == i32::MAX {
            self.term.scroll_display(AlacScroll::Bottom);
            return ScrollOutcome::ScrolledViewport;
        }
        if mode.intersects(TermMode::MOUSE_MODE) {
            return ScrollOutcome::ForwardMouseWheel;
        }
        if mode.contains(TermMode::ALT_SCREEN) {
            return ScrollOutcome::ForwardAltArrows;
        }
        if delta == i32::MIN {
            self.term.scroll_display(AlacScroll::Top);
        } else {
            // alacritty Scroll::Delta: positive = scroll up into history
            self.term.scroll_display(AlacScroll::Delta(-delta));
        }
        ScrollOutcome::ScrolledViewport
    }

    pub fn scroll_to_bottom(&mut self) {
        self.term.scroll_display(AlacScroll::Bottom);
    }

    fn read_row(&self, row: usize) -> Vec<TerminalCell> {
        let grid = self.term.grid();
        let mut cells = Vec::with_capacity(self.cols as usize);
        for col in 0..self.cols as usize {
            let cell = &grid[Point::new(Line(row as i32), Column(col))];
            let flags = cell.flags;
            let mut text = String::new();
            if !flags.contains(AlacFlags::WIDE_CHAR_SPACER) {
                text.push(cell.c);
                if let Some(zw) = cell.zerowidth() {
                    for &ch in zw {
                        text.push(ch);
                    }
                }
            }
            cells.push(TerminalCell {
                text,
                fg: map_color(cell.fg),
                bg: map_color(cell.bg),
                bold: flags.contains(AlacFlags::BOLD),
                italic: flags.contains(AlacFlags::ITALIC),
                underline: flags.intersects(
                    AlacFlags::UNDERLINE
                        | AlacFlags::DOUBLE_UNDERLINE
                        | AlacFlags::UNDERCURL
                        | AlacFlags::DOTTED_UNDERLINE
                        | AlacFlags::DASHED_UNDERLINE,
                ),
                inverse: flags.contains(AlacFlags::INVERSE),
            });
        }
        cells
    }
}

impl TerminalEmulator for AlacrittyEmulator {
    fn feed(&mut self, bytes: &[u8]) {
        self.processor.advance(&mut self.term, bytes);
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        self.term.resize(GridSize {
            cols: cols as usize,
            rows: rows as usize,
        });
        self.cols = cols;
        self.rows = rows;
    }

    fn cursor(&self) -> (u16, u16) {
        let pt = self.term.grid().cursor.point;
        (pt.column.0 as u16, pt.line.0 as u16)
    }

    fn snapshot(&mut self) -> ScreenSnapshot {
        let mut grid = Vec::with_capacity(self.rows as usize);
        for r in 0..self.rows as usize {
            grid.push(self.read_row(r));
        }
        let (cursor_x, cursor_y) = self.cursor();
        self.term.reset_damage();
        ScreenSnapshot {
            cols: self.cols,
            rows: self.rows,
            cursor_x,
            cursor_y,
            grid,
        }
    }

    fn take_dirty_rows(&mut self) -> Vec<DirtyRow> {
        let dirty_indices: Vec<usize> = match self.term.damage() {
            TermDamage::Full => (0..self.rows as usize).collect(),
            TermDamage::Partial(iter) => iter.map(|d| d.line).collect(),
        };
        let mut out = Vec::with_capacity(dirty_indices.len());
        for line in dirty_indices {
            if line < self.rows as usize {
                out.push(DirtyRow {
                    row: line as u16,
                    cells: self.read_row(line),
                });
            }
        }
        self.term.reset_damage();
        out
    }
}

fn map_color(c: AlacColor) -> TerminalColor {
    match c {
        AlacColor::Spec(rgb) => TerminalColor::Rgb(rgb.r, rgb.g, rgb.b),
        AlacColor::Indexed(i) => TerminalColor::Indexed(i),
        AlacColor::Named(named) => match named {
            NamedColor::Black => TerminalColor::Indexed(0),
            NamedColor::Red => TerminalColor::Indexed(1),
            NamedColor::Green => TerminalColor::Indexed(2),
            NamedColor::Yellow => TerminalColor::Indexed(3),
            NamedColor::Blue => TerminalColor::Indexed(4),
            NamedColor::Magenta => TerminalColor::Indexed(5),
            NamedColor::Cyan => TerminalColor::Indexed(6),
            NamedColor::White => TerminalColor::Indexed(7),
            NamedColor::BrightBlack => TerminalColor::Indexed(8),
            NamedColor::BrightRed => TerminalColor::Indexed(9),
            NamedColor::BrightGreen => TerminalColor::Indexed(10),
            NamedColor::BrightYellow => TerminalColor::Indexed(11),
            NamedColor::BrightBlue => TerminalColor::Indexed(12),
            NamedColor::BrightMagenta => TerminalColor::Indexed(13),
            NamedColor::BrightCyan => TerminalColor::Indexed(14),
            NamedColor::BrightWhite => TerminalColor::Indexed(15),
            _ => TerminalColor::Default,
        },
    }
}

// ============================================================================
// PtyManager: Seat-scoped PTY lifecycle + env scrubbing (SEC-04, AT-02)
// ============================================================================
#[derive(Debug, Clone)]
pub struct PtySpawnSpec {
    pub seat_id: String,
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub cols: u16,
    pub rows: u16,
    /// Explicit environment additions (Seat-scoped tokens & paths).
    pub env: HashMap<String, String>,
    /// Environment variables to scrub before spawn (e.g. `OPENAI_BASE_URL` for native subscription mode).
    pub env_remove: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum PtyEvent {
    Output(Vec<u8>),
    ClipboardWrite(String),
    Exited(Option<i32>),
}

const MAX_OSC52_BYTES: usize = 100 * 1024;
const MAX_OSC52_ENCODED_LEN: usize = (MAX_OSC52_BYTES / 3 + 2) * 4;

/// Streaming scanner for child-pane OSC 52 clipboard writes (`\x1b]52;<sel>;<b64>(\x07|\x1b\\)`)
/// and DECSET/DECRST 2004 bracketed paste mode (`\x1b[?2004h` / `\x1b[?2004l`).
#[derive(Default)]
struct OutputProtocolScanner {
    in_osc52: bool,
    osc_buf: Vec<u8>,
    osc_overflow: bool,
    pending_esc: bool,
    osc_prefix_match: usize,
    tail: Vec<u8>,
}

impl OutputProtocolScanner {
    fn feed(&mut self, chunk: &[u8], bracketed_paste: &AtomicBool) -> Vec<String> {
        let mut writes = Vec::new();
        // Fast DECSET/DECRST 2004 scan across chunk boundaries
        let mut combined = Vec::with_capacity(self.tail.len() + chunk.len());
        combined.extend_from_slice(&self.tail);
        combined.extend_from_slice(chunk);
        let mut pos = 0usize;
        while pos + 8 <= combined.len() {
            if combined[pos] == 0x1b && combined[pos + 1] == b'[' && combined[pos + 2] == b'?' {
                if combined[pos..].starts_with(b"\x1b[?2004h") {
                    bracketed_paste.store(true, Ordering::Relaxed);
                    pos += 8;
                    continue;
                }
                if combined[pos..].starts_with(b"\x1b[?2004l") {
                    bracketed_paste.store(false, Ordering::Relaxed);
                    pos += 8;
                    continue;
                }
            }
            pos += 1;
        }
        let keep = combined.len().min(7);
        self.tail.clear();
        self.tail.extend_from_slice(&combined[combined.len() - keep..]);

        // Byte-by-byte streaming OSC 52 extraction (handles arbitrary chunk splits!)
        const OSC52_PREFIX: &[u8] = b"\x1b]52;";
        for &b in chunk {
            if self.in_osc52 {
                if self.pending_esc {
                    self.pending_esc = false;
                    if b == b'\\' {
                        if !self.osc_overflow
                            && let Some(text) = parse_osc52_payload(&self.osc_buf)
                        {
                            writes.push(text);
                        }
                        self.in_osc52 = false;
                        self.osc_buf.clear();
                        self.osc_overflow = false;
                        continue;
                    } else {
                        self.in_osc52 = false;
                        self.osc_buf.clear();
                        self.osc_overflow = false;
                        self.osc_prefix_match = usize::from(b == OSC52_PREFIX[0]);
                        continue;
                    }
                }
                if b == 0x07 {
                    if !self.osc_overflow
                        && let Some(text) = parse_osc52_payload(&self.osc_buf)
                    {
                        writes.push(text);
                    }
                    self.in_osc52 = false;
                    self.osc_buf.clear();
                    self.osc_overflow = false;
                } else if b == 0x1b {
                    self.pending_esc = true;
                } else if !self.osc_overflow {
                    if self.osc_buf.len() < MAX_OSC52_ENCODED_LEN + 16 {
                        self.osc_buf.push(b);
                    } else {
                        self.osc_overflow = true;
                    }
                }
                continue;
            }
            if b == OSC52_PREFIX[self.osc_prefix_match] {
                self.osc_prefix_match += 1;
                if self.osc_prefix_match == OSC52_PREFIX.len() {
                    self.osc_prefix_match = 0;
                    self.in_osc52 = true;
                    self.osc_buf.clear();
                    self.osc_overflow = false;
                    self.pending_esc = false;
                }
            } else {
                self.osc_prefix_match = usize::from(b == OSC52_PREFIX[0]);
            }
        }
        writes
    }
}

fn decode_base64_bytes(input: &[u8]) -> Option<Vec<u8>> {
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

fn parse_osc52_payload(payload: &[u8]) -> Option<String> {
    let sep = payload.iter().position(|&b| b == b';')?;
    let encoded = &payload[sep + 1..];
    if encoded.is_empty() || encoded == b"?" || encoded.len() > MAX_OSC52_ENCODED_LEN {
        return None;
    }
    let decoded = decode_base64_bytes(encoded)?;
    if decoded.len() > MAX_OSC52_BYTES {
        return None;
    }
    String::from_utf8(decoded).ok()
}

/// Format clipboard text for a PTY according to live DECSET 2004 bracketed-paste mode,
/// sanitizing any embedded `\x1b[201~` end-bracket marker to prevent escape injection.
pub fn format_paste_bytes(text: &str, bracketed_paste: bool) -> Vec<u8> {
    if bracketed_paste {
        let safe = text.replace("\x1b[201~", " [201~");
        let mut out = Vec::with_capacity(safe.len() + 12);
        out.extend_from_slice(b"\x1b[200~");
        out.extend_from_slice(safe.as_bytes());
        out.extend_from_slice(b"\x1b[201~");
        out
    } else {
        text.replace("\r\n", "\r").into_bytes()
    }
}

struct SeatPtyInner {
    emulator: Mutex<ActiveEmulator>,
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    writer_tx: Mutex<Option<std::sync::mpsc::Sender<Vec<u8>>>>,
    alive: Mutex<bool>,
    exit_code: Mutex<Option<i32>>,
    bracketed_paste: AtomicBool,
    events: broadcast::Sender<PtyEvent>,
    pid: Mutex<Option<u32>>,
}

#[derive(Clone, Default)]
pub struct PtyManager {
    seats: Arc<Mutex<HashMap<String, Arc<SeatPtyInner>>>>,
}

impl PtyManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates or replaces a synthetic/headless terminal buffer for a Seat running
    /// in `structured_stream` mode so the TUI can still attach over `pty.sock`.
    pub fn ensure_virtual_screen(&self, seat_id: &str, cols: u16, rows: u16) {
        let mut map = self.seats.lock().unwrap();
        map.entry(seat_id.to_string()).or_insert_with(|| {
            let (tx, _) = broadcast::channel(256);
            Arc::new(SeatPtyInner {
                emulator: Mutex::new(ActiveEmulator::new(cols, rows)),
                master: Mutex::new(None),
                writer_tx: Mutex::new(None),
                alive: Mutex::new(true),
                exit_code: Mutex::new(None),
                bracketed_paste: AtomicBool::new(false),
                events: tx,
                pid: Mutex::new(None),
            })
        });
    }

    /// Feeds structured-stream output into a Seat's virtual terminal screen and live subscribers.
    pub fn feed_virtual(&self, seat_id: &str, bytes: &[u8]) {
        let seat = {
            let map = self.seats.lock().unwrap();
            map.get(seat_id).cloned()
        };
        if let Some(s) = seat {
            s.emulator.lock().unwrap().feed(bytes);
            let _ = s.events.send(PtyEvent::Output(bytes.to_vec()));
        }
    }

    pub fn mark_virtual_exited(&self, seat_id: &str, code: i32) {
        let seat = {
            let map = self.seats.lock().unwrap();
            map.get(seat_id).cloned()
        };
        if let Some(s) = seat {
            *s.alive.lock().unwrap() = false;
            *s.exit_code.lock().unwrap() = Some(code);
            let _ = s.events.send(PtyEvent::Exited(Some(code)));
        }
    }

    /// Spawns a real POSIX PTY process for a Seat with mandatory `control.token` scrubbing (`SEC-04`).
    pub fn spawn(&self, spec: PtySpawnSpec) -> Result<Option<u32>, PtyError> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: spec.rows.max(1),
                cols: spec.cols.max(1),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| PtyError::Pty(e.to_string()))?;

        let mut cmd = CommandBuilder::new(&spec.program);
        for arg in &spec.args {
            cmd.arg(arg);
        }
        cmd.cwd(&spec.cwd);
        // Mandatory scrubbing of daemon control token (SEC-04) + outer mux/server leakage
        cmd.env_remove("LATTICE_CONTROL_TOKEN");
        for outer in [
            "HERDR_ENV",
            "HERDR_PANE_ID",
            "HERDR_TAB_ID",
            "HERDR_WORKSPACE_ID",
            "HERDR_SOCKET_PATH",
            "HERDR_BIN_PATH",
            "PORT",
            "HOST",
        ] {
            cmd.env_remove(outer);
        }
        for k in &spec.env_remove {
            cmd.env_remove(k);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("LATTICE_ENV", "1");
        cmd.env("TERM_PROGRAM", "lattice");
        cmd.env("LATTICE_SEAT_ID", &spec.seat_id);
        for (k, v) in &spec.env {
            cmd.env(k, v);
        }

        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| PtyError::Pty(e.to_string()))?;
        let pid = child.process_id();
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| PtyError::Pty(e.to_string()))?;
        let mut writer = pair
            .master
            .take_writer()
            .map_err(|e| PtyError::Pty(e.to_string()))?;

        // Dedicated non-blocking PTY writer OS thread so Tokio workers NEVER block on ptmx writes
        let (writer_tx, writer_rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let _ = thread::Builder::new()
            .name("lattice-pty-writer".to_string())
            .spawn(move || {
                while let Ok(chunk) = writer_rx.recv() {
                    if writer.write_all(&chunk).is_err() {
                        break;
                    }
                    // Coalesce any immediately queued bytes before flushing
                    while let Ok(more) = writer_rx.try_recv() {
                        if writer.write_all(&more).is_err() {
                            return;
                        }
                    }
                    if writer.flush().is_err() {
                        break;
                    }
                }
            });

        let (tx, _) = broadcast::channel(512);
        let inner = Arc::new(SeatPtyInner {
            emulator: Mutex::new(ActiveEmulator::new(spec.cols, spec.rows)),
            master: Mutex::new(Some(pair.master)),
            writer_tx: Mutex::new(Some(writer_tx)),
            alive: Mutex::new(true),
            exit_code: Mutex::new(None),
            bracketed_paste: AtomicBool::new(false),
            events: tx,
            pid: Mutex::new(pid),
        });

        // Drop any replaced SeatPtyInner OUTSIDE `self.seats` mutex to avoid nested lock/drop stalls.
        let _replaced = {
            self.seats
                .lock()
                .unwrap()
                .insert(spec.seat_id.clone(), inner.clone())
        };
        drop(_replaced);

        let reader_inner = inner.clone();
        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            let mut scanner = OutputProtocolScanner::default();
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let chunk = buf[..n].to_vec();
                let osc52_writes = scanner.feed(&chunk, &reader_inner.bracketed_paste);
                let replies = {
                    let mut emu = reader_inner.emulator.lock().unwrap();
                    emu.feed(&chunk);
                    emu.take_pty_replies()
                };
                if !replies.is_empty()
                    && let Some(wtx) = reader_inner.writer_tx.lock().unwrap().as_ref()
                {
                    for rep in replies {
                        let _ = wtx.send(rep);
                    }
                }
                for clip in osc52_writes {
                    let _ = reader_inner.events.send(PtyEvent::ClipboardWrite(clip));
                }
                let _ = reader_inner.events.send(PtyEvent::Output(chunk));
            }
            let code = child.wait().ok().map(|s| s.exit_code() as i32);
            *reader_inner.alive.lock().unwrap() = false;
            *reader_inner.exit_code.lock().unwrap() = code;
            let _ = reader_inner.writer_tx.lock().unwrap().take();
            let _ = reader_inner.events.send(PtyEvent::Exited(code));
        });

        Ok(pid)
    }

    pub fn write_input(&self, seat_id: &str, bytes: &[u8]) -> Result<(), PtyError> {
        let inner = self
            .seats
            .lock()
            .unwrap()
            .get(seat_id)
            .cloned()
            .ok_or_else(|| PtyError::SeatNotFound(seat_id.to_string()))?;
        // Snap scrollback viewport back to live bottom on keyboard input (like Ghostty/iTerm2)
        if !bytes.starts_with(b"\x1b[<") {
            inner.emulator.lock().unwrap().scroll_to_bottom();
        }
        let wguard = inner.writer_tx.lock().unwrap();
        if let Some(wtx) = wguard.as_ref() {
            let _ = wtx.send(bytes.to_vec());
        }
        Ok(())
    }

    /// Writes pasted text honoring the pane's live DECSET 2004 bracketed-paste state
    /// and sanitizing any embedded `\x1b[201~` end-bracket marker.
    pub fn write_paste(&self, seat_id: &str, text: &str) -> Result<(), PtyError> {
        let inner = self
            .seats
            .lock()
            .unwrap()
            .get(seat_id)
            .cloned()
            .ok_or_else(|| PtyError::SeatNotFound(seat_id.to_string()))?;
        inner.emulator.lock().unwrap().scroll_to_bottom();
        let bp = inner.bracketed_paste.load(Ordering::Relaxed);
        let bytes = format_paste_bytes(text, bp);
        let wguard = inner.writer_tx.lock().unwrap();
        if let Some(wtx) = wguard.as_ref() {
            let _ = wtx.send(bytes);
        }
        Ok(())
    }

    /// Handles a mouse-wheel or Shift+PageUp/PageDown scroll inside a Seat PTY:
    /// - If the child TUI enabled mouse tracking (e.g. OpenCode), forwards SGR wheel sequences.
    /// - If the child is on alternate screen without mouse tracking, forwards Up/Down arrows.
    /// - Otherwise (e.g. Codex CLI inline mode), scrolls `libghostty-vt`'s 2 MiB scrollback buffer!
    /// Returns `true` when the emulator viewport moved and needs an immediate screen diff push.
    pub fn scroll(&self, seat_id: &str, delta: i32, col: u16, row: u16) -> Result<bool, PtyError> {
        let inner = self
            .seats
            .lock()
            .unwrap()
            .get(seat_id)
            .cloned()
            .ok_or_else(|| PtyError::SeatNotFound(seat_id.to_string()))?;
        let outcome = inner.emulator.lock().unwrap().scroll_or_route(delta);
        match outcome {
            ScrollOutcome::ScrolledViewport => Ok(true),
            ScrollOutcome::ForwardMouseWheel => {
                let button = if delta < 0 { 64 } else { 65 };
                let c = col.max(1);
                let r = row.max(1);
                let repeats = if delta.abs() >= 10 { 4 } else { 1 };
                let mut seq = Vec::new();
                for _ in 0..repeats {
                    seq.extend_from_slice(format!("\x1b[<{button};{c};{r}M").as_bytes());
                }
                if let Some(wtx) = inner.writer_tx.lock().unwrap().as_ref() {
                    let _ = wtx.send(seq);
                }
                Ok(false)
            }
            ScrollOutcome::ForwardAltArrows => {
                let arrow: &[u8] = if delta < 0 { b"\x1b[A" } else { b"\x1b[B" };
                let repeats = delta.unsigned_abs().clamp(1, 5);
                let mut seq = Vec::with_capacity(arrow.len() * repeats as usize);
                for _ in 0..repeats {
                    seq.extend_from_slice(arrow);
                }
                if let Some(wtx) = inner.writer_tx.lock().unwrap().as_ref() {
                    let _ = wtx.send(seq);
                }
                Ok(false)
            }
            ScrollOutcome::NoOp => Ok(false),
        }
    }

    pub fn resize(&self, seat_id: &str, cols: u16, rows: u16) -> Result<(), PtyError> {
        let inner = self
            .seats
            .lock()
            .unwrap()
            .get(seat_id)
            .cloned()
            .ok_or_else(|| PtyError::SeatNotFound(seat_id.to_string()))?;
        if let Some(master) = inner.master.lock().unwrap().as_mut() {
            let _ = master.resize(PtySize {
                rows: rows.max(1),
                cols: cols.max(1),
                pixel_width: 0,
                pixel_height: 0,
            });
        }
        inner.emulator.lock().unwrap().resize(cols, rows);
        Ok(())
    }

    pub fn snapshot(&self, seat_id: &str) -> Result<(ScreenSnapshot, bool), PtyError> {
        let inner = self
            .seats
            .lock()
            .unwrap()
            .get(seat_id)
            .cloned()
            .ok_or_else(|| PtyError::SeatNotFound(seat_id.to_string()))?;
        let snap = inner.emulator.lock().unwrap().snapshot();
        let alive = *inner.alive.lock().unwrap();
        Ok((snap, alive))
    }

    /// Paint saved screen text into the emulator only. The seat process does not see it.
    pub fn replay_history(&self, seat_id: &str, text: &str) {
        let Some(inner) = self.seats.lock().unwrap().get(seat_id).cloned() else {
            return;
        };
        let mut bytes = text.replace('\n', "\r\n");
        if !bytes.ends_with("\r\n") {
            bytes.push_str("\r\n");
        }
        inner.emulator.lock().unwrap().feed(bytes.as_bytes());
    }

    pub fn is_alive(&self, seat_id: &str) -> bool {
        self.seats
            .lock()
            .unwrap()
            .get(seat_id)
            .map(|s| *s.alive.lock().unwrap())
            .unwrap_or(false)
    }

    /// Returns `true` ONLY when a real OS PTY process (not a synthetic virtual log screen) is alive.
    pub fn has_real_pty(&self, seat_id: &str) -> bool {
        self.seats
            .lock()
            .unwrap()
            .get(seat_id)
            .map(|s| *s.alive.lock().unwrap() && s.pid.lock().unwrap().is_some())
            .unwrap_or(false)
    }

    pub fn pid(&self, seat_id: &str) -> Option<u32> {
        self.seats
            .lock()
            .unwrap()
            .get(seat_id)
            .and_then(|s| *s.pid.lock().unwrap())
    }

    pub fn kill(&self, seat_id: &str) {
        if let Some(pid) = self.pid(seat_id) {
            unsafe {
                libc::kill(pid as i32, libc::SIGTERM);
            }
        }
    }

    pub fn kill_all(&self) {
        let pids: Vec<u32> = self
            .seats
            .lock()
            .unwrap()
            .values()
            .filter_map(|s| *s.pid.lock().unwrap())
            .collect();
        for pid in pids {
            unsafe {
                libc::kill(pid as i32, libc::SIGTERM);
            }
        }
    }

    pub fn subscribe(&self, seat_id: &str) -> Result<broadcast::Receiver<PtyEvent>, PtyError> {
        let inner = self
            .seats
            .lock()
            .unwrap()
            .get(seat_id)
            .cloned()
            .ok_or_else(|| PtyError::SeatNotFound(seat_id.to_string()))?;
        Ok(inner.events.subscribe())
    }
}

// ============================================================================
// Binary `pty.sock` Server (reference/socket-api.md §3.2)
// ============================================================================
#[derive(Debug, Deserialize, Serialize)]
pub struct AuthAttachPayload {
    pub control_token: String,
    pub seat_id: String,
    #[serde(default = "default_mode")]
    pub mode: String,
    pub cols: Option<u16>,
    pub rows: Option<u16>,
}

fn default_mode() -> String {
    "screen_state".to_string()
}

pub fn spawn_pty_socket_server(
    runtime_dir: &Path,
    control_token: String,
    pty_manager: PtyManager,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<tokio::task::JoinHandle<()>, std::io::Error> {
    let sock_path = runtime_dir.join("pty.sock");
    let _ = fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path)?;
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))?;
    let cleanup = sock_path.clone();

    Ok(tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                accepted = listener.accept() => {
                    if let Ok((stream, _)) = accepted {
                        let tok = control_token.clone();
                        let mgr = pty_manager.clone();
                        tokio::spawn(async move {
                            let _ = handle_pty_client(stream, tok, mgr).await;
                        });
                    }
                }
            }
        }
        let _ = fs::remove_file(cleanup);
    }))
}

async fn handle_pty_client(
    stream: UnixStream,
    control_token: String,
    pty_manager: PtyManager,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    verify_same_user_peer(&stream)?;
    let (mut reader, mut writer) = stream.into_split();

    let first = PtyFrame::read_from(&mut reader).await?;
    if first.frame_type != PtyFrameType::AuthAttach {
        let err = PtyFrame {
            frame_type: PtyFrameType::Error,
            flags: 0,
            stream_id: 0,
            payload: serde_json::to_vec(&json!({"code":"UNAUTHORIZED","message":"expected AUTH_ATTACH"}))?,
        };
        writer.write_all(&err.encode()?).await?;
        return Ok(());
    }

    let attach: AuthAttachPayload = serde_json::from_slice(&first.payload)?;
    if attach.control_token != control_token {
        let err = PtyFrame {
            frame_type: PtyFrameType::Error,
            flags: 0,
            stream_id: 0,
            payload: serde_json::to_vec(&json!({"code":"UNAUTHORIZED","message":"invalid control_token"}))?,
        };
        writer.write_all(&err.encode()?).await?;
        return Ok(());
    }

    let mut rx = match pty_manager.subscribe(&attach.seat_id) {
        Ok(rx) => rx,
        Err(_) => {
            let err = PtyFrame {
                frame_type: PtyFrameType::Error,
                flags: 0,
                stream_id: 0,
                payload: serde_json::to_vec(&json!({"code":"SEAT_NOT_FOUND","message":"no PTY for seat"}))?,
            };
            writer.write_all(&err.encode()?).await?;
            return Ok(());
        }
    };

    if let (Some(c), Some(r)) = (attach.cols, attach.rows) {
        let _ = pty_manager.resize(&attach.seat_id, c, r);
    }

    let (snap, alive) = match pty_manager.snapshot(&attach.seat_id) {
        Ok(s) => s,
        Err(_) => {
            let err = PtyFrame {
                frame_type: PtyFrameType::Error,
                flags: 0,
                stream_id: 0,
                payload: serde_json::to_vec(&json!({"code":"SEAT_NOT_FOUND","message":"no PTY for seat"}))?,
            };
            writer.write_all(&err.encode()?).await?;
            return Ok(());
        }
    };
    let ok = PtyFrame {
        frame_type: PtyFrameType::AuthOk,
        flags: 0,
        stream_id: 1,
        payload: serde_json::to_vec(&json!({
            "stream_id": 1,
            "seat_id": attach.seat_id,
            "process_alive": alive,
            "vt_engine": emulator_engine_name(),
        }))?,
    };
    writer.write_all(&ok.encode()?).await?;

    // Send initial compact binary SCREEN_SNAPSHOT immediately on attach/reattach (AT-02)
    let mut last_rows_bin: Vec<Vec<u8>> = snap
        .grid
        .iter()
        .map(|row| {
            let mut b = Vec::with_capacity(row.len() + 4);
            encode_row_binary(row, &mut b);
            b
        })
        .collect();
    let mut last_cursor = (snap.cursor_x, snap.cursor_y);
    let mut last_dims = (snap.cols, snap.rows);

    let init_snap = PtyFrame {
        frame_type: PtyFrameType::ScreenSnapshot,
        flags: 1, // bit 0 = compact binary encoding
        stream_id: 1,
        payload: encode_screen_snapshot_binary(&snap),
    };
    writer.write_all(&init_snap.encode()?).await?;
    writer.flush().await?;

    // If the child process already exited before this client attached, emit StreamEof immediately
    // so the browser/TUI knows the shell exited instead of appearing frozen and swallowing input.
    if !alive {
        let eof = PtyFrame {
            frame_type: PtyFrameType::StreamEof,
            flags: 0,
            stream_id: 1,
            payload: serde_json::to_vec(&json!({"reason":"process_exited","exit_code":null}))?,
        };
        let _ = writer.write_all(&eof.encode()?).await;
        let _ = writer.flush().await;
        return Ok(());
    }

    let raw_mode = attach.mode == "raw_pty";
    let mut dirty = false;
    let mut last_flush = std::time::Instant::now();
    let mut flush_interval = tokio::time::interval(std::time::Duration::from_millis(8));
    flush_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let emit_diff_or_snap = |snap: &ScreenSnapshot,
                             last_rows: &mut Vec<Vec<u8>>,
                             last_cur: &mut (u16, u16),
                             last_d: &mut (u16, u16)|
     -> Option<PtyFrame> {
        let dims = (snap.cols, snap.rows);
        let cur = (snap.cursor_x, snap.cursor_y);
        if dims != *last_d || snap.grid.len() != last_rows.len() {
            *last_d = dims;
            *last_cur = cur;
            *last_rows = snap
                .grid
                .iter()
                .map(|row| {
                    let mut b = Vec::with_capacity(row.len() + 4);
                    encode_row_binary(row, &mut b);
                    b
                })
                .collect();
            return Some(PtyFrame {
                frame_type: PtyFrameType::ScreenSnapshot,
                flags: 1,
                stream_id: 1,
                payload: encode_screen_snapshot_binary(snap),
            });
        }

        let mut changed: Vec<(u16, Vec<u8>)> = Vec::new();
        let mut row_scratch: Vec<u8> = Vec::with_capacity(256);
        for (idx, row) in snap.grid.iter().enumerate() {
            row_scratch.clear();
            encode_row_binary(row, &mut row_scratch);
            if last_rows[idx] != row_scratch {
                last_rows[idx].clear();
                last_rows[idx].extend_from_slice(&row_scratch);
                changed.push((idx as u16, row_scratch.clone()));
            }
        }
        if changed.is_empty() && cur == *last_cur {
            return None;
        }
        *last_cur = cur;
        Some(PtyFrame {
            frame_type: PtyFrameType::ScreenDiff,
            flags: 1,
            stream_id: 1,
            payload: encode_screen_diff_binary(snap.cols, snap.rows, snap.cursor_x, snap.cursor_y, &changed),
        })
    };

    loop {
        tokio::select! {
            biased;
            inbound = PtyFrame::read_from(&mut reader) => {
                match inbound {
                    Ok(frame) => match frame.frame_type {
                        PtyFrameType::PtyInput => {
                            if pty_manager.write_input(&attach.seat_id, &frame.payload).is_err()
                                && !matches!(pty_manager.snapshot(&attach.seat_id), Ok((_, true)))
                            {
                                let eof = PtyFrame {
                                    frame_type: PtyFrameType::StreamEof,
                                    flags: 0,
                                    stream_id: 1,
                                    payload: serde_json::to_vec(&json!({"reason":"process_exited","exit_code":null}))?,
                                };
                                let _ = writer.write_all(&eof.encode()?).await;
                                let _ = writer.flush().await;
                                break;
                            }
                        }
                        PtyFrameType::PtyPaste => {
                            if let Ok(text) = std::str::from_utf8(&frame.payload) {
                                let _ = pty_manager.write_paste(&attach.seat_id, text);
                            }
                        }
                        PtyFrameType::PtyResize if frame.payload.len() == 4 => {
                            let cols = u16::from_be_bytes([frame.payload[0], frame.payload[1]]);
                            let rows = u16::from_be_bytes([frame.payload[2], frame.payload[3]]);
                            let _ = pty_manager.resize(&attach.seat_id, cols, rows);
                            if !raw_mode && let Ok((s, _)) = pty_manager.snapshot(&attach.seat_id)
                                && let Some(f) = emit_diff_or_snap(&s, &mut last_rows_bin, &mut last_cursor, &mut last_dims)
                            {
                                writer.write_all(&f.encode()?).await?;
                                writer.flush().await?;
                                last_flush = std::time::Instant::now();
                                dirty = false;
                            }
                        }
                        PtyFrameType::PtyScroll if frame.payload.len() == 8 => {
                            let delta = i32::from_be_bytes([
                                frame.payload[0],
                                frame.payload[1],
                                frame.payload[2],
                                frame.payload[3],
                            ]);
                            let col = u16::from_be_bytes([frame.payload[4], frame.payload[5]]);
                            let row = u16::from_be_bytes([frame.payload[6], frame.payload[7]]);
                            if let Ok(viewport_moved) =
                                pty_manager.scroll(&attach.seat_id, delta, col, row)
                                && viewport_moved
                                && !raw_mode
                                && let Ok((s, _)) = pty_manager.snapshot(&attach.seat_id)
                                && let Some(f) = emit_diff_or_snap(
                                    &s,
                                    &mut last_rows_bin,
                                    &mut last_cursor,
                                    &mut last_dims,
                                )
                            {
                                writer.write_all(&f.encode()?).await?;
                                writer.flush().await?;
                                last_flush = std::time::Instant::now();
                                dirty = false;
                            }
                        }
                        _ => {}
                    },
                    Err(_) => break, // Client detached cleanly — Seat PTY continues! (AT-02)
                }
            }
            ev = rx.recv() => {
                match ev {
                    Ok(PtyEvent::Output(bytes)) => {
                        if raw_mode {
                            let mut coalesced = bytes;
                            let mut pending_clip: Vec<String> = Vec::new();
                            let mut exited_code: Option<Option<i32>> = None;
                            while coalesced.len() < 65536 {
                                match rx.try_recv() {
                                    Ok(PtyEvent::Output(more)) => coalesced.extend_from_slice(&more),
                                    Ok(PtyEvent::ClipboardWrite(t)) => pending_clip.push(t),
                                    Ok(PtyEvent::Exited(c)) => {
                                        exited_code = Some(c);
                                        break;
                                    }
                                    Err(_) => break,
                                }
                            }
                            let frame = PtyFrame {
                                frame_type: PtyFrameType::PtyOutput,
                                flags: 0,
                                stream_id: 1,
                                payload: coalesced,
                            };
                            writer.write_all(&frame.encode()?).await?;
                            for t in pending_clip {
                                let cf = PtyFrame {
                                    frame_type: PtyFrameType::ClipboardWrite,
                                    flags: 0,
                                    stream_id: 1,
                                    payload: t.into_bytes(),
                                };
                                if let Ok(enc) = cf.encode() {
                                    let _ = writer.write_all(&enc).await;
                                }
                            }
                            writer.flush().await?;
                            if let Some(code) = exited_code {
                                let eof = PtyFrame {
                                    frame_type: PtyFrameType::StreamEof,
                                    flags: 0,
                                    stream_id: 1,
                                    payload: serde_json::to_vec(&json!({"reason":"process_exited","exit_code":code}))?,
                                };
                                let _ = writer.write_all(&eof.encode()?).await;
                                let _ = writer.flush().await;
                                break;
                            }
                        } else {
                            // Drain any already-queued burst chunks before snapshotting (eliminates redundant diffs!)
                            let mut exited_code: Option<Option<i32>> = None;
                            loop {
                                match rx.try_recv() {
                                    Ok(PtyEvent::Output(_)) => {}
                                    Ok(PtyEvent::ClipboardWrite(t)) => {
                                        let cf = PtyFrame {
                                            frame_type: PtyFrameType::ClipboardWrite,
                                            flags: 0,
                                            stream_id: 1,
                                            payload: t.into_bytes(),
                                        };
                                        if let Ok(enc) = cf.encode() {
                                            let _ = writer.write_all(&enc).await;
                                        }
                                    }
                                    Ok(PtyEvent::Exited(c)) => {
                                        exited_code = Some(c);
                                        break;
                                    }
                                    Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                                    Err(_) => break,
                                }
                            }
                            if exited_code.is_some()
                                || last_flush.elapsed() >= std::time::Duration::from_millis(8)
                            {
                                if let Ok((s, _)) = pty_manager.snapshot(&attach.seat_id)
                                    && let Some(f) = emit_diff_or_snap(&s, &mut last_rows_bin, &mut last_cursor, &mut last_dims)
                                {
                                    writer.write_all(&f.encode()?).await?;
                                    writer.flush().await?;
                                }
                                last_flush = std::time::Instant::now();
                                dirty = false;
                            } else {
                                dirty = true;
                            }
                            if let Some(code) = exited_code {
                                let eof = PtyFrame {
                                    frame_type: PtyFrameType::StreamEof,
                                    flags: 0,
                                    stream_id: 1,
                                    payload: serde_json::to_vec(&json!({"reason":"process_exited","exit_code":code}))?,
                                };
                                let _ = writer.write_all(&eof.encode()?).await;
                                let _ = writer.flush().await;
                                break;
                            }
                        }
                    }
                    Ok(PtyEvent::ClipboardWrite(text)) => {
                        let clip_frame = PtyFrame {
                            frame_type: PtyFrameType::ClipboardWrite,
                            flags: 0,
                            stream_id: 1,
                            payload: text.into_bytes(),
                        };
                        if let Ok(enc) = clip_frame.encode() {
                            let _ = writer.write_all(&enc).await;
                            let _ = writer.flush().await;
                        }
                    }
                    Ok(PtyEvent::Exited(code)) => {
                        if !raw_mode && dirty && let Ok((s, _)) = pty_manager.snapshot(&attach.seat_id)
                            && let Some(f) = emit_diff_or_snap(&s, &mut last_rows_bin, &mut last_cursor, &mut last_dims)
                        {
                            let _ = writer.write_all(&f.encode()?).await;
                        }
                        let eof = PtyFrame {
                            frame_type: PtyFrameType::StreamEof,
                            flags: 0,
                            stream_id: 1,
                            payload: serde_json::to_vec(&json!({"reason":"process_exited","exit_code":code}))?,
                        };
                        let _ = writer.write_all(&eof.encode()?).await;
                        let _ = writer.flush().await;
                        break;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        dirty = true;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = flush_interval.tick(), if !raw_mode && dirty => {
                dirty = false;
                if let Ok((s, _)) = pty_manager.snapshot(&attach.seat_id)
                    && let Some(f) = emit_diff_or_snap(&s, &mut last_rows_bin, &mut last_cursor, &mut last_dims)
                {
                    writer.write_all(&f.encode()?).await?;
                    writer.flush().await?;
                }
                last_flush = std::time::Instant::now();
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pty_attach_detach_reattach_without_interrupting_process() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = PtyManager::new();
        mgr.spawn(PtySpawnSpec {
            seat_id: "run_1:shell".to_string(),
            program: "sh".to_string(),
            args: vec!["-c".to_string(), "cat".to_string()],
            cwd: tmp.path().to_path_buf(),
            cols: 80,
            rows: 24,
            env: HashMap::new(),
            env_remove: Vec::new(),
        })
        .unwrap();

        let (tx, rx) = watch::channel(false);
        let tok = "ctrl_test_tok".to_string();
        let srv = spawn_pty_socket_server(tmp.path(), tok.clone(), mgr.clone(), rx).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        // Client 1 attaches, writes input, then detaches
        {
            let mut s1 = UnixStream::connect(tmp.path().join("pty.sock")).await.unwrap();
            let attach = PtyFrame {
                frame_type: PtyFrameType::AuthAttach,
                flags: 0,
                stream_id: 0,
                payload: serde_json::to_vec(&AuthAttachPayload {
                    control_token: tok.clone(),
                    seat_id: "run_1:shell".to_string(),
                    mode: "screen_state".to_string(),
                    cols: Some(80),
                    rows: Some(24),
                })
                .unwrap(),
            };
            s1.write_all(&attach.encode().unwrap()).await.unwrap();
            let auth_ok = PtyFrame::read_from(&mut s1).await.unwrap();
            assert_eq!(auth_ok.frame_type, PtyFrameType::AuthOk);
            let snap1 = PtyFrame::read_from(&mut s1).await.unwrap();
            assert_eq!(snap1.frame_type, PtyFrameType::ScreenSnapshot);

            let input = PtyFrame {
                frame_type: PtyFrameType::PtyInput,
                flags: 0,
                stream_id: 1,
                payload: b"DETACH_SURVIVES_TEST\n".to_vec(),
            };
            s1.write_all(&input.encode().unwrap()).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(60)).await;
            // Drop s1 (simulate closing TUI!)
        }

        // Seat process must STILL be alive after client detach (AT-02)
        assert!(mgr.is_alive("run_1:shell"));

        // Client 2 reattaches and immediately receives preserved screen state!
        let mut s2 = UnixStream::connect(tmp.path().join("pty.sock")).await.unwrap();
        let attach = PtyFrame {
            frame_type: PtyFrameType::AuthAttach,
            flags: 0,
            stream_id: 0,
            payload: serde_json::to_vec(&AuthAttachPayload {
                control_token: tok,
                seat_id: "run_1:shell".to_string(),
                mode: "screen_state".to_string(),
                cols: None,
                rows: None,
            })
            .unwrap(),
        };
        s2.write_all(&attach.encode().unwrap()).await.unwrap();
        let auth_ok = PtyFrame::read_from(&mut s2).await.unwrap();
        assert_eq!(auth_ok.frame_type, PtyFrameType::AuthOk);
        let snap_frame = PtyFrame::read_from(&mut s2).await.unwrap();
        let snap: ScreenSnapshot =
            lattice_ipc::decode_screen_snapshot_binary(&snap_frame.payload).unwrap();
        let text: String = snap
            .grid
            .iter()
            .flat_map(|r| r.iter().map(|c| c.text.as_str()))
            .collect();
        assert!(text.contains("DETACH_SURVIVES_TEST"), "reattached screen missing output: {text}");

        let _ = tx.send(true);
        let _ = srv.await;
    }

    #[cfg(feature = "ghostty")]
    #[test]
    fn ghostty_emulator_parses_ansi_backspace_and_dsr_replies() {
        let mut emu = GhosttyEmulator::new(80, 24);
        assert_eq!(emulator_engine_name(), "libghostty-vt");

        // Feed colored text + Backspace edit + DSR cursor position query (\x1b[6n)
        emu.feed(b"\x1b[1;32mHello\x1b[0m World\x08\x08\x08\x08\x08\x1b[KGhostty\x1b[6n");
        let replies = emu.take_pty_replies();
        assert!(
            replies.iter().any(|r| r.starts_with(b"\x1b[1;") && r.ends_with(b"R")),
            "expected DSR cursor position reply from libghostty-vt, got {replies:?}"
        );

        let snap = emu.snapshot();
        assert_eq!(snap.cols, 80);
        assert_eq!(snap.rows, 24);
        let row0: String = snap.grid[0].iter().map(|c| c.text.as_str()).collect();
        assert!(row0.starts_with("Hello Ghostty"), "unexpected row0: {row0:?}");
        assert!(snap.grid[0][0].bold);
        assert_eq!(snap.grid[0][0].fg, TerminalColor::Indexed(2));
        assert_eq!(snap.cursor_x, 13);
        assert_eq!(snap.cursor_y, 0);

        // Next dirty check with no new input should be clean (0 dirty rows)
        assert!(emu.take_dirty_rows().is_empty());

        // Single-line edit should dirty only row 0
        emu.feed(b"\x08\x08!");
        let dirty = emu.take_dirty_rows();
        assert_eq!(dirty.len(), 1);
        assert_eq!(dirty[0].row, 0);

        // Scrollback verification: push >24 lines, scroll up into history, then snap back to bottom
        let mut big = String::new();
        for i in 1..=60 {
            big.push_str(&format!("\r\nLINE_{i:02}"));
        }
        emu.feed(big.as_bytes());
        let at_bottom = emu.snapshot();
        let bottom_txt: String = at_bottom
            .grid
            .iter()
            .flat_map(|r| r.iter().map(|c| c.text.as_str()))
            .collect();
        assert!(bottom_txt.contains("LINE_60"));
        assert!(!bottom_txt.contains("LINE_05"));

        assert_eq!(emu.scroll_or_route(-40), ScrollOutcome::ScrolledViewport);
        let scrolled_up = emu.snapshot();
        let up_txt: String = scrolled_up
            .grid
            .iter()
            .flat_map(|r| r.iter().map(|c| c.text.as_str()))
            .collect();
        assert!(up_txt.contains("LINE_10") || up_txt.contains("LINE_05"), "expected history lines after scrolling up, got: {up_txt}");

        emu.scroll_to_bottom();
        let back_bottom = emu.snapshot();
        let back_txt: String = back_bottom
            .grid
            .iter()
            .flat_map(|r| r.iter().map(|c| c.text.as_str()))
            .collect();
        assert!(back_txt.contains("LINE_60"));
    }

    #[test]
    fn protocol_scanner_extracts_osc52_and_tracks_bracketed_paste() {
        let mut scanner = OutputProtocolScanner::default();
        let bp = AtomicBool::new(false);

        // DECSET 2004 split across two chunks
        let w1 = scanner.feed(b"hello \x1b[?20", &bp);
        assert!(w1.is_empty());
        assert!(!bp.load(Ordering::Relaxed));
        let w2 = scanner.feed(b"04h world", &bp);
        assert!(w2.is_empty());
        assert!(bp.load(Ordering::Relaxed));

        // OSC 52 BEL write split across chunks + query ignored
        let w3 = scanner.feed(b"pre\x1b]52;c;aGVs", &bp);
        assert!(w3.is_empty());
        let w4 = scanner.feed(b"bG8=\x07\x1b]52;c;?\x07", &bp);
        assert_eq!(w4, vec!["hello".to_string()]);

        // OSC 52 ST terminator write + DECRST 2004
        let w5 = scanner.feed(b"\x1b]52;c;d29ybGQ=\x1b\\\x1b[?2004l", &bp);
        assert_eq!(w5, vec!["world".to_string()]);
        assert!(!bp.load(Ordering::Relaxed));

        // format_paste_bytes respects mode 2004 & sanitizes embedded end-bracket
        assert_eq!(
            format_paste_bytes("a\x1b[201~b", true),
            b"\x1b[200~a [201~b\x1b[201~"
        );
        assert_eq!(format_paste_bytes("line1\r\nline2", false), b"line1\rline2");
    }
}
