//! The Terminal: a window with a pseudo-terminal, and a shell in it. What programs write is
//! put on a `Screen`; what is typed goes to the pseudo-terminal, which handles lines,
//! Ctrl+C and Ctrl+Z like any other (`ipc/pty.rs`).
//!
//! This is also where the keys for all windows of the desktop itself wait.

extern crate alloc;
use alloc::{string::String, vec::Vec};

use super::file_view::Rect;
use super::graphics::Graphics;
use super::screen::{lines_of, text, Cell, Screen, BG, FG};
use super::theme::{self, TITLE_H};
use super::window_manager::WindowManager;
use super::{clipboard, fonts};
use crate::kernel::serial::SERIAL_PORT;
use crate::kernel::scheduler::{self, Pid};
use crate::kernel::{keyboard, programs, pty};

// ── Keys ─────────────────────────────────────────────────────────────────────

pub const EVENT_ARROW_UP:    u16 = 0x100;
pub const EVENT_ARROW_DOWN:  u16 = 0x101;
pub const EVENT_ARROW_LEFT:  u16 = 0x102;
pub const EVENT_ARROW_RIGHT: u16 = 0x103;
pub const EVENT_PAGE_UP:     u16 = 0x104;
pub const EVENT_PAGE_DOWN:   u16 = 0x105;
pub const EVENT_DELETE:      u16 = 0x106;
// With Shift: Notepad selects text so.
pub const EVENT_SHIFT_UP:    u16 = 0x108;
pub const EVENT_SHIFT_DOWN:  u16 = 0x109;
pub const EVENT_SHIFT_LEFT:  u16 = 0x10A;
pub const EVENT_SHIFT_RIGHT: u16 = 0x10B;
// Ctrl+Shift+C and V: without Shift, Ctrl+C is for the program.
pub const EVENT_COPY:  u16 = 0x110;
pub const EVENT_PASTE: u16 = 0x111;
pub const EVENT_SELECT_ALL: u16 = 0x112;
const EVENT_HOME:   u16 = 0x113;
const EVENT_END:    u16 = 0x114;
const EVENT_INSERT: u16 = 0x115;
/// And the number of the function key.
const EVENT_FUNCTION: u16 = 0x120;

const QUEUE: usize = 256;
/// The keyboard's interrupt puts them in.
static mut KEYS: ([u16; QUEUE], usize, usize) = ([0; QUEUE], 0, 0);

fn with_keys<T>(f: impl FnOnce(&mut ([u16; QUEUE], usize, usize)) -> T) -> T {
    let before = crate::kernel::cpu::irq_save();
    let result = f(unsafe { &mut *(&raw mut KEYS) });
    crate::kernel::cpu::irq_restore(before);
    result
}

/// As if this key was pressed, for the window in front.
pub fn press(event: u16) {
    with_keys(|(keys, from, to)| {
        let next = (*to + 1) % QUEUE;
        if next != *from { keys[*to] = event; *to = next; }
    })
}

/// The next key that was pressed: a character, or one of the above.
pub fn pop_key_event() -> Option<u16> {
    with_keys(|(keys, from, to)| {
        if from == to { return None; }
        let event = keys[*from];
        *from = (*from + 1) % QUEUE;
        Some(event)
    })
}

unsafe fn key_pressed(ch: u8) {
    let both = unsafe { keyboard::is_ctrl_pressed() && keyboard::is_shift_pressed() };
    press(match ch { 3 if both => EVENT_COPY, 0x16 if both => EVENT_PASTE, _ => ch as u16 });
}

unsafe fn other_key_pressed(key: keyboard::ArrowKey) {
    use keyboard::ArrowKey::*;
    let shift = unsafe { keyboard::is_shift_pressed() };
    press(match key {
        Up       => if shift { EVENT_SHIFT_UP    } else { EVENT_ARROW_UP    },
        Down     => if shift { EVENT_SHIFT_DOWN  } else { EVENT_ARROW_DOWN  },
        Left     => if shift { EVENT_SHIFT_LEFT  } else { EVENT_ARROW_LEFT  },
        Right    => if shift { EVENT_SHIFT_RIGHT } else { EVENT_ARROW_RIGHT },
        PageUp   => EVENT_PAGE_UP,
        PageDown => EVENT_PAGE_DOWN,
        Delete   => EVENT_DELETE,
        Home     => EVENT_HOME,
        End      => EVENT_END,
        Insert   => EVENT_INSERT,
        Function(n) => EVENT_FUNCTION + n as u16,
    });
}

pub unsafe fn install_input_hooks() {
    unsafe {
        keyboard::register_key_callback(key_pressed);
        keyboard::register_arrow_key_callback(other_key_pressed);
    }
}

/// What a terminal sends for a key. `app`: the program asked for other codes for arrows.
fn code(event: u16, app: bool) -> Option<&'static [u8]> {
    let arrow = |plain, other| if app { other } else { plain };
    Some(match event {
        EVENT_ARROW_UP    => arrow(&b"\x1b[A"[..], &b"\x1bOA"[..]),
        EVENT_ARROW_DOWN  => arrow(b"\x1b[B", b"\x1bOB"),
        EVENT_ARROW_RIGHT => arrow(b"\x1b[C", b"\x1bOC"),
        EVENT_ARROW_LEFT  => arrow(b"\x1b[D", b"\x1bOD"),
        EVENT_HOME        => arrow(b"\x1b[H", b"\x1bOH"),
        EVENT_END         => arrow(b"\x1b[F", b"\x1bOF"),
        EVENT_SHIFT_UP    => b"\x1b[1;2A",
        EVENT_SHIFT_DOWN  => b"\x1b[1;2B",
        EVENT_SHIFT_RIGHT => b"\x1b[1;2C",
        EVENT_SHIFT_LEFT  => b"\x1b[1;2D",
        EVENT_INSERT      => b"\x1b[2~",
        EVENT_DELETE      => b"\x1b[3~",
        EVENT_PAGE_UP     => b"\x1b[5~",
        EVENT_PAGE_DOWN   => b"\x1b[6~",
        n if n > EVENT_FUNCTION && n <= EVENT_FUNCTION + 12 => [&b"\x1bOP"[..], b"\x1bOQ", b"\x1bOR", b"\x1bOS", b"\x1b[15~", b"\x1b[17~",
            b"\x1b[18~", b"\x1b[19~", b"\x1b[20~", b"\x1b[21~", b"\x1b[23~", b"\x1b[24~"][(n - EVENT_FUNCTION) as usize - 1],
        _ => return None,
    })
}

// ── The window ───────────────────────────────────────────────────────────────

const CHAR_W: u64 = fonts::CHAR_W;
const LINE_H: u64 = 18;
/// Free above and below the text, left of it, and the scrollbar's width.
const TOP: u64 = 8;
const LEFT: u64 = 12;
const BAR: u64 = 6;

pub struct TerminalApp {
    window_id: usize,
    screen:    Screen,
    /// The pseudo-terminal, and the shell in it until it ends.
    pty:       Option<usize>,
    shell:     Option<Pid>,
    /// Typed or pasted, and not taken by the pseudo-terminal yet.
    typed:     Vec<u8>,
    /// So many lines back from the newest.
    back:      usize,
    /// A selection: where it began and where it ends, as line (with the dropped ones) and column.
    marked:    Option<((usize, usize), (usize, usize))>,
    marking:   bool,
}

/// The program's place in a window, and how many letters and lines fit.
fn place(wm: &WindowManager, id: usize) -> Option<(Rect, usize, usize)> {
    let w = wm.get_window(id)?;
    let r = Rect::new(w.x + LEFT, w.y + TITLE_H + TOP, w.width.saturating_sub(LEFT + BAR + 2), w.height.saturating_sub(TITLE_H + 2 * TOP));
    Some((r, ((r.w / CHAR_W) as usize).max(10), ((r.h / LINE_H) as usize).max(3)))
}

impl TerminalApp {
    /// A Terminal with `program` in it.
    pub fn new(window_id: usize, wm: &WindowManager, program: &'static str) -> Result<Self, &'static str> {
        let code = programs::find(program).ok_or("not in this build")?;
        let (_, cols, rows) = place(wm, window_id).ok_or("there is no window")?;
        let n = pty::create().map_err(|_| "too many terminals are open")?;
        pty::set_size(n, cols, rows);
        let shell = unsafe { scheduler::spawn_in_terminal(code, program, n) }.inspect_err(|_| pty::close_master(n))?;
        Ok(Self { window_id, screen: Screen::new(cols, rows), pty: Some(n), shell: Some(shell), typed: Vec::new(), back: 0, marked: None, marking: false })
    }

    pub fn window_id(&self) -> usize { self.window_id }

    /// The window is closed: its programs are told. Some may take no notice.
    pub fn close(&mut self) { if let Some(n) = self.pty.take() { pty::close_master(n); } }

    /// A program ended. Returns whether this was the shell, and the window has no use anymore.
    pub fn has_ended(&self, pid: Pid) -> bool { self.shell == Some(pid) }

    /// Show what programs wrote. Returns whether there was anything.
    pub fn poll(&mut self, wm: &WindowManager) -> bool {
        let Some(n) = self.pty else { return false };
        let mut changed = false;
        if let Some((_, cols, rows)) = place(wm, self.window_id) && (cols, rows) != (self.screen.cols, self.screen.rows) {
            self.screen.resize(cols, rows);
            pty::set_size(n, cols, rows);
            changed = true;
        }
        let mut part = [0u8; 4096];
        // Not for ever, if a program writes without end.
        for _ in 0..16 {
            let count = pty::read(n, true, &mut part);
            if count <= 0 { break; }
            let bytes = &part[..count as usize];
            let (top, other) = (self.screen.dropped + self.screen.top, self.screen.is_other());
            self.screen.feed(bytes);
            if other != self.screen.is_other() { (self.back, self.marked) = (0, None); }
            // Who looks at older lines goes on seeing those.
            else if self.back > 0 { self.back = (self.back + self.screen.dropped + self.screen.top - top).min(self.screen.top); }
            if self.marked.is_some_and(|(a, b)| a.0.min(b.0) < self.screen.dropped) { self.marked = None; }
            // The serial port has it too, for tests and whoever watches there.
            if !self.screen.is_other() { for b in bytes { unsafe { SERIAL_PORT.write_byte(*b); } } }
            changed = true;
        }
        let answers = core::mem::take(&mut self.screen.answers);
        self.typed.extend(answers);
        if !self.typed.is_empty() {
            let taken = pty::write(n, true, &self.typed).max(0) as usize;
            self.typed.drain(..taken);
        }
        changed
    }

    /// Send what was typed; to be called for the window in front only.
    pub fn keys(&mut self) -> bool {
        let mut changed = false;
        while let Some(event) = pop_key_event() {
            let page = self.screen.rows / 2;
            match event {
                EVENT_COPY => { self.copy(); continue; }
                EVENT_PASTE => self.paste(),
                EVENT_SELECT_ALL => {
                    let last = self.screen.lines.len().saturating_sub(1);
                    self.marked = Some(((self.screen.dropped, 0), (self.screen.dropped + last, self.screen.lines.last().map_or(0, |l| l.len()))));
                    changed = true;
                    continue;
                }
                // What has the whole window scrolls by itself.
                EVENT_PAGE_UP if !self.screen.is_other() => { self.scroll(page as i32); changed = true; continue; }
                EVENT_PAGE_DOWN if !self.screen.is_other() => { self.scroll(-(page as i32)); changed = true; continue; }
                _ => {
                    if event < 0x100 && unsafe { keyboard::is_alt_pressed() } { self.typed.push(0x1b); }
                    match event {
                        8 => self.typed.push(127),
                        10 => self.typed.push(b'\r'),
                        0..=0xFF => self.typed.push(event as u8),
                        _ => self.typed.extend_from_slice(code(event, self.screen.app_keys).unwrap_or(b"")),
                    }
                }
            }
            changed |= core::mem::take(&mut self.back) > 0 || self.marked.take().is_some();
        }
        changed
    }

    fn paste(&mut self) {
        let data = clipboard::get();
        if self.screen.marks_paste { self.typed.extend_from_slice(b"\x1b[200~"); }
        // Nothing that could end the mark or act as a key.
        self.typed.extend(data.iter().filter(|b| **b >= b' ' || matches!(**b, b'\n' | b'\t')).map(|b| if *b == b'\n' { b'\r' } else { *b }));
        if self.screen.marks_paste { self.typed.extend_from_slice(b"\x1b[201~"); }
    }

    // ── The mouse ────────────────────────────────────────────────────────────

    /// The wheel: less than 0 is up.
    pub fn wheel(&mut self, notches: i32) {
        if !self.screen.is_other() { return self.scroll(-notches * 3); }
        // `less` and editors scroll with the arrow keys.
        let key = code(if notches < 0 { EVENT_ARROW_UP } else { EVENT_ARROW_DOWN }, self.screen.app_keys).unwrap_or(b"");
        for _ in 0..(notches.unsigned_abs() * 3).min(30) { self.typed.extend_from_slice(key); }
    }

    /// So many lines further back.
    fn scroll(&mut self, lines: i32) { self.back = (self.back as i64 + lines as i64).clamp(0, self.screen.top as i64) as usize; }

    /// The line and column at a point, if it is in the text. `anywhere`: else the nearest.
    fn at(&self, wm: &WindowManager, mx: u64, my: u64, anywhere: bool) -> Option<(usize, usize)> {
        let (r, cols, rows) = place(wm, self.window_id)?;
        if !anywhere && !Rect::new(r.x - LEFT, r.y, r.w + LEFT, r.h).has(mx, my) { return None; }
        let row = (my.saturating_sub(r.y) / LINE_H).min(rows as u64 - 1) as usize;
        let col = ((mx.saturating_sub(r.x) + CHAR_W / 2) / CHAR_W).min(cols as u64) as usize;
        let line = self.screen.top - self.back + row;
        let len = self.screen.lines.get(line).map_or(0, |l| l.len());
        Some((self.screen.dropped + line, col.min(len)))
    }

    /// Returns whether something changed.
    pub fn mouse_down(&mut self, wm: &WindowManager, mx: u64, my: u64) -> bool {
        let at = self.at(wm, mx, my, false);
        self.marking = at.is_some();
        let before = core::mem::replace(&mut self.marked, at.map(|a| (a, a)));
        before.is_some() || at.is_some()
    }

    pub fn mouse_drag(&mut self, wm: &WindowManager, mx: u64, my: u64) -> bool {
        if !self.marking { return false; }
        let (Some(at), Some(marked)) = (self.at(wm, mx, my, true), &mut self.marked) else { return false };
        core::mem::replace(&mut marked.1, at) != at
    }

    /// The button is up again: what is selected is copied.
    pub fn mouse_up(&mut self) -> bool {
        if !core::mem::take(&mut self.marking) { return false; }
        if self.has_selection() { self.copy(); } else { self.marked = None; }
        true
    }

    pub fn has_selection(&self) -> bool { self.marked.is_some_and(|(a, b)| a != b) }

    /// The selected columns of a line, which may end beyond its last letter.
    fn selected(&self, line: usize) -> Option<(usize, usize)> {
        let (a, b) = self.marked.filter(|(a, b)| a != b)?;
        let (first, last) = (a.min(b), a.max(b));
        if !(first.0..=last.0).contains(&line) { return None; }
        Some((if line == first.0 { first.1 } else { 0 }, if line == last.0 { last.1 } else { usize::MAX }))
    }

    fn copy(&self) {
        let Some((a, b)) = self.marked else { return };
        let lines: Vec<String> = (a.0.min(b.0)..=a.0.max(b.0)).filter_map(|n| {
            let (line, (from, to)) = (self.screen.lines.get(n.checked_sub(self.screen.dropped)?)?, self.selected(n)?);
            let to = to.min(line.len());
            Some(String::from(text(&line[from.min(to)..to]).trim_end()))
        }).collect();
        clipboard::set(lines.join("\n").as_bytes());
    }

    // ── Drawing ──────────────────────────────────────────────────────────────

    pub fn draw(&self, g: &Graphics, wm: &WindowManager) {
        if !wm.is_window_visible(self.window_id) { return; }
        let (Some(w), Some((r, _, rows))) = (wm.get_window(self.window_id), place(wm, self.window_id)) else { return };
        g.fill_rect(w.x, w.y + TITLE_H, w.width, w.height.saturating_sub(TITLE_H), BG);
        let s = &self.screen;
        let first = s.top - self.back.min(s.top);
        for row in 0..rows.min(s.rows) {
            let Some(line) = s.lines.get(first + row) else { break };
            let y = r.y + row as u64 * LINE_H;
            let marked = self.selected(s.dropped + first + row);
            for (i, c) in line.iter().enumerate() {
                let x = r.x + i as u64 * CHAR_W;
                if x + CHAR_W > r.x + r.w { break; }
                let bg = if marked.is_some_and(|(from, to)| (from..to).contains(&i)) { theme::selected() } else { c.bg };
                if bg != 0 { g.fill_rect(x, y, CHAR_W, LINE_H, bg); }
            }
            for (i, c) in line.iter().enumerate() {
                let x = r.x + i as u64 * CHAR_W;
                if x + CHAR_W > r.x + r.w { break; }
                draw_cell(g, x, y, c);
            }
        }
        // The cursor
        let row = s.top + s.y - first;
        if s.cursor && self.pty.is_some() && row < rows {
            let (x, y) = (r.x + s.x.min(s.cols - 1) as u64 * CHAR_W, r.y + row as u64 * LINE_H);
            if wm.get_focused() == Some(self.window_id) {
                g.fill_rect(x, y, CHAR_W, LINE_H, theme::accent_light());
                if let Some(c) = s.lines.get(s.top + s.y).and_then(|l| l.get(s.x)) { draw_cell(g, x, y, &Cell { fg: BG, ..*c }); }
            } else {
                for (x, y, w, h) in [(x, y, CHAR_W, 1), (x, y + LINE_H - 1, CHAR_W, 1), (x, y, 1, LINE_H), (x + CHAR_W - 1, y, 1, LINE_H)] { g.fill_rect(x, y, w, h, theme::FAINT); }
            }
        }
        if s.top > 0 && !s.is_other() {
            let (all, tall) = ((s.top + rows) as u64, r.h);
            let thumb = (tall * rows as u64 / all).max(24);
            g.fill_smooth_rect(w.x + w.width - BAR - 2, r.y + (tall - thumb) * first as u64 / s.top as u64, BAR - 1, thumb, 2, theme::BUTTON_ON);
        }
    }
}

impl Drop for TerminalApp { fn drop(&mut self) { self.close(); } }

fn draw_cell(g: &Graphics, x: u64, y: u64, cell: &Cell) {
    let color = if cell.fg == 0 { FG } else { cell.fg };
    if cell.under { g.fill_rect(x, y + LINE_H - 2, CHAR_W, 1, color); }
    let fill = |x0: u64, y0: u64, w: u64, h: u64| g.fill_rect(x + x0, y + y0, w, h, color);
    let (mx, my) = (CHAR_W / 2, LINE_H / 2);
    match cell.c {
        ' ' | '\0' => {}
        '█' => fill(0, 0, CHAR_W, LINE_H),
        '▀' => fill(0, 0, CHAR_W, my),
        '▌' => fill(0, 0, mx, LINE_H),
        '▐' => fill(mx, 0, mx, LINE_H),
        // Eighths from the bottom, and from the left
        c @ '▁'..='▇' => { let h = LINE_H * (c as u64 - 0x2580) / 8; fill(0, LINE_H - h, CHAR_W, h); }
        c @ '▉'..='▏' => fill(0, 0, 0x2590 - c as u64, LINE_H),
        c @ '░'..='▓' => g.shade_rect(x, y, CHAR_W, LINE_H, color, (c as u32 - 0x2590) as u8 * 64),
        // Two columns of four dots
        c @ '\u{2800}'..='\u{28FF}' => for (bit, (dx, dy)) in [(1, 2), (1, 6), (1, 10), (5, 2), (5, 6), (5, 10), (1, 14), (5, 14)].into_iter().enumerate() {
            if c as u32 >> bit & 1 != 0 { fill(dx, dy, 2, 2); }
        },
        c if let Some(ways) = lines_of(c) => {
            if ways & 1 != 0 { fill(mx, 0, 1, my); }
            if ways & 2 != 0 { fill(mx, my, 1, LINE_H - my); }
            if ways & 4 != 0 { fill(0, my, mx + 1, 1); }
            if ways & 8 != 0 { fill(mx, my, CHAR_W - mx, 1); }
        }
        c => fonts::draw_char(g, x, y + 1, c, color),
    }
}
