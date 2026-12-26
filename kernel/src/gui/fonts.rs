// gui/fonts.rs — anti-aliased text rendering.
//
// Glyphs come from `noto-sans-mono-bitmap`: Noto Sans Mono pre-rasterised at
// build time into 8-bit coverage maps (no_std, no allocation, OFL licensed).
// Each pixel's coverage blends the text colour over whatever is already in the
// back buffer, which gives smooth edges instead of the old 1-bit 8×16 font.
//
// Every glyph still advances by exactly `CHAR_W` (8 px) and sits in a 16 px
// line, so all existing layout code (terminal columns, browser text wrap,
// menus) keeps working unchanged. The default face is the 20 px raster: its
// glyphs use columns 0..8 and rows 2..18 only (the rest is padding), so
// cropping those 16 rows gives the same visual size as the old 8×16 font
// (10 px capitals) — the 16 px raster is really an 11 px font and reads small.
//
// All kernel UI and every userspace `gui_draw_text` call funnels through
// `draw_string`, so this file is the single place that decides how text looks.

use super::graphics::Graphics;
use noto_sans_mono_bitmap::{get_raster, FontWeight, RasterHeight, RasterizedChar};

/// Advance per character, in pixels. Matches the previous bitmap font.
pub const CHAR_W: u64 = 8;
/// Line height of the default text size, in pixels.
pub const CHAR_H: u64 = 16;

/// Coverage → opacity curve.
///
/// Blending coverage linearly in sRGB space makes light-on-dark text look
/// thin and washed out (most of this UI is dark). Lifting mid-range coverage
/// (`1 - (1 - c)^2`) approximates gamma-correct blending and keeps stems solid
/// without making edges jagged.
const fn build_coverage_lut() -> [u8; 256] {
    let mut lut = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        let inv = 255 - i as u32;
        lut[i] = (255 - inv * inv / 255) as u8;
        i += 1;
    }
    lut
}
static COVERAGE: [u8; 256] = build_coverage_lut();

#[inline]
fn glyph(ch: char, weight: FontWeight, size: RasterHeight) -> Option<RasterizedChar> {
    get_raster(ch, weight, size)
        // Common typographic punctuation is not in the bundled Basic Latin
        // subset: draw an ASCII look-alike.
        .or_else(|| ascii_lookalike(ch).and_then(|c| get_raster(c, weight, size)))
        // Unknown characters render as the font's replacement glyph rather
        // than vanishing, so missing glyphs are visible.
        .or_else(|| if ch == ' ' { None } else { get_raster('\u{FFFD}', weight, size) })
}

fn ascii_lookalike(ch: char) -> Option<char> {
    Some(match ch {
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-', // hyphens, dashes, minus
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{2032}' => '\'',
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{2033}' => '"',
        '\u{2022}' | '\u{00B7}' | '\u{2027}' => '*',      // bullets
        '\u{2192}' | '\u{203A}' | '\u{00BB}' => '>',      // arrows, guillemets
        '\u{2190}' | '\u{2039}' | '\u{00AB}' => '<',
        '\u{2026}' => '.',
        '\u{00A0}' | '\u{2002}'..='\u{200B}' => ' ',
        _ => return None,
    })
}

/// Raster rows of the 20 px face that hold ink; cropped into a 16 px cell.
const CELL_ROWS: core::ops::Range<usize> = 2..18;

fn blit_glyph(graphics: &Graphics, x: u64, y: u64, g: &RasterizedChar, color: u32,
              rows: core::ops::Range<usize>) {
    let (sw, sh) = graphics.get_dimensions();
    let raster = g.raster();
    let rows = rows.start.min(raster.len())..rows.end.min(raster.len());
    for (row, line) in raster[rows].iter().enumerate() {
        let py = y + row as u64;
        if py >= sh { break; }
        for (col, &cov) in line.iter().enumerate() {
            if cov == 0 { continue; }
            let px = x + col as u64;
            if px >= sw { break; }
            graphics.blend_pixel(px, py, color, COVERAGE[cov as usize]);
        }
    }
}

fn draw_styled(graphics: &Graphics, x: u64, y: u64, text: &str, color: u32,
               weight: FontWeight, size: RasterHeight, advance: u64,
               rows: core::ops::Range<usize>) {
    let (sw, _) = graphics.get_dimensions();
    let mut cx = x;
    for ch in text.chars() {
        if cx + advance > sw { break; }
        if let Some(g) = glyph(ch, weight, size) {
            blit_glyph(graphics, cx, y, &g, color, rows.clone());
        }
        cx += advance;
    }
}

pub fn draw_char(graphics: &Graphics, x: u64, y: u64, ch: char, color: u32) {
    if let Some(g) = glyph(ch, FontWeight::Regular, RasterHeight::Size20) {
        blit_glyph(graphics, x, y, &g, color, CELL_ROWS);
    }
}

pub fn draw_string(graphics: &Graphics, x: u64, y: u64, text: &str, color: u32) {
    draw_styled(graphics, x, y, text, color, FontWeight::Regular, RasterHeight::Size20, CHAR_W, CELL_ROWS);
}

/// Bold text in the default 8×16 cell (titles, headings, labels).
pub fn draw_string_bold(graphics: &Graphics, x: u64, y: u64, text: &str, color: u32) {
    draw_styled(graphics, x, y, text, color, FontWeight::Bold, RasterHeight::Size20, CHAR_W, CELL_ROWS);
}

/// Larger display text (clock, headings). `px` picks the nearest raster
/// height of 24 or 32 (full raster, no cropping); returns the advance per
/// character used.
pub fn draw_string_large(graphics: &Graphics, x: u64, y: u64, text: &str, color: u32,
                         px: u32, bold: bool) -> u64 {
    let size = if px < 28 { RasterHeight::Size24 } else { RasterHeight::Size32 };
    let weight = if bold { FontWeight::Bold } else { FontWeight::Regular };
    let advance = noto_sans_mono_bitmap::get_raster_width(weight, size) as u64 + 1;
    draw_styled(graphics, x, y, text, color, weight, size, advance, 0..usize::MAX);
    advance
}

/// Returns the pixel width of `text` in the default font.
pub fn get_text_width(text: &str) -> u64 {
    text.chars().count() as u64 * CHAR_W
}

/// The part of `text` that fits into `width` pixels in the default font.
pub fn cut_to_width(text: &str, width: u64) -> &str {
    text.char_indices().nth((width / CHAR_W) as usize).map_or(text, |(end, _)| &text[..end])
}

pub fn draw_multiline_string(
    graphics: &Graphics,
    x: u64, y: u64,
    text: &str,
    color: u32,
    line_height: u64,
) {
    let mut cy = y;
    for line in text.lines() {
        draw_string(graphics, x, cy, line, color);
        cy = cy.saturating_add(line_height);
    }
}
