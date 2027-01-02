//! `timer_create` and its kin: timers of a program that send a signal when they are due.

use super::due;
use super::scheduler::{self, Pid};
use crate::kernel::smp::current_proc;
use crate::kernel::sys::linux::{get, put};
use crate::kernel::sys::linux_entry::Call;

const EAGAIN: i64 = -11;
const EINVAL: i64 = -22;
const MANY: usize = 256;
const SECOND: u64 = 1_000_000_000;

#[derive(Clone, Copy)]
struct Timer {
    /// The process, or 0 if this place is free.
    owner:  Pid,
    /// The thread that gets the signal, or 0: any.
    thread: Pid,
    signum: u8,
    /// Handed to the handler.
    value:  u64,
    /// When it is due and how often after that, in nanoseconds. 0: not.
    due:    u64,
    every:  u64,
    /// The signal was sent and not yet taken; so many more were due since.
    sent:   bool,
    /// Its times are those of the clock on the wall.
    wall:   bool,
    missed: u32,
}

static mut TIMERS: [Timer; MANY] = [Timer { owner: 0, thread: 0, signum: 0, value: 0, due: 0, every: 0, sent: false, wall: false, missed: 0 }; MANY];
/// Places from here on were never used.
static mut USED: usize = 0;

fn all() -> &'static mut [Timer] { unsafe { &mut (&mut *(&raw mut TIMERS))[..USED] } }

/// The process ended, is a new one, or runs another program.
pub fn forget(owner: Pid) { for t in all() { if t.owner == owner { t.owner = 0; } } }

/// Send the signals that are due, and tell when the next is.
pub unsafe fn send_due(now: u64) -> u64 {
    for t in all().iter_mut().filter(|t| t.owner != 0 && t.due != 0 && now >= t.due) {
        let more = if t.every == 0 { 0 } else { (now - t.due) / t.every };
        t.due = if t.every == 0 { 0 } else { t.due + (more + 1) * t.every };
        t.missed = if t.sent { t.missed.saturating_add(1) } else { 0 }.saturating_add(more.min(u32::MAX as u64) as u32);
        t.sent = true;
        if t.signum == 0 { continue; } // the program only looks at the time left
        unsafe { if t.thread != 0 { scheduler::send_signal_to_thread(t.thread, t.signum); } else { scheduler::send_signal(t.owner, t.signum); } }
    }
    all().iter().filter(|t| t.owner != 0 && t.due != 0).map(|t| t.due).min().unwrap_or(u64::MAX)
}

/// If a timer sent this signal, which is being taken: the words of `siginfo_t` that tell
/// the timer's number with how many it missed, and its value.
pub fn taken(owner: Pid, signum: u8) -> Option<(u64, u64)> {
    let (i, t) = all().iter_mut().enumerate().find(|(_, t)| t.owner == owner && t.signum == signum && t.sent)?;
    t.sent = false;
    Some((i as u64 | (t.missed as u64) << 32, t.value))
}

fn create(c: &Call, me: Pid) -> Result<i64, i64> {
    // struct sigevent: value, signal, how to notify, thread
    let (value, signum, how, thread): (u64, u32, u32, u32) = if c.arg(1) == 0 { (0, 14, 0, 0) } else {
        let [value, a, b]: [u64; 3] = unsafe { get(c.arg(1))? };
        (value, a as u32, (a >> 32) as u32, b as u32)
    };
    let (signum, thread) = match how {
        0 => (signum, 0),
        1 => (0, 0),
        4 if scheduler::is_thread_of(thread as Pid, me) => (signum, thread as Pid),
        _ => return Err(EINVAL),
    };
    if signum as usize >= scheduler::NSIG || how != 1 && signum == 0 || c.arg(0) > 11 { return Err(EINVAL); }
    let i = match all().iter().position(|t| t.owner == 0) {
        Some(i) => i,
        None => unsafe { if USED == MANY { return Err(EAGAIN); } USED += 1; USED - 1 },
    };
    unsafe { put(c.arg(2), i as u32)?; }
    let wall = matches!(c.arg(0), 0 | 5 | 8 | 11);
    all()[i] = Timer { owner: me, thread, signum: signum as u8, value: if c.arg(1) == 0 { i as u64 } else { value }, due: 0, every: 0, sent: false, wall, missed: 0 };
    Ok(0)
}

pub fn call(c: &Call) -> Option<i64> {
    let number = c.call_number();
    if !(222..=226).contains(&number) { return None; }
    let me = current_proc() as Pid + 1;
    Some((|| {
        if number == 222 { return create(c, me); }
        let t = all().get_mut(c.arg(0) as usize).filter(|t| t.owner == me).ok_or(EINVAL)?;
        let now = crate::kernel::timer::nanos();
        let left = if t.due == 0 { 0 } else { t.due.saturating_sub(now).max(1) };
        let state = [t.every / SECOND, t.every % SECOND, left / SECOND, left % SECOND];
        match number {
            223 => {
                let [every_s, every_ns, first_s, first_ns]: [u64; 4] = unsafe { get(c.arg(2))? };
                if every_ns >= SECOND || first_ns >= SECOND { return Err(EINVAL); }
                let whole = |s: u64, ns: u64| s.saturating_mul(SECOND).saturating_add(ns);
                let first = whole(first_s, first_ns);
                (t.every, t.sent, t.missed) = (whole(every_s, every_ns), false, 0);
                // At a time of the clock, or after a while
                let began = if t.wall { crate::kernel::syscall::realtime_base(now / due::TICK_NS) * SECOND } else { 0 };
                t.due = if first == 0 { 0 } else if c.arg(1) & 1 != 0 { first.saturating_sub(began).max(1) } else { now.saturating_add(first) };
                if t.due != 0 { due::at(t.due); }
                if c.arg(3) != 0 { unsafe { put(c.arg(3), state)?; } }
            }
            224 => unsafe { put(c.arg(1), state)? },
            225 => return Ok(t.missed as i64),
            _ => t.owner = 0,
        }
        Ok(0)
    })().unwrap_or_else(|e| e))
}
