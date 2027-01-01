//! The line that is being typed: a cursor in it, the lines from before, and names that
//! Tab completes.

use alloc::{format, string::String, vec::Vec};
use oxide_rt::ioctl::{TCSETS, TIOCGWINSZ};
use oxide_rt::{close, fchmod, getenv_bytes, ioctl, open, print_str, readdir, write, Termios, Winsize};

use crate::{has_session, next_byte, read_file, working_directory};

const KEPT: usize = 500;

pub struct Editor {
    history: Vec<String>,
    /// Where it is kept. None: not at all.
    file:    Option<String>,
    line:    Vec<char>,
    at:      usize,
    /// Letters of the prompt, and the row of the cursor below its first.
    prompt:  usize,
    row:     usize,
    session: bool,
}

pub fn variable(name: &str) -> String {
    let mut buf = [0u8; 1024];
    let n = getenv_bytes(name, &mut buf).clamp(0, 1024) as usize;
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

/// The names in a folder; those of folders end with `/`.
pub fn names(dir: &str) -> Vec<String> {
    let mut buf = alloc::vec![0u8; 256 * 1024];
    let n = readdir(dir, &mut buf).max(0) as usize;
    String::from_utf8_lossy(&buf[..n.min(buf.len())]).lines().map(String::from).collect()
}

/// As it has to be typed: blanks and the like with a `\`.
fn quoted(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if " \t'\"\\$&|;<>*?()#".contains(c) { out.push('\\'); }
        out.push(c);
    }
    out
}

pub fn history_file() -> String { format!("{}/.sh_history", variable("HOME").trim_end_matches('/')) }

impl Editor {
    pub fn new() -> Self {
        let file = history_file();
        let history: Vec<String> = read_file(&file).unwrap_or_default().lines().map(String::from).collect();
        Self { history, file: Some(file), line: Vec::new(), at: 0, prompt: 0, row: 0, session: has_session() }
    }

    /// Keep a line for later. Not one that begins with a blank.
    pub fn remember(&mut self, line: &str) {
        if line.trim().is_empty() || line.starts_with(' ') || self.history.last().is_some_and(|l| l == line) { return; }
        self.history.push(line.into());
        let many = self.history.len() > 2 * KEPT;
        if many { self.history.drain(..KEPT); }
        let Some(path) = &self.file else { return };
        const WRITE: u32 = 0x1 | 0x40; // and create
        let fd = open(path, WRITE | if many { 0x200 } else { 0x400 });
        if fd < 0 { self.file = None; return; }
        fchmod(fd, 0o600);
        let text = if many { self.history.join("\n") } else { line.into() };
        write(fd, format!("{text}\n").as_bytes());
        close(fd);
    }

    /// Who and where: `name@computer:~/folder $ `.
    fn show_prompt(&mut self) {
        let (dir, home) = (working_directory(), variable("HOME"));
        let dir = match dir.strip_prefix(&home[..]) {
            Some(rest) if home.len() > 1 && (rest.is_empty() || rest.starts_with('/')) => format!("~{rest}"),
            _ => dir,
        };
        let who = format!("{}@{}", variable("USER"), host_name());
        self.prompt = who.chars().count() + dir.chars().count() + 4;
        print_str(&match &variable("TERM")[..] {
            "" | "dumb" => format!("{who}:{dir} $ "),
            _ => format!("\x1b[1;32m{who}\x1b[0m:\x1b[1;34m{dir}\x1b[0m $ "),
        });
    }

    /// Read a line from the terminal, which has the settings `cooked`, and show what is
    /// typed. `None`: the end.
    ///
    /// Who sees the prompt may type at once, so our settings come before it.
    pub fn read(&mut self, cooked: Termios) -> Option<String> {
        const ISIG_ICANON_ECHO_IEXTEN: u32 = 0x1 | 0x2 | 0x8 | 0x8000;
        const VTIME: usize = 5;
        const VMIN:  usize = 6;
        let mut raw = cooked;
        raw.c_lflag &= !ISIG_ICANON_ECHO_IEXTEN;
        raw.c_cc[VMIN]  = 1;
        raw.c_cc[VTIME] = 0;
        ioctl(0, TCSETS, &raw const raw as u64);
        (self.at, self.row) = (0, 0);
        self.line.clear();
        self.show_prompt();
        let line = self.edit();
        ioctl(0, TCSETS, &raw const cooked as u64); // for the programs
        line
    }

    fn edit(&mut self) -> Option<String> {
        // The line of the history that is shown, and what was typed before.
        let (mut shown, mut typed) = (self.history.len(), Vec::new());
        let mut unfinished: Vec<u8> = Vec::new(); // a character of several bytes
        loop {
            let c = next_byte()?;
            match c {
                b'\n' | b'\r' => {
                    self.go(self.line.len());
                    print_str("\n");
                    return Some(self.line.iter().collect());
                }
                3 if self.session => { self.go(self.line.len()); print_str("^C\n"); return Some(String::new()); }
                4 if self.session && self.line.is_empty() => { print_str("\n"); return None; }
                1 => self.go(0),
                5 => self.go(self.line.len()),
                2 => self.go(self.at.saturating_sub(1)),
                6 => self.go(self.at + 1),
                8 | 127 => if self.at > 0 { self.cut(self.at - 1, self.at); },
                4 => self.cut(self.at, self.at + 1),
                11 => self.cut(self.at, self.line.len()),
                21 => self.cut(0, self.at),
                23 => {
                    let blank = |i: usize| self.line[i - 1] == ' ';
                    let mut from = self.at;
                    while from > 0 && blank(from) { from -= 1; }
                    while from > 0 && !blank(from) { from -= 1; }
                    self.cut(from, self.at);
                }
                12 => { print_str("\x1b[H\x1b[2J"); self.row = 0; self.show_prompt(); self.show(); }
                9 => self.complete(),
                0x1b => match key()? {
                    (b'A' | b'B', _) if self.history.is_empty() => {}
                    (k @ (b'A' | b'B'), _) => {
                        let next = if k == b'A' { shown.saturating_sub(1) } else { (shown + 1).min(self.history.len()) };
                        if next == shown { continue; }
                        if shown == self.history.len() { typed = core::mem::take(&mut self.line); }
                        shown = next;
                        self.line = self.history.get(next).map_or_else(|| typed.clone(), |l| l.chars().collect());
                        self.go_silently(self.line.len());
                    }
                    (b'C', 5) | (b'f', _) => { let to = (self.at..self.line.len()).find(|&i| i > self.at && self.line[i] == ' ').unwrap_or(self.line.len()); self.go(to); }
                    (b'D', 5) | (b'b', _) => { let to = (1..self.at.max(1)).rev().find(|&i| self.line[i - 1] == ' ' && self.line[i] != ' ').unwrap_or(0); self.go(to); }
                    (b'C', _) => self.go(self.at + 1),
                    (b'D', _) => self.go(self.at.saturating_sub(1)),
                    (b'H', _) | (b'~', 1 | 7) => self.go(0),
                    (b'F', _) | (b'~', 4 | 8) => self.go(self.line.len()),
                    (b'~', 3) => self.cut(self.at, self.at + 1),
                    _ => {}
                },
                c if c >= 32 => {
                    unfinished.push(c);
                    match core::str::from_utf8(&unfinished) {
                        Ok(s) => { let s = String::from(s); unfinished.clear(); self.insert(&s); }
                        Err(e) => if e.error_len().is_some() { unfinished.clear(); },
                    }
                }
                _ => {}
            }
        }
    }

    fn cut(&mut self, from: usize, to: usize) {
        let to = to.min(self.line.len());
        if from >= to { return; }
        let last = to == self.line.len() && to - from == 1 && self.at == to;
        self.line.drain(from..to);
        // The usual case without drawing the line again, so that it works on any terminal.
        if last && (self.prompt + to) % self.columns() != 0 { self.at = from; print_str("\x08 \x08"); return; }
        self.go_silently(from);
    }

    fn insert(&mut self, text: &str) {
        let end = self.at == self.line.len();
        for c in text.chars() { self.line.insert(self.at, c); self.at += 1; }
        if !end { return self.show(); }
        print_str(text);
        let (all, columns) = (self.prompt + self.at, self.columns());
        // The cursor waits behind the last column until there is more.
        if self.session && all % columns == 0 { print_str(" \r"); }
        self.row = all / columns;
    }

    fn columns(&self) -> usize {
        let mut size = Winsize { ws_row: 0, ws_col: 0, ws_xpixel: 0, ws_ypixel: 0 };
        ioctl(0, TIOCGWINSZ, &raw mut size as u64);
        if size.ws_col == 0 { 80 } else { size.ws_col as usize }
    }

    fn go(&mut self, to: usize) {
        let to = to.min(self.line.len());
        if to != self.at { self.go_silently(to); }
    }

    fn go_silently(&mut self, to: usize) { self.at = to; self.show(); }

    /// Draw the line again behind the prompt, and put the cursor where it belongs.
    fn show(&mut self) {
        let columns = self.columns();
        let text: String = self.line.iter().collect();
        let (end, at) = (self.prompt + self.line.len(), self.prompt + self.at);
        let mut out = String::new();
        let up = |n: usize| if n > 0 { format!("\x1b[{n}A") } else { String::new() };
        out += &up(self.row);
        out += &format!("\r\x1b[{}C\x1b[J{text}", self.prompt % columns);
        if end % columns == 0 { out += " \r"; }
        self.row = at / columns;
        out += &up(end / columns - self.row);
        out.push('\r');
        if at % columns > 0 { out += &format!("\x1b[{}C", at % columns); }
        print_str(&out);
    }

    // ── Tab ─────────────────────────────────────────────────────────────────

    fn complete(&mut self) {
        // The word before the cursor, as it is meant.
        let (mut from, mut word, mut i) = (0, String::new(), 0);
        while i < self.at {
            match self.line[i] {
                '\\' if i + 1 < self.at => { i += 1; word.push(self.line[i]); }
                c if " |;&<>".contains(c) => { from = i + 1; word.clear(); }
                c => word.push(c),
            }
            i += 1;
        }
        let first = self.line[..from].iter().rev().find(|c| **c != ' ').is_none_or(|c| "|;&".contains(*c));
        let (dir, start) = match word.rfind('/') { Some(i) => word.split_at(i + 1), None => ("", &word[..]) };
        let mut found: Vec<String> = if first && dir.is_empty() {
            let path = variable("PATH");
            crate::BUILT_IN.iter().map(|n| String::from(*n)).chain(read_file("/proc/programs").unwrap_or_default().lines().map(String::from))
                .chain(path.split(':').flat_map(names).filter(|n| !n.ends_with('/'))).collect()
        } else {
            let place = if let Some(rest) = dir.strip_prefix("~/") { format!("{}/{rest}", variable("HOME")) } else if dir.is_empty() { working_directory() } else { dir.into() };
            names(&place)
        };
        found.retain(|n| n.starts_with(start) && (!n.starts_with('.') || start.starts_with('.')));
        found.sort_unstable();
        found.dedup();
        let Some(one) = found.first() else { return };
        // As far as they are the same
        let same = found.iter().fold(one.len(), |len, n| one.char_indices().zip(n.chars()).take_while(|((_, a), b)| a == b).last().map_or(0, |((i, a), _)| i + a.len_utf8()).min(len));
        let more = quoted(&one[start.len().min(same)..same]);
        if !more.is_empty() || found.len() == 1 {
            let space = if found.len() == 1 && !one.ends_with('/') { " " } else { "" };
            return self.insert(&format!("{more}{space}"));
        }
        // Show what there is.
        let at = self.at;
        self.go(self.line.len());
        let wide = found.iter().map(|n| n.chars().count()).max().unwrap_or(0) + 2;
        let many = (self.columns() / wide).max(1);
        let rows = found.len().div_ceil(many);
        let mut out = String::from("\n");
        if found.len() > 200 { out += &format!("{} names begin so\n", found.len()); }
        else { for r in 0..rows {
            let row: Vec<String> = found.iter().skip(r).step_by(rows).map(|n| format!("{n:wide$}")).collect();
            out += row.concat().trim_end();
            out.push('\n');
        } }
        print_str(&out);
        self.row = 0;
        self.show_prompt();
        self.go_silently(at);
    }
}

/// The rest of a key that began with Escape: its last letter, and its number (the last, if
/// there are two: that is for Ctrl and the like).
fn key() -> Option<(u8, u32)> {
    let c = next_byte()?;
    if c != b'[' && c != b'O' { return Some((c, 0)); }
    let mut number = 0;
    loop {
        match next_byte()? {
            c @ b'0'..=b'9' => number = number * 10 + (c - b'0') as u32,
            b';' => number = 0,
            c @ 0x40..=0x7E => return Some((c, number)),
            _ => {}
        }
    }
}

fn host_name() -> String {
    let mut buf = [0u8; 390];
    unsafe { oxide_rt::linux_call(63, [buf.as_mut_ptr() as u64, 0, 0, 0, 0, 0]); }
    String::from_utf8_lossy(buf[65..130].split(|b| *b == 0).next().unwrap_or(&[])).into_owned()
}
