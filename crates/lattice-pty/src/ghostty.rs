use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::thread::{self, JoinHandle};

use lattice_core::terminal::{
    DirtyRow, ScreenSnapshot, TerminalCell, TerminalColor, TerminalEmulator,
};
use libghostty_vt::fmt::{Format as GhosttyFormat, Formatter, FormatterOptions};
use libghostty_vt::render::{CellIterator, CursorViewport, Dirty, RenderState, RowIterator};
use libghostty_vt::screen::{CellContentTag, CellWide, Screen};
use libghostty_vt::style::{PaletteIndex, RgbColor, StyleColor, Underline};
use libghostty_vt::terminal::{
    ColorScheme, ConformanceLevel, DeviceAttributeFeature, DeviceAttributes, DeviceType,
    PrimaryDeviceAttributes, ScrollViewport, SecondaryDeviceAttributes, SizeReportSize,
    TertiaryDeviceAttributes,
};
use libghostty_vt::{Terminal, TerminalOptions};

use crate::{
    HistoryFormat, PaneHistorySnapshot, ReadHistoryOpts, ScrollOutcome, format_row_ansi,
    format_row_text, split_formatted_lines,
};

enum GhosttyCmd {
    Feed {
        bytes: Vec<u8>,
        replies_tx: SyncSender<Vec<Vec<u8>>>,
    },
    Resize {
        cols: u16,
        rows: u16,
    },
    Scroll {
        delta: i32,
        tx: SyncSender<ScrollOutcome>,
    },
    ScrollToBottom,
    Cursor {
        tx: SyncSender<(u16, u16)>,
    },
    Snapshot {
        tx: SyncSender<ScreenSnapshot>,
    },
    ReadHistory {
        opts: ReadHistoryOpts,
        tx: SyncSender<PaneHistorySnapshot>,
    },
    TakeDirtyRows {
        tx: SyncSender<Vec<DirtyRow>>,
    },
    Shutdown,
}

/// Real Ghostty VT terminal emulator (`libghostty-vt` via `vtmux-ghostty-vt`).
///
/// Because `libghostty-vt`'s C API is `!Send` / `!Sync`, each `GhosttyEmulator`
/// owns a dedicated lightweight OS thread holding the Ghostty `Terminal` and
/// reusable `RenderState` / `RowIterator` / `CellIterator` handles, communicating
/// over typed channels with zero unsafe `Send` assumptions.
pub struct GhosttyEmulator {
    tx: Sender<GhosttyCmd>,
    pending_replies: Vec<Vec<u8>>,
    alt_screen: Arc<AtomicBool>,
    cols: u16,
    rows: u16,
    handle: Option<JoinHandle<()>>,
}

impl GhosttyEmulator {
    pub fn new(cols: u16, rows: u16) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let (tx, rx) = mpsc::channel::<GhosttyCmd>();
        let alt_screen = Arc::new(AtomicBool::new(false));
        let alt_for_actor = alt_screen.clone();
        let handle = thread::Builder::new()
            .name("lattice-ghostty-vt".to_string())
            .spawn(move || run_ghostty_actor(cols, rows, rx, alt_for_actor))
            .expect("spawn ghostty vt actor thread");
        Self {
            tx,
            pending_replies: Vec::new(),
            alt_screen,
            cols,
            rows,
            handle: Some(handle),
        }
    }

    pub fn is_alt_screen(&self) -> bool {
        self.alt_screen.load(Ordering::Relaxed)
    }

    pub fn read_history(&mut self, opts: ReadHistoryOpts) -> PaneHistorySnapshot {
        let (htx, hrx) = mpsc::sync_channel(1);
        if self.tx.send(GhosttyCmd::ReadHistory { opts, tx: htx }).is_ok()
            && let Ok(hist) = hrx.recv()
        {
            return hist;
        }
        PaneHistorySnapshot {
            lines: Vec::new(),
            alt_screen: self.is_alt_screen(),
            scrollback_lines: 0,
            viewport_rows: self.rows as usize,
            used_passive_alt_ring: false,
        }
    }

    pub fn take_pty_replies(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.pending_replies)
    }

    pub fn scroll_or_route(&mut self, delta: i32) -> ScrollOutcome {
        let (stx, srx) = mpsc::sync_channel(1);
        if self.tx.send(GhosttyCmd::Scroll { delta, tx: stx }).is_ok()
            && let Ok(outcome) = srx.recv()
        {
            return outcome;
        }
        ScrollOutcome::NoOp
    }

    pub fn scroll_to_bottom(&mut self) {
        let _ = self.tx.send(GhosttyCmd::ScrollToBottom);
    }

    pub fn display_offset(&self) -> usize {
        0
    }

    pub fn mouse_tracking_enabled(&self) -> bool {
        false
    }
}

impl Drop for GhosttyEmulator {
    fn drop(&mut self) {
        // Signal actor thread to exit and clean up asynchronously; never block callers/Tokio workers.
        let _ = self.tx.send(GhosttyCmd::Shutdown);
        let _ = self.handle.take();
    }
}

impl TerminalEmulator for GhosttyEmulator {
    fn feed(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let (rtx, rrx) = mpsc::sync_channel(1);
        if self
            .tx
            .send(GhosttyCmd::Feed {
                bytes: bytes.to_vec(),
                replies_tx: rtx,
            })
            .is_ok()
            && let Ok(mut replies) = rrx.recv()
        {
            self.pending_replies.append(&mut replies);
        }
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        self.cols = cols;
        self.rows = rows;
        let _ = self.tx.send(GhosttyCmd::Resize { cols, rows });
    }

    fn cursor(&self) -> (u16, u16) {
        let (ctx, crx) = mpsc::sync_channel(1);
        if self.tx.send(GhosttyCmd::Cursor { tx: ctx }).is_ok()
            && let Ok(pos) = crx.recv()
        {
            return pos;
        }
        (0, 0)
    }

    fn snapshot(&mut self) -> ScreenSnapshot {
        let (stx, srx) = mpsc::sync_channel(1);
        if self.tx.send(GhosttyCmd::Snapshot { tx: stx }).is_ok()
            && let Ok(snap) = srx.recv()
        {
            return snap;
        }
        ScreenSnapshot {
            cols: self.cols,
            rows: self.rows,
            cursor_x: 0,
            cursor_y: 0,
            grid: vec![vec![blank_cell(); self.cols as usize]; self.rows as usize],
        }
    }

    fn take_dirty_rows(&mut self) -> Vec<DirtyRow> {
        let (dtx, drx) = mpsc::sync_channel(1);
        if self.tx.send(GhosttyCmd::TakeDirtyRows { tx: dtx }).is_ok()
            && let Ok(rows) = drx.recv()
        {
            return rows;
        }
        Vec::new()
    }
}

fn blank_cell() -> TerminalCell {
    TerminalCell {
        text: " ".to_string(),
        fg: TerminalColor::Default,
        bg: TerminalColor::Default,
        bold: false,
        italic: false,
        underline: false,
        inverse: false,
    }
}

fn map_style_color(c: StyleColor) -> TerminalColor {
    match c {
        StyleColor::None => TerminalColor::Default,
        StyleColor::Palette(PaletteIndex(idx)) => TerminalColor::Indexed(idx),
        StyleColor::Rgb(rgb) => TerminalColor::Rgb(rgb.r, rgb.g, rgb.b),
    }
}

fn run_ghostty_actor(
    initial_cols: u16,
    initial_rows: u16,
    rx: Receiver<GhosttyCmd>,
    alt_screen_flag: Arc<AtomicBool>,
) {
    // Declared BEFORE `term` so Rust drops `term` before `replies` (callback lifetime safety).
    let replies: RefCell<Vec<Vec<u8>>> = RefCell::new(Vec::new());

    let mut term = Terminal::new(TerminalOptions {
        cols: initial_cols,
        rows: initial_rows,
        max_scrollback: 2 * 1024 * 1024, // 2 MiB scrollback per seat
    })
    .expect("create libghostty-vt terminal");

    // Configure sensible dark theme defaults so OSC 10/11 queries answer immediately.
    let _ = term.set_default_fg_color(Some(RgbColor {
        r: 230,
        g: 235,
        b: 245,
    }));
    let _ = term.set_default_bg_color(Some(RgbColor {
        r: 16,
        g: 18,
        b: 24,
    }));
    let _ = term.set_default_cursor_color(Some(RgbColor {
        r: 230,
        g: 235,
        b: 245,
    }));

    // Register full terminal effect callbacks (DSR, DA1/DA2/DA3, dark scheme, XTWINOPS, XTVERSION).
    let _ = term.on_pty_write({
        let replies = &replies;
        move |_t, data| {
            if !data.is_empty() {
                replies.borrow_mut().push(data.to_vec());
            }
        }
    });
    let _ = term.on_device_attributes(|_t| {
        Some(DeviceAttributes {
            primary: PrimaryDeviceAttributes::new(
                ConformanceLevel::VT220,
                &[
                    DeviceAttributeFeature::COLUMNS_132,
                    DeviceAttributeFeature::ANSI_COLOR,
                    DeviceAttributeFeature::SELECTIVE_ERASE,
                ],
            ),
            secondary: SecondaryDeviceAttributes {
                device_type: DeviceType::VT220,
                firmware_version: 1,
                rom_cartridge: 0,
            },
            tertiary: TertiaryDeviceAttributes::default(),
        })
    });
    let _ = term.on_color_scheme(|_t| Some(ColorScheme::Dark));
    let _ = term.on_size(|t| {
        Some(SizeReportSize {
            rows: t.rows().unwrap_or(24),
            columns: t.cols().unwrap_or(80),
            cell_width: 8,
            cell_height: 16,
        })
    });
    let _ = term.on_xtversion(|_t| Some("lattice-ghostty-vt 1.0"));

    let mut render_state = RenderState::new().expect("create libghostty-vt render state");
    let mut row_iter = RowIterator::new().expect("create libghostty-vt row iterator");
    let mut cell_iter = CellIterator::new().expect("create libghostty-vt cell iterator");

    let mut cols = initial_cols.clamp(1, 512);
    let mut rows = initial_rows.clamp(1, 256);
    let mut cached_grid: Vec<Vec<TerminalCell>> =
        vec![vec![blank_cell(); cols as usize]; rows as usize];
    let mut grapheme_buf = String::with_capacity(16);
    let mut force_full_sync = true;
    let mut scrolled_up = false;

    while let Ok(cmd) = rx.recv() {
        match cmd {
            GhosttyCmd::Feed { bytes, replies_tx } => {
                term.vt_write(&bytes);
                let in_alt = term.active_screen().ok() == Some(Screen::Alternate);
                alt_screen_flag.store(in_alt, Ordering::Relaxed);
                let out = std::mem::take(&mut *replies.borrow_mut());
                let _ = replies_tx.send(out);
            }
            GhosttyCmd::Resize {
                cols: new_cols,
                rows: new_rows,
            } => {
                let nc = new_cols.clamp(1, 512);
                let nr = new_rows.clamp(1, 256);
                if nc != cols || nr != rows {
                    let _ = term.resize(nc, nr, 8, 16);
                    force_full_sync = true;
                }
            }
            GhosttyCmd::Scroll { delta, tx } => {
                let outcome = if delta == i32::MAX {
                    if scrolled_up {
                        term.scroll_viewport(ScrollViewport::Bottom);
                        scrolled_up = false;
                        force_full_sync = true;
                    }
                    ScrollOutcome::ScrolledViewport
                } else if term.is_mouse_tracking().unwrap_or(false) {
                    ScrollOutcome::ForwardMouseWheel
                } else if term.active_screen().ok() == Some(Screen::Alternate) {
                    ScrollOutcome::ForwardAltArrows
                } else {
                    if delta == i32::MIN {
                        term.scroll_viewport(ScrollViewport::Top);
                        scrolled_up = true;
                    } else {
                        term.scroll_viewport(ScrollViewport::Delta(delta as isize));
                        if delta < 0 {
                            scrolled_up = true;
                        }
                    }
                    force_full_sync = true;
                    ScrollOutcome::ScrolledViewport
                };
                let _ = tx.send(outcome);
            }
            GhosttyCmd::ScrollToBottom => {
                if scrolled_up {
                    term.scroll_viewport(ScrollViewport::Bottom);
                    scrolled_up = false;
                    force_full_sync = true;
                }
            }
            GhosttyCmd::Cursor { tx } => {
                let pos = (term.cursor_x().unwrap_or(0), term.cursor_y().unwrap_or(0));
                let _ = tx.send(pos);
            }
            GhosttyCmd::Snapshot { tx } => {
                let (_changed, (cursor_x, cursor_y)) = sync_render_state(
                    &term,
                    &mut render_state,
                    &mut row_iter,
                    &mut cell_iter,
                    &mut cols,
                    &mut rows,
                    &mut cached_grid,
                    &mut grapheme_buf,
                    &mut force_full_sync,
                );
                let _ = tx.send(ScreenSnapshot {
                    cols,
                    rows,
                    cursor_x,
                    cursor_y,
                    grid: cached_grid.clone(),
                });
            }
            GhosttyCmd::ReadHistory { opts, tx } => {
                let in_alt = term.active_screen().ok() == Some(Screen::Alternate);
                alt_screen_flag.store(in_alt, Ordering::Relaxed);
                let scrollback_lines = term.scrollback_rows().unwrap_or(0);
                let viewport_rows = term.rows().unwrap_or(rows) as usize;
                let lines = if opts.visible_only {
                    let _ = sync_render_state(
                        &term,
                        &mut render_state,
                        &mut row_iter,
                        &mut cell_iter,
                        &mut cols,
                        &mut rows,
                        &mut cached_grid,
                        &mut grapheme_buf,
                        &mut force_full_sync,
                    );
                    cached_grid
                        .iter()
                        .map(|r| match opts.format {
                            HistoryFormat::Text => format_row_text(r),
                            HistoryFormat::Ansi => format_row_ansi(r),
                        })
                        .collect()
                } else {
                    let fmt_kind = match opts.format {
                        HistoryFormat::Text => GhosttyFormat::Plain,
                        HistoryFormat::Ansi => GhosttyFormat::Vt,
                    };
                    let fmt_opts = FormatterOptions::new()
                        .with_format(fmt_kind)
                        .with_unwrap(opts.unwrap)
                        .with_trim(true);
                    match Formatter::new(&term, fmt_opts)
                        .and_then(|mut f| f.format_alloc(None))
                    {
                        Ok(bytes) => {
                            let s = String::from_utf8_lossy(bytes.as_slice());
                            split_formatted_lines(&s)
                        }
                        Err(_) => {
                            let _ = sync_render_state(
                                &term,
                                &mut render_state,
                                &mut row_iter,
                                &mut cell_iter,
                                &mut cols,
                                &mut rows,
                                &mut cached_grid,
                                &mut grapheme_buf,
                                &mut force_full_sync,
                            );
                            cached_grid
                                .iter()
                                .map(|r| match opts.format {
                                    HistoryFormat::Text => format_row_text(r),
                                    HistoryFormat::Ansi => format_row_ansi(r),
                                })
                                .collect()
                        }
                    }
                };
                let _ = tx.send(PaneHistorySnapshot {
                    lines,
                    alt_screen: in_alt,
                    scrollback_lines,
                    viewport_rows,
                    used_passive_alt_ring: false,
                });
            }
            GhosttyCmd::TakeDirtyRows { tx } => {
                let (changed, _) = sync_render_state(
                    &term,
                    &mut render_state,
                    &mut row_iter,
                    &mut cell_iter,
                    &mut cols,
                    &mut rows,
                    &mut cached_grid,
                    &mut grapheme_buf,
                    &mut force_full_sync,
                );
                let dirty_rows: Vec<DirtyRow> = changed
                    .into_iter()
                    .filter_map(|row_idx| {
                        cached_grid.get(row_idx as usize).map(|cells| DirtyRow {
                            row: row_idx,
                            cells: cells.clone(),
                        })
                    })
                    .collect();
                let _ = tx.send(dirty_rows);
            }
            GhosttyCmd::Shutdown => break,
        }
    }
}

fn sync_render_state<'cb>(
    term: &Terminal<'static, 'cb>,
    render_state: &mut RenderState<'static>,
    row_iter: &mut RowIterator<'static>,
    cell_iter: &mut CellIterator<'static>,
    cols: &mut u16,
    rows: &mut u16,
    cached_grid: &mut Vec<Vec<TerminalCell>>,
    grapheme_buf: &mut String,
    force_full: &mut bool,
) -> (Vec<u16>, (u16, u16)) {
    let Ok(snap) = render_state.update(term) else {
        return (Vec::new(), (0, 0));
    };

    let cur_cols = snap.cols().unwrap_or(*cols).clamp(1, 512);
    let cur_rows = snap.rows().unwrap_or(*rows).clamp(1, 256);
    let dims_changed = cur_cols != *cols
        || cur_rows != *rows
        || cached_grid.len() != cur_rows as usize
        || cached_grid
            .first()
            .map(|r| r.len() != cur_cols as usize)
            .unwrap_or(true);

    if dims_changed {
        *cols = cur_cols;
        *rows = cur_rows;
        *cached_grid = vec![vec![blank_cell(); cur_cols as usize]; cur_rows as usize];
        *force_full = true;
    }

    let dirty_state = snap.dirty().unwrap_or(Dirty::Full);
    let cursor = match snap.cursor_viewport().ok().flatten() {
        Some(CursorViewport { x, y, .. }) => (x, y),
        None => (term.cursor_x().unwrap_or(0), term.cursor_y().unwrap_or(0)),
    };

    if !*force_full && matches!(dirty_state, Dirty::Clean) {
        return (Vec::new(), cursor);
    }

    let read_all = *force_full || matches!(dirty_state, Dirty::Full);
    let mut changed_indices = Vec::new();

    if let Ok(mut riter) = row_iter.update(&snap) {
        let mut y: usize = 0;
        while let Some(row) = riter.next() {
            if y >= *rows as usize {
                break;
            }
            let row_dirty = row.dirty().unwrap_or(true);
            if read_all || row_dirty {
                let target_row = &mut cached_grid[y];
                if let Ok(mut citer) = cell_iter.update(row) {
                    let mut x: usize = 0;
                    while let Some(cell) = citer.next() {
                        if x >= *cols as usize {
                            break;
                        }
                        target_row[x] = decode_ghostty_cell(cell, grapheme_buf);
                        x += 1;
                    }
                    while x < *cols as usize {
                        target_row[x] = blank_cell();
                        x += 1;
                    }
                }
                let _ = row.set_dirty(false);
                changed_indices.push(y as u16);
            }
            y += 1;
        }
    }

    let _ = snap.set_dirty(Dirty::Clean);
    *force_full = false;
    (changed_indices, cursor)
}

fn decode_ghostty_cell(
    cell: &libghostty_vt::render::CellIteration<'_, '_>,
    grapheme_buf: &mut String,
) -> TerminalCell {
    let raw = match cell.raw_cell() {
        Ok(r) => r,
        Err(_) => return blank_cell(),
    };

    let wide = raw.wide().unwrap_or(CellWide::Narrow);
    let text = if matches!(wide, CellWide::SpacerTail | CellWide::SpacerHead) {
        String::new()
    } else {
        grapheme_buf.clear();
        if cell.graphemes_utf8(grapheme_buf).is_ok() && !grapheme_buf.is_empty() {
            grapheme_buf.clone()
        } else {
            " ".to_string()
        }
    };

    let content_tag = raw.content_tag().unwrap_or(CellContentTag::Codepoint);
    let has_styling = cell.has_styling().unwrap_or(false);

    // Ultra-fast path: unstyled regular text cell (90%+ of screen cells)
    if !has_styling
        && matches!(
            content_tag,
            CellContentTag::Codepoint | CellContentTag::CodepointGrapheme
        )
    {
        return TerminalCell {
            text,
            fg: TerminalColor::Default,
            bg: TerminalColor::Default,
            bold: false,
            italic: false,
            underline: false,
            inverse: false,
        };
    }

    let style = if has_styling {
        cell.style().unwrap_or_default()
    } else {
        Default::default()
    };

    let fg = map_style_color(style.fg_color);
    let bg = match content_tag {
        CellContentTag::BgColorPalette => raw
            .bg_color_palette()
            .map(|p| TerminalColor::Indexed(p.0))
            .unwrap_or(TerminalColor::Default),
        CellContentTag::BgColorRgb => raw
            .bg_color_rgb()
            .map(|rgb| TerminalColor::Rgb(rgb.r, rgb.g, rgb.b))
            .unwrap_or(TerminalColor::Default),
        _ => map_style_color(style.bg_color),
    };

    TerminalCell {
        text,
        fg,
        bg,
        bold: style.bold,
        italic: style.italic,
        underline: style.underline != Underline::None,
        inverse: style.inverse,
    }
}
