//! Going into programs and coming back, and what they cause: system calls and
//! errors. (x86: proc/user_mode.rs and part of interrupts.rs)
//!
//! `launch_at` and `resume_user_context` return when the program stops, for
//! whatever reason: `exit_to_kernel` makes them. Exceptions of a program use the
//! kernel's stack below their caller, which `exit_to_kernel` gives up at once.

use core::arch::{asm, global_asm};

use super::exceptions::Frame;
use super::page_table;
use super::serial::SERIAL_PORT;
use super::signal_frame;
use crate::kernel::paging_allocator;
use crate::kernel::proc::{container, limits, signals::{self, Fault}, vm};
use crate::kernel::scheduler::{SCHED, SIGKILL};
use crate::kernel::arch::cpu;
use crate::kernel::smp::{self, current_proc};
use crate::kernel::sys::linux_entry::{self, Call};
use crate::kernel::syscall::handle_syscall;

/// The registers of a program that is not running. The entry code knows this
/// layout; it is also how a [`Frame`] begins.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct TaskContext {
    /// x0 to x30.
    pub x:      [u64; 31],
    pub sp:     u64,
    pub pc:     u64,
    pub pstate: u64,
}
const _: () = assert!(size_of::<TaskContext>() == 272 && core::mem::offset_of!(Frame, esr) == 272);

/// The only part of `pstate` that is a program's own: the condition flags. All
/// else is 0, which means: a 64-bit program, with interrupts on.
const FLAGS: u64 = 0xF << 28;

impl TaskContext {
    pub const fn zeroed() -> Self { Self { x: [0; 31], sp: 0, pc: 0, pstate: 0 } }

    /// Where the program goes on, and its stack.
    pub fn pc(&self) -> u64 { self.pc }
    pub fn stack(&self) -> u64 { self.sp }
    pub fn set_stack(&mut self, sp: u64) { self.sp = sp; }
    /// The number of the system call it makes, and what it passes.
    pub fn call_number(&self) -> u64 { self.x[8] }
    /// Is it poll, select, epoll_wait or a relative of them, or sigtimedwait? Linux's for
    /// ARM are 22, 72, 73 and 137, and no other call with one of these numbers waits.
    pub fn waits_for_many(&self) -> bool { matches!(self.x[8], 7 | 23 | 22 | 72 | 73 | 137 | 232 | 270 | 271 | 281) }
    pub fn arg(&self, n: usize) -> u64 { self.x[n] }
    pub fn set_result(&mut self, value: i64) { self.x[0] = value as u64; }
    /// Go back to the instruction that made the call. And past it again.
    pub fn repeat_call(&mut self) { self.pc -= 4; }
    pub fn skip_call(&mut self) { self.pc += 4; }
}


global_asm!(
    r#"
    .section .text
    // x0: the TaskContext. Returns what aarch64_leave_program is given.
aarch64_enter_program:
        stp     x29, x30, [sp, #-112]!
        stp     x19, x20, [sp, #16]
        stp     x21, x22, [sp, #32]
        stp     x23, x24, [sp, #48]
        stp     x25, x26, [sp, #64]
        stp     x27, x28, [sp, #80]
        mrs     x1, daif
        str     x1, [sp, #96]
        msr     daifset, #0xf       // an interrupt would overwrite elr and spsr
        mrs     x1, tpidr_el1       // what this core has for itself, see smp.rs
        mov     x2, sp
        str     x2, [x1, #{saved}]

        ldr     x1, [x0, #248]
        msr     sp_el0, x1
        ldp     x1, x2, [x0, #256]
        msr     elr_el1, x1
        msr     spsr_el1, x2
        ldp     x2,  x3,  [x0, #16]
        ldp     x4,  x5,  [x0, #32]
        ldp     x6,  x7,  [x0, #48]
        ldp     x8,  x9,  [x0, #64]
        ldp     x10, x11, [x0, #80]
        ldp     x12, x13, [x0, #96]
        ldp     x14, x15, [x0, #112]
        ldp     x16, x17, [x0, #128]
        ldp     x18, x19, [x0, #144]
        ldp     x20, x21, [x0, #160]
        ldp     x22, x23, [x0, #176]
        ldp     x24, x25, [x0, #192]
        ldp     x26, x27, [x0, #208]
        ldp     x28, x29, [x0, #224]
        ldr     x30, [x0, #240]
        ldp     x0,  x1,  [x0]
        eret

aarch64_leave_program:
        msr     daifset, #0xf
        mrs     x1, tpidr_el1
        ldr     x2, [x1, #{saved}]
        mov     sp, x2
        ldr     x1, [sp, #96]
        msr     daif, x1
        ldp     x19, x20, [sp, #16]
        ldp     x21, x22, [sp, #32]
        ldp     x23, x24, [sp, #48]
        ldp     x25, x26, [sp, #64]
        ldp     x27, x28, [sp, #80]
        ldp     x29, x30, [sp], #112
        ret

    "#,
    saved = const core::mem::offset_of!(smp::Core, saved),
);

unsafe extern "C" {
    fn aarch64_enter_program(ctx: *const TaskContext) -> i64;
    fn aarch64_leave_program(code: i64) -> !;
}

/// Load the thread pointer of a task. There is only one here; x86 has two.
pub unsafe fn set_segment_bases(tls: u64, _: u64) {
    unsafe { asm!("msr tpidr_el0, {}", in(reg) tls, options(nomem, nostack, preserves_flags)); }
}

/// The thread pointer of the running task. It can change it without telling us, so
/// this is what counts, not what is noted for it.
pub fn thread_base(_known: u64) -> u64 {
    let tls: u64;
    unsafe { asm!("mrs {}, tpidr_el0", out(reg) tls, options(nomem, nostack, preserves_flags)); }
    tls
}

/// Is a program running on this core?
pub fn is_active() -> bool { smp::this().active }

/// Start a program at `entry`, with the page table `root`. All registers are 0 but
/// for those that the scheduler loads.
pub unsafe fn launch_at(entry: u64, stack_top: u64, root: u64) -> i64 {
    unsafe {
        resume_user_context(&TaskContext { pc: entry, sp: stack_top, ..TaskContext::zeroed() }, root)
    }
}

/// Let a program go on. Returns what `exit_to_kernel` is given.
pub unsafe fn resume_user_context(ctx: &TaskContext, root: u64) -> i64 {
    // It may come from the program, by way of a signal handler, say.
    let ctx = TaskContext { pstate: ctx.pstate & FLAGS, ..*ctx };
    let on = cpu::irq_save();
    smp::this().active = true;
    unsafe {
        page_table::switch(root);
        smp::leave_for(root);
        let code = aarch64_enter_program(&ctx);
        cpu::irq_restore(on);
        code
    }
}

/// Stop the running program. Only while one is running, and with the kernel's lock.
pub unsafe fn exit_to_kernel(code: i64) -> ! {
    smp::this().active = false;
    unsafe {
        page_table::switch(page_table::no_program());
        *crate::kernel::smp::syscall_ctx() = None;
        aarch64_leave_program(code)
    }
}

/// The first use of a page, or the first write to one that is shared: it gets its
/// memory or its copy now. False if that is not why the CPU refused the access;
/// if true, the instruction can be tried again.
pub unsafe fn give_page(frame: &Frame) -> bool {
    const CLASS_CODE: u64 = 0x20;
    const CLASS_KERNEL: u64 = 0x25;
    const WRITE: u64 = 1 << 6;
    // Why, without the level of the page table where it was noticed.
    const NOT_THERE:   u64 = 0x04;
    const NOT_ALLOWED: u64 = 0x0C;
    match frame.esr & 0x3C {
        NOT_THERE => unsafe { vm::fault_in(frame.far) },
        NOT_ALLOWED if frame.esr >> 26 != CLASS_CODE && frame.esr & WRITE != 0 =>
            unsafe { paging_allocator::try_resolve_cow_fault(frame.far, frame.esr >> 26 == CLASS_KERNEL) },
        _ => false,
    }
}

/// What needs no more than a part of the kernel; see `smp::quick`. False: nothing was done.
pub unsafe fn answer_quickly(frame: &mut Frame) -> bool {
    const CODE: u64 = 0x20;
    const DATA: u64 = 0x24;
    const SVC: u64 = 0x15;
    const WRITE: u64 = 1 << 6;
    if frame.esr >> 26 == SVC {
        let call = frame.context();
        let result = match frame.esr as u16 {
            0 => unsafe { super::linux_calls::answer_quickly(&call) },
            2 => unsafe { linux_entry::answer_quickly(call.call_number(), core::array::from_fn(|n| call.arg(n))) },
            _ => None,
        };
        if let Some(result) = result { frame.x[0] = result as u64; }
        return result.is_some();
    }
    match (frame.esr >> 26, frame.esr & 0x3C) {
        (CODE | DATA, 0x04) => unsafe { vm::fault_quickly(frame.far, false) }.is_some(),
        (DATA, 0x0C) if frame.esr & WRITE != 0 => unsafe { vm::fault_quickly(frame.far, true) }.is_some(),
        _ => false,
    }
}

/// There was no memory for the page that a program touched, and it is this one
/// that has to go.
unsafe fn end_if_told() {
    if !limits::ending() { return; }
    unsafe {
        (*(&raw mut SCHED)).tasks[current_proc()].killed_by = SIGKILL;
        exit_to_kernel(128 + SIGKILL as i64);
    }
}

/// A program read one of the registers that tell what the CPU can do. It may not, but on
/// Linux the kernel answers; programs written in Go count on that.
unsafe fn answer_id(frame: &mut Frame) -> bool {
    if !unsafe { paging_allocator::user_can_access(frame.elr, 4) } { return false; }
    let code = unsafe { (frame.elr as *const u32).read_volatile() };
    if code & 0xFFFF_F000 != 0xD538_0000 { return false; } // mrs x?, s3_0_c0_c?_?
    let Some(value) = super::fpu::id_register(code >> 8 & 0xF, code >> 5 & 7) else { return false };
    if let Some(x) = frame.x.get_mut((code & 31) as usize) { *x = value; }
    frame.elr += 4;
    true
}

/// A program made a system call or did something that the CPU refused, or the
/// kernel did for it (vector 4). When this returns, it goes on with what is in
/// `frame`.
pub unsafe fn on_program_exception(frame: &mut Frame, vector: u64) {
    const SYNCHRONOUS: u64 = 8;
    const UNKNOWN: u64 = 0;
    const SVC: u64 = 0x15;
    const REGISTER: u64 = 0x18;
    const CODE: u64 = 0x20;
    const DATA: u64 = 0x24;
    if vector == SYNCHRONOUS && matches!(frame.esr >> 26, CODE | DATA) && unsafe { give_page(frame) } {
        return unsafe { end_if_told() };
    }
    if vector == SYNCHRONOUS && matches!(frame.esr >> 26, UNKNOWN | REGISTER) && unsafe { answer_id(frame) } { return; }
    if vector == SYNCHRONOUS && frame.esr >> 26 == SVC {
        unsafe { crate::kernel::scheduler::signals_first(frame.context()); }
        // The number in the instruction tells whose call it is.
        let result = match frame.esr as u16 {
            0 => Some(unsafe { super::linux_calls::enter(frame.context()) }),
            1 => Some(unsafe { own_call(frame.context()) }),
            2 => Some(unsafe { linux_entry::enter(Call::with_x86_numbers(frame.context())) }), // our programs
            _ => None,
        };
        if let Some(result) = result {
            frame.x[0] = result as u64;
            return;
        }
    }
    let fault = if vector == SYNCHRONOUS || vector == 4 { signal_frame::fault(frame.esr, frame.far) } else {
        Fault { signum: 7, code: 0, address: 0, trap: vector, error: frame.esr, value: 0 }
    };
    unsafe {
        if vector >= SYNCHRONOUS { signals::on_fault(frame.context(), fault); } // unless it handles that itself
        SERIAL_PORT.write_fmt(format_args!(
            "[program] ended by signal {}: vector {vector}, class {:#x}, at {:#x}, address {:#x}\n",
            fault.signum, frame.esr >> 26, frame.elr, frame.far));
        (*(&raw mut SCHED)).tasks[current_proc()].killed_by = fault.signum;
        exit_to_kernel(-(fault.signum as i64))
    }
}

unsafe fn own_call(ctx: TaskContext) -> i64 {
    // These calls know nothing of containers.
    if container::confined(ctx.call_number()) { return -38; } // ENOSYS
    unsafe {
        *crate::kernel::smp::syscall_ctx() = Some(ctx);
        crate::kernel::sys::linux::begin();
        let r = handle_syscall(ctx.call_number(), ctx.arg(0), ctx.arg(1), ctx.arg(2), ctx.arg(3), ctx.arg(4));
        *crate::kernel::smp::syscall_ctx() = None;
        signals::after_call(&ctx, r.value);
        r.value
    }
}

/// What programs write to the terminal, whichever descriptor they use: to the
/// serial port, and while a program is running also to the desktop's terminal.
pub fn console_write(bytes: &[u8]) {
    for &byte in bytes { unsafe { SERIAL_PORT.write_byte(byte); } }
    if is_active() { crate::kernel::scheduler::output_push(bytes); }
}
