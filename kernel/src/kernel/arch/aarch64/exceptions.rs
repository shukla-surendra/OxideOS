//! EL1 exception vector table (aarch64 counterpart of the x86 IDT).
//!
//! Sixteen 128-byte slots, 2 KiB aligned: four vector groups (current EL with
//! SP_EL0, current EL with SP_ELx, lower EL AArch64, lower EL AArch32), each
//! with Synchronous / IRQ / FIQ / SError entries.
//!
//! Every exception saves all registers in a `Frame` on the kernel's stack, calls
//! `aarch64_exception` and puts back what is in the frame then. As `ELR` and
//! `SPSR` are part of it, an exception inside the handling of another is fine.
//! Those from programs go to `user_mode.rs`. Those of the kernel that it does not
//! expect are written to the serial port and stop the CPU.

use core::arch::{asm, global_asm};
use core::sync::atomic::{AtomicU64, Ordering};

use super::gic;
use super::serial::SERIAL_PORT;
use super::user_mode::{self, TaskContext};
use crate::kernel::arch::cpu;
use crate::kernel::scheduler;
use crate::kernel::smp::{self, Entered};

/// The registers at an exception. The entry code knows this layout.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Frame {
    /// x0 to x30.
    pub x:      [u64; 31],
    /// The stack pointer of programs.
    pub sp_el0: u64,
    /// Where to go on, and the state of the CPU there.
    pub elr:    u64,
    pub spsr:   u64,
    /// What happened, and the address it was about.
    pub esr:    u64,
    pub far:    u64,
}
const _: () = assert!(size_of::<Frame>() == 288);

impl Frame {
    /// The part that is a program's, if it was interrupted.
    pub fn context(&self) -> TaskContext {
        TaskContext { x: self.x, sp: self.sp_el0, pc: self.elr, pstate: self.spsr }
    }
}

global_asm!(
    r#"
    // Has the kernel's stack overflowed? One bit of the address says so (see
    // cpu_setup.rs), but no register is free to look at it. So put x0 in sp:
    //   sp = sp + x0;  x0 = sp - x0 (the old sp);  and later back.
    .macro OXIDE_VECTOR idx
    .balign 0x80
        sub     sp, sp, #288
        add     sp, sp, x0
        sub     x0, sp, x0
        tbz     x0, #{stack_bit}, 1f
        sub     x0, sp, x0
        sub     sp, sp, x0
        stp     x0, x1, [sp, #0]
        mov     x1, #\idx
        b       aarch64_exception_entry
1:      b       aarch64_stack_overflow
    .endm

    .section .text
    .balign 0x800
aarch64_vector_table:
    // Kernel on SP_EL0 (not used), kernel, program, 32-bit program;
    // each: synchronous, IRQ, FIQ, SError
    .irp idx, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15
    OXIDE_VECTOR \idx
    .endr

aarch64_exception_entry:
        stp     x2,  x3,  [sp, #16]
        stp     x4,  x5,  [sp, #32]
        stp     x6,  x7,  [sp, #48]
        stp     x8,  x9,  [sp, #64]
        stp     x10, x11, [sp, #80]
        stp     x12, x13, [sp, #96]
        stp     x14, x15, [sp, #112]
        stp     x16, x17, [sp, #128]
        stp     x18, x19, [sp, #144]
        stp     x20, x21, [sp, #160]
        stp     x22, x23, [sp, #176]
        stp     x24, x25, [sp, #192]
        stp     x26, x27, [sp, #208]
        stp     x28, x29, [sp, #224]
        mrs     x2, sp_el0
        stp     x30, x2,  [sp, #240]
        mrs     x2, elr_el1
        mrs     x3, spsr_el1
        stp     x2,  x3,  [sp, #256]
        mrs     x2, esr_el1
        mrs     x3, far_el1
        stp     x2,  x3,  [sp, #272]
        mov     x0, sp
        bl      aarch64_exception

        ldp     x2,  x3,  [sp, #256]
        msr     elr_el1, x2
        msr     spsr_el1, x3
        ldp     x30, x2,  [sp, #240]
        msr     sp_el0, x2
        ldp     x0,  x1,  [sp, #0]
        ldp     x2,  x3,  [sp, #16]
        ldp     x4,  x5,  [sp, #32]
        ldp     x6,  x7,  [sp, #48]
        ldp     x8,  x9,  [sp, #64]
        ldp     x10, x11, [sp, #80]
        ldp     x12, x13, [sp, #96]
        ldp     x14, x15, [sp, #112]
        ldp     x16, x17, [sp, #128]
        ldp     x18, x19, [sp, #144]
        ldp     x20, x21, [sp, #160]
        ldp     x22, x23, [sp, #176]
        ldp     x24, x25, [sp, #192]
        ldp     x26, x27, [sp, #208]
        ldp     x28, x29, [sp, #224]
        add     sp, sp, #288
        eret

    // x0 is the stack pointer. Nothing returns from here, so all the others are free.
aarch64_stack_overflow:
        adrp    x1, overflow_stack_top
        add     x1, x1, :lo12:overflow_stack_top
        mov     sp, x1
        mrs     x1, elr_el1
        b       aarch64_report_overflow

    .section .bss
    .balign 16
    .skip   0x4000
overflow_stack_top:

    .section .text
aarch64_install_vectors:
        adrp    x0, aarch64_vector_table
        add     x0, x0, :lo12:aarch64_vector_table
        msr     vbar_el1, x0
        isb
        ret

    // Fill the registers, cause an exception, and see whether all came back.
    // Returns 0 if so.
aarch64_check_registers:
        stp     x29, x30, [sp, #-96]!
        stp     x19, x20, [sp, #16]
        stp     x21, x22, [sp, #32]
        stp     x23, x24, [sp, #48]
        stp     x25, x26, [sp, #64]
        stp     x27, x28, [sp, #80]
    .irp n, 0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30
        mov     x\n, #(0x1100 + \n)
    .endr
        msr     nzcv, x0            // no flag set
        cmp     xzr, xzr            // now Z and C are
        brk     #{check}
        sub     x0, x0, #0x1000     // leaves the flags alone
        sub     x0, x0, #0x100
        cinc    x0, x0, ne
    .irp n, 1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30
        sub     x\n, x\n, #0x1000
        sub     x\n, x\n, #(0x100 + \n)
        cmp     x\n, #0
        cinc    x0, x0, ne
    .endr
        ldp     x19, x20, [sp, #16]
        ldp     x21, x22, [sp, #32]
        ldp     x23, x24, [sp, #48]
        ldp     x25, x26, [sp, #64]
        ldp     x27, x28, [sp, #80]
        ldp     x29, x30, [sp], #96
        ret
    "#,
    stack_bit = const super::cpu_setup::STACK_BIT,
    check = const CHECK_OUTER,
);

/// The numbers of the `brk` instructions that `self_test` uses.
const CHECK_OUTER: u16 = 0x0C5;
const CHECK_INNER: u16 = 0x0C6;
static INNER_SEEN: AtomicU64 = AtomicU64::new(0);

unsafe extern "C" {
    fn aarch64_install_vectors();
    fn aarch64_check_registers() -> u64;
}

/// Point VBAR_EL1 at our vector table.
pub unsafe fn init() {
    unsafe { aarch64_install_vectors() };
}

/// Exception level we are currently running at (Limine enters us at EL1).
pub fn current_el() -> u64 {
    let el: u64;
    unsafe {
        asm!("mrs {}, CurrentEL", out(reg) el, options(nomem, nostack, preserves_flags));
    }
    (el >> 2) & 0b11
}

const VECTOR_NAMES: [&str; 16] = [
    "Sync (EL1, SP_EL0)", "IRQ (EL1, SP_EL0)", "FIQ (EL1, SP_EL0)", "SError (EL1, SP_EL0)",
    "Sync (EL1, SP_EL1)", "IRQ (EL1, SP_EL1)", "FIQ (EL1, SP_EL1)", "SError (EL1, SP_EL1)",
    "Sync (EL0, A64)",    "IRQ (EL0, A64)",    "FIQ (EL0, A64)",    "SError (EL0, A64)",
    "Sync (EL0, A32)",    "IRQ (EL0, A32)",    "FIQ (EL0, A32)",    "SError (EL0, A32)",
];

/// Interrupts seen since boot that no handler claimed, by INTID.  A rising
/// count here means something was enabled in the GIC without being wired up.
static SPURIOUS_COUNT: AtomicU64 = AtomicU64::new(0);
static UNHANDLED_COUNT: AtomicU64 = AtomicU64::new(0);

/// Every exception comes here, with interrupts masked. What is in the frame when
/// this returns is what the CPU goes on with.
#[unsafe(no_mangle)]
extern "C" fn aarch64_exception(frame: &mut Frame, vector: u64) {
    const IRQ: u64 = 1;
    if vector == 8 && unsafe { user_mode::answer_quickly(frame) } { return; }
    let entered = smp::enter();
    if entered == Entered::Evicted {
        // The program is gone, but the interrupt controller still has to be told.
        if vector & 3 == IRQ { irq(frame, false); }
        unsafe { smp::give_up(); }
    }
    super::cores::check_stack();
    handle(frame, vector);
    smp::leave(entered, vector >= 8);
}

fn handle(frame: &mut Frame, vector: u64) {
    const IRQ: u64 = 1;
    const CLASS_BRK: u64 = 0x3C;
    const CLASS_DATA: u64 = 0x25;
    if vector & 3 == IRQ { return irq(frame, vector >= 8); }
    if vector >= 8 { return unsafe { user_mode::on_program_exception(frame, vector) }; }
    // The kernel copies to or from memory of a program. If that can't be used so,
    // it is the program's fault.
    if vector == 4 && frame.esr >> 26 == CLASS_DATA && frame.far >> 47 == 0 {
        if unsafe { user_mode::give_page(frame) } { return; }
        if user_mode::is_active() { return unsafe { user_mode::on_program_exception(frame, vector) }; }
    }
    if vector == 4 && frame.esr >> 26 == CLASS_BRK {
        match frame.esr as u16 {
            CHECK_OUTER => {
                // One inside: it must not spoil the state of this one.
                unsafe { asm!("brk #{}", const CHECK_INNER); }
                frame.elr += 4;
                return;
            }
            CHECK_INNER => {
                INNER_SEEN.fetch_add(1, Ordering::Relaxed);
                frame.elr += 4;
                return;
            }
            _ => {}
        }
    }
    unexpected(frame, vector)
}

/// Check at boot that an exception, with another inside, changes no register.
pub fn self_test() -> bool {
    let changed = unsafe { aarch64_check_registers() };
    changed == 0 && INNER_SEEN.load(Ordering::Relaxed) == 1
}

/// Claim, handle, report as done: the order that the interrupt controller wants.
/// Without the last there is never another one: "the first tick works and then
/// everything stops". Only then may the next program get its turn.
fn irq(frame: &Frame, in_program: bool) {
    unsafe {
        let iar = gic::acknowledge();
        let intid = gic::intid_of(iar);

        // The spurious INTID means the interrupt was withdrawn before we
        // claimed it.  It is the one value that must not be written to EOIR.
        if intid == gic::INTID_SPURIOUS {
            SPURIOUS_COUNT.fetch_add(1, Ordering::Relaxed);
            return;
        }

        match intid {
            gic::INTID_TIMER => {
                super::timer::handle_irq();
                if smp::this().id == 0 { crate::kernel::drivers::sound::tick(); }
            }
            gic::INTID_MESSAGE => {}
            _ => {
                UNHANDLED_COUNT.fetch_add(1, Ordering::Relaxed);
            }
        }

        gic::end_of_interrupt(iar);

        if scheduler::interrupted(in_program) {
            scheduler::preempt(frame.context());
        }
    }
}

/// (spurious, unhandled) IRQ counts since boot — boot-time diagnostics.
pub fn irq_anomaly_counts() -> (u64, u64) {
    (
        SPURIOUS_COUNT.load(Ordering::Relaxed),
        UNHANDLED_COUNT.load(Ordering::Relaxed),
    )
}

fn unexpected(frame: &Frame, vector: u64) -> ! {
    // The kernel's stack goes on right above the frame.
    let kernel_sp = frame as *const Frame as u64 + size_of::<Frame>() as u64;
    unsafe {
        SERIAL_PORT.write_str("\n!!! EXCEPTION: ");
        SERIAL_PORT.write_str(VECTOR_NAMES[(vector & 0xF) as usize]);
        SERIAL_PORT.write_fmt(format_args!("  (class {:#x})\n", frame.esr >> 26));
        for (name, value) in [("ESR ", frame.esr), ("ELR ", frame.elr), ("FAR ", frame.far), ("SPSR", frame.spsr),
                              ("SP  ", kernel_sp), ("SP_EL0", frame.sp_el0)] {
            SERIAL_PORT.write_fmt(format_args!("  {name} {value:#018x}\n"));
        }
        for (i, value) in frame.x.iter().enumerate() {
            SERIAL_PORT.write_fmt(format_args!("  x{i:<2} {value:#018x}{}", if i % 3 == 2 { "\n" } else { "" }));
        }
        SERIAL_PORT.write_str("\nCPU parked.\n");
    }
    cpu::halt_forever()
}

#[unsafe(no_mangle)]
extern "C" fn aarch64_report_overflow(sp: u64, elr: u64) -> ! {
    unsafe {
        SERIAL_PORT.write_fmt(format_args!(
            "\n!!! The kernel's stack has overflowed: sp {sp:#x}, at {elr:#x}\nCPU parked.\n"));
    }
    cpu::halt_forever()
}
