//! USB HID: turns keyboard and pointer reports into the kernel's input events.
//!
//! Keyboards use the fixed 8-byte boot report. Pointers describe their own
//! format in a report descriptor, which we parse because the absolute ones
//! that virtual machines provide have no fixed format.

use alloc::vec::Vec;

use crate::kernel::interrupts::{MOUSE_CONTROLLER, MOUSE_CURSOR, SCREEN_DIMENSIONS};
use crate::kernel::keyboard::process_scancode;
use crate::kernel::timer;

/// Key repeat, in 10 ms ticks. USB keyboards leave repeating to the host.
const REPEAT_DELAY: u64 = 50;
const REPEAT_INTERVAL: u64 = 3;

pub enum Hid {
    Keyboard { last: [u8; 8], repeat: Option<(u8, u64)> },
    Pointer { reports: Vec<PointerReport>, held: [bool; 3] },
}

#[derive(Clone, Copy)]
struct Field {
    bit: usize,
    bits: usize,
    min: i32,
    max: i32,
    relative: bool,
}

/// Where one kind of report keeps its position, buttons and wheel.
#[derive(Default)]
pub struct PointerReport {
    id: u8,
    x: Option<Field>,
    y: Option<Field>,
    wheel: Option<Field>,
    buttons: [Option<usize>; 3],
}

impl Hid {
    pub fn keyboard() -> Self {
        Hid::Keyboard { last: [0; 8], repeat: None }
    }

    pub fn describe(&self) -> &'static str {
        match self {
            Hid::Keyboard { .. } => "keyboard",
            Hid::Pointer { reports, .. } if reports.iter().any(|r| r.x.is_some_and(|x| !x.relative)) => "absolute",
            Hid::Pointer { .. } => "relative",
        }
    }

    /// Handle one report from the device.
    pub unsafe fn report(&mut self, data: &[u8]) {
        match self {
            Hid::Keyboard { last, repeat } => {
                let Some(now) = data.first_chunk::<8>() else { return };
                // Too many keys at once: the report says nothing useful.
                if now[2] == 1 { return; }
                unsafe { keyboard_report(last, now, repeat) };
                *last = *now;
            }
            Hid::Pointer { reports, held } => {
                // Devices with several kinds of report put an ID in front.
                let id = if reports[0].id == 0 { 0 } else { data.first().copied().unwrap_or(0) };
                if let Some(r) = reports.iter().find(|r| r.id == id) { unsafe { r.apply(data, held) }; }
            }
        }
    }

    /// Repeat a key that is being held down.
    pub unsafe fn repeat_keys(&mut self) -> bool {
        let Hid::Keyboard { repeat: Some((key, due)), .. } = self else { return false };
        let now = unsafe { timer::get_ticks() };
        if now < *due { return false; }
        *due = now + REPEAT_INTERVAL;
        unsafe { send_key(*key, true) };
        true
    }

    /// The device is gone: don't leave its keys or buttons held down.
    pub unsafe fn release_all(&mut self) {
        match self {
            Hid::Keyboard { .. } => unsafe { self.report(&[0; 8]) },
            Hid::Pointer { held, .. } => unsafe { set_buttons(held, [false; 3]) },
        }
    }
}

// ── Keyboard ─────────────────────────────────────────────────────────────────

unsafe fn keyboard_report(old: &[u8; 8], new: &[u8; 8], repeat: &mut Option<(u8, u64)>) {
    unsafe {
        for bit in 0..8u8 {
            let (was, is) = (old[0] >> bit & 1, new[0] >> bit & 1);
            if was != is { send_key(0xE0 + bit, is == 1); }
        }
        for &key in old[2..].iter().filter(|k| **k > 3 && !new[2..].contains(k)) {
            send_key(key, false);
            if repeat.is_some_and(|(k, _)| k == key) { *repeat = None; }
        }
        for &key in new[2..].iter().filter(|k| **k > 3 && !old[2..].contains(k)) {
            send_key(key, true);
            // Caps, Scroll and Num Lock toggle, so they must not repeat.
            if !matches!(key, 0x39 | 0x47 | 0x53) {
                *repeat = Some((key, timer::get_ticks() + REPEAT_DELAY));
            }
        }
    }
}

/// Feed a key to the shared decoder as the scancode a PS/2 keyboard would send.
unsafe fn send_key(usage: u8, pressed: bool) {
    let Some(code) = usage_to_set1(usage) else { return };
    unsafe {
        if code & 0xE000 != 0 { process_scancode(0xE0); }
        process_scancode(code as u8 | if pressed { 0 } else { 0x80 });
    }
}

/// HID usage → scancode set 1, with 0xE0 in the high byte for extended keys.
fn usage_to_set1(usage: u8) -> Option<u16> {
    #[rustfmt::skip]
    const MAIN: [u16; 0x61] = [
        // 04: a-z
        0x1E, 0x30, 0x2E, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32,
        0x31, 0x18, 0x19, 0x10, 0x13, 0x1F, 0x14, 0x16, 0x2F, 0x11, 0x2D, 0x15, 0x2C,
        // 1E: 1-9, 0
        0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B,
        // 28: Enter Esc Backspace Tab Space - = [ ] \ (non-US #) ; ' ` , . / CapsLock
        0x1C, 0x01, 0x0E, 0x0F, 0x39, 0x0C, 0x0D, 0x1A, 0x1B, 0x2B, 0x2B, 0x27, 0x28, 0x29,
        0x33, 0x34, 0x35, 0x3A,
        // 3A: F1-F12
        0x3B, 0x3C, 0x3D, 0x3E, 0x3F, 0x40, 0x41, 0x42, 0x43, 0x44, 0x57, 0x58,
        // 46: PrintScreen ScrollLock Pause Insert Home PageUp Delete End PageDown
        0xE037, 0x46, 0, 0xE052, 0xE047, 0xE049, 0xE053, 0xE04F, 0xE051,
        // 4F: Right Left Down Up
        0xE04D, 0xE04B, 0xE050, 0xE048,
        // 53: NumLock, keypad / * - + Enter 1-9 0 .
        0x45, 0xE035, 0x37, 0x4A, 0x4E, 0xE01C,
        0x4F, 0x50, 0x51, 0x4B, 0x4C, 0x4D, 0x47, 0x48, 0x49, 0x52, 0x53,
        // 64: non-US backslash
        0x56,
    ];
    /// Ctrl Shift Alt Meta, left then right.
    const MODIFIERS: [u16; 8] = [0x1D, 0x2A, 0x38, 0xE05B, 0xE01D, 0x36, 0xE038, 0xE05C];
    let code = match usage {
        0x04..=0x64 => MAIN[usage as usize - 0x04],
        0xE0..=0xE7 => MODIFIERS[usage as usize - 0xE0],
        _ => 0,
    };
    (code != 0).then_some(code)
}

// ── Pointer ──────────────────────────────────────────────────────────────────

fn bit(data: &[u8], at: usize) -> bool {
    data.get(at / 8).is_some_and(|b| b >> (at % 8) & 1 == 1)
}

impl Field {
    fn read(&self, data: &[u8]) -> i32 {
        let raw = (0..self.bits).fold(0u32, |v, i| v | (bit(data, self.bit + i) as u32) << i);
        if self.min < 0 && self.bits < 32 && raw >> (self.bits - 1) & 1 == 1 {
            raw as i32 - (1 << self.bits)
        } else {
            raw as i32
        }
    }

    /// Scale an absolute value to `0..size`.
    fn scale(&self, value: i32, size: u64) -> i64 {
        let range = (self.max as i64 - self.min as i64).max(1);
        (value as i64 - self.min as i64).clamp(0, range) * (size as i64 - 1) / range
    }
}

impl PointerReport {
    unsafe fn apply(&self, data: &[u8], held: &mut [bool; 3]) {
        let (Some(x), Some(y)) = (self.x, self.y) else { return };
        let (vx, vy) = (x.read(data), y.read(data));
        unsafe {
            let (w, h) = SCREEN_DIMENSIONS;
            if let Some(cursor) = (*(&raw mut MOUSE_CURSOR)).as_mut() {
                if x.relative {
                    let clip = |v: i32| v.clamp(-i16::MAX as i32, i16::MAX as i32) as i16;
                    // `update` expects the PS/2 convention: positive Y is up.
                    cursor.update(clip(vx), -clip(vy), w, h);
                } else {
                    cursor.move_to(x.scale(vx, w), y.scale(vy, h));
                }
            }
            if let (Some(wheel), Some(mouse)) = (self.wheel, (*(&raw mut MOUSE_CONTROLLER)).as_mut()) {
                // It counts up as positive, the desktop down.
                mouse.turn_wheel(wheel.read(data).saturating_neg());
            }
            set_buttons(held, self.buttons.map(|b| b.is_some_and(|at| bit(data, at))));
        }
    }
}

/// How many pointers hold each button (left, right, middle). VMware's mouse is
/// two devices: one can report the button while the other reports movement, so
/// neither may release a button that the other still holds.
static mut HOLDERS: [u8; 3] = [0; 3];

unsafe fn set_buttons(held: &mut [bool; 3], now: [bool; 3]) {
    unsafe {
        let holders = &mut *(&raw mut HOLDERS);
        for i in 0..3 {
            match (held[i], now[i]) {
                (false, true) => holders[i] += 1,
                (true, false) => holders[i] -= 1,
                _ => {}
            }
        }
        *held = now;
        if let Some(mouse) = (*(&raw mut MOUSE_CONTROLLER)).as_mut() {
            mouse.set_left(holders[0] > 0);
            mouse.right_button = holders[1] > 0;
            mouse.middle_button = holders[2] > 0;
        }
    }
}

/// Read a report descriptor; None if the device doesn't report a position.
pub fn parse_pointer(desc: &[u8]) -> Option<Hid> {
    let mut reports: Vec<PointerReport> = Vec::new();
    let mut lengths: Vec<(u8, usize)> = Vec::new(); // bits used so far, per report ID
    let (mut page, mut min, mut max) = (0u32, 0i32, 0i32);
    let (mut size, mut count, mut id) = (0usize, 0usize, 0u8);
    let mut usages: Vec<u32> = Vec::new();
    let mut usage_min = 0u32;

    let mut rest = desc;
    while let Some((&prefix, tail)) = rest.split_first() {
        let len = [0, 1, 2, 4][(prefix & 3) as usize];
        if tail.len() < len { break; }
        let (bytes, tail) = tail.split_at(len);
        rest = tail;
        let value = bytes.iter().rev().fold(0u32, |v, b| v << 8 | *b as u32);
        let signed = match len { 1 => value as i8 as i32, 2 => value as i16 as i32, _ => value as i32 };

        match prefix & 0xFC {
            // Global items: stay in effect until changed.
            0x04 => page = value,
            0x14 => min = signed,
            0x24 => max = if min < 0 { signed } else { value as i32 },
            0x74 => size = value as usize,
            0x84 => id = value as u8,
            0x94 => count = value as usize,
            // Local items: apply to the next main item only.
            0x08 => usages.push(value),
            0x18 => usage_min = value,
            0x28 => usages.extend((usage_min..=value).take(64)),
            // Input: the fields themselves.
            0x80 => {
                if size > 32 || count > 1024 { return None; }
                let i = lengths.iter().position(|l| l.0 == id).unwrap_or_else(|| {
                    lengths.push((id, if id == 0 { 0 } else { 8 }));
                    lengths.len() - 1
                });
                let start = lengths[i].1;
                lengths[i].1 += size * count;
                // Skip constant padding and arrays.
                if value & 0b11 == 0b10 {
                    for (n, &usage) in usages.iter().take(count).enumerate() {
                        let at = start + n * size;
                        let r = match reports.iter().position(|r| r.id == id) {
                            Some(i) => &mut reports[i],
                            None => {
                                reports.push(PointerReport { id, ..Default::default() });
                                reports.last_mut().unwrap()
                            }
                        };
                        let field = Field { bit: at, bits: size, min, max, relative: value & 0b100 != 0 };
                        match (page, usage) {
                            (1, 0x30) => r.x = Some(field),
                            (1, 0x31) => r.y = Some(field),
                            (1, 0x38) => r.wheel = Some(field),
                            (9, 1..=3) => r.buttons[usage as usize - 1] = Some(at),
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
        if prefix & 0x0C == 0 { usages.clear(); usage_min = 0; }
    }
    reports.retain(|r| r.x.is_some() && r.y.is_some());
    (!reports.is_empty()).then_some(Hid::Pointer { reports, held: [false; 3] })
}
