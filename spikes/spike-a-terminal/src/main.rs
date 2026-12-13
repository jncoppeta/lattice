use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::cell::Flags as AlacFlags;
use alacritty_terminal::term::{Config as AlacConfig, Term, TermDamage};
use alacritty_terminal::vte::ansi::{Color as AlacColor, NamedColor, Processor as AlacProcessor};
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use ratatui::Terminal as RatatuiTerminal;
use ratatui::backend::TestBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color as RColor, Modifier, Style as RStyle};
use ratatui::text::{Line as RLine, Span};
use ratatui::widgets::{Block, Borders, Paragraph};

#[derive(Debug, Clone, PartialEq, Eq)]
struct CellSnapshot {
    text: String,
    fg: RColor,
    bg: RColor,
    bold: bool,
    italic: bool,
    underline: bool,
    inverse: bool,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
struct FidelityReport {
    engine: &'static str,
    color_16: bool,
    color_256: bool,
    color_truecolor_fg: bool,
    color_truecolor_bg: bool,
    attr_bold: bool,
    attr_italic: bool,
    attr_underline: bool,
    attr_inverse: bool,
    wide_cjk: bool,
    grapheme_comb: bool,
    cursor_pos_ok: bool,
    alt_screen_restore_ok: bool,
    resize_ok: bool,
    reflow_on_narrow: bool,
    dirty_row_tracking: bool,
}

// ============================================================================
// Optional Engine: libghostty-vt (enabled only with `--features ghostty`)
// ============================================================================
#[cfg(feature = "ghostty")]
mod ghostty_impl {
    use super::*;
    use ghostty_vt_rs_sys as gvt;
    use std::ffi::c_void;
    use std::ptr;

    pub struct GhosttyEngine {
        term: gvt::Terminal,
        render_state: gvt::RenderState,
        row_iter: gvt::RenderStateRowIterator,
        row_cells: gvt::RenderStateRowCells,
        cols: u16,
        rows: u16,
    }

    impl GhosttyEngine {
        pub fn new(cols: u16, rows: u16) -> Self {
            unsafe {
                let mut term: gvt::Terminal = ptr::null_mut();
                assert_eq!(gvt::ghostty_terminal_new(ptr::null(), &mut term, cols, rows), gvt::Result::SUCCESS);
                let mut render_state: gvt::RenderState = ptr::null_mut();
                assert_eq!(gvt::ghostty_render_state_new(ptr::null(), &mut render_state), gvt::Result::SUCCESS);
                let mut row_iter: gvt::RenderStateRowIterator = ptr::null_mut();
                assert_eq!(gvt::ghostty_render_state_row_iterator_new(ptr::null(), &mut row_iter), gvt::Result::SUCCESS);
                let mut row_cells: gvt::RenderStateRowCells = ptr::null_mut();
                assert_eq!(gvt::ghostty_render_state_row_cells_new(ptr::null(), &mut row_cells), gvt::Result::SUCCESS);
                Self { term, render_state, row_iter, row_cells, cols, rows }
            }
        }
        pub fn feed(&mut self, bytes: &[u8]) {
            unsafe { gvt::ghostty_terminal_vt_write(self.term, bytes.as_ptr(), bytes.len()); }
        }
        pub fn resize(&mut self, cols: u16, rows: u16) {
            unsafe {
                assert_eq!(gvt::ghostty_terminal_resize(self.term, cols, rows, 8, 16), gvt::Result::SUCCESS);
                self.cols = cols;
                self.rows = rows;
            }
        }
        pub fn cursor_xy(&self) -> (u16, u16) {
            unsafe {
                let (mut x, mut y) = (0u16, 0u16);
                gvt::ghostty_terminal_get(self.term, gvt::TerminalData::CURSOR_X, (&mut x as *mut u16).cast::<c_void>());
                gvt::ghostty_terminal_get(self.term, gvt::TerminalData::CURSOR_Y, (&mut y as *mut u16).cast::<c_void>());
                (x, y)
            }
        }
        pub fn update_and_count_dirty_rows(&mut self) -> usize {
            unsafe {
                assert_eq!(gvt::ghostty_render_state_update(self.render_state, self.term), gvt::Result::SUCCESS);
                gvt::ghostty_render_state_get(self.render_state, gvt::RenderStateData::ROW_ITERATOR, (&mut self.row_iter as *mut gvt::RenderStateRowIterator).cast::<c_void>());
                let (mut n, mut y) = (0usize, 0u16);
                while gvt::ghostty_render_state_row_iterator_next_dirty(self.row_iter, &mut y) { n += 1; }
                let _ = gvt::ghostty_render_state_clean(self.render_state);
                n
            }
        }
        pub fn snapshot_grid(&mut self) -> Vec<Vec<CellSnapshot>> {
            unsafe {
                assert_eq!(gvt::ghostty_render_state_update(self.render_state, self.term), gvt::Result::SUCCESS);
                gvt::ghostty_render_state_get(self.render_state, gvt::RenderStateData::ROW_ITERATOR, (&mut self.row_iter as *mut gvt::RenderStateRowIterator).cast::<c_void>());
                let mut grid = Vec::with_capacity(self.rows as usize);
                let mut cp_buf = [0u32; 16];
                while gvt::ghostty_render_state_row_iterator_next(self.row_iter) {
                    gvt::ghostty_render_state_row_get(self.row_iter, gvt::RenderStateRowData::CELLS, (&mut self.row_cells as *mut gvt::RenderStateRowCells).cast::<c_void>());
                    let mut row_vec = Vec::with_capacity(self.cols as usize);
                    while gvt::ghostty_render_state_row_cells_next(self.row_cells) {
                        let mut style: gvt::Style = std::mem::zeroed();
                        gvt::ghostty_style_default(&mut style);
                        let _ = gvt::ghostty_render_state_row_cells_get(self.row_cells, gvt::RenderStateRowCellsData::STYLE, (&mut style as *mut gvt::Style).cast::<c_void>());
                        let mut gbuf = gvt::CodepointBuffer { ptr: cp_buf.as_mut_ptr(), cap: cp_buf.len(), len: 0 };
                        let _ = gvt::ghostty_render_state_row_cells_get(self.row_cells, gvt::RenderStateRowCellsData::GRAPHEMES_BUF, (&mut gbuf as *mut gvt::CodepointBuffer).cast::<c_void>());
                        let mut text = String::new();
                        for &cp in &cp_buf[..gbuf.len.min(cp_buf.len())] {
                            if let Some(ch) = char::from_u32(cp) { text.push(ch); }
                        }
                        if text.is_empty() { text.push(' '); }
                        let fg = match style.fg_color.tag as u32 {
                            gvt::StyleColorTag::PALETTE => RColor::Indexed(style.fg_color.value.palette),
                            gvt::StyleColorTag::RGB => { let r = style.fg_color.value.rgb; RColor::Rgb(r.r, r.g, r.b) }
                            _ => RColor::Reset,
                        };
                        let bg = match style.bg_color.tag as u32 {
                            gvt::StyleColorTag::PALETTE => RColor::Indexed(style.bg_color.value.palette),
                            gvt::StyleColorTag::RGB => { let r = style.bg_color.value.rgb; RColor::Rgb(r.r, r.g, r.b) }
                            _ => RColor::Reset,
                        };
                        row_vec.push(CellSnapshot {
                            text, fg, bg,
                            bold: (style.flags & gvt::STYLE_FLAG_BOLD) != 0,
                            italic: (style.flags & gvt::STYLE_FLAG_ITALIC) != 0,
                            underline: (style.flags & gvt::STYLE_UNDERLINE_MASK) != 0,
                            inverse: (style.flags & gvt::STYLE_FLAG_INVERSE) != 0,
                        });
                    }
                    grid.push(row_vec);
                }
                let _ = gvt::ghostty_render_state_clean(self.render_state);
                grid
            }
        }
        pub fn render_to_ratatui(&mut self, buf: &mut ratatui::buffer::Buffer, area: Rect) {
            let grid = self.snapshot_grid();
            render_grid_to_buffer(&grid, buf, area);
        }
    }

    impl Drop for GhosttyEngine {
        fn drop(&mut self) {
            unsafe {
                gvt::ghostty_render_state_row_cells_free(self.row_cells);
                gvt::ghostty_render_state_row_iterator_free(self.row_iter);
                gvt::ghostty_render_state_free(self.render_state);
                gvt::ghostty_terminal_free(self.term);
            }
        }
    }
}

// ============================================================================
// Engine 1 (Pure Rust): alacritty_terminal 0.26.0 (Apache-2.0)
// ============================================================================
#[derive(Clone, Copy)]
struct SimpleSize {
    cols: usize,
    rows: usize,
}

impl Dimensions for SimpleSize {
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

struct AlacrittyEngine {
    term: Term<VoidListener>,
    processor: AlacProcessor,
    cols: u16,
    rows: u16,
}

impl AlacrittyEngine {
    fn new(cols: u16, rows: u16) -> Self {
        let size = SimpleSize {
            cols: cols as usize,
            rows: rows as usize,
        };
        let term = Term::new(AlacConfig::default(), &size, VoidListener);
        Self {
            term,
            processor: AlacProcessor::new(),
            cols,
            rows,
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        self.processor.advance(&mut self.term, bytes);
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        let size = SimpleSize {
            cols: cols as usize,
            rows: rows as usize,
        };
        self.term.resize(size);
        self.cols = cols;
        self.rows = rows;
    }

    fn cursor_xy(&self) -> (u16, u16) {
        let pt = self.term.grid().cursor.point;
        (pt.column.0 as u16, pt.line.0 as u16)
    }

    fn count_dirty_rows(&mut self) -> usize {
        let count = match self.term.damage() {
            TermDamage::Full => self.rows as usize,
            TermDamage::Partial(iter) => iter.count(),
        };
        self.term.reset_damage();
        count
    }

    fn snapshot_grid(&self) -> Vec<Vec<CellSnapshot>> {
        let grid = self.term.grid();
        let mut out = Vec::with_capacity(self.rows as usize);
        for row in 0..self.rows as usize {
            let mut rvec = Vec::with_capacity(self.cols as usize);
            for col in 0..self.cols as usize {
                let cell = &grid[Point::new(Line(row as i32), Column(col))];
                let mut text = String::new();
                text.push(cell.c);
                if let Some(zw) = cell.zerowidth() {
                    for &ch in zw {
                        text.push(ch);
                    }
                }
                let f = cell.flags;
                rvec.push(CellSnapshot {
                    text,
                    fg: alac_color_to_ratatui(cell.fg),
                    bg: alac_color_to_ratatui(cell.bg),
                    bold: f.contains(AlacFlags::BOLD),
                    italic: f.contains(AlacFlags::ITALIC),
                    underline: f.intersects(
                        AlacFlags::UNDERLINE
                            | AlacFlags::DOUBLE_UNDERLINE
                            | AlacFlags::UNDERCURL
                            | AlacFlags::DOTTED_UNDERLINE
                            | AlacFlags::DASHED_UNDERLINE,
                    ),
                    inverse: f.contains(AlacFlags::INVERSE),
                });
            }
            out.push(rvec);
        }
        out
    }

    fn render_to_ratatui(&mut self, buf: &mut ratatui::buffer::Buffer, area: Rect) {
        let grid = self.term.grid();
        let max_rows = (area.height as usize).min(self.rows as usize);
        let max_cols = (area.width as usize).min(self.cols as usize);
        let mut scratch = String::with_capacity(8);
        for y in 0..max_rows {
            for x in 0..max_cols {
                let cell = &grid[Point::new(Line(y as i32), Column(x))];
                let f = cell.flags;
                if f.contains(AlacFlags::WIDE_CHAR_SPACER) {
                    continue;
                }
                scratch.clear();
                scratch.push(cell.c);
                if let Some(zw) = cell.zerowidth() {
                    for &ch in zw {
                        scratch.push(ch);
                    }
                }
                let mut style = RStyle::default()
                    .fg(alac_color_to_ratatui(cell.fg))
                    .bg(alac_color_to_ratatui(cell.bg));
                if f.contains(AlacFlags::BOLD) {
                    style = style.add_modifier(Modifier::BOLD);
                }
                if f.contains(AlacFlags::ITALIC) {
                    style = style.add_modifier(Modifier::ITALIC);
                }
                if f.intersects(AlacFlags::UNDERLINE | AlacFlags::DOUBLE_UNDERLINE | AlacFlags::UNDERCURL) {
                    style = style.add_modifier(Modifier::UNDERLINED);
                }
                if f.contains(AlacFlags::INVERSE) {
                    style = style.add_modifier(Modifier::REVERSED);
                }
                if let Some(rcell) = buf.cell_mut((area.x + x as u16, area.y + y as u16)) {
                    rcell.set_symbol(&scratch).set_style(style);
                }
            }
        }
        self.term.reset_damage();
    }
}

fn alac_color_to_ratatui(c: AlacColor) -> RColor {
    match c {
        AlacColor::Spec(rgb) => RColor::Rgb(rgb.r, rgb.g, rgb.b),
        AlacColor::Indexed(idx) => RColor::Indexed(idx),
        AlacColor::Named(named) => match named {
            NamedColor::Black => RColor::Indexed(0),
            NamedColor::Red => RColor::Indexed(1),
            NamedColor::Green => RColor::Indexed(2),
            NamedColor::Yellow => RColor::Indexed(3),
            NamedColor::Blue => RColor::Indexed(4),
            NamedColor::Magenta => RColor::Indexed(5),
            NamedColor::Cyan => RColor::Indexed(6),
            NamedColor::White => RColor::Indexed(7),
            NamedColor::BrightBlack => RColor::Indexed(8),
            NamedColor::BrightRed => RColor::Indexed(9),
            NamedColor::BrightGreen => RColor::Indexed(10),
            NamedColor::BrightYellow => RColor::Indexed(11),
            NamedColor::BrightBlue => RColor::Indexed(12),
            NamedColor::BrightMagenta => RColor::Indexed(13),
            NamedColor::BrightCyan => RColor::Indexed(14),
            NamedColor::BrightWhite => RColor::Indexed(15),
            _ => RColor::Reset,
        },
    }
}

// ============================================================================
// Engine 2 (Pure Rust): vt100 0.18.1 (MIT)
// ============================================================================
struct Vt100Engine {
    parser: vt100::Parser,
    cols: u16,
    rows: u16,
}

impl Vt100Engine {
    fn new(cols: u16, rows: u16) -> Self {
        Self {
            parser: vt100::Parser::new(
                NonZeroU16::new(rows).unwrap(),
                NonZeroU16::new(cols).unwrap(),
                1000,
            ),
            cols,
            rows,
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        self.parser.process(bytes);
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        self.parser.screen_mut().set_size(
            NonZeroU16::new(rows).unwrap(),
            NonZeroU16::new(cols).unwrap(),
        );
        self.cols = cols;
        self.rows = rows;
    }

    fn cursor_xy(&self) -> (u16, u16) {
        let (r, c) = self.parser.screen().cursor_position();
        (c, r)
    }

    fn snapshot_grid(&self) -> Vec<Vec<CellSnapshot>> {
        let screen = self.parser.screen();
        let mut out = Vec::with_capacity(self.rows as usize);
        for row in 0..self.rows {
            let mut rvec = Vec::with_capacity(self.cols as usize);
            for col in 0..self.cols {
                if let Some(cell) = screen.cell(row, col) {
                    let text = if cell.has_contents() {
                        cell.contents().to_string()
                    } else {
                        " ".to_string()
                    };
                    rvec.push(CellSnapshot {
                        text,
                        fg: vt100_color_to_ratatui(cell.fgcolor()),
                        bg: vt100_color_to_ratatui(cell.bgcolor()),
                        bold: cell.bold(),
                        italic: cell.italic(),
                        underline: cell.underline(),
                        inverse: cell.inverse(),
                    });
                } else {
                    rvec.push(CellSnapshot {
                        text: " ".to_string(),
                        fg: RColor::Reset,
                        bg: RColor::Reset,
                        bold: false,
                        italic: false,
                        underline: false,
                        inverse: false,
                    });
                }
            }
            out.push(rvec);
        }
        out
    }

    fn render_to_ratatui(&self, buf: &mut ratatui::buffer::Buffer, area: Rect) {
        let screen = self.parser.screen();
        let max_rows = area.height.min(self.rows);
        let max_cols = area.width.min(self.cols);
        for y in 0..max_rows {
            for x in 0..max_cols {
                if let Some(cell) = screen.cell(y, x) {
                    if cell.is_wide_continuation() {
                        continue;
                    }
                    let text = if cell.has_contents() { cell.contents() } else { " " };
                    let mut style = RStyle::default()
                        .fg(vt100_color_to_ratatui(cell.fgcolor()))
                        .bg(vt100_color_to_ratatui(cell.bgcolor()));
                    if cell.bold() {
                        style = style.add_modifier(Modifier::BOLD);
                    }
                    if cell.italic() {
                        style = style.add_modifier(Modifier::ITALIC);
                    }
                    if cell.underline() {
                        style = style.add_modifier(Modifier::UNDERLINED);
                    }
                    if cell.inverse() {
                        style = style.add_modifier(Modifier::REVERSED);
                    }
                    if let Some(rcell) = buf.cell_mut((area.x + x, area.y + y)) {
                        rcell.set_symbol(text).set_style(style);
                    }
                }
            }
        }
    }
}

fn vt100_color_to_ratatui(c: vt100::Color) -> RColor {
    match c {
        vt100::Color::Default => RColor::Reset,
        vt100::Color::Idx(i) => RColor::Indexed(i),
        vt100::Color::Rgb(r, g, b) => RColor::Rgb(r, g, b),
    }
}

#[cfg(feature = "ghostty")]
fn render_grid_to_buffer(grid: &[Vec<CellSnapshot>], buf: &mut ratatui::buffer::Buffer, area: Rect) {
    let max_rows = (area.height as usize).min(grid.len());
    for y in 0..max_rows {
        let row = &grid[y];
        let max_cols = (area.width as usize).min(row.len());
        for x in 0..max_cols {
            let c = &row[x];
            let mut style = RStyle::default().fg(c.fg).bg(c.bg);
            if c.bold { style = style.add_modifier(Modifier::BOLD); }
            if c.italic { style = style.add_modifier(Modifier::ITALIC); }
            if c.underline { style = style.add_modifier(Modifier::UNDERLINED); }
            if c.inverse { style = style.add_modifier(Modifier::REVERSED); }
            if let Some(rcell) = buf.cell_mut((area.x + x as u16, area.y + y as u16)) {
                rcell.set_symbol(&c.text).set_style(style);
            }
        }
    }
}

// ============================================================================
// Real PTY Tests (portable-pty 0.9.0)
// ============================================================================
fn capture_pty_fidelity_stream() -> Vec<u8> {
    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("openpty failed");

    let mut cmd = CommandBuilder::new("sh");
    cmd.arg("-c");
    cmd.arg(
        "printf '\\033[1;1H\\033[31mR\\033[0m\\033[38;5;208mO\\033[0m\\033[38;2;12;180;240m\\033[48;2;30;40;50mT\\033[0m\\033[1;3;4;7mS\\033[0m漢字e\\314\\201' ; \
         printf '\\033[?1049hALT_ONLY\\033[?1049l' ; \
         printf '\\033[5;10H'"
    );
    let mut child = pair.slave.spawn_command(cmd).expect("spawn sh failed");
    drop(pair.slave);

    let mut reader = pair.master.try_clone_reader().expect("clone reader failed");
    let mut buf = Vec::new();
    let _ = reader.read_to_end(&mut buf);
    let _ = child.wait();
    buf
}

fn measure_pty_input_and_resize() -> (u128, u128, u128, bool) {
    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("openpty failed");

    // Verify dynamic PTY kernel resize works (ioctl TIOCSWINSZ)
    let pty_resize_ok = pair
        .master
        .resize(PtySize {
            rows: 30,
            cols: 100,
            pixel_width: 0,
            pixel_height: 0,
        })
        .is_ok();

    let cmd = CommandBuilder::new("cat");
    let mut child = pair.slave.spawn_command(cmd).expect("spawn cat failed");
    drop(pair.slave);

    let mut reader = pair.master.try_clone_reader().expect("clone reader");
    let mut writer = pair.master.take_writer().expect("take writer");

    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let reader_handle = thread::spawn(move || {
        let mut tmp = [0u8; 256];
        while let Ok(n) = reader.read(&mut tmp) {
            if n == 0 {
                break;
            }
            let _ = tx.send(tmp[..n].to_vec());
        }
    });

    let mut latencies_us = Vec::new();
    let mut alac = AlacrittyEngine::new(100, 30);
    for i in 0..20 {
        let token = format!("PING_{i:02}\n");
        let t0 = Instant::now();
        writer.write_all(token.as_bytes()).expect("pty write");
        writer.flush().expect("pty flush");

        let mut acc = Vec::new();
        while !String::from_utf8_lossy(&acc).contains(&format!("PING_{i:02}")) {
            if let Ok(chunk) = rx.recv_timeout(Duration::from_secs(2)) {
                alac.feed(&chunk);
                acc.extend_from_slice(&chunk);
            } else {
                panic!("timeout waiting for PTY echo");
            }
        }
        latencies_us.push(t0.elapsed().as_micros());
    }

    let _ = child.kill();
    let _ = child.wait();
    drop(writer);
    let _ = reader_handle.join();

    latencies_us.sort_unstable();
    let p50 = latencies_us[latencies_us.len() / 2];
    let p95 = latencies_us[(latencies_us.len() * 95) / 100];
    let max = *latencies_us.last().unwrap();
    (p50, p95, max, pty_resize_ok)
}

fn eval_grid_checks(
    name: &'static str,
    grid: &[Vec<CellSnapshot>],
    cursor: (u16, u16),
    reflow_rows: &[Vec<CellSnapshot>],
    dirty_tracking: bool,
) -> FidelityReport {
    let r0 = &grid[0];
    let c0 = &r0[0];
    let c1 = &r0[1];
    let c2 = &r0[2];
    let c3 = &r0[3];
    let c4 = &r0[4];
    let c6 = &r0[6];
    let c8 = &r0[8];

    let full_text: String = grid
        .iter()
        .flat_map(|r| r.iter().map(|c| c.text.as_str()))
        .collect();

    // Check whether 60 'X' chars written at width 80 wrapped across two rows after resize to width 40
    let row_counts: Vec<usize> = reflow_rows
        .iter()
        .map(|r| r.iter().filter(|c| c.text == "X").count())
        .filter(|&n| n > 0)
        .collect();
    let total_xs: usize = row_counts.iter().sum();
    let reflowed = row_counts == vec![40, 20] && total_xs == 60;

    FidelityReport {
        engine: name,
        color_16: c0.text == "R" && c0.fg == RColor::Indexed(1),
        color_256: c1.text == "O" && c1.fg == RColor::Indexed(208),
        color_truecolor_fg: c2.text == "T" && c2.fg == RColor::Rgb(12, 180, 240),
        color_truecolor_bg: c2.text == "T" && c2.bg == RColor::Rgb(30, 40, 50),
        attr_bold: c3.text == "S" && c3.bold,
        attr_italic: c3.italic,
        attr_underline: c3.underline,
        attr_inverse: c3.inverse,
        wide_cjk: c4.text == "漢" && c6.text == "字",
        grapheme_comb: c8.text == "e\u{0301}" || c8.text == "é",
        cursor_pos_ok: cursor == (9, 4),
        alt_screen_restore_ok: !full_text.contains("ALT_ONLY") && c0.text == "R",
        resize_ok: reflow_rows.len() == 24 && reflow_rows[0].len() == 40,
        reflow_on_narrow: reflowed,
        dirty_row_tracking: dirty_tracking,
    }
}

fn generate_1mb_ansi_stream() -> Vec<u8> {
    let mut out = Vec::with_capacity(1_100_000);
    let mut line_no = 0usize;
    while out.len() < 1_048_576 {
        let s = format!(
            "\x1b[38;2;{};{};{}m[{:06}] \x1b[1mstep=implement\x1b[0m \x1b[38;5;{}mcompiling crate lattice-runtime::engine::outbox ok\x1b[0m\r\n",
            (line_no * 7) % 256,
            (line_no * 13) % 256,
            (line_no * 29) % 256,
            line_no,
            (line_no % 200) + 16
        );
        out.extend_from_slice(s.as_bytes());
        line_no += 1;
    }
    out
}

fn main() {
    println!("=== Lattice Spike A: Terminal Emulation + PTY + Ratatui Validation (OQ-01) ===\n");

    let pty_stream = capture_pty_fidelity_stream();
    println!("Captured {} bytes from real portable-pty (sh printf).", pty_stream.len());

    let mut reports = Vec::new();

    #[cfg(feature = "ghostty")]
    {
        let mut g = ghostty_impl::GhosttyEngine::new(80, 24);
        g.feed(&pty_stream);
        let g_grid = g.snapshot_grid();
        let g_cursor = g.cursor_xy();
        g.feed(b"\x1b[2;1HDIRTY_ROW_CHECK");
        let g_dirty_rows = g.update_and_count_dirty_rows();
        let mut g_reflow = ghostty_impl::GhosttyEngine::new(80, 24);
        g_reflow.feed(&vec![b'X'; 60]);
        g_reflow.resize(40, 24);
        let g_reflow_grid = g_reflow.snapshot_grid();
        reports.push(eval_grid_checks("libghostty-vt (ghostty-vt-rs-sys 0.3.1)", &g_grid, g_cursor, &g_reflow_grid, g_dirty_rows == 1));
    }

    // --- alacritty_terminal 0.26.0 ---
    let mut a = AlacrittyEngine::new(80, 24);
    a.feed(&pty_stream);
    let a_grid = a.snapshot_grid();
    let a_cursor = a.cursor_xy();
    let _ = a.count_dirty_rows();
    a.feed(b"\x1b[2;1HDIRTY_ROW_CHECK");
    let a_dirty_rows = a.count_dirty_rows();
    let mut a_reflow = AlacrittyEngine::new(80, 24);
    a_reflow.feed(&vec![b'X'; 60]);
    a_reflow.feed(b"\r\n");
    a_reflow.resize(40, 24);
    let a_reflow_grid = a_reflow.snapshot_grid();
    let a_hist_len = a_reflow.term.grid().history_size();
    let a_hist_xs: usize = if a_hist_len > 0 {
        (0..40)
            .filter(|&c| a_reflow.term.grid()[Point::new(Line(-1), Column(c))].c == 'X')
            .count()
    } else {
        0
    };
    let a_vis0_xs = a_reflow_grid[0].iter().filter(|c| c.text == "X").count();
    let a_reflow_ok = a_hist_xs == 40 && a_vis0_xs == 20;
    println!(
        "alacritty_terminal reflow check: history_size={}, Line(-1) X's={}, Line(0) X's={} => reflow_ok={}",
        a_hist_len, a_hist_xs, a_vis0_xs, a_reflow_ok
    );
    let mut a_rep = eval_grid_checks(
        "alacritty_terminal 0.26.0 (pure Rust, Apache-2.0)",
        &a_grid,
        a_cursor,
        &a_reflow_grid,
        a_dirty_rows > 0 && a_dirty_rows <= 2,
    );
    a_rep.reflow_on_narrow = a_reflow_ok;
    reports.push(a_rep);

    // --- vt100 0.18.1 ---
    let mut v = Vt100Engine::new(80, 24);
    v.feed(&pty_stream);
    let v_grid = v.snapshot_grid();
    let v_cursor = v.cursor_xy();
    let mut v_reflow = Vt100Engine::new(80, 24);
    v_reflow.feed(&vec![b'X'; 60]);
    v_reflow.feed(b"\r\n");
    v_reflow.resize(40, 24);
    let v_reflow_grid = v_reflow.snapshot_grid();
    println!(
        "vt100 reflow rows non-zero X counts: {:?}",
        v_reflow_grid.iter().map(|r| r.iter().filter(|c| c.text == "X").count()).filter(|&n| n > 0).collect::<Vec<_>>()
    );
    reports.push(eval_grid_checks(
        "vt100 0.18.1 (pure Rust, MIT)",
        &v_grid,
        v_cursor,
        &v_reflow_grid,
        false,
    ));

    println!("\n--- Fidelity & Resize Matrix ---");
    for r in &reports {
        println!("{:#?}", r);
    }
    println!("alacritty_terminal dirty row count after single-row write: {}", a_dirty_rows);

    let (p50, p95, max, pty_resize_ok) = measure_pty_input_and_resize();
    println!(
        "\n--- PTY Interactive Input & Kernel Resize (portable-pty 0.9.0 + cat, 20 turns) ---\nkernel_resize_ok={} | p50={} us | p95={} us | max={} us",
        pty_resize_ok, p50, p95, max
    );

    let stream_1mb = generate_1mb_ansi_stream();
    let mb = stream_1mb.len() as f64 / (1024.0 * 1024.0);
    println!("\n--- 1 MiB Heavy Truecolor ANSI Parse Throughput (120x40) ---");

    let mut a_bench = AlacrittyEngine::new(120, 40);
    let t0 = Instant::now();
    a_bench.feed(&stream_1mb);
    let a_ms = t0.elapsed().as_secs_f64() * 1000.0;
    println!("alacritty_terminal : {:7.2} ms ({:7.1} MiB/s)", a_ms, mb / (a_ms / 1000.0));

    let mut v_bench = Vt100Engine::new(120, 40);
    let t0 = Instant::now();
    v_bench.feed(&stream_1mb);
    let v_ms = t0.elapsed().as_secs_f64() * 1000.0;
    println!("vt100              : {:7.2} ms ({:7.1} MiB/s)", v_ms, mb / (v_ms / 1000.0));

    println!("\n--- Ratatui 0.30.2 Split-Pane (Bundle Graph + Seat PTY) Render Latency (500 frames @ 120x40) ---");
    let frames = 500usize;

    let bench_render = |label: &str, mut draw_pty: Box<dyn FnMut(&mut ratatui::buffer::Buffer, Rect)>| {
        let backend = TestBackend::new(120, 40);
        let mut tui = RatatuiTerminal::new(backend).unwrap();
        let mut times_us = Vec::with_capacity(frames);
        for f in 0..frames {
            let t0 = Instant::now();
            tui.draw(|frame| {
                let chunks = Layout::default()
                    .direction(Direction::Horizontal)
                    .constraints([Constraint::Percentage(35), Constraint::Percentage(65)])
                    .split(frame.area());

                let graph_text = vec![
                    RLine::from(Span::styled("Bundle: lattice.coding-pcr v1.0.0", RStyle::default().add_modifier(Modifier::BOLD))),
                    RLine::from("  [PASSED]  plan (seat: planner)"),
                    RLine::from("     | on_pass"),
                    RLine::from(Span::styled("  [RUNNING] implement (seat: coder)", RStyle::default().fg(RColor::Yellow))),
                    RLine::from("     | on_pass        ^ on_reject (1/3)"),
                    RLine::from("  [PENDING] review (seat: reviewer)"),
                    RLine::from(format!("  frame={f}")),
                ];
                let graph = Paragraph::new(graph_text)
                    .block(Block::default().title(" Bundle Graph (AT-10) ").borders(Borders::ALL));
                frame.render_widget(graph, chunks[0]);

                let seat_block = Block::default().title(" Seat: coder (codex) ").borders(Borders::ALL);
                let inner = seat_block.inner(chunks[1]);
                frame.render_widget(seat_block, chunks[1]);
                draw_pty(frame.buffer_mut(), inner);
            })
            .unwrap();
            times_us.push(t0.elapsed().as_micros());
        }
        times_us.sort_unstable();
        let mean = times_us.iter().sum::<u128>() / frames as u128;
        let p95 = times_us[(frames * 95) / 100];
        println!("{label:<20}: mean={mean:5} us | p95={p95:5} us (budget @60fps = 16666 us)");
    };

    bench_render("alacritty_terminal", Box::new(|buf, area| a_bench.render_to_ratatui(buf, area)));
    bench_render("vt100", Box::new(|buf, area| v_bench.render_to_ratatui(buf, area)));

    println!("\n=== Spike A complete ===");
}
