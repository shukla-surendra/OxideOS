// src/kernel/syscall_handler.rs
//! SYSCALL/SYSRET fast-path for OxideOS.
//!
//! musl-libc uses the `syscall` instruction, not `int 0x80`. This module
//! wires up LSTAR/STAR/FMASK so that `syscall` lands in `syscall_entry`.
//!
//! STAR layout (for our GDT):
//!   GDT[0]=null  GDT[1]=kernel-code(0x08)  GDT[2]=kernel-data(0x10)
//!   GDT[3]=user-data(0x18,DPL=3)  GDT[4]=user-code(0x20,DPL=3)
//!   GDT[5..6]=TSS(0x28)
//!
//!   SYSRET (64-bit) loads:
//!     CS ← STAR[63:48] + 16, RPL forced to 3
//!     SS ← STAR[63:48] + 8,  RPL forced to 3
//!
//!   To get CS=0x23 (GDT[4]|RPL=3) and SS=0x1B (GDT[3]|RPL=3):
//!     STAR[63:48] + 16 = 0x20  →  STAR[63:48] = 0x10
//!     STAR[63:48] + 8  = 0x18  →  STAR[63:48] = 0x10  ✓
//!
//! NOTE: do NOT use 0x1B or 0x18 for STAR[63:48] — that shifts CS to GDT[5]
//! (the TSS descriptor), causing a #GP(0x28) on every sysretq.

use core::arch::asm;
use core::arch::naked_asm;
use crate::kernel::serial::SERIAL_PORT;
use crate::kernel::smp;
use crate::kernel::user_mode::TaskContext;
use super::linux_entry::{self, Call};

const IA32_STAR:  u32 = 0xC000_0081;
const IA32_LSTAR: u32 = 0xC000_0082;
const IA32_FMASK: u32 = 0xC000_0084;
const IA32_EFER:  u32 = 0xC000_0080;
const EFER_SCE:   u64 = 1 << 0;

// Dedicated kernel stack for syscall entry.
// Must be a real static — the old hardcoded 0xFFFF800007E1F000 was unmapped.
// The network code runs on it and needs far more than 16 KB in a debug build.
const SYSCALL_STACK_SIZE: usize = 128 * 1024;
static mut SYSCALL_STACK: SyscallStack = SyscallStack([0u8; SYSCALL_STACK_SIZE]);

#[repr(align(16))]
struct SyscallStack([u8; SYSCALL_STACK_SIZE]);

/// Kept at the low end of the stack; gone means that the stack overflowed.
const STACK_GUARD: u64 = 0x5AFE_57AC_5AFE_57AC;

pub unsafe fn init() {
    let stack = core::slice::from_raw_parts_mut(&raw mut SYSCALL_STACK as *mut u8, SYSCALL_STACK_SIZE);
    smp::this().kernel_sp = guard_stack(stack);
    init_core();
    SERIAL_PORT.write_str("syscall/sysret enabled (STAR=0x10/0x08)\n");
}

/// Prepare a stack for system calls. Returns its upper end.
pub unsafe fn guard_stack(stack: &mut [u8]) -> u64 {
    assert!(stack.len() == SYSCALL_STACK_SIZE);
    (stack.as_mut_ptr() as *mut u64).write_volatile(STACK_GUARD);
    stack.as_ptr_range().end as u64
}

/// Let programs on this core make system calls. It must have its `kernel_sp`.
pub unsafe fn init_core() {
    // Enable SYSCALL/SYSRET in EFER.
    let mut efer = rdmsr(IA32_EFER);
    efer |= EFER_SCE;
    wrmsr(IA32_EFER, efer);

    // STAR[63:48] = 0x10 so that SYSRET gets:
    //   CS = (0x10 + 16) | RPL=3 = 0x23  (GDT[4] user-code)
    //   SS = (0x10 +  8) | RPL=3 = 0x1B  (GDT[3] user-data)
    // STAR[47:32] = 0x08  (kernel code selector for SYSCALL entry)
    let star: u64 = (0x10u64 << 48) | (0x08u64 << 32);
    wrmsr(IA32_STAR, star);

    // LSTAR: where syscall jumps.
    let entry_addr = syscall_entry as *const () as u64;
    wrmsr(IA32_LSTAR, entry_addr);

    // FMASK: flags cleared on syscall entry: IF (disable interrupts), DF (the
    // kernel's copies run forwards) and TF (no single steps in the kernel).
    wrmsr(IA32_FMASK, 0x700);
}

#[inline]
unsafe fn rdmsr(msr: u32) -> u64 {
    let lo: u32; let hi: u32;
    asm!("rdmsr", in("ecx") msr, out("eax") lo, out("edx") hi,
         options(nomem, nostack, preserves_flags));
    ((hi as u64) << 32) | lo as u64
}

#[inline]
unsafe fn wrmsr(msr: u32, value: u64) {
    asm!("wrmsr", in("ecx") msr,
         in("eax") value as u32, in("edx") (value >> 32) as u32,
         options(nomem, nostack, preserves_flags));
}

// ── syscall entry trampoline ───────────────────────────────────────────────
//
// On entry (from the `syscall` instruction):
//   rax = syscall number
//   rdi, rsi, rdx, r10, r8, r9 = args 1-6
//   rcx = user return RIP  (saved by syscall)
//   r11 = user RFLAGS     (saved by syscall)
//   rsp = still user RSP  (NOT switched by hardware)
//
// The registers are pushed as a `TaskContext`, the same record `int 0x80`
// produces, so a call that has to wait can park the task and fork can copy it.
#[unsafe(naked)]
unsafe extern "C" fn syscall_entry() {
    naked_asm!(
        // Save user RSP; switch to mapped kernel stack.
        "swapgs",
        "mov gs:[{user_rsp}], rsp",
        "mov rsp, gs:[{stk_top}]",

        "push 0x1b",                       // ss
        "push qword ptr gs:[{user_rsp}]", // rsp
        "push r11",                        // rflags
        "push 0x23",                       // cs
        "push rcx",                        // rip
        "push rax",
        "push rbx",
        "push rcx",
        "push rdx",
        "push rbp",
        "push rsi",
        "push rdi",
        "push r8",
        "push r9",
        "push r10",
        "push r11",
        "push r12",
        "push r13",
        "push r14",
        "push r15",

        // 20 pushes from a 16-byte aligned top: the stack is aligned here.
        "mov rdi, rsp",
        "call {handler}",       // result in rax

        // Linux syscall ABI: everything but rax, rcx and r11 is preserved.
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop r11",
        "pop r10",
        "pop r9",
        "pop r8",
        "pop rdi",
        "pop rsi",
        "pop rbp",
        "pop rdx",
        "pop rcx",              // user RIP
        "pop rbx",
        "mov rsp, [rsp + 32]",  // user RSP (above rax, rip, cs, rflags)
        "swapgs",
        "sysretq",

        user_rsp = const core::mem::offset_of!(smp::Core, user_sp),
        stk_top  = const core::mem::offset_of!(smp::Core, kernel_sp),
        handler  = sym syscall_handler_wrapper,
    );
}

unsafe extern "C" fn syscall_handler_wrapper(ctx: *const TaskContext) -> i64 {
    unsafe {
        // Not every call returns here (sleep, exit), so check on the way in.
        if ((smp::this().kernel_sp - SYSCALL_STACK_SIZE as u64) as *const u64).read_volatile() != STACK_GUARD {
            panic!("system call stack overflow");
        }
        let call = Call::with_x86_numbers(*ctx);
        if let Some(result) = linux_entry::answer_quickly(call.number, call.args) { return result; }
        let entered = smp::enter();
        if entered == smp::Entered::Evicted { smp::give_up(); }
        crate::kernel::scheduler::signals_first(*ctx);
        let result = linux_entry::enter(call);
        smp::leave(entered, true);
        result
    }
}
