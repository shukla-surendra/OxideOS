// src/kernel/keyboard.rs
//! Keyboard driver using the `pc-keyboard` crate for robust scancode decoding.
//!
//! The decode pipeline (scancode-set-1 → unicode/raw keys → stdin + GUI
//! callbacks) is architecture-neutral and compiles on every target.  Bytes
//! reach it from an arch-specific front end:
//!   x86_64  — 8042 PS/2 controller (IRQ1 handler + port-I/O polling fallback;
//!             handles VirtualBox quirks such as AUXB bit 5 wrong for IRQ1)
//!   aarch64 — virtio-input (arch/aarch64/virtio_input.rs) translates evdev
//!             keycodes to set-1 bytes and feeds `process_scancode` directly.

#[cfg(target_arch = "x86_64")]
use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};
#[cfg(target_arch = "x86_64")]
use crate::kernel::cpu;
use crate::kernel::serial::SERIAL_PORT;
use pc_keyboard::{layouts, DecodedKey, HandleControl, Keyboard, KeyCode, KeyState, ScancodeSet1};

const KEYBOARD_DEBUG_LOGGING: bool = false;

// ============================================================================
// PC-KEYBOARD DECODER  (scancode-set-1, US QWERTY)
// ============================================================================

/// The pc-keyboard state machine.  Initialised in `init()`.
/// `const fn new` means we can store it as a static directly.
static mut KB: Option<Keyboard<layouts::Us104Key, ScancodeSet1>> = None;

/// Modifier state tracked independently (pc-keyboard 0.7 has no public accessor).
#[derive(Clone, Copy, Default)]
struct ModState {
    lshift:  bool,
    rshift:  bool,
    lctrl:   bool,
    rctrl:   bool,
    lalt:    bool,
    ralt:    bool,
    caps:    bool,
    num:     bool,
    scroll:  bool,
    logo:    bool,
}

static mut MODS: ModState = ModState {
    lshift: false, rshift: false,
    lctrl: false,  rctrl: false,
    lalt: false,   ralt: false,
    caps: false, num: true, scroll: false, logo: false, // num-lock on by default
};

/// Last LED byte sent to the keyboard (scroll=bit0, num=bit1, caps=bit2).
static LAST_LED: AtomicU8 = AtomicU8::new(0x02); // num-lock on by default

// ============================================================================
// CALLBACK SYSTEM
// ============================================================================

pub type KeyCallback      = unsafe fn(u8);
pub type ArrowKeyCallback = unsafe fn(ArrowKey);

pub enum ArrowKey {
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Delete,
    Home,
    End,
    Insert,
    /// F1 is 1.
    Function(u8),
}

static mut KEY_CALLBACK:       Option<KeyCallback>      = None;
static mut ARROW_KEY_CALLBACK: Option<ArrowKeyCallback> = None;
static CALLBACK_ENABLED:       AtomicBool               = AtomicBool::new(false);
static ARROW_CALLBACK_ENABLED: AtomicBool               = AtomicBool::new(false);

/// Secondary callback for GUI proc key routing (set by `gui_proc::init`).
static mut GUI_KEY_CALLBACK: Option<unsafe fn(u8)> = None;

/// Gets every press and release: the key's number in Linux's input system,
/// whether it is down now, and `modifiers()`.
static mut RAW_KEY_CALLBACK: Option<unsafe fn(u8, bool, u8)> = None;

/// The part of a scancode seen so far: 0xE0, or how much of Pause is to come.
static mut RAW_PREFIX: u8 = 0;

pub unsafe fn register_raw_key_callback(callback: unsafe fn(u8, bool, u8)) {
    unsafe { RAW_KEY_CALLBACK = Some(callback); }
}

/// The modifier keys in the order X11 and Wayland have them: Shift, Caps Lock,
/// Control, Alt, Num Lock, -, Logo.
pub fn modifiers() -> u8 {
    let m = unsafe { *core::ptr::addr_of!(MODS) };
    (m.lshift || m.rshift) as u8 | (m.caps as u8) << 1 | ((m.lctrl || m.rctrl) as u8) << 2
        | ((m.lalt || m.ralt) as u8) << 3 | (m.num as u8) << 4 | (m.logo as u8) << 6
}

/// Linux numbers most keys as scancode set 1 does; these came later.
fn extended_key(code: u8) -> Option<u8> {
    Some(match code {
        0x1C => 96, 0x1D => 97, 0x35 => 98, 0x37 => 99, 0x38 => 100,  // Enter, Ctrl, /, Print, Alt
        0x47 => 102, 0x48 => 103, 0x49 => 104,                         // Home, Up, Page Up
        0x4B => 105, 0x4D => 106,                                      // Left, Right
        0x4F => 107, 0x50 => 108, 0x51 => 109,                         // End, Down, Page Down
        0x52 => 110, 0x53 => 111,                                      // Insert, Delete
        0x5B => 125, 0x5C => 126, 0x5D => 127,                         // Logo, Logo, Menu
        _ => return None,
    })
}

/// Keys the desktop keeps for itself.
#[derive(Clone, Copy, PartialEq)]
#[allow(dead_code)] // the headless build has no desktop
pub enum DesktopKey { None, Launcher, NextWindow, Lock, Copy, Paste, Screenshot, WindowShot }

static mut DESKTOP_KEY: DesktopKey = DesktopKey::None;
/// The Logo key is down, and no other was pressed since.
static mut LOGO_ALONE: bool = false;

#[allow(dead_code)]
pub fn take_desktop_key() -> DesktopKey {
    unsafe { core::mem::replace(&mut *core::ptr::addr_of_mut!(DESKTOP_KEY), DesktopKey::None) }
}

/// Look for the desktop's keys; returns whether nobody else may have this one.
unsafe fn desktop_key(scancode: u8) -> bool {
    unsafe {
        if scancode == 0xE0 || scancode == 0xE1 { return false; }
        let extended = RAW_PREFIX == 0xE0;
        match scancode {
            0x5B | 0x5C if extended => LOGO_ALONE = true,
            0xDB | 0xDC if extended => if core::mem::replace(&mut *core::ptr::addr_of_mut!(LOGO_ALONE), false) { DESKTOP_KEY = DesktopKey::Launcher; },
            0x26 if RAW_PREFIX == 0 && LOGO_ALONE => { LOGO_ALONE = false; DESKTOP_KEY = DesktopKey::Lock; return true; } // L
            0x37 if extended => { DESKTOP_KEY = if is_alt_pressed() { DesktopKey::WindowShot } else { DesktopKey::Screenshot }; return true; } // Print
            0x54 if RAW_PREFIX == 0 => { DESKTOP_KEY = DesktopKey::WindowShot; return true; } // what PCs send for Alt + Print
            0x1F if RAW_PREFIX == 0 && modifiers() & 0x41 == 0x41 => { LOGO_ALONE = false; DESKTOP_KEY = DesktopKey::Screenshot; return true; } // S
            // Command + C and V, as on a Mac.
            0x2E | 0x2F if RAW_PREFIX == 0 && (*core::ptr::addr_of!(MODS)).logo => {
                LOGO_ALONE = false;
                DESKTOP_KEY = if scancode == 0x2E { DesktopKey::Copy } else { DesktopKey::Paste };
                return true;
            }
            0x0F if RAW_PREFIX == 0 && is_alt_pressed() => { DESKTOP_KEY = DesktopKey::NextWindow; return true; }
            _ => LOGO_ALONE = false,
        }
        false
    }
}

unsafe fn raw_key(scancode: u8) {
    unsafe {
        let prefix = core::mem::replace(&mut *core::ptr::addr_of_mut!(RAW_PREFIX), 0);
        let key = match (prefix, scancode) {
            (0, 0xE0) => { RAW_PREFIX = 0xE0; return }
            (0, 0xE1) => { RAW_PREFIX = 2; return } // Pause: two more bytes, then the same again
            (0, code) => (1..=0x58).contains(&(code & 0x7F)).then_some(code & 0x7F),
            (0xE0, code) => extended_key(code & 0x7F),
            (left, _) => { RAW_PREFIX = left - 1; return }
        };
        if let (Some(key), Some(callback)) = (key, RAW_KEY_CALLBACK) {
            callback(key, scancode & 0x80 == 0, modifiers());
        }
    }
}

pub unsafe fn register_key_callback(callback: KeyCallback) {
    unsafe { KEY_CALLBACK = Some(callback); }
    CALLBACK_ENABLED.store(true, Ordering::Relaxed);
}

pub unsafe fn register_arrow_key_callback(callback: ArrowKeyCallback) {
    unsafe { ARROW_KEY_CALLBACK = Some(callback); }
    ARROW_CALLBACK_ENABLED.store(true, Ordering::Relaxed);
}

/// Register a secondary key callback that is always called alongside `KEY_CALLBACK`.
/// Used by `gui_proc` to buffer chars for GUI window event routing.
pub unsafe fn register_gui_key_callback(callback: unsafe fn(u8)) {
    unsafe { GUI_KEY_CALLBACK = Some(callback); }
}

// ============================================================================
// INTERRUPT / POLL ENTRY POINTS
// ============================================================================

/// Handle keyboard interrupt (IRQ1).
///
/// VirtualBox note: we are in the keyboard IRQ handler (IRQ1), so any data
/// present in the output buffer here is keyboard data — even if bit 5 of the
/// status register says otherwise (VirtualBox sometimes sets it incorrectly).
/// We therefore only gate on OBF (bit 0) and trust that IRQ1 means keyboard.
#[cfg(target_arch = "x86_64")]
pub unsafe fn handle_keyboard_interrupt() {
    unsafe {
        let status: u8;
        asm!("in al, 0x64", out("al") status, options(nostack, nomem));
        let scancode: u8;
        asm!("in al, 0x60", out("al") scancode, options(nostack, nomem));

        if KEYBOARD_DEBUG_LOGGING {
            SERIAL_PORT.write_str("[KBD-IRQ sc=");
            SERIAL_PORT.write_hex(scancode as u32);
            SERIAL_PORT.write_str(" st=");
            SERIAL_PORT.write_hex(status as u32);
            SERIAL_PORT.write_str("]\n");
        }

        if (status & 0x01) != 0 {
            process_scancode(scancode);
        }
    }
}

/// Polling fallback: read any pending keyboard byte without waiting for IRQ.
/// Called from the main GUI loop each frame.
/// In polling context we honour AUXB (bit 5) so we don't consume mouse data.
///
/// Each iteration runs with interrupts masked.  Otherwise IRQ1 can fire
/// between the status and data reads: the handler consumes the byte, and we
/// then read the same stale byte again and register the key twice.  Decoding
/// stays inside the masked section because the handler shares the decoder.
#[cfg(target_arch = "x86_64")]
pub unsafe fn poll() {
    unsafe {
        crate::kernel::drivers::xhci::poll();
        if ABSENT { return; }
        for _ in 0..8u8 {
            let irq = cpu::irq_save();
            let status: u8;
            asm!("in al, 0x64", out("al") status, options(nostack, nomem));
            if (status & 0x01) == 0 {
                cpu::irq_restore(irq);
                break;
            }
            if (status & 0x20) != 0 {
                // The mouse's byte: dropping it would put its packets out of step.
                cpu::irq_restore(irq);
                crate::kernel::interrupts::poll_mouse_data();
                continue;
            }
            let scancode: u8;
            asm!("in al, 0x60", out("al") scancode, options(nostack, nomem));
            if KEYBOARD_DEBUG_LOGGING {
                SERIAL_PORT.write_str("[KBD-POLL sc=");
                SERIAL_PORT.write_hex(scancode as u32);
                SERIAL_PORT.write_str("]\n");
            }
            process_scancode(scancode);
            cpu::irq_restore(irq);
        }
    }
}

/// Polling entry point on aarch64: drain pending virtio and USB input.  The
/// drivers dispatch keyboard events back into `process_scancode` and
/// mouse events into the cursor/button state, so this single call services
/// every input device.
#[cfg(target_arch = "aarch64")]
pub unsafe fn poll() {
    unsafe {
        crate::kernel::arch::aarch64::virtio_input::poll();
        crate::kernel::drivers::xhci::poll();
    }
}

// ============================================================================
// SCANCODE PROCESSING  (via pc-keyboard crate)
// ============================================================================

/// Feed one scancode-set-1 byte into the decoder.  Public so non-PS/2 front
/// ends (aarch64 virtio-input) can inject translated scancodes.
pub unsafe fn process_scancode(scancode: u8) {
    unsafe {
        #[cfg(feature = "gui")]
        if desktop_key(scancode) { return; }
        let kb = match core::ptr::addr_of_mut!(KB).as_mut().and_then(|o| o.as_mut()) {
            Some(kb) => kb,
            None => return,
        };

        match kb.add_byte(scancode) {
            Ok(Some(key_event)) => {
                // Update our local modifier tracking from the raw event.
                update_modifiers(key_event.code, key_event.state);

                if let Some(decoded) = kb.process_keyevent(key_event) {
                    match decoded {
                        // The layout reports Delete as DEL; it is a navigation key here.
                        DecodedKey::Unicode('\x7F') => dispatch_raw_key(KeyCode::Delete),
                        DecodedKey::Unicode(c) => dispatch_unicode(c),
                        // The key with \ and |: the library reads it as another, which a US keyboard lacks.
                        DecodedKey::RawKey(KeyCode::Oem7) => dispatch_unicode(if is_ctrl_pressed() { '\x1C' } else if is_shift_pressed() { '|' } else { '\\' }),
                        DecodedKey::RawKey(kc) => dispatch_raw_key(kc),
                    }
                }
            }
            Ok(None) => {} // incomplete multi-byte sequence — nothing yet
            Err(_)   => {} // bad scancode — ignore
        }
        raw_key(scancode);
    }
}

/// Update our shadow modifier state and refresh LEDs when lock keys toggle.
unsafe fn update_modifiers(code: KeyCode, state: KeyState) {
    unsafe {
        let m = core::ptr::addr_of_mut!(MODS).as_mut().unwrap();
        let down = state == KeyState::Down;
        match code {
            KeyCode::LShift     => m.lshift = down,
            KeyCode::RShift     => m.rshift = down,
            KeyCode::LControl   => m.lctrl  = down,
            KeyCode::RControl   => m.rctrl  = down,
            KeyCode::LAlt       => m.lalt   = down,
            KeyCode::RAltGr     => m.ralt   = down,
            KeyCode::LWin | KeyCode::RWin => m.logo = down,
            // Toggle on key-down only
            KeyCode::CapsLock   if down => { m.caps   = !m.caps;   update_leds(m); }
            KeyCode::NumpadLock if down => { m.num    = !m.num;    update_leds(m); }
            KeyCode::ScrollLock if down => { m.scroll = !m.scroll; update_leds(m); }
            _ => {}
        }
    }
}

/// Send updated LED state to the keyboard if it changed.
unsafe fn update_leds(m: &ModState) {
    let led: u8 =
        (if m.scroll { 0x01 } else { 0 }) |
        (if m.num    { 0x02 } else { 0 }) |
        (if m.caps   { 0x04 } else { 0 });

    let prev = LAST_LED.load(Ordering::Relaxed);
    if led != prev {
        LAST_LED.store(led, Ordering::Relaxed);
        // Only the PS/2 keyboard has host-driven LEDs; virtio-input LEDs
        // would go through the statusq, which we don't use yet.
        #[cfg(target_arch = "x86_64")]
        unsafe { send_led_command(led); }
    }
}

/// Handle a decoded Unicode character.
unsafe fn dispatch_unicode(c: char) {
    let byte: u8 = match c as u32 {
        0x08 => 8,              // Backspace
        0x09 => b'\t',          // Tab
        0x0A | 0x0D => b'\n',   // Enter / CR → newline
        // Control chars (Ctrl+A..Z) — pass through directly (e.g. 0x03 = Ctrl+C)
        n @ 0x01..=0x1F => n as u8,
        // Printable ASCII
        n @ 0x20..=0x7E => n as u8,
        // Drop anything outside ASCII for now
        _ => return,
    };

    if KEYBOARD_DEBUG_LOGGING {
        unsafe {
            SERIAL_PORT.write_str("[CHAR ");
            SERIAL_PORT.write_hex(byte as u32);
            SERIAL_PORT.write_str("]\n");
        }
    }

    // Ctrl+Shift+C / Ctrl+Shift+V are the desktop's copy/paste shortcuts; the
    // GUI handles them through the key callback, so keep them out of stdin
    // (a running shell would otherwise see a stray ^C or ^V).
    let m = unsafe { &*core::ptr::addr_of!(MODS) };
    let clipboard_chord = (m.lctrl || m.rctrl) && (m.lshift || m.rshift)
        && (byte == 0x03 || byte == 0x16);

    unsafe {
        if !clipboard_chord { crate::kernel::stdin::typed(byte); }

        if CALLBACK_ENABLED.load(Ordering::Relaxed) {
            if let Some(cb) = KEY_CALLBACK {
                cb(byte);
            }
        }
        // Secondary GUI-proc routing callback
        if let Some(gui_cb) = GUI_KEY_CALLBACK {
            gui_cb(byte);
        }
    }
}

/// Handle a raw (non-Unicode) key such as arrow keys, F-keys, etc.
unsafe fn dispatch_raw_key(kc: KeyCode) {
    if KEYBOARD_DEBUG_LOGGING {
        unsafe { SERIAL_PORT.write_str("[RAWKEY]\n"); }
    }

    // Some raw keys have ASCII equivalents
    let ascii: Option<u8> = match kc {
        KeyCode::Backspace => Some(8),
        KeyCode::Tab       => Some(b'\t'),
        KeyCode::Return    => Some(b'\n'),
        KeyCode::Escape    => Some(0x1B),
        _                  => None,
    };

    if let Some(byte) = ascii {
        unsafe {
            crate::kernel::stdin::typed(byte);
            if CALLBACK_ENABLED.load(Ordering::Relaxed) {
                if let Some(cb) = KEY_CALLBACK {
                    cb(byte);
                }
            }
            if let Some(gui_cb) = GUI_KEY_CALLBACK {
                gui_cb(byte);
            }
        }
        return;
    }

    // Navigation keys → push VT100 escape sequences to stdin so userspace
    // programs (text editors, readline, etc.) can read arrow keys as \x1B[A/B/C/D.
    // Also fire the kernel arrow-key callback for kernel-side widgets.
    let vt100: Option<&[u8]> = match kc {
        KeyCode::ArrowUp    => Some(b"\x1B[A"),
        KeyCode::ArrowDown  => Some(b"\x1B[B"),
        KeyCode::ArrowRight => Some(b"\x1B[C"),
        KeyCode::ArrowLeft  => Some(b"\x1B[D"),
        KeyCode::PageUp     => Some(b"\x1B[5~"),
        KeyCode::PageDown   => Some(b"\x1B[6~"),
        KeyCode::Home       => Some(b"\x1B[H"),
        KeyCode::End        => Some(b"\x1B[F"),
        KeyCode::Delete     => Some(b"\x1B[3~"),
        _                   => None,
    };
    if let Some(seq) = vt100 {
        for &byte in seq {
            crate::kernel::stdin::typed(byte);
            // Windowed userspace apps (browser, editors) read keys from the
            // GUI event queue, not stdin: without this they never saw
            // arrows or PgUp/PgDn.
            unsafe {
                if let Some(gui_cb) = GUI_KEY_CALLBACK {
                    gui_cb(byte);
                }
            }
        }
    }

    if ARROW_CALLBACK_ENABLED.load(Ordering::Relaxed) {
        unsafe {
            if let Some(cb) = ARROW_KEY_CALLBACK {
                let arrow = match kc {
                    KeyCode::ArrowUp    => Some(ArrowKey::Up),
                    KeyCode::ArrowDown  => Some(ArrowKey::Down),
                    KeyCode::ArrowLeft  => Some(ArrowKey::Left),
                    KeyCode::ArrowRight => Some(ArrowKey::Right),
                    KeyCode::PageUp     => Some(ArrowKey::PageUp),
                    KeyCode::PageDown   => Some(ArrowKey::PageDown),
                    KeyCode::Delete     => Some(ArrowKey::Delete),
                    KeyCode::Home       => Some(ArrowKey::Home),
                    KeyCode::End        => Some(ArrowKey::End),
                    KeyCode::Insert     => Some(ArrowKey::Insert),
                    KeyCode::F1 => Some(ArrowKey::Function(1)), KeyCode::F2 => Some(ArrowKey::Function(2)),
                    KeyCode::F3 => Some(ArrowKey::Function(3)), KeyCode::F4 => Some(ArrowKey::Function(4)),
                    KeyCode::F5 => Some(ArrowKey::Function(5)), KeyCode::F6 => Some(ArrowKey::Function(6)),
                    KeyCode::F7 => Some(ArrowKey::Function(7)), KeyCode::F8 => Some(ArrowKey::Function(8)),
                    KeyCode::F9 => Some(ArrowKey::Function(9)), KeyCode::F10 => Some(ArrowKey::Function(10)),
                    KeyCode::F11 => Some(ArrowKey::Function(11)), KeyCode::F12 => Some(ArrowKey::Function(12)),
                    _                   => None,
                };
                if let Some(a) = arrow {
                    cb(a);
                }
            }
        }
    }
}

// ============================================================================
// PUBLIC QUERY API  (kept for compatibility)
// ============================================================================

pub unsafe fn is_shift_pressed() -> bool {
    unsafe { let m = &*core::ptr::addr_of!(MODS); m.lshift || m.rshift }
}

pub unsafe fn is_ctrl_pressed() -> bool {
    unsafe { let m = &*core::ptr::addr_of!(MODS); m.lctrl || m.rctrl }
}

pub unsafe fn is_alt_pressed() -> bool {
    unsafe { let m = &*core::ptr::addr_of!(MODS); m.lalt || m.ralt }
}

pub unsafe fn is_caps_lock_on() -> bool {
    unsafe { (*core::ptr::addr_of!(MODS)).caps }
}

// ============================================================================
// 8042 CONTROLLER HELPERS  (x86 only — PS/2 port I/O)
// ============================================================================

/// There is no such controller, as on some servers: all its ports read as 0xFF,
/// which would look like keys without an end.
#[cfg(target_arch = "x86_64")]
static mut ABSENT: bool = false;
#[cfg(target_arch = "x86_64")]
pub fn is_absent() -> bool { unsafe { ABSENT } }

#[cfg(target_arch = "x86_64")]
unsafe fn wait_write_ready() {
    unsafe {
        for _ in 0..100_000u32 {
            let status: u8;
            asm!("in al, 0x64", out("al") status, options(nostack, nomem));
            if (status & 0x02) == 0 { return; }
            asm!("pause", options(nostack, nomem));
        }
    }
}

#[cfg(target_arch = "x86_64")]
unsafe fn flush_output_buffer() {
    unsafe {
        for _ in 0..16u8 {
            let status: u8;
            asm!("in al, 0x64", out("al") status, options(nostack, nomem));
            if (status & 0x01) == 0 { break; }
            let _: u8;
            asm!("in al, 0x60", out("al") _, options(nostack, nomem));
        }
    }
}

#[cfg(target_arch = "x86_64")]
unsafe fn ctrl_cmd(cmd: u8) {
    unsafe {
        wait_write_ready();
        asm!("out 0x64, al", in("al") cmd, options(nostack, nomem));
    }
}

#[cfg(target_arch = "x86_64")]
unsafe fn ctrl_data(b: u8) {
    unsafe {
        wait_write_ready();
        asm!("out 0x60, al", in("al") b, options(nostack, nomem));
    }
}

/// Read one byte from the 8042 with a short timeout.  Returns 0xFF on timeout.
#[cfg(target_arch = "x86_64")]
unsafe fn ctrl_read_fast() -> u8 {
    unsafe {
        for _ in 0..10_000u32 {
            let status: u8;
            asm!("in al, 0x64", out("al") status, options(nostack, nomem));
            if (status & 0x01) != 0 {
                let v: u8;
                asm!("in al, 0x60", out("al") v, options(nostack, nomem));
                return v;
            }
            asm!("pause", options(nostack, nomem));
        }
        0xFF
    }
}

/// Send LED command to keyboard (best-effort; timeout-safe).
#[cfg(target_arch = "x86_64")]
unsafe fn send_led_command(led: u8) {
    unsafe {
        ctrl_data(0xED);
        ctrl_read_fast(); // consume ACK
        ctrl_data(led);
        ctrl_read_fast(); // consume ACK
    }
}

// ============================================================================
// INITIALISATION
// ============================================================================

/// Initialise the keyboard driver.
///
/// On x86 this also brings up the 8042 controller, with a strategy for
/// maximum VirtualBox / QEMU compatibility:
///  - Drain stale output-buffer bytes.
///  - Write a known-good CCB directly (no CCB read — unreliable on some hypervisors).
///    CCB = 0x47: IRQ1 enabled (bit 0), IRQ12 enabled (bit 1), scancode
///    translation enabled (bit 6), both clocks enabled (bits 4/5 = 0).
///  - Re-enable the keyboard port.
///  - Set LEDs.
///
/// On aarch64 only the decoder is set up; scancodes arrive from virtio-input.
pub unsafe fn init() {
    unsafe {
        SERIAL_PORT.write_str("Initializing keyboard driver (pc-keyboard)...\n");

        // Set up the pc-keyboard decoder (scancode set 1, US layout).
        // HandleControl::MapLettersToUnicode: Ctrl+C → '\x03', Ctrl+D → '\x04', etc.
        *core::ptr::addr_of_mut!(KB) = Some(Keyboard::new(
            ScancodeSet1::new(),
            layouts::Us104Key,
            HandleControl::MapLettersToUnicode,
        ));

        #[cfg(target_arch = "x86_64")]
        {
            let status: u8;
            asm!("in al, 0x64", out("al") status, options(nostack, nomem));
            if status == 0xFF {
                ABSENT = true;
                SERIAL_PORT.write_str("There is no keyboard controller\n");
                return;
            }
            // 1. Drain any stale data.
            flush_output_buffer();

            // 2. Disable keyboard port temporarily.
            ctrl_cmd(0xAD);

            // 3. Drain again.
            flush_output_buffer();

            // 4. Write a known-good CCB without reading the old one.
            ctrl_cmd(0x60);
            ctrl_data(0x47);

            // 5. Re-enable the keyboard port.
            ctrl_cmd(0xAE);

            // 6. Drain once more.
            flush_output_buffer();

            // 7. Set initial LEDs (num-lock on).
            send_led_command(0x02);
        }

        SERIAL_PORT.write_str("Keyboard driver ready\n");
    }
}
