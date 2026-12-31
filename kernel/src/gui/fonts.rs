//! Text with smooth edges, in two fonts:
//!
//! - **Noto Sans** for what the desktop says: labels, menus, titles. Letters have their own
//!   widths, so measure with `get_text_width` or `bold_width`. build.rs draws them.
//! - **Noto Sans Mono** (`mono`) where columns matter: the terminal, the editor, and the
//!   windows of programs, which count on `CHAR_W`.
//!
//! Text sits in lines of 16 units. How much of a pixel a letter covers decides how much of
//! its colour is mixed with what is there already. Both fonts have free licences.

extern crate alloc;
use alloc::{string::String, vec::Vec};

use super::graphics::Graphics;
use noto_sans_mono_bitmap::{get_raster, FontWeight, RasterHeight, RasterizedChar};

/// The width of every letter in `mono`.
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
fn glyph(graphics: &Graphics, ch: char, weight: FontWeight, size: RasterHeight) -> Option<RasterizedChar> {
    let size = if graphics.scale() == 1 { size } else { RasterHeight::Size32 };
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

fn blit_glyph(graphics: &Graphics, x: u64, y: u64, g: &RasterizedChar, size: usize, color: u32,
              rows: core::ops::Range<usize>) {
    let (sw, sh) = graphics.get_dimensions();
    let raster = g.raster();
    if graphics.scale() != 1 { return blit_glyph_fine(graphics, x, y, raster, size, color, rows); }
    let rows = rows.start.min(raster.len())..rows.end.min(raster.len());
    for (row, line) in raster[rows].iter().enumerate() {
        let py = y + row as u64;
        if py >= sh { break; }
        for (col, &cov) in line.iter().enumerate() {
            if cov == 0 { continue; }
            let px = x + col as u64;
            if px >= sw { break; }
            graphics.blend_px(px, py, color, COVERAGE[cov as usize]);
        }
    }
}

/// For screens with small pixels. The largest raster there is, 32 px, is stretched to
/// `scale` times the size asked for, with the pixels in between worked out.
fn blit_glyph_fine(graphics: &Graphics, x: u64, y: u64, raster: &[&[u8]], size: usize, color: u32,
                   rows: core::ops::Range<usize>) {
    let k = graphics.scale() as usize;
    let height = rows.end.min(size) * k;
    let full = size * k; // pixels that the raster's height becomes
    let at = |r: usize, c: usize| raster.get(r).and_then(|l| l.get(c)).copied().unwrap_or(0) as usize;
    let width = raster.first().map_or(0, |l| l.len()) * full / raster.len().max(1);
    // Where the middle of a pixel is in the raster, in 1/256.
    let from = |p: usize| ((2 * p + 1) * raster.len() * 128 / full).saturating_sub(128);
    for row in rows.start * k..height {
        let sy = from(row);
        let (r, fy) = (sy / 256, sy % 256);
        for col in 0..width {
            let sx = from(col);
            let (c, fx) = (sx / 256, sx % 256);
            let above = at(r, c) * (256 - fx) + at(r, c + 1) * fx;
            let below = at(r + 1, c) * (256 - fx) + at(r + 1, c + 1) * fx;
            let cover = (above * (256 - fy) + below * fy) >> 16;
            if cover == 0 { continue; }
            graphics.blend_px(x * k as u64 + col as u64, (y * k as u64) + (row - rows.start * k) as u64, color, COVERAGE[cover]);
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
        if let Some(g) = glyph(graphics, ch, weight, size) {
            blit_glyph(graphics, cx, y, &g, size.val(), color, rows.clone());
        }
        cx += advance;
    }
}

pub fn draw_char(graphics: &Graphics, x: u64, y: u64, ch: char, color: u32) {
    if let Some(g) = glyph(graphics, ch, FontWeight::Regular, RasterHeight::Size20) {
        blit_glyph(graphics, x, y, &g, 20, color, CELL_ROWS);
    }
}

/// Text in the font whose letters are all `CHAR_W` wide.
pub fn mono(graphics: &Graphics, x: u64, y: u64, text: &str, color: u32) {
    draw_styled(graphics, x, y, text, color, FontWeight::Regular, RasterHeight::Size20, CHAR_W, CELL_ROWS);
}

// ── Noto Sans ────────────────────────────────────────────────────────────────

struct Letter {
    code: u16,
    /// From the pen to its left edge, and from the line it stands on up to its top.
    left: i8, top: i8,
    w: u8, h: u8,
    /// To the next letter, in 1/64 of a pixel.
    advance: u16,
    /// Its first pixel in `COVER`.
    at: u32,
}

struct Face { bold: bool, size: u64, scale: u64, shifts: u64, space: u16, letters: &'static [Letter] }

static FACES: &[Face] = include!(concat!(env!("OUT_DIR"), "/letters.rs"));
static COVER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/letters.bin"));

const TEXT: u64 = 14;

impl Face {
    fn of(size: u64, bold: bool, scale: u64) -> &'static Face {
        FACES.iter().find(|f| f.size == size && f.bold == bold && f.scale == scale).unwrap_or(&FACES[0])
    }

    /// `None` is a space.
    fn letter(&self, c: char) -> Option<&'static Letter> {
        let find = |c: char| self.letters.binary_search_by_key(&(c as u32), |l| l.code as u32).ok().map(|i| &self.letters[i]);
        if c.is_whitespace() { return None; }
        find(c).or_else(|| find(ascii_lookalike(c)?)).or_else(|| find('\u{FFFD}'))
    }

    fn advance(&self, c: char) -> u64 { self.letter(c).map_or(self.space, |l| l.advance) as u64 }

    /// In units of the screen.
    fn width(&self, text: &str) -> u64 { text.chars().map(|c| self.advance(c)).sum::<u64>().div_ceil(64 * self.scale) }

    /// `y` is the line the letters stand on.
    fn draw(&self, g: &Graphics, x: u64, y: u64, text: &str, color: u32) {
        let mut pen = x * self.scale * 64;
        let y = (y * self.scale) as i64;
        for c in text.chars() {
            if let Some(l) = self.letter(c) {
                let at = pen + 32 / self.shifts;
                let (left, shift) = ((at / 64) as i64 + l.left as i64, at % 64 * self.shifts / 64);
                let (w, h) = (l.w as usize, l.h as usize);
                let from = l.at as usize + shift as usize * w * h;
                for (i, &cover) in COVER[from..from + w * h].iter().enumerate() {
                    let (px, py) = (left + (i % w) as i64, y - l.top as i64 + (i / w) as i64);
                    if cover != 0 && px >= 0 && py >= 0 { g.blend_px(px as u64, py as u64, color, COVERAGE[cover as usize]); }
                }
            }
            pen += self.advance(c);
        }
    }
}

pub fn draw_string(g: &Graphics, x: u64, y: u64, text: &str, color: u32) { Face::of(TEXT, false, g.scale()).draw(g, x, y + 13, text, color); }

/// For titles, headings and labels.
pub fn draw_string_bold(g: &Graphics, x: u64, y: u64, text: &str, color: u32) { Face::of(TEXT, true, g.scale()).draw(g, x, y + 13, text, color); }

/// Larger text, in a line of 24 or 32 units: `px` picks the nearer one.
pub fn draw_string_large(g: &Graphics, x: u64, y: u64, text: &str, color: u32, px: u32, bold: bool) {
    let (size, line) = if px < 28 { (17, 18) } else { (23, 24) };
    Face::of(size, bold, g.scale()).draw(g, x, y + line, text, color);
}

pub fn get_text_width(text: &str) -> u64 { Face::of(TEXT, false, 1).width(text) }
pub fn bold_width(text: &str) -> u64 { Face::of(TEXT, true, 1).width(text) }
pub fn large_width(text: &str) -> u64 { Face::of(23, true, 1).width(text) }

/// As much of `text` as fits, in bytes, by what a part of it takes.
fn fitting(text: &str, width: u64, measure: fn(&str) -> u64) -> usize {
    let ends = || text.char_indices().map(|(i, c)| i + c.len_utf8());
    ends().take_while(|&end| measure(&text[..end]) <= width).last().unwrap_or(0)
}

/// `text` cut to fit, ending in an ellipsis if it was cut.
fn cut(text: &str, width: u64, measure: fn(&str) -> u64) -> String {
    if measure(text) <= width { return String::from(text); }
    let room = width.saturating_sub(measure("\u{2026}"));
    let mut s = String::from(text[..fitting(text, room, measure)].trim_end());
    s.push('\u{2026}');
    s
}
pub fn fit(text: &str, width: u64) -> String { cut(text, width, get_text_width) }
pub fn fit_bold(text: &str, width: u64) -> String { cut(text, width, bold_width) }

/// `text` in lines that fit, broken between words.
pub fn wrap(text: &str, width: u64) -> Vec<String> {
    let mut lines: Vec<String> = alloc::vec![String::new()];
    for word in text.split(' ') {
        let line = lines.last_mut().unwrap();
        if line.is_empty() { line.push_str(word); }
        else if get_text_width(line) + get_text_width(word) + 5 > width { lines.push(String::from(word)); }
        else { line.push(' '); line.push_str(word); }
    }
    lines
}
