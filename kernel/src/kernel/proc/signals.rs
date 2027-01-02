//! Signals: what a process does about each, and running its handlers.
//!
//! A signal is noted in `Task::pending_signals` and acted on just before the
//! task next runs. To run a handler the kernel saves the registers on the
//! program's stack, in the layout Linux uses because programs look into it,
//! and makes the task continue in the handler. When that returns, its return
//! address leads to `rt_sigreturn`, which puts the registers back.

use super::due;
use crate::kernel::arch::signal_frame::{self, enter};
use super::timers;
use super::scheduler::{EXIT_SLEEPING, NSIG, SCHED, TaskState, Task};
use crate::kernel::smp::{current_proc, current_task};
use crate::kernel::paging_allocator as pa;
use crate::kernel::sys::linux_entry::Call;
use crate::kernel::user_mode::{TaskContext, exit_to_kernel};
use crate::kernel::smp::syscall_ctx;

pub const SIG_DFL: u64 = 0;
pub const SIG_IGN: u64 = 1;

const SIGKILL: u8 = 9;
pub const SIGSEGV: u8 = 11;
const SIGSTOP: u8 = 19;

/// They can be neither blocked nor handled.
pub const UNSTOPPABLE: u64 = bit(SIGKILL) | bit(SIGSTOP);

/// Those that stop a process if it does nothing else about them.
pub const STOPPING: u64 = bit(SIGSTOP) | bit(20) | bit(21) | bit(22); // TSTP, TTIN, TTOU

pub const SA_NOCLDSTOP: u64 = 1;
const SA_ONSTACK:   u64 = 0x0800_0000;
const SA_RESTART:   u64 = 0x1000_0000;
const SA_NODEFER:   u64 = 0x4000_0000;
const SA_RESETHAND: u64 = 0x8000_0000;

/// `si_code` of a signal that a timer sent
const SI_TIMER: i32 = -2;

const EINTR:  i64 = -4;
const EFAULT: i64 = -14;
const EINVAL: i64 = -22;
const ENOMEM: i64 = -12;

pub const fn bit(signum: u8) -> u64 { 1 << (signum - 1) }

/// `struct sigaction` as the system call has it.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Action { pub handler: u64, pub flags: u64, pub restorer: u64, pub mask: u64 }

impl Action {
    pub const DEFAULT: Self = Self { handler: SIG_DFL, flags: 0, restorer: 0, mask: 0 };

    /// For OxideOS's own programs, which only name a function.
    pub fn native(handler: u64) -> Self { Self { handler, flags: SA_RESTART, restorer: 0, mask: 0 } }

    /// What a new program starts with: handlers are gone, "ignore" stays.
    pub fn after_exec(self) -> Self {
        Self { handler: if self.handler == SIG_IGN { SIG_IGN } else { SIG_DFL }, ..Self::DEFAULT }
    }

    /// Would `signum` do nothing?
    pub fn ignores(&self, signum: u8) -> bool {
        match self.handler {
            SIG_IGN => true,
            SIG_DFL => matches!(signum, 17 | 18 | 23 | 28), // CHLD, CONT, URG, WINCH
            _ => false,
        }
    }
}

/// Where a handler returns to if the program names nothing itself.
pub unsafe fn sigpage(task: *const Task) -> u64 { unsafe { (&raw const SCHED.tasks[(*task).leader]).as_ref_unchecked().mmap.sigpage } }

/// `stack_t`: where handlers with SA_ONSTACK run.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct AltStack { sp: u64, flags: u32, _pad: u32, size: u64 }

const SS_ONSTACK: u32 = 1;
const SS_DISABLE: u32 = 2;

impl AltStack {
    pub const NONE: Self = Self { sp: 0, flags: SS_DISABLE, _pad: 0, size: 0 };
    /// Is `sp` in it?
    fn has(&self, sp: u64) -> bool { self.flags & SS_DISABLE == 0 && sp > self.sp && sp <= self.sp + self.size }
    /// Where the stack of a handler begins, if that is `flags`' choice.
    pub fn top_for(&self, flags: u64, sp: u64) -> Option<u64> {
        (flags & SA_ONSTACK != 0 && self.flags & SS_DISABLE == 0 && !self.has(sp)).then_some(self.sp + self.size)
    }
}

/// An error of the program itself: signal, `si_code`, address, CPU exception
/// and its error code. Or a timer: its number and value.
#[derive(Clone, Copy)]
pub struct Fault { pub signum: u8, pub code: i32, pub address: u64, pub trap: u64, pub error: u64, pub value: u64 }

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
            if action.handler == SIG_DFL && bit(signum) & STOPPING != 0 {
                super::scheduler::stop((*task).leader, signum);
                if (*proc).stopped_by != 0 { return None; }
                continue;
            }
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
            let old_mask = if core::mem::take(&mut (*task).in_sigsuspend) { (*task).saved_signal_mask } else { (*task).signal_mask };
            let fault = fault.unwrap_or_else(|| {
                let (code, (address, value)) = timers::taken((*proc).pid, signum).map_or((0, (0, 0)), |t| (SI_TIMER, t));
                Fault { signum, code, address, trap: 0, error: 0, value }
            });
            if !pa::with_page_table((*proc).cr3, || enter(task, &action, fault, old_mask)) { return Some(SIGSEGV); }
            (*task).signal_mask = (old_mask | action.mask | if action.flags & SA_NODEFER == 0 { bit(signum) } else { 0 }) & !UNSTOPPABLE;
            return None;
        }
    }
}

/// Stop running the current task here; it goes on with `ctx` when it is next
/// its turn, after acting on its signals.
unsafe fn yield_with(ctx: TaskContext, state: TaskState) -> ! {
    unsafe {
        let task = &raw mut (*(&raw mut SCHED)).tasks[current_task()];
        (*task).ctx = ctx;
        (*task).restarting = false;
        // It is no longer running if it was killed meanwhile.
        if (*task).state == TaskState::Running { (*task).state = state; }
        if state == TaskState::Ready { super::scheduler::go_on_soon(); }
        exit_to_kernel(EXIT_SLEEPING)
    }
}

/// Called when a system call is done: a signal that arrived meanwhile, maybe
/// from the program itself, is acted on before the program goes on.
pub unsafe fn after_call(ctx: &TaskContext, result: i64) {
    unsafe {
        let task = &raw const (*(&raw const SCHED)).tasks[current_task()];
        if ((*task).pending_signals & !(*task).signal_mask != 0 || super::scheduler::is_stopped((*task).leader)) && (*task).state == TaskState::Running {
            yield_with({ let mut c = *ctx; c.set_result(result); c }, TaskState::Ready);
        }
    }
}

/// The program did something the CPU refused. Returns if it has no handler
/// for that.
pub unsafe fn on_fault(ctx: TaskContext, fault: Fault) {
    let signum = fault.signum;
    unsafe {
        let sched = &raw mut SCHED;
        let task  = &raw mut (*sched).tasks[current_task()];
        let action = (*sched).tasks[current_proc()].signal_actions[signum as usize];
        if action.handler <= SIG_IGN || (*task).signal_mask & bit(signum) != 0 { return; }
        (*task).fault = Some(fault);
        (*task).pending_signals |= bit(signum);
        yield_with(ctx, TaskState::Ready);
    }
}

pub unsafe fn set_action(signum: u64, action: Action) -> Result<Action, i64> {
    if signum == 0 || signum as usize >= NSIG { return Err(EINVAL); }
    unsafe {
        let slot = &raw mut (*(&raw mut SCHED)).tasks[current_proc()].signal_actions[signum as usize];
        if bit(signum as u8) & UNSTOPPABLE != 0 { return Err(EINVAL); }
        Ok(core::ptr::replace(slot, action))
    }
}

pub unsafe fn get<T: Copy>(ptr: u64) -> Result<T, i64> {
    unsafe {
        if !pa::user_can_access(ptr, size_of::<T>() as u64) { return Err(EFAULT); }
        Ok((ptr as *const T).read_unaligned())
    }
}

/// Null means that the program doesn't want to know.
unsafe fn put<T: Copy>(ptr: u64, value: T) -> Result<(), i64> {
    unsafe {
        if ptr == 0 { return Ok(()); }
        if !pa::user_can_write(ptr, size_of::<T>() as u64) { return Err(EFAULT); }
        (ptr as *mut T).write_unaligned(value);
    }
    Ok(())
}

/// The calls of Linux programs that are about signals.
pub unsafe fn call(c: &Call) -> Option<i64> {
    let done = |r: Result<(), i64>| Some(r.err().unwrap_or(0));
    unsafe {
        let task = &raw mut (*(&raw mut SCHED)).tasks[current_task()];
        match c.call_number() {
            13 => done((|| {
                let signum = c.arg(0);
                if signum == 0 || signum as usize >= NSIG || c.arg(3) != 8 { return Err(EINVAL); }
                let new = if c.arg(1) != 0 { Some(get::<Action>(c.arg(1))?) } else { None };
                let old = (*(&raw const SCHED)).tasks[current_proc()].signal_actions[signum as usize];
                if let Some(new) = new { set_action(signum, new)?; }
                put(c.arg(2), old)
            })()),
            14 => done(change_mask(c.arg(0), c.arg(1), c.arg(2))),
            15 => {
                if let Some((ctx, mask)) = signal_frame::restore(&c.ctx) {
                    (*task).signal_mask = mask & !UNSTOPPABLE;
                    yield_with(ctx, TaskState::Ready);
                }
                // The frame is damaged.
                (*(&raw mut SCHED)).tasks[current_proc()].killed_by = SIGSEGV;
                *syscall_ctx() = None;
                exit_to_kernel(-(SIGSEGV as i64))
            }
            34 => suspend(&c.ctx, (*task).signal_mask),
            127 => done(put(c.arg(0), (*task).pending_signals & (*task).signal_mask)),
            128 => Some(timed_wait(c).unwrap_or_else(|e| e)),
            130 => match get(c.arg(0)) { Ok(mask) => suspend(&c.ctx, mask), Err(e) => Some(e) },
            131 => done((|| {
                let mut old = (*task).alt_stack;
                let on_it = old.has(c.stack());
                if on_it { old.flags |= SS_ONSTACK; }
                if c.arg(0) != 0 {
                    let new: AltStack = get(c.arg(0))?;
                    if on_it { return Err(-1); } // EPERM
                    if new.flags & !(SS_DISABLE | SS_ONSTACK) != 0 { return Err(EINVAL); }
                    if new.flags & SS_DISABLE == 0 && new.size < 2048 { return Err(ENOMEM); }
                    (*task).alt_stack = if new.flags & SS_DISABLE != 0 { AltStack::NONE } else { AltStack { flags: 0, ..new } };
                }
                put(c.arg(1), old)
            })()),
            // getitimer, setitimer: the real-time one, which sends SIGALRM
            36 if c.arg(0) == 0 => done(put(c.arg(1), timer())),
            38 if c.arg(0) == 0 => done((|| {
                let old = timer();
                let [every_s, every_us, first_s, first_us] = if c.arg(1) != 0 { get::<[u64; 4]>(c.arg(1))? } else { [0; 4] };
                if every_us >= 1_000_000 || first_us >= 1_000_000 { return Err(EINVAL); }
                let ns = |s: u64, us: u64| s.saturating_mul(1_000_000_000).saturating_add(us * 1000);
                let proc = &raw mut (*(&raw mut SCHED)).tasks[current_proc()];
                let first = ns(first_s, first_us);
                (*proc).alarm_deadline = if first == 0 { 0 } else { due::after(first) };
                (*proc).alarm_interval = ns(every_s, every_us);
                if first != 0 { due::at((*proc).alarm_deadline); }
                put(c.arg(2), old)
            })()),
            _ => None,
        }
    }
}

/// `struct itimerval` of the process: interval and time left.
unsafe fn timer() -> [u64; 4] {
    unsafe {
        let proc = &raw const (*(&raw const SCHED)).tasks[current_proc()];
        let left = match (*proc).alarm_deadline { 0 => 0, t => t.saturating_sub(crate::kernel::timer::nanos()).max(1000) };
        let every = (*proc).alarm_interval;
        [every / 1_000_000_000, every % 1_000_000_000 / 1000, left / 1_000_000_000, left % 1_000_000_000 / 1000]
    }
}

/// Block, unblock or set the signals at `new`, and store what was blocked at `old`.
pub unsafe fn change_mask(how: u64, new: u64, old: u64) -> Result<(), i64> {
    unsafe {
        let mask = &raw mut (*(&raw mut SCHED)).tasks[current_task()].signal_mask;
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

/// rt_sigtimedwait: take one of the blocked signals at `arg(0)`, or wait for one. Its
/// handler does not run.
unsafe fn timed_wait(c: &Call) -> Result<i64, i64> {
    unsafe {
        let task = &raw mut (*(&raw mut SCHED)).tasks[current_task()];
        (*task).awaits = 0;
        if c.arg(3) != 8 { return Err(EINVAL); }
        let set = get::<u64>(c.arg(0))? & !UNSTOPPABLE;
        let limit = if c.arg(2) != 0 {
            let [s, ns]: [i64; 2] = get(c.arg(2))?;
            if s < 0 || !(0..1_000_000_000).contains(&ns) { return Err(EINVAL); }
            Some((s as u64).saturating_mul(1_000_000_000).saturating_add(ns as u64))
        } else { None };
        let found = (*task).pending_signals & set;
        if found != 0 {
            let signum = found.trailing_zeros() as u8 + 1;
            // struct siginfo_t: who sent it is not noted.
            let mut info = [0u32; 32];
            info[0] = signum as u32;
            if let Some((number, value)) = timers::taken((*(&raw const SCHED)).tasks[current_proc()].pid, signum) {
                info[2] = SI_TIMER as u32;
                (info[4], info[5], info[6], info[7]) = (number as u32, (number >> 32) as u32, value as u32, (value >> 32) as u32);
            }
            put(c.arg(1), info)?;
            (*task).pending_signals &= !bit(signum);
            return Ok(signum as i64);
        }
        (*task).awaits = set;
        crate::kernel::sys::linux::wait(limit, u64::MAX, 0);
        (*task).awaits = 0;
        Err(-11) // EAGAIN: the time is over
    }
}

/// Wait for a signal with only `mask` blocked. The call always "fails".
unsafe fn suspend(c: &TaskContext, mask: u64) -> Option<i64> {
    unsafe {
        let task = &raw mut (*(&raw mut SCHED)).tasks[current_task()];
        (*task).saved_signal_mask = (*task).signal_mask;
        (*task).in_sigsuspend = true;
        (*task).signal_mask = mask & !UNSTOPPABLE;
        let state = if (*task).pending_signals & !(*task).signal_mask != 0 { TaskState::Ready } else { TaskState::Sleeping(u64::MAX) };
        yield_with({ let mut c = *c; c.set_result(EINTR); c }, state)
    }
}
