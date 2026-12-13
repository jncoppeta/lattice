//! Internal terminal emulation boundary (ADR-0019).
//!
//! Keeps `alacritty_terminal` (v1 default) and optional future `libghostty-vt`
//! backends decoupled from Execution Engine and socket wire types.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TerminalColor {
    Default,
    Indexed(u8),
    Rgb(u8, u8, u8),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalCell {
    pub text: String,
    pub fg: TerminalColor,
    pub bg: TerminalColor,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub inverse: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirtyRow {
    pub row: u16,
    pub cells: Vec<TerminalCell>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenSnapshot {
    pub cols: u16,
    pub rows: u16,
    pub cursor_x: u16,
    pub cursor_y: u16,
    pub grid: Vec<Vec<TerminalCell>>,
}

/// Observational terminal emulation interface (`CON-02`, `ADR-0019`).
pub trait TerminalEmulator: Send {
    fn feed(&mut self, bytes: &[u8]);
    fn resize(&mut self, cols: u16, rows: u16);
    fn cursor(&self) -> (u16, u16);
    fn snapshot(&mut self) -> ScreenSnapshot;
    fn take_dirty_rows(&mut self) -> Vec<DirtyRow>;
}
