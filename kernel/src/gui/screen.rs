//! What a terminal shows: lines of letters with colours, and a cursor. `feed` takes what
//! programs write, with the control sequences of xterm (`TERM=xterm-256color`), so that
//! editors, `htop` and the like can use the whole window.

extern crate alloc;
use alloc::{boxed::Box, format, string::String, vec::Vec};

/// Lines that are kept, with those on the screen.
const LIMIT: usize = 2000;

pub const FG: u32 = 0xFFE4E4E8;
pub const BG: u32 = 0xFF161618;

/// The first 16 colours: as letters, in tones that are easy to read on `BG`.
const COLORS: [u32; 16] = [
    0xFF4A4A52, 0xFFF0625D, 0xFF6FD08C, 0xFFE8C15A, 0xFF6FB6E8, 0xFFC792EA, 0xFF5CCFE6, 0xFFDCDCE0,
    0xFF7C7C86, 0xFFFF7B72, 0xFF8CE8A6, 0xFFFFD866, 0xFF8AC8FF, 0xFFDDB0FF, 0xFF86E8F5, 0xFFFFFFFF,
];

/// One place on the screen. Colour 0 is the usual one.
#[derive(Clone, Copy, PartialEq)]
pub struct Cell { pub c: char, pub fg: u32, pub bg: u32, pub under: bool }

const EMPTY: Cell = Cell { c: ' ', fg: 0, bg: 0, under: false };
/// Behind a letter that takes two places.
const SECOND: char = '\0';

pub type Line = Vec<Cell>;

/// How what comes next is written.
#[derive(Clone, Copy, Default)]
struct Pen { fg: u32, bg: u32, bold: bool, dim: bool, reverse: bool, under: bool, hidden: bool }

/// The usual screen, while a program has the other one.
struct Kept { lines: Vec<Line>, top: usize, x: usize, y: usize, rows: usize, pen: Pen }

pub struct Screen {
    /// Those that were scrolled off, and from `top` on those of the screen, as far as
    /// something is on them.
    pub lines: Vec<Line>,
    /// So many lines were dropped at the front. `dropped` + index stays the same for a line.
    pub dropped: usize,
    pub top: usize,
    pub cols: usize,
    pub rows: usize,
    pub x: usize, // may be `cols`: the next letter begins a line
    pub y: usize,
    pen: Pen,
    saved: (usize, usize, Pen),
    /// The first and last line that scroll.
    region: (usize, usize),
    other: Option<Box<Kept>>,
    /// The start of a character or control sequence whose rest is yet to come.
    pending: Vec<u8>,
    last: char,
    /// Letters stand for lines and corners.
    drawing: bool,
    wraps: bool,
    pub cursor: bool,
    /// The program wants other codes for the arrow keys.
    pub app_keys: bool,
    /// And to know what is pasted.
    pub marks_paste: bool,
    /// What the program asked for, to be sent as if it was typed.
    pub answers: Vec<u8>,
}

fn blend(a: u32, b: u32) -> u32 { 0xFF00_0000 | ((a & 0xFEFEFE) >> 1) + ((b & 0xFEFEFE) >> 1) }

/// The colour with this number of the 256.
fn color(n: u32) -> u32 {
    let rgb = |r: u32, g: u32, b: u32| 0xFF00_0000 | r << 16 | g << 8 | b;
    match n {
        0..=15 => COLORS[n as usize],
        16..=231 => { let n = n - 16; let v = |k: u32| if k == 0 { 0 } else { 55 + 40 * k }; rgb(v(n / 36), v(n / 6 % 6), v(n % 6)) }
        _ => { let v = 8 + 10 * (n.min(255) - 232); rgb(v, v, v) }
    }
}

/// How many places it takes.
fn width(c: char) -> usize {
    match c as u32 {
        0x300..=0x36F | 0x200B..=0x200F | 0xFE00..=0xFE0F => 0,
        0x1100..=0x115F | 0x2E80..=0xA4CF | 0xAC00..=0xD7A3 | 0xF900..=0xFAFF | 0xFE30..=0xFE6F | 0xFF00..=0xFF60
            | 0x1F300..=0x1F64F | 0x1F680..=0x1F6FF | 0x1F900..=0x1FAFF => 2,
        _ => 1,
    }
}

impl Screen {
    pub fn new(cols: usize, rows: usize) -> Self {
        Self {
            lines: Vec::new(), dropped: 0, top: 0, cols, rows, x: 0, y: 0, pen: Pen::default(), saved: (0, 0, Pen::default()),
            region: (0, rows - 1), other: None, pending: Vec::new(), last: ' ', drawing: false, wraps: true,
            cursor: true, app_keys: false, marks_paste: false, answers: Vec::new(),
        }
    }

    /// Whether a program has the screen for itself.
    pub fn is_other(&self) -> bool { self.other.is_some() }

    pub fn resize(&mut self, cols: usize, rows: usize) {
        if rows < self.rows {
            // What is above the cursor's line goes, so that this one stays in sight.
            let gone = (self.y + 1).saturating_sub(rows);
            if self.other.is_some() { self.lines.drain(..gone.min(self.lines.len())); } else { self.top += gone; }
            self.y -= gone;
            self.lines.truncate(self.top + rows);
        } else if self.other.is_none() {
            let back = (rows - self.rows).min(self.top);
            self.top -= back;
            self.y += back;
        }
        (self.cols, self.rows) = (cols, rows);
        self.x = self.x.min(cols);
        self.region = (0, rows - 1);
    }

    fn line(&mut self, y: usize) -> &mut Line {
        let at = self.top + y;
        if self.lines.len() <= at { self.lines.resize(at + 1, Vec::new()); }
        &mut self.lines[at]
    }

    /// What is left where something was erased.
    fn blank(&self) -> Cell { Cell { bg: if self.pen.reverse { 0 } else { self.pen.bg }, ..EMPTY } }
    fn blank_line(&self) -> Line { let b = self.blank(); if b.bg == 0 { Vec::new() } else { alloc::vec![b; self.cols] } }

    fn put(&mut self, c: char) {
        let c = if self.drawing { drawn(c) } else { c };
        let wide = width(c);
        if wide == 0 { return; }
        if self.x + wide > self.cols {
            if self.wraps { self.x = 0; self.down(); } else { self.x = self.cols - wide; }
        }
        let p = self.pen;
        let (mut fg, mut bg) = (p.fg, p.bg);
        if p.bold && let Some(i) = COLORS[..8].iter().position(|c| *c == fg) { fg = COLORS[i + 8]; }
        if p.bold && fg == 0 { fg = 0xFFFFFFFF; }
        if p.reverse { (fg, bg) = (if bg == 0 { BG } else { bg }, if fg == 0 { FG } else { fg }); }
        if p.dim { fg = blend(if fg == 0 { FG } else { fg }, if bg == 0 { BG } else { bg }); }
        if p.hidden { fg = if bg == 0 { BG } else { bg }; }
        let (x, y) = (self.x, self.y);
        let line = self.line(y);
        if line.len() < x + wide { line.resize(x + wide, EMPTY); }
        line[x] = Cell { c, fg, bg, under: p.under };
        if wide == 2 { line[x + 1] = Cell { c: SECOND, fg, bg, under: p.under }; }
        self.x += wide;
        self.last = c;
    }

    /// The cursor goes one line down; at the end of what scrolls, that does.
    fn down(&mut self) {
        if self.y == self.region.1 { self.scroll_up(1); } else if self.y + 1 < self.rows { self.y += 1; }
    }

    fn scroll_up(&mut self, n: usize) {
        let (first, last) = self.region;
        let n = n.min(last - first + 1);
        if first == 0 && last == self.rows - 1 && self.other.is_none() {
            // What goes off at the top is kept.
            self.line(last);
            self.top += n;
            if self.pen.bg != 0 { for y in self.rows - n..self.rows { let b = self.blank_line(); *self.line(y) = b; } }
            let many = self.lines.len().saturating_sub(LIMIT).min(self.top);
            if many >= 100 {
                self.lines.drain(..many);
                self.top -= many;
                self.dropped += many;
            }
            return;
        }
        self.line(last);
        for _ in 0..n { self.lines.remove(self.top + first); let b = self.blank_line(); self.lines.insert(self.top + last, b); }
    }

    fn scroll_down(&mut self, n: usize) {
        let (first, last) = self.region;
        self.line(last);
        for _ in 0..n.min(last - first + 1) { self.lines.remove(self.top + last); let b = self.blank_line(); self.lines.insert(self.top + first, b); }
    }

    fn erase_line(&mut self, how: usize) {
        let (x, y, cols, blank) = (self.x.min(self.cols - 1), self.y, self.cols, self.blank());
        let line = self.line(y);
        let (from, to) = match how { 0 => (x, cols), 1 => (0, x + 1), _ => (0, cols) };
        if to == cols { line.truncate(from); }
        if blank.bg != 0 || to != cols {
            if line.len() < to { line.resize(to, EMPTY); }
            line[from..to].fill(blank);
        }
    }

    fn erase_screen(&mut self, how: usize) {
        let blank = self.blank_line();
        let (from, to) = match how {
            0 => { self.erase_line(0); (self.y + 1, self.rows) }
            1 => { self.erase_line(1); (0, self.y) }
            2 => (0, self.rows),
            _ => {
                self.lines.drain(..self.top);
                self.dropped += self.top;
                self.top = 0;
                return;
            }
        };
        if to == self.rows && blank.is_empty() { self.lines.truncate(self.top + from); return; }
        for y in from..to { *self.line(y) = blank.clone(); }
    }

    fn use_other(&mut self, on: bool) {
        if on && self.other.is_none() {
            let kept = Kept { lines: core::mem::take(&mut self.lines), top: self.top, x: self.x, y: self.y, rows: self.rows, pen: self.pen };
            self.dropped += kept.lines.len(); // so that a selection is not for these
            self.other = Some(Box::new(kept));
            self.top = 0;
            self.region = (0, self.rows - 1);
        } else if !on && let Some(kept) = self.other.take() {
            let (cols, rows) = (self.cols, self.rows);
            self.dropped -= kept.lines.len();
            (self.lines, self.top, self.x, self.y, self.rows, self.pen) = (kept.lines, kept.top, kept.x, kept.y, kept.rows, kept.pen);
            self.resize(cols, rows);
        }
    }

    /// A program ended, and the shell goes on: undo what it may have left behind.
    pub fn calm(&mut self) {
        self.use_other(false);
        self.pen = Pen::default();
        self.region = (0, self.rows - 1);
        (self.cursor, self.app_keys, self.marks_paste, self.drawing, self.wraps) = (true, false, false, false, true);
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        let mut data = core::mem::take(&mut self.pending);
        data.extend_from_slice(bytes);
        let mut at = 0;
        while at < data.len() {
            let rest = &data[at..];
            let Some(len) = length(rest).filter(|n| *n <= rest.len()) else {
                // One that never ends is not worth waiting for.
                if rest.len() < 4096 { self.pending = rest.to_vec(); }
                break;
            };
            match rest[0] {
                0x1b => self.escape(&rest[1..len]),
                b'\n' | 0x0B | 0x0C => self.down(),
                b'\r' => self.x = 0,
                8 => self.x = self.x.min(self.cols - 1).saturating_sub(1),
                b'\t' => self.x = ((self.x / 8 + 1) * 8).min(self.cols - 1),
                14 => self.drawing = true,
                15 => self.drawing = false,
                0..=0x1f | 0x7f => {}
                _ => self.put(core::str::from_utf8(&rest[..len]).ok().and_then(|s| s.chars().next()).unwrap_or('\u{FFFD}')),
            }
            at += len;
        }
    }

    fn escape(&mut self, s: &[u8]) {
        match s {
            [b'[', body @ .., end] => self.control(body, *end),
            b"7" => self.saved = (self.x, self.y, self.pen),
            b"8" => self.restore(),
            b"D" => self.down(),
            b"E" => { self.x = 0; self.down(); }
            b"M" => if self.y == self.region.0 { self.scroll_down(1); } else { self.y = self.y.saturating_sub(1); },
            b"c" => { self.calm(); self.erase_screen(2); (self.x, self.y) = (0, 0); }
            b"(0" => self.drawing = true,
            b"(B" => self.drawing = false,
            _ => {}
        }
    }

    fn restore(&mut self) {
        (self.x, self.y, self.pen) = self.saved;
        (self.x, self.y) = (self.x.min(self.cols), self.y.min(self.rows - 1));
    }

    fn control(&mut self, body: &[u8], end: u8) {
        let (mark, body) = match body.first() { Some(m @ b'<'..=b'?') => (*m, &body[1..]), _ => (0, body) };
        let p: Vec<usize> = body.split(|b| matches!(b, b';' | b':'))
            .map(|n| n.iter().filter(|b| b.is_ascii_digit()).fold(0usize, |v, b| (v * 10 + (b - b'0') as usize).min(65_535))).collect();
        let given = |i: usize| p.get(i).copied().unwrap_or(0);
        let n = given(0).max(1);
        let (cols, rows) = (self.cols, self.rows);
        if mark != 0 {
            match (mark, end) {
                (b'?', b'h' | b'l') => for m in &p { self.mode(*m, end == b'h'); },
                (b'>', b'c') => self.answers.extend(b"\x1b[>0;0;0c"),
                _ => {}
            }
            return;
        }
        if body.iter().any(|b| (0x20..0x30).contains(b)) { return; } // the cursor's shape and the like
        match end {
            b'A' => self.y = self.y.saturating_sub(n).max(if self.y >= self.region.0 { self.region.0 } else { 0 }),
            b'B' | b'e' => self.y = (self.y + n).min(if self.y <= self.region.1 { self.region.1 } else { rows - 1 }),
            b'C' | b'a' => self.x = (self.x + n).min(cols - 1),
            b'D' => self.x = self.x.min(cols - 1).saturating_sub(n),
            b'E' => { self.x = 0; self.y = (self.y + n).min(rows - 1); }
            b'F' => { self.x = 0; self.y = self.y.saturating_sub(n); }
            b'G' | b'`' => self.x = (n - 1).min(cols - 1),
            b'd' => self.y = (n - 1).min(rows - 1),
            b'H' | b'f' => (self.y, self.x) = ((n - 1).min(rows - 1), (given(1).max(1) - 1).min(cols - 1)),
            b'J' => self.erase_screen(given(0)),
            b'K' => self.erase_line(given(0)),
            b'S' => self.scroll_up(n),
            b'T' => self.scroll_down(n),
            b'L' | b'M' if (self.region.0..=self.region.1).contains(&self.y) => {
                let before = core::mem::replace(&mut self.region.0, self.y);
                // Not into the lines that were scrolled off: the region begins at the cursor.
                if end == b'L' { self.scroll_down(n); } else {
                    let (first, last) = self.region;
                    self.line(last);
                    for _ in 0..n.min(last - first + 1) { self.lines.remove(self.top + first); let b = self.blank_line(); self.lines.insert(self.top + last, b); }
                }
                self.region.0 = before;
                self.x = 0;
            }
            b'@' | b'P' | b'X' => {
                let (x, y, blank) = (self.x.min(cols - 1), self.y, self.blank());
                let n = n.min(cols - x);
                let line = self.line(y);
                match end {
                    b'P' => { line.drain(x.min(line.len())..(x + n).min(line.len())); }
                    b'@' => if line.len() > x { line.splice(x..x, core::iter::repeat_n(blank, n)); line.truncate(cols); },
                    _ => { if line.len() < x + n { line.resize(x + n, EMPTY); } line[x..x + n].fill(blank); }
                }
            }
            b'b' => for _ in 0..n.min(cols * rows) { self.put(self.last); },
            b'm' => self.paint(&p),
            b'r' => {
                let (first, last) = (n - 1, if given(1) == 0 { rows } else { given(1) }.min(rows) - 1);
                if first < last { self.region = (first, last); (self.x, self.y) = (0, 0); }
            }
            b's' => self.saved = (self.x, self.y, self.pen),
            b'u' => self.restore(),
            b'n' if given(0) == 6 => { let a = format!("\x1b[{};{}R", self.y + 1, self.x.min(cols - 1) + 1); self.answers.extend(a.bytes()); }
            b'n' if given(0) == 5 => self.answers.extend(b"\x1b[0n"),
            b'c' => self.answers.extend(b"\x1b[?62;22c"),
            b't' if given(0) == 18 => { let a = format!("\x1b[8;{rows};{cols}t"); self.answers.extend(a.bytes()); }
            _ => {}
        }
    }

    fn mode(&mut self, n: usize, on: bool) {
        match n {
            1 => self.app_keys = on,
            7 => self.wraps = on,
            25 => self.cursor = on,
            47 | 1047 => self.use_other(on),
            1048 => if on { self.saved = (self.x, self.y, self.pen) } else { self.restore() },
            1049 => { self.use_other(on); if on { self.erase_screen(2); } }
            2004 => self.marks_paste = on,
            _ => {}
        }
    }

    /// Colours and the like: `ESC [ ... m`.
    fn paint(&mut self, p: &[usize]) {
        let mut i = 0;
        // 5;N is one of 256 colours, 2;R;G;B any.
        let long = |i: &mut usize| -> u32 {
            let at = |k: usize| p.get(*i + k).copied().unwrap_or(0) as u32 & 0xFF;
            let (c, used) = match at(1) { 5 => (color(at(2)), 2), 2 => (0xFF00_0000 | at(2) << 16 | at(3) << 8 | at(4), 4), _ => (0, 0) };
            *i += used;
            c
        };
        while i < p.len() {
            let pen = &mut self.pen;
            match p[i] {
                0 => *pen = Pen::default(),
                1 => pen.bold = true,
                2 => pen.dim = true,
                4 => pen.under = true,
                7 => pen.reverse = true,
                8 => pen.hidden = true,
                21 | 22 => (pen.bold, pen.dim) = (false, false),
                24 => pen.under = false,
                27 => pen.reverse = false,
                28 => pen.hidden = false,
                n @ 30..=37 => pen.fg = color(n as u32 - 30),
                38 => pen.fg = long(&mut i),
                39 => pen.fg = 0,
                n @ 40..=47 => pen.bg = color(n as u32 - 40),
                48 => pen.bg = long(&mut i),
                49 => pen.bg = 0,
                n @ 90..=97 => pen.fg = color(n as u32 - 82),
                n @ 100..=107 => pen.bg = color(n as u32 - 92),
                _ => {}
            }
            i += 1;
        }
    }
}

pub fn text(line: &[Cell]) -> String { line.iter().map(|c| c.c).filter(|c| *c != SECOND).collect() }

/// The length of the character or control sequence that `s` begins with. `None`: its end
/// is not there yet.
fn length(s: &[u8]) -> Option<usize> {
    match s[0] {
        0x1b => match *s.get(1)? {
            b'[' => s[2..].iter().position(|b| (0x40..=0x7e).contains(b)).map(|n| n + 3),
            // Window titles and the like, up to BEL or ESC \
            b']' | b'P' | b'^' | b'_' | b'X' => s.iter().position(|b| *b == 7).map(|n| n + 1)
                .into_iter().chain(s[1..].windows(2).position(|w| w == b"\x1b\\").map(|n| n + 3)).min(),
            b' '..=b'/' => Some(3),
            _ => Some(2),
        },
        0xc2..=0xdf => Some(2),
        0xe0..=0xef => Some(3),
        0xf0..=0xf4 => Some(4),
        _ => Some(1),
    }
}

/// What a letter stands for in the set of lines and corners.
fn drawn(c: char) -> char {
    match c {
        'j' => '┘', 'k' => '┐', 'l' => '┌', 'm' => '└', 'n' => '┼', 'q' => '─', 't' => '├', 'u' => '┤', 'v' => '┴', 'w' => '┬', 'x' => '│',
        'a' => '▒', '`' => '◆', 'f' => '°', 'g' => '±', '~' => '·', '0' => '█', 'y' => '≤', 'z' => '≥', _ => c,
    }
}

/// Lines and blocks that must meet those next to them: which ways a line goes from the
/// middle, as bits for up, down, left and right.
pub fn lines_of(c: char) -> Option<u8> {
    Some(match c {
        '─' | '━' | '═' | '╌' | '┄' | '┈' => 0b1100, '│' | '┃' | '║' | '╎' | '┆' | '┊' => 0b0011,
        '┌' | '╭' | '┏' | '╔' => 0b1010, '┐' | '╮' | '┓' | '╗' => 0b0110,
        '└' | '╰' | '┗' | '╚' => 0b1001, '┘' | '╯' | '┛' | '╝' => 0b0101,
        '├' | '┣' | '╠' => 0b1011, '┤' | '┫' | '╣' => 0b0111, '┬' | '┳' | '╦' => 0b1110, '┴' | '┻' | '╩' => 0b1101,
        '┼' | '╋' | '╬' => 0b1111, '╴' => 0b0100, '╶' => 0b1000, '╵' => 0b0001, '╷' => 0b0010,
        _ => return None,
    })
}
