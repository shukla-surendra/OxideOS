//! Text with smooth edges, in two fonts:
//!
//! - **Inter** for what the desktop says: labels, menus, titles. Letters have their own
//!   widths, so measure with `get_text_width` or `bold_width`.
//! - **JetBrains Mono** (`mono`) where columns matter: the terminal, the editor, and the
//!   windows of programs, which count on `CHAR_W`.
//!
//! build.rs draws the letters from the files in `kernel/fonts`, for every size and scale.
//! Text sits in lines of 16 units. How much of a pixel a letter covers decides how much of
//! its colour is mixed with what is there already. Both fonts have free licences.

extern crate alloc;
use alloc::{string::String, vec::Vec};

use super::graphics::Graphics;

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

#[derive(Clone, Copy, PartialEq)]
enum Font { Regular, Bold, Mono }

struct Face { font: Font, size: u64, scale: u64, shifts: u64, space: u16, letters: &'static [Letter] }

static FACES: &[Face] = include!(concat!(env!("OUT_DIR"), "/letters.rs"));
static COVER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/letters.bin"));

const TEXT: u64 = 14;

impl Face {
    fn of(size: u64, font: Font, scale: u64) -> &'static Face {
        FACES.iter().find(|f| f.size == size && f.font == font && f.scale == scale).unwrap_or(&FACES[0])
    }

    /// `None` is a space.
    fn letter(&self, c: char) -> Option<&'static Letter> {
        let find = |c: char| self.letters.binary_search_by_key(&(c as u32), |l| l.code as u32).ok().map(|i| &self.letters[i]);
        if c.is_whitespace() { return None; }
        find(c).or_else(|| find(ascii_lookalike(c)?)).or_else(|| find('\u{FFFD}')).or_else(|| find('?'))
    }

    fn advance(&self, c: char) -> u64 { self.letter(c).map_or(self.space, |l| l.advance) as u64 }

    /// In units of the screen.
    fn width(&self, text: &str) -> u64 { text.chars().map(|c| self.advance(c)).sum::<u64>().div_ceil(64 * self.scale) }

    /// `y` is the line the letters stand on.
    fn draw(&self, g: &Graphics, x: u64, y: u64, text: &str, color: u32) {
        let mut pen = x * self.scale * 64;
        for c in text.chars() {
            self.draw_letter(g, pen, y * self.scale, c, color);
            pen += self.advance(c);
        }
    }

    /// `pen` is in 1/64 of a pixel, `y` in pixels.
    fn draw_letter(&self, g: &Graphics, pen: u64, y: u64, c: char, color: u32) {
        let Some(l) = self.letter(c) else { return };
        let at = pen + 32 / self.shifts;
        let (left, shift) = ((at / 64) as i64 + l.left as i64, at % 64 * self.shifts / 64);
        let (w, h) = (l.w as usize, l.h as usize);
        let from = l.at as usize + shift as usize * w * h;
        for (i, &cover) in COVER[from..from + w * h].iter().enumerate() {
            let (px, py) = (left + (i % w) as i64, y as i64 - l.top as i64 + (i / w) as i64);
            if cover != 0 && px >= 0 && py >= 0 { g.blend_px(px as u64, py as u64, color, COVERAGE[cover as usize]); }
        }
    }
}

pub fn draw_char(g: &Graphics, x: u64, y: u64, ch: char, color: u32) {
    let k = g.scale();
    Face::of(CHAR_H, Font::Mono, k).draw_letter(g, x * k * 64, (y + 13) * k, ch, color);
}

/// Text in the font whose letters are all `CHAR_W` wide.
pub fn mono(g: &Graphics, x: u64, y: u64, text: &str, color: u32) {
    let end = g.get_dimensions().0;
    for (i, c) in text.chars().enumerate() {
        let x = x + i as u64 * CHAR_W;
        if x + CHAR_W > end { break; }
        draw_char(g, x, y, c, color);
    }
}

pub fn draw_string(g: &Graphics, x: u64, y: u64, text: &str, color: u32) { Face::of(TEXT, Font::Regular, g.scale()).draw(g, x, y + 13, text, color); }

/// For titles, headings and labels.
pub fn draw_string_bold(g: &Graphics, x: u64, y: u64, text: &str, color: u32) { Face::of(TEXT, Font::Bold, g.scale()).draw(g, x, y + 13, text, color); }

/// Larger text, in a line of 24 or 32 units: `px` picks the nearer one.
pub fn draw_string_large(g: &Graphics, x: u64, y: u64, text: &str, color: u32, px: u32, bold: bool) {
    let (size, line) = if px < 28 { (17, 18) } else { (23, 24) };
    Face::of(size, if bold { Font::Bold } else { Font::Regular }, g.scale()).draw(g, x, y + line, text, color);
}

pub fn get_text_width(text: &str) -> u64 { Face::of(TEXT, Font::Regular, 1).width(text) }
pub fn bold_width(text: &str) -> u64 { Face::of(TEXT, Font::Bold, 1).width(text) }
pub fn large_width(text: &str) -> u64 { Face::of(23, Font::Bold, 1).width(text) }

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
