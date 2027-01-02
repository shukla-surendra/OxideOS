//! The processor's own interrupt controller, for machines on which the old timer
//! doesn't work.
//!
//! The kernel's timer is the PIT, whose interrupt comes through the PIC. Newer
//! machines may lack one of them, or their firmware may have cut the PIC off. Then
//! the processor's timer takes over, with the same vector.

use core::arch::asm;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use super::acpi;
use crate::kernel::arch::cpu;
use crate::kernel::paging_allocator::map_mmio;
use crate::kernel::proc::due::TICK_NS;
use crate::kernel::serial::SERIAL_PORT;
use crate::kernel::smp;
use crate::kernel::timer;

const BASE_MSR: u32 = 0x1B;
const ENABLED: u64 = 1 << 11;
const X2APIC: u64 = 1 << 10;

// Registers, as offsets in memory. In x2APIC mode they are MSRs instead.
const ID: usize = 0x20;
const EOI: usize = 0xB0;
const SPURIOUS: usize = 0xF0;
const COMMAND: usize = 0x300;
const LVT_TIMER: usize = 0x320;
const LVT_LINT0: usize = 0x350;
const INITIAL: usize = 0x380;
const CURRENT: usize = 0x390;
const DIVIDE: usize = 0x3E0;

const TIMER_VECTOR: u32 = 32;
/// Of each core's own timer. The first has its ticks, which are the kernel's clock, from
/// elsewhere, and this only for waits that end between them. And from core to core.
const CORE_TIMER_VECTOR: u32 = 48;
const MESSAGE_VECTOR: u32 = 49;
const SPURIOUS_VECTOR: u32 = 63;
const PERIODIC: u32 = 1 << 17;
const MASKED: u32 = 1 << 16;
/// The vector comes from the PIC.
const FROM_PIC: u32 = 7 << 8;

/// Where the registers are: an address, or `BY_MSR`. 0: this is not in use.
static REGS: AtomicUsize = AtomicUsize::new(0);
const BY_MSR: usize = 1;

unsafe fn read_msr(msr: u32) -> u64 {
    let (lo, hi): (u32, u32);
    unsafe { asm!("rdmsr", in("ecx") msr, out("eax") lo, out("edx") hi, options(nomem, nostack)); }
    (hi as u64) << 32 | lo as u64
}
unsafe fn write_msr(msr: u32, v: u64) {
    unsafe { asm!("wrmsr", in("ecx") msr, in("eax") v as u32, in("edx") (v >> 32) as u32, options(nomem, nostack)); }
}

unsafe fn get(regs: usize, reg: usize) -> u32 {
    unsafe { if regs == BY_MSR { read_msr(0x800 + reg as u32 / 16) as u32 } else { ((regs + reg) as *const u32).read_volatile() } }
}
unsafe fn set(regs: usize, reg: usize, v: u32) {
    unsafe { if regs == BY_MSR { write_msr(0x800 + reg as u32 / 16, v as u64) } else { ((regs + reg) as *mut u32).write_volatile(v) } }
}

/// Tell it that the timer's interrupt was handled, if it is the one that sends it.
pub fn end_of_timer_interrupt() {
    let regs = REGS.load(Ordering::Relaxed);
    if regs != 0 { unsafe { set(regs, EOI, 0) } }
}

/// Do ticks come? Leaves interrupts on or off, as they were.
unsafe fn ticks_come() -> bool {
    let were_on = cpu::irqs_enabled();
    cpu::irq_enable();
    let come = unsafe { wait_for_ticks() };
    if !were_on { cpu::irq_disable(); }
    come
}

unsafe fn wait_for_ticks() -> bool {
    let begun = unsafe { timer::get_ticks() };
    let ticked = || unsafe { timer::get_ticks() } >= begun + 3;
    // A tick is 10 ms.
    let waited = (0..20).all(|_| !ticked() && unsafe { acpi::wait_ms(10) });
    if !waited && !ticked() {
        // By the processor's counter: a fast one is through any number of turns too soon.
        let begun = cpu::cycles();
        while !ticked() && cpu::cycles().wrapping_sub(begun) < 1 << 30 { cpu::spin_hint(); }
    }
    ticked()
}

/// Make sure that there is a timer, and that no tick gets lost. After `acpi::init`.
pub unsafe fn ensure_timer() {
    unsafe {
        find_timer();
        if acpi::wait_ms(1) { acpi::count_ticks(); }
        // With a clock that counts the ticks, the timer may come in between, too.
        if let Some(regs) = own_clock() {
            set(regs, LVT_TIMER, TIMER_VECTOR);
            arm(u64::MAX);
        }
    }
}

/// Switch this core's controller on, and say where its registers are.
unsafe fn find() -> Option<usize> {
    unsafe {
        let base = read_msr(BASE_MSR);
        write_msr(BASE_MSR, base | ENABLED);
        if base & X2APIC != 0 { return Some(BY_MSR); }
        map_mmio(base & 0xF_FFFF_F000, 4096).inspect_err(|why| SERIAL_PORT.write_str(why)).ok()
    }
}

unsafe fn find_timer() {
    unsafe {
        if ticks_come() { return; }
        SERIAL_PORT.write_str("[timer] the PIT's interrupt does not arrive\n");
        let Some(regs) = find() else { return };
        set(regs, SPURIOUS, 1 << 8 | SPURIOUS_VECTOR);
        // Perhaps only the way from the PIC was closed.
        set(regs, LVT_LINT0, FROM_PIC);
        if ticks_come() { SERIAL_PORT.write_str("[timer] ✓ it does now\n"); return; }

        // How far does the processor's own count in 50 ms?
        set(regs, LVT_LINT0, MASKED);
        set(regs, DIVIDE, 0b0011); // by 16
        set(regs, LVT_TIMER, MASKED);
        set(regs, INITIAL, !0);
        if !acpi::wait_ms(50) { SERIAL_PORT.write_str("[timer] ✗ and there is no clock to set another by\n"); return; }
        let per_tick = (!0 - get(regs, CURRENT)) / 5;
        PER_TICK.store(per_tick.max(1), Ordering::Relaxed);
        REGS.store(regs, Ordering::Relaxed);
        set(regs, LVT_TIMER, PERIODIC | TIMER_VECTOR);
        set(regs, INITIAL, per_tick.max(1));
        SERIAL_PORT.write_str(if ticks_come() { "[timer] ✓ using the processor's timer\n" } else { "[timer] ✗ no timer works\n" });
    }
}

// ── Several cores ───────────────────────────────────────────────────────────

/// Like `REGS`, once cores send each other interrupts. The address is the same for all,
/// and each finds its own registers there.
static CORES: AtomicUsize = AtomicUsize::new(0);
/// How far the timer counts in a tick.
static PER_TICK: AtomicU32 = AtomicU32::new(0);

/// On the first core, before the others are started. False if it can't be done.
pub unsafe fn prepare() -> bool {
    unsafe {
        let Some(regs) = find() else { return false };
        if REGS.load(Ordering::Relaxed) == 0 {
            // The kernel's timer is the PIC's, which must still get through.
            set(regs, LVT_LINT0, FROM_PIC);
            set(regs, DIVIDE, 0b0011);
            set(regs, LVT_TIMER, MASKED);
            set(regs, SPURIOUS, 1 << 8 | SPURIOUS_VECTOR);
            set(regs, LVT_LINT0, FROM_PIC); // off, it does not remember this
            if !ticks_come() { return false; }
            set(regs, INITIAL, !0);
            if !acpi::wait_ms(50) {
                let begun = timer::get_ticks();
                while timer::get_ticks() < begun + 5 { cpu::spin_hint(); }
            }
            PER_TICK.store(((!0 - get(regs, CURRENT)) / 5).max(1), Ordering::Relaxed);
            set(regs, INITIAL, 0);
            set(regs, LVT_TIMER, CORE_TIMER_VECTOR);
        }
        CORES.store(regs, Ordering::Relaxed);
        true
    }
}

/// The number of this core, after `prepare`.
pub fn id() -> u32 {
    let regs = CORES.load(Ordering::Relaxed);
    let id = unsafe { get(regs, ID) };
    if regs == BY_MSR { id } else { id >> 24 }
}

/// On each of the others.
pub unsafe fn init_core() {
    unsafe {
        let regs = CORES.load(Ordering::Relaxed);
        write_msr(BASE_MSR, read_msr(BASE_MSR) | ENABLED | if regs == BY_MSR { X2APIC } else { 0 });
        set(regs, SPURIOUS, 1 << 8 | SPURIOUS_VECTOR);
        set(regs, LVT_LINT0, MASKED);
        set(regs, DIVIDE, 0b0011);
        set(regs, LVT_TIMER, CORE_TIMER_VECTOR);
    }
    arm(u64::MAX);
}

/// The registers, if the processor's timer is the kernel's clock and comes once each time.
fn own_clock() -> Option<usize> {
    let regs = REGS.load(Ordering::Relaxed);
    (regs != 0 && acpi::counts_ticks()).then_some(regs)
}

/// Have this core's timer come once at `time`, in nanoseconds since the start, or for its
/// next tick if that is earlier. The cores come shortly after one another, so that they
/// don't all want the kernel together. Interrupts must be masked.
pub fn arm(time: u64) {
    let id = smp::this().id as u64;
    let now = timer::nanos();
    let (regs, time) = if id != 0 {
        let later = TICK_NS / 64 * id;
        (CORES.load(Ordering::Relaxed), time.min((now.saturating_sub(later) / TICK_NS + 1) * TICK_NS + later))
    } else if let Some(regs) = own_clock() {
        // A little late, or the tick isn't over yet.
        (regs, time.min((now / TICK_NS + 1) * TICK_NS + 20_000))
    } else if REGS.load(Ordering::Relaxed) == 0 && time != u64::MAX {
        (CORES.load(Ordering::Relaxed), time)
    } else { return };
    if regs == 0 { return; }
    let count = time.saturating_sub(now) as u128 * PER_TICK.load(Ordering::Relaxed) as u128 / TICK_NS as u128 + 1;
    unsafe { set(regs, INITIAL, count.min(u32::MAX as u128) as u32); }
}

/// An interrupt that came through here is dealt with.
pub fn end_of_interrupt() { unsafe { set(CORES.load(Ordering::Relaxed), EOI, 0) } }

/// Send another core an interrupt, which only makes it look what there is.
pub unsafe fn interrupt(core: u32) {
    const ASSERT: u32 = 1 << 14;
    const BUSY: u32 = 1 << 12;
    let regs = CORES.load(Ordering::Relaxed);
    unsafe {
        if regs == BY_MSR {
            asm!("mfence", "lfence", options(nostack, preserves_flags));
            return write_msr(0x830, (core as u64) << 32 | (ASSERT | MESSAGE_VECTOR) as u64);
        }
        let on = cpu::irq_save();
        while get(regs, COMMAND) & BUSY != 0 { cpu::spin_hint(); }
        set(regs, COMMAND + 0x10, core << 24);
        set(regs, COMMAND, ASSERT | MESSAGE_VECTOR);
        cpu::irq_restore(on);
    }
}
