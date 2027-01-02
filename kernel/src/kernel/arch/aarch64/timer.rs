//! ARM generic timer (aarch64 counterpart of the PIT).
//!
//! Two distinct roles, deliberately kept separate:
//!
//!   * **Time source** — `get_ticks` derives ticks from the free-running
//!     `CNTVCT_EL0` counter, scaled to the same 100 Hz rate the x86 PIT driver
//!     reports, so shared code (GUI clock, uptime) works unchanged. This is
//!     monotonic and cannot drift.
//!   * **Tick event** — the virtual timer raises INTID 27 at `TIMER_HZ`, which wakes
//!     `wfi` and ends the time of programs, and in between when a wait is over
//!     (`proc/due.rs`).
//!
//! It is the *virtual* counter and timer, not the physical ones: a hypervisor may catch
//! each access to those. Reading the physical counter took 910 ns in QEMU on a Mac, the
//! virtual one 9 ns, and the kernel looks at the time at every switch. Without a hypervisor
//! they are the same. Programs read it too, see `proc/vdso.rs`.
//!
//! Counting handler invocations as the clock would accumulate error on every
//! late or coalesced interrupt, so the IRQ deliberately does *not* feed
//! `get_ticks` — it only signals that time has passed.

use core::arch::asm;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::kernel::smp;

/// Tick rate shared code assumes (x86 PIT is programmed to the same rate).
pub const TIMER_HZ: u64 = 100;

/// Timer IRQs taken since boot.  Distinct from `get_ticks()` — this counts
/// interrupts actually delivered, which is exactly what proves the GIC works.
static IRQ_COUNT: AtomicU64 = AtomicU64::new(0);

fn counter() -> u64 {
    let cnt: u64;
    unsafe {
        asm!("isb", "mrs {}, cntvct_el0", out(reg) cnt, options(nomem, nostack, preserves_flags));
    }
    cnt
}

fn frequency() -> u64 {
    let frq: u64;
    unsafe {
        asm!("mrs {}, cntfrq_el0", out(reg) frq, options(nomem, nostack, preserves_flags));
    }
    frq
}

/// Ticks since boot at `TIMER_HZ`.
pub unsafe fn get_ticks() -> u64 {
    let frq = frequency();
    if frq == 0 {
        return 0;
    }
    // counter / (freq / HZ) keeps the intermediate math within u64 range.
    counter() / (frq / TIMER_HZ).max(1)
}

/// Nanoseconds since the same moment as `get_ticks`.
pub fn nanos() -> u64 {
    let (now, frq) = (counter(), frequency().max(1));
    now / frq * 1_000_000_000 + now % frq * 1_000_000_000 / frq
}

/// Silence the timer without needing the GIC.
///
/// UEFI (AAVMF) uses the generic timer during firmware execution and can hand
/// the kernel a timer that is still enabled with an interrupt already pending.
/// Unmasking `DAIF.I` in that state takes an immediate interrupt into a
/// handler that is not ready yet, so this runs before the vectors go in.
pub unsafe fn mask() {
    unsafe {
        asm!(
            "msr cntp_ctl_el0, xzr",
            "msr cntv_ctl_el0, xzr",
            "isb",
            options(nomem, nostack, preserves_flags),
        );
    }
}

/// Start the virtual timer firing at `TIMER_HZ`.
///
/// Requires the GIC to be up and INTID 27 enabled; the caller unmasks
/// `DAIF.I` afterwards.
pub unsafe fn init_irq() {
    unsafe {
        arm(u64::MAX);
        // CNTV_CTL_EL0: ENABLE (bit 0) set, IMASK (bit 1) clear.
        asm!(
            "mov {tmp}, #1",
            "msr cntv_ctl_el0, {tmp}",
            "isb",
            tmp = out(reg) _,
            options(nomem, nostack, preserves_flags),
        );
    }
}

/// Wait for the next tick without any interrupt controller, by watching the
/// counter. This keeps a CPU busy, so it is only the fallback.
pub fn spin_until_next_tick() {
    let interval = interval_ticks();
    if interval == 0 { return; }
    let tick = counter() / interval;
    while counter() / interval == tick { core::hint::spin_loop(); }
}

/// Counter ticks between two timer interrupts.
fn interval_ticks() -> u64 {
    let frq = frequency();
    if frq == 0 { 0 } else { (frq / TIMER_HZ).max(1) }
}

/// The first moment after now at which a tick begins: whoever waits for a tick is then
/// woken at once, not by an interrupt somewhere in the middle of it. The cores come shortly
/// after one another, so that they don't all want the kernel together.
fn next_deadline() -> u64 {
    let interval = interval_ticks().max(1);
    let later = interval / 64 * smp::this().id as u64;
    (counter().saturating_sub(later) / interval + 1) * interval + later
}

/// Have the timer fire at `time`, in nanoseconds as `nanos` counts them, or at the next tick
/// if that is earlier. `CNTV_CVAL_EL0` takes an absolute time, so the
/// interrupts stay with the counter however late one is dealt with, and those that were
/// missed, as in a halted guest, are not made up for.
///
/// Setting it is also what ends the interrupt: the timer's condition holds while
/// `CNTVCT >= CNTV_CVAL`, and without this it would come again immediately after EOI.
pub fn arm(time: u64) {
    let time = (time as u128 * frequency() as u128).div_ceil(1_000_000_000).min(u64::MAX as u128) as u64;
    unsafe {
        asm!("msr cntv_cval_el0, {}", "isb", in(reg) next_deadline().min(time), options(nomem, nostack, preserves_flags));
    }
}

/// Timer IRQ handler, called from `exceptions::aarch64_irq_handler`.
pub fn handle_irq() {
    IRQ_COUNT.fetch_add(1, Ordering::Relaxed);
    crate::kernel::proc::due::timer_came();
}

/// True if timer interrupts arrive, so that `wfi` can be relied on to return.
pub fn irqs_arrive() -> bool {
    irq_count() > 0
}

/// Timer interrupts delivered since boot.
pub fn irq_count() -> u64 {
    IRQ_COUNT.load(Ordering::Relaxed)
}
