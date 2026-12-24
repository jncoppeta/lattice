use std::collections::{HashMap, VecDeque};
#[cfg(unix)]
use std::fs;
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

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
    encode_screen_snapshot_binary,
};
#[cfg(unix)]
use lattice_ipc::verify_same_user_peer;
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde::{Deserialize, Serialize};
use serde_json::json;
use thiserror::Error;
use tokio::io::AsyncWriteExt;
#[cfg(unix)]
use tokio::net::UnixListener;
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

/// Output format for non-disruptive full-pane history reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryFormat {
    Text,
    Ansi,
}

/// Options for `PtyManager::read_history` (zero viewport scrolling).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadHistoryOpts {
    pub format: HistoryFormat,
    pub unwrap: bool,
    pub visible_only: bool,
}

impl Default for ReadHistoryOpts {
    fn default() -> Self {
        Self {
            format: HistoryFormat::Text,
            unwrap: false,
            visible_only: false,
        }
    }
}

/// Result of a non-disruptive full-pane history read.
#[derive(Debug, Clone)]
pub struct PaneHistorySnapshot {
    pub lines: Vec<String>,
    pub alt_screen: bool,
    pub scrollback_lines: usize,
    pub viewport_rows: usize,
    pub used_passive_alt_ring: bool,
}

pub(crate) fn format_row_text(cells: &[TerminalCell]) -> String {
    let mut s = String::with_capacity(cells.len());
    for c in cells {
        s.push_str(&c.text);
    }
    s.trim_end().to_string()
}

pub(crate) fn format_row_ansi(cells: &[TerminalCell]) -> String {
    let mut out = String::with_capacity(cells.len() + 32);
    let mut cur_fg = TerminalColor::Default;
    let mut cur_bg = TerminalColor::Default;
    let mut cur_bold = false;
    let mut cur_italic = false;
    let mut cur_underline = false;
    let mut cur_inverse = false;
    let mut any_style = false;

    // Trim trailing default-styled spaces to keep output compact.
    let mut end = cells.len();
    while end > 0 {
        let c = &cells[end - 1];
        if c.text.trim().is_empty()
            && c.bg == TerminalColor::Default
            && !c.inverse
            && !c.underline
        {
            end -= 1;
        } else {
            break;
        }
    }

    for c in &cells[..end] {
        if c.fg != cur_fg
            || c.bg != cur_bg
            || c.bold != cur_bold
            || c.italic != cur_italic
            || c.underline != cur_underline
            || c.inverse != cur_inverse
        {
            let mut codes: Vec<String> = vec!["0".to_string()];
            if c.bold {
                codes.push("1".to_string());
            }
            if c.italic {
                codes.push("3".to_string());
            }
            if c.underline {
                codes.push("4".to_string());
            }
            if c.inverse {
                codes.push("7".to_string());
            }
            match c.fg {
                TerminalColor::Default => {}
                TerminalColor::Indexed(i) => codes.push(format!("38;5;{i}")),
                TerminalColor::Rgb(r, g, b) => codes.push(format!("38;2;{r};{g};{b}")),
            }
            match c.bg {
                TerminalColor::Default => {}
                TerminalColor::Indexed(i) => codes.push(format!("48;5;{i}")),
                TerminalColor::Rgb(r, g, b) => codes.push(format!("48;2;{r};{g};{b}")),
            }
            out.push_str("\x1b[");
            out.push_str(&codes.join(";"));
            out.push('m');
            cur_fg = c.fg;
            cur_bg = c.bg;
            cur_bold = c.bold;
            cur_italic = c.italic;
            cur_underline = c.underline;
            cur_inverse = c.inverse;
            any_style = true;
        }
        out.push_str(&c.text);
    }
    if any_style {
        out.push_str("\x1b[0m");
    }
    out
}

#[cfg_attr(not(feature = "ghostty"), allow(dead_code))]
pub(crate) fn split_formatted_lines(s: &str) -> Vec<String> {
    let mut lines: Vec<String> = s
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l).trim_end().to_string())
        .collect();
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines
}

const MAX_ALT_HISTORY_LINES: usize = 4000;

/// Passive per-seat alt-screen stitched history ring buffer (~4000 lines, zero wheel injection).
/// Captures alt-screen frames passively as output flows so agents can inspect prior alt-screen
/// TUI output without scrolling the user's viewport.
#[derive(Debug, Default)]
pub struct AltScreenHistoryRing {
    lines: VecDeque<String>,
    last_frame: Vec<String>,
    was_alt: bool,
}

impl AltScreenHistoryRing {
    pub fn ingest_frame(&mut self, frame: &[String]) {
        let mut clean: Vec<String> = frame.iter().map(|l| l.trim_end().to_string()).collect();
        while clean.last().is_some_and(|l| l.is_empty()) {
            clean.pop();
        }
        if clean.is_empty() {
            return;
        }
        if !self.was_alt || self.lines.is_empty() {
            self.lines.clear();
            for l in &clean {
                self.push_back_capped(l.clone());
            }
            self.last_frame = clean;
            self.was_alt = true;
            return;
        }
        if clean == self.last_frame {
            return;
        }

        // Compare interior body (skipping top 1 header line and bottom up-to-2 footer/status lines
        // when frames are tall enough) so spinning status bars don't break scroll stitching.
        let (body_start, body_end) = if clean.len() >= 8 {
            (1, clean.len() - 2)
        } else {
            (0, clean.len())
        };
        let body = &clean[body_start..body_end];

        let ring_len = self.lines.len();
        let search_tail = ring_len.min(body.len().saturating_add(12));
        let tail_start = ring_len - search_tail;

        // Find longest suffix of existing ring matching a prefix of the new body (scrolling down).
        let max_ov = search_tail.min(body.len());
        let mut best_ov = 0usize;
        for ov in (2..=max_ov).rev() {
            let mut all_match = true;
            let mut non_empty = 0usize;
            for k in 0..ov {
                let rline = &self.lines[ring_len - ov + k];
                if rline != &body[k] {
                    all_match = false;
                    break;
                }
                if !rline.trim().is_empty() {
                    non_empty += 1;
                }
            }
            if all_match && non_empty >= 1 {
                best_ov = ov;
                break;
            }
        }

        if best_ov >= 2 {
            // Append only the newly revealed lines below the overlap!
            for l in &body[best_ov..] {
                self.push_back_capped(l.clone());
            }
        } else {
            // Check if the last non-empty lines of `clean` differ from the tail of the ring;
            // append any genuinely novel non-empty lines that aren't already in the recent tail window.
            let tail_window: Vec<&str> = self
                .lines
                .iter()
                .skip(tail_start)
                .map(String::as_str)
                .collect();
            let mut novel = Vec::new();
            for l in body {
                if !l.trim().is_empty() && !tail_window.contains(&l.as_str()) {
                    novel.push(l.clone());
                }
            }
            // Only append when a meaningful chunk changed (avoids duplicating single-line spinner noise)
            if novel.len() >= 2 || (novel.len() == 1 && body.len() <= 4) {
                for l in novel {
                    self.push_back_capped(l);
                }
            }
        }

        self.last_frame = clean;
    }

    pub fn note_normal_screen(&mut self) {
        self.was_alt = false;
    }

    pub fn snapshot_lines(&self) -> Vec<String> {
        self.lines.iter().cloned().collect()
    }

    fn push_back_capped(&mut self, line: String) {
        if self.lines.len() >= MAX_ALT_HISTORY_LINES {
            self.lines.pop_front();
        }
        self.lines.push_back(line);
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
            // Lattice convention: delta < 0 = scroll up into history, delta > 0 = scroll down
            self.term.scroll_display(AlacScroll::Delta(delta.saturating_neg()));
        }
        ScrollOutcome::ScrolledViewport
    }

    pub fn size(&self) -> (u16, u16) {
        (self.cols, self.rows)
    }

    pub fn display_offset(&self) -> usize {
        let grid = self.term.grid();
        grid.display_offset().min(grid.history_size())
    }

    pub fn history_size(&self) -> usize {
        self.term.grid().history_size()
    }

    pub fn scroll_to_bottom(&mut self) {
        self.term.scroll_display(AlacScroll::Bottom);
    }

    pub fn is_alt_screen(&self) -> bool {
        self.term.mode().contains(TermMode::ALT_SCREEN)
    }

    pub fn cursor_visible(&self) -> bool {
        self.term.mode().contains(TermMode::SHOW_CURSOR)
    }

    pub fn mouse_tracking_enabled(&self) -> bool {
        self.term.mode().intersects(TermMode::MOUSE_MODE)
    }

    /// Seeds the emulator with prior scrollback ANSI lines (from `session.pane.history`)
    /// followed by an exact `ScreenSnapshot` viewport and cursor position, with auto-wrap
    /// disabled during seeding so rows never drift by a single line.
    pub fn seed_scrollback_and_snapshot(
        &mut self,
        scrollback_ansi_lines: &[String],
        snap: &ScreenSnapshot,
    ) {
        let mut seq = String::with_capacity(
            scrollback_ansi_lines.len() * 64 + snap.grid.len() * 64 + 64,
        );
        seq.push_str("\x1b[?7l");
        for line in scrollback_ansi_lines {
            seq.push_str(line);
            seq.push_str("\x1b[0m\r\n");
        }
        for (idx, row) in snap.grid.iter().enumerate() {
            if idx > 0 {
                seq.push_str("\r\n");
            }
            seq.push_str(&format_row_ansi(row));
            seq.push_str("\x1b[0m");
        }
        seq.push_str("\x1b[?7h");
        seq.push_str(&format!(
            "\x1b[{};{}H",
            snap.cursor_y.saturating_add(1),
            snap.cursor_x.saturating_add(1)
        ));
        self.feed(seq.as_bytes());
        self.scroll_to_bottom();
    }

    fn read_grid_line(&self, line_idx: i32) -> (Vec<TerminalCell>, bool) {
        let grid = self.term.grid();
        let min_line = -(grid.history_size() as i32);
        let max_line = (grid.screen_lines() as i32).saturating_sub(1).max(0);
        let safe_line = line_idx.clamp(min_line, max_line);
        let max_cols = (self.cols as usize).min(grid.columns());
        let mut cells = Vec::with_capacity(self.cols as usize);
        let mut wrapped = false;
        for col in 0..max_cols {
            let cell = &grid[Point::new(Line(safe_line), Column(col))];
            let flags = cell.flags;
            if col + 1 == max_cols && flags.contains(AlacFlags::WRAPLINE) {
                wrapped = true;
            }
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
        (cells, wrapped)
    }

    pub fn read_history(&mut self, opts: ReadHistoryOpts) -> PaneHistorySnapshot {
        let alt_screen = self.is_alt_screen();
        let (history_size, screen_lines) = {
            let grid = self.term.grid();
            (grid.history_size(), grid.screen_lines())
        };
        let start_line: i32 = if opts.visible_only || alt_screen {
            0
        } else {
            -(history_size as i32)
        };
        let end_line: i32 = screen_lines as i32;

        let mut lines: Vec<String> = Vec::with_capacity((end_line - start_line).max(0) as usize);
        let mut continuation = false;
        for idx in start_line..end_line {
            let (cells, wrapped) = self.read_grid_line(idx);
            let rendered = match opts.format {
                HistoryFormat::Text => format_row_text(&cells),
                HistoryFormat::Ansi => format_row_ansi(&cells),
            };
            if opts.unwrap && continuation {
                if let Some(last) = lines.last_mut() {
                    last.push_str(&rendered);
                } else {
                    lines.push(rendered);
                }
            } else {
                lines.push(rendered);
            }
            continuation = wrapped;
        }
        while lines.last().is_some_and(|l| l.is_empty()) {
            lines.pop();
        }
        PaneHistorySnapshot {
            lines,
            alt_screen,
            scrollback_lines: if alt_screen { 0 } else { history_size },
            viewport_rows: screen_lines,
            used_passive_alt_ring: false,
        }
    }

    fn read_row(&self, row: usize) -> Vec<TerminalCell> {
        let off = self.display_offset() as i32;
        self.read_grid_line((row as i32).saturating_sub(off)).0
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
    /// Optional native OS sandbox policy (`lattice-sandbox`, ADR-0016/ADR-0025).
    /// When `Some`, wraps the spawned process in Linux `bwrap`/namespaces or macOS Seatbelt
    /// and fails closed when `SandboxMode::Strict` cannot be enforced.
    pub sandbox: Option<lattice_sandbox::SandboxPolicy>,
}

#[derive(Debug, Clone)]
pub enum PtyEvent {
    Output(Vec<u8>),
    ClipboardWrite(String),
    Resized(u16, u16),
    Exited(Option<i32>),
}

static NEXT_PTY_VIEWER_ID: AtomicU64 = AtomicU64::new(1);

const MAX_OSC52_BYTES: usize = 100 * 1024;
const MAX_OSC52_ENCODED_LEN: usize = (MAX_OSC52_BYTES / 3 + 2) * 4;
const MAX_OSC7501_BYTES: usize = 4 * 1024;

/// Daemon control/vault/bus/tailcat/tls secret env vars ALWAYS scrubbed from child PTYs (SEC-04).
const SCRUBBED_SECRET_ENVS: &[&str] = &[
    "LATTICE_CONTROL_TOKEN",
    "LATTICE_HOST_TOKEN",
    "LATTICE_SEAT_TOKEN",
    "LATTICE_BUS_TOKEN",
    "LATTICE_VAULT_MASTER_KEY",
    "LATTICE_TAILCAT_SEED",
    "LATTICE_TAILCAT_PRIVATE_KEY",
    "LATTICE_TAILCAT_PSK",
    "LATTICE_TAILCAT_KEY_FILE",
    "LATTICE_TAILCAT_CLIENT_KEY",
    "LATTICE_EVAL_ALLOW_SANDBOX",
    "LATTICE_TLS_KEY",
    "LATTICE_TLS_CA_KEY",
    "LATTICE_MTLS_KEY_PASS",
    "LATTICE_RELEASE_SIGNING_KEY",
];

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum OscScanState {
    #[default]
    Idle,
    SawEsc,
    Prefix {
        len: usize,
        buf: [u8; 5],
    },
    Osc52,
    Osc7501,
}

/// Streaming scanner for child-pane OSC 52 clipboard writes (`\x1b]52;<sel>;<b64>(\x07|\x1b\\)`),
/// OSC 7501 program status (`\x1b]7501;state=...(\x07|\x1b\\)`), and
/// DECSET/DECRST 2004 bracketed paste mode (`\x1b[?2004h` / `\x1b[?2004l`).
#[derive(Default)]
struct OutputProtocolScanner {
    osc_state: OscScanState,
    osc_buf: Vec<u8>,
    osc_overflow: bool,
    pending_esc: bool,
    tail: [u8; 7],
    tail_len: usize,
}

struct ProtocolScanResult {
    osc52_writes: Vec<String>,
    /// Last OSC 7501 state observed in this chunk (`Some(Some("working"))` or `Some(None)` on `clear`).
    osc7501_update: Option<Option<String>>,
}

impl OutputProtocolScanner {
    fn feed(&mut self, chunk: &[u8], bracketed_paste: &AtomicBool) -> ProtocolScanResult {
        let mut osc52_writes = Vec::new();
        let mut osc7501_update: Option<Option<String>> = None;

        // Zero-allocation DECSET/DECRST 2004 scan across chunk boundaries
        if self.tail_len > 0 && !chunk.is_empty() {
            let mut boundary = [0u8; 32];
            let prefix_len = chunk.len().min(7);
            boundary[..self.tail_len].copy_from_slice(&self.tail[..self.tail_len]);
            boundary[self.tail_len..self.tail_len + prefix_len]
                .copy_from_slice(&chunk[..prefix_len]);
            let b_len = self.tail_len + prefix_len;
            let mut pos = 0usize;
            while pos < self.tail_len && pos + 8 <= b_len {
                if boundary[pos] == 0x1b && boundary[pos + 1] == b'[' && boundary[pos + 2] == b'?' {
                    if &boundary[pos..pos + 8] == b"\x1b[?2004h" {
                        bracketed_paste.store(true, Ordering::Relaxed);
                        pos += 8;
                        continue;
                    }
                    if &boundary[pos..pos + 8] == b"\x1b[?2004l" {
                        bracketed_paste.store(false, Ordering::Relaxed);
                        pos += 8;
                        continue;
                    }
                }
                pos += 1;
            }
        }
        let mut pos = 0usize;
        while pos + 8 <= chunk.len() {
            if chunk[pos] == 0x1b && chunk[pos + 1] == b'[' && chunk[pos + 2] == b'?' {
                if &chunk[pos..pos + 8] == b"\x1b[?2004h" {
                    bracketed_paste.store(true, Ordering::Relaxed);
                    pos += 8;
                    continue;
                }
                if &chunk[pos..pos + 8] == b"\x1b[?2004l" {
                    bracketed_paste.store(false, Ordering::Relaxed);
                    pos += 8;
                    continue;
                }
            }
            pos += 1;
        }
        if chunk.len() >= 7 {
            self.tail.copy_from_slice(&chunk[chunk.len() - 7..]);
            self.tail_len = 7;
        } else if !chunk.is_empty() {
            let total = self.tail_len + chunk.len();
            let keep = total.min(7);
            let drop_from_tail = total - keep;
            let remaining_tail = self.tail_len - drop_from_tail;
            if drop_from_tail > 0 && remaining_tail > 0 {
                self.tail.copy_within(drop_from_tail..self.tail_len, 0);
            }
            self.tail[remaining_tail..remaining_tail + chunk.len()].copy_from_slice(chunk);
            self.tail_len = keep;
        }

        // Byte-by-byte streaming OSC 52 + OSC 7501 extraction (handles arbitrary chunk splits!)
        for &b in chunk {
            match self.osc_state {
                OscScanState::Idle => {
                    if b == 0x1b {
                        self.osc_state = OscScanState::SawEsc;
                    }
                }
                OscScanState::SawEsc => {
                    if b == b']' {
                        self.osc_state = OscScanState::Prefix {
                            len: 0,
                            buf: [0; 5],
                        };
                    } else if b == 0x1b {
                        self.osc_state = OscScanState::SawEsc;
                    } else {
                        self.osc_state = OscScanState::Idle;
                    }
                }
                OscScanState::Prefix { mut len, mut buf } => {
                    buf[len] = b;
                    len += 1;
                    let prefix = &buf[..len];
                    if prefix == b"52;" {
                        self.osc_state = OscScanState::Osc52;
                        self.osc_buf.clear();
                        self.osc_overflow = false;
                        self.pending_esc = false;
                    } else if prefix == b"7501;" {
                        self.osc_state = OscScanState::Osc7501;
                        self.osc_buf.clear();
                        self.osc_overflow = false;
                        self.pending_esc = false;
                    } else if b"52;".starts_with(prefix) || b"7501;".starts_with(prefix) {
                        self.osc_state = OscScanState::Prefix { len, buf };
                    } else if b == 0x1b {
                        self.osc_state = OscScanState::SawEsc;
                    } else {
                        self.osc_state = OscScanState::Idle;
                    }
                }
                OscScanState::Osc52 | OscScanState::Osc7501 => {
                    let is_52 = self.osc_state == OscScanState::Osc52;
                    let max_len = if is_52 {
                        MAX_OSC52_ENCODED_LEN + 16
                    } else {
                        MAX_OSC7501_BYTES
                    };
                    if self.pending_esc {
                        self.pending_esc = false;
                        if b == b'\\' {
                            if !self.osc_overflow {
                                if is_52 {
                                    if let Some(text) = parse_osc52_payload(&self.osc_buf) {
                                        osc52_writes.push(text);
                                    }
                                } else if let Some(st) = parse_osc7501_state(&self.osc_buf) {
                                    osc7501_update = if st == "clear" {
                                        Some(None)
                                    } else {
                                        Some(Some(st.to_string()))
                                    };
                                }
                            }
                            self.osc_state = OscScanState::Idle;
                            self.osc_buf.clear();
                            self.osc_overflow = false;
                        } else if b == b']' {
                            self.osc_state = OscScanState::Prefix {
                                len: 0,
                                buf: [0; 5],
                            };
                            self.osc_buf.clear();
                            self.osc_overflow = false;
                        } else {
                            self.osc_state = if b == 0x1b {
                                OscScanState::SawEsc
                            } else {
                                OscScanState::Idle
                            };
                            self.osc_buf.clear();
                            self.osc_overflow = false;
                        }
                        continue;
                    }
                    if b == 0x07 {
                        if !self.osc_overflow {
                            if is_52 {
                                if let Some(text) = parse_osc52_payload(&self.osc_buf) {
                                    osc52_writes.push(text);
                                }
                            } else if let Some(st) = parse_osc7501_state(&self.osc_buf) {
                                osc7501_update = if st == "clear" {
                                    Some(None)
                                } else {
                                    Some(Some(st.to_string()))
                                };
                            }
                        }
                        self.osc_state = OscScanState::Idle;
                        self.osc_buf.clear();
                        self.osc_overflow = false;
                    } else if b == 0x1b {
                        self.pending_esc = true;
                    } else if !self.osc_overflow {
                        if self.osc_buf.len() < max_len {
                            self.osc_buf.push(b);
                        } else {
                            self.osc_overflow = true;
                        }
                    }
                }
            }
        }

        ProtocolScanResult {
            osc52_writes,
            osc7501_update,
        }
    }
}

fn parse_osc7501_state(payload: &[u8]) -> Option<&'static str> {
    let raw = std::str::from_utf8(payload).ok()?.trim();
    if raw.is_empty() {
        return None;
    }
    for part in raw.split(':') {
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case("state") {
            let state = v.trim().to_ascii_lowercase();
            return match state.as_str() {
                "idle" => Some("idle"),
                "working" => Some("working"),
                "blocked" => Some("blocked"),
                "done" => Some("done"),
                "error" => Some("error"),
                "clear" => Some("clear"),
                _ => None,
            };
        }
    }
    None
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

const MAX_RETAINED_DEAD_SEATS: usize = 32;

enum SeatMaster {
    Portable(Box<dyn MasterPty + Send>),
    #[cfg(unix)]
    Inherited(std::os::unix::io::OwnedFd),
}

impl SeatMaster {
    fn resize(&mut self, size: PtySize) -> Result<(), String> {
        match self {
            SeatMaster::Portable(m) => m.resize(size).map_err(|e| e.to_string()),
            #[cfg(unix)]
            SeatMaster::Inherited(fd) => {
                use std::os::unix::io::AsRawFd;
                let ws = libc::winsize {
                    ws_row: size.rows,
                    ws_col: size.cols,
                    ws_xpixel: size.pixel_width,
                    ws_ypixel: size.pixel_height,
                };
                let rc = unsafe { libc::ioctl(fd.as_raw_fd(), libc::TIOCSWINSZ as _, &ws) };
                if rc == 0 {
                    Ok(())
                } else {
                    Err(std::io::Error::last_os_error().to_string())
                }
            }
        }
    }

    #[cfg(unix)]
    fn as_raw_fd(&self) -> Option<std::os::unix::io::RawFd> {
        use std::os::unix::io::AsRawFd;
        match self {
            SeatMaster::Portable(m) => m.as_raw_fd(),
            SeatMaster::Inherited(fd) => Some(fd.as_raw_fd()),
        }
    }
}

/// Serializable descriptor for a live PTY master FD handed off across an in-place daemon `execv`
/// upgrade so every running coding agent (`agy`, `codex`, `opencode`, `claude`, `grok`, shells)
/// keeps working with zero interruption.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HotReloadSeatState {
    pub seat_id: String,
    pub master_fd: i32,
    pub pid: Option<u32>,
    pub cols: u16,
    pub rows: u16,
    pub cursor_x: u16,
    pub cursor_y: u16,
    pub cursor_visible: bool,
    pub program: String,
    pub alt_screen: bool,
    pub bracketed_paste: bool,
    pub osc7501_state: Option<String>,
    pub scrollback_ansi: Vec<String>,
    pub visible_ansi: Vec<String>,
}

struct SeatPtyInner {
    emulator: Mutex<Option<ActiveEmulator>>,
    final_snapshot: Mutex<Option<ScreenSnapshot>>,
    final_history: Mutex<Option<PaneHistorySnapshot>>,
    alt_history: Mutex<AltScreenHistoryRing>,
    master: Mutex<Option<SeatMaster>>,
    writer_tx: Mutex<Option<std::sync::mpsc::SyncSender<Vec<u8>>>>,
    alive: Mutex<bool>,
    exit_code: Mutex<Option<i32>>,
    bracketed_paste: AtomicBool,
    scrolled_up: AtomicBool,
    hot_reload_detaching: AtomicBool,
    last_output_epoch_ms: AtomicI64,
    osc7501_state: Mutex<Option<String>>,
    program: String,
    events: broadcast::Sender<PtyEvent>,
    pid: Mutex<Option<u32>>,
    active_input_viewer: Mutex<Option<(u64, std::time::Instant)>>,
}

impl SeatPtyInner {
    /// Immediately release all heavy OS/memory resources for a closed or replaced seat:
    /// writer channel (terminating the writer OS thread), master PTY FD, and VT emulator
    /// (freeing the 2 MiB scrollback buffer), returning any live child PID to terminate.
    fn release_resources(&self) -> Option<u32> {
        *self.alive.lock().unwrap() = false;
        let pid = self.pid.lock().unwrap().take();
        let _ = self.writer_tx.lock().unwrap().take();
        let _ = self.master.lock().unwrap().take();
        let _ = self.emulator.lock().unwrap().take();
        let _ = self.final_snapshot.lock().unwrap().take();
        let _ = self.final_history.lock().unwrap().take();
        let code = *self.exit_code.lock().unwrap();
        let _ = self.events.send(PtyEvent::Exited(code));
        pid
    }

    /// Finalize a seat whose process exited naturally: close the master PTY FD and
    /// writer channel (stopping the writer thread), capture the final visible grid
    /// and scrollback history, and drop the heavy VT emulator (2 MiB scrollback buffer).
    fn finalize_exited(&self, code: Option<i32>) {
        *self.alive.lock().unwrap() = false;
        *self.pid.lock().unwrap() = None;
        *self.exit_code.lock().unwrap() = code;
        let _ = self.writer_tx.lock().unwrap().take();
        let _ = self.master.lock().unwrap().take();
        if let Some(mut emu) = self.emulator.lock().unwrap().take() {
            *self.final_history.lock().unwrap() = Some(emu.read_history(ReadHistoryOpts::default()));
            *self.final_snapshot.lock().unwrap() = Some(emu.snapshot());
        }
        let _ = self.events.send(PtyEvent::Exited(code));
    }
}

/// Specification for lazily attaching a real interactive harness TUI (e.g. `opencode --session <id>`)
/// to a headless background Seat Agent whenever a human TUI/Web UI viewer clicks into that seat.
#[derive(Debug, Clone)]
pub struct LiveSeatAttachSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: HashMap<String, String>,
}

#[derive(Clone, Default)]
pub struct PtyManager {
    seats: Arc<Mutex<HashMap<String, Arc<SeatPtyInner>>>>,
    default_env: Arc<Mutex<HashMap<String, String>>>,
    attach_specs: Arc<Mutex<HashMap<String, LiveSeatAttachSpec>>>,
}

impl PtyManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Prunes excess exited seats beyond `MAX_RETAINED_DEAD_SEATS` (oldest first),
    /// returning evicted handles so callers drop them outside the `seats` mutex.
    fn prune_excess_dead_seats_locked(
        map: &mut HashMap<String, Arc<SeatPtyInner>>,
    ) -> Vec<Arc<SeatPtyInner>> {
        let mut dead: Vec<(String, i64)> = map
            .iter()
            .filter(|(_, inner)| !*inner.alive.lock().unwrap())
            .map(|(id, inner)| (id.clone(), inner.last_output_epoch_ms.load(Ordering::Relaxed)))
            .collect();
        if dead.len() <= MAX_RETAINED_DEAD_SEATS {
            return Vec::new();
        }
        dead.sort_by_key(|(_, ts)| *ts);
        let to_evict = dead.len() - MAX_RETAINED_DEAD_SEATS;
        let mut evicted = Vec::with_capacity(to_evict);
        for (id, _) in dead.into_iter().take(to_evict) {
            if let Some(inner) = map.remove(&id) {
                evicted.push(inner);
            }
        }
        evicted
    }

    /// Registers a default environment variable applied to spawned PTYs ONLY when
    /// not already set in the host environment or `PtySpawnSpec.env` (never overrides
    /// explicit user OTLP or harness configuration).
    pub fn set_default_env(&self, key: impl Into<String>, value: impl Into<String>) {
        if let Ok(mut map) = self.default_env.lock() {
            map.insert(key.into(), value.into());
        }
    }

    /// Creates or replaces a synthetic/headless terminal buffer for a Seat running
    /// in `structured_stream` mode so the TUI can still attach over `pty.sock`.
    pub fn ensure_virtual_screen(&self, seat_id: &str, cols: u16, rows: u16) {
        let safe_cols = cols.clamp(1, 512);
        let safe_rows = rows.clamp(1, 256);
        let evicted = {
            let mut map = self.seats.lock().unwrap();
            map.entry(seat_id.to_string()).or_insert_with(|| {
                let (tx, _) = broadcast::channel(1024);
                Arc::new(SeatPtyInner {
                    emulator: Mutex::new(Some(ActiveEmulator::new(safe_cols, safe_rows))),
                    final_snapshot: Mutex::new(None),
                    final_history: Mutex::new(None),
                    alt_history: Mutex::new(AltScreenHistoryRing::default()),
                    master: Mutex::new(None),
                    writer_tx: Mutex::new(None),
                    alive: Mutex::new(true),
                    exit_code: Mutex::new(None),
                    bracketed_paste: AtomicBool::new(false),
                    scrolled_up: AtomicBool::new(false),
                    hot_reload_detaching: AtomicBool::new(false),
                    last_output_epoch_ms: AtomicI64::new(now_epoch_ms()),
                    osc7501_state: Mutex::new(None),
                    program: String::new(),
                    events: tx,
                    pid: Mutex::new(None),
                    active_input_viewer: Mutex::new(None),
                })
            });
            Self::prune_excess_dead_seats_locked(&mut map)
        };
        for old in evicted {
            let _ = old.release_resources();
        }
    }

    /// Feeds structured-stream output into a Seat's virtual terminal screen and live subscribers.
    /// No-op once an interactive harness viewer PTY is actively driving this seat's screen.
    pub fn feed_virtual(&self, seat_id: &str, bytes: &[u8]) {
        let seat = {
            let map = self.seats.lock().unwrap();
            map.get(seat_id).cloned()
        };
        if let Some(s) = seat {
            if s.pid.lock().unwrap().is_some() {
                return;
            }
            s.last_output_epoch_ms
                .store(now_epoch_ms(), Ordering::Relaxed);
            if let Some(emu) = s.emulator.lock().unwrap().as_mut() {
                emu.feed(bytes);
            }
            let _ = s.events.send(PtyEvent::Output(bytes.to_vec()));
        }
    }

    /// Registers an on-demand interactive harness viewer command (e.g. `opencode --session <id>`)
    /// for a running headless Seat Agent. If a TUI/Web UI viewer is already attached, immediately
    /// upgrades the seat's virtual screen in-place to the live interactive harness TUI!
    pub fn set_seat_attach_spec(&self, seat_id: &str, spec: LiveSeatAttachSpec) {
        self.attach_specs
            .lock()
            .unwrap()
            .insert(seat_id.to_string(), spec.clone());
        let upgrade_dims = {
            let map = self.seats.lock().unwrap();
            map.get(seat_id).and_then(|s| {
                let alive = *s.alive.lock().unwrap();
                let has_pid = s.pid.lock().unwrap().is_some();
                if alive && !has_pid && s.events.receiver_count() > 0 {
                    let dims = s
                        .emulator
                        .lock()
                        .unwrap()
                        .as_mut()
                        .map(|e| {
                            let snap = e.snapshot();
                            (snap.cols, snap.rows)
                        })
                        .unwrap_or((100, 30));
                    Some(dims)
                } else {
                    None
                }
            })
        };
        if let Some((cols, rows)) = upgrade_dims {
            let _ = self.upgrade_virtual_to_real_pty(seat_id, &spec, cols, rows);
        }
    }

    pub fn clear_seat_attach_spec(&self, seat_id: &str) {
        self.attach_specs.lock().unwrap().remove(seat_id);
    }

    /// On-demand viewer upgrade: if `seat_id` is a live headless Seat Agent with a registered
    /// interactive harness attach spec (such as `opencode --session <ses_id>`) and no real PTY
    /// running yet, spawns the interactive harness TUI in-place on the seat's `SeatPtyInner`.
    pub fn ensure_live_harness_pty_for_viewer(&self, seat_id: &str, cols: u16, rows: u16) -> bool {
        if self.has_real_pty(seat_id) {
            return true;
        }
        let spec = { self.attach_specs.lock().unwrap().get(seat_id).cloned() };
        let Some(spec) = spec else {
            return false;
        };
        self.upgrade_virtual_to_real_pty(seat_id, &spec, cols, rows)
            .is_ok()
    }

    fn upgrade_virtual_to_real_pty(
        &self,
        seat_id: &str,
        spec: &LiveSeatAttachSpec,
        cols: u16,
        rows: u16,
    ) -> Result<Option<u32>, PtyError> {
        let safe_cols = cols.clamp(10, 512);
        let safe_rows = rows.clamp(4, 256);
        let inner = {
            let map = self.seats.lock().unwrap();
            map.get(seat_id)
                .cloned()
                .ok_or_else(|| PtyError::SeatNotFound(seat_id.to_string()))?
        };
        if !*inner.alive.lock().unwrap() {
            return Err(PtyError::SeatNotFound(seat_id.to_string()));
        }
        if inner.pid.lock().unwrap().is_some() {
            return Ok(*inner.pid.lock().unwrap());
        }

        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: safe_rows,
                cols: safe_cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| PtyError::Pty(e.to_string()))?;

        let mut cmd = CommandBuilder::new(&spec.program);
        for a in &spec.args {
            cmd.arg(a);
        }
        if spec.cwd.exists() {
            cmd.cwd(&spec.cwd);
        }
        for s in SCRUBBED_SECRET_ENVS {
            cmd.env_remove(s);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("LATTICE_ENV", "1");
        cmd.env("LATTICE_SEAT_ID", seat_id);
        cmd.env("SHELL", lattice_core::default_shell_path());
        if let Ok(defaults) = self.default_env.lock() {
            for (k, v) in defaults.iter() {
                if std::env::var_os(k).is_none() && !spec.env.contains_key(k) {
                    cmd.env(k, v);
                }
            }
        }
        for (k, v) in &spec.env {
            if !SCRUBBED_SECRET_ENVS.contains(&k.as_str()) {
                cmd.env(k, v);
            }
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
        // On Unix, dup the master FD directly with FD_CLOEXEC instead of `MasterPty::take_writer()`,
        // because portable-pty's `MasterWriter::drop` writes a synthetic EOF (^D) byte into the
        // slave PTY, which would prematurely exit shells/agents during hot-reload or handoff!
        #[cfg(unix)]
        let mut writer: Box<dyn Write + Send> = {
            use std::os::unix::io::FromRawFd;
            if let Some(raw) = pair.master.as_raw_fd() {
                let wfd = unsafe { libc::fcntl(raw, libc::F_DUPFD_CLOEXEC, 3) };
                if wfd >= 0 {
                    Box::new(unsafe { std::fs::File::from_raw_fd(wfd) })
                } else {
                    pair.master
                        .take_writer()
                        .map_err(|e| PtyError::Pty(e.to_string()))?
                }
            } else {
                pair.master
                    .take_writer()
                    .map_err(|e| PtyError::Pty(e.to_string()))?
            }
        };
        #[cfg(not(unix))]
        let mut writer = pair
            .master
            .take_writer()
            .map_err(|e| PtyError::Pty(e.to_string()))?;

        let (writer_tx, writer_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(256);
        let _ = thread::Builder::new()
            .name("lattice-seat-viewer-writer".to_string())
            .spawn(move || {
                while let Ok(chunk) = writer_rx.recv() {
                    if writer.write_all(&chunk).is_err() {
                        break;
                    }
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

        // Atomically install master/writer/pid into the EXISTING SeatPtyInner; if another
        // viewer raced and won, cleanly kill our duplicate child and return theirs.
        {
            let mut pid_guard = inner.pid.lock().unwrap();
            if pid_guard.is_some() || !*inner.alive.lock().unwrap() {
                drop(pid_guard);
                drop(writer_tx);
                drop(pair.master);
                if let Some(p) = pid {
                    terminate_pty_process(p);
                }
                return Ok(*inner.pid.lock().unwrap());
            }
            *pid_guard = pid;
            *inner.master.lock().unwrap() = Some(SeatMaster::Portable(pair.master));
            *inner.writer_tx.lock().unwrap() = Some(writer_tx);
            *inner.emulator.lock().unwrap() = Some(ActiveEmulator::new(safe_cols, safe_rows));
        }

        // Clear any prior virtual log screen in connected raw_pty clients before TUI draws.
        let _ = inner.events.send(PtyEvent::Output(b"\x1b[2J\x1b[H".to_vec()));

        let reader_inner = inner.clone();
        let attach_specs_ref = self.attach_specs.clone();
        let seat_id_owned = seat_id.to_string();
        thread::spawn(move || {
            let mut buf = [0u8; 32768];
            let mut scanner = OutputProtocolScanner::default();
            loop {
                let n = match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                let chunk = buf[..n].to_vec();
                let now_ms = now_epoch_ms();
                reader_inner
                    .last_output_epoch_ms
                    .store(now_ms, Ordering::Relaxed);
                let scan = scanner.feed(&chunk, &reader_inner.bracketed_paste);
                if let Some(new_osc7501) = scan.osc7501_update {
                    *reader_inner.osc7501_state.lock().unwrap() = new_osc7501;
                }
                let replies = {
                    let mut emu_guard = reader_inner.emulator.lock().unwrap();
                    if let Some(emu) = emu_guard.as_mut() {
                        emu.feed(&chunk);
                        emu.take_pty_replies()
                    } else {
                        Vec::new()
                    }
                };
                if !replies.is_empty()
                    && let Some(wtx) = reader_inner.writer_tx.lock().unwrap().as_ref()
                {
                    for rep in replies {
                        let _ = wtx.try_send(rep);
                    }
                }
                for clip in scan.osc52_writes {
                    let _ = reader_inner.events.send(PtyEvent::ClipboardWrite(clip));
                }
                let _ = reader_inner.events.send(PtyEvent::Output(chunk));
            }
            let _ = child.wait();
            // Only clear viewer PTY handles if they still belong to this viewer child;
            // do NOT mark the background Seat Agent dead while its attach_spec is still live!
            let mut pid_guard = reader_inner.pid.lock().unwrap();
            if *pid_guard == pid {
                *pid_guard = None;
                let _ = reader_inner.writer_tx.lock().unwrap().take();
                let _ = reader_inner.master.lock().unwrap().take();
            }
            drop(pid_guard);
            let still_live_seat = attach_specs_ref
                .lock()
                .unwrap()
                .contains_key(&seat_id_owned);
            if !still_live_seat && *reader_inner.alive.lock().unwrap() {
                reader_inner.finalize_exited(Some(0));
            }
        });

        Ok(pid)
    }

    /// Terminates an on-demand interactive viewer PTY once the last viewer disconnects so
    /// zero idle viewer TUIs linger in the background while the Seat Agent continues running.
    pub fn maybe_release_idle_viewer_pty(&self, seat_id: &str) {
        if !self.attach_specs.lock().unwrap().contains_key(seat_id) {
            return;
        }
        let inner = { self.seats.lock().unwrap().get(seat_id).cloned() };
        let Some(s) = inner else {
            return;
        };
        if s.events.receiver_count() > 0 {
            return;
        }
        let pid_to_kill = {
            let mut pid_guard = s.pid.lock().unwrap();
            let p = pid_guard.take();
            if p.is_some() {
                let _ = s.writer_tx.lock().unwrap().take();
                let _ = s.master.lock().unwrap().take();
            }
            p
        };
        if let Some(p) = pid_to_kill {
            terminate_pty_process(p);
        }
    }

    /// Snapshots the final interactive viewer screen and cleanly terminates the viewer child
    /// process when the underlying Seat Agent finishes (zero leaked processes!).
    pub fn stop_viewer_pty(&self, seat_id: &str, code: i32) {
        self.attach_specs.lock().unwrap().remove(seat_id);
        let inner = { self.seats.lock().unwrap().get(seat_id).cloned() };
        if let Some(s) = inner {
            let pid_to_kill = s.pid.lock().unwrap().take();
            s.finalize_exited(Some(code));
            if let Some(p) = pid_to_kill {
                terminate_pty_process(p);
            }
        }
    }

    pub fn mark_virtual_exited(&self, seat_id: &str, code: i32) {
        let seat = {
            let map = self.seats.lock().unwrap();
            map.get(seat_id).cloned()
        };
        if let Some(s) = seat {
            s.finalize_exited(Some(code));
        }
    }

    /// Spawns a real POSIX PTY process for a Seat with mandatory secret env scrubbing (`SEC-04`).
    pub fn spawn(&self, spec: PtySpawnSpec) -> Result<Option<u32>, PtyError> {
        let safe_cols = spec.cols.clamp(1, 512);
        let safe_rows = spec.rows.clamp(1, 256);
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: safe_rows,
                cols: safe_cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| PtyError::Pty(e.to_string()))?;

        let effective_sandbox = spec.sandbox.clone().or_else(|| {
            std::env::var("LATTICE_SANDBOX_MODE")
                .ok()
                .and_then(|raw| lattice_sandbox::SandboxMode::parse(&raw).ok())
                .filter(|m| *m != lattice_sandbox::SandboxMode::Off)
                .map(|m| lattice_sandbox::SandboxPolicy::for_worktree(m, spec.cwd.clone()))
        });

        let (spawn_program, spawn_args): (std::ffi::OsString, Vec<std::ffi::OsString>) =
            if let Some(ref pol) = effective_sandbox {
                let raw_args: Vec<std::ffi::OsString> =
                    spec.args.iter().map(std::ffi::OsString::from).collect();
                let wrapped = lattice_sandbox::wrap_command(
                    pol,
                    std::path::Path::new(&spec.program),
                    &raw_args,
                )
                .map_err(|e| PtyError::Pty(format!("sandbox launch failed: {e}")))?;
                (wrapped.program.into_os_string(), wrapped.args)
            } else {
                (
                    std::ffi::OsString::from(&spec.program),
                    spec.args.iter().map(std::ffi::OsString::from).collect(),
                )
            };

        let mut cmd = CommandBuilder::new(&spawn_program);
        for arg in &spawn_args {
            cmd.arg(arg);
        }
        cmd.cwd(&spec.cwd);
        // Mandatory scrubbing of daemon control/vault/bus/tailcat/tls secrets (SEC-04) + outer mux/server leakage
        for secret_env in SCRUBBED_SECRET_ENVS {
            cmd.env_remove(secret_env);
        }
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
        // Apply non-overriding defaults (e.g. local OTLP endpoint) so harnesses that
        // support OTLP can export seamlessly without blocking custom user OTLP config.
        if let Ok(defaults) = self.default_env.lock() {
            for (k, v) in defaults.iter() {
                if !spec.env.contains_key(k) && std::env::var_os(k).is_none() {
                    cmd.env(k, v);
                }
            }
        }
        // Tag OTLP spans with `lattice.seat_id=<seat_id>` without clobbering existing attributes.
        let base_res_attrs = spec
            .env
            .get("OTEL_RESOURCE_ATTRIBUTES")
            .cloned()
            .or_else(|| std::env::var("OTEL_RESOURCE_ATTRIBUTES").ok())
            .unwrap_or_default();
        let seat_attr = format!("lattice.seat_id={}", spec.seat_id);
        let merged_res_attrs = if base_res_attrs.trim().is_empty() {
            seat_attr
        } else if base_res_attrs.contains("lattice.seat_id=") {
            base_res_attrs
        } else {
            format!("{base_res_attrs},{seat_attr}")
        };
        cmd.env("OTEL_RESOURCE_ATTRIBUTES", merged_res_attrs);
        for (k, v) in &spec.env {
            if k != "OTEL_RESOURCE_ATTRIBUTES" {
                cmd.env(k, v);
            }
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
        // On Unix, dup the master FD directly with FD_CLOEXEC instead of `MasterPty::take_writer()`,
        // because portable-pty's `MasterWriter::drop` writes a synthetic EOF (^D) byte into the
        // slave PTY, which would prematurely exit shells/agents during hot-reload or handoff!
        #[cfg(unix)]
        let mut writer: Box<dyn Write + Send> = {
            use std::os::unix::io::FromRawFd;
            if let Some(raw) = pair.master.as_raw_fd() {
                let wfd = unsafe { libc::fcntl(raw, libc::F_DUPFD_CLOEXEC, 3) };
                if wfd >= 0 {
                    Box::new(unsafe { std::fs::File::from_raw_fd(wfd) })
                } else {
                    pair.master
                        .take_writer()
                        .map_err(|e| PtyError::Pty(e.to_string()))?
                }
            } else {
                pair.master
                    .take_writer()
                    .map_err(|e| PtyError::Pty(e.to_string()))?
            }
        };
        #[cfg(not(unix))]
        let mut writer = pair
            .master
            .take_writer()
            .map_err(|e| PtyError::Pty(e.to_string()))?;

        // Dedicated non-blocking bounded PTY writer OS thread (prevents unbounded queue OOM on stalled PTYs)
        let (writer_tx, writer_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(256);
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

        let (tx, _) = broadcast::channel(1024);
        let inner = Arc::new(SeatPtyInner {
            emulator: Mutex::new(Some(ActiveEmulator::new(safe_cols, safe_rows))),
            final_snapshot: Mutex::new(None),
            final_history: Mutex::new(None),
            alt_history: Mutex::new(AltScreenHistoryRing::default()),
            master: Mutex::new(Some(SeatMaster::Portable(pair.master))),
            writer_tx: Mutex::new(Some(writer_tx)),
            alive: Mutex::new(true),
            exit_code: Mutex::new(None),
            bracketed_paste: AtomicBool::new(false),
            scrolled_up: AtomicBool::new(false),
            hot_reload_detaching: AtomicBool::new(false),
            last_output_epoch_ms: AtomicI64::new(now_epoch_ms()),
            osc7501_state: Mutex::new(None),
            program: spec.program.clone(),
            events: tx,
            pid: Mutex::new(pid),
            active_input_viewer: Mutex::new(None),
        });

        // Release any replaced SeatPtyInner and excess dead seats OUTSIDE `self.seats` mutex
        // to avoid nested lock/drop stalls and prevent master FD / thread / scrollback leaks.
        let (replaced, evicted) = {
            let mut map = self.seats.lock().unwrap();
            let prev = map.insert(spec.seat_id.clone(), inner.clone());
            let dead = Self::prune_excess_dead_seats_locked(&mut map);
            (prev, dead)
        };
        if let Some(old) = replaced
            && let Some(old_pid) = old.release_resources()
        {
            terminate_pty_process(old_pid);
        }
        for dead_seat in evicted {
            if let Some(dead_pid) = dead_seat.release_resources() {
                terminate_pty_process(dead_pid);
            }
        }

        let reader_inner = inner.clone();
        thread::spawn(move || {
            let mut buf = [0u8; 32768];
            let mut scanner = OutputProtocolScanner::default();
            let mut last_alt_capture_ms: i64 = 0;
            loop {
                let n = match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    // Retry on EINTR (e.g. Go runtime SIGURG preemption signals from embedded tailcat)
                    Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                let chunk = buf[..n].to_vec();
                let now_ms = now_epoch_ms();
                reader_inner
                    .last_output_epoch_ms
                    .store(now_ms, Ordering::Relaxed);
                let scan = scanner.feed(&chunk, &reader_inner.bracketed_paste);
                if let Some(new_osc7501) = scan.osc7501_update {
                    *reader_inner.osc7501_state.lock().unwrap() = new_osc7501;
                }
                let mut alt_frame_to_record: Option<Vec<String>> = None;
                let mut left_alt_screen = false;
                let replies = {
                    let mut emu_guard = reader_inner.emulator.lock().unwrap();
                    if let Some(emu) = emu_guard.as_mut() {
                        let was_alt = emu.is_alt_screen();
                        emu.feed(&chunk);
                        let is_alt = emu.is_alt_screen();
                        if is_alt && now_ms.saturating_sub(last_alt_capture_ms) >= 180 {
                            last_alt_capture_ms = now_ms;
                            let h = emu.read_history(ReadHistoryOpts {
                                format: HistoryFormat::Text,
                                unwrap: false,
                                visible_only: true,
                            });
                            alt_frame_to_record = Some(h.lines);
                        } else if was_alt && !is_alt {
                            left_alt_screen = true;
                        }
                        emu.take_pty_replies()
                    } else {
                        Vec::new()
                    }
                };
                if let Some(frame) = alt_frame_to_record {
                    reader_inner.alt_history.lock().unwrap().ingest_frame(&frame);
                } else if left_alt_screen {
                    reader_inner.alt_history.lock().unwrap().note_normal_screen();
                }
                if !replies.is_empty()
                    && let Some(wtx) = reader_inner.writer_tx.lock().unwrap().as_ref()
                {
                    for rep in replies {
                        let _ = wtx.try_send(rep);
                    }
                }
                for clip in scan.osc52_writes {
                    let _ = reader_inner.events.send(PtyEvent::ClipboardWrite(clip));
                }
                let _ = reader_inner.events.send(PtyEvent::Output(chunk));
            }
            if reader_inner.hot_reload_detaching.load(Ordering::Acquire) {
                return;
            }
            let code = child.wait().ok().map(|s| s.exit_code() as i32);
            if reader_inner.hot_reload_detaching.load(Ordering::Acquire) {
                return;
            }
            reader_inner.finalize_exited(code);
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
        // Send keystroke bytes to the PTY writer FIRST for zero-jitter latency under streaming output.
        // Never silently drop bytes when the bounded writer queue is momentarily full or closed.
        {
            let wtx_opt = inner.writer_tx.lock().unwrap().clone();
            if let Some(wtx) = wtx_opt {
                let mut pending = bytes.to_vec();
                let mut sent = false;
                for attempt in 0..10 {
                    match wtx.try_send(pending) {
                        Ok(()) => {
                            sent = true;
                            break;
                        }
                        Err(std::sync::mpsc::TrySendError::Full(buf)) => {
                            pending = buf;
                            if attempt < 9 {
                                std::thread::sleep(std::time::Duration::from_millis(5));
                            }
                        }
                        Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                            return Err(PtyError::Pty(format!(
                                "PTY writer channel for seat '{seat_id}' is closed"
                            )));
                        }
                    }
                }
                if !sent {
                    return Err(PtyError::Pty(format!(
                        "PTY writer queue for seat '{seat_id}' is full (backpressure timeout)"
                    )));
                }
            }
        }
        // Only lock the emulator to snap scrollback back to bottom if the viewport was scrolled up.
        if !bytes.starts_with(b"\x1b[<") && inner.scrolled_up.swap(false, Ordering::AcqRel)
            && let Some(emu) = inner.emulator.lock().unwrap().as_mut()
        {
            emu.scroll_to_bottom();
        }
        Ok(())
    }

    /// Returns whether the Seat PTY currently has DECSET 2004 bracketed paste mode enabled.
    pub fn bracketed_paste_enabled(&self, seat_id: &str) -> bool {
        self.seats
            .lock()
            .unwrap()
            .get(seat_id)
            .map(|s| s.bracketed_paste.load(Ordering::Relaxed))
            .unwrap_or(false)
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
        let bp = inner.bracketed_paste.load(Ordering::Relaxed);
        let bytes = format_paste_bytes(text, bp);
        {
            let wtx_opt = inner.writer_tx.lock().unwrap().clone();
            if let Some(wtx) = wtx_opt {
                let mut pending = bytes;
                let mut sent = false;
                for attempt in 0..10 {
                    match wtx.try_send(pending) {
                        Ok(()) => {
                            sent = true;
                            break;
                        }
                        Err(std::sync::mpsc::TrySendError::Full(buf)) => {
                            pending = buf;
                            if attempt < 9 {
                                std::thread::sleep(std::time::Duration::from_millis(5));
                            }
                        }
                        Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                            return Err(PtyError::Pty(format!(
                                "PTY writer channel for seat '{seat_id}' is closed"
                            )));
                        }
                    }
                }
                if !sent {
                    return Err(PtyError::Pty(format!(
                        "PTY writer queue for seat '{seat_id}' is full (backpressure timeout)"
                    )));
                }
            }
        }
        if inner.scrolled_up.swap(false, Ordering::AcqRel)
            && let Some(emu) = inner.emulator.lock().unwrap().as_mut()
        {
            emu.scroll_to_bottom();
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
        let Some(outcome) = inner
            .emulator
            .lock()
            .unwrap()
            .as_mut()
            .map(|emu| emu.scroll_or_route(delta))
        else {
            return Ok(false);
        };
        match outcome {
            ScrollOutcome::ScrolledViewport => {
                let off = inner
                    .emulator
                    .lock()
                    .unwrap()
                    .as_ref()
                    .map(|emu| emu.display_offset())
                    .unwrap_or(0);
                inner.scrolled_up.store(off > 0, Ordering::Release);
                Ok(true)
            }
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
                    let _ = wtx.try_send(seq);
                }
                Ok(false)
            }
            ScrollOutcome::ForwardAltArrows => {
                // Never synthesize Up/Down arrow keys into coding-agent TUIs (agy/claude/codex/gemini)
                // when they temporarily enter alt-screen without mouse tracking: Up/Down arrows cycle
                // prompt history or trigger Rewind menus instead of scrolling!
                if self.is_coding_agent_program(seat_id) || self.osc7501_state(seat_id).is_some() {
                    return Ok(false);
                }
                let arrow: &[u8] = if delta < 0 { b"\x1b[A" } else { b"\x1b[B" };
                let repeats = delta.unsigned_abs().clamp(1, 5);
                let mut seq = Vec::with_capacity(arrow.len() * repeats as usize);
                for _ in 0..repeats {
                    seq.extend_from_slice(arrow);
                }
                if let Some(wtx) = inner.writer_tx.lock().unwrap().as_ref() {
                    let _ = wtx.try_send(seq);
                }
                Ok(false)
            }
            ScrollOutcome::NoOp => Ok(false),
        }
    }

    pub fn display_offset(&self, seat_id: &str) -> usize {
        let inner = self.seats.lock().unwrap().get(seat_id).cloned();
        let Some(inner) = inner else {
            return 0;
        };
        inner
            .emulator
            .lock()
            .unwrap()
            .as_ref()
            .map(|emu| emu.display_offset())
            .unwrap_or(0)
    }

    pub fn is_alt_screen(&self, seat_id: &str) -> bool {
        let inner = self.seats.lock().unwrap().get(seat_id).cloned();
        let Some(inner) = inner else {
            return false;
        };
        inner
            .emulator
            .lock()
            .unwrap()
            .as_ref()
            .map(|emu| emu.is_alt_screen())
            .unwrap_or(false)
    }

    pub fn mouse_tracking_enabled(&self, seat_id: &str) -> bool {
        let inner = self.seats.lock().unwrap().get(seat_id).cloned();
        let Some(inner) = inner else {
            return false;
        };
        inner
            .emulator
            .lock()
            .unwrap()
            .as_ref()
            .map(|emu| emu.mouse_tracking_enabled())
            .unwrap_or(false)
    }

    pub fn is_coding_agent_program(&self, seat_id: &str) -> bool {
        let inner = self.seats.lock().unwrap().get(seat_id).cloned();
        let Some(inner) = inner else {
            return false;
        };
        let bin = std::path::Path::new(&inner.program)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&inner.program)
            .trim()
            .to_ascii_lowercase();
        matches!(
            bin.as_str(),
            "opencode"
                | "claude"
                | "codex"
                | "agy"
                | "gemini"
                | "aider"
                | "amp"
                | "grok"
                | "cursor-agent"
                | "pi"
        )
    }

    pub fn size(&self, seat_id: &str) -> Result<(u16, u16), PtyError> {
        let inner = self
            .seats
            .lock()
            .unwrap()
            .get(seat_id)
            .cloned()
            .ok_or_else(|| PtyError::SeatNotFound(seat_id.to_string()))?;
        if let Some(emu) = inner.emulator.lock().unwrap().as_ref() {
            Ok(emu.size())
        } else if let Some(saved) = inner.final_snapshot.lock().unwrap().as_ref() {
            Ok((saved.cols, saved.rows))
        } else {
            Err(PtyError::SeatNotFound(seat_id.to_string()))
        }
    }

    pub fn note_viewer_input(&self, seat_id: &str, viewer_id: u64) {
        if let Some(inner) = self.seats.lock().unwrap().get(seat_id).cloned() {
            *inner.active_input_viewer.lock().unwrap() = Some((viewer_id, std::time::Instant::now()));
        }
    }

    pub fn has_other_active_input_viewer(
        &self,
        seat_id: &str,
        viewer_id: u64,
        window: std::time::Duration,
    ) -> bool {
        let Some(inner) = self.seats.lock().unwrap().get(seat_id).cloned() else {
            return false;
        };
        let guard = inner.active_input_viewer.lock().unwrap();
        matches!(
            *guard,
            Some((other_id, at)) if other_id != viewer_id && at.elapsed() < window
        )
    }

    pub fn resize(&self, seat_id: &str, cols: u16, rows: u16) -> Result<(), PtyError> {
        let safe_cols = cols.clamp(1, 512);
        let safe_rows = rows.clamp(1, 256);
        let inner = self
            .seats
            .lock()
            .unwrap()
            .get(seat_id)
            .cloned()
            .ok_or_else(|| PtyError::SeatNotFound(seat_id.to_string()))?;
        {
            let mut emu_guard = inner.emulator.lock().unwrap();
            if let Some(emu) = emu_guard.as_mut() {
                if emu.size() == (safe_cols, safe_rows) {
                    return Ok(());
                }
                emu.resize(safe_cols, safe_rows);
            }
        }
        if let Some(master) = inner.master.lock().unwrap().as_mut() {
            let _ = master.resize(PtySize {
                rows: safe_rows,
                cols: safe_cols,
                pixel_width: 0,
                pixel_height: 0,
            });
        }
        let _ = inner.events.send(PtyEvent::Resized(safe_cols, safe_rows));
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
        let snap = if let Some(emu) = inner.emulator.lock().unwrap().as_mut() {
            emu.snapshot()
        } else if let Some(saved) = inner.final_snapshot.lock().unwrap().as_ref() {
            saved.clone()
        } else {
            return Err(PtyError::SeatNotFound(seat_id.to_string()));
        };
        let alive = *inner.alive.lock().unwrap();
        Ok((snap, alive))
    }

    /// Reads full pane scrollback + active viewport directly from the emulator with ZERO
    /// viewport scrolling. When a pane is on alternate screen and `visible_only == false`,
    /// merges the latest visible frame into the seat's passive alt-screen stitched history
    /// ring buffer (~4000 lines, zero wheel injection) and returns the stitched history if
    /// it holds more lines than the current visible frame.
    pub fn read_history(
        &self,
        seat_id: &str,
        opts: ReadHistoryOpts,
    ) -> Result<(PaneHistorySnapshot, bool), PtyError> {
        let inner = self
            .seats
            .lock()
            .unwrap()
            .get(seat_id)
            .cloned()
            .ok_or_else(|| PtyError::SeatNotFound(seat_id.to_string()))?;
        let mut hist = if let Some(emu) = inner.emulator.lock().unwrap().as_mut() {
            emu.read_history(opts)
        } else if let Some(saved_h) = inner.final_history.lock().unwrap().as_ref() {
            saved_h.clone()
        } else if let Some(saved) = inner.final_snapshot.lock().unwrap().as_ref() {
            let lines = saved
                .grid
                .iter()
                .map(|r| match opts.format {
                    HistoryFormat::Text => format_row_text(r),
                    HistoryFormat::Ansi => format_row_ansi(r),
                })
                .collect();
            PaneHistorySnapshot {
                lines,
                alt_screen: false,
                scrollback_lines: 0,
                viewport_rows: saved.rows as usize,
                used_passive_alt_ring: false,
            }
        } else {
            return Err(PtyError::SeatNotFound(seat_id.to_string()));
        };

        if hist.alt_screen && !opts.visible_only && opts.format == HistoryFormat::Text {
            let mut ring = inner.alt_history.lock().unwrap();
            ring.ingest_frame(&hist.lines);
            let stitched = ring.snapshot_lines();
            if stitched.len() > hist.lines.len() {
                hist.lines = stitched;
                hist.used_passive_alt_ring = true;
            }
        }

        let alive = *inner.alive.lock().unwrap();
        Ok((hist, alive))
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
        if let Some(emu) = inner.emulator.lock().unwrap().as_mut() {
            emu.feed(bytes.as_bytes());
        }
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

    /// Returns the Unix epoch millisecond timestamp of the most recent PTY output chunk for `seat_id`.
    pub fn last_output_epoch_ms(&self, seat_id: &str) -> Option<i64> {
        self.seats
            .lock()
            .unwrap()
            .get(seat_id)
            .map(|s| s.last_output_epoch_ms.load(Ordering::Relaxed))
    }

    /// Returns the latest non-cleared OSC 7501 program status state (`"idle"`, `"working"`, `"blocked"`, `"done"`, `"error"`).
    pub fn osc7501_state(&self, seat_id: &str) -> Option<String> {
        self.seats
            .lock()
            .unwrap()
            .get(seat_id)
            .and_then(|s| s.osc7501_state.lock().unwrap().clone())
    }

    /// Single-lock batch snapshot of `(alive, osc7501_state, last_output_epoch_ms)` for a set of seats.
    /// Avoids acquiring `self.seats` 3-4 times per pane during concurrent `msg.peers` / `msg.whoami` calls.
    pub fn batch_seat_status_snapshots(
        &self,
        seat_ids: &[&str],
    ) -> HashMap<String, (bool, Option<String>, i64)> {
        let map = self.seats.lock().unwrap();
        let mut out = HashMap::with_capacity(seat_ids.len());
        for &sid in seat_ids {
            if let Some(s) = map.get(sid) {
                let alive = *s.alive.lock().unwrap();
                let osc = s.osc7501_state.lock().unwrap().clone();
                let last_out = s.last_output_epoch_ms.load(Ordering::Relaxed);
                out.insert(sid.to_string(), (alive, osc, last_out));
            }
        }
        out
    }

    pub fn kill(&self, seat_id: &str) {
        let removed = self.seats.lock().unwrap().remove(seat_id);
        if let Some(inner) = removed
            && let Some(pid) = inner.release_resources()
        {
            terminate_pty_process(pid);
        }
    }

    /// Explicitly removes a seat (alive or dead) and releases its master FD, writer
    /// thread, and scrollback buffer. Returns `true` if the seat existed.
    pub fn remove_seat(&self, seat_id: &str) -> bool {
        let removed = self.seats.lock().unwrap().remove(seat_id);
        if let Some(inner) = removed {
            if let Some(pid) = inner.release_resources() {
                terminate_pty_process(pid);
            }
            return true;
        }
        false
    }

    /// Removes all exited seats from the internal map and releases their resources.
    pub fn reap_dead_seats(&self) -> usize {
        let dead: Vec<Arc<SeatPtyInner>> = {
            let mut map = self.seats.lock().unwrap();
            let dead_ids: Vec<String> = map
                .iter()
                .filter(|(_, inner)| !*inner.alive.lock().unwrap())
                .map(|(id, _)| id.clone())
                .collect();
            dead_ids
                .into_iter()
                .filter_map(|id| map.remove(&id))
                .collect()
        };
        let count = dead.len();
        for inner in dead {
            if let Some(pid) = inner.release_resources() {
                terminate_pty_process(pid);
            }
        }
        count
    }

    /// Returns the number of seat entries currently tracked by this `PtyManager`.
    pub fn seat_count(&self) -> usize {
        self.seats.lock().unwrap().len()
    }

    /// Returns the `seat_id`s of all entries currently alive in this `PtyManager`
    /// (real PTYs and active virtual screens).
    pub fn live_seat_ids(&self) -> Vec<String> {
        self.seats
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, inner)| *inner.alive.lock().unwrap())
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Returns the `seat_id`s of all entries with a real live OS PTY process.
    pub fn real_pty_seat_ids(&self) -> Vec<String> {
        self.seats
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, inner)| inner.pid.lock().unwrap().is_some())
            .map(|(id, _)| id.clone())
            .collect()
    }

    pub fn kill_all(&self) {
        let seats: Vec<Arc<SeatPtyInner>> = {
            let mut map = self.seats.lock().unwrap();
            map.drain().map(|(_, v)| v).collect()
        };
        for inner in seats {
            if let Some(pid) = inner.release_resources() {
                terminate_pty_process(pid);
            }
        }
    }

    /// Prepares all live OS PTYs for an in-place daemon `execv` hot-reload without sending SIGHUP
    /// or terminating any child process: duplicates every live master PTY FD with `FD_CLOEXEC`
    /// cleared so the kernel preserves it across `execv`, captures full-color screen/scrollback
    /// state, and marks reader threads as detaching.
    #[cfg(unix)]
    pub fn prepare_hot_reload_handoff(&self) -> Vec<HotReloadSeatState> {
        let entries: Vec<(String, Arc<SeatPtyInner>)> = {
            let map = self.seats.lock().unwrap();
            map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
        };
        let mut out = Vec::new();
        for (seat_id, inner) in entries {
            if !*inner.alive.lock().unwrap() {
                continue;
            }
            // Mark detaching FIRST so reader thread will never reap or kill the child
            inner.hot_reload_detaching.store(true, Ordering::Release);
            let raw_fd = {
                inner
                    .master
                    .lock()
                    .unwrap()
                    .as_ref()
                    .and_then(|m| m.as_raw_fd())
            };
            let Some(raw_fd) = raw_fd else {
                continue;
            };
            let dup_fd = unsafe { libc::dup(raw_fd) };
            if dup_fd < 0 {
                continue;
            }
            // Clear FD_CLOEXEC so `dup_fd` survives `execv()` into the upgraded daemon image
            if unsafe { libc::fcntl(dup_fd, libc::F_SETFD, 0) } != 0 {
                unsafe { libc::close(dup_fd) };
                continue;
            }

            let pid = *inner.pid.lock().unwrap();
            let bracketed_paste = inner.bracketed_paste.load(Ordering::Relaxed);
            let osc7501_state = inner.osc7501_state.lock().unwrap().clone();
            let (cols, rows, cursor_x, cursor_y, cursor_visible, alt_screen, scrollback_ansi, visible_ansi) = {
                let mut emu_guard = inner.emulator.lock().unwrap();
                if let Some(emu) = emu_guard.as_mut() {
                    let snap = emu.snapshot();
                    let vis_hist = emu.read_history(ReadHistoryOpts {
                        format: HistoryFormat::Ansi,
                        unwrap: false,
                        visible_only: true,
                    });
                    let full_hist = if vis_hist.alt_screen {
                        Vec::new()
                    } else {
                        let mut lines = emu
                            .read_history(ReadHistoryOpts {
                                format: HistoryFormat::Ansi,
                                unwrap: false,
                                visible_only: false,
                            })
                            .lines;
                        if lines.len() > 2000 {
                            lines.drain(..lines.len() - 2000);
                        }
                        lines
                    };
                    (
                        snap.cols,
                        snap.rows,
                        snap.cursor_x,
                        snap.cursor_y,
                        emu.cursor_visible(),
                        vis_hist.alt_screen,
                        full_hist,
                        vis_hist.lines,
                    )
                } else {
                    (100, 30, 0, 0, true, false, Vec::new(), Vec::new())
                }
            };
            out.push(HotReloadSeatState {
                seat_id,
                master_fd: dup_fd,
                pid,
                cols,
                rows,
                cursor_x,
                cursor_y,
                cursor_visible,
                program: inner.program.clone(),
                alt_screen,
                bracketed_paste,
                osc7501_state,
                scrollback_ansi,
                visible_ansi,
            });
        }
        out
    }

    #[cfg(not(unix))]
    pub fn prepare_hot_reload_handoff(&self) -> Vec<HotReloadSeatState> {
        Vec::new()
    }

    /// Adopts live PTY master FDs inherited across an in-place daemon `execv` hot-reload,
    /// immediately re-enabling `FD_CLOEXEC`, restoring emulator state/scrollback/alt-screen,
    /// and resuming live reader + writer threads with zero child disruption.
    #[cfg(unix)]
    pub fn adopt_hot_reload_seats(&self, seats: Vec<HotReloadSeatState>) -> usize {
        use std::os::unix::io::{FromRawFd, OwnedFd};

        let mut adopted = 0usize;
        for seat in seats {
            if seat.master_fd < 3 {
                continue;
            }
            if unsafe { libc::fcntl(seat.master_fd, libc::F_GETFD) } < 0 {
                continue;
            }
            // Immediately restore FD_CLOEXEC so future child spawns never inherit this master FD
            let _ = unsafe { libc::fcntl(seat.master_fd, libc::F_SETFD, libc::FD_CLOEXEC) };
            let owned_master = unsafe { OwnedFd::from_raw_fd(seat.master_fd) };

            let reader_fd = unsafe { libc::fcntl(seat.master_fd, libc::F_DUPFD_CLOEXEC, 3) };
            let writer_fd = unsafe { libc::fcntl(seat.master_fd, libc::F_DUPFD_CLOEXEC, 3) };
            if reader_fd < 0 || writer_fd < 0 {
                if reader_fd >= 0 {
                    unsafe { libc::close(reader_fd) };
                }
                if writer_fd >= 0 {
                    unsafe { libc::close(writer_fd) };
                }
                continue;
            }
            let mut reader = unsafe { std::fs::File::from_raw_fd(reader_fd) };
            let mut writer = unsafe { std::fs::File::from_raw_fd(writer_fd) };

            let safe_cols = seat.cols.clamp(1, 512);
            let safe_rows = seat.rows.clamp(1, 256);
            let mut emu = ActiveEmulator::new(safe_cols, safe_rows);
            if seat.alt_screen {
                let mut seed = String::from("\x1b[?1049h\x1b[2J\x1b[H");
                for (idx, line) in seat.visible_ansi.iter().enumerate() {
                    if idx >= safe_rows as usize {
                        break;
                    }
                    seed.push_str(&format!("\x1b[{};1H{}", idx + 1, line));
                }
                seed.push_str(&format!(
                    "\x1b[{};{}H",
                    (seat.cursor_y as usize).saturating_add(1).min(safe_rows as usize),
                    (seat.cursor_x as usize).saturating_add(1).min(safe_cols as usize),
                ));
                if !seat.cursor_visible {
                    seed.push_str("\x1b[?25l");
                }
                emu.feed(seed.as_bytes());
                let _ = emu.take_pty_replies();
            } else if !seat.scrollback_ansi.is_empty() {
                let mut seed = seat.scrollback_ansi.join("\r\n");
                if !seat.cursor_visible {
                    seed.push_str("\x1b[?25l");
                }
                emu.feed(seed.as_bytes());
                let _ = emu.take_pty_replies();
            }

            let (writer_tx, writer_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(256);
            let _ = thread::Builder::new()
                .name("lattice-pty-writer-adopted".to_string())
                .spawn(move || {
                    while let Ok(chunk) = writer_rx.recv() {
                        if writer.write_all(&chunk).is_err() {
                            break;
                        }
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

            let (tx, _) = broadcast::channel(1024);
            let pid = seat.pid;
            let inner = Arc::new(SeatPtyInner {
                emulator: Mutex::new(Some(emu)),
                final_snapshot: Mutex::new(None),
                final_history: Mutex::new(None),
                alt_history: Mutex::new(AltScreenHistoryRing::default()),
                master: Mutex::new(Some(SeatMaster::Inherited(owned_master))),
                writer_tx: Mutex::new(Some(writer_tx)),
                alive: Mutex::new(true),
                exit_code: Mutex::new(None),
                bracketed_paste: AtomicBool::new(seat.bracketed_paste),
                scrolled_up: AtomicBool::new(false),
                hot_reload_detaching: AtomicBool::new(false),
                last_output_epoch_ms: AtomicI64::new(now_epoch_ms()),
                osc7501_state: Mutex::new(seat.osc7501_state),
                program: seat.program,
                events: tx,
                pid: Mutex::new(pid),
                active_input_viewer: Mutex::new(None),
            });

            self.seats.lock().unwrap().insert(seat.seat_id, inner.clone());

            let reader_inner = inner.clone();
            thread::spawn(move || {
                let mut buf = [0u8; 32768];
                let mut scanner = OutputProtocolScanner::default();
                let mut last_alt_capture_ms: i64 = 0;
                loop {
                    let n = match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    };
                    let chunk = buf[..n].to_vec();
                    let now_ms = now_epoch_ms();
                    reader_inner
                        .last_output_epoch_ms
                        .store(now_ms, Ordering::Relaxed);
                    let scan = scanner.feed(&chunk, &reader_inner.bracketed_paste);
                    if let Some(new_osc7501) = scan.osc7501_update {
                        *reader_inner.osc7501_state.lock().unwrap() = new_osc7501;
                    }
                    let mut alt_frame_to_record: Option<Vec<String>> = None;
                    let mut left_alt_screen = false;
                    let replies = {
                        let mut emu_guard = reader_inner.emulator.lock().unwrap();
                        if let Some(emu) = emu_guard.as_mut() {
                            let was_alt = emu.is_alt_screen();
                            emu.feed(&chunk);
                            let is_alt = emu.is_alt_screen();
                            if is_alt && now_ms.saturating_sub(last_alt_capture_ms) >= 180 {
                                last_alt_capture_ms = now_ms;
                                let h = emu.read_history(ReadHistoryOpts {
                                    format: HistoryFormat::Text,
                                    unwrap: false,
                                    visible_only: true,
                                });
                                alt_frame_to_record = Some(h.lines);
                            } else if was_alt && !is_alt {
                                left_alt_screen = true;
                            }
                            emu.take_pty_replies()
                        } else {
                            Vec::new()
                        }
                    };
                    if let Some(frame) = alt_frame_to_record {
                        reader_inner.alt_history.lock().unwrap().ingest_frame(&frame);
                    } else if left_alt_screen {
                        reader_inner.alt_history.lock().unwrap().note_normal_screen();
                    }
                    if !replies.is_empty()
                        && let Some(wtx) = reader_inner.writer_tx.lock().unwrap().as_ref()
                    {
                        for rep in replies {
                            let _ = wtx.try_send(rep);
                        }
                    }
                    for clip in scan.osc52_writes {
                        let _ = reader_inner.events.send(PtyEvent::ClipboardWrite(clip));
                    }
                    let _ = reader_inner.events.send(PtyEvent::Output(chunk));
                }
                if reader_inner.hot_reload_detaching.load(Ordering::Acquire) {
                    return;
                }
                // Reap adopted child cleanly on natural exit so zero zombies remain
                let mut exit_code = None;
                if let Some(child_pid) = pid {
                    let mut status: libc::c_int = 0;
                    let wrc = unsafe { libc::waitpid(child_pid as libc::pid_t, &mut status, 0) };
                    if wrc > 0 {
                        if libc::WIFEXITED(status) {
                            exit_code = Some(libc::WEXITSTATUS(status));
                        } else if libc::WIFSIGNALED(status) {
                            exit_code = Some(128 + libc::WTERMSIG(status));
                        }
                    }
                }
                if reader_inner.hot_reload_detaching.load(Ordering::Acquire) {
                    return;
                }
                reader_inner.finalize_exited(exit_code);
            });
            adopted += 1;
        }
        adopted
    }

    #[cfg(not(unix))]
    pub fn adopt_hot_reload_seats(&self, _seats: Vec<HotReloadSeatState>) -> usize {
        0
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

#[cfg(target_os = "linux")]
fn linux_proc_ppid_and_starttime(pid: i32) -> Option<(i32, u64)> {
    let raw = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rparen = raw.rfind(')')?;
    let rest = raw.get(rparen + 2..)?;
    let mut fields = rest.split_whitespace();
    let _state = fields.next()?;
    let ppid: i32 = fields.next()?.parse().ok()?;
    // Field 22 in /proc/pid/stat is starttime (19 fields after ppid: 0-indexed skip 17)
    let starttime: u64 = fields.nth(17)?.parse().ok()?;
    Some((ppid, starttime))
}

#[cfg(target_os = "linux")]
fn collect_linux_descendants(root_pid: i32) -> Vec<(i32, u64)> {
    let mut children_by_ppid: HashMap<i32, Vec<(i32, u64)>> = HashMap::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    for ent in entries.flatten() {
        let Some(name) = ent.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Ok(pid) = name.parse::<i32>() else {
            continue;
        };
        if pid <= 1 {
            continue;
        }
        if let Some((ppid, st)) = linux_proc_ppid_and_starttime(pid) {
            children_by_ppid.entry(ppid).or_default().push((pid, st));
        }
    }
    let mut out = Vec::new();
    let mut queue = std::collections::VecDeque::new();
    queue.push_back(root_pid);
    while let Some(cur) = queue.pop_front() {
        if let Some(kids) = children_by_ppid.get(&cur) {
            for &(kid, st) in kids {
                out.push((kid, st));
                queue.push_back(kid);
            }
        }
    }
    out
}

#[cfg(target_os = "macos")]
fn parse_macos_ps_snapshot(output: &str) -> HashMap<i32, (i32, String)> {
    let mut out = HashMap::new();
    for line in output.lines() {
        let mut parts = line.split_whitespace();
        let Some(Ok(pid)) = parts.next().map(str::parse::<i32>) else {
            continue;
        };
        let Some(Ok(ppid)) = parts.next().map(str::parse::<i32>) else {
            continue;
        };
        if pid <= 1 {
            continue;
        }
        let lstart = parts.collect::<Vec<_>>().join(" ");
        out.insert(pid, (ppid, lstart));
    }
    out
}

#[cfg(target_os = "macos")]
fn collect_macos_descendants(root_pid: i32) -> Vec<(i32, String)> {
    let Ok(out) = std::process::Command::new("ps")
        .args(["-axo", "pid=,ppid=,lstart="])
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let snap = parse_macos_ps_snapshot(&text);
    let mut children_by_ppid: HashMap<i32, Vec<(i32, String)>> = HashMap::new();
    for (pid, (ppid, lstart)) in snap {
        children_by_ppid.entry(ppid).or_default().push((pid, lstart));
    }
    let mut result = Vec::new();
    let mut queue = std::collections::VecDeque::new();
    queue.push_back(root_pid);
    while let Some(cur) = queue.pop_front() {
        if let Some(kids) = children_by_ppid.get(&cur) {
            for (kid, st) in kids {
                result.push((*kid, st.clone()));
                queue.push_back(*kid);
            }
        }
    }
    result
}

fn terminate_pty_process(pid: u32) {
    if pid <= 1 {
        return;
    }
    #[cfg(unix)]
    {
        let Ok(raw_pid) = i32::try_from(pid) else {
            return;
        };
        #[cfg(target_os = "linux")]
        let descendants = collect_linux_descendants(raw_pid);
        #[cfg(target_os = "macos")]
        let mac_descendants = collect_macos_descendants(raw_pid);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let my_pgid = unsafe { libc::getpgrp() };

        unsafe {
            // Send SIGHUP + SIGTERM to the PTY process group first so child processes holding
            // the slave PTY fd (especially on macOS/BSD) terminate and release the master fd for EOF.
            for sig in [libc::SIGHUP, libc::SIGTERM] {
                if libc::kill(-raw_pid, sig) != 0
                    && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
                {
                    libc::kill(raw_pid, sig);
                }
                #[cfg(target_os = "linux")]
                for &(dpid, _) in &descendants {
                    let dpgid = libc::getpgid(dpid);
                    if dpgid > 1 && dpgid != my_pgid && dpgid != raw_pid {
                        libc::kill(-dpgid, sig);
                    }
                    libc::kill(dpid, sig);
                }
                #[cfg(target_os = "macos")]
                for (dpid, _) in &mac_descendants {
                    let dpgid = libc::getpgid(*dpid);
                    if dpgid > 1 && dpgid != my_pgid && dpgid != raw_pid {
                        libc::kill(-dpgid, sig);
                    }
                    libc::kill(*dpid, sig);
                }
            }
        }
        // Non-blocking SIGKILL escalation after 300ms so TUI harnesses that trap/ignore
        // SIGHUP+SIGTERM or call setsid()/setpgid() (e.g. Bun/Node/OpenCode CLIs) never survive
        // as orphaned hanging pane agents after pane/workspace close.
        let _ = std::thread::Builder::new()
            .name("lattice-pty-reap".to_string())
            .spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(300));
                unsafe {
                    if libc::kill(-raw_pid, 0) == 0 {
                        libc::kill(-raw_pid, libc::SIGKILL);
                    }
                    if libc::kill(raw_pid, 0) == 0 {
                        libc::kill(raw_pid, libc::SIGKILL);
                    }
                    #[cfg(target_os = "linux")]
                    for &(dpid, orig_st) in &descendants {
                        // Guard against PID reuse by verifying /proc/<dpid>/stat starttime matches
                        if let Some((_, cur_st)) = linux_proc_ppid_and_starttime(dpid)
                            && cur_st == orig_st
                        {
                            let dpgid = libc::getpgid(dpid);
                            if dpgid > 1 && dpgid != my_pgid && dpgid != raw_pid {
                                libc::kill(-dpgid, libc::SIGKILL);
                            }
                            libc::kill(dpid, libc::SIGKILL);
                        }
                    }
                    #[cfg(target_os = "macos")]
                    if !mac_descendants.is_empty()
                        && let Ok(out) = std::process::Command::new("ps")
                            .args(["-axo", "pid=,ppid=,lstart="])
                            .output()
                        && out.status.success()
                    {
                        let text = String::from_utf8_lossy(&out.stdout);
                        let snap = parse_macos_ps_snapshot(&text);
                        for (dpid, orig_st) in &mac_descendants {
                            if let Some((_, cur_st)) = snap.get(dpid)
                                && cur_st == orig_st
                            {
                                let dpgid = libc::getpgid(*dpid);
                                if dpgid > 1 && dpgid != my_pgid && dpgid != raw_pid {
                                    libc::kill(-dpgid, libc::SIGKILL);
                                }
                                libc::kill(*dpid, libc::SIGKILL);
                            }
                        }
                    }
                }
            });
    }
    #[cfg(not(unix))]
    {
        let _ = lattice_core::platform::terminate_pid(pid, true);
    }
}

#[cfg(unix)]
pub fn spawn_pty_socket_server(
    runtime_dir: &Path,
    control_token: String,
    pty_manager: PtyManager,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<tokio::task::JoinHandle<()>, std::io::Error> {
    let sock_path = runtime_dir.join("pty.sock");
    lattice_ipc::validate_unix_socket_path(&sock_path)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let _ = fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path)?;
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))?;
    let cleanup = sock_path.clone();

    let conn_sem = Arc::new(tokio::sync::Semaphore::new(128));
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
                        let Ok(permit) = conn_sem.clone().try_acquire_owned() else {
                            drop(stream);
                            continue;
                        };
                        let tok = control_token.clone();
                        let mgr = pty_manager.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            if verify_same_user_peer(&stream).is_err() {
                                return;
                            }
                            let _ = handle_pty_client_io(stream, tok, mgr).await;
                        });
                    }
                }
            }
        }
        let _ = fs::remove_file(cleanup);
    }))
}

/// Spawns a token-authenticated loopback TCP PTY binary stream server (used on Windows
/// where Unix domain sockets are unavailable).
pub fn spawn_pty_tcp_server(
    control_token: String,
    pty_manager: PtyManager,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(u16, tokio::task::JoinHandle<()>), std::io::Error> {
    let std_listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    std_listener.set_nonblocking(true)?;
    let port = std_listener.local_addr()?.port();
    let listener = tokio::net::TcpListener::from_std(std_listener)?;
    let conn_sem = Arc::new(tokio::sync::Semaphore::new(128));
    let handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                accepted = listener.accept() => {
                    if let Ok((stream, _)) = accepted {
                        let _ = stream.set_nodelay(true);
                        let Ok(permit) = conn_sem.clone().try_acquire_owned() else {
                            drop(stream);
                            continue;
                        };
                        let tok = control_token.clone();
                        let mgr = pty_manager.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            let _ = handle_pty_client_io(stream, tok, mgr).await;
                        });
                    }
                }
            }
        }
    });
    Ok((port, handle))
}

fn encode_cert_der_to_pem(der: &[u8]) -> String {
    const TABLE: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut b64 = String::with_capacity(der.len().div_ceil(3) * 4);
    for chunk in der.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        b64.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        b64.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            b64.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            b64.push('=');
        }
        if chunk.len() > 2 {
            b64.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            b64.push('=');
        }
    }
    let mut pem = String::with_capacity(b64.len() + 64);
    pem.push_str("-----BEGIN CERTIFICATE-----\n");
    for line in b64.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(line).expect("ascii base64"));
        pem.push('\n');
    }
    pem.push_str("-----END CERTIFICATE-----\n");
    pem
}

fn is_local_pty_peer_cert_cn(cn: &str) -> bool {
    let lower = cn.trim().to_ascii_lowercase();
    lower == "cli"
        || lower == "tui"
        || lower == "ui"
        || lower == "hub"
        || lower == "localhost"
        || lower == "lattice-cli"
        || lower == "lattice-tui"
        || lower == "lattice-ui"
        || lower == "lattice-hub"
        || lower.starts_with("cli.")
        || lower.starts_with("tui.")
        || lower.starts_with("ui.")
        || lower.starts_with("lattice-cli.")
        || lower.starts_with("lattice-tui.")
        || lower.starts_with("lattice-ui.")
        || lower.starts_with("lattice-hub.")
}

/// Spawns a strict TLS 1.3 mTLS binary PTY server bound to `127.0.0.1:<bind_port>` (ephemeral if `0`).
/// Clones the latest `Arc<tokio_rustls::TlsAcceptor>` from `acceptor_rx` on every accept for zero-downtime cert rotation.
pub fn spawn_pty_tls_server(
    bind_port: u16,
    acceptor_rx: watch::Receiver<Arc<tokio_rustls::TlsAcceptor>>,
    control_token: String,
    pty: PtyManager,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(u16, tokio::task::JoinHandle<()>), Box<dyn std::error::Error>> {
    let std_listener = std::net::TcpListener::bind(("127.0.0.1", bind_port))?;
    std_listener.set_nonblocking(true)?;
    let actual_port = std_listener.local_addr()?.port();
    let listener = tokio::net::TcpListener::from_std(std_listener)?;

    let conn_sem = Arc::new(tokio::sync::Semaphore::new(128));
    let handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                accepted = listener.accept() => {
                    if let Ok((tcp, peer_addr)) = accepted {
                        if !peer_addr.ip().is_loopback() {
                            drop(tcp);
                            continue;
                        }
                        let _ = tcp.set_nodelay(true);
                        let Ok(permit) = conn_sem.clone().try_acquire_owned() else {
                            drop(tcp);
                            continue;
                        };
                        let acceptor = acceptor_rx.borrow().clone();
                        let tok = control_token.clone();
                        let mgr = pty.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            let tls_stream = match tokio::time::timeout(
                                std::time::Duration::from_secs(5),
                                acceptor.accept(tcp),
                            )
                            .await
                            {
                                Ok(Ok(s)) => s,
                                _ => return,
                            };
                            let peer_cn = tls_stream
                                .get_ref()
                                .1
                                .peer_certificates()
                                .and_then(|certs| certs.first())
                                .map(|c| encode_cert_der_to_pem(c.as_ref()))
                                .and_then(|pem| lattice_ipc::x509::inspect_cert_pem(&pem).ok())
                                .map(|meta| meta.subject_cn)
                                .unwrap_or_default();
                            if !is_local_pty_peer_cert_cn(&peer_cn) {
                                return;
                            }
                            let _ = handle_pty_client_io(tls_stream, tok, mgr).await;
                        });
                    }
                }
            }
        }
    });

    Ok((actual_port, handle))
}

async fn handle_pty_client_io<S>(
    stream: S,
    control_token: String,
    pty_manager: PtyManager,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
{
    let (mut reader, mut writer) = tokio::io::split(stream);

    // Enforce strict 5s pre-auth timeout and 8 KiB frame cap to prevent pre-auth OOM DoS.
    let first = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        PtyFrame::read_from_capped(&mut reader, 8 * 1024),
    )
    .await
    .map_err(|_| "pty auth timeout")??;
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
    if !lattice_ipc::constant_time_eq(attach.control_token.as_bytes(), control_token.as_bytes()) {
        let err = PtyFrame {
            frame_type: PtyFrameType::Error,
            flags: 0,
            stream_id: 0,
            payload: serde_json::to_vec(&json!({"code":"UNAUTHORIZED","message":"invalid control_token"}))?,
        };
        writer.write_all(&err.encode()?).await?;
        return Ok(());
    }

    // Lazily upgrade headless Seat Agents (e.g. `opencode`) to their real interactive harness TUI
    // (`opencode --session <id>`) the instant a human TUI or Web UI viewer attaches!
    let req_cols = attach.cols.unwrap_or(100).clamp(10, 512);
    let req_rows = attach.rows.unwrap_or(30).clamp(4, 256);
    let _ = pty_manager.ensure_live_harness_pty_for_viewer(&attach.seat_id, req_cols, req_rows);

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

    let viewer_id = NEXT_PTY_VIEWER_ID.fetch_add(1, Ordering::Relaxed);
    let mut viewer_sent_input = false;

    if let (Some(c), Some(r)) = (attach.cols, attach.rows) {
        let cur = pty_manager.size(&attach.seat_id).ok();
        let is_default_size = matches!(cur, None | Some((100, 30)) | Some((80, 24)));
        let other_active = pty_manager.has_other_active_input_viewer(
            &attach.seat_id,
            viewer_id,
            std::time::Duration::from_secs(10),
        );
        // Never let a newly/passively attaching viewer (e.g. background browser tab reconnecting
        // with xterm's default 80x24) shrink a PTY that another live viewer is actively typing in!
        if is_default_size || !other_active {
            let _ = pty_manager.resize(&attach.seat_id, c, r);
        }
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
            "alt_screen": pty_manager.is_alt_screen(&attach.seat_id),
            "mouse_mode": pty_manager.mouse_tracking_enabled(&attach.seat_id),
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
    let mut last_scroll_off = pty_manager.display_offset(&attach.seat_id).min(0x7fff) as u16;

    let init_snap = PtyFrame {
        frame_type: PtyFrameType::ScreenSnapshot,
        flags: 1 | (last_scroll_off << 1), // bit 0 = compact binary encoding; bits 1..15 = display_offset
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
    let mut sync_active = false;
    let mut sync_started_at = std::time::Instant::now();
    let mut sync_tail: Vec<u8> = Vec::with_capacity(8);
    let scan_sync_2026 = |chunk: &[u8],
                          active: &mut bool,
                          started: &mut std::time::Instant,
                          tail: &mut Vec<u8>| {
        const BEGIN: &[u8] = b"\x1b[?2026h";
        const END: &[u8] = b"\x1b[?2026l";
        let mut combined = Vec::with_capacity(tail.len() + chunk.len());
        combined.extend_from_slice(tail);
        combined.extend_from_slice(chunk);
        let mut i = 0usize;
        while i + 8 <= combined.len() {
            if &combined[i..i + 8] == BEGIN {
                if !*active {
                    *started = std::time::Instant::now();
                }
                *active = true;
                i += 8;
            } else if &combined[i..i + 8] == END {
                *active = false;
                i += 8;
            } else {
                i += 1;
            }
        }
        tail.clear();
        let keep = combined.len().min(7);
        tail.extend_from_slice(&combined[combined.len() - keep..]);
    };

    let emit_diff_or_snap = |snap: &ScreenSnapshot,
                             scroll_off: u16,
                             last_rows: &mut Vec<Vec<u8>>,
                             last_cur: &mut (u16, u16),
                             last_d: &mut (u16, u16),
                             last_scroll: &mut u16|
     -> Option<PtyFrame> {
        let dims = (snap.cols, snap.rows);
        let cur = (snap.cursor_x, snap.cursor_y);
        let frame_flags = 1 | ((scroll_off.min(0x7fff)) << 1);
        if dims != *last_d || snap.grid.len() != last_rows.len() {
            *last_d = dims;
            *last_cur = cur;
            *last_scroll = scroll_off;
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
                flags: frame_flags,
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
        if changed.is_empty() && cur == *last_cur && scroll_off == *last_scroll {
            return None;
        }
        *last_cur = cur;
        *last_scroll = scroll_off;
        Some(PtyFrame {
            frame_type: PtyFrameType::ScreenDiff,
            flags: frame_flags,
            stream_id: 1,
            payload: encode_screen_diff_binary(snap.cols, snap.rows, snap.cursor_x, snap.cursor_y, &changed),
        })
    };

    loop {
        tokio::select! {
            biased;
            inbound = PtyFrame::read_from_capped(&mut reader, 512 * 1024) => {
                match inbound {
                    Ok(frame) => match frame.frame_type {
                        PtyFrameType::PtyInput => {
                            viewer_sent_input = true;
                            pty_manager.note_viewer_input(&attach.seat_id, viewer_id);
                            let was_scrolled = last_scroll_off > 0;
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
                            if was_scrolled
                                && !raw_mode
                                && let Ok((s, _)) = pty_manager.snapshot(&attach.seat_id)
                                && let Some(f) = emit_diff_or_snap(
                                    &s,
                                    pty_manager.display_offset(&attach.seat_id).min(0x7fff) as u16,
                                    &mut last_rows_bin,
                                    &mut last_cursor,
                                    &mut last_dims,
                                    &mut last_scroll_off,
                                )
                            {
                                writer.write_all(&f.encode()?).await?;
                                writer.flush().await?;
                                last_flush = std::time::Instant::now();
                                dirty = false;
                            }
                        }
                        PtyFrameType::PtyPaste => {
                            viewer_sent_input = true;
                            pty_manager.note_viewer_input(&attach.seat_id, viewer_id);
                            let was_scrolled = last_scroll_off > 0;
                            if let Ok(text) = std::str::from_utf8(&frame.payload) {
                                let _ = pty_manager.write_paste(&attach.seat_id, text);
                            }
                            if was_scrolled
                                && !raw_mode
                                && let Ok((s, _)) = pty_manager.snapshot(&attach.seat_id)
                                && let Some(f) = emit_diff_or_snap(
                                    &s,
                                    pty_manager.display_offset(&attach.seat_id).min(0x7fff) as u16,
                                    &mut last_rows_bin,
                                    &mut last_cursor,
                                    &mut last_dims,
                                    &mut last_scroll_off,
                                )
                            {
                                writer.write_all(&f.encode()?).await?;
                                writer.flush().await?;
                                last_flush = std::time::Instant::now();
                                dirty = false;
                            }
                        }
                        PtyFrameType::PtyResize if frame.payload.len() == 4 => {
                            let cols = u16::from_be_bytes([frame.payload[0], frame.payload[1]]);
                            let rows = u16::from_be_bytes([frame.payload[2], frame.payload[3]]);
                            let passive_80x24_hijack = cols == 80
                                && rows == 24
                                && !viewer_sent_input
                                && pty_manager.has_other_active_input_viewer(
                                    &attach.seat_id,
                                    viewer_id,
                                    std::time::Duration::from_secs(10),
                                );
                            if !passive_80x24_hijack {
                                let _ = pty_manager.resize(&attach.seat_id, cols, rows);
                            }
                            if !raw_mode && let Ok((s, _)) = pty_manager.snapshot(&attach.seat_id)
                                && let Some(f) = emit_diff_or_snap(
                                    &s,
                                    pty_manager.display_offset(&attach.seat_id).min(0x7fff) as u16,
                                    &mut last_rows_bin,
                                    &mut last_cursor,
                                    &mut last_dims,
                                    &mut last_scroll_off,
                                )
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
                                    pty_manager.display_offset(&attach.seat_id).min(0x7fff) as u16,
                                    &mut last_rows_bin,
                                    &mut last_cursor,
                                    &mut last_dims,
                                    &mut last_scroll_off,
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
                            let mut pending_resize: Option<(u16, u16)> = None;
                            let mut exited_code: Option<Option<i32>> = None;
                            let mut lagged = false;
                            while coalesced.len() < 65536 {
                                match rx.try_recv() {
                                    Ok(PtyEvent::Output(more)) => coalesced.extend_from_slice(&more),
                                    Ok(PtyEvent::ClipboardWrite(t)) => pending_clip.push(t),
                                    Ok(PtyEvent::Resized(c, r)) => pending_resize = Some((c, r)),
                                    Ok(PtyEvent::Exited(c)) => {
                                        exited_code = Some(c);
                                        break;
                                    }
                                    Err(broadcast::error::TryRecvError::Lagged(_)) => {
                                        lagged = true;
                                        break;
                                    }
                                    Err(_) => break,
                                }
                            }
                            if let Some((rc, rr)) = pending_resize {
                                last_dims = (rc, rr);
                                let mut rp = Vec::with_capacity(4);
                                rp.extend_from_slice(&rc.to_be_bytes());
                                rp.extend_from_slice(&rr.to_be_bytes());
                                let rf = PtyFrame {
                                    frame_type: PtyFrameType::PtyResize,
                                    flags: 0,
                                    stream_id: 1,
                                    payload: rp,
                                };
                                if let Ok(enc) = rf.encode() {
                                    let _ = writer.write_all(&enc).await;
                                }
                            }
                            if lagged {
                                if let Ok((s, _)) = pty_manager.snapshot(&attach.seat_id) {
                                    last_dims = (s.cols, s.rows);
                                    let off = pty_manager.display_offset(&attach.seat_id).min(0x7fff) as u16;
                                    let snap_frame = PtyFrame {
                                        frame_type: PtyFrameType::ScreenSnapshot,
                                        flags: 1 | (off << 1),
                                        stream_id: 1,
                                        payload: encode_screen_snapshot_binary(&s),
                                    };
                                    writer.write_all(&snap_frame.encode()?).await?;
                                }
                            } else {
                                let frame = PtyFrame {
                                    frame_type: PtyFrameType::PtyOutput,
                                    flags: 0,
                                    stream_id: 1,
                                    payload: coalesced,
                                };
                                writer.write_all(&frame.encode()?).await?;
                            }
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
                            scan_sync_2026(&bytes, &mut sync_active, &mut sync_started_at, &mut sync_tail);
                            // Drain any already-queued burst chunks before snapshotting (eliminates redundant diffs!)
                            let mut exited_code: Option<Option<i32>> = None;
                            loop {
                                match rx.try_recv() {
                                    Ok(PtyEvent::Output(more)) => {
                                        scan_sync_2026(&more, &mut sync_active, &mut sync_started_at, &mut sync_tail);
                                    }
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
                                    Ok(PtyEvent::Resized(_, _)) => {
                                        sync_active = false;
                                    }
                                    Ok(PtyEvent::Exited(c)) => {
                                        exited_code = Some(c);
                                        break;
                                    }
                                    Err(broadcast::error::TryRecvError::Lagged(_)) => {
                                        sync_active = false;
                                    }
                                    Err(_) => break,
                                }
                            }
                            let hold_for_sync = sync_active
                                && sync_started_at.elapsed() < std::time::Duration::from_millis(45);
                            if exited_code.is_some()
                                || (!hold_for_sync
                                    && last_flush.elapsed() >= std::time::Duration::from_millis(8))
                            {
                                if let Ok((s, _)) = pty_manager.snapshot(&attach.seat_id)
                                    && let Some(f) = emit_diff_or_snap(
                                        &s,
                                        pty_manager.display_offset(&attach.seat_id).min(0x7fff) as u16,
                                        &mut last_rows_bin,
                                        &mut last_cursor,
                                        &mut last_dims,
                                        &mut last_scroll_off,
                                    )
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
                    Ok(PtyEvent::Resized(c, r)) => {
                        if raw_mode {
                            last_dims = (c, r);
                            let mut rp = Vec::with_capacity(4);
                            rp.extend_from_slice(&c.to_be_bytes());
                            rp.extend_from_slice(&r.to_be_bytes());
                            let rf = PtyFrame {
                                frame_type: PtyFrameType::PtyResize,
                                flags: 0,
                                stream_id: 1,
                                payload: rp,
                            };
                            if let Ok(enc) = rf.encode() {
                                let _ = writer.write_all(&enc).await;
                                let _ = writer.flush().await;
                            }
                        } else if let Ok((s, _)) = pty_manager.snapshot(&attach.seat_id)
                            && let Some(f) = emit_diff_or_snap(
                                &s,
                                pty_manager.display_offset(&attach.seat_id).min(0x7fff) as u16,
                                &mut last_rows_bin,
                                &mut last_cursor,
                                &mut last_dims,
                                &mut last_scroll_off,
                            )
                        {
                            writer.write_all(&f.encode()?).await?;
                            writer.flush().await?;
                            last_flush = std::time::Instant::now();
                            dirty = false;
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
                            && let Some(f) = emit_diff_or_snap(
                                &s,
                                pty_manager.display_offset(&attach.seat_id).min(0x7fff) as u16,
                                &mut last_rows_bin,
                                &mut last_cursor,
                                &mut last_dims,
                                &mut last_scroll_off,
                            )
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
                        if raw_mode {
                            if let Ok((s, _)) = pty_manager.snapshot(&attach.seat_id) {
                                let off = pty_manager.display_offset(&attach.seat_id).min(0x7fff) as u16;
                                let snap_frame = PtyFrame {
                                    frame_type: PtyFrameType::ScreenSnapshot,
                                    flags: 1 | (off << 1),
                                    stream_id: 1,
                                    payload: encode_screen_snapshot_binary(&s),
                                };
                                writer.write_all(&snap_frame.encode()?).await?;
                                writer.flush().await?;
                            }
                        } else {
                            dirty = true;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = flush_interval.tick(), if !raw_mode && dirty => {
                if sync_active && sync_started_at.elapsed() < std::time::Duration::from_millis(45) {
                    continue;
                }
                sync_active = false;
                dirty = false;
                if let Ok((s, _)) = pty_manager.snapshot(&attach.seat_id)
                    && let Some(f) = emit_diff_or_snap(
                        &s,
                        pty_manager.display_offset(&attach.seat_id).min(0x7fff) as u16,
                        &mut last_rows_bin,
                        &mut last_cursor,
                        &mut last_dims,
                        &mut last_scroll_off,
                    )
                {
                    writer.write_all(&f.encode()?).await?;
                    writer.flush().await?;
                }
                last_flush = std::time::Instant::now();
            }
        }
    }
    drop(rx);
    pty_manager.maybe_release_idle_viewer_pty(&attach.seat_id);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use tokio::net::UnixStream;

    #[cfg(unix)]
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
            sandbox: None,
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
        assert!(w1.osc52_writes.is_empty());
        assert!(w1.osc7501_update.is_none());
        assert!(!bp.load(Ordering::Relaxed));
        let w2 = scanner.feed(b"04h world", &bp);
        assert!(w2.osc52_writes.is_empty());
        assert!(bp.load(Ordering::Relaxed));

        // OSC 52 BEL write split across chunks + query ignored
        let w3 = scanner.feed(b"pre\x1b]52;c;aGVs", &bp);
        assert!(w3.osc52_writes.is_empty());
        let w4 = scanner.feed(b"bG8=\x07\x1b]52;c;?\x07", &bp);
        assert_eq!(w4.osc52_writes, vec!["hello".to_string()]);

        // OSC 52 ST terminator write + DECRST 2004
        let w5 = scanner.feed(b"\x1b]52;c;d29ybGQ=\x1b\\\x1b[?2004l", &bp);
        assert_eq!(w5.osc52_writes, vec!["world".to_string()]);
        assert!(!bp.load(Ordering::Relaxed));

        // OSC 7501 split across chunks (BEL + ST + clear)
        let o1 = scanner.feed(b"run\x1b]7501;state=work", &bp);
        assert!(o1.osc7501_update.is_none());
        let o2 = scanner.feed(b"ing:app=codex\x07", &bp);
        assert_eq!(o2.osc7501_update, Some(Some("working".to_string())));
        let o3 = scanner.feed(b"\x1b]7501;state=done:app=codex\x1b\\", &bp);
        assert_eq!(o3.osc7501_update, Some(Some("done".to_string())));
        let o4 = scanner.feed(b"\x1b]7501;state=clear\x07", &bp);
        assert_eq!(o4.osc7501_update, Some(None));

        // format_paste_bytes respects mode 2004 & sanitizes embedded end-bracket
        assert_eq!(
            format_paste_bytes("a\x1b[201~b", true),
            b"\x1b[200~a [201~b\x1b[201~"
        );
        assert_eq!(format_paste_bytes("line1\r\nline2", false), b"line1\rline2");

        // Byte-at-a-time chunk splits for DECSET/DECRST 2004 (stack boundary overlap)
        let mut s_byte = OutputProtocolScanner::default();
        let bp_byte = AtomicBool::new(false);
        for b in b"x\x1b[?2004hy" {
            let _ = s_byte.feed(&[*b], &bp_byte);
        }
        assert!(bp_byte.load(Ordering::Relaxed));
        for b in b"\x1b[?2004l" {
            let _ = s_byte.feed(&[*b], &bp_byte);
        }
        assert!(!bp_byte.load(Ordering::Relaxed));
    }

    #[test]
    fn alacritty_read_history_captures_full_scrollback_unwrap_and_ansi_without_scrolling() {
        let mut emu = AlacrittyEmulator::new(20, 5);
        for i in 1..=250 {
            emu.feed(format!("line-{i:03}\r\n").as_bytes());
        }
        // Long line that wraps across 2 rows on a 20-col screen
        emu.feed(b"12345678901234567890WRAPPED_TAIL\r\n");
        emu.feed(b"\x1b[32mGREEN_TEXT\x1b[0m\r\n");

        let full = emu.read_history(ReadHistoryOpts::default());
        assert!(!full.alt_screen);
        assert!(full.scrollback_lines >= 200, "scrollback={}", full.scrollback_lines);
        assert_eq!(full.viewport_rows, 5);
        assert!(full.lines.iter().any(|l| l == "line-001"), "missing oldest scrollback line");
        assert!(full.lines.iter().any(|l| l == "line-250"));

        let vis = emu.read_history(ReadHistoryOpts {
            visible_only: true,
            ..Default::default()
        });
        assert!(vis.lines.len() <= 5);
        assert!(!vis.lines.iter().any(|l| l == "line-001"));

        let unwrapped = emu.read_history(ReadHistoryOpts {
            unwrap: true,
            ..Default::default()
        });
        assert!(
            unwrapped.lines.iter().any(|l| l == "12345678901234567890WRAPPED_TAIL"),
            "expected unwrapped line, got tail: {:?}",
            &unwrapped.lines[unwrapped.lines.len().saturating_sub(5)..]
        );

        let ansi = emu.read_history(ReadHistoryOpts {
            format: HistoryFormat::Ansi,
            ..Default::default()
        });
        assert!(ansi.lines.iter().any(|l| l.contains("\x1b[") && l.contains("GREEN_TEXT")));
    }

    #[test]
    fn alt_screen_history_ring_stitches_scrolled_frames_without_duplicating_chrome() {
        let mut ring = AltScreenHistoryRing::default();
        let frame1: Vec<String> = vec![
            "HEADER".into(),
            "turn 1 line a".into(),
            "turn 1 line b".into(),
            "turn 1 line c".into(),
            "turn 2 line a".into(),
            "turn 2 line b".into(),
            "status: working...".into(),
            "footer".into(),
        ];
        ring.ingest_frame(&frame1);
        // Same content with spinner change in footer -> zero duplication!
        let mut frame1_spin = frame1.clone();
        frame1_spin[6] = "status: thinking...".into();
        ring.ingest_frame(&frame1_spin);
        let snap1 = ring.snapshot_lines();
        assert_eq!(snap1.iter().filter(|l| *l == "turn 1 line a").count(), 1);

        // Scrolled down by 2 lines
        let frame2: Vec<String> = vec![
            "HEADER".into(),
            "turn 1 line c".into(),
            "turn 2 line a".into(),
            "turn 2 line b".into(),
            "turn 3 line a".into(),
            "turn 3 line b".into(),
            "status: done".into(),
            "footer".into(),
        ];
        ring.ingest_frame(&frame2);
        let snap2 = ring.snapshot_lines();
        assert!(snap2.iter().any(|l| l == "turn 1 line a"));
        assert!(snap2.iter().any(|l| l == "turn 3 line b"));
        assert_eq!(snap2.iter().filter(|l| *l == "turn 2 line a").count(), 1);
    }

    #[cfg(feature = "ghostty")]
    #[test]
    fn ghostty_read_history_reads_scrollback_and_alt_screen_without_scrolling() {
        let mut emu = GhosttyEmulator::new(40, 6);
        for i in 1..=220 {
            emu.feed(format!("gh-line-{i:03}\r\n").as_bytes());
        }
        let full = emu.read_history(ReadHistoryOpts::default());
        assert!(!full.alt_screen);
        assert!(full.scrollback_lines >= 200);
        assert!(full.lines.iter().any(|l| l.contains("gh-line-001")));
        assert!(full.lines.iter().any(|l| l.contains("gh-line-220")));

        // Enter alt screen
        emu.feed(b"\x1b[?1049h\x1b[2J\x1b[HALT_SCREEN_BODY\r\n");
        assert!(emu.is_alt_screen());
        let alt = emu.read_history(ReadHistoryOpts::default());
        assert!(alt.alt_screen);
        assert!(alt.lines.iter().any(|l| l.contains("ALT_SCREEN_BODY")));
    }

    #[test]
    fn secret_env_scrub_list_includes_lattice_bus_token() {
        assert!(SCRUBBED_SECRET_ENVS.contains(&"LATTICE_BUS_TOKEN"));
        assert!(SCRUBBED_SECRET_ENVS.contains(&"LATTICE_CONTROL_TOKEN"));
        assert!(SCRUBBED_SECRET_ENVS.contains(&"LATTICE_SEAT_TOKEN"));
        assert!(SCRUBBED_SECRET_ENVS.contains(&"LATTICE_VAULT_MASTER_KEY"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pty_tls13_mtls_attach_input_output_and_osc7501_tracking() {
        use lattice_ipc::tls::{build_mtls_client_config, build_mtls_server_config};
        use lattice_ipc::x509::{CertRole, KeyAlg, generate_ca, issue_leaf};
        use tokio_rustls::{TlsAcceptor, TlsConnector};

        let tmp = tempfile::tempdir().unwrap();
        let mgr = PtyManager::new();
        mgr.spawn(PtySpawnSpec {
            seat_id: "seat_tls:1".to_string(),
            program: "sh".to_string(),
            args: vec!["-c".to_string(), "cat".to_string()],
            cwd: tmp.path().to_path_buf(),
            cols: 80,
            rows: 24,
            env: HashMap::new(),
            env_remove: Vec::new(),
            sandbox: None,
        })
        .unwrap();
        assert!(mgr.last_output_epoch_ms("seat_tls:1").is_some());

        let ca = generate_ca("PTY Test CA", 365, KeyAlg::P256).unwrap();
        let srv = issue_leaf(
            &ca.cert_pem,
            &ca.key_pem,
            "pty-server",
            CertRole::Peer,
            &[],
            &[],
            30,
            KeyAlg::P256,
        )
        .unwrap();
        let cli = issue_leaf(
            &ca.cert_pem,
            &ca.key_pem,
            "lattice-cli.local",
            CertRole::Client,
            &[],
            &[],
            30,
            KeyAlg::P256,
        )
        .unwrap();
        let remote_peer = issue_leaf(
            &ca.cert_pem,
            &ca.key_pem,
            "peer-aws",
            CertRole::Peer,
            &[],
            &[],
            30,
            KeyAlg::P256,
        )
        .unwrap();

        for allowed in [
            "cli",
            "tui",
            "ui",
            "hub",
            "localhost",
            "lattice-cli.host1",
            "lattice-tui.host1",
            "lattice-ui.host1",
            "lattice-hub.host1",
            "cli.local",
            "tui.local",
            "ui.local",
        ] {
            assert!(is_local_pty_peer_cert_cn(allowed), "expected allowed CN: {allowed}");
        }
        for rejected in ["peer-aws", "pty-client", "remote-node", ""] {
            assert!(!is_local_pty_peer_cert_cn(rejected), "expected rejected CN: {rejected}");
        }

        let srv_cfg = build_mtls_server_config(
            ca.cert_pem.as_bytes(),
            srv.cert_pem.as_bytes(),
            srv.key_pem.as_bytes(),
        )
        .unwrap();
        let acceptor = Arc::new(TlsAcceptor::from(srv_cfg));
        let (_acc_tx, acc_rx) = watch::channel(acceptor);
        let (shut_tx, shut_rx) = watch::channel(false);

        let tok = "tls_pty_secret_token".to_string();
        let (port, handle) =
            spawn_pty_tls_server(0, acc_rx, tok.clone(), mgr.clone(), shut_rx).unwrap();
        assert!(port > 0);

        let cli_cfg = build_mtls_client_config(
            ca.cert_pem.as_bytes(),
            cli.cert_pem.as_bytes(),
            cli.key_pem.as_bytes(),
        )
        .unwrap();
        let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let server_name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let mut tls_stream = TlsConnector::from(cli_cfg)
            .connect(server_name, tcp)
            .await
            .unwrap();
        assert_eq!(
            tls_stream.get_ref().1.protocol_version(),
            Some(rustls::ProtocolVersion::TLSv1_3)
        );

        let attach = PtyFrame {
            frame_type: PtyFrameType::AuthAttach,
            flags: 0,
            stream_id: 0,
            payload: serde_json::to_vec(&AuthAttachPayload {
                control_token: tok,
                seat_id: "seat_tls:1".to_string(),
                mode: "raw_pty".to_string(),
                cols: Some(80),
                rows: Some(24),
            })
            .unwrap(),
        };
        tls_stream
            .write_all(&attach.encode().unwrap())
            .await
            .unwrap();
        tls_stream.flush().await.unwrap();

        let auth_ok = PtyFrame::read_from(&mut tls_stream).await.unwrap();
        assert_eq!(auth_ok.frame_type, PtyFrameType::AuthOk);
        let init_snap = PtyFrame::read_from(&mut tls_stream).await.unwrap();
        assert_eq!(init_snap.frame_type, PtyFrameType::ScreenSnapshot);

        let before_ms = mgr.last_output_epoch_ms("seat_tls:1").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;

        let input = PtyFrame {
            frame_type: PtyFrameType::PtyInput,
            flags: 0,
            stream_id: 1,
            payload: b"HELLO_MTLS_PTY\x1b]7501;state=working:app=codex\x07\n".to_vec(),
        };
        tls_stream
            .write_all(&input.encode().unwrap())
            .await
            .unwrap();
        tls_stream.flush().await.unwrap();

        let mut collected = Vec::new();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            let f = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                PtyFrame::read_from(&mut tls_stream),
            )
            .await
            .unwrap()
            .unwrap();
            if f.frame_type == PtyFrameType::PtyOutput {
                collected.extend_from_slice(&f.payload);
                if String::from_utf8_lossy(&collected).contains("HELLO_MTLS_PTY") {
                    break;
                }
            }
        }
        assert!(
            String::from_utf8_lossy(&collected).contains("HELLO_MTLS_PTY"),
            "expected echoed output over TLS 1.3 mTLS"
        );
        assert!(mgr.last_output_epoch_ms("seat_tls:1").unwrap() >= before_ms);
        assert_eq!(mgr.osc7501_state("seat_tls:1").as_deref(), Some("working"));

        // Defense-in-depth: a non-local peer cert CN (e.g. "peer-aws") MUST be rejected by spawn_pty_tls_server
        // even with a valid control_token over loopback.
        let peer_cfg = build_mtls_client_config(
            ca.cert_pem.as_bytes(),
            remote_peer.cert_pem.as_bytes(),
            remote_peer.key_pem.as_bytes(),
        )
        .unwrap();
        let peer_tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let peer_sni = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let mut peer_tls = TlsConnector::from(peer_cfg)
            .connect(peer_sni, peer_tcp)
            .await
            .unwrap();
        let peer_attach = PtyFrame {
            frame_type: PtyFrameType::AuthAttach,
            flags: 0,
            stream_id: 0,
            payload: serde_json::to_vec(&AuthAttachPayload {
                control_token: "tls_pty_secret_token".to_string(),
                seat_id: "seat_tls:1".to_string(),
                mode: "raw_pty".to_string(),
                cols: Some(80),
                rows: Some(24),
            })
            .unwrap(),
        };
        let _ = peer_tls.write_all(&peer_attach.encode().unwrap()).await;
        let _ = peer_tls.flush().await;
        let peer_res = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            PtyFrame::read_from(&mut peer_tls),
        )
        .await
        .unwrap();
        assert!(
            peer_res.is_err(),
            "remote peer cert CN 'peer-aws' must be rejected by spawn_pty_tls_server, got: {peer_res:?}"
        );

        let _ = shut_tx.send(true);
        let _ = handle.await;
    }

    #[cfg(unix)]
    #[test]
    fn kill_and_natural_exit_release_master_fd_writer_and_scrollback() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = PtyManager::new();

        // 1. Live seat killed explicitly is removed and all resources dropped immediately.
        mgr.spawn(PtySpawnSpec {
            seat_id: "seat:kill-me".to_string(),
            program: "sh".to_string(),
            args: vec!["-c".to_string(), "sleep 30".to_string()],
            cwd: tmp.path().to_path_buf(),
            cols: 80,
            rows: 24,
            env: HashMap::new(),
            env_remove: Vec::new(),
            sandbox: None,
        })
        .unwrap();
        assert_eq!(mgr.seat_count(), 1);
        assert!(mgr.is_alive("seat:kill-me"));

        mgr.kill("seat:kill-me");
        assert_eq!(mgr.seat_count(), 0);
        assert!(!mgr.is_alive("seat:kill-me"));
        assert!(mgr.snapshot("seat:kill-me").is_err());

        // 2. Naturally exiting seat drops master FD, writer_tx, and heavy emulator while
        // preserving final_snapshot until reaped.
        mgr.spawn(PtySpawnSpec {
            seat_id: "seat:short-lived".to_string(),
            program: "sh".to_string(),
            args: vec!["-c".to_string(), "echo FINAL_OUTPUT_MARKER".to_string()],
            cwd: tmp.path().to_path_buf(),
            cols: 80,
            rows: 24,
            env: HashMap::new(),
            env_remove: Vec::new(),
            sandbox: None,
        })
        .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while mgr.is_alive("seat:short-lived") && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(!mgr.is_alive("seat:short-lived"));

        // Verify master FD, writer_tx, and heavy emulator were all dropped on natural exit.
        {
            let map = mgr.seats.lock().unwrap();
            let inner = map.get("seat:short-lived").unwrap();
            assert!(inner.master.lock().unwrap().is_none(), "master FD must be dropped on exit");
            assert!(inner.writer_tx.lock().unwrap().is_none(), "writer_tx must be dropped on exit");
            assert!(inner.emulator.lock().unwrap().is_none(), "heavy emulator/scrollback must be dropped on exit");
        }
        // Final screen snapshot is still readable until reaped.
        let (snap, alive) = mgr.snapshot("seat:short-lived").unwrap();
        assert!(!alive);
        let text: String = snap
            .grid
            .iter()
            .flat_map(|r| r.iter().map(|c| c.text.as_str()))
            .collect();
        assert!(text.contains("FINAL_OUTPUT_MARKER"), "expected preserved final output, got: {text}");

        // Reaping removes dead seats completely.
        assert_eq!(mgr.reap_dead_seats(), 1);
        assert_eq!(mgr.seat_count(), 0);
        assert!(mgr.snapshot("seat:short-lived").is_err());
    }

    #[test]
    fn spawn_with_strict_sandbox_isolates_child_pty() {
        let caps = lattice_sandbox::probe_capabilities();
        if !caps.strict_available {
            return;
        }
        let base = std::env::current_dir()
            .unwrap()
            .join(format!(".tmp-pty-sbx-test-{}", std::process::id()));
        let wt = base.join("wt");
        let secret_dir = base.join("secret");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir_all(&secret_dir).unwrap();
        let secret_file = secret_dir.join("control.token");
        std::fs::write(&secret_file, "SECRET_PTY_LEAK_TOKEN").unwrap();

        let mut pol = lattice_sandbox::SandboxPolicy::for_worktree(
            lattice_sandbox::SandboxMode::Strict,
            wt.clone(),
        );
        pol.allow_network = false;
        pol.extra_denied_paths.push(secret_dir.clone());

        let mgr = PtyManager::new();
        mgr.spawn(PtySpawnSpec {
            seat_id: "seat:sandboxed-pty".to_string(),
            program: "/bin/sh".to_string(),
            args: vec![
                "-c".to_string(),
                format!(
                    "echo WT_OK > ./wt_probe.txt; cat '{}' 2>&1 || echo READ_DENIED",
                    secret_file.display()
                ),
            ],
            cwd: wt.clone(),
            cols: 80,
            rows: 24,
            env: HashMap::new(),
            env_remove: Vec::new(),
            sandbox: Some(pol),
        })
        .expect("spawn sandboxed PTY");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while mgr.is_alive("seat:sandboxed-pty") && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let (snap, _) = mgr.snapshot("seat:sandboxed-pty").unwrap();
        let text: String = snap
            .grid
            .iter()
            .flat_map(|r| r.iter().map(|c| c.text.as_str()))
            .collect();
        let wt_wrote = wt.join("wt_probe.txt").is_file();
        let _ = std::fs::remove_dir_all(&base);

        assert!(wt_wrote, "sandboxed PTY should write inside its assigned worktree");
        assert!(
            !text.contains("SECRET_PTY_LEAK_TOKEN"),
            "SECURITY FAILURE: sandboxed PTY read host secret: {text}"
        );
        assert!(text.contains("READ_DENIED"));
    }

    #[test]
    fn alacritty_scrollback_displays_history_and_snaps_to_bottom() {
        let mut emu = AlacrittyEmulator::new(80, 12);
        let mut big = String::new();
        for i in 1..=60 {
            big.push_str(&format!("HIST_LINE_{i:02}\r\n"));
        }
        emu.feed(big.as_bytes());
        assert_eq!(emu.display_offset(), 0);
        let bottom_txt: String = emu
            .snapshot()
            .grid
            .iter()
            .flat_map(|r| r.iter().map(|c| c.text.as_str()))
            .collect();
        assert!(bottom_txt.contains("HIST_LINE_60"), "bottom={bottom_txt}");
        assert!(!bottom_txt.contains("HIST_LINE_05"), "bottom={bottom_txt}");

        // Negative delta = scroll UP into history (Lattice convention)
        assert_eq!(emu.scroll_or_route(-35), ScrollOutcome::ScrolledViewport);
        assert!(emu.display_offset() >= 30, "display_offset={}", emu.display_offset());
        let up_txt: String = emu
            .snapshot()
            .grid
            .iter()
            .flat_map(|r| r.iter().map(|c| c.text.as_str()))
            .collect();
        assert!(
            up_txt.contains("HIST_LINE_20") || up_txt.contains("HIST_LINE_25"),
            "expected history lines after scroll_or_route(-35), got: {up_txt}"
        );
        assert!(
            !up_txt.contains("HIST_LINE_60"),
            "still stuck at bottom after scrolling up: {up_txt}"
        );

        // Extreme i32::MIN (top) must never panic or overflow
        assert_eq!(emu.scroll_or_route(i32::MIN), ScrollOutcome::ScrolledViewport);
        let top_txt: String = emu
            .snapshot()
            .grid
            .iter()
            .flat_map(|r| r.iter().map(|c| c.text.as_str()))
            .collect();
        assert!(top_txt.contains("HIST_LINE_01"), "top={top_txt}");

        // Positive delta = scroll DOWN toward live bottom
        assert_eq!(emu.scroll_or_route(i32::MAX), ScrollOutcome::ScrolledViewport);
        assert_eq!(emu.display_offset(), 0);
        let back_txt: String = emu
            .snapshot()
            .grid
            .iter()
            .flat_map(|r| r.iter().map(|c| c.text.as_str()))
            .collect();
        assert!(back_txt.contains("HIST_LINE_60"), "back={back_txt}");
    }

    #[test]
    fn alacritty_seed_scrollback_and_snapshot_preserves_exact_history_and_viewport() {
        let mut src = AlacrittyEmulator::new(60, 10);
        let mut out = String::new();
        for i in 1..=40 {
            out.push_str(&format!("SEED_ROW_{i:02}\r\n"));
        }
        src.feed(out.as_bytes());
        let hist = src.read_history(ReadHistoryOpts {
            format: HistoryFormat::Ansi,
            unwrap: false,
            visible_only: false,
        });
        assert!(!hist.alt_screen);
        assert!(hist.scrollback_lines >= 25, "sb={}", hist.scrollback_lines);
        let sb_lines = &hist.lines[..hist.scrollback_lines.min(hist.lines.len())];
        let snap = src.snapshot();

        // Seed a brand-new client-side AlacrittyEmulator (simulating TUI attach to a running pane)
        let mut dst = AlacrittyEmulator::new(snap.cols, snap.rows);
        dst.seed_scrollback_and_snapshot(sb_lines, &snap);
        assert_eq!(dst.display_offset(), 0);
        assert_eq!(dst.cursor(), (snap.cursor_x, snap.cursor_y));
        let dst_live: String = dst
            .snapshot()
            .grid
            .iter()
            .flat_map(|r| r.iter().map(|c| c.text.as_str()))
            .collect();
        assert!(dst_live.contains("SEED_ROW_40"), "live={dst_live}");

        // Scrolling UP on the freshly-attached client emulator MUST reveal earlier seeded history!
        assert_eq!(dst.scroll_or_route(-25), ScrollOutcome::ScrolledViewport);
        assert!(dst.display_offset() >= 20, "off={}", dst.display_offset());
        let dst_up: String = dst
            .snapshot()
            .grid
            .iter()
            .flat_map(|r| r.iter().map(|c| c.text.as_str()))
            .collect();
        assert!(
            dst_up.contains("SEED_ROW_10") || dst_up.contains("SEED_ROW_15"),
            "expected seeded scrollback lines on scroll up, got: {dst_up}"
        );
    }

    #[tokio::test]
    async fn pty_resize_broadcasts_only_on_change_and_blocks_passive_80x24_hijack() {
        let mgr = PtyManager::new();
        mgr.ensure_virtual_screen("seat-geo", 100, 30);
        let mut rx = mgr.subscribe("seat-geo").unwrap();

        // Real size change emits PtyEvent::Resized(155, 42)
        mgr.resize("seat-geo", 155, 42).unwrap();
        assert_eq!(mgr.size("seat-geo").unwrap(), (155, 42));
        match rx.try_recv().unwrap() {
            PtyEvent::Resized(c, r) => assert_eq!((c, r), (155, 42)),
            other => panic!("expected Resized(155,42), got {other:?}"),
        }

        // Idempotent resize emits NOTHING (zero SIGWINCH / zero flicker)
        mgr.resize("seat-geo", 155, 42).unwrap();
        assert!(rx.try_recv().is_err());

        // Full socket test: Viewer 1 types at 155x42, passive Viewer 2 attaches at 80x24 -> BLOCKED!
        let token = "tok-geo-test";
        let (c1, s1) = tokio::io::duplex(64 * 1024);
        let (c2, s2) = tokio::io::duplex(64 * 1024);
        let m1 = mgr.clone();
        let m2 = mgr.clone();
        let h1 = tokio::spawn(async move {
            let _ = handle_pty_client_io(s1, token.to_string(), m1).await;
        });
        let h2 = tokio::spawn(async move {
            let _ = handle_pty_client_io(s2, token.to_string(), m2).await;
        });

        let (mut r1, mut w1) = tokio::io::split(c1);
        let attach1 = PtyFrame {
            frame_type: PtyFrameType::AuthAttach,
            flags: 0,
            stream_id: 0,
            payload: serde_json::to_vec(&json!({
                "control_token": token,
                "seat_id": "seat-geo",
                "mode": "raw_pty",
                "cols": 155,
                "rows": 42,
            }))
            .unwrap(),
        };
        w1.write_all(&attach1.encode().unwrap()).await.unwrap();
        w1.flush().await.unwrap();
        let _auth_ok = PtyFrame::read_from(&mut r1).await.unwrap();
        let _init_snap = PtyFrame::read_from(&mut r1).await.unwrap();

        // Viewer 1 sends keystroke -> marks Viewer 1 as active input viewer
        let inp = PtyFrame {
            frame_type: PtyFrameType::PtyInput,
            flags: 0,
            stream_id: 1,
            payload: b"a".to_vec(),
        };
        w1.write_all(&inp.encode().unwrap()).await.unwrap();
        w1.flush().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        // Viewer 2 (simulating unfitted background xterm) attaches with 80x24 & sends passive PtyResize(80,24)
        let (mut r2, mut w2) = tokio::io::split(c2);
        let attach2 = PtyFrame {
            frame_type: PtyFrameType::AuthAttach,
            flags: 0,
            stream_id: 0,
            payload: serde_json::to_vec(&json!({
                "control_token": token,
                "seat_id": "seat-geo",
                "mode": "raw_pty",
                "cols": 80,
                "rows": 24,
            }))
            .unwrap(),
        };
        w2.write_all(&attach2.encode().unwrap()).await.unwrap();
        let mut p80 = Vec::with_capacity(4);
        p80.extend_from_slice(&80u16.to_be_bytes());
        p80.extend_from_slice(&24u16.to_be_bytes());
        let r80 = PtyFrame {
            frame_type: PtyFrameType::PtyResize,
            flags: 0,
            stream_id: 1,
            payload: p80,
        };
        w2.write_all(&r80.encode().unwrap()).await.unwrap();
        w2.flush().await.unwrap();
        let _ = PtyFrame::read_from(&mut r2).await.unwrap();
        let _ = PtyFrame::read_from(&mut r2).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        // Seat MUST still be 155x42 — NOT hijacked to 80x24!
        assert_eq!(mgr.size("seat-geo").unwrap(), (155, 42));

        // When Viewer 2 sends an intentional non-80x24 resize (120x36), Viewer 1 MUST be notified!
        let mut p120 = Vec::with_capacity(4);
        p120.extend_from_slice(&120u16.to_be_bytes());
        p120.extend_from_slice(&36u16.to_be_bytes());
        let r120 = PtyFrame {
            frame_type: PtyFrameType::PtyResize,
            flags: 0,
            stream_id: 1,
            payload: p120,
        };
        w2.write_all(&r120.encode().unwrap()).await.unwrap();
        w2.flush().await.unwrap();
        let notified = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            PtyFrame::read_from(&mut r1),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(notified.frame_type, PtyFrameType::PtyResize);
        assert_eq!(notified.payload.len(), 4);
        assert_eq!(
            (
                u16::from_be_bytes([notified.payload[0], notified.payload[1]]),
                u16::from_be_bytes([notified.payload[2], notified.payload[3]])
            ),
            (120, 36)
        );

        drop(w1);
        drop(r1);
        drop(w2);
        drop(r2);
        let _ = h1.await;
        let _ = h2.await;
    }

    #[test]
    fn alacritty_emulator_tracks_dectcem_cursor_visibility() {
        let mut emu = AlacrittyEmulator::new(80, 24);
        assert!(emu.cursor_visible(), "cursor starts visible by default");
        emu.feed(b"\x1b[?25lstreaming spinner...");
        assert!(
            !emu.cursor_visible(),
            "DECTCEM hide (\\x1b[?25l) must mark cursor_visible() = false"
        );
        emu.feed(b"\x1b[?25hready> ");
        assert!(
            emu.cursor_visible(),
            "DECTCEM show (\\x1b[?25h) must restore cursor_visible() = true"
        );
    }

    #[cfg(unix)]
    #[test]
    fn hot_reload_handoff_and_adopt_preserves_live_pty_pid_and_state() {
        let mgr1 = PtyManager::new();
        let pid1 = mgr1
            .spawn(PtySpawnSpec {
                seat_id: "seat-hr-1".to_string(),
                program: "/bin/sh".to_string(),
                args: vec![],
                cwd: std::env::temp_dir(),
                cols: 96,
                rows: 28,
                env: HashMap::new(),
                env_remove: vec![],
                sandbox: None,
            })
            .unwrap()
            .expect("child pid");
        mgr1.write_input("seat-hr-1", b"HOT_RELOAD_TOKEN=survives_12345\n")
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(120));

        // Hand off from old PtyManager into a brand-new PtyManager (simulating execv)
        let handoff = mgr1.prepare_hot_reload_handoff();
        assert_eq!(handoff.len(), 1);
        assert_eq!(handoff[0].seat_id, "seat-hr-1");
        assert_eq!(handoff[0].pid, Some(pid1));
        assert_eq!(handoff[0].cols, 96);
        assert_eq!(handoff[0].rows, 28);

        let mgr2 = PtyManager::new();
        let adopted = mgr2.adopt_hot_reload_seats(handoff);
        assert_eq!(adopted, 1);
        assert!(mgr2.is_alive("seat-hr-1"));
        assert_eq!(mgr2.pid("seat-hr-1"), Some(pid1));

        // Drop mgr1 (old daemon shutdown) — child process MUST stay alive & responsive in mgr2!
        drop(mgr1);
        std::thread::sleep(std::time::Duration::from_millis(80));
        assert!(mgr2.is_alive("seat-hr-1"));

        // Verify shell variable state survived and resize/write/read work on adopted Inherited FD!
        mgr2.resize("seat-hr-1", 110, 32).unwrap();
        assert_eq!(mgr2.size("seat-hr-1").unwrap(), (110, 32));
        mgr2.write_input("seat-hr-1", b"echo MARKER:$HOT_RELOAD_TOKEN:$$\n")
            .unwrap();
        let mut saw_marker = false;
        let expected = format!("MARKER:survives_12345:{pid1}");
        for _ in 0..30 {
            let (hist, alive) = mgr2
                .read_history("seat-hr-1", ReadHistoryOpts::default())
                .unwrap();
            assert!(alive);
            if hist.lines.iter().any(|l| l.contains(&expected)) {
                saw_marker = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(
            saw_marker,
            "adopted PTY must preserve live shell variable and exact child PID {pid1}"
        );
        mgr2.kill_all();
    }
}
