use lattice_core::terminal::TerminalColor;
use ratatui::style::Color;

/// Full Herdr-parity semantic theme palette.
/// Default theme is `catppuccin` (Catppuccin Mocha), matching Herdr's exact RGB tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemePalette {
    pub id: &'static str,
    pub label: &'static str,
    pub is_light: bool,

    // Surfaces & backgrounds
    pub panel_bg: Color,       // Main terminal background (Reset inherits host terminal)
    pub sidebar_bg: Color,     // Sidebar background (Reset inherits host terminal)
    pub surface: Color,        // Tab bar, mode bar, modal surface (#181825 in Catppuccin Mocha)
    pub active_row_bg: Color,  // Active sidebar row highlight (#1e1e2e)
    pub selection_bg: Color,   // Inactive tab pill, input bg, secondary button, nav highlight (#313244)
    pub divider: Color,        // Sidebar vertical │ and horizontal ─ dividers (#1e1e2e)
    pub border_dim: Color,     // Unfocused pane border / modal rule (#45475a / #6c7086)
    pub pane_border: Color,    // Unfocused split-pane border (#6c7086)

    // Typography
    pub text: Color,           // Primary text (#cdd6f4)
    pub subtext: Color,        // Inactive workspace/agent name (#a6adc8)
    pub subtext_dim: Color,    // + button, inactive settings tabs, scrollbar thumb (#7f849c)
    pub muted: Color,          // Section headers, hints, inactive tab fg, · dot (#6c7086)

    // Semantic accents
    pub accent: Color,         // Active tab pill bg, focused pane border, modal border (#89b4fa)
    pub accent_fg: Color,      // Text on accent pill (#181825)
    pub accent_secondary: Color, // Secondary accent / mauve (#cba6f7)
    pub success: Color,        // Done / idle green (#a6e3a1)
    pub warning: Color,        // Working yellow (#f9e2af)
    pub danger: Color,         // Blocked / destructive confirm red (#f38ba8)
    pub cycle: Color,          // Purple / RESIZE badge / active git branch / keybind shortcut (#cba6f7)

    // Compatibility aliases used by graph_widget.rs
    pub brand_bg: Color,
    pub brand_fg: Color,
    pub tab_active_bg: Color,
    pub tab_active_fg: Color,
    pub select_bg: Color,
    pub select_fg: Color,
}

macro_rules! herdr_theme {
    (
        id: $id:expr,
        label: $label:expr,
        light: $light:expr,
        panel_bg: $panel_bg:expr,
        surface: $surface:expr,
        active_row_bg: $active_row_bg:expr,
        selection_bg: $selection_bg:expr,
        divider: $divider:expr,
        border_dim: $border_dim:expr,
        pane_border: $pane_border:expr,
        text: $text:expr,
        subtext: $subtext:expr,
        subtext_dim: $subtext_dim:expr,
        muted: $muted:expr,
        accent: $accent:expr,
        accent_fg: $accent_fg:expr,
        purple: $purple:expr,
        green: $green:expr,
        yellow: $yellow:expr,
        red: $red:expr
    ) => {
        ThemePalette {
            id: $id,
            label: $label,
            is_light: $light,
            panel_bg: $panel_bg,
            sidebar_bg: $panel_bg,
            surface: $surface,
            active_row_bg: $active_row_bg,
            selection_bg: $selection_bg,
            divider: $divider,
            border_dim: $border_dim,
            pane_border: $pane_border,
            text: $text,
            subtext: $subtext,
            subtext_dim: $subtext_dim,
            muted: $muted,
            accent: $accent,
            accent_fg: $accent_fg,
            accent_secondary: $purple,
            success: $green,
            warning: $yellow,
            danger: $red,
            cycle: $purple,
            brand_bg: $accent,
            brand_fg: $accent_fg,
            tab_active_bg: $accent,
            tab_active_fg: $accent_fg,
            select_bg: $selection_bg,
            select_fg: $text,
        }
    };
}

pub const THEMES: &[ThemePalette] = &[
    // 0. Monochrome (Reimagined Lattice obsidian monochrome — layered #09090a / #111114 / #1b1b1f surfaces)
    herdr_theme! {
        id: "monochrome",
        label: "monochrome",
        light: false,
        panel_bg: Color::Rgb(0x09, 0x09, 0x0a),
        surface: Color::Rgb(0x11, 0x11, 0x14),
        active_row_bg: Color::Rgb(0x1b, 0x1b, 0x1f),
        selection_bg: Color::Rgb(0x22, 0x22, 0x27),
        divider: Color::Rgb(0x22, 0x22, 0x27),
        border_dim: Color::Rgb(0x35, 0x35, 0x3d),
        pane_border: Color::Rgb(0x4d, 0x4d, 0x59),
        text: Color::Rgb(0xf0, 0xf0, 0xf2),
        subtext: Color::Rgb(0x9a, 0x9a, 0xa3),
        subtext_dim: Color::Rgb(0x8d, 0x8d, 0x96),
        muted: Color::Rgb(0x8b, 0x8b, 0x97),
        accent: Color::Rgb(0xf4, 0xf4, 0xf6),
        accent_fg: Color::Rgb(0x09, 0x09, 0x0a),
        purple: Color::Rgb(0xd0, 0xd0, 0xd8),
        green: Color::Rgb(0xd4, 0xd4, 0xdc),
        yellow: Color::Rgb(0xff, 0xff, 0xff),
        red: Color::Rgb(0xff, 0xff, 0xff)
    },
    // 1. Codex (Lattice Web UI built-in dark palette)
    herdr_theme! {
        id: "codex",
        label: "codex",
        light: false,
        panel_bg: Color::Rgb(0x09, 0x09, 0x0b),
        surface: Color::Rgb(0x11, 0x11, 0x14),
        active_row_bg: Color::Rgb(0x18, 0x18, 0x1c),
        selection_bg: Color::Rgb(0x22, 0x22, 0x28),
        divider: Color::Rgb(0x22, 0x22, 0x28),
        border_dim: Color::Rgb(0x35, 0x35, 0x3e),
        pane_border: Color::Rgb(0x4d, 0x4d, 0x5a),
        text: Color::Rgb(0xf4, 0xf4, 0xf5),
        subtext: Color::Rgb(0xa1, 0xa1, 0xaa),
        subtext_dim: Color::Rgb(0x8d, 0x8d, 0x95),
        muted: Color::Rgb(0x8b, 0x8b, 0x96),
        accent: Color::Rgb(0xe4, 0xe4, 0xe7),
        accent_fg: Color::Rgb(0x09, 0x09, 0x0b),
        purple: Color::Rgb(0xd4, 0xd4, 0xd8),
        green: Color::Rgb(0x86, 0xef, 0xac),
        yellow: Color::Rgb(0xfd, 0xe0, 0x47),
        red: Color::Rgb(0xfc, 0xa5, 0xa5)
    },
    // 2. Charcoal (Lattice Web UI built-in warm dark grey)
    herdr_theme! {
        id: "charcoal",
        label: "charcoal",
        light: false,
        panel_bg: Color::Rgb(0x12, 0x12, 0x12),
        surface: Color::Rgb(0x18, 0x18, 0x18),
        active_row_bg: Color::Rgb(0x21, 0x21, 0x21),
        selection_bg: Color::Rgb(0x2a, 0x2a, 0x2a),
        divider: Color::Rgb(0x27, 0x27, 0x27),
        border_dim: Color::Rgb(0x3a, 0x3a, 0x3a),
        pane_border: Color::Rgb(0x52, 0x52, 0x52),
        text: Color::Rgb(0xec, 0xec, 0xec),
        subtext: Color::Rgb(0xa3, 0xa3, 0xa3),
        subtext_dim: Color::Rgb(0x96, 0x96, 0x96),
        muted: Color::Rgb(0x93, 0x93, 0x93),
        accent: Color::Rgb(0xd4, 0xd4, 0xd4),
        accent_fg: Color::Rgb(0x12, 0x12, 0x12),
        purple: Color::Rgb(0xd4, 0xd4, 0xd4),
        green: Color::Rgb(0x9f, 0xd6, 0xa4),
        yellow: Color::Rgb(0xf0, 0xd5, 0x8c),
        red: Color::Rgb(0xe8, 0x8b, 0x8b)
    },
    // 3. Pure Black (Lattice Web UI `black` — pitch obsidian)
    herdr_theme! {
        id: "pure-black",
        label: "pure-black",
        light: false,
        panel_bg: Color::Rgb(0x00, 0x00, 0x00),
        surface: Color::Rgb(0x08, 0x08, 0x08),
        active_row_bg: Color::Rgb(0x11, 0x11, 0x11),
        selection_bg: Color::Rgb(0x1a, 0x1a, 0x1a),
        divider: Color::Rgb(0x1e, 0x1e, 0x1e),
        border_dim: Color::Rgb(0x32, 0x32, 0x32),
        pane_border: Color::Rgb(0x4a, 0x4a, 0x4a),
        text: Color::Rgb(0xfa, 0xfa, 0xfa),
        subtext: Color::Rgb(0xa1, 0xa1, 0xaa),
        subtext_dim: Color::Rgb(0x86, 0x86, 0x8e),
        muted: Color::Rgb(0x84, 0x84, 0x84),
        accent: Color::Rgb(0xff, 0xff, 0xff),
        accent_fg: Color::Rgb(0x00, 0x00, 0x00),
        purple: Color::Rgb(0xd4, 0xd4, 0xd4),
        green: Color::Rgb(0xd4, 0xd4, 0xd4),
        yellow: Color::Rgb(0xff, 0xff, 0xff),
        red: Color::Rgb(0xff, 0xff, 0xff)
    },
    // 4. Amber (Lattice Web UI warm amber dark palette)
    herdr_theme! {
        id: "amber",
        label: "amber",
        light: false,
        panel_bg: Color::Rgb(0x12, 0x10, 0x0d),
        surface: Color::Rgb(0x19, 0x16, 0x12),
        active_row_bg: Color::Rgb(0x23, 0x1e, 0x18),
        selection_bg: Color::Rgb(0x2d, 0x26, 0x1e),
        divider: Color::Rgb(0x2b, 0x25, 0x1d),
        border_dim: Color::Rgb(0x42, 0x37, 0x2a),
        pane_border: Color::Rgb(0x5e, 0x4e, 0x3c),
        text: Color::Rgb(0xf3, 0xea, 0xdc),
        subtext: Color::Rgb(0xb8, 0xaa, 0x96),
        subtext_dim: Color::Rgb(0x9c, 0x91, 0x7f),
        muted: Color::Rgb(0x9b, 0x8e, 0x7b),
        accent: Color::Rgb(0xe5, 0xa9, 0x5c),
        accent_fg: Color::Rgb(0x12, 0x10, 0x0d),
        purple: Color::Rgb(0xd8, 0xa0, 0x78),
        green: Color::Rgb(0xa8, 0xc9, 0x86),
        yellow: Color::Rgb(0xe5, 0xa9, 0x5c),
        red: Color::Rgb(0xe0, 0x7a, 0x6e)
    },
    // 2. Monochrome Light (high-contrast paper monochrome)
    herdr_theme! {
        id: "monochrome-light",
        label: "monochrome-light",
        light: true,
        panel_bg: Color::Rgb(0xf6, 0xf6, 0xf6),
        surface: Color::Rgb(0xeb, 0xeb, 0xeb),
        active_row_bg: Color::Rgb(0xe0, 0xe0, 0xe0),
        selection_bg: Color::Rgb(0xd4, 0xd4, 0xd4),
        divider: Color::Rgb(0xd8, 0xd8, 0xd8),
        border_dim: Color::Rgb(0xbe, 0xbe, 0xbe),
        pane_border: Color::Rgb(0x9d, 0x9d, 0x9d),
        text: Color::Rgb(0x14, 0x14, 0x14),
        subtext: Color::Rgb(0x45, 0x45, 0x45),
        subtext_dim: Color::Rgb(0x57, 0x57, 0x57),
        muted: Color::Rgb(0x5a, 0x5a, 0x5a),
        accent: Color::Rgb(0x14, 0x14, 0x14),
        accent_fg: Color::Rgb(0xf6, 0xf6, 0xf6),
        purple: Color::Rgb(0x38, 0x38, 0x38),
        green: Color::Rgb(0x33, 0x33, 0x33),
        yellow: Color::Rgb(0x14, 0x14, 0x14),
        red: Color::Rgb(0x14, 0x14, 0x14)
    },
    // 3. Catppuccin Mocha (Lattice Web UI & Herdr palette)
    herdr_theme! {
        id: "catppuccin",
        label: "catppuccin",
        light: false,
        panel_bg: Color::Rgb(0x1e, 0x1e, 0x2e),
        surface: Color::Rgb(0x18, 0x18, 0x25),
        active_row_bg: Color::Rgb(0x1e, 0x1e, 0x2e),
        selection_bg: Color::Rgb(0x31, 0x32, 0x44),
        divider: Color::Rgb(0x2f, 0x2f, 0x47),
        border_dim: Color::Rgb(0x45, 0x47, 0x5a),
        pane_border: Color::Rgb(0x6c, 0x70, 0x86),
        text: Color::Rgb(0xcd, 0xd6, 0xf4),
        subtext: Color::Rgb(0xa6, 0xad, 0xc8),
        subtext_dim: Color::Rgb(0x9c, 0xa0, 0xb2),
        muted: Color::Rgb(0x99, 0x9d, 0xad),
        accent: Color::Rgb(0x89, 0xb4, 0xfa),
        accent_fg: Color::Rgb(0x18, 0x18, 0x25),
        purple: Color::Rgb(0xcb, 0xa6, 0xf7),
        green: Color::Rgb(0xa6, 0xe3, 0xa1),
        yellow: Color::Rgb(0xf9, 0xe2, 0xaf),
        red: Color::Rgb(0xf3, 0x8b, 0xa8)
    },
    // 2. Catppuccin Latte
    herdr_theme! {
        id: "catppuccin-latte",
        label: "catppuccin-latte",
        light: true,
        panel_bg: Color::Rgb(0xef, 0xf1, 0xf5),
        surface: Color::Rgb(0xe6, 0xe9, 0xef),
        active_row_bg: Color::Rgb(0xdc, 0xe0, 0xe8),
        selection_bg: Color::Rgb(0xcc, 0xd0, 0xda),
        divider: Color::Rgb(0xd4, 0xd9, 0xe3),
        border_dim: Color::Rgb(0xb8, 0xbc, 0xc9),
        pane_border: Color::Rgb(0x8c, 0x8f, 0xa1),
        text: Color::Rgb(0x3d, 0x3e, 0x53),
        subtext: Color::Rgb(0x4d, 0x4f, 0x63),
        subtext_dim: Color::Rgb(0x52, 0x54, 0x64),
        muted: Color::Rgb(0x54, 0x56, 0x67),
        accent: Color::Rgb(0x09, 0x4b, 0xcf),
        accent_fg: Color::Rgb(0xef, 0xf1, 0xf5),
        purple: Color::Rgb(0x6f, 0x13, 0xe7),
        green: Color::Rgb(0x28, 0x63, 0x1b),
        yellow: Color::Rgb(0x7a, 0x4e, 0x10),
        red: Color::Rgb(0xaf, 0x0d, 0x30)
    },
    // 3. Terminal (ANSI native)
    herdr_theme! {
        id: "terminal",
        label: "terminal",
        light: false,
        panel_bg: Color::Reset,
        surface: Color::Indexed(233),
        active_row_bg: Color::Indexed(235),
        selection_bg: Color::Indexed(237),
        divider: Color::Indexed(239),
        border_dim: Color::Indexed(241),
        pane_border: Color::Indexed(244),
        text: Color::White,
        subtext: Color::Indexed(252),
        subtext_dim: Color::Indexed(250),
        muted: Color::Indexed(249),
        accent: Color::LightCyan,
        accent_fg: Color::Black,
        purple: Color::Indexed(213),
        green: Color::LightGreen,
        yellow: Color::LightYellow,
        red: Color::Indexed(210)
    },
    // 4. Tokyo Night
    herdr_theme! {
        id: "tokyo-night",
        label: "tokyo-night",
        light: false,
        panel_bg: Color::Rgb(0x1a, 0x1b, 0x26),
        surface: Color::Rgb(0x16, 0x16, 0x1e),
        active_row_bg: Color::Rgb(0x1f, 0x23, 0x35),
        selection_bg: Color::Rgb(0x29, 0x2e, 0x42),
        divider: Color::Rgb(0x27, 0x2d, 0x43),
        border_dim: Color::Rgb(0x3b, 0x42, 0x61),
        pane_border: Color::Rgb(0x56, 0x5f, 0x89),
        text: Color::Rgb(0xc0, 0xca, 0xf5),
        subtext: Color::Rgb(0xa9, 0xb1, 0xd6),
        subtext_dim: Color::Rgb(0x94, 0x99, 0xb8),
        muted: Color::Rgb(0x8f, 0x97, 0xb9),
        accent: Color::Rgb(0x7a, 0xa2, 0xf7),
        accent_fg: Color::Rgb(0x16, 0x16, 0x1e),
        purple: Color::Rgb(0xbb, 0x9a, 0xf7),
        green: Color::Rgb(0x9e, 0xce, 0x6a),
        yellow: Color::Rgb(0xe0, 0xaf, 0x68),
        red: Color::Rgb(0xf7, 0x76, 0x8e)
    },
    // 5. Tokyo Night Day
    herdr_theme! {
        id: "tokyo-night-day",
        label: "tokyo-night-day",
        light: true,
        panel_bg: Color::Rgb(0xe8, 0xe9, 0xee),
        surface: Color::Rgb(0xde, 0xdf, 0xe6),
        active_row_bg: Color::Rgb(0xd1, 0xd4, 0xe0),
        selection_bg: Color::Rgb(0xc6, 0xcc, 0xe0),
        divider: Color::Rgb(0xc4, 0xc8, 0xda),
        border_dim: Color::Rgb(0xa8, 0xae, 0xc9),
        pane_border: Color::Rgb(0x84, 0x8c, 0xb5),
        text: Color::Rgb(0x20, 0x38, 0x6f),
        subtext: Color::Rgb(0x3e, 0x4b, 0x7c),
        subtext_dim: Color::Rgb(0x4c, 0x51, 0x71),
        muted: Color::Rgb(0x4a, 0x53, 0x7c),
        accent: Color::Rgb(0x12, 0x52, 0xaa),
        accent_fg: Color::Rgb(0xe1, 0xe2, 0xe7),
        purple: Color::Rgb(0x6c, 0x12, 0xe1),
        green: Color::Rgb(0x3d, 0x5e, 0x1b),
        yellow: Color::Rgb(0x6f, 0x4f, 0x20),
        red: Color::Rgb(0xaa, 0x08, 0x37)
    },
    // 6. Dracula
    herdr_theme! {
        id: "dracula",
        label: "dracula",
        light: false,
        panel_bg: Color::Rgb(0x28, 0x2a, 0x36),
        surface: Color::Rgb(0x21, 0x22, 0x2c),
        active_row_bg: Color::Rgb(0x28, 0x2a, 0x36),
        selection_bg: Color::Rgb(0x3a, 0x3d, 0x4e),
        divider: Color::Rgb(0x37, 0x39, 0x4a),
        border_dim: Color::Rgb(0x44, 0x47, 0x5a),
        pane_border: Color::Rgb(0x62, 0x72, 0xa4),
        text: Color::Rgb(0xf8, 0xf8, 0xf2),
        subtext: Color::Rgb(0xcf, 0xcf, 0xc2),
        subtext_dim: Color::Rgb(0xa6, 0xad, 0xc8),
        muted: Color::Rgb(0xa1, 0xab, 0xc8),
        accent: Color::Rgb(0xc0, 0x99, 0xf9),
        accent_fg: Color::Rgb(0x21, 0x22, 0x2c),
        purple: Color::Rgb(0xfa, 0x83, 0xc7),
        green: Color::Rgb(0x50, 0xfa, 0x7b),
        yellow: Color::Rgb(0xf1, 0xfa, 0x8c),
        red: Color::Rgb(0xfa, 0x8b, 0x8b)
    },
    // 7. Nord
    herdr_theme! {
        id: "nord",
        label: "nord",
        light: false,
        panel_bg: Color::Rgb(0x2e, 0x34, 0x40),
        surface: Color::Rgb(0x24, 0x29, 0x33),
        active_row_bg: Color::Rgb(0x2e, 0x34, 0x40),
        selection_bg: Color::Rgb(0x3b, 0x42, 0x52),
        divider: Color::Rgb(0x3b, 0x43, 0x52),
        border_dim: Color::Rgb(0x43, 0x4c, 0x5e),
        pane_border: Color::Rgb(0x54, 0x5f, 0x74),
        text: Color::Rgb(0xec, 0xef, 0xf4),
        subtext: Color::Rgb(0xd8, 0xde, 0xe9),
        subtext_dim: Color::Rgb(0xab, 0xb4, 0xc3),
        muted: Color::Rgb(0xa8, 0xb1, 0xc1),
        accent: Color::Rgb(0x88, 0xc0, 0xd0),
        accent_fg: Color::Rgb(0x24, 0x29, 0x33),
        purple: Color::Rgb(0xe1, 0x99, 0xd4),
        green: Color::Rgb(0xa3, 0xbe, 0x8c),
        yellow: Color::Rgb(0xeb, 0xcb, 0x8b),
        red: Color::Rgb(0xe3, 0x9f, 0xa5)
    },
    // 8. Gruvbox Dark
    herdr_theme! {
        id: "gruvbox",
        label: "gruvbox",
        light: false,
        panel_bg: Color::Rgb(0x1d, 0x20, 0x21),
        surface: Color::Rgb(0x1d, 0x20, 0x21),
        active_row_bg: Color::Rgb(0x28, 0x28, 0x28),
        selection_bg: Color::Rgb(0x3c, 0x38, 0x36),
        divider: Color::Rgb(0x31, 0x31, 0x31),
        border_dim: Color::Rgb(0x50, 0x49, 0x45),
        pane_border: Color::Rgb(0x66, 0x5c, 0x54),
        text: Color::Rgb(0xeb, 0xdb, 0xb2),
        subtext: Color::Rgb(0xd5, 0xc4, 0xa1),
        subtext_dim: Color::Rgb(0xb2, 0xa5, 0x93),
        muted: Color::Rgb(0xae, 0xa3, 0x97),
        accent: Color::Rgb(0x59, 0xcf, 0xa2),
        accent_fg: Color::Rgb(0x1d, 0x20, 0x21),
        purple: Color::Rgb(0xde, 0x8d, 0xa3),
        green: Color::Rgb(0xb8, 0xbb, 0x26),
        yellow: Color::Rgb(0xfa, 0xbd, 0x2f),
        red: Color::Rgb(0xf9, 0x82, 0x73)
    },
    // 9. Gruvbox Light
    herdr_theme! {
        id: "gruvbox-light",
        label: "gruvbox-light",
        light: true,
        panel_bg: Color::Rgb(0xfb, 0xf1, 0xc7),
        surface: Color::Rgb(0xf2, 0xe5, 0xbc),
        active_row_bg: Color::Rgb(0xeb, 0xdb, 0xb2),
        selection_bg: Color::Rgb(0xdf, 0xd0, 0xae),
        divider: Color::Rgb(0xe9, 0xd7, 0xab),
        border_dim: Color::Rgb(0xbd, 0xae, 0x93),
        pane_border: Color::Rgb(0x92, 0x83, 0x74),
        text: Color::Rgb(0x3c, 0x38, 0x36),
        subtext: Color::Rgb(0x50, 0x49, 0x45),
        subtext_dim: Color::Rgb(0x5e, 0x54, 0x4c),
        muted: Color::Rgb(0x61, 0x56, 0x4c),
        accent: Color::Rgb(0x07, 0x60, 0x72),
        accent_fg: Color::Rgb(0xfb, 0xf1, 0xc7),
        purple: Color::Rgb(0x99, 0x2c, 0x70),
        green: Color::Rgb(0x5e, 0x5a, 0x0b),
        yellow: Color::Rgb(0x7a, 0x4f, 0x0d),
        red: Color::Rgb(0x9d, 0x00, 0x06)
    },
    // 10. One Dark
    herdr_theme! {
        id: "one-dark",
        label: "one-dark",
        light: false,
        panel_bg: Color::Rgb(0x21, 0x25, 0x2b),
        surface: Color::Rgb(0x21, 0x25, 0x2b),
        active_row_bg: Color::Rgb(0x28, 0x2c, 0x34),
        selection_bg: Color::Rgb(0x3e, 0x44, 0x51),
        divider: Color::Rgb(0x30, 0x35, 0x3f),
        border_dim: Color::Rgb(0x3e, 0x44, 0x51),
        pane_border: Color::Rgb(0x5c, 0x63, 0x70),
        text: Color::Rgb(0xc7, 0xcb, 0xd4),
        subtext: Color::Rgb(0xba, 0xbe, 0xc4),
        subtext_dim: Color::Rgb(0xb3, 0xb6, 0xbb),
        muted: Color::Rgb(0xae, 0xb4, 0xbd),
        accent: Color::Rgb(0x76, 0xba, 0xf1),
        accent_fg: Color::Rgb(0x21, 0x25, 0x2b),
        purple: Color::Rgb(0xd7, 0x9f, 0xe7),
        green: Color::Rgb(0x98, 0xc3, 0x79),
        yellow: Color::Rgb(0xe5, 0xc0, 0x7b),
        red: Color::Rgb(0xeb, 0x9f, 0xa4)
    },
    // 11. One Light
    herdr_theme! {
        id: "one-light",
        label: "one-light",
        light: true,
        panel_bg: Color::Rgb(0xfa, 0xfa, 0xfa),
        surface: Color::Rgb(0xf0, 0xf0, 0xf1),
        active_row_bg: Color::Rgb(0xe5, 0xe5, 0xe6),
        selection_bg: Color::Rgb(0xd8, 0xd8, 0xda),
        divider: Color::Rgb(0xe1, 0xe1, 0xe3),
        border_dim: Color::Rgb(0xc1, 0xc3, 0xc6),
        pane_border: Color::Rgb(0xa0, 0xa1, 0xa7),
        text: Color::Rgb(0x38, 0x3a, 0x42),
        subtext: Color::Rgb(0x4f, 0x52, 0x5d),
        subtext_dim: Color::Rgb(0x58, 0x5a, 0x64),
        muted: Color::Rgb(0x5b, 0x5c, 0x63),
        accent: Color::Rgb(0x0f, 0x4f, 0xdc),
        accent_fg: Color::Rgb(0xfa, 0xfa, 0xfa),
        purple: Color::Rgb(0x9d, 0x24, 0x9c),
        green: Color::Rgb(0x20, 0x6a, 0x1f),
        yellow: Color::Rgb(0x7b, 0x55, 0x05),
        red: Color::Rgb(0xb0, 0x27, 0x1a)
    },
    // 12. Solarized Dark
    herdr_theme! {
        id: "solarized",
        label: "solarized",
        light: false,
        panel_bg: Color::Rgb(0x00, 0x2b, 0x36),
        surface: Color::Rgb(0x00, 0x2b, 0x36),
        active_row_bg: Color::Rgb(0x07, 0x36, 0x42),
        selection_bg: Color::Rgb(0x12, 0x43, 0x50),
        divider: Color::Rgb(0x08, 0x3c, 0x49),
        border_dim: Color::Rgb(0x0a, 0x4b, 0x5b),
        pane_border: Color::Rgb(0x58, 0x6e, 0x75),
        text: Color::Rgb(0xbc, 0xc5, 0xc5),
        subtext: Color::Rgb(0xab, 0xb6, 0xb8),
        subtext_dim: Color::Rgb(0x9f, 0xb0, 0xb5),
        muted: Color::Rgb(0x9b, 0xae, 0xb4),
        accent: Color::Rgb(0x6a, 0xb2, 0xe4),
        accent_fg: Color::Rgb(0x00, 0x2b, 0x36),
        purple: Color::Rgb(0xa2, 0xa6, 0xe4),
        green: Color::Rgb(0x9e, 0xb5, 0x08),
        yellow: Color::Rgb(0xd4, 0xa3, 0x09),
        red: Color::Rgb(0xec, 0x92, 0x90)
    },
    // 13. Solarized Light
    herdr_theme! {
        id: "solarized-light",
        label: "solarized-light",
        light: true,
        panel_bg: Color::Rgb(0xfd, 0xf6, 0xe3),
        surface: Color::Rgb(0xee, 0xe8, 0xd5),
        active_row_bg: Color::Rgb(0xe3, 0xdc, 0xc7),
        selection_bg: Color::Rgb(0xde, 0xd7, 0xc3),
        divider: Color::Rgb(0xe3, 0xdc, 0xc7),
        border_dim: Color::Rgb(0xc7, 0xbb, 0x99),
        pane_border: Color::Rgb(0x90, 0x9e, 0x9e),
        text: Color::Rgb(0x35, 0x41, 0x46),
        subtext: Color::Rgb(0x48, 0x57, 0x5d),
        subtext_dim: Color::Rgb(0x50, 0x5c, 0x5e),
        muted: Color::Rgb(0x52, 0x5e, 0x5e),
        accent: Color::Rgb(0x1a, 0x60, 0x92),
        accent_fg: Color::Rgb(0xfd, 0xf6, 0xe3),
        purple: Color::Rgb(0x45, 0x4c, 0xc9),
        green: Color::Rgb(0x55, 0x62, 0x04),
        yellow: Color::Rgb(0x73, 0x58, 0x05),
        red: Color::Rgb(0xb2, 0x21, 0x1e)
    },
    // 14. Kanagawa
    herdr_theme! {
        id: "kanagawa",
        label: "kanagawa",
        light: false,
        panel_bg: Color::Rgb(0x1f, 0x1f, 0x28),
        surface: Color::Rgb(0x16, 0x16, 0x1d),
        active_row_bg: Color::Rgb(0x1f, 0x1f, 0x28),
        selection_bg: Color::Rgb(0x2a, 0x2a, 0x37),
        divider: Color::Rgb(0x30, 0x30, 0x3d),
        border_dim: Color::Rgb(0x38, 0x38, 0x48),
        pane_border: Color::Rgb(0x54, 0x54, 0x6d),
        text: Color::Rgb(0xdc, 0xd7, 0xba),
        subtext: Color::Rgb(0xc8, 0xc0, 0x93),
        subtext_dim: Color::Rgb(0x97, 0x97, 0x8f),
        muted: Color::Rgb(0x96, 0x94, 0x8c),
        accent: Color::Rgb(0x7e, 0x9c, 0xd8),
        accent_fg: Color::Rgb(0x16, 0x16, 0x1d),
        purple: Color::Rgb(0xa5, 0x84, 0xdb),
        green: Color::Rgb(0x98, 0xbb, 0x6c),
        yellow: Color::Rgb(0xe6, 0xc3, 0x84),
        red: Color::Rgb(0xe5, 0x70, 0x7d)
    },
    // 15. Kanagawa Lotus
    herdr_theme! {
        id: "kanagawa-lotus",
        label: "kanagawa-lotus",
        light: true,
        panel_bg: Color::Rgb(0xf2, 0xec, 0xbc),
        surface: Color::Rgb(0xf2, 0xec, 0xbc),
        active_row_bg: Color::Rgb(0xe7, 0xdb, 0xa0),
        selection_bg: Color::Rgb(0xdd, 0xd6, 0xae),
        divider: Color::Rgb(0xe2, 0xd3, 0x8c),
        border_dim: Color::Rgb(0xc8, 0xbe, 0x90),
        pane_border: Color::Rgb(0x8a, 0x89, 0x80),
        text: Color::Rgb(0x40, 0x40, 0x4d),
        subtext: Color::Rgb(0x43, 0x43, 0x6c),
        subtext_dim: Color::Rgb(0x5b, 0x58, 0x4e),
        muted: Color::Rgb(0x5b, 0x5b, 0x54),
        accent: Color::Rgb(0x2f, 0x59, 0xa2),
        accent_fg: Color::Rgb(0xf2, 0xec, 0xbc),
        purple: Color::Rgb(0x62, 0x4c, 0x83),
        green: Color::Rgb(0x44, 0x63, 0x1d),
        yellow: Color::Rgb(0x63, 0x5b, 0x1d),
        red: Color::Rgb(0xa4, 0x2f, 0x40)
    },
    // 16. Rose Pine
    herdr_theme! {
        id: "rose-pine",
        label: "rose-pine",
        light: false,
        panel_bg: Color::Rgb(0x19, 0x17, 0x24),
        surface: Color::Rgb(0x19, 0x17, 0x24),
        active_row_bg: Color::Rgb(0x1f, 0x1d, 0x2e),
        selection_bg: Color::Rgb(0x26, 0x23, 0x3a),
        divider: Color::Rgb(0x2b, 0x29, 0x40),
        border_dim: Color::Rgb(0x40, 0x3d, 0x52),
        pane_border: Color::Rgb(0x6e, 0x6a, 0x86),
        text: Color::Rgb(0xe0, 0xde, 0xf4),
        subtext: Color::Rgb(0x98, 0x94, 0xb0),
        subtext_dim: Color::Rgb(0x91, 0x8e, 0xab),
        muted: Color::Rgb(0x8f, 0x8c, 0xa4),
        accent: Color::Rgb(0xc4, 0xa7, 0xe7),
        accent_fg: Color::Rgb(0x19, 0x17, 0x24),
        purple: Color::Rgb(0xc4, 0xa7, 0xe7),
        green: Color::Rgb(0x9c, 0xcf, 0xd8),
        yellow: Color::Rgb(0xf6, 0xc1, 0x77),
        red: Color::Rgb(0xeb, 0x6f, 0x92)
    },
    // 17. Rose Pine Dawn (exact RGBs verified live against Herdr!)
    herdr_theme! {
        id: "rose-pine-dawn",
        label: "rose-pine-dawn",
        light: true,
        panel_bg: Color::Rgb(0xfa, 0xf4, 0xed),
        surface: Color::Rgb(0xfa, 0xf4, 0xed),
        active_row_bg: Color::Rgb(0xe3, 0xd9, 0xcf),
        selection_bg: Color::Rgb(0xf2, 0xe9, 0xe1),
        divider: Color::Rgb(0xe9, 0xda, 0xcd),
        border_dim: Color::Rgb(0xcd, 0xc5, 0xc4),
        pane_border: Color::Rgb(0x98, 0x93, 0xa5),
        text: Color::Rgb(0x46, 0x42, 0x61),
        subtext: Color::Rgb(0x57, 0x52, 0x79),
        subtext_dim: Color::Rgb(0x5d, 0x59, 0x72),
        muted: Color::Rgb(0x61, 0x5b, 0x6e),
        accent: Color::Rgb(0x7b, 0x39, 0xc6),
        accent_fg: Color::Rgb(0xfa, 0xf4, 0xed),
        purple: Color::Rgb(0x7b, 0x39, 0xc6),
        green: Color::Rgb(0x21, 0x66, 0x73),
        yellow: Color::Rgb(0x85, 0x53, 0x0e),
        red: Color::Rgb(0xa8, 0x31, 0x53)
    },
    // 18. Vesper
    herdr_theme! {
        id: "vesper",
        label: "vesper",
        light: false,
        panel_bg: Color::Rgb(0x10, 0x10, 0x10),
        surface: Color::Rgb(0x10, 0x10, 0x10),
        active_row_bg: Color::Rgb(0x1a, 0x1a, 0x1a),
        selection_bg: Color::Rgb(0x28, 0x28, 0x28),
        divider: Color::Rgb(0x26, 0x26, 0x26),
        border_dim: Color::Rgb(0x35, 0x35, 0x35),
        pane_border: Color::Rgb(0x50, 0x50, 0x50),
        text: Color::Rgb(0xff, 0xff, 0xff),
        subtext: Color::Rgb(0xa0, 0xa0, 0xa0),
        subtext_dim: Color::Rgb(0x94, 0x94, 0x94),
        muted: Color::Rgb(0x91, 0x91, 0x91),
        accent: Color::Rgb(0xff, 0xc7, 0x99),
        accent_fg: Color::Rgb(0x10, 0x10, 0x10),
        purple: Color::Rgb(0xff, 0xc7, 0x99),
        green: Color::Rgb(0x99, 0xff, 0xe4),
        yellow: Color::Rgb(0xff, 0xc7, 0x99),
        red: Color::Rgb(0xff, 0x80, 0x80)
    },
];

pub fn theme_by_id(id: &str) -> ThemePalette {
    let lower = id.trim().to_ascii_lowercase();
    let normalized = match lower.as_str() {
        "" | "mono" => "monochrome",
        "obsidian" | "black" => "pure-black",
        "paper_monochrome" | "mono-light" => "monochrome-light",
        "midnight_cyan" | "catppuccin-mocha" => "catppuccin",
        "amber_terminal" => "amber",
        other => other,
    };
    THEMES
        .iter()
        .copied()
        .find(|t| t.id == normalized)
        .unwrap_or(THEMES[0])
}

/// Standard xterm-256 / ANSI-16 RGB lookup table.
pub fn xterm_index_to_rgb(idx: u8) -> (u8, u8, u8) {
    const ANSI16: [(u8, u8, u8); 16] = [
        (0x11, 0x11, 0x11), // 0 black
        (0xcd, 0x31, 0x31), // 1 red
        (0x0d, 0xbc, 0x79), // 2 green
        (0xe5, 0xe5, 0x10), // 3 yellow
        (0x24, 0x72, 0xc8), // 4 blue
        (0xbc, 0x3f, 0xbc), // 5 magenta
        (0x11, 0xa8, 0xcd), // 6 cyan
        (0xe5, 0xe5, 0xe5), // 7 white
        (0x66, 0x66, 0x66), // 8 bright black / dark gray
        (0xf1, 0x4c, 0x4c), // 9 bright red
        (0x23, 0xd1, 0x8b), // 10 bright green
        (0xf5, 0xf5, 0x43), // 11 bright yellow
        (0x3b, 0x8e, 0xea), // 12 bright blue
        (0xd6, 0x70, 0xd6), // 13 bright magenta
        (0x29, 0xb8, 0xdb), // 14 bright cyan
        (0xff, 0xff, 0xff), // 15 bright white
    ];
    if idx < 16 {
        return ANSI16[idx as usize];
    }
    if idx >= 232 {
        let v = 8u8.saturating_add((idx - 232).saturating_mul(10));
        return (v, v, v);
    }
    const STEPS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    let n = idx - 16;
    let r = (n / 36) as usize;
    let g = ((n % 36) / 6) as usize;
    let b = (n % 6) as usize;
    (STEPS[r], STEPS[g], STEPS[b])
}

/// Convert any ratatui `Color` to an approximate sRGB triple for WCAG contrast checks.
pub fn color_to_rgb(c: Color, fallback_light: bool) -> (u8, u8, u8) {
    match c {
        Color::Rgb(r, g, b) => (r, g, b),
        Color::Indexed(i) => xterm_index_to_rgb(i),
        Color::Black => (0x00, 0x00, 0x00),
        Color::Red => (0xcd, 0x31, 0x31),
        Color::Green => (0x0d, 0xbc, 0x79),
        Color::Yellow => (0xe5, 0xe5, 0x10),
        Color::Blue => (0x24, 0x72, 0xc8),
        Color::Magenta => (0xbc, 0x3f, 0xbc),
        Color::Cyan => (0x11, 0xa8, 0xcd),
        Color::Gray => (0xc8, 0xc8, 0xc8),
        Color::DarkGray => (0x66, 0x66, 0x66),
        Color::LightRed => (0xf1, 0x4c, 0x4c),
        Color::LightGreen => (0x23, 0xd1, 0x8b),
        Color::LightYellow => (0xf5, 0xf5, 0x43),
        Color::LightBlue => (0x3b, 0x8e, 0xea),
        Color::LightMagenta => (0xd6, 0x70, 0xd6),
        Color::LightCyan => (0x29, 0xb8, 0xdb),
        Color::White => (0xff, 0xff, 0xff),
        Color::Reset => {
            if fallback_light {
                (0xf6, 0xf6, 0xf6)
            } else {
                (0x10, 0x10, 0x12)
            }
        }
    }
}

#[inline]
fn srgb_channel_to_linear(c: u8) -> f64 {
    let s = (c as f64) / 255.0;
    if s <= 0.03928 {
        s / 12.92
    } else {
        ((s + 0.055) / 1.055).powf(2.4)
    }
}

/// WCAG 2.1 relative luminance in `[0.0, 1.0]`.
#[inline]
pub fn relative_luminance(rgb: (u8, u8, u8)) -> f64 {
    0.2126 * srgb_channel_to_linear(rgb.0)
        + 0.7152 * srgb_channel_to_linear(rgb.1)
        + 0.0722 * srgb_channel_to_linear(rgb.2)
}

/// WCAG 2.1 contrast ratio in `[1.0, 21.0]`.
#[inline]
pub fn contrast_ratio(a: (u8, u8, u8), b: (u8, u8, u8)) -> f64 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

fn rgb_to_hsl(r: u8, g: u8, b: u8) -> (f64, f64, f64) {
    let rn = r as f64 / 255.0;
    let gn = g as f64 / 255.0;
    let bn = b as f64 / 255.0;
    let max = rn.max(gn).max(bn);
    let min = rn.min(gn).min(bn);
    let l = (max + min) * 0.5;
    if (max - min).abs() < 1e-9 {
        return (0.0, 0.0, l);
    }
    let d = max - min;
    let s = if l > 0.5 {
        d / (2.0 - max - min)
    } else {
        d / (max + min)
    };
    let mut h = if (max - rn).abs() < 1e-9 {
        (gn - bn) / d + if gn < bn { 6.0 } else { 0.0 }
    } else if (max - gn).abs() < 1e-9 {
        (bn - rn) / d + 2.0
    } else {
        (rn - gn) / d + 4.0
    };
    h /= 6.0;
    (h, s, l)
}

fn hsl_to_rgb(h: f64, s: f64, l: f64) -> (u8, u8, u8) {
    if s <= 1e-9 {
        let v = (l * 255.0).round().clamp(0.0, 255.0) as u8;
        return (v, v, v);
    }
    let hue2rgb = |p: f64, q: f64, mut t: f64| -> f64 {
        if t < 0.0 {
            t += 1.0;
        }
        if t > 1.0 {
            t -= 1.0;
        }
        if t < 1.0 / 6.0 {
            return p + (q - p) * 6.0 * t;
        }
        if t < 0.5 {
            return q;
        }
        if t < 2.0 / 3.0 {
            return p + (q - p) * (2.0 / 3.0 - t) * 6.0;
        }
        p
    };
    let q = if l < 0.5 {
        l * (1.0 + s)
    } else {
        l + s - l * s
    };
    let p = 2.0 * l - q;
    let r = (hue2rgb(p, q, h + 1.0 / 3.0) * 255.0)
        .round()
        .clamp(0.0, 255.0) as u8;
    let g = (hue2rgb(p, q, h) * 255.0).round().clamp(0.0, 255.0) as u8;
    let b = (hue2rgb(p, q, h - 1.0 / 3.0) * 255.0)
        .round()
        .clamp(0.0, 255.0) as u8;
    (r, g, b)
}

/// Hue-preserving luminance adjustment guaranteeing `contrast_ratio(out, bg) >= min_ratio`.
pub fn ensure_contrast_rgb(fg: (u8, u8, u8), bg: (u8, u8, u8), min_ratio: f64) -> (u8, u8, u8) {
    if contrast_ratio(fg, bg) >= min_ratio {
        return fg;
    }
    let bg_lum = relative_luminance(bg);
    let darken = bg_lum >= 0.18;
    let (h, s, l) = rgb_to_hsl(fg.0, fg.1, fg.2);
    let s_adj = if s > 0.08 { s.clamp(0.45, 0.90) } else { s };
    if darken {
        let mut lo = 0.0f64;
        let mut hi = l;
        let mut best = (0x08, 0x08, 0x08);
        for _ in 0..16 {
            let mid = (lo + hi) * 0.5;
            let cand = hsl_to_rgb(h, s_adj, mid);
            if contrast_ratio(cand, bg) >= min_ratio {
                best = cand;
                lo = mid;
            } else {
                hi = mid;
            }
        }
        best
    } else {
        let mut lo = l;
        let mut hi = 1.0f64;
        let mut best = (0xf8, 0xf8, 0xf8);
        for _ in 0..16 {
            let mid = (lo + hi) * 0.5;
            let cand = hsl_to_rgb(h, s_adj, mid);
            if contrast_ratio(cand, bg) >= min_ratio {
                best = cand;
                hi = mid;
            } else {
                lo = mid;
            }
        }
        best
    }
}

/// Blend `fg` toward `bg` by `amount` (`0.0` = all `fg`, `1.0` = all `bg`).
pub fn blend_rgb(fg: (u8, u8, u8), bg: (u8, u8, u8), amount: f32) -> (u8, u8, u8) {
    let a = amount.clamp(0.0, 1.0);
    let inv = 1.0 - a;
    let r = (fg.0 as f32 * inv + bg.0 as f32 * a).round().clamp(0.0, 255.0) as u8;
    let g = (fg.1 as f32 * inv + bg.1 as f32 * a).round().clamp(0.0, 255.0) as u8;
    let b = (fg.2 as f32 * inv + bg.2 as f32 * a).round().clamp(0.0, 255.0) as u8;
    (r, g, b)
}

/// Ensure a theme preview swatch dot (`●` / `○`) in Settings is always clearly visible
/// (`>= 3.2:1` contrast) on both dark and light active themes.
pub fn ensure_swatch_contrast(
    swatch: Color,
    row_bg: Color,
    fallback_text: Color,
    bg_is_light: bool,
) -> (&'static str, Color) {
    let s_rgb = color_to_rgb(swatch, false);
    let bg_rgb = color_to_rgb(row_bg, bg_is_light);
    if contrast_ratio(s_rgb, bg_rgb) >= 3.2 {
        return ("●", swatch);
    }
    let (_, sat, _) = rgb_to_hsl(s_rgb.0, s_rgb.1, s_rgb.2);
    if sat < 0.14 {
        // Near-achromatic swatch matching the current row polarity (e.g. white dot on light bg
        // or black dot on dark bg): render an outlined ring in high-contrast text color.
        ("○", fallback_text)
    } else {
        let adj = ensure_contrast_rgb(s_rgb, bg_rgb, 3.6);
        ("●", Color::Rgb(adj.0, adj.1, adj.2))
    }
}

/// Remap a dark-theme PTY background RGB into a crisp light-theme card/tint
/// (mirrors `web/src/lib/terminal/light-mode.ts`).
fn remap_bg_rgb_for_light(r: u8, g: u8, b: u8) -> (u8, u8, u8) {
    let (h, s, l) = rgb_to_hsl(r, g, b);
    if l >= 0.55 {
        return (r, g, b);
    }
    if s < 0.16 {
        let mapped_l = if l <= 0.085 {
            0.98
        } else {
            (1.0 - (l - 0.08) * 0.85).max(0.84)
        };
        let v = (mapped_l * 255.0).round().clamp(0.0, 255.0) as u8;
        return (v, v, v);
    }
    let mapped_l = (0.96 - l * 0.25).clamp(0.85, 0.95);
    let mapped_s = s.min(0.52);
    hsl_to_rgb(h, mapped_s, mapped_l)
}

/// Remap a dark-theme PTY foreground RGB into a crisp light-theme ink color
/// preserving hue (mirrors `web/src/lib/terminal/light-mode.ts`).
fn remap_fg_rgb_for_light(r: u8, g: u8, b: u8) -> (u8, u8, u8) {
    let (h, s, l) = rgb_to_hsl(r, g, b);
    if s < 0.16 {
        let mapped_l = if l >= 0.58 {
            (1.0 - l).max(0.06)
        } else if l >= 0.36 {
            0.34
        } else {
            (1.0 - l * 0.92).min(0.42)
        };
        let v = (mapped_l * 255.0).round().clamp(0.0, 255.0) as u8;
        return (v, v, v);
    }
    if l <= 0.38 {
        return (r, g, b);
    }
    let mapped_l = (0.68 - l * 0.48).clamp(0.22, 0.36);
    let mapped_s = s.clamp(0.48, 0.88);
    hsl_to_rgb(h, mapped_s, mapped_l)
}

/// Adapt PTY cell colors for the active TUI theme.
/// - On light themes (`theme.is_light`), converts ANSI/256/TrueColor dark-mode terminal output
///   (such as bright lime-green bash prompts or dark TrueColor coding-agent panels) into
///   WCAG 2.1 AA (`>= 4.5:1`) high-contrast RGB colors on the light canvas.
/// - On dark themes, lifts ANSI `Indexed(8)` (dim dark gray) on default background to
///   `theme.muted` (`>= 4.65:1`) so hints & prompts remain readable.
pub fn adapt_pty_colors_for_theme(
    cell_fg: TerminalColor,
    cell_bg: TerminalColor,
    inverse: bool,
    theme: ThemePalette,
    canvas_bg: Color,
) -> (Color, Color) {
    let default_fg = theme.text;
    if !theme.is_light {
        let mut fg = match cell_fg {
            TerminalColor::Default => default_fg,
            TerminalColor::Indexed(8) if matches!(cell_bg, TerminalColor::Default) => theme.muted,
            TerminalColor::Indexed(i) => Color::Indexed(i),
            TerminalColor::Rgb(r, g, b) => Color::Rgb(r, g, b),
        };
        let mut bg = match cell_bg {
            TerminalColor::Default => canvas_bg,
            TerminalColor::Indexed(i) => Color::Indexed(i),
            TerminalColor::Rgb(r, g, b) => Color::Rgb(r, g, b),
        };
        if inverse {
            std::mem::swap(&mut fg, &mut bg);
            if fg == Color::Reset {
                fg = theme.accent_fg;
            }
            if bg == Color::Reset {
                bg = default_fg;
            }
        }
        return (fg, bg);
    }

    // Light theme: resolve exact RGBs and guarantee WCAG AA >= 4.5:1 contrast.
    let canvas_rgb = color_to_rgb(canvas_bg, true);
    let default_fg_rgb = color_to_rgb(default_fg, false);

    let bg_rgb = match cell_bg {
        TerminalColor::Default => canvas_rgb,
        TerminalColor::Indexed(0) => canvas_rgb,
        TerminalColor::Indexed(i) => {
            let (r, g, b) = xterm_index_to_rgb(i);
            remap_bg_rgb_for_light(r, g, b)
        }
        TerminalColor::Rgb(r, g, b) => remap_bg_rgb_for_light(r, g, b),
    };

    let bg_is_light = relative_luminance(bg_rgb) >= 0.35;
    let raw_fg_rgb = match cell_fg {
        TerminalColor::Default => default_fg_rgb,
        TerminalColor::Indexed(i) => {
            let (r, g, b) = xterm_index_to_rgb(i);
            if bg_is_light {
                remap_fg_rgb_for_light(r, g, b)
            } else {
                (r, g, b)
            }
        }
        TerminalColor::Rgb(r, g, b) => {
            if bg_is_light {
                remap_fg_rgb_for_light(r, g, b)
            } else {
                (r, g, b)
            }
        }
    };

    let (fg_rgb, bg_rgb) = if inverse {
        let inv_bg = ensure_contrast_rgb(raw_fg_rgb, canvas_rgb, 4.6);
        let inv_fg = ensure_contrast_rgb(bg_rgb, inv_bg, 4.6);
        (inv_fg, inv_bg)
    } else {
        let safe_fg = ensure_contrast_rgb(raw_fg_rgb, bg_rgb, 4.6);
        (safe_fg, bg_rgb)
    };

    (
        Color::Rgb(fg_rgb.0, fg_rgb.1, fg_rgb.2),
        Color::Rgb(bg_rgb.0, bg_rgb.1, bg_rgb.2),
    )
}

#[cfg(test)]
mod wcag_tests {
    use super::*;

    #[test]
    fn all_24_tui_themes_pass_wcag_aa_contrast() {
        assert_eq!(THEMES.len(), 24, "expected all 24 TUI themes");
        for t in THEMES {
            let bgs = [
                ("panel_bg", color_to_rgb(t.panel_bg, t.is_light)),
                ("surface", color_to_rgb(t.surface, t.is_light)),
                ("active_row_bg", color_to_rgb(t.active_row_bg, t.is_light)),
                ("selection_bg", color_to_rgb(t.selection_bg, t.is_light)),
            ];
            let fgs = [
                ("text", color_to_rgb(t.text, !t.is_light)),
                ("subtext", color_to_rgb(t.subtext, !t.is_light)),
                ("subtext_dim", color_to_rgb(t.subtext_dim, !t.is_light)),
                ("muted", color_to_rgb(t.muted, !t.is_light)),
                ("accent", color_to_rgb(t.accent, !t.is_light)),
                ("accent_secondary", color_to_rgb(t.accent_secondary, !t.is_light)),
                ("success", color_to_rgb(t.success, !t.is_light)),
                ("warning", color_to_rgb(t.warning, !t.is_light)),
                ("danger", color_to_rgb(t.danger, !t.is_light)),
            ];
            for (fg_name, fg_rgb) in fgs {
                for (bg_name, bg_rgb) in bgs {
                    let ratio = contrast_ratio(fg_rgb, bg_rgb);
                    assert!(
                        ratio >= 4.5,
                        "theme '{}' failed WCAG AA: {} ({:?}) on {} ({:?}) = {:.2}:1 (< 4.5:1)",
                        t.id,
                        fg_name,
                        fg_rgb,
                        bg_name,
                        bg_rgb,
                        ratio
                    );
                }
            }
            // Verify accent_fg on all 5 semantic pill/button backgrounds
            let afg = color_to_rgb(t.accent_fg, t.is_light);
            for (pill_name, pill_col) in [
                ("accent", t.accent),
                ("cycle", t.cycle),
                ("success", t.success),
                ("warning", t.warning),
                ("danger", t.danger),
            ] {
                let ratio = contrast_ratio(afg, color_to_rgb(pill_col, !t.is_light));
                assert!(
                    ratio >= 4.5,
                    "theme '{}' failed WCAG AA badge: accent_fg on {} = {:.2}:1 (< 4.5:1)",
                    t.id,
                    pill_name,
                    ratio
                );
            }
        }
    }

    #[test]
    fn all_theme_swatches_are_visible_on_every_theme() {
        for active in THEMES {
            for candidate in THEMES {
                for bg in [active.surface, active.selection_bg] {
                    let (_glyph, col) = ensure_swatch_contrast(
                        candidate.accent,
                        bg,
                        active.text,
                        active.is_light,
                    );
                    let ratio = contrast_ratio(
                        color_to_rgb(col, !active.is_light),
                        color_to_rgb(bg, active.is_light),
                    );
                    assert!(
                        ratio >= 3.0,
                        "swatch '{}' on active theme '{}' had contrast {:.2}:1 (< 3.0:1)",
                        candidate.id,
                        active.id,
                        ratio
                    );
                }
            }
        }
    }

    #[test]
    fn light_themes_remap_ansi_and_truecolor_pty_cells_to_wcag_aa() {
        let samples = [
            (TerminalColor::Indexed(10), TerminalColor::Default, false), // bright green bash prompt
            (TerminalColor::Indexed(11), TerminalColor::Default, false), // bright yellow
            (TerminalColor::Indexed(14), TerminalColor::Default, false), // bright cyan
            (TerminalColor::Indexed(15), TerminalColor::Default, false), // bright white
            (TerminalColor::Indexed(7), TerminalColor::Default, false),  // light gray
            (TerminalColor::Rgb(220, 220, 220), TerminalColor::Rgb(20, 20, 20), false), // dark TUI card
            (TerminalColor::Default, TerminalColor::Default, true),      // inverse cursor/selection
        ];
        for t in THEMES.iter().filter(|t| t.is_light) {
            for (fg_in, bg_in, inv) in samples {
                let (fg_out, bg_out) =
                    adapt_pty_colors_for_theme(fg_in, bg_in, inv, *t, t.panel_bg);
                let ratio = contrast_ratio(
                    color_to_rgb(fg_out, false),
                    color_to_rgb(bg_out, true),
                );
                assert!(
                    ratio >= 4.5,
                    "light theme '{}' failed PTY remap for ({:?}, {:?}, inv={}): {:.2}:1",
                    t.id,
                    fg_in,
                    bg_in,
                    inv,
                    ratio
                );
            }
        }
    }
}
