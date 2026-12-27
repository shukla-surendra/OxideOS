//! The kernel's entry point, its stack, and the CPU's control registers.
//!
//! The bootloader enters on `SP_EL0`. That register is the stack pointer of
//! programs, so the kernel leaves it at once for `SP_EL1` and a stack of its own.
//! Exceptions use the same stack: one that interrupts the kernel goes on below
//! what is there, and one from a program finds the stack as the kernel left it.

use core::arch::{asm, global_asm};

/// The desktop runs on this stack and needs more than 64 KB; system calls need
/// 128 KB on x86 in development builds.
///
/// The linker script puts it at the very start of the kernel's addresses. Nothing
/// is mapped below, so an overflow is a fault at once and spoils nothing. The
/// entry code of exceptions tells it by one bit of the stack pointer: it could not
/// say so otherwise, as it needs a stack itself.
const STACK_SIZE: usize = 1 << 20;
/// Set in all addresses of the kernel (0xFFFF_FFFF_8000_0000 and up), but not below.
pub const STACK_BIT: u32 = 31;

global_asm!(
    r#"
    .section .kernel_stack, "aw", @nobits
    .balign 0x1000
    .skip   {size}
kernel_stack_top:

    .section .text
    .global aarch64_start
aarch64_start:
        msr     daifset, #0xf
        msr     spsel, #1
        adrp    x0, kernel_stack_top
        add     x0, x0, :lo12:kernel_stack_top
        mov     sp, x0
        msr     sp_el0, xzr
        mov     x29, #0             // the end of the chain of stack frames
        mov     x30, #0
        b       kmain
    "#,
    size = const STACK_SIZE,
);

/// Whether the CPU can keep the kernel from touching the memory of programs.
fn has_pan() -> bool {
    let features: u64;
    unsafe { asm!("mrs {}, id_aa64mmfr1_el1", out(reg) features, options(nomem, nostack, preserves_flags)); }
    (features >> 20) & 0xF != 0
}

/// Set what the firmware may have left either way.
pub unsafe fn init() {
    // Floating point and vectors: for programs, and for the kernel to save them.
    // Their larger kinds (SVE, SME) stay off, as nobody saves those.
    const CPACR_FPEN: u64 = 0b11 << 20;

    const SCTLR_SET: u64 = 1 << 3 | 1 << 4 // the stack pointer must be aligned, here and in programs
        | 1 << 14                          // programs: DC ZVA, to clear memory
        | 1 << 15                          // programs: read CTR_EL0, the size of cache lines
        | 1 << 16 | 1 << 18                // programs: WFI and WFE
        | 1 << 23                          // SPAN: an exception does not turn PAN on
        | 1 << 26;                         // programs: cache maintenance
    const SCTLR_CLEAR: u64 = 1 << 1        // access that is not aligned is fine
        | 1 << 9                           // programs can't mask interrupts
        | 1 << 19                          // writable memory can hold code
        | 1 << 24;                         // programs are little-endian

    // Programs may read the clock, but not set the timer.
    const CNTKCTL_SET: u64 = 0b11;
    const CNTKCTL_CLEAR: u64 = 0b11 << 8;

    unsafe {
        asm!(
            "msr cpacr_el1, {cpacr}",
            "mrs {r}, sctlr_el1",
            "orr {r}, {r}, {sctlr_set}",
            "bic {r}, {r}, {sctlr_clear}",
            "msr sctlr_el1, {r}",
            "mrs {r}, cntkctl_el1",
            "orr {r}, {r}, {timer_set}",
            "bic {r}, {r}, {timer_clear}",
            "msr cntkctl_el1, {r}",
            "msr mdscr_el1, xzr", // no single steps or breakpoints
            "msr tpidr_el0, xzr",
            "isb",
            r = out(reg) _,
            cpacr = in(reg) CPACR_FPEN,
            sctlr_set = in(reg) SCTLR_SET, sctlr_clear = in(reg) SCTLR_CLEAR,
            timer_set = in(reg) CNTKCTL_SET, timer_clear = in(reg) CNTKCTL_CLEAR,
            options(nostack),
        );
        // msr pan, #0 - by number, since the assembler knows it only for newer CPUs
        if has_pan() { asm!(".inst 0xd500409f", options(nostack)); }
    }
}
