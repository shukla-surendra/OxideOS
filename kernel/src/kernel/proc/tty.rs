//! TTY subsystem for OxideOS — POSIX termios interface.
//!
//! This is the console's terminal, and the definitions that pseudo-terminals
//! (`ipc/pty.rs`) share with it. Those have a line discipline; this has not.
//!
//! Provides a global TTY state and handles `ioctl` requests for terminal
//! attribute queries (TCGETS) and updates (TCSETS/TCSETSW/TCSETSF).
//! Also handles TIOCGWINSZ for terminal window size queries.
//!
//! The current implementation supports:
//! - TCGETS/TCSETS: get/set termios (raw vs canonical mode flag tracking)
//! - TIOCGWINSZ: return fixed terminal size (80×24 chars, 720×384 pixels)
//! - TIOCSPGRP/TIOCGPGRP: process-group stubs (return the caller's group)
//!
//! Actual canonical mode line-buffering is not yet implemented; the stdin
//! ring is still raw. Programs that call TCSETS to set raw mode will find
//! they are already effectively in raw mode.

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use crate::kernel::scheduler::{self, Pid};

use crate::kernel::serial::SERIAL_PORT;

// ── ioctl request numbers (matching Linux) ────────────────────────────────

pub const TCGETS:    u64 = 0x5401;
pub const TCSETS:    u64 = 0x5402;
pub const TCSETSW:   u64 = 0x5403;
pub const TCSETSF:   u64 = 0x5404;
pub const TIOCGPGRP: u64 = 0x540F;
pub const TIOCSPGRP: u64 = 0x5410;
pub const TIOCGWINSZ:u64 = 0x5413;
pub const TIOCSWINSZ:u64 = 0x5414;
// Only for pseudo-terminals:
pub const TCSBRK:     u64 = 0x5409;
pub const TCXONC:     u64 = 0x540A;
pub const TCFLSH:     u64 = 0x540B;
pub const TIOCSCTTY:  u64 = 0x540E;
pub const TIOCOUTQ:   u64 = 0x5411;
pub const FIONREAD:   u64 = 0x541B;
pub const TIOCNOTTY:  u64 = 0x5422;
pub const TCSBRKP:    u64 = 0x5425;
pub const TIOCGSID:   u64 = 0x5429;
pub const TIOCGPTN:   u64 = 0x8004_5430;
pub const TIOCSPTLCK: u64 = 0x4004_5431;

// ── termios c_lflag bits ─────────────────────────────────────────────────

pub const ISIG:   u32 = 0x0001;   // signal generation (Ctrl+C → SIGINT)
pub const ICANON: u32 = 0x0002;   // canonical mode (line-buffered)
pub const ECHO:   u32 = 0x0008;   // echo input characters
pub const ECHOE:  u32 = 0x0010;   // echo erase as BS-SP-BS
pub const ECHOK:  u32 = 0x0020;   // echo NL after kill char
pub const ECHONL: u32 = 0x0040;   // echo NL even if ECHO is off
pub const NOFLSH: u32 = 0x0080;   // don't flush on signal chars
pub const ECHOCTL: u32 = 0x0200;  // echo control characters as ^X
pub const ECHOKE: u32 = 0x0800;   // erase the line on the screen when it is killed
pub const IEXTEN: u32 = 0x8000;   // Ctrl+W and Ctrl+V

// ── termios c_iflag bits ─────────────────────────────────────────────────

pub const ISTRIP: u32 = 0x0020;   // drop the eighth bit
pub const INLCR:  u32 = 0x0040;   // map NL to CR
pub const IGNCR:  u32 = 0x0080;   // ignore CR
pub const ICRNL:  u32 = 0x0100;   // map CR to NL
pub const IXON:   u32 = 0x0400;   // XON/XOFF flow control
pub const IUTF8:  u32 = 0x4000;   // Backspace erases whole UTF-8 characters

// ── termios c_oflag bits ─────────────────────────────────────────────────

pub const OPOST:  u32 = 0x0001;   // output processing
pub const ONLCR:  u32 = 0x0004;   // map NL to CR+NL
pub const OCRNL:  u32 = 0x0008;   // map CR to NL

// ── c_cc indices ─────────────────────────────────────────────────────────

pub const VINTR:  usize = 0;    // Ctrl+C → SIGINT
pub const VQUIT:  usize = 1;    // Ctrl+\ → SIGQUIT
pub const VERASE: usize = 2;    // Backspace / DEL
pub const VKILL:  usize = 3;    // Ctrl+U — kill line
pub const VEOF:   usize = 4;    // Ctrl+D — EOF
pub const VTIME:  usize = 5;    // read() timeout in 0.1 s units
pub const VMIN:   usize = 6;    // min bytes for read()
pub const VSTART: usize = 8;    // Ctrl+Q — go on
pub const VSTOP:  usize = 9;    // Ctrl+S — stop output
pub const VSUSP:  usize = 10;   // Ctrl+Z → SIGTSTP
pub const VEOL:   usize = 11;   // another end of line
pub const VWERASE: usize = 14;  // Ctrl+W — erase a word
pub const VLNEXT: usize = 15;   // Ctrl+V — take the next character as it is
pub const VEOL2:  usize = 16;   // one more end of line

// ── On-disk / in-memory struct ────────────────────────────────────────────

/// POSIX termios (matching Linux kernel layout for interoperability).
/// C libraries have a longer one with more `c_cc`, and convert.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Termios {
    pub c_iflag: u32,
    pub c_oflag: u32,
    pub c_cflag: u32,
    pub c_lflag: u32,
    pub c_line:  u8,
    pub c_cc: [u8; 19],
}
const _: () = assert!(size_of::<Termios>() == 36);

/// Window size returned by TIOCGWINSZ.
#[repr(C)]
#[derive(Clone, Copy, PartialEq)]
pub struct Winsize {
    pub ws_row:    u16,  // rows in characters
    pub ws_col:    u16,  // columns in characters
    pub ws_xpixel: u16,  // width in pixels
    pub ws_ypixel: u16,  // height in pixels
}

impl Termios {
    /// "Cooked" (canonical), as on Linux.
    pub const DEFAULT: Self = {
        let mut c_cc = [0u8; 19];
        c_cc[VINTR]   = 3;    // Ctrl+C
        c_cc[VQUIT]   = 28;   // Ctrl+\
        c_cc[VERASE]  = 127;  // DEL
        c_cc[VKILL]   = 21;   // Ctrl+U
        c_cc[VEOF]    = 4;    // Ctrl+D
        c_cc[VMIN]    = 1;
        c_cc[VSTART]  = 17;   // Ctrl+Q
        c_cc[VSTOP]   = 19;   // Ctrl+S
        c_cc[VSUSP]   = 26;   // Ctrl+Z
        c_cc[VWERASE] = 23;   // Ctrl+W
        c_cc[VLNEXT]  = 22;   // Ctrl+V
        Self {
            c_iflag: ICRNL | IXON,
            c_oflag: OPOST | ONLCR,
            c_cflag: 0x00BF,     // 38400 baud, CS8 | CREAD
            c_lflag: ISIG | ICANON | ECHO | ECHOE | ECHOK | ECHOCTL | ECHOKE | IEXTEN,
            c_line:  0,
            c_cc,
        }
    };
}

/// Default terminal size — 80×24 text, 720×384 pixels.
const DEFAULT_WINSIZE: Winsize = Winsize {
    ws_row: 24, ws_col: 80, ws_xpixel: 720, ws_ypixel: 384,
};

// ── Global TTY state ──────────────────────────────────────────────────────

struct TtyState {
    termios: Termios,
    winsize: Winsize,
}

/// The process group in front, for Ctrl+C and Ctrl+Z; 0 if none was named.
static FOREGROUND: AtomicU32 = AtomicU32::new(0);
/// Ctrl+Z was pressed. The keyboard's interrupt only notes it.
static SUSPEND: AtomicBool = AtomicBool::new(false);

pub fn set_foreground(group: Pid) { FOREGROUND.store(group as u32, Relaxed); }

/// The process group in front, if there still is one.
pub fn foreground() -> Option<Pid> {
    let group = FOREGROUND.load(Relaxed) as Pid;
    scheduler::group_exists(group, 0).then_some(group)
}

/// Whether this key stops the program in front, which does not get it then.
pub fn suspends(key: u8) -> bool {
    let t = unsafe { &(*(&raw const TTY)).termios };
    let yes = t.c_lflag & ISIG != 0 && key != 0 && key == t.c_cc[VSUSP] && FOREGROUND.load(Relaxed) != 0;
    if yes { SUSPEND.store(true, Relaxed); }
    yes
}

pub fn suspend_if_asked() {
    if SUSPEND.swap(false, Relaxed) && let Some(group) = foreground() { unsafe { scheduler::signal_group(group, scheduler::SIGTSTP); } }
}

static mut TTY: TtyState = TtyState { termios: Termios::DEFAULT, winsize: DEFAULT_WINSIZE };

// ── Public ioctl handler ──────────────────────────────────────────────────

/// Handle an `ioctl(fd, request, arg)` call.
///
/// `fd` 0/1/2 (or any tty-like fd) routes here.
/// Returns 0 on success, negative error on failure.
///
/// # Safety
/// `arg` is a raw user-space pointer; caller must validate it points to a
/// valid `Termios` or `Winsize` buffer in user space.
pub unsafe fn ioctl(fd: i32, request: u64, arg: u64) -> i64 {
    let _ = fd; // for now all fds share one global TTY

    let state = &raw mut TTY;

    match request {
        // TCGETS — copy current termios into user buffer
        TCGETS => {
            if let Err(_) = crate::kernel::syscall_core::validate_user_room(
                arg, core::mem::size_of::<Termios>() as u64,
            ) {
                return -1; // EINVAL
            }
            unsafe {
                core::ptr::write_unaligned(arg as *mut Termios, (*state).termios);
            }
            0
        }

        // TCSETS / TCSETSW / TCSETSF — update termios from user buffer
        TCSETS | TCSETSW | TCSETSF => {
            if let Err(_) = crate::kernel::syscall_core::validate_user_range(
                arg, core::mem::size_of::<Termios>() as u64,
            ) {
                return -1; // EINVAL
            }
            let new_termios = unsafe { core::ptr::read_unaligned(arg as *const Termios) };
            unsafe { (*state).termios = new_termios; }
            0
        }

        // TIOCGWINSZ — copy window size into user buffer
        TIOCGWINSZ => {
            if let Err(_) = crate::kernel::syscall_core::validate_user_room(
                arg, core::mem::size_of::<Winsize>() as u64,
            ) {
                return -1; // EINVAL
            }
            unsafe {
                core::ptr::write_unaligned(arg as *mut Winsize, (*state).winsize);
            }
            0
        }

        // TIOCSWINSZ — update window size from user buffer
        TIOCSWINSZ => {
            if let Err(_) = crate::kernel::syscall_core::validate_user_range(
                arg, core::mem::size_of::<Winsize>() as u64,
            ) {
                return -1; // EINVAL
            }
            let ws = unsafe { core::ptr::read_unaligned(arg as *const Winsize) };
            unsafe { (*state).winsize = ws; }
            0
        }

        // TIOCGPGRP — get foreground process group. Whoever asks is in it: a
        // shell with job control waits until that is so.
        TIOCGPGRP => {
            if let Err(_) = crate::kernel::syscall_core::validate_user_room(arg, 4) {
                return -1;
            }
            let (_, group, _) = crate::kernel::scheduler::current_ids();
            unsafe { core::ptr::write_unaligned(arg as *mut u32, group as u32); }
            0
        }

        // TIOCSPGRP — say which process group is in front
        TIOCSPGRP => match unsafe { crate::kernel::proc::signals::get::<u32>(arg) } {
            Ok(group) => { set_foreground(group as Pid); 0 }
            Err(e) => e,
        },

        _ => {
            // Unknown ioctl — not supported
            -1 // EINVAL
        }
    }
}

/// Returns `true` if the TTY is in canonical (line-buffered) mode.
pub fn is_canonical() -> bool {
    unsafe { TTY.termios.c_lflag & ICANON != 0 }
}

/// Does a program get `\n` for the Enter key?
pub fn is_enter_newline() -> bool {
    unsafe { (*(&raw const TTY)).termios.c_iflag & ICRNL != 0 }
}

/// Is the terminal to show what is typed? Not if the program does that, or wants it
/// hidden; OxideOS's own programs take single keys and show them themselves.
#[allow(dead_code)] // the headless build has no Terminal
pub fn shows_typing() -> bool { is_echo() && is_canonical() && crate::kernel::stdin::read_as_file() }

#[allow(dead_code)]
pub fn reset() { unsafe { TTY.termios = Termios::DEFAULT; } }

/// Returns `true` if echo is enabled.
pub fn is_echo() -> bool {
    unsafe { TTY.termios.c_lflag & ECHO != 0 }
}
