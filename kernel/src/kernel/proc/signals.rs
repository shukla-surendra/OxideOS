//! Signals: what a process does about each, and running its handlers.
//!
//! A signal is noted in `Task::pending_signals` and acted on just before the
//! task next runs. To run a handler the kernel saves the registers on the
//! program's stack, in the layout Linux uses because programs look into it,
//! and makes the task continue in the handler. When that returns, its return
//! address leads to `rt_sigreturn`, which puts the registers back.

use super::fpu::FpuState;
use super::scheduler::{CURRENT_PROC_IDX, CURRENT_TASK_IDX, EXIT_SLEEPING, NSIG, SCHED, Task, TaskState, USER_SIGTRAMP};
use crate::kernel::paging_allocator as pa;
use crate::kernel::user_mode::{CURRENT_SYSCALL_CTX, TaskContext, exit_to_kernel};

pub const SIG_DFL: u64 = 0;
pub const SIG_IGN: u64 = 1;

const SIGKILL: u8 = 9;
const SIGSEGV: u8 = 11;
const SIGSTOP: u8 = 19;

/// They can be neither blocked nor handled.
const UNSTOPPABLE: u64 = bit(SIGKILL) | bit(SIGSTOP);

const SA_ONSTACK:   u64 = 0x0800_0000;
const SA_RESTART:   u64 = 0x1000_0000;
const SA_NODEFER:   u64 = 0x4000_0000;
const SA_RESETHAND: u64 = 0x8000_0000;

const EINTR:  i64 = -4;
const EFAULT: i64 = -14;
const EINVAL: i64 = -22;
const ENOMEM: i64 = -12;

pub const fn bit(signum: u8) -> u64 { 1 << (signum - 1) }

/// `struct sigaction` as the system call has it.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Action { pub handler: u64, flags: u64, restorer: u64, mask: u64 }

impl Action {
    pub const DEFAULT: Self = Self { handler: SIG_DFL, flags: 0, restorer: 0, mask: 0 };

    /// For OxideOS's own programs, which only name a function.
    pub fn native(handler: u64) -> Self { Self { handler, flags: SA_RESTART, restorer: USER_SIGTRAMP, mask: 0 } }

    /// What a new program starts with: handlers are gone, "ignore" stays.
    pub fn after_exec(self) -> Self {
        Self { handler: if self.handler == SIG_IGN { SIG_IGN } else { SIG_DFL }, ..Self::DEFAULT }
    }

    /// Would `signum` do nothing? Stopping a process is not supported, so the
    /// signals for that do nothing either.
    pub fn ignores(&self, signum: u8) -> bool {
        match self.handler {
            SIG_IGN => true,
            SIG_DFL => matches!(signum, 17..=23 | 28), // CHLD, CONT, STOP, TSTP, TTIN, TTOU, URG, WINCH
            _ => false,
        }
    }
}

/// `stack_t`: where handlers with SA_ONSTACK run.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct AltStack { sp: u64, flags: u32, _pad: u32, size: u64 }

const SS_ONSTACK: u32 = 1;
const SS_DISABLE: u32 = 2;

impl AltStack {
    pub const NONE: Self = Self { sp: 0, flags: SS_DISABLE, _pad: 0, size: 0 };
    fn has(&self, rsp: u64) -> bool { self.flags & SS_DISABLE == 0 && rsp > self.sp && rsp <= self.sp + self.size }
}

/// An error of the program itself: signal, `si_code`, address, CPU exception
/// and its error code.
#[derive(Clone, Copy)]
pub struct Fault { signum: u8, code: i32, address: u64, trap: u64, error: u64 }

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

/// Run `f` with the memory of the program that `cr3` belongs to.
unsafe fn in_memory_of<T>(cr3: u64, f: impl FnOnce() -> T) -> T {
    let saved: u64;
    unsafe {
        core::arch::asm!("mov {}, cr3", out(reg) saved, options(nostack));
        core::arch::asm!("mov cr3, {}", in(reg) cr3, options(nostack));
        let result = f();
        core::arch::asm!("mov cr3, {}", in(reg) saved, options(nostack));
        result
    }
}

/// Act on the pending signals of the task in slot `idx`, which is about to run.
/// Returns the signal that ends the process, if one does.
pub unsafe fn deliver(idx: usize) -> Option<u8> {
    let sched = &raw mut SCHED;
    unsafe {
        let task = &raw mut (*sched).tasks[idx];
        let proc = &raw mut (*sched).tasks[(*task).leader];
        loop {
            let ready = (*task).pending_signals & (!(*task).signal_mask | UNSTOPPABLE);
            if ready == 0 { return None; }
            // One that the program just caused comes first.
            let fault = (*task).fault.take().filter(|f| ready & bit(f.signum) != 0);
            let signum = fault.map_or(ready.trailing_zeros() as u8 + 1, |f| f.signum);
            (*task).pending_signals &= !bit(signum);
            let action = (*proc).signal_actions[signum as usize];
            if action.ignores(signum) { continue; }
            if action.handler == SIG_DFL { return Some(signum); }
            if action.flags & SA_RESETHAND != 0 { (*proc).signal_actions[signum as usize] = Action::DEFAULT; }

            // The system call it was waiting in is made again after the
            // handler, or ends here.
            if core::mem::take(&mut (*task).restarting) {
                let done = (*task).resume.map_or(0, |r| r.done);
                if done > 0 || action.flags & SA_RESTART == 0 {
                    (*task).ctx.skip_call();
                    (*task).ctx.set_result(if done > 0 { done as i64 } else { EINTR });
                    (*task).resume = None;
                }
            }
            return if in_memory_of((*proc).cr3, || enter(task, signum, &action, fault)) { None } else { Some(SIGSEGV) };
        }
    }
}

/// Make `task` continue in the handler. `false` if its stack is unusable.
unsafe fn enter(task: *mut Task, signum: u8, action: &Action, fault: Option<Fault>) -> bool {
    unsafe {
        let c = &raw mut (*task).ctx;
        let alt = (*task).alt_stack;
        let top = if action.flags & SA_ONSTACK != 0 && alt.flags & SS_DISABLE == 0 && !alt.has((*c).rsp) {
            alt.sp + alt.size
        } else {
            (*c).rsp.wrapping_sub(128) // a function may use that much below rsp
        };
        const FRAME: u64 = size_of::<Frame>() as u64;
        let fpu = top.wrapping_sub(512) & !63;
        let at  = (fpu.wrapping_sub(FRAME) & !15).wrapping_sub(8);
        if at > top || !pa::user_can_access(at, top - at) { return false; }

        let old_mask = if core::mem::take(&mut (*task).in_sigsuspend) { (*task).saved_signal_mask } else { (*task).signal_mask };
        let f = fault.unwrap_or(Fault { signum, code: 0, address: 0, trap: 0, error: 0 });
        let mut info = [0u64; 16];
        info[0] = signum as u64;            // si_signo, si_errno
        info[1] = f.code as u32 as u64;     // si_code
        info[2] = f.address;                // si_addr
        let r = *c;
        (at as *mut Frame).write_unaligned(Frame {
            return_to: if action.restorer != 0 { action.restorer } else { USER_SIGTRAMP },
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

        (*c).rdi = signum as u64;
        (*c).rsi = at + core::mem::offset_of!(Frame, info) as u64;
        (*c).rdx = at + core::mem::offset_of!(Frame, context) as u64;
        (*c).rax = 0;
        (*c).rsp = at;
        (*c).rip = action.handler;
        (*c).rflags &= !0x500; // direction and single-step
        (*task).signal_mask = (old_mask | action.mask | if action.flags & SA_NODEFER == 0 { bit(signum) } else { 0 }) & !UNSTOPPABLE;
        true
    }
}

/// Stop running the current task here; it goes on with `ctx` when it is next
/// its turn, after acting on its signals.
unsafe fn yield_with(ctx: TaskContext, state: TaskState) -> ! {
    unsafe {
        let task = &raw mut (*(&raw mut SCHED)).tasks[CURRENT_TASK_IDX];
        (*task).ctx = ctx;
        (*task).restarting = false;
        // It is no longer running if it was killed meanwhile.
        if (*task).state == TaskState::Running { (*task).state = state; }
        exit_to_kernel(EXIT_SLEEPING)
    }
}

/// Called when a system call is done: a signal that arrived meanwhile, maybe
/// from the program itself, is acted on before the program goes on.
pub unsafe fn after_call(ctx: &TaskContext, result: i64) {
    unsafe {
        let task = &raw const (*(&raw const SCHED)).tasks[CURRENT_TASK_IDX];
        if (*task).pending_signals & !(*task).signal_mask != 0 && (*task).state == TaskState::Running {
            yield_with({ let mut c = *ctx; c.set_result(result); c }, TaskState::Ready);
        }
    }
}

/// The program did something the CPU refused. Returns if it has no handler
/// for that.
pub unsafe fn on_fault(ctx: TaskContext, trap: u64, error: u64, address: u64) {
    let (signum, code) = match trap {
        0       => (8, 1),                          // SIGFPE, integer division
        16 | 19 => (8, 7),                          // SIGFPE, floating point
        1       => (5, 2),                          // SIGTRAP
        3       => (5, 1),
        6       => (4, 2),                          // SIGILL
        14      => (SIGSEGV, if error & 1 == 0 { 1 } else { 2 }), // not mapped, not allowed
        _       => (SIGSEGV, 0x80),
    };
    unsafe {
        let sched = &raw mut SCHED;
        let task  = &raw mut (*sched).tasks[CURRENT_TASK_IDX];
        let action = (*sched).tasks[CURRENT_PROC_IDX].signal_actions[signum as usize];
        if action.handler <= SIG_IGN || (*task).signal_mask & bit(signum) != 0 { return; }
        (*task).fault = Some(Fault { signum, code, address, trap, error });
        (*task).pending_signals |= bit(signum);
        yield_with(ctx, TaskState::Ready);
    }
}

pub unsafe fn set_action(signum: u64, action: Action) -> Result<Action, i64> {
    if signum == 0 || signum as usize >= NSIG { return Err(EINVAL); }
    unsafe {
        let slot = &raw mut (*(&raw mut SCHED)).tasks[CURRENT_PROC_IDX].signal_actions[signum as usize];
        if bit(signum as u8) & UNSTOPPABLE != 0 { return Err(EINVAL); }
        Ok(core::ptr::replace(slot, action))
    }
}

unsafe fn get<T: Copy>(ptr: u64) -> Result<T, i64> {
    unsafe {
        if !pa::user_can_access(ptr, size_of::<T>() as u64) { return Err(EFAULT); }
        Ok((ptr as *const T).read_unaligned())
    }
}

/// Null means that the program doesn't want to know.
unsafe fn put<T: Copy>(ptr: u64, value: T) -> Result<(), i64> {
    unsafe {
        if ptr == 0 { return Ok(()); }
        if !pa::user_can_access(ptr, size_of::<T>() as u64) { return Err(EFAULT); }
        (ptr as *mut T).write_unaligned(value);
    }
    Ok(())
}

/// The calls of Linux programs that are about signals.
pub unsafe fn call(c: &TaskContext) -> Option<i64> {
    let done = |r: Result<(), i64>| Some(r.err().unwrap_or(0));
    unsafe {
        let task = &raw mut (*(&raw mut SCHED)).tasks[CURRENT_TASK_IDX];
        match c.rax {
            13 => done((|| {
                let signum = c.rdi;
                if signum == 0 || signum as usize >= NSIG || c.r10 != 8 { return Err(EINVAL); }
                let new = if c.rsi != 0 { Some(get::<Action>(c.rsi)?) } else { None };
                let old = (*(&raw const SCHED)).tasks[CURRENT_PROC_IDX].signal_actions[signum as usize];
                if let Some(new) = new { set_action(signum, new)?; }
                put(c.rdx, old)
            })()),
            14 => done(change_mask(c.rdi, c.rsi, c.rdx)),
            15 => {
                let ended = restore(c);
                // Only returns if the frame is damaged.
                (*(&raw mut SCHED)).tasks[CURRENT_PROC_IDX].killed_by = SIGSEGV;
                CURRENT_SYSCALL_CTX = None;
                let () = ended;
                exit_to_kernel(-(SIGSEGV as i64))
            }
            34 => suspend(c, (*task).signal_mask),
            127 => done(put(c.rdi, (*task).pending_signals & (*task).signal_mask)),
            130 => match get(c.rdi) { Ok(mask) => suspend(c, mask), Err(e) => Some(e) },
            131 => done((|| {
                let mut old = (*task).alt_stack;
                let on_it = old.has(c.rsp);
                if on_it { old.flags |= SS_ONSTACK; }
                if c.rdi != 0 {
                    let new: AltStack = get(c.rdi)?;
                    if on_it { return Err(-1); } // EPERM
                    if new.flags & !(SS_DISABLE | SS_ONSTACK) != 0 { return Err(EINVAL); }
                    if new.flags & SS_DISABLE == 0 && new.size < 2048 { return Err(ENOMEM); }
                    (*task).alt_stack = if new.flags & SS_DISABLE != 0 { AltStack::NONE } else { AltStack { flags: 0, ..new } };
                }
                put(c.rsi, old)
            })()),
            // getitimer, setitimer: the real-time one, which sends SIGALRM
            36 if c.rdi == 0 => done(put(c.rsi, timer())),
            38 if c.rdi == 0 => done((|| {
                let old = timer();
                let [every_s, every_us, first_s, first_us] = if c.rsi != 0 { get::<[u64; 4]>(c.rsi)? } else { [0; 4] };
                if every_us >= 1_000_000 || first_us >= 1_000_000 { return Err(EINVAL); }
                let ticks = |s: u64, us: u64| s.saturating_mul(100).saturating_add(us.div_ceil(10_000));
                let proc = &raw mut (*(&raw mut SCHED)).tasks[CURRENT_PROC_IDX];
                let first = ticks(first_s, first_us);
                (*proc).alarm_deadline = if first == 0 { 0 } else { crate::kernel::timer::get_ticks().saturating_add(first) };
                (*proc).alarm_interval = ticks(every_s, every_us);
                put(c.rdx, old)
            })()),
            _ => None,
        }
    }
}

/// `struct itimerval` of the process: interval and time left.
unsafe fn timer() -> [u64; 4] {
    unsafe {
        let proc = &raw const (*(&raw const SCHED)).tasks[CURRENT_PROC_IDX];
        let left = match (*proc).alarm_deadline { 0 => 0, t => t.saturating_sub(crate::kernel::timer::get_ticks()).max(1) };
        let every = (*proc).alarm_interval;
        [every / 100, every % 100 * 10_000, left / 100, left % 100 * 10_000]
    }
}

/// Block, unblock or set the signals at `new`, and store what was blocked at `old`.
pub unsafe fn change_mask(how: u64, new: u64, old: u64) -> Result<(), i64> {
    unsafe {
        let mask = &raw mut (*(&raw mut SCHED)).tasks[CURRENT_TASK_IDX].signal_mask;
        let before = *mask;
        if new != 0 {
            let set: u64 = get(new)?;
            *mask = match how {
                0 => before | set,
                1 => before & !set,
                2 => set,
                _ => return Err(EINVAL),
            } & !UNSTOPPABLE;
        }
        put(old, before)
    }
}

/// Wait for a signal with only `mask` blocked. The call always "fails".
unsafe fn suspend(c: &TaskContext, mask: u64) -> Option<i64> {
    unsafe {
        let task = &raw mut (*(&raw mut SCHED)).tasks[CURRENT_TASK_IDX];
        (*task).saved_signal_mask = (*task).signal_mask;
        (*task).in_sigsuspend = true;
        (*task).signal_mask = mask & !UNSTOPPABLE;
        let state = if (*task).pending_signals & !(*task).signal_mask != 0 { TaskState::Ready } else { TaskState::Sleeping(u64::MAX) };
        yield_with({ let mut c = *c; c.set_result(EINTR); c }, state)
    }
}

/// `rt_sigreturn`: go on where the signal interrupted the program, or where
/// the handler has written that it is to go on. Returns if that is impossible.
unsafe fn restore(c: &TaskContext) {
    unsafe {
        let Ok(u) = get::<UserContext>(c.rsp) else { return };
        if u.rip >> 47 != 0 || u.rsp >> 47 != 0 { return; } // the CPU would refuse in kernel mode
        if u.fpu != 0 {
            let Ok(mut fpu) = get::<FpuState>(u.fpu) else { return };
            fpu.sanitize();
            FpuState::load(&fpu); // saved for the task when it leaves the CPU
        }
        (*(&raw mut SCHED)).tasks[CURRENT_TASK_IDX].signal_mask = u.mask & !UNSTOPPABLE;
        yield_with(TaskContext {
            r8: u.r8, r9: u.r9, r10: u.r10, r11: u.r11, r12: u.r12, r13: u.r13, r14: u.r14, r15: u.r15,
            rdi: u.rdi, rsi: u.rsi, rbp: u.rbp, rbx: u.rbx, rdx: u.rdx, rax: u.rax, rcx: u.rcx, rsp: u.rsp, rip: u.rip,
            // Only the flags a program may set itself; interrupts stay on.
            rflags: u.rflags & 0x0024_0DD5 | 0x202,
            cs: c.cs, ss: c.ss,
        }, TaskState::Ready)
    }
}
