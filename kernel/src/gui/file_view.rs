//! Pieces shared by the file manager and the Open/Save dialog: icons, buttons,
//! text fields, prompts, the path bar, the list of places and the folder view.

extern crate alloc;
use alloc::{format, string::String, vec::Vec};

use super::fileops::{self, Entry};
use super::fonts;
use super::graphics::Graphics;
use super::terminal::{EVENT_ARROW_DOWN, EVENT_ARROW_LEFT, EVENT_ARROW_RIGHT, EVENT_ARROW_UP,
                      EVENT_DELETE, EVENT_PAGE_DOWN, EVENT_PAGE_UP};

pub use super::theme::*;

const CH: u64 = fonts::CHAR_W;

// ── Geometry ─────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Default, PartialEq)]
pub struct Rect { pub x: u64, pub y: u64, pub w: u64, pub h: u64 }

impl Rect {
    pub const fn new(x: u64, y: u64, w: u64, h: u64) -> Self { Self { x, y, w, h } }
    pub fn has(&self, mx: u64, my: u64) -> bool {
        mx >= self.x && mx < self.x + self.w && my >= self.y && my < self.y + self.h
    }
    /// A `w`×`h` rectangle in the middle, no larger than this one.
    pub fn centered(&self, w: u64, h: u64) -> Rect {
        let (w, h) = (w.min(self.w), h.min(self.h));
        Rect::new(self.x + (self.w - w) / 2, self.y + (self.h - h) / 2, w, h)
    }
}

pub fn fill(g: &Graphics, r: Rect, color: u32) { g.fill_rect(r.x, r.y, r.w, r.h, color); }

pub fn smooth(g: &Graphics, r: Rect, radius: u64, color: u32) {
    g.fill_smooth_rect(r.x, r.y, r.w, r.h, radius, color);
}

/// A rounded box with a one pixel border.
pub fn boxed(g: &Graphics, r: Rect, radius: u64, border: u32, color: u32) {
    smooth(g, r, radius, border);
    smooth(g, Rect::new(r.x + 1, r.y + 1, r.w.saturating_sub(2), r.h.saturating_sub(2)), radius.saturating_sub(1), color);
}

/// Something floating over the desktop: a menu, a panel, a message.
pub fn panel(g: &Graphics, r: Rect, radius: u64) {
    g.draw_soft_shadow(r.x, r.y, r.w, r.h, 26, 0x58);
    super::wallpapers::glass(g, r, radius, PANEL, 205);
    g.stroke_smooth_rect(r.x, r.y, r.w, r.h, radius, 0xFFFFFFFF, 26);
}

/// A switch, 40 by 22.
pub fn switch(g: &Graphics, x: u64, y: u64, on: bool) {
    g.fill_smooth_rect(x, y, 40, 22, 11, if on { accent() } else { BUTTON_ON });
    g.fill_smooth_rect(if on { x + 21 } else { x + 3 }, y + 3, 16, 16, 8, 0xFFFFFFFF);
}

/// A slider filling `r`, `at` of 1000 along.
pub fn slider(g: &Graphics, r: Rect, at: u64) {
    let y = r.y + r.h / 2;
    let knob = r.x + 8 + r.w.saturating_sub(16) * at.min(1000) / 1000;
    g.fill_smooth_rect(r.x, y - 3, r.w, 6, 3, BUTTON_ON);
    g.fill_smooth_rect(r.x, y - 3, knob - r.x, 6, 3, accent());
    g.fill_smooth_rect(knob - 8, y - 8, 16, 16, 8, 0xFFFFFFFF);
}

/// Where in a slider the pointer is, in thousandths.
pub fn slider_at(r: Rect, mx: u64) -> u64 {
    (mx.max(r.x + 8) - r.x - 8).min(r.w.saturating_sub(16)) * 1000 / r.w.saturating_sub(16).max(1)
}

pub use super::fonts::{fit, fit_bold};

pub fn text(g: &Graphics, r: Rect, s: &str, color: u32) {
    fonts::draw_string(g, r.x, r.y + r.h.saturating_sub(16) / 2, &fit(s, r.w), color);
}

pub fn text_centered(g: &Graphics, r: Rect, s: &str, color: u32) {
    let s = fit(s, r.w);
    let x = r.x + (r.w - fonts::get_text_width(&s).min(r.w)) / 2;
    fonts::draw_string(g, x, r.y + r.h.saturating_sub(16) / 2, &s, color);
}

#[derive(Clone, Copy, PartialEq)]
pub enum Look { Plain, Primary, Danger, Off }

pub fn button(g: &Graphics, r: Rect, label: &str, look: Look, hover: bool) {
    let (bg, fg) = match (look, hover) {
        (Look::Plain,   false) => (BUTTON, TEXT),
        (Look::Plain,   true)  => (BUTTON_ON, TEXT),
        (Look::Primary, false) => (accent(), 0xFFFFFFFF),
        (Look::Primary, true)  => (mix(accent(), 0xFFFFFFFF, 35), 0xFFFFFFFF),
        (Look::Danger,  false) => (DANGER, 0xFFFFFFFF),
        (Look::Danger,  true)  => (0xFFDE4450, 0xFFFFFFFF),
        (Look::Off,     _)     => (RAISED, FAINT),
    };
    smooth(g, r, 6, bg);
    text_centered(g, r, label, fg);
}

// ── Formatting ───────────────────────────────────────────────────────────────

pub fn size_text(n: u64) -> String {
    const UNITS: [&str; 3] = ["KB", "MB", "GB"];
    if n < 1024 { return format!("{} B", n); }
    let (mut unit, mut div) = (0, 1024u64);
    while n / div >= 1024 && unit < 2 { unit += 1; div *= 1024; }
    let tenths = n * 10 / div;
    if tenths >= 1000 { format!("{} {}", tenths / 10, UNITS[unit]) }
    else { format!("{}.{} {}", tenths / 10, tenths % 10, UNITS[unit]) }
}

pub const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June",
                                "July", "August", "September", "October", "November", "December"];

/// The year, month (1 to 12) and day that many days after 1 January 1970.
pub fn civil(days: u64) -> (u64, u64, u64) {
    // Howard Hinnant's civil_from_days.
    let z   = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp  = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + (month < 3) as u64, month, doy - (153 * mp + 2) / 5 + 1)
}

/// "26 Dec 2026 16:32", or "-" for an unknown time.
pub fn time_text(t: u32) -> String {
    if t == 0 { return String::from("-"); }
    let (year, month, day) = civil((t / 86_400) as u64);
    format!("{} {} {} {:02}:{:02}", day, &MONTHS[month as usize - 1][..3], year, t / 3600 % 24, t / 60 % 60)
}

/// What kind of file a name suggests: `(description, icon colour)`.
pub fn kind(dir: &str, e: &Entry) -> (&'static str, u32) {
    if e.is_dir { return ("Folder", 0xFF4A9BEF); }
    let ext = extension(&e.name).to_ascii_lowercase();
    match ext.as_str() {
        "txt" | "md" | "log"                                 => ("Text", 0xFF3584E4),
        "rs" | "c" | "h" | "py" | "sh" | "asm" | "js" | "html" | "css" => ("Source code", 0xFF9B59D0),
        "toml" | "conf" | "cfg" | "ini" | "json" | "yaml" | "csv"      => ("Data", 0xFF26A269),
        "pdf"                                                => ("PDF document", 0xFFC01C28),
        "odt" | "doc" | "docx" | "rtf"                       => ("Document", 0xFF1C71D8),
        "ods" | "xls" | "xlsx"                               => ("Spreadsheet", 0xFF26A269),
        "odp" | "ppt" | "pptx"                               => ("Presentation", 0xFFE66100),
        "mp4" | "mkv" | "webm" | "avi" | "mov"               => ("Video", 0xFF9141AC),
        "mp3" | "m4a" | "ogg" | "opus" | "flac" | "wav"      => ("Sound", 0xFF9141AC),
        "png" | "jpg" | "jpeg" | "bmp" | "gif" | "webp"      => ("Image", 0xFFE5A50A),
        "elf" | "bin"                                        => ("Program", 0xFFE66100),
        _ if dir == "/bin"                                   => ("Program", 0xFFE66100),
        _                                                    => ("File", 0xFF77767B),
    }
}

fn extension(name: &str) -> &str {
    match name.rfind('.') { Some(i) if i > 0 => &name[i + 1..], _ => "" }
}

/// Case-insensitive, with numbers in order: "a2" before "a10".
fn natural_cmp(a: &str, b: &str) -> core::cmp::Ordering {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let digits = |s: &[u8]| s.iter().take_while(|c| c.is_ascii_digit()).count();
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        let (na, nb) = (digits(&a[i..]), digits(&b[j..]));
        let o = if na > 0 && nb > 0 {
            let strip = |s: &[u8]| s.iter().take_while(|&&c| c == b'0').count();
            let (x, y) = (&a[i..i + na], &b[j..j + nb]);
            let (x, y) = (&x[strip(x)..], &y[strip(y)..]);
            i += na;
            j += nb;
            x.len().cmp(&y.len()).then_with(|| x.cmp(y))
        } else {
            i += 1;
            j += 1;
            a[i - 1].to_ascii_lowercase().cmp(&b[j - 1].to_ascii_lowercase())
        };
        if o.is_ne() { return o; }
    }
    (a.len() - i).cmp(&(b.len() - j)).then_with(|| a.cmp(b))
}

/// Break a long name into two lines, after a space or before the extension if
/// that fits.
fn split_label(name: &str, cols: usize) -> (String, String) {
    let len = name.chars().count();
    let at = name.chars().enumerate()
        .filter_map(|(i, c)| match c { ' ' | '-' | '_' => Some(i + 1), '.' if i > 0 => Some(i), _ => None })
        .filter(|&i| i <= cols && len - i <= cols)
        .last()
        .unwrap_or(cols);
    (name.chars().take(at).collect(), name.chars().skip(at).collect())
}

// ── Icons ────────────────────────────────────────────────────────────────────

/// An icon for `e` filling an `s`×`s` square.
pub fn draw_icon(g: &Graphics, x: u64, y: u64, s: u64, dir: &str, e: &Entry) {
    if s >= 32 && !e.is_dir && super::apps::is_picture(&e.name)
        && super::previews::draw(g, Rect::new(x, y, s, s), &fileops::join(dir, &e.name), e.size, e.mtime) { return; }
    if e.is_dir { draw_folder(g, x, y, s); } else { draw_file(g, x, y, s, kind(dir, e).1, extension(&e.name)); }
}

pub fn draw_folder(g: &Graphics, x: u64, y: u64, s: u64) {
    let r = (s / 12).max(2);
    let (top, h) = (y + s / 8, s * 3 / 4);
    g.fill_smooth_rect(x, top, s * 9 / 20, h / 2, r, 0xFF2A6DB8);
    g.fill_smooth_rect(x, top + h / 8, s, h * 7 / 8, r, 0xFF2A6DB8);
    let fy = top + h * 2 / 7;
    g.fill_smooth_rect(x, fy, s, top + h - fy, r, 0xFF57A4F5);
    if s >= 32 {
        // A soft gradient and a lit top edge on the front panel.
        let (gy, gh) = (fy + r, top + h - fy - 2 * r);
        for i in 0..gh {
            let c = mix(0xFF57A4F5, 0xFF3A86DE, (i * 255 / gh) as u32);
            g.fill_rect(x, gy + i, s, 1, c);
        }
        g.fill_smooth_rect(x, top + h - 2 * r, s, 2 * r, r, 0xFF3A86DE);
        g.fill_rect(x + r, fy, s - 2 * r, 1, 0xFF8CC4FF);
    }
}

fn draw_file(g: &Graphics, x: u64, y: u64, s: u64, color: u32, ext: &str) {
    let (w, h) = (s * 3 / 4, s);
    let x = x + (s - w) / 2;
    let fold = w / 3;
    // The page, with its top right corner turned down.
    for j in 0..h {
        g.fill_rect(x, y + j, w - fold.saturating_sub(j), 1, 0xFFE9EBEF);
        if j < fold { g.fill_rect(x + w - fold, y + j, j, 1, 0xFFB4B8C2); }
    }
    if s < 32 {
        g.fill_rect(x + 2, y + h - 6, w - 4, 3, color);
        return;
    }
    for i in 0..3 {
        g.fill_rect(x + 7, y + fold + 3 + i * 5, (w - 14) * (4 - i) / 4, 2, 0xFFC3C7D0);
    }
    let band = Rect::new(x, y + h - 22, w, 16);
    fill(g, band, color);
    let label: String = ext.chars().take(((w - 4) / CH) as usize).map(|c| c.to_ascii_uppercase()).collect();
    text_centered(g, band, &label, 0xFFFFFFFF);
}

#[derive(Clone, Copy, PartialEq)]
pub enum Glyph { Left, Right, Up, Reload, Grid, List, Search, Home, Disk, Folder, NewFolder, NewFile }

/// A 16×16 line icon.
pub fn glyph(g: &Graphics, x: u64, y: u64, which: Glyph, c: u32) {
    let f = |dx, dy, w, h| g.fill_rect(x + dx, y + dy, w, h, c);
    // A chevron two pixels thick, drawn row by row.
    match which {
        Glyph::Left  => for i in 0..5 { f(5 + i, 7 - i, 2, 1); f(5 + i, 8 + i, 2, 1); },
        Glyph::Right => for i in 0..5 { f(9 - i, 7 - i, 2, 1); f(9 - i, 8 + i, 2, 1); },
        Glyph::Up    => { for i in 0..5 { f(7 - i, 3 + i, 2, 1); f(7 + i, 3 + i, 2, 1); } f(7, 4, 2, 10); }
        Glyph::Reload => {
            f(5, 2, 5, 2); f(3, 4, 2, 2); f(2, 5, 2, 6); f(3, 10, 2, 2); f(5, 12, 6, 2);
            f(11, 10, 2, 2); f(12, 8, 2, 3); f(10, 3, 2, 2);
            for i in 0..4 { f(13 - i, 1 + i, 1, 6 - i); }
        }
        Glyph::Grid => for (a, b) in [(1, 1), (9, 1), (1, 9), (9, 9)] { f(a, b, 6, 6); },
        Glyph::List => for i in 0..3 { f(1, 2 + i * 5, 2, 2); f(5, 2 + i * 5, 10, 2); },
        Glyph::Search => {
            f(4, 1, 5, 2); f(2, 3, 2, 2); f(1, 4, 2, 5); f(2, 8, 2, 2); f(4, 10, 5, 2);
            f(9, 8, 2, 2); f(10, 4, 2, 5); f(9, 3, 2, 2);
            for i in 0..4 { f(10 + i, 10 + i, 2, 2); }
        }
        Glyph::Home => {
            for i in 0..7 { f(7 - i, 1 + i, 2 + 2 * i, 1); }
            f(3, 8, 3, 6); f(10, 8, 3, 6); f(3, 8, 10, 2);
        }
        Glyph::Disk => { f(1, 3, 14, 10); g.fill_rect(x + 3, y + 5, 10, 3, BG); g.fill_rect(x + 11, y + 10, 2, 2, BG); }
        Glyph::Folder => { f(1, 3, 6, 2); f(1, 5, 14, 9); }
        Glyph::NewFolder => { f(1, 3, 6, 2); f(1, 5, 14, 9); g.fill_rect(x + 7, y + 6, 2, 7, BAR); g.fill_rect(x + 5, y + 8, 6, 2, BAR); }
        Glyph::NewFile => { f(3, 1, 7, 14); f(10, 4, 3, 11); g.fill_rect(x + 7, y + 6, 2, 6, BAR); g.fill_rect(x + 5, y + 8, 6, 2, BAR); }
    }
}

// ── Places and the path bar ──────────────────────────────────────────────────

pub fn places() -> [(&'static str, String, Glyph); 7] {
    let own = super::fileops::own();
    [
        ("Home",      super::fileops::home(), Glyph::Home),
        // Where LibreOffice and Firefox save, once they are there.
        ("Documents", format!("{own}/Documents"), Glyph::Folder),
        ("Downloads", format!("{own}/Downloads"), Glyph::Folder),
        // And screenshots go here.
        ("Pictures",  format!("{}/Pictures", fileops::home()), Glyph::Folder),
        ("Computer",  "/".into(),     Glyph::Disk),
        ("Temporary", "/tmp".into(),  Glyph::Folder),
        ("FAT disk",  "/disk".into(), Glyph::Disk),
    ]
}

/// Draw the places list; returns what was drawn as `(area, index)`.
pub fn draw_places(g: &Graphics, area: Rect, current: &str, hover: Option<usize>, fat: bool) -> Vec<(Rect, usize)> {
    fill(g, area, PANEL);
    text(g, Rect::new(area.x + 14, area.y + 8, area.w.saturating_sub(16), 20), "Places", FAINT);
    let mut zones = Vec::new();
    let mut y = area.y + 32;
    for (i, (label, path, icon)) in places().iter().enumerate() {
        let (label, path, icon) = (*label, &path[..], *icon);
        if path == "/disk" && !fat || i > 0 && path != "/disk" && !super::fileops::is_dir(path) { continue; }
        if y + 30 > area.y + area.h { break; }
        let r = Rect::new(area.x + 6, y, area.w.saturating_sub(12), 28);
        let here = current == path;
        if here { smooth(g, r, 6, selected()); } else if hover == Some(i) { smooth(g, r, 6, HOVER); }
        glyph(g, r.x + 8, r.y + 6, icon, if here { TEXT } else { accent_light() });
        text(g, Rect::new(r.x + 34, r.y, r.w.saturating_sub(36), r.h), label, TEXT);
        zones.push((r, i));
        y += 32;
    }
    zones
}

/// The path of the first `depth` components of `path`.
pub fn path_prefix(path: &str, depth: usize) -> String {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).take(depth).collect();
    format!("/{}", parts.join("/"))
}

/// Draw `path` as clickable parts; returns `(area, depth)` for each. When it is
/// too long the start is left out.
pub fn draw_path(g: &Graphics, area: Rect, path: &str, hover: Option<usize>) -> Vec<(Rect, usize)> {
    boxed(g, area, 7, LINE, FIELD);
    let mut parts: Vec<&str> = Vec::from(["Computer"]);
    parts.extend(path.split('/').filter(|p| !p.is_empty()));
    let width = |p: &str| fonts::get_text_width(p).min(190) + 14;
    let mut first = parts.len() - 1;
    let mut used  = width(parts[first]);
    while first > 0 && used + width(parts[first - 1]) + 12 <= area.w.saturating_sub(10) {
        first -= 1;
        used += width(parts[first]) + 12;
    }
    let mut zones = Vec::new();
    let mut x = area.x + 5;
    for (depth, part) in parts.iter().enumerate().skip(first) {
        let r = Rect::new(x, area.y + 4, width(part).min((area.x + area.w).saturating_sub(x + 5)), area.h - 8);
        if hover == Some(depth) { smooth(g, r, 5, HOVER); }
        text_centered(g, r, part, if depth + 1 == parts.len() { TEXT } else { DIM });
        zones.push((r, depth));
        x += r.w;
        if depth + 1 < parts.len() { fonts::draw_string(g, x + 2, area.y + (area.h - 16) / 2, ">", FAINT); }
        x += 12;
    }
    zones
}

// ── Text field ───────────────────────────────────────────────────────────────

#[derive(Default)]
pub struct TextField {
    pub text: String,
    cursor: usize, // in characters
    /// The whole text is selected: typing replaces it.
    all: bool,
    /// Show dots: it is a password.
    pub secret: bool,
}

impl TextField {
    /// An empty field, which shows dots if what is typed is `secret`.
    pub fn new(secret: bool) -> Self { Self { secret, ..Default::default() } }

    pub fn set(&mut self, text: &str, select: bool) {
        self.text = String::from(text);
        self.cursor = text.chars().count();
        self.all = select && !text.is_empty();
    }

    fn byte(&self, at: usize) -> usize {
        self.text.char_indices().nth(at).map_or(self.text.len(), |(i, _)| i)
    }

    /// Returns whether the key was used.
    pub fn key(&mut self, ev: u16) -> bool {
        match ev {
            0x20..=0x7E => {
                if self.all { self.set("", false); }
                if self.text.len() >= 1024 { return true; }
                let at = self.byte(self.cursor);
                self.text.insert(at, ev as u8 as char);
                self.cursor += 1;
            }
            8 | 127 if self.all => self.set("", false),
            8 | 127 => if self.cursor > 0 {
                self.cursor -= 1;
                let at = self.byte(self.cursor);
                self.text.remove(at);
            },
            EVENT_DELETE if self.all => self.set("", false),
            EVENT_DELETE => {
                let at = self.byte(self.cursor);
                if at < self.text.len() { self.text.remove(at); }
            }
            EVENT_ARROW_LEFT  => self.cursor = if self.all { 0 } else { self.cursor.saturating_sub(1) },
            EVENT_ARROW_RIGHT => if !self.all { self.cursor = (self.cursor + 1).min(self.text.chars().count()); },
            1 => { self.all = !self.text.is_empty(); return true; } // Ctrl+A
            _ => return false,
        }
        self.all = false;
        true
    }

    pub fn draw(&self, g: &Graphics, r: Rect, hint: &str, focused: bool) {
        boxed(g, r, 6, if focused { accent() } else { LINE }, FIELD);
        self.draw_text(g, Rect::new(r.x + 10, r.y, r.w.saturating_sub(20), r.h), hint, focused);
    }

    /// Without a box around it.
    pub fn draw_text(&self, g: &Graphics, r: Rect, hint: &str, focused: bool) {
        let inner = r;
        let dots: String = self.text.chars().map(|_| '\u{2022}').collect();
        let all = if self.secret { &dots } else { &self.text };
        if self.text.is_empty() { text(g, Rect::new(r.x + if focused { 6 } else { 0 }, r.y, r.w, r.h), hint, FAINT); }
        // So much is left out at the start that the cursor can be seen.
        let end = all.char_indices().nth(self.cursor).map_or(all.len(), |(i, _)| i);
        let from = all[..end].char_indices().map(|c| c.0).find(|&i| fonts::get_text_width(&all[i..end]) + 4 <= inner.w).unwrap_or(end);
        let shown: String = {
            let mut width = 0;
            all[from..].chars().take_while(|c| { width = width + fonts::get_text_width(c.encode_utf8(&mut [0; 4])); width <= inner.w + 8 }).collect()
        };
        let ty = r.y + (r.h - 16) / 2;
        if self.all && focused {
            g.fill_rect(inner.x, ty, fonts::get_text_width(&shown), 16, selected());
        }
        fonts::draw_string(g, inner.x, ty, &shown, TEXT);
        if focused && !self.all {
            g.fill_rect(inner.x + fonts::get_text_width(&all[from..end]), ty - 1, 2, 18, accent());
        }
    }
}

// ── Prompt ───────────────────────────────────────────────────────────────────

/// A small box over the window asking for a name or a confirmation.
pub struct Prompt {
    pub title:   &'static str,
    pub message: String,
    /// `None` for a yes/no question.
    pub field:   Option<TextField>,
    pub ok:      &'static str,
    /// A third button, between Cancel and `ok`.
    pub other:   Option<&'static str>,
    pub danger:  bool,
    pub error:   Option<&'static str>,
    buttons: [Rect; 3], // cancel, ok, other
    hover: Option<usize>,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Answer { None, Cancel, Ok, Other }

impl Prompt {
    pub fn name(title: &'static str, initial: &str, ok: &'static str) -> Self {
        let mut field = TextField::default();
        field.set(initial, true);
        Self { title, message: String::new(), field: Some(field), ok, danger: false,
               error: None, other: None, buttons: [Rect::default(); 3], hover: None }
    }

    pub fn confirm(title: &'static str, message: String, ok: &'static str) -> Self {
        Self { title, message, field: None, ok, danger: true,
               error: None, other: None, buttons: [Rect::default(); 3], hover: None }
    }

    pub fn text(&self) -> &str { self.field.as_ref().map_or("", |f| f.text.trim()) }

    pub fn key(&mut self, ev: u16) -> Answer {
        match ev {
            0x1B    => return Answer::Cancel,
            10 | 13 => return Answer::Ok,
            _ => if let Some(f) = &mut self.field { if f.key(ev) { self.error = None; } },
        }
        Answer::None
    }

    pub fn click(&self, mx: u64, my: u64) -> Answer {
        if self.buttons[0].has(mx, my) { Answer::Cancel }
        else if self.buttons[1].has(mx, my) { Answer::Ok }
        else if self.buttons[2].has(mx, my) { Answer::Other }
        else { Answer::None }
    }

    pub fn mouse_move(&mut self, mx: u64, my: u64) -> bool {
        let h = self.buttons.iter().position(|b| b.has(mx, my));
        core::mem::replace(&mut self.hover, h) != h
    }

    pub fn draw(&mut self, g: &Graphics, area: Rect) {
        g.shade_rect(area.x, area.y, area.w, area.h, 0, 130);
        let r = area.centered(420, 168);
        g.draw_soft_shadow(r.x, r.y, r.w, r.h, 14, 0x60);
        boxed(g, r, 10, LINE, PANEL);
        let w = r.w.saturating_sub(40);
        fonts::draw_string_bold(g, r.x + 20, r.y + 18, &fit_bold(self.title, w), TEXT);
        let line = |n: u64| Rect::new(r.x + 20, r.y + 46 + n * 20, w, 20);
        if let Some(f) = &self.field {
            f.draw(g, Rect::new(r.x + 20, r.y + 48, w, 32), "Name", true);
        } else {
            // Two lines are enough for the questions asked here.
            let lines = fonts::wrap(&self.message, w);
            text(g, line(0), &lines[0], DIM);
            text(g, line(1), &lines[1..].join(" "), DIM);
        }
        if let Some(e) = self.error { text(g, Rect::new(r.x + 20, r.y + 88, w, 20), e, WARN_TEXT); }
        let by = r.y + r.h.saturating_sub(46);
        let bx = r.x + r.w.saturating_sub(120);
        let at = |n: u64| Rect::new(bx.saturating_sub(n * 110), by, 100, 30);
        self.buttons = [at(1), at(0), Rect::default()];
        if let Some(label) = self.other {
            self.buttons = [at(2), at(0), at(1)];
            button(g, at(1), label, Look::Plain, self.hover == Some(2));
        }
        button(g, self.buttons[0], "Cancel", Look::Plain, self.hover == Some(0));
        button(g, self.buttons[1], self.ok, if self.danger { Look::Danger } else { Look::Primary }, self.hover == Some(1));
    }
}

// ── Folder view ──────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq)]
pub enum Sort { Name, Size, Time }

#[derive(Clone, Copy, PartialEq)]
pub enum ViewEvent { None, Changed, Activated }

const ROW_H:    u64 = 28;
const HEADER_H: u64 = 26;
const CELL_W:   u64 = 112;
const CELL_H:   u64 = 112;
/// Wide enough that the thumb stays clear of the window's resize edge.
const BAR_W:    u64 = 18;
const DOUBLE_CLICK_TICKS: u64 = 50;

/// The contents of one folder, as icons or as a list.
pub struct DirView {
    pub path:  String,
    pub grid:  bool,
    pub error: bool,
    entries:   Vec<Entry>,
    shown:     Vec<usize>, // indices into `entries`, filtered
    filter:    String,
    /// Files whose name begins with a dot are shown too.
    pub hidden: bool,
    sort:      Sort,
    descending: bool,
    selected:  Option<usize>, // index into `shown`
    hover:     Option<usize>,
    top:       usize, // first visible row
    area:      Rect,
    drag:      Option<u64>, // where on the scrollbar thumb it was grabbed
    last_click: (usize, u64),
    changes:   u32,
}

impl DirView {
    pub fn new(path: &str, grid: bool) -> Self {
        let mut v = Self {
            path: String::from(path), grid, error: false, entries: Vec::new(), shown: Vec::new(),
            filter: String::new(), hidden: false, sort: Sort::Name, descending: false, selected: None, hover: None,
            top: 0, area: Rect::default(), drag: None, last_click: (usize::MAX, 0), changes: 0,
        };
        v.reload();
        v
    }

    pub fn go(&mut self, path: &str) {
        self.path = String::from(path);
        self.filter.clear();
        self.selected = None;
        self.top = 0;
        self.last_click = (usize::MAX, 0);
        self.reload();
    }

    pub fn reload(&mut self) {
        self.changes = fileops::change_count();
        let keep = self.selection().map(|e| e.name.clone());
        let list = fileops::list(&self.path);
        self.error = list.is_none();
        self.entries = list.unwrap_or_default();
        self.arrange();
        if let Some(name) = keep { self.select_name(&name); }
    }

    /// Reload if a file was changed since the last time.
    pub fn refresh_if_stale(&mut self) -> bool {
        if self.changes == fileops::change_count() { return false; }
        self.reload();
        true
    }

    fn arrange(&mut self) {
        let (sort, desc) = (self.sort, self.descending);
        self.entries.sort_by(|a, b| {
            let by_name = || natural_cmp(&a.name, &b.name);
            let o = match sort {
                Sort::Name => by_name(),
                Sort::Size => a.size.cmp(&b.size).then_with(by_name),
                Sort::Time => a.mtime.cmp(&b.mtime).then_with(by_name),
            };
            b.is_dir.cmp(&a.is_dir).then(if desc { o.reverse() } else { o })
        });
        let want = self.filter.to_ascii_lowercase();
        self.shown = (0..self.entries.len())
            .filter(|&i| self.entries[i].name.to_ascii_lowercase().contains(&want))
            .filter(|&i| self.hidden || want.starts_with('.') || !self.entries[i].name.starts_with('.'))
            .collect();
        self.selected = None;
        self.hover = None;
        self.top = self.top.min(self.max_top());
    }

    pub fn set_filter(&mut self, filter: &str) {
        self.filter = String::from(filter);
        self.top = 0;
        self.arrange();
    }

    pub fn toggle_hidden(&mut self) { self.hidden = !self.hidden; self.reload(); }

    pub fn toggle_grid(&mut self) {
        self.grid = !self.grid;
        self.top = 0;
        self.show_selected();
    }

    pub fn count(&self) -> usize { self.shown.len() }

    pub fn selection(&self) -> Option<&Entry> { Some(&self.entries[*self.shown.get(self.selected?)?]) }

    pub fn selected_path(&self) -> Option<String> {
        self.selection().map(|e| fileops::join(&self.path, &e.name))
    }

    pub fn deselect(&mut self) { self.selected = None; }

    pub fn select_name(&mut self, name: &str) {
        self.selected = self.shown.iter().position(|&i| self.entries[i].name == name);
        self.show_selected();
    }

    // Rows and columns

    fn cols(&self) -> usize {
        if self.grid { (self.area.w.saturating_sub(BAR_W + 8) / CELL_W).max(1) as usize } else { 1 }
    }
    fn rows(&self) -> usize { self.shown.len().div_ceil(self.cols()) }
    fn row_h(&self) -> u64 { if self.grid { CELL_H } else { ROW_H } }
    fn body(&self) -> Rect {
        let skip = if self.grid { 6 } else { HEADER_H };
        Rect::new(self.area.x, self.area.y + skip, self.area.w, self.area.h.saturating_sub(skip))
    }
    fn page(&self) -> usize { ((self.body().h / self.row_h()) as usize).max(1) }
    fn max_top(&self) -> usize { self.rows().saturating_sub(self.page()) }

    fn show_selected(&mut self) {
        if let Some(i) = self.selected {
            let row = i / self.cols();
            self.top = self.top.min(row).max((row + 1).saturating_sub(self.page()));
        }
    }

    fn item_rect(&self, i: usize) -> Option<Rect> {
        let (row, col) = (i / self.cols(), i % self.cols());
        if row < self.top || row >= self.top + self.page() { return None; }
        let b = self.body();
        let y = b.y + (row - self.top) as u64 * self.row_h();
        if y + self.row_h() > b.y + b.h { return None; }
        Some(if self.grid {
            Rect::new(b.x + 6 + col as u64 * CELL_W, y, CELL_W - 4, CELL_H - 4)
        } else {
            Rect::new(b.x + 4, y, b.w.saturating_sub(BAR_W + 8), ROW_H)
        })
    }

    fn item_at(&self, mx: u64, my: u64) -> Option<usize> {
        let first = self.top * self.cols();
        let last  = (first + self.page() * self.cols()).min(self.shown.len());
        (first..last).find(|&i| self.item_rect(i).is_some_and(|r| r.has(mx, my)))
    }

    /// The scrollbar's track and thumb, if everything doesn't fit.
    fn scrollbar(&self) -> Option<(Rect, Rect)> {
        if self.max_top() == 0 { return None; }
        let b = self.body();
        let track = Rect::new(b.x + b.w.saturating_sub(BAR_W), b.y, BAR_W, b.h);
        let h = (track.h * self.page() as u64 / self.rows() as u64).max(24).min(track.h);
        let y = track.y + (track.h - h) * self.top as u64 / self.max_top() as u64;
        Some((track, Rect::new(track.x + 3, y, 7, h)))
    }

    // Input

    pub fn click(&mut self, mx: u64, my: u64) -> ViewEvent {
        if !self.area.has(mx, my) { return ViewEvent::None; }
        if let Some((track, thumb)) = self.scrollbar() {
            if track.has(mx, my) {
                if my < thumb.y { self.top = self.top.saturating_sub(self.page()); }
                else if my >= thumb.y + thumb.h { self.top = (self.top + self.page()).min(self.max_top()); }
                else { self.drag = Some(my - thumb.y); }
                return ViewEvent::Changed;
            }
        }
        if !self.grid && my < self.area.y + HEADER_H {
            let (size_x, time_x) = self.column_x();
            let sort = if mx >= time_x { Sort::Time } else if mx >= size_x { Sort::Size } else { Sort::Name };
            self.descending = if self.sort == sort { !self.descending } else { sort != Sort::Name };
            self.sort = sort;
            let keep = self.selection().map(|e| e.name.clone());
            self.arrange();
            if let Some(n) = keep { self.select_name(&n); }
            return ViewEvent::Changed;
        }
        let hit = self.item_at(mx, my);
        self.selected = hit;
        let Some(i) = hit else { self.last_click.0 = usize::MAX; return ViewEvent::Changed };
        let now = unsafe { crate::kernel::timer::get_ticks() };
        if self.last_click.0 == i && now.saturating_sub(self.last_click.1) < DOUBLE_CLICK_TICKS {
            self.last_click.0 = usize::MAX;
            return ViewEvent::Activated;
        }
        self.last_click = (i, now);
        ViewEvent::Changed
    }

    /// Select what is under the pointer without treating it as a double click.
    pub fn select_at(&mut self, mx: u64, my: u64) { self.selected = self.item_at(mx, my); }

    /// Mouse wheel: down for positive `rows`.
    pub fn scroll(&mut self, rows: i32) {
        self.top = self.top.saturating_add_signed(rows as isize).min(self.max_top());
    }

    pub fn mouse_move(&mut self, mx: u64, my: u64, held: bool) -> bool {
        if !held { self.drag = None; }
        if let (Some(grab), Some((track, thumb))) = (self.drag, self.scrollbar()) {
            let room = (track.h - thumb.h).max(1);
            let pos  = my.saturating_sub(track.y + grab).min(room);
            let top  = ((pos * self.max_top() as u64 + room / 2) / room) as usize;
            return core::mem::replace(&mut self.top, top) != top;
        }
        let h = self.item_at(mx, my);
        core::mem::replace(&mut self.hover, h) != h
    }

    pub fn key(&mut self, ev: u16) -> ViewEvent {
        let n = self.shown.len();
        if n == 0 { return ViewEvent::None; }
        let (cols, page) = (self.cols(), self.page() * self.cols());
        let at = self.selected;
        let back = |d: usize| Some(at.map_or(0, |i| if i >= d { i - d } else if d == cols { i } else { 0 }));
        let on   = |d: usize| Some(at.map_or(0, |i| if i + d < n { i + d } else if d == cols && i / cols == (n - 1) / cols { i } else { n - 1 }));
        self.selected = match ev {
            EVENT_ARROW_UP    => back(cols),
            EVENT_ARROW_DOWN  => on(cols),
            EVENT_ARROW_LEFT  if self.grid => back(1),
            EVENT_ARROW_RIGHT if self.grid => on(1),
            EVENT_PAGE_UP     => Some(at.unwrap_or(0).saturating_sub(page)),
            EVENT_PAGE_DOWN   => Some((at.unwrap_or(0) + page).min(n - 1)),
            10 | 13 => return if at.is_some() { ViewEvent::Activated } else { ViewEvent::None },
            _ => return ViewEvent::None,
        };
        self.show_selected();
        ViewEvent::Changed
    }

    // Drawing

    /// Left edges of the size and date columns. Off to the right when there is
    /// no room for them.
    fn column_x(&self) -> (u64, u64) {
        let right = self.area.x + self.area.w.saturating_sub(BAR_W + 8);
        if self.area.w >= 470 { (right - 250, right - 160) }
        else if self.area.w >= 300 { (right - 90, u64::MAX) }
        else { (u64::MAX, u64::MAX) }
    }

    pub fn draw(&mut self, g: &Graphics, area: Rect, focused: bool) {
        self.area = area;
        self.top = self.top.min(self.max_top());
        fill(g, area, BG);
        let (size_x, time_x) = self.column_x();
        if !self.grid {
            fill(g, Rect::new(area.x, area.y, area.w, HEADER_H), PANEL);
            g.fill_rect(area.x, area.y + HEADER_H - 1, area.w, 1, LINE);
            for (label, x, sort) in [("Name", area.x + 12, Sort::Name), ("Size", size_x, Sort::Size), ("Modified", time_x, Sort::Time)] {
                if x == u64::MAX { continue; }
                let on = self.sort == sort;
                fonts::draw_string(g, x, area.y + 5, label, if on { TEXT } else { DIM });
                if on {
                    let (tx, ty) = (x + fonts::get_text_width(label) + 6, area.y + 11);
                    for i in 0..4 {
                        let row = if self.descending { i } else { 3 - i };
                        g.fill_rect(tx + i, ty + row, 7 - 2 * i.min(3), 1, accent());
                    }
                }
            }
        }
        if self.shown.is_empty() {
            let msg = if self.error { "This folder can't be read" }
                      else if self.filter.is_empty() { "This folder is empty" }
                      else { "Nothing here matches your search" };
            text_centered(g, self.body(), msg, FAINT);
            return;
        }
        let first = self.top * self.cols();
        for i in first..self.shown.len() {
            let Some(r) = self.item_rect(i) else { break };
            let e = &self.entries[self.shown[i]];
            if self.selected == Some(i) { smooth(g, r, 6, if focused { selected() } else { SEL_BLUR }); }
            else if self.hover == Some(i) { smooth(g, r, 6, HOVER); }
            if self.grid {
                draw_icon(g, r.x + (r.w - 56) / 2, r.y + 8, 56, &self.path, e);
                let cols = ((r.w - 8) / CH) as usize;
                let line = |n: u64| Rect::new(r.x + 4, r.y + 70 + n * 16, r.w - 8, 16);
                if e.name.chars().count() <= cols {
                    text_centered(g, line(0), &e.name, TEXT);
                } else {
                    let (head, tail) = split_label(&e.name, cols);
                    text_centered(g, line(0), &head, TEXT);
                    text_centered(g, line(1), &tail, TEXT);
                }
            } else {
                draw_icon(g, r.x + 8, r.y + 5, 18, &self.path, e);
                let end = size_x.min(r.x + r.w);
                text(g, Rect::new(r.x + 34, r.y, end.saturating_sub(r.x + 42), r.h), &e.name, TEXT);
                if size_x != u64::MAX {
                    let s = if e.is_dir { String::from("-") } else { size_text(e.size) };
                    text(g, Rect::new(size_x, r.y, 84, r.h), &s, DIM);
                }
                if time_x != u64::MAX { text(g, Rect::new(time_x, r.y, 156, r.h), &time_text(e.mtime), DIM); }
            }
        }
        if let Some((_, thumb)) = self.scrollbar() {
            smooth(g, thumb, 3, if self.drag.is_some() { accent() } else { BUTTON_ON });
        }
    }
}
