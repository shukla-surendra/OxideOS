//! When the next wait is over, and whose timer says so.
//!
//! The kernel's own clock ticks every 10 ms. That is often enough to share the cores, but a
//! program that waits for a millisecond must not wait for ten. So a wait ends at a time in
//! nanoseconds (`timer::nanos`), and for the earliest of all one core's timer comes between
//! the ticks.
//!
//! All of this is for who has the kernel's lock.

use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

use super::scheduler;
use crate::kernel::{smp, timer};

/// Length of a timer tick, in nanoseconds.
pub const TICK_NS: u64 = 10_000_000;
/// Nobody gets a timer earlier than this from now. What comes again and again every few
/// nanoseconds would otherwise keep a core busy with nothing but interrupts. As on Linux.
const SOONEST: u64 = 50_000;

/// Nothing is due before.
static EARLIEST: AtomicU64 = AtomicU64::new(u64::MAX);
/// When the first of the cores' timers that were set for a wait comes.
static RINGS: AtomicU64 = AtomicU64::new(u64::MAX);

/// The beginning of the next tick, for what is only looked at from time to time.
pub fn next_tick() -> u64 { (timer::nanos() / TICK_NS + 1) * TICK_NS }

/// The time `ns` nanoseconds from now.
pub fn after(ns: u64) -> u64 { timer::nanos().saturating_add(ns) }

/// Something has to be done at `time`; `u64::MAX`: never.
pub fn at(time: u64) {
    if time < EARLIEST.load(Relaxed) { EARLIEST.store(time, Relaxed); }
    set_timer();
}

/// All was looked at, and nothing else is due before `time`.
pub fn all_until(time: u64) {
    EARLIEST.store(time, Relaxed);
    set_timer();
}

pub fn is_now() -> bool { timer::nanos() >= EARLIEST.load(Relaxed) }

/// Have this core's timer come for the earliest, unless one does already.
fn set_timer() {
    let time = EARLIEST.load(Relaxed);
    if time >= RINGS.load(Relaxed) { return; }
    let time = time.max(after(SOONEST));
    if time >= RINGS.load(Relaxed) { return; }
    RINGS.store(time, Relaxed);
    smp::this().ring = time;
    timer::arm(time);
}

/// This core's timer has come, for a tick or for a wait: set it again.
pub fn timer_came() {
    let ring = &mut smp::this().ring;
    if *ring <= timer::nanos() {
        if RINGS.load(Relaxed) == *ring { RINGS.store(u64::MAX, Relaxed); }
        *ring = u64::MAX;
    }
    timer::arm(*ring);
    // What it was set for may have ended before, and the next has no timer yet.
    if !is_now() { set_timer(); }
}

/// After an interrupt: wake those whose time has come. If the kernel was interrupted, which
/// may be in the middle of something, another core does so. One that rests does it itself next,
/// but the first has the desktop or the console to look after before that.
pub unsafe fn look(in_program: bool) {
    if !is_now() { return; }
    if in_program { unsafe { scheduler::wake_due(); } } else if !smp::is_idle() || smp::this().id == 0 { smp::ask_another(); }
}
