//! Pseudo-terminals: a terminal whose keyboard and screen are a program, such
//! as an SSH server. That program holds the master end, from `/dev/ptmx`; the
//! programs that run in the terminal hold the slave end, `/dev/pts/N`.
//!
//! What is written to the master is typed: it is echoed, edited until Enter
//! and turned into signals, as `termios` says. What is written to the slave is
//! shown: the master reads it.
//!
//! The ends are kernel objects (`kobj.rs`), so waiting works as it does for
//! those: nothing here waits, and whatever changes is announced.

extern crate alloc;
use alloc::{boxed::Box, collections::VecDeque, vec::Vec};

use super::kobj::{EAGAIN, EBADF, EINVAL, ENOSPC, EPERM, ERR, HUP, IN, OUT};
use crate::kernel::fs::EIO;
use crate::kernel::scheduler::{self, Pid, wake_event_waiters, SIGCONT, SIGHUP, SIGINT, SIGQUIT, SIGTSTP};
use crate::kernel::sys::linux::{get, put};
use crate::kernel::tty::*;

const ENOTTY: i64 = -25;
const SIGWINCH: u8 = 28;

const MAX_PTYS: usize = 64;
/// Typed bytes that may wait to be read; more are not taken from the master.
const INPUT: usize = 16 * 1024;
/// The longest line that can be edited. What is typed beyond that is lost.
const LINE: usize = 4095;
/// While this much waits to be shown, writing to the slave waits.
const OUTPUT: usize = 16 * 1024;
/// A write is taken as a whole, up to this size.
const WRITE: usize = 64 * 1024;

struct Pty {
    termios:    Termios,
    winsize:    Winsize,
    input:      VecDeque<u8>,
    /// Lengths of the complete lines at the start of `input` (ICANON only). A
    /// line of length 0 is an end of file.
    lines:      VecDeque<usize>,
    /// All of them together; the rest of `input` is still being edited.
    complete:   usize,
    /// The next byte is typed as it is (after Ctrl+V).
    literal:    bool,
    output:     VecDeque<u8>,
    /// By Ctrl+S.
    stopped:    bool,
    master:     bool,
    /// Descriptors' worth of slaves, and whether there ever was one.
    slaves:     u32,
    used:       bool,
    /// Nobody can open the slave until the master allows it (TIOCSPTLCK).
    locked:     bool,
    /// The session this is the controlling terminal of, and the process group
    /// that Ctrl+C is for; 0 = none.
    session:    Pid,
    foreground: Pid,
    /// Counts what happened, for edge-triggered epoll.
    version:    u32,
    /// Of the file in `/dev/pts`: permissions, user, group.
    owner:      (u32, u32, u32),
}

static mut PTYS: Vec<Option<Box<Pty>>> = Vec::new();

fn ptys() -> &'static mut Vec<Option<Box<Pty>>> { unsafe { &mut *(&raw mut PTYS) } }
fn get_pty(n: usize) -> Option<&'static mut Pty> { ptys().get_mut(n)?.as_deref_mut() }

/// A new terminal, with its master open. It belongs to whoever opens it. Returns its number.
pub fn create() -> Result<usize, i64> {
    let (user, group) = crate::kernel::proc::ids::effective();
    let pty = Some(Box::new(Pty {
        termios: Termios::DEFAULT, winsize: Winsize { ws_row: 0, ws_col: 0, ws_xpixel: 0, ws_ypixel: 0 },
        input: VecDeque::new(), lines: VecDeque::new(), complete: 0, literal: false, output: VecDeque::new(), stopped: false,
        master: true, slaves: 0, used: false, locked: true, session: 0, foreground: 0, version: 0,
        owner: (0o620, user, group),
    }));
    let table = ptys();
    if let Some(n) = table.iter().position(|p| p.is_none()) { table[n] = pty; return Ok(n); }
    if table.len() == MAX_PTYS { return Err(ENOSPC); }
    table.push(pty);
    Ok(table.len() - 1)
}

/// The desktop's Terminal is the master of this one, and `first` the first program in it.
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
pub fn give(n: usize, first: Pid, user: u32, group: u32) {
    let Some(p) = get_pty(n) else { return };
    (p.locked, p.session, p.foreground, p.owner) = (false, first, first, (0o620, user, group));
    p.termios.c_iflag |= IUTF8;
}

#[cfg_attr(not(feature = "gui"), allow(dead_code))]
pub fn set_size(n: usize, cols: usize, rows: usize) {
    let Some(p) = get_pty(n) else { return };
    let new = Winsize { ws_row: rows as u16, ws_col: cols as u16, ws_xpixel: cols as u16 * 8, ws_ypixel: rows as u16 * 18 };
    if new != core::mem::replace(&mut p.winsize, new) && p.foreground != 0 { unsafe { scheduler::signal_group(p.foreground, SIGWINCH); } }
}

/// Whether `/dev/pts/n` is there.
pub fn exists(n: usize) -> bool { get_pty(n).is_some_and(|p| p.master) }
pub fn numbers() -> impl Iterator<Item = usize> { (0..ptys().len()).filter(|&n| exists(n)) }

pub fn owner(n: usize) -> Option<(u32, u32, u32)> { get_pty(n).filter(|p| p.master).map(|p| p.owner) }
pub fn set_mode(n: usize, mode: u32) { if let Some(p) = get_pty(n) { p.owner.0 = mode; } }
/// All ones: leave it.
pub fn set_owner(n: usize, uid: u32, gid: u32) {
    let Some(p) = get_pty(n) else { return };
    if uid != !0 { p.owner.1 = uid; }
    if gid != !0 { p.owner.2 = gid; }
}

pub fn open_slave(n: usize) -> Result<(), i64> {
    let p = get_pty(n).filter(|p| p.master).ok_or(EIO)?;
    if p.locked { return Err(EIO); }
    p.slaves += 1;
    p.used = true;
    p.changed();
    Ok(())
}

/// The last descriptor of one opening of the slave was closed.
pub fn close_slave(n: usize) {
    let Some(p) = get_pty(n) else { return };
    p.slaves -= 1;
    p.changed();
    if p.slaves == 0 && !p.master { ptys()[n] = None; }
}

/// The master is closed: the line is dead, and the programs there are told.
pub fn close_master(n: usize) {
    let Some(p) = get_pty(n) else { return };
    p.master = false;
    p.changed();
    let (session, foreground) = (core::mem::take(&mut p.session), core::mem::take(&mut p.foreground));
    if p.slaves == 0 { ptys()[n] = None; }
    if session == 0 { return; }
    unsafe {
        scheduler::send_signal(session, SIGHUP);
        scheduler::send_signal(session, SIGCONT);
        if foreground != session { scheduler::signal_group(foreground, SIGHUP); }
    }
}

/// The controlling terminal of a session.
pub fn of_session(session: Pid) -> Option<usize> {
    if session == 0 { return None; }
    ptys().iter().position(|p| p.as_ref().is_some_and(|p| p.session == session))
}

/// The first process of a session has ended, or gives up its terminal.
pub fn leave(session: Pid) {
    let Some(p) = of_session(session).and_then(get_pty) else { return };
    let foreground = core::mem::take(&mut p.foreground);
    p.session = 0;
    if foreground != 0 { unsafe { scheduler::signal_group(foreground, SIGHUP); } }
}

/// Make this the controlling terminal of the calling process's session, if the
/// process is the first of a session that has none.
pub fn adopt(n: usize) -> i64 {
    let (pid, group, session) = scheduler::current_ids();
    let Some(p) = get_pty(n) else { return EIO };
    if p.session == session && session != 0 { return 0; }
    if session != pid || of_session(session).is_some() || p.session != 0 { return EPERM; }
    p.session = session;
    p.foreground = group;
    0
}

pub fn read(n: usize, master: bool, buf: &mut [u8]) -> i64 {
    match get_pty(n) {
        None => EBADF,
        Some(p) if master => p.read_master(buf),
        Some(p) => {
            let (_, group, session) = scheduler::current_ids();
            if p.session == session && session != 0 && p.foreground != 0 && p.foreground != group {
                return unsafe { scheduler::reads_from_behind() }.unwrap_or(EAGAIN);
            }
            p.read_slave(buf)
        }
    }
}

pub fn write(n: usize, master: bool, buf: &[u8]) -> i64 {
    match get_pty(n) {
        None => EBADF,
        Some(p) if master => p.write_master(buf),
        Some(p) => p.write_slave(buf),
    }
}

/// Nanoseconds after which a read of the slave gives up. `None`: it doesn't.
pub fn read_timeout(n: usize) -> Option<u64> {
    let p = get_pty(n)?;
    let [min, time] = [VMIN, VTIME].map(|k| p.termios.c_cc[k]);
    (!p.canonical() && min == 0 && time > 0).then_some(time as u64 * 100_000_000)
}

/// What `poll` says, and the count of changes.
pub fn readiness(n: usize, master: bool) -> (u32, u32) {
    let Some(p) = get_pty(n) else { return (super::kobj::NVAL, 0) };
    let bits = |readable: bool, writable: bool| (if readable { IN } else { 0 }) | (if writable { OUT } else { 0 });
    let bits = if master {
        bits(!p.output.is_empty(), p.takes_input()) | if p.used && p.slaves == 0 { HUP } else { 0 }
    } else if !p.master {
        IN | OUT | ERR | HUP
    } else {
        bits(p.available() >= p.wanted().max(1) || !p.lines.is_empty(), !p.stopped && p.output.len() < OUTPUT)
    };
    (bits, p.version)
}

impl Pty {
    fn changed(&mut self) {
        self.version = self.version.wrapping_add(1);
        wake_event_waiters();
    }

    fn canonical(&self) -> bool { self.termios.c_lflag & ICANON != 0 }
    fn local(&self, flag: u32) -> bool { self.termios.c_lflag & flag != 0 }

    // ── The slave ───────────────────────────────────────────────────────────

    /// Bytes the next read may return.
    fn available(&self) -> usize {
        if self.canonical() { self.lines.front().copied().unwrap_or(0) } else { self.input.len() }
    }

    /// Bytes that must be there for a read without line editing (VMIN).
    fn wanted(&self) -> usize {
        let [min, time] = [VMIN, VTIME].map(|k| self.termios.c_cc[k] as usize);
        if time > 0 { min.min(1) } else { min }
    }

    fn read_slave(&mut self, buf: &mut [u8]) -> i64 {
        let there = self.available();
        if self.canonical() {
            if self.lines.is_empty() { return if self.master { EAGAIN } else { 0 }; }
        } else if self.master && there < self.wanted().min(buf.len()) || there == 0 {
            let poll_only = self.termios.c_cc[VMIN] == 0 && self.termios.c_cc[VTIME] == 0;
            return if !self.master || poll_only { 0 } else { EAGAIN };
        }
        let n = there.min(buf.len());
        for (to, from) in buf.iter_mut().zip(self.input.drain(..n)) { *to = from; }
        if self.canonical() {
            if n == there { self.lines.pop_front(); } else { self.lines[0] -= n; }
            self.complete -= n;
        }
        self.changed();
        n as i64
    }

    fn write_slave(&mut self, buf: &[u8]) -> i64 {
        if !self.master { return EIO; }
        if buf.is_empty() { return 0; }
        if self.stopped || self.output.len() >= OUTPUT { return EAGAIN; }
        let buf = &buf[..buf.len().min(WRITE)];
        for &b in buf { self.show(b); }
        self.changed();
        buf.len() as i64
    }

    /// Put a byte on the screen.
    fn show(&mut self, b: u8) {
        let flags = self.termios.c_oflag;
        match b {
            b'\n' if flags & (OPOST | ONLCR) == OPOST | ONLCR => self.output.extend(b"\r\n"),
            b'\r' if flags & (OPOST | OCRNL) == OPOST | OCRNL => self.output.push_back(b'\n'),
            _ => self.output.push_back(b),
        }
    }

    // ── The master ──────────────────────────────────────────────────────────

    fn read_master(&mut self, buf: &mut [u8]) -> i64 {
        if self.output.is_empty() { return if self.used && self.slaves == 0 { EIO } else { EAGAIN }; }
        let n = self.output.len().min(buf.len());
        for (to, from) in buf.iter_mut().zip(self.output.drain(..n)) { *to = from; }
        self.changed();
        n as i64
    }

    /// While a line is being edited there is always room: for its end.
    fn takes_input(&self) -> bool {
        self.lines.is_empty() && self.canonical() || self.input.len() < INPUT && self.lines.len() < INPUT
    }

    fn write_master(&mut self, buf: &[u8]) -> i64 {
        let mut n = 0;
        while n < buf.len() && self.takes_input() {
            self.typed(buf[n]);
            n += 1;
        }
        if n == 0 && !buf.is_empty() { return EAGAIN; }
        self.changed();
        n as i64
    }

    /// Length of the line that is being edited.
    fn unfinished(&self) -> usize { self.input.len() - self.complete }

    /// What was typed can be read now.
    fn end_line(&mut self) {
        self.lines.push_back(self.unfinished());
        self.complete = self.input.len();
    }

    fn typed(&mut self, mut b: u8) {
        let input = self.termios.c_iflag;
        if input & ISTRIP != 0 { b &= 0x7F; }
        if core::mem::take(&mut self.literal) { return self.keep(b); }
        match b {
            b'\r' if input & IGNCR != 0 => return,
            b'\r' if input & ICRNL != 0 => b = b'\n',
            b'\n' if input & INLCR != 0 => b = b'\r',
            _ => {}
        }
        let cc = self.termios.c_cc;
        let is = |key: usize| cc[key] != 0 && cc[key] == b;
        if input & IXON != 0 && (is(VSTART) || is(VSTOP)) {
            self.stopped = is(VSTOP);
            return;
        }
        if self.local(ISIG) {
            for (key, signum) in [(VINTR, SIGINT), (VQUIT, SIGQUIT), (VSUSP, SIGTSTP)] {
                if !is(key) { continue; }
                if !self.local(NOFLSH) { self.flush(true, true); }
                self.stopped = false;
                if self.local(ECHO) { self.echo(b); }
                if self.foreground != 0 { unsafe { scheduler::signal_group(self.foreground, signum); } }
                return;
            }
        }
        if !self.canonical() { return self.keep(b); }

        let extended = self.local(IEXTEN);
        if is(VERASE) {
            self.erase();
        } else if is(VWERASE) && extended {
            let blank = |b: Option<&u8>| b.is_some_and(|b| *b == b' ' || *b == b'\t');
            while self.unfinished() > 0 && blank(self.input.back()) { self.erase(); }
            while self.unfinished() > 0 && !blank(self.input.back()) { self.erase(); }
        } else if is(VKILL) {
            while self.unfinished() > 0 { self.erase(); }
        } else if is(VLNEXT) && extended {
            self.literal = true;
        } else if is(VEOF) {
            self.end_line();
        } else if b == b'\n' || is(VEOL) || is(VEOL2) && extended {
            if self.local(ECHO) { self.echo(b); } else if b == b'\n' && self.local(ECHONL) { self.show(b); }
            self.input.push_back(b);
            self.end_line();
        } else {
            self.keep(b);
        }
    }

    fn keep(&mut self, b: u8) {
        if self.canonical() && self.unfinished() >= LINE { return; }
        if self.local(ECHO) { self.echo(b); }
        self.input.push_back(b);
    }

    /// Show what was typed; control characters as `^C`.
    fn echo(&mut self, b: u8) {
        // Someone types and never looks: the kernel's memory must not fill up.
        if self.output.len() > 4 * OUTPUT + 2 * WRITE { return; }
        if self.is_shown_as_two(b) {
            self.output.extend([b'^', b ^ 0x40]);
        } else { self.show(b); }
    }

    fn is_shown_as_two(&self, b: u8) -> bool {
        self.local(ECHOCTL) && (b < 32 || b == 127) && !matches!(b, b'\t' | b'\n')
    }

    /// Take back the last character of the unfinished line.
    fn erase(&mut self) {
        if self.unfinished() == 0 { return; }
        let mut b = self.input.pop_back().unwrap();
        // All bytes of a UTF-8 character
        while self.termios.c_iflag & IUTF8 != 0 && b & 0xC0 == 0x80 && self.unfinished() > 0 {
            b = self.input.pop_back().unwrap();
        }
        if !self.local(ECHO) { return; }
        if !self.local(ECHOE) { return self.echo(self.termios.c_cc[VERASE]); }
        for _ in 0..if self.is_shown_as_two(b) { 2 } else { 1 } { self.output.extend(b"\x08 \x08"); }
    }

    fn flush(&mut self, input: bool, output: bool) {
        if input { self.input.clear(); self.lines.clear(); self.complete = 0; self.literal = false; }
        if output { self.output.clear(); }
    }

    fn set_termios(&mut self, new: Termios) {
        let before = self.canonical();
        self.termios = new;
        if before && !self.canonical() {
            self.lines.clear(); // all of it can be read now
            self.complete = 0;
        } else if !before && self.canonical() && !self.input.is_empty() {
            self.end_line();
        }
        if new.c_iflag & IXON == 0 { self.stopped = false; }
        self.changed();
    }
}

/// `ioctl` on either end. Both have the same settings.
pub unsafe fn ioctl(n: usize, master: bool, request: u32, arg: u64) -> i64 {
    let Some(p) = get_pty(n) else { return EBADF };
    let (pid, _, session) = scheduler::current_ids();
    // Only the programs in the terminal, and its master, know about its session.
    let controls = p.session != 0 && (master || p.session == session);
    let result = unsafe { match request as u64 {
        TCGETS => put(arg, p.termios),
        TCSETS | TCSETSW | TCSETSF => get(arg).map(|new| {
            if request as u64 == TCSETSF { p.flush(true, false); }
            p.set_termios(new);
        }),
        TIOCGWINSZ => put(arg, p.winsize),
        TIOCSWINSZ => get(arg).map(|new| {
            if new != core::mem::replace(&mut p.winsize, new) && p.foreground != 0 {
                scheduler::signal_group(p.foreground, SIGWINCH);
            }
        }),
        TIOCGPGRP if controls => put(arg, p.foreground as i32),
        TIOCGSID  if controls => put(arg, p.session as i32),
        TIOCSPGRP if controls => get::<i32>(arg).and_then(|group| match Pid::try_from(group) {
            Ok(group) if scheduler::group_exists(group, p.session) => { p.foreground = group; Ok(()) }
            Ok(_)  => Err(EPERM),
            Err(_) => Err(EINVAL),
        }),
        TIOCSCTTY if !master => return adopt(n),
        TIOCNOTTY if controls && !master => {
            // The others in the session keep theirs unless its first process asks.
            if pid == session { leave(session); }
            Ok(())
        }
        TIOCGPTN if master => put(arg, n as i32),
        TIOCSPTLCK if master => get::<i32>(arg).map(|on| p.locked = on != 0),
        FIONREAD => put(arg, if master { p.output.len() } else { p.available() } as i32),
        TIOCOUTQ => put(arg, if master { 0 } else { p.output.len() } as i32),
        // tcdrain, tcsendbreak and tcflow
        TCSBRK | TCSBRKP | TCXONC => Ok(()),
        // tcflush. What the slave wrote is what the master is yet to read.
        TCFLSH if arg <= 2 => {
            let (input, output) = (arg != 1, arg != 0);
            if master { p.flush(output, input) } else { p.flush(input, output) }
            p.changed();
            Ok(())
        }
        TCFLSH => Err(EINVAL),
        _ => Err(ENOTTY),
    } };
    result.err().unwrap_or(0)
}
