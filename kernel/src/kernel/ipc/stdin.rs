//! Global stdin ring buffer.
//!
//! The keyboard ISR pushes every printable key (and Enter/Backspace) here.
//! User programs drain it via the GetChar syscall or Read(fd=0).

const BUF_SIZE: usize = 256;

static mut BUF:  [u8; BUF_SIZE] = [0; BUF_SIZE];
static mut HEAD: usize = 0; // next read position
static mut TAIL: usize = 0; // next write position

/// Push one byte. Called from the keyboard ISR — no locks needed on x86
/// single-core since interrupts are disabled during ISR execution.
pub fn push(ch: u8) {
    unsafe {
        let next = (TAIL + 1) % BUF_SIZE;
        if next != HEAD {          // only if not full
            BUF[TAIL] = ch;
            TAIL = next;
        }
    }
}

/// Whether the window in front reads from here. The desktop keeps this current,
/// so that what is typed into one window doesn't also reach a shell in another.
static OPEN: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(true);

pub fn set_open(open: bool) { OPEN.store(open, core::sync::atomic::Ordering::Relaxed); }

/// Whether the last who wanted something typed did it with `read`, as Linux programs do.
static AS_FILE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(true);

pub fn note_reader(as_file: bool) { AS_FILE.store(as_file, core::sync::atomic::Ordering::Relaxed); }
pub fn read_as_file() -> bool { AS_FILE.load(core::sync::atomic::Ordering::Relaxed) }

/// Does a program that reads get whole lines? Not one that takes single keys.
fn by_line() -> bool { read_as_file() && crate::kernel::tty::is_canonical() }

/// Byte `i` of what is waiting.
fn waiting(i: usize) -> u8 { unsafe { BUF[(HEAD + i) % BUF_SIZE] } }

/// The length of the first line that is waiting, with its end: Enter or Ctrl+D.
/// A line that fills the buffer is given out as it is.
fn first_line() -> Option<usize> {
    let n = available();
    (0..n).find(|i| matches!(waiting(*i), b'\n' | 4)).map(|i| i + 1).or((n == BUF_SIZE - 1).then_some(n))
}

/// Is there something to read?
pub fn is_ready() -> bool { if by_line() { first_line().is_some() } else { available() > 0 } }

/// For a program that reads the console as a file. `None`: nothing yet; 0: the end.
pub fn read(buf: &mut [u8]) -> Option<usize> {
    if buf.is_empty() { return Some(0); }
    note_reader(true);
    if !by_line() {
        // Enter is `\n` here. A program that turned that off wants what the key sends:
        // nano takes `\n` for Ctrl+J.
        buf[0] = take().map(|c| if c == b'\n' && !crate::kernel::tty::is_enter_newline() { b'\r' } else { c })?;
        return Some(1);
    }
    if !may_take() { return None; }
    let len = first_line()?;
    // Backspace takes back a character, Ctrl+U and Ctrl+C all of the line.
    let (mut line, mut n) = ([0u8; BUF_SIZE], 0usize);
    for i in 0..len {
        match waiting(i) {
            8 | 127 => n = n.saturating_sub(1),
            3 | 21 => n = 0,
            4 => {}
            c => { line[n] = c; n += 1; }
        }
    }
    // What does not fit stays, in front of what was typed after it.
    let given = n.min(buf.len());
    buf[..given].copy_from_slice(&line[..given]);
    unsafe {
        HEAD = (HEAD + len - (n - given)) % BUF_SIZE;
        for (i, c) in line[given..n].iter().enumerate() { BUF[(HEAD + i) % BUF_SIZE] = *c; }
    }
    Some(given)
}

/// A byte from the keyboard.
pub fn typed(ch: u8) {
    if !OPEN.load(core::sync::atomic::Ordering::Relaxed) { return; }
    if crate::kernel::tty::suspends(ch) { return; }
    show(ch);
    push(ch);
}

/// On the text console: what is typed while a program reads whole lines appears there, as
/// on any terminal. The desktop's Terminal does this itself.
pub fn show(ch: u8) {
    use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    static TYPED: AtomicUsize = AtomicUsize::new(0);
    if cfg!(feature = "gui") { return; }
    if !crate::kernel::tty::shows_typing() { TYPED.store(0, Relaxed); return; }
    let n = TYPED.load(Relaxed);
    let (text, n): (&[u8], usize) = match ch {
        b'\n' => (b"\n", 0),
        8 | 127 if n > 0 => (b"\x08 \x08", n - 1),
        b' '..=b'~' => (core::slice::from_ref(&ch), n + 1),
        _ => return,
    };
    for b in text { unsafe { crate::kernel::serial::SERIAL_PORT.write_byte(*b); } }
    TYPED.store(n, Relaxed);
}

/// Pop one byte. Returns `None` if the buffer is empty.
pub fn pop() -> Option<u8> {
    unsafe {
        if HEAD == TAIL { return None; }
        let ch = BUF[HEAD];
        HEAD = (HEAD + 1) % BUF_SIZE;
        Some(ch)
    }
}

/// The same for the running process, if that belongs to whoever types there.
pub fn take() -> Option<u8> { if may_take() { pop() } else { None } }

fn may_take() -> bool {
    use crate::kernel::{proc::ids, scheduler::SCHED, smp::current_proc};
    ids::is_owner() || unsafe { (*(&raw const SCHED)).tasks[current_proc()].seat }
}

/// Discard everything typed so far.
pub fn clear() {
    unsafe { HEAD = TAIL; }
}

/// Number of bytes currently available.
pub fn available() -> usize {
    unsafe { (TAIL + BUF_SIZE - HEAD) % BUF_SIZE }
}
