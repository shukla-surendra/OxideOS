//! OxideOS Calculator — a four-function desktop calculator.
//!
//! Mouse: click the keypad. Keyboard: digits, `. + - * / %`, Enter or `=`,
//! Backspace, Esc or `c` to clear. Ctrl+C copies the result to the system
//! clipboard and Ctrl+V pastes a number from it.
#![no_std]
#![no_main]

use core::fmt::Write;

use oxide_rt::{clipboard_get, clipboard_set, exit, gui_create, sleep_ms, GuiEvent};
use oxide_widgets::{mix, Button, Canvas, Rect, Theme};

const WIN_W: u32 = 320;
const WIN_H: u32 = 430;
const PAD: u32 = 12;
const GAP: u32 = 8;
const DISPLAY_H: u32 = 84;
const COLS: u32 = 4;
const ROWS: u32 = 5;
/// Longest number the user can type.
const MAX_DIGITS: usize = 16;

// ── Small fixed-capacity string ───────────────────────────────────────────────

struct Buf<const N: usize> {
    b: [u8; N],
    len: usize,
}

impl<const N: usize> Buf<N> {
    const fn new() -> Self { Self { b: [0; N], len: 0 } }
    fn as_str(&self) -> &str { core::str::from_utf8(&self.b[..self.len]).unwrap_or("") }
    fn clear(&mut self) { self.len = 0; }
    fn push(&mut self, c: u8) { if self.len < N { self.b[self.len] = c; self.len += 1; } }
    fn set(&mut self, s: &str) { self.clear(); for &c in s.as_bytes() { self.push(c); } }
}

impl<const N: usize> Write for Buf<N> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        for &c in s.as_bytes() { self.push(c); }
        Ok(())
    }
}

/// Format a result for the display: up to 10 decimals with trailing zeros
/// trimmed, scientific notation for very large or very small magnitudes.
fn format_number(v: f64, out: &mut Buf<48>) {
    out.clear();
    if v.is_nan() || v.is_infinite() {
        out.set("Error");
        return;
    }
    let v = if v == 0.0 { 0.0 } else { v }; // no "-0"
    let mag = if v < 0.0 { -v } else { v };
    if mag != 0.0 && (mag >= 1e15 || mag < 1e-9) {
        let _ = write!(out, "{:e}", v);
        return;
    }
    let _ = write!(out, "{:.10}", v);
    if out.as_str().contains('.') {
        while out.len > 0 && out.b[out.len - 1] == b'0' { out.len -= 1; }
        if out.len > 0 && out.b[out.len - 1] == b'.' { out.len -= 1; }
    }
    if out.as_str() == "-0" { out.set("0"); }
}

/// Parse the decimal text the user typed (digits, one '.', leading '-').
fn parse_number(s: &str) -> f64 {
    let bytes = s.as_bytes();
    let (neg, digits) = match bytes.first() {
        Some(b'-') => (true, &bytes[1..]),
        _ => (false, bytes),
    };
    let mut v = 0.0f64;
    let mut scale = 0.0f64;
    for &c in digits {
        match c {
            b'0'..=b'9' => {
                let d = (c - b'0') as f64;
                if scale == 0.0 {
                    v = v * 10.0 + d;
                } else {
                    v += d * scale;
                    scale /= 10.0;
                }
            }
            b'.' if scale == 0.0 => scale = 0.1,
            _ => {}
        }
    }
    if neg { -v } else { v }
}

// ── Calculator state ──────────────────────────────────────────────────────────

#[derive(Copy, Clone, PartialEq)]
enum Op { Add, Sub, Mul, Div }

impl Op {
    fn symbol(self) -> &'static str {
        match self { Op::Add => "+", Op::Sub => "-", Op::Mul => "×", Op::Div => "÷" }
    }
    fn apply(self, a: f64, b: f64) -> f64 {
        match self {
            Op::Add => a + b,
            Op::Sub => a - b,
            Op::Mul => a * b,
            Op::Div => a / b, // x/0 → inf → shown as "Error"
        }
    }
}

struct Calc {
    /// Text of the number on the display.
    entry: Buf<48>,
    /// Left operand and operator waiting for a right operand.
    acc: Option<f64>,
    op: Option<Op>,
    /// The next digit starts a new number instead of extending `entry`.
    fresh: bool,
    /// The display shows "Error"; any key starts over.
    error: bool,
    /// Expression shown above the result, e.g. "12 ×" or "12 × 3 =".
    expr: Buf<64>,
}

impl Calc {
    fn new() -> Self {
        let mut c = Self { entry: Buf::new(), acc: None, op: None, fresh: true, error: false, expr: Buf::new() };
        c.entry.set("0");
        c
    }

    fn value(&self) -> f64 { parse_number(self.entry.as_str()) }

    fn show(&mut self, v: f64) {
        format_number(v, &mut self.entry);
        self.error = self.entry.as_str() == "Error";
    }

    fn clear_all(&mut self) { *self = Self::new(); }

    fn digit(&mut self, d: u8) {
        if self.error { self.clear_all(); }
        if self.fresh {
            self.entry.set(if d == b'.' { "0." } else { "0" });
            if d != b'.' { self.entry.len = 0; self.entry.push(d); }
            self.fresh = false;
            if self.op.is_none() { self.expr.clear(); }
            return;
        }
        let s = self.entry.as_str();
        let digits = s.bytes().filter(|c| c.is_ascii_digit()).count();
        if d == b'.' {
            if !s.contains('.') { self.entry.push(b'.'); }
        } else if digits < MAX_DIGITS {
            if s == "0" { self.entry.len = 0; }
            else if s == "-0" { self.entry.len = 1; }
            self.entry.push(d);
        }
    }

    fn backspace(&mut self) {
        if self.error || self.fresh { return; }
        self.entry.len -= 1;
        let s = self.entry.as_str();
        if s.is_empty() || s == "-" { self.entry.set("0"); }
    }

    fn negate(&mut self) {
        if self.error { return; }
        let s = self.entry.as_str();
        if s == "0" { return; }
        let mut t: Buf<48> = Buf::new();
        if let Some(rest) = s.strip_prefix('-') { t.set(rest); } else { t.push(b'-'); let _ = t.write_str(s); }
        self.entry = t;
    }

    /// `%`: with a pending + or -, a percentage of the left operand
    /// (200 + 10% → 220); otherwise divide by 100.
    fn percent(&mut self) {
        if self.error { return; }
        let v = self.value();
        let r = match (self.acc, self.op) {
            (Some(a), Some(Op::Add | Op::Sub)) => a * v / 100.0,
            _ => v / 100.0,
        };
        self.show(r);
        self.fresh = true;
    }

    fn operator(&mut self, op: Op) {
        if self.error { return; }
        // Pressing another operator right after one just swaps it.
        if !(self.fresh && self.op.is_some()) {
            let v = self.value();
            let r = match (self.acc, self.op) {
                (Some(a), Some(prev)) => prev.apply(a, v),
                _ => v,
            };
            self.show(r);
            if self.error { return; }
            self.acc = Some(r);
        }
        self.op = Some(op);
        self.fresh = true;
        self.expr.clear();
        let _ = write!(self.expr, "{} {}", self.entry.as_str(), op.symbol());
    }

    fn equals(&mut self) {
        if self.error { return; }
        let (Some(a), Some(op)) = (self.acc, self.op) else { return };
        let b = self.value();
        let mut lhs: Buf<48> = Buf::new();
        format_number(a, &mut lhs);
        let mut rhs: Buf<48> = Buf::new();
        format_number(b, &mut rhs);
        self.expr.clear();
        let _ = write!(self.expr, "{} {} {} =", lhs.as_str(), op.symbol(), rhs.as_str());
        self.show(op.apply(a, b));
        self.acc = None;
        self.op = None;
        self.fresh = true;
    }

    fn copy(&self) { let _ = clipboard_set(self.entry.as_str().as_bytes()); }

    /// Paste the first number found on the clipboard as the current entry.
    fn paste(&mut self) {
        let mut raw = [0u8; 64];
        let n = clipboard_get(&mut raw);
        let text = core::str::from_utf8(&raw[..n]).unwrap_or("").trim();
        let mut num: Buf<48> = Buf::new();
        for (i, c) in text.bytes().enumerate() {
            match c {
                b'-' if i == 0 => num.push(c),
                b'0'..=b'9' | b'.' => num.push(c),
                b',' | b' ' | b'_' => {} // thousands separators
                _ => break,
            }
        }
        if num.as_str().bytes().any(|c| c.is_ascii_digit()) {
            if self.error { self.clear_all(); }
            let v = parse_number(num.as_str());
            self.show(v);
            self.fresh = false;
            if self.op.is_none() { self.expr.clear(); }
        }
    }

    fn press(&mut self, key: Key) {
        match key {
            Key::Digit(d) => self.digit(d),
            Key::Op(op) => self.operator(op),
            Key::Equals => self.equals(),
            Key::Clear => self.clear_all(),
            Key::Back => self.backspace(),
            Key::Percent => self.percent(),
            Key::Negate => self.negate(),
        }
    }
}

// ── Keypad ────────────────────────────────────────────────────────────────────

#[derive(Copy, Clone, PartialEq)]
enum Key { Digit(u8), Op(Op), Equals, Clear, Back, Percent, Negate }

const KEYPAD: [(&str, Key); 20] = [
    ("C", Key::Clear), ("Del", Key::Back), ("%", Key::Percent), ("÷", Key::Op(Op::Div)),
    ("7", Key::Digit(b'7')), ("8", Key::Digit(b'8')), ("9", Key::Digit(b'9')), ("×", Key::Op(Op::Mul)),
    ("4", Key::Digit(b'4')), ("5", Key::Digit(b'5')), ("6", Key::Digit(b'6')), ("−", Key::Op(Op::Sub)),
    ("1", Key::Digit(b'1')), ("2", Key::Digit(b'2')), ("3", Key::Digit(b'3')), ("+", Key::Op(Op::Add)),
    ("±", Key::Negate), ("0", Key::Digit(b'0')), (".", Key::Digit(b'.')), ("=", Key::Equals),
];

fn key_for_char(c: u8) -> Option<Key> {
    Some(match c {
        b'0'..=b'9' | b'.' => Key::Digit(c),
        b',' => Key::Digit(b'.'),
        b'+' => Key::Op(Op::Add),
        b'-' => Key::Op(Op::Sub),
        b'*' | b'x' | b'X' => Key::Op(Op::Mul),
        b'/' => Key::Op(Op::Div),
        b'=' | b'\n' | b'\r' => Key::Equals,
        b'%' => Key::Percent,
        8 | 127 => Key::Back,
        0x1B | b'c' | b'C' => Key::Clear,
        b'n' | b'N' => Key::Negate,
        _ => return None,
    })
}

/// Position the 4×5 keypad to fill the window below the display.
fn layout(buttons: &mut [Button; 20], w: u32, h: u32) {
    let top = PAD + DISPLAY_H + GAP;
    let bw = (w.saturating_sub(PAD * 2 + GAP * (COLS - 1)) / COLS).max(20);
    let bh = (h.saturating_sub(top + PAD + GAP * (ROWS - 1)) / ROWS).max(20);
    for (i, b) in buttons.iter_mut().enumerate() {
        let (c, r) = (i as u32 % COLS, i as u32 / COLS);
        b.rect = Rect::new(PAD + c * (bw + GAP), top + r * (bh + GAP), bw, bh);
    }
}

/// The end of `text` that fits into `width`.
fn tail<'a>(text: &'a str, width: u32, measure: impl Fn(&str) -> u32) -> &'a str {
    let mut text = text;
    while measure(text) > width { let mut c = text.chars(); c.next(); text = c.as_str(); }
    text
}

fn draw(canvas: &Canvas, theme: &Theme, calc: &Calc, buttons: &[Button; 20]) {
    let w = canvas.width();
    canvas.clear(theme.bg);

    // Display: expression (dim) above the current number, both right-aligned.
    let disp = Rect::new(PAD, PAD, w.saturating_sub(PAD * 2), DISPLAY_H);
    canvas.round(disp, 12, theme.panel);
    let (right, wide) = (disp.right().saturating_sub(16), disp.w.saturating_sub(32));
    let expr = tail(calc.expr.as_str(), wide, |t| canvas.text_width(t));
    canvas.text_right(right, disp.y + 14, theme.text_dim, expr);
    let color = if calc.error { 0xFFFF8F87 } else { theme.text };
    let entry = tail(calc.entry.as_str(), wide, |t| canvas.large_width(t));
    canvas.large(right.saturating_sub(canvas.large_width(entry)), disp.y + 42, color, entry);

    for (i, b) in buttons.iter().enumerate() {
        let key = KEYPAD[i].1;
        let waits = matches!(key, Key::Op(op) if calc.op == Some(op) && calc.fresh);
        // Digits, operators and "=" differ, so the keypad reads at a glance.
        let look = match key {
            Key::Equals => Theme { btn_normal: theme.accent, btn_hover: mix(theme.accent, 0xFFFFFFFF, 40), ..*theme },
            Key::Op(_) if waits => Theme { btn_normal: theme.btn_press, btn_hover: theme.btn_press, ..*theme },
            Key::Op(_) | Key::Clear | Key::Back | Key::Percent => Theme { btn_normal: 0xFF505056, btn_hover: 0xFF606067, ..*theme },
            _ => *theme,
        };
        b.draw(canvas, &look);
    }
    canvas.present();
}

// ── Main ──────────────────────────────────────────────────────────────────────

#[unsafe(no_mangle)]
pub extern "C" fn oxide_main() {
    let Some(win) = gui_create("Calculator", WIN_W, WIN_H) else { exit(1) };
    let mut canvas = Canvas::new(win);
    let theme = Theme::of_desktop();
    let mut calc = Calc::new();
    let mut buttons: [Button; 20] = core::array::from_fn(|i| Button::new(Rect::new(0, 0, 0, 0), KEYPAD[i].0));
    let (mut last_w, mut last_h) = (0, 0);
    let mut dirty = true;

    loop {
        canvas.sync_size();
        if (canvas.width(), canvas.height()) != (last_w, last_h) {
            (last_w, last_h) = (canvas.width(), canvas.height());
            layout(&mut buttons, last_w, last_h);
            dirty = true;
        }
        if dirty {
            draw(&canvas, &theme, &calc, &buttons);
            dirty = false;
        }

        let mut got_event = false;
        while let Some(ev) = canvas.poll_event() {
            got_event = true;
            if ev.is_close() { exit(0); }
            match ev.kind {
                GuiEvent::KEY => {
                    match ev.data[0] {
                        0x03 => calc.copy(),  // Ctrl+C
                        0x16 => calc.paste(), // Ctrl+V
                        c => if let Some(k) = key_for_char(c) { calc.press(k) },
                    }
                    dirty = true;
                }
                GuiEvent::MOUSE_MOVE | GuiEvent::MOUSE_BTN => {
                    for (i, b) in buttons.iter_mut().enumerate() {
                        let before = b.state;
                        if b.handle_event(&ev) { calc.press(KEYPAD[i].1); dirty = true; }
                        if b.state != before { dirty = true; }
                    }
                }
                _ => {}
            }
        }
        if !got_event { sleep_ms(16); }
    }
}
