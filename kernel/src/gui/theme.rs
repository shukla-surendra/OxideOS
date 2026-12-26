//! How the desktop looks: the colours and sizes everything is drawn with.

use super::prefs::{self, Key};

// ── Sizes ────────────────────────────────────────────────────────────────────

/// The bar along the top of the screen.
pub const BAR_H: u64 = 32;
/// A window's title bar. Programs rely on it: see `TITLE_BAR` in
/// `userspace/wayland/src/client.rs`.
pub const TITLE_H: u64 = 34;
/// How round a window's corners are.
pub const WINDOW_R: u64 = 10;

// ── Colours ──────────────────────────────────────────────────────────────────

pub const BG:        u32 = 0xFF1A1B21; // what lists and pages are drawn on
pub const PANEL:     u32 = 0xFF22242B; // side bars, menus, cards
pub const RAISED:    u32 = 0xFF2C2E37; // cards on a panel
pub const BAR:       u32 = 0xFF272932; // tool bars, and the title bar in front
pub const BAR_BLUR:  u32 = 0xFF1F2027; // the title bar of a window behind
pub const FIELD:     u32 = 0xFF15161B;
pub const LINE:      u32 = 0xFF363843;
pub const HOVER:     u32 = 0xFF32343F;
pub const BUTTON:    u32 = 0xFF383B47;
pub const BUTTON_ON: u32 = 0xFF484C5A;
pub const SEL_BLUR:  u32 = 0xFF3A3D49;
pub const TEXT:      u32 = 0xFFF0F0F4;
pub const DIM:       u32 = 0xFFA6A9B8;
pub const FAINT:     u32 = 0xFF747889;
pub const DANGER:    u32 = 0xFFD0404A;
pub const WARN_TEXT: u32 = 0xFFFF8F87;

/// The colours to choose from in Settings.
pub const ACCENTS: [(&str, u32); 6] = [
    ("Rust",   0xFFDD6031),
    ("Blue",   0xFF3B82E6),
    ("Teal",   0xFF1F9C9C),
    ("Green",  0xFF3A9B5C),
    ("Violet", 0xFF8661DB),
    ("Pink",   0xFFD04F85),
];

/// The colour of what is chosen, switched on or in front.
pub fn accent() -> u32 { ACCENTS[prefs::get(Key::Accent) as usize % ACCENTS.len()].1 }

/// The accent colour, brighter: for text and thin lines.
pub fn accent_light() -> u32 { mix(accent(), 0xFFFFFFFF, 90) }

/// Behind selected rows and text.
pub fn selected() -> u32 { mix(BG, accent(), 115) }

/// `b` over `a`, `t` of 255 parts.
pub const fn mix(a: u32, b: u32, t: u32) -> u32 {
    const fn part(a: u32, b: u32, t: u32, at: u32) -> u32 {
        (((a >> at & 0xFF) * (255 - t) + (b >> at & 0xFF) * t) / 255) << at
    }
    0xFF00_0000 | part(a, b, t, 16) | part(a, b, t, 8) | part(a, b, t, 0)
}
