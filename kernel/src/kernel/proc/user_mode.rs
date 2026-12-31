//! Ring-3 bootstrap and user-program loader for OxideOS.
//!
//! Supports loading flat binaries from the kernel's program registry and
//! capturing their stdout output so it can be displayed in the GUI terminal.

use core::arch::{asm, global_asm};

use crate::kernel::arch::{cpu, page_table};
use crate::kernel::smp;

// ── TaskContext ────────────────────────────────────────────────────────────
// Saved register state for a user task. Offsets must match the assembly in
// resume_user_context_trampoline exactly.
//
//   r15    +0    r14    +8    r13   +16   r12   +24
//   r11   +32    r10   +40    r9   +48    r8   +56
//   rdi   +64    rsi   +72   rbp   +80   rdx   +88
//   rcx   +96    rbx  +104   rax  +112
//   rip  +120    cs   +128  rflags+136   rsp  +144   ss +152

#[repr(C)]
#[derive(Clone, Copy)]
pub struct TaskContext {
    pub r15: u64, pub r14: u64, pub r13: u64, pub r12: u64,
    pub r11: u64, pub r10: u64, pub r9:  u64, pub r8:  u64,
    pub rdi: u64, pub rsi: u64, pub rbp: u64, pub rdx: u64,
    pub rcx: u64, pub rbx: u64, pub rax: u64,
    pub rip: u64, pub cs:  u64, pub rflags: u64, pub rsp: u64, pub ss: u64,
}

impl TaskContext {
    pub const fn zeroed() -> Self {
        Self {
            r15:0, r14:0, r13:0, r12:0, r11:0, r10:0, r9:0, r8:0,
            rdi:0, rsi:0, rbp:0, rdx:0, rcx:0, rbx:0, rax:0,
            rip:0, cs:0, rflags:0, rsp:0, ss:0,
        }
    }

    // For code that is the same on all processors; ARM has these functions too.

    /// Where the program goes on, and its stack.
    pub fn pc(&self) -> u64 { self.rip }
    pub fn stack(&self) -> u64 { self.rsp }
    pub fn set_stack(&mut self, sp: u64) { self.rsp = sp; }
    /// The number of the system call it makes. Gone once the result is set.
    pub fn call_number(&self) -> u64 { self.rax }
    /// Is it poll, select, epoll_wait or a relative of them, or sigtimedwait?
    pub fn waits_for_many(&self) -> bool { matches!(self.rax, 7 | 23 | 128 | 232 | 270 | 271 | 281) }
    /// What it passes, counted from 0.
    pub fn arg(&self, n: usize) -> u64 { [self.rdi, self.rsi, self.rdx, self.r10, self.r8, self.r9][n] }
    pub fn set_result(&mut self, value: i64) { self.rax = value as u64; }
    /// Go back to the instruction that made the call: `syscall` and `int 0x80`
    /// have 2 bytes. And past it again.
    pub fn repeat_call(&mut self) { self.rip -= 2; }
    pub fn skip_call(&mut self) { self.rip += 2; }
}

/// Load the bases of FS (the thread-local storage) and GS of a task. That of GS waits where
/// `swapgs` finds it: until then GS is the kernel's.
pub unsafe fn set_segment_bases(fs: u64, gs: u64) {
    for (msr, base) in [(0xC000_0100u32, fs), (0xC000_0102, gs)] {
        unsafe {
            asm!("wrmsr", in("ecx") msr, in("eax") base as u32, in("edx") (base >> 32) as u32,
                options(nostack, nomem));
        }
    }
}

/// The base of the running task's thread-local storage; `known` is what it last
/// told us. Here it can only change it by a system call; on ARM by itself.
pub fn thread_base(known: u64) -> u64 { known }



// ── Output capture ─────────────────────────────────────────────────────────

pub fn output_write(bytes: &[u8]) {
    crate::kernel::scheduler::output_push(bytes);
}

/// What programs write to the terminal, whichever descriptor they use: to the
/// serial port, and while a program is running also to the desktop's terminal.
pub fn console_write(bytes: &[u8]) {
    for &byte in bytes {
        unsafe { crate::kernel::serial::SERIAL_PORT.write_byte(byte); }
    }
    if is_active() { output_write(bytes); }
}

global_asm!(
    r#"
.intel_syntax noprefix

.section .text.enter_user_mode, "ax", @progbits
/* ── resume_user_context_trampoline ──────────────────────────────────────
 * Resumes a previously saved TaskContext (e.g. after preemption or sleep).
 * rdi = *const TaskContext
 *
 * Offsets match TaskContext layout (see user_mode.rs):
 *   r15+0  r14+8  r13+16 r12+24 r11+32 r10+40 r9+48  r8+56
 *   rdi+64 rsi+72 rbp+80 rdx+88 rcx+96 rbx+104 rax+112
 *   rip+120 cs+128 rflags+136 rsp+144 ss+152
 */
.global resume_user_context_trampoline
resume_user_context_trampoline:
    /* Save kernel callee-saved state so exit_to_kernel can return here. */
    mov gs:[{saved} + 0], rsp
    mov gs:[{saved} + 8], rbx
    mov gs:[{saved} + 16], rbp
    mov gs:[{saved} + 24], r12
    mov gs:[{saved} + 32], r13
    mov gs:[{saved} + 40], r14
    mov gs:[{saved} + 48], r15
    pushfq
    pop rax
    mov gs:[{saved} + 56], rax

    /* Push iretq frame: ss rsp rflags cs rip (pushed high→low). */
    push QWORD PTR [rdi + 152]   /* ss     */
    push QWORD PTR [rdi + 144]   /* rsp    */
    push QWORD PTR [rdi + 136]   /* rflags */
    push QWORD PTR [rdi + 128]   /* cs     */
    push QWORD PTR [rdi + 120]   /* rip    */

    /* Restore GPRs — rdi is the base pointer so restore it last. */
    mov r15, [rdi + 0]
    mov r14, [rdi + 8]
    mov r13, [rdi + 16]
    mov r12, [rdi + 24]
    mov r11, [rdi + 32]
    mov r10, [rdi + 40]
    mov r9,  [rdi + 48]
    mov r8,  [rdi + 56]
    mov rsi, [rdi + 72]
    mov rbp, [rdi + 80]
    mov rdx, [rdi + 88]
    mov rcx, [rdi + 96]
    mov rbx, [rdi + 104]
    mov rax, [rdi + 112]
    mov rdi, [rdi + 64]   /* must be last */
    swapgs
    iretq

.att_syntax prefix
"#,
    saved = const core::mem::offset_of!(smp::Core, saved),
);

unsafe extern "C" {
    fn resume_user_context_trampoline(ctx: *const TaskContext) -> i64;
}

/// Is a program running on this core?
pub fn is_active() -> bool { smp::this().active }

/// Run a user task for the first time, entering at `entry` with `stack_top`.
pub unsafe fn launch_at(entry: u64, stack_top: u64, cr3: u64) -> i64 {
    const INTERRUPTS_ON: u64 = 0x202;
    let ctx = TaskContext { rip: entry, cs: 0x23, rflags: INTERRUPTS_ON, rsp: stack_top, ss: 0x1b, ..TaskContext::zeroed() };
    unsafe { resume_user_context(&ctx, cr3) }
}

/// Let a program go on, with the page table `cr3`. Returns what `exit_to_kernel` is given.
pub unsafe fn resume_user_context(ctx: &TaskContext, cr3: u64) -> i64 {
    let ctx = *ctx; // without the lock, what others can reach is not ours
    let on = cpu::irq_save();
    smp::this().active = true;
    unsafe {
        page_table::switch(cr3);
        smp::leave_for(cr3);
        let code = resume_user_context_trampoline(&ctx);
        cpu::irq_restore(on);
        code
    }
}

/// Stop the running program. Only while one is running, and with the kernel's lock.
pub unsafe fn exit_to_kernel(code: i64) -> ! {
    // The kernel's page table first: the program's may be freed next.
    page_table::switch(page_table::kernel_table());

    let core = smp::this();
    core.syscall_ctx = None;
    core.active = false;
    asm!(
        "mov rsp, [rcx]",
        "mov rbx, [rcx + 8]",
        "mov rbp, [rcx + 16]",
        "mov r12, [rcx + 24]",
        "mov r13, [rcx + 32]",
        "mov r14, [rcx + 40]",
        "mov r15, [rcx + 48]",
        "push qword ptr [rcx + 56]",
        "popfq",
        "ret",
        in("rcx") &core.saved,
        in("rax") code,
        options(noreturn)
    );
}
