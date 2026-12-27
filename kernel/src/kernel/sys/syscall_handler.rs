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
use crate::kernel::user_mode::{TaskContext, CURRENT_SYSCALL_CTX};
use super::syscall::handle_syscall;
use super::syscall_core::{Syscall, SyscallResult};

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

// Top-of-stack pointer, set at init() time.
static mut SYSCALL_STACK_TOP_ADDR: u64 = 0;

// Scratch slot to save the user RSP across the stack switch.
static mut USER_RSP_SAVE: u64 = 0;

pub unsafe fn init() {
    // Compute and store the real stack top address.
    SYSCALL_STACK_TOP_ADDR =
        core::ptr::addr_of!(SYSCALL_STACK) as u64 + SYSCALL_STACK_SIZE as u64;
    (&raw mut SYSCALL_STACK as *mut u64).write_volatile(STACK_GUARD);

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

    SERIAL_PORT.write_str("syscall/sysret enabled (STAR=0x10/0x08)\n");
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
        "mov [rip + {user_rsp}], rsp",
        "mov rsp, [rip + {stk_top}]",

        "push 0x1b",                       // ss
        "push qword ptr [rip + {user_rsp}]", // rsp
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
        "sysretq",

        user_rsp = sym USER_RSP_SAVE,
        stk_top  = sym SYSCALL_STACK_TOP_ADDR,
        handler  = sym syscall_handler_wrapper,
    );
}

unsafe extern "C" fn syscall_handler_wrapper(ctx: *const TaskContext) -> i64 {
    unsafe {
        // Not every call returns here (sleep, exit), so check on the way in.
        if (&raw const SYSCALL_STACK as *const u64).read_volatile() != STACK_GUARD {
            panic!("system call stack overflow");
        }
        let mut c = *ctx;
        // preadv2 and pwritev2, which musl uses for pwrite, are another of the
        // reads and writes unless they ask for something special. RWF_NOAPPEND
        // (0x20) is how our pwrite is anyway.
        if let 327 | 328 = c.rax && c.r9 & !0x20 == 0 {
            let write = c.rax - 327;
            if c.r10 as i64 == -1 {
                c.rax = 19 + write;
            } else if c.rdx == 1 && crate::kernel::paging_allocator::user_can_access(c.rsi, 16) {
                let [ptr, len] = (c.rsi as *const [u64; 2]).read_unaligned();
                (c.rax, c.rsi, c.rdx) = (17 + write, ptr, len);
            }
        }
        CURRENT_SYSCALL_CTX = Some(c);
        let result = dispatch(&c);
        CURRENT_SYSCALL_CTX = None;
        crate::kernel::proc::signals::after_call(&c, result);
        result
    }
}

unsafe fn dispatch(c: &TaskContext) -> i64 {
    unsafe {
        if let Some(result) = super::linux::call(c).or_else(|| crate::kernel::proc::signals::call(c)) { return result; }
        // Linux's sleep calls take a timespec; see `Syscall::Nanosleep`.
        const NANOSLEEP: u64 = 440;
        if c.rax == 9 {
            // Six arguments, one more than `handle_syscall` takes.
            return crate::kernel::proc::vm::map(c.rdi, c.rsi, c.rdx, c.r10, c.r8 as i32, c.r9);
        }
        let result = match c.rax {
            // OxideOS's own calls start at 400, where Linux has others by now:
            // its pidfd_open is our InstallBegin. Programs that enter here find
            // ours 1000 higher.
            n @ 400..1000 => {
                SERIAL_PORT.write_str("[sys] no such Linux call: ");
                SERIAL_PORT.write_decimal(n as u32);
                SERIAL_PORT.write_str("\n");
                SyscallResult::err(-38) // ENOSYS
            }
            1900 => {
                let text = if c.rsi != 0 && crate::kernel::paging_allocator::user_can_access(c.rsi, c.rdx) {
                    core::str::from_utf8(core::slice::from_raw_parts(c.rsi as *const u8, c.rdx as usize)).ok()
                } else { None };
                SyscallResult::ok(text.map_or(-14, |t| crate::kernel::proc::container::call(c.rdi, t, c.r10)))
            }
            // These know nothing of containers, and can do anything.
            1400..2000 if crate::kernel::proc::container::confined() => SyscallResult::err(-38),
            n @ 1400..2000 => handle_syscall(n - 1000, c.rdi, c.rsi, c.rdx, c.r10, c.r8),
            // chdir(path) and mkdir(path, mode); ours take the path's length
            80 | 83 => match super::syscall::user_string(c.rdi) {
                Some(path) => handle_syscall(c.rax, c.rdi, path.len() as u64, 0, 0, 0),
                None       => SyscallResult::err(-14), // EFAULT
            },
            61 => SyscallResult::ok(super::syscall::linux_wait4(c.rdi as i32, c.rsi, c.rdx)),
            // membarrier(command): make every thread see memory the same way.
            // With one processor a task switch does that. 0 asks what there
            // is: the global, private and register-private commands.
            324 => SyscallResult::ok(if c.rdi == 0 { 0x19 } else { 0 }),
            59 => SyscallResult::err(super::syscall::linux_execve(c.rdi, c.rsi, c.rdx)),
            35 => handle_syscall(NANOSLEEP, c.rdi, 0, 0, 0, 0),
            // clock_nanosleep(clock, flags, request, _), relative times only
            230 if c.rsi == 0 => handle_syscall(NANOSLEEP, c.rdx, 0, 0, 0, 0),
            n if Syscall::from(n) == Syscall::Invalid => {
                handle_syscall(n, 0, 0, 0, 0, 0); // logs it
                SyscallResult::err(-38) // ENOSYS
            }
            _ => handle_syscall(c.rax, c.rdi, c.rsi, c.rdx, c.r10, c.r8),
        };
        result.value
    }
}