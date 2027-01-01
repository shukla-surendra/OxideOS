//! What a signal handler finds on its stack, in the layout Linux uses because
//! programs look into it, and which signal an exception stands for.
//! (x86: x86_64/signal_frame.rs)

use core::mem::offset_of;

use super::fpu::FpuState;
use crate::kernel::paging_allocator as pa;
use crate::kernel::proc::signals::{Action, AltStack, Fault, get};
use crate::kernel::proc::signals::sigpage;
use crate::kernel::scheduler::Task;
use crate::kernel::user_mode::TaskContext;

/// Where a handler returns to if the program names no place itself.
pub const SIGTRAMP_BYTES: &[u8] = &[
    0x68, 0x11, 0x80, 0xD2, // mov x8, #139 (rt_sigreturn)
    0x01, 0x00, 0x00, 0xD4, // svc #0
    0x00, 0x00, 0x20, 0xD4, // brk #0 (should not get here)
];

/// The flag of `sigaction` that says that `restorer` is set.
const SA_RESTORER: u64 = 0x0400_0000;

/// The signal of Linux for a synchronous exception, from its reason.
pub fn fault(esr: u64, address: u64) -> Fault {
    const ALIGNMENT: u64 = 0x21;
    let class = esr >> 26;
    let (signum, code) = match class {
        0x20 | 0x24 | 0x25 if esr & 0x3F == ALIGNMENT => (7, 1), // SIGBUS
        // SIGSEGV, for code or data (0x25: used by the kernel): not allowed, or not there
        0x20 | 0x24 | 0x25 => (11, if esr & 0x3C == 0x0C { 2 } else { 1 }),
        0x22 | 0x26 => (7, 1),                            // SIGBUS: pc or sp is not aligned
        0x2C        => (8, 7),                            // SIGFPE
        0x30..=0x3C => (5, 1),                            // SIGTRAP
        _           => (4, 1),                            // SIGILL
    };
    Fault { signum, code, address, trap: class, error: esr, value: 0 }
}

/// `struct rt_sigframe`: `siginfo_t`, then `ucontext_t` with `struct sigcontext`.
#[repr(C)]
#[derive(Clone, Copy)]
struct Frame {
    info:  [u64; 16],
    flags: u64, link: u64, stack: AltStack,
    mask:  u64, _mask_room: [u64; 16],
    fault_address: u64,
    /// x0 to x30, sp, pc, pstate.
    registers: TaskContext,
    _align: u64,
    // The rest is a list of records: a number, a size, the contents.
    fpu_record: [u32; 2], fpsr: u32, fpcr: u32, v: [[u64; 2]; 32],
    esr_record: [u32; 2], esr: u64,
    end_record: [u32; 2],
}
const FPU_RECORD: [u32; 2] = [0x4650_8001, 528];
const ESR_RECORD: [u32; 2] = [0x4553_5201, 16];

const UCONTEXT: u64 = offset_of!(Frame, flags) as u64;
const RECORDS:  u64 = offset_of!(Frame, fpu_record) as u64;
/// With the room there is for records.
const SIZE:     u64 = RECORDS + 4096;
const _: () = assert!(
    UCONTEXT == 128 && offset_of!(Frame, fault_address) == 128 + 176 && RECORDS == 128 + 464
    && offset_of!(Frame, v) as u64 == RECORDS + 16 && offset_of!(Frame, esr_record) as u64 == RECORDS + 528);

/// Make `task` continue in the handler. `false` if its stack is unusable.
pub unsafe fn enter(task: *mut Task, action: &Action, f: Fault, old_mask: u64) -> bool {
    unsafe {
        let c = &raw mut (*task).ctx;
        let alt = (*task).alt_stack;
        let top = alt.top_for(action.flags, (*c).sp).unwrap_or((*c).sp) & !15;
        // Above the frame: where the program was, as if it had called the handler.
        let caller = top.wrapping_sub(16);
        let at = caller.wrapping_sub(SIZE);
        if at > top || !pa::user_can_write(at, top - at) { return false; }

        let mut info = [0u64; 16];
        info[0] = f.signum as u64;          // si_signo, si_errno
        info[1] = f.code as u32 as u64;     // si_code
        info[2] = f.address;                // si_addr, or the timer's number
        info[3] = f.value;
        let fpu = &(*task).fpu;
        (at as *mut Frame).write(Frame {
            info, flags: 0, link: 0, stack: alt, mask: old_mask, _mask_room: [0; 16],
            fault_address: f.address, registers: *c, _align: 0,
            fpu_record: FPU_RECORD, fpsr: fpu.fpsr as u32, fpcr: fpu.fpcr as u32,
            v: fpu.v.map(|v| [v as u64, (v >> 64) as u64]),
            esr_record: ESR_RECORD, esr: f.error, end_record: [0; 2],
        });
        (caller as *mut [u64; 2]).write([(*c).x[29], (*c).x[30]]);

        (*c).x[0] = f.signum as u64;
        (*c).x[1] = at;
        (*c).x[2] = at + UCONTEXT;
        (*c).x[29] = caller;
        (*c).x[30] = if action.flags & SA_RESTORER != 0 && action.restorer != 0 { action.restorer } else { sigpage(task) };
        (*c).sp = at;
        (*c).pc = action.handler;
        true
    }
}

/// `rt_sigreturn`: go on where the signal interrupted the program, or where
/// the handler has written that it is to go on, and the signals blocked there.
/// `None` if that is impossible.
pub unsafe fn restore(c: &TaskContext) -> Option<(TaskContext, u64)> {
    unsafe {
        let f = get::<Frame>(c.sp).ok()?;
        if f.fpu_record == FPU_RECORD {
            let fpu = FpuState { v: f.v.map(|[low, high]| low as u128 | (high as u128) << 64), fpcr: f.fpcr as u64, fpsr: f.fpsr as u64 };
            FpuState::load(&fpu); // saved for the task when it leaves the CPU
        }
        // `resume_user_context` takes only the condition flags of pstate.
        Some((f.registers, f.mask))
    }
}
