//! What a signal handler finds on its stack, in the layout Linux uses because
//! programs look into it, and which signal an exception of the CPU stands for.

use super::fpu::FpuState;
use crate::kernel::paging_allocator as pa;
use crate::kernel::proc::signals::{Action, AltStack, Fault, get};
use crate::kernel::proc::signals::sigpage;
use crate::kernel::scheduler::Task;
use crate::kernel::user_mode::TaskContext;

/// Trampoline machine code. When a signal handler of a program that brings none
/// of its own returns, it `ret`s here, which calls rt_sigreturn.
pub const SIGTRAMP_BYTES: &[u8] = &[
    0xb8, 15, 0, 0, 0,  // mov eax, 15
    0x0f, 0x05,         // syscall
    0x0f, 0x0b,         // ud2 (should not reach here)
];

/// The signal for exception `trap` with its error code.
pub fn fault(trap: u64, error: u64, address: u64) -> Fault {
    let (signum, code) = match trap {
        0       => (8, 1),                          // SIGFPE, integer division
        16 | 19 => (8, 7),                          // SIGFPE, floating point
        1       => (5, 2),                          // SIGTRAP
        3       => (5, 1),
        6       => (4, 2),                          // SIGILL
        14      => (11, if error & 1 == 0 { 1 } else { 2 }), // SIGSEGV: not mapped, not allowed
        _       => (11, 0x80),
    };
    Fault { signum, code, address, trap, error, value: 0 }
}

/// `ucontext_t`, with the kernel's `struct sigcontext` in it.
#[repr(C)]
#[derive(Clone, Copy)]
struct UserContext {
    flags: u64, link: u64, stack: AltStack,
    r8: u64, r9: u64, r10: u64, r11: u64, r12: u64, r13: u64, r14: u64, r15: u64,
    rdi: u64, rsi: u64, rbp: u64, rbx: u64, rdx: u64, rax: u64, rcx: u64, rsp: u64, rip: u64, rflags: u64,
    cs: u16, gs: u16, fs: u16, ss: u16,
    error: u64, trap: u64, old_mask: u64, cr2: u64,
    /// Address of the FPU state.
    fpu: u64,
    reserved: [u64; 8],
    mask: u64,
}

/// What a handler finds on the stack: its return address, then the rest.
#[repr(C)]
#[derive(Clone, Copy)]
struct Frame { return_to: u64, context: UserContext, info: [u64; 16] }

const _: () = assert!(size_of::<UserContext>() == 304 && size_of::<Frame>() == 440);

/// Make `task` continue in the handler. `false` if its stack is unusable.
pub unsafe fn enter(task: *mut Task, action: &Action, f: Fault, old_mask: u64) -> bool {
    unsafe {
        let c = &raw mut (*task).ctx;
        let alt = (*task).alt_stack;
        // A function may use 128 bytes below rsp.
        let top = alt.top_for(action.flags, (*c).rsp).unwrap_or((*c).rsp.wrapping_sub(128));
        const FRAME: u64 = size_of::<Frame>() as u64;
        let fpu = top.wrapping_sub(size_of::<FpuState>() as u64) & !63;
        let at  = (fpu.wrapping_sub(FRAME) & !15).wrapping_sub(8);
        if at > top || !pa::user_can_write(at, top - at) { return false; }

        let mut info = [0u64; 16];
        info[0] = f.signum as u64;          // si_signo, si_errno
        info[1] = f.code as u32 as u64;     // si_code
        info[2] = f.address;                // si_addr, or the timer's number
        info[3] = f.value;
        let r = *c;
        (at as *mut Frame).write_unaligned(Frame {
            return_to: if action.restorer != 0 { action.restorer } else { sigpage(task) },
            context: UserContext {
                flags: 0, link: 0, stack: alt,
                r8: r.r8, r9: r.r9, r10: r.r10, r11: r.r11, r12: r.r12, r13: r.r13, r14: r.r14, r15: r.r15,
                rdi: r.rdi, rsi: r.rsi, rbp: r.rbp, rbx: r.rbx, rdx: r.rdx, rax: r.rax, rcx: r.rcx, rsp: r.rsp,
                rip: r.rip, rflags: r.rflags,
                cs: r.cs as u16, gs: 0, fs: 0, ss: r.ss as u16,
                error: f.error, trap: f.trap, old_mask, cr2: f.address, fpu, reserved: [0; 8], mask: old_mask,
            },
            info,
        });
        (fpu as *mut FpuState).write((*task).fpu);

        (*c).rdi = f.signum as u64;
        (*c).rsi = at + core::mem::offset_of!(Frame, info) as u64;
        (*c).rdx = at + core::mem::offset_of!(Frame, context) as u64;
        (*c).rax = 0;
        (*c).rsp = at;
        (*c).rip = action.handler;
        (*c).rflags &= !0x500; // direction and single-step
        true
    }
}

/// `rt_sigreturn`: go on where the signal interrupted the program, or where
/// the handler has written that it is to go on, and the signals blocked there.
/// `None` if that is impossible.
pub unsafe fn restore(c: &TaskContext) -> Option<(TaskContext, u64)> {
    unsafe {
        let u = get::<UserContext>(c.rsp).ok()?;
        if u.rip >> 47 != 0 || u.rsp >> 47 != 0 { return None; } // the CPU would refuse in kernel mode
        if u.fpu != 0 {
            let mut fpu = get::<FpuState>(u.fpu).ok()?;
            fpu.sanitize();
            FpuState::load(&fpu); // saved for the task when it leaves the CPU
        }
        Some((TaskContext {
            r8: u.r8, r9: u.r9, r10: u.r10, r11: u.r11, r12: u.r12, r13: u.r13, r14: u.r14, r15: u.r15,
            rdi: u.rdi, rsi: u.rsi, rbp: u.rbp, rbx: u.rbx, rdx: u.rdx, rax: u.rax, rcx: u.rcx, rsp: u.rsp, rip: u.rip,
            // Only the flags a program may set itself; interrupts stay on.
            rflags: u.rflags & 0x0024_0DD5 | 0x202,
            cs: c.cs, ss: c.ss,
        }, u.mask))
    }
}
