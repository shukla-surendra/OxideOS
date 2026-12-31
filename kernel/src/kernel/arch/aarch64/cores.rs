//! What `smp` needs from this processor: telling cores apart, waking them, starting them.
//!
//! In the kernel TPIDR_EL1 points to the core's own data. Programs can't see or change it.

use core::arch::{asm, global_asm};
use limine::mp::Cpu;

use super::{cpu_setup, exceptions, gic, page_table, timer};
use crate::kernel::smp::{self, Core, MAX_CORES};

/// For all but the first core, whose stack is in `cpu_setup.rs`. Exceptions want them among
/// the kernel's own addresses. Nothing notices at once if one overflows, so the lowest word
/// of each has a value that must not change.
const STACK_SIZE: usize = 256 * 1024;
const STACK_GUARD: u64 = 0x57AC_4B0D_57AC_4B0D;

#[repr(C, align(4096))]
struct Stacks([[u64; STACK_SIZE / 8]; MAX_CORES - 1]);
static mut STACKS: Stacks = Stacks([[0; STACK_SIZE / 8]; MAX_CORES - 1]);

#[inline(always)]
pub fn this() -> *mut Core {
    let core;
    unsafe { asm!("mrs {}, tpidr_el1", out(reg) core, options(nomem, nostack, preserves_flags)); }
    core
}

pub unsafe fn set_this(core: *mut Core) {
    unsafe { asm!("msr tpidr_el1, {}", in(reg) core, options(nostack, preserves_flags)); }
}

pub fn no_program() -> u64 { page_table::no_program() }

/// Let interrupts come until there was one. They are masked before and after.
pub fn rest() {
    if !timer::irqs_arrive() { return timer::spin_until_next_tick(); }
    // One that is masked ends the wait as well, and gets through right after.
    unsafe { asm!("dsb sy", "wfi", "msr daifclr, #2", "isb", "msr daifset, #2", options(nostack)); }
}

pub unsafe fn interrupt(core: &Core) { unsafe { gic::interrupt(core.address) } }

/// Without interrupts a core could not be told to step out.
pub unsafe fn prepare() -> bool {
    if !timer::irqs_arrive() { return false; }
    unsafe { gic::enable(gic::INTID_MESSAGE); }
    true
}

fn affinity() -> u64 {
    let mpidr: u64;
    unsafe { asm!("mrs {}, mpidr_el1", out(reg) mpidr, options(nomem, nostack, preserves_flags)); }
    mpidr & 0xFF_00FF_FFFF
}

pub fn is_this(cpu: &Cpu) -> bool { cpu.mpidr & 0xFF_00FF_FFFF == affinity() }

pub unsafe fn set_up(core: &mut Core, _: &Cpu) {
    unsafe {
        let stack = &raw mut STACKS.0[core.id - 1];
        (stack as *mut u64).write_volatile(STACK_GUARD);
        core.kernel_sp = stack as u64 + STACK_SIZE as u64;
    }
}

/// Has this core's stack been too small? The first one's stops at once by itself.
pub fn check_stack() {
    let core = smp::this();
    let whole = core.id == 0 || unsafe { ((core.kernel_sp - STACK_SIZE as u64) as *const u64).read_volatile() } == STACK_GUARD;
    assert!(whole, "the kernel's stack of core {} has overflowed", core.id);
}

pub const START: unsafe extern "C" fn(&Cpu) -> ! = aarch64_start_core;

unsafe extern "C" { fn aarch64_start_core(cpu: &Cpu) -> !; }

global_asm!(
    r#"
    .section .text
    // x0: the boot loader's entry for this core, where we left the address of its data.
    .global aarch64_start_core
aarch64_start_core:
        msr     daifset, #0xf
        msr     spsel, #1
        ldr     x1, [x0, #{extra}]
        msr     tpidr_el1, x1
        ldr     x2, [x1, #{stack}]
        mov     sp, x2
        msr     sp_el0, xzr
        mov     x29, #0
        mov     x30, #0
        b       {start}
    "#,
    extra = const core::mem::offset_of!(Cpu, extra),
    stack = const core::mem::offset_of!(Core, kernel_sp),
    start = sym start,
);

unsafe extern "C" fn start(_: &Cpu) -> ! {
    unsafe {
        timer::mask();
        cpu_setup::init();
        page_table::init_core();
        exceptions::init();
        smp::work(|_| {
            smp::this().address = gic::init_core(affinity());
            gic::enable(gic::INTID_MESSAGE);
            gic::enable(gic::INTID_TIMER);
            timer::init_irq();
        })
    }
}
