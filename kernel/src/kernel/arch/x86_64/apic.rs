//! The processor's own interrupt controller, for machines on which the old timer
//! doesn't work.
//!
//! The kernel's timer is the PIT, whose interrupt comes through the PIC. Newer
//! machines may lack one of them, or their firmware may have cut the PIC off. Then
//! the processor's timer takes over, with the same vector.

use core::arch::asm;
use core::sync::atomic::{AtomicUsize, Ordering};

use super::acpi;
use crate::kernel::arch::cpu;
use crate::kernel::paging_allocator::map_mmio;
use crate::kernel::serial::SERIAL_PORT;
use crate::kernel::timer;

const BASE_MSR: u32 = 0x1B;
const ENABLED: u64 = 1 << 11;
const X2APIC: u64 = 1 << 10;

// Registers, as offsets in memory. In x2APIC mode they are MSRs instead.
const EOI: usize = 0xB0;
const SPURIOUS: usize = 0xF0;
const LVT_TIMER: usize = 0x320;
const LVT_LINT0: usize = 0x350;
const INITIAL: usize = 0x380;
const CURRENT: usize = 0x390;
const DIVIDE: usize = 0x3E0;

const TIMER_VECTOR: u32 = 32;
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
    if !(0..20).any(|_| ticked() || !unsafe { acpi::wait_ms(10) }) {
        for _ in 0..2_000_000u32 { if ticked() { break; } cpu::spin_hint(); }
    }
    ticked()
}

/// Make sure that there is a timer, and that no tick gets lost. After `acpi::init`.
pub unsafe fn ensure_timer() {
    unsafe {
        find_timer();
        if acpi::wait_ms(1) { acpi::count_ticks(); }
    }
}

unsafe fn find_timer() {
    unsafe {
        if ticks_come() { return; }
        SERIAL_PORT.write_str("[timer] the PIT's interrupt does not arrive\n");
        let base = read_msr(BASE_MSR);
        write_msr(BASE_MSR, base | ENABLED);
        let regs = if base & X2APIC != 0 { BY_MSR } else {
            match map_mmio(base & 0xF_FFFF_F000, 4096) { Ok(at) => at, Err(why) => { SERIAL_PORT.write_str(why); return } }
        };
        set(regs, SPURIOUS, 1 << 8 | 47);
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
        REGS.store(regs, Ordering::Relaxed);
        set(regs, LVT_TIMER, PERIODIC | TIMER_VECTOR);
        set(regs, INITIAL, per_tick.max(1));
        SERIAL_PORT.write_str(if ticks_come() { "[timer] ✓ using the processor's timer\n" } else { "[timer] ✗ no timer works\n" });
    }
}
