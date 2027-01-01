//! How the desktop looks: the colours and sizes everything is drawn with.

use super::prefs::{self, Key};

// ── Sizes ────────────────────────────────────────────────────────────────────

/// The bar along the top of the screen.
pub const BAR_H: u64 = 32;
/// A window's title bar. Programs rely on it: see `TITLE_BAR` in
/// `userspace/wayland/src/client.rs`.
pub const TITLE_H: u64 = 34;
/// How round a window's corners are.
pub const WINDOW_R: u64 = 12;

// ── Colours ──────────────────────────────────────────────────────────────────

pub const BG:        u32 = 0xFF1C1C1F; // what lists and pages are drawn on
pub const PANEL:     u32 = 0xFF252528; // side bars, menus, cards
pub const RAISED:    u32 = 0xFF303034; // cards on a panel
pub const BAR:       u32 = 0xFF2B2B2F; // tool bars, and the title bar in front
pub const BAR_BLUR:  u32 = 0xFF222225; // the title bar of a window behind
pub const FIELD:     u32 = 0xFF141416;
pub const LINE:      u32 = 0xFF3D3D42;
pub const HOVER:     u32 = 0xFF37373C;
pub const BUTTON:    u32 = 0xFF414147;
pub const BUTTON_ON: u32 = 0xFF54545B;
pub const SEL_BLUR:  u32 = 0xFF414147;
pub const TEXT:      u32 = 0xFFF5F5F7;
pub const DIM:       u32 = 0xFFB4B4BB;
pub const FAINT:     u32 = 0xFF85858D;
pub const DANGER:    u32 = 0xFFD0404A;
pub const WARN_TEXT: u32 = 0xFFFF8F87;

/// The colours to choose from in Settings.
pub const ACCENTS: [(&str, u32); 6] = [
    ("Rust",   0xFFE8622C),
    ("Blue",   0xFF1478F0),
    ("Teal",   0xFF12A0A0),
    ("Green",  0xFF2CA352),
    ("Violet", 0xFF8A5CF0),
    ("Pink",   0xFFE0488A),
];

/// The colour of what is chosen, switched on or in front.
pub fn accent() -> u32 { ACCENTS[prefs::get(Key::Accent) as usize % ACCENTS.len()].1 }

/// The accent colour, brighter: for text and thin lines.
pub fn accent_light() -> u32 { mix(accent(), 0xFFFFFFFF, 90) }

/// Behind selected rows and text.
pub fn selected() -> u32 { mix(BG, accent(), 175) }

/// `b` over `a`, `t` of 255 parts.
pub const fn mix(a: u32, b: u32, t: u32) -> u32 {
    const fn part(a: u32, b: u32, t: u32, at: u32) -> u32 {
        (((a >> at & 0xFF) * (255 - t) + (b >> at & 0xFF) * t) / 255) << at
    }
    0xFF00_0000 | part(a, b, t, 16) | part(a, b, t, 8) | part(a, b, t, 0)
}
