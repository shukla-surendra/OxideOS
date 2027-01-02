//! Multi-process preemptive round-robin scheduler for OxideOS.
//!
//! Supports up to `MAX_TASKS` concurrent user-mode tasks, each with its own
//! CR3 (per-process page table), captured stdout buffer, and saved register
//! context.  The timer ISR preempts the running task; `tick()` selects the
//! next ready task in round-robin order.
//!
//! # Address layout (per task)
//! Code: `0x0040_0000`  Stack: at the end of the `mmap` area
//! All tasks share the same virtual addresses — per-process CR3 maps them to
//! different physical frames.
//!
//! # Threads
//! Every thread is a task of its own: registers, TLS pointer, signal mask,
//! pending signals. What the threads of a process share (memory, open files,
//! working directory, signal handlers) lives in the slot of
//! the process's first thread, which `Task::leader` names; for that one it is
//! its own slot. The slot is kept until the last thread is gone. A thread id
//! is the task's `pid`, and the process id is the `pid` of the leader.

use alloc::collections::VecDeque;
use crate::kernel::paging_allocator;
use crate::kernel::serial::SERIAL_PORT;
use crate::kernel::smp::{self, current_proc, current_task};
use crate::kernel::user_mode::{TaskContext, set_segment_bases, thread_base};
use crate::kernel::fs::ramfs::FdTable;
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
use crate::kernel::arch::{cpu, fpu::FpuState};
use super::mmap::MmapTable;

pub const MAX_TASKS: usize = 1000;

/// Number of a process or thread: its slot, counted from 1. 0 is none.
pub type Pid = u16;

/// Slots that were ever used: only these are looked at.
static mut USED: usize = 0;
pub fn slots() -> core::ops::Range<usize> { 0..unsafe { USED } }
pub(super) const PAGE_SIZE: usize = 4096;
/// Where flat binaries go; most programs linked at a fixed address do too.
pub(super) const USER_CODE_ADDR: u64 = 0x0040_0000;
/// How far it can grow; Linux has the same limit.
pub const USER_STACK_SIZE: u64 = 8 << 20;

/// How long a task runs at least, in nanoseconds, if others wait: then until the next tick,
/// so 10 to 20 ms. Less if the time of another has come, see `may_hurry`.
pub const SLICE: u64 = due::TICK_NS * 9 / 10;

/// Sentinel: timer ISR preempted the task.
pub const EXIT_PREEMPTED: i64 = i64::MIN;
/// Sentinel: task called the Sleep syscall.
pub const EXIT_SLEEPING:  i64 = i64::MIN + 1;
/// Sentinel: another core took the task away. It must not be touched any more.
pub const EXIT_EVICTED:   i64 = i64::MIN + 2;

// ── Task state ─────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum TaskState {
    Empty,
    Ready,
    Running,
    Sleeping(u64),           // wake at this time, in nanoseconds as `timer::nanos`
    Waiting(Pid),             // waiting for child with this PID to die
    WaitingForMsg(u32, u64), // blocking msgrcv: (queue_id, user msg_out ptr)
    /// Blocked in FUTEX_WAIT on this key, until this time.
    Futex(FutexKey, u64),
    /// Waiting for something `wake_event_waiters` announces, until this time.
    /// Then the task makes its system call again.
    Event(u64),
    /// The first thread of a process ended, with this code; others still run.
    ThreadDone(i64),
    Dead(i64),               // exit code (pages already freed)
}

/// The state of a task that can run now, which a core that is idle should hear of.
fn ready() -> TaskState { smp::more_to_run(); TaskState::Ready }

/// What a futex address stands for: a process (its slot) and an address in it,
/// or a shared memory segment and an offset, equal in every process. Memory
/// from `mmap` that processes share goes by its physical address.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum FutexKey { Private(usize, u64), Shared(u32, u64), Physical(u64) }

impl TaskState {
    pub fn exit_code(self) -> Option<i64> {
        if let TaskState::Dead(code) = self { Some(code) } else { None }
    }
}

pub const CWD_MAX: usize = 256;
/// Nobody but the owner may write.
const DEFAULT_UMASK: u32 = 0o022;
/// The user and group of everything outside of containers.
pub const USER: u32 = 1000;

/// Number of signal slots: 1 to 64, as on Linux; 0 is none.
pub const NSIG: usize = 65;

use super::signals::{self, Action, AltStack, bit};
use super::due;

// Common signal numbers (POSIX).
pub const SIGHUP:  u8 = 1;
pub const SIGINT:  u8 = 2;
pub const SIGQUIT: u8 = 3;
pub const SIGALRM: u8 = 14;
pub const SIGKILL: u8 = 9;
pub const SIGTERM: u8 = 15;
pub const SIGCHLD: u8 = 17;
pub const SIGPIPE: u8 = 13;
pub const SIGCONT: u8 = 18;
pub const SIGSTOP: u8 = 19;
pub const SIGTSTP: u8 = 20;
pub const SIGTTIN: u8 = 21;

// Below the `mmap` area is what has a fixed address: the program, if it was linked at one,
// and behind it the heap. They end where the kernel's own pages begin.
/// Where the heap begins at the earliest.
pub(super) const HEAP_START: u64 = 0x0100_0000;
/// End of programs at a fixed address and of their heap.
pub const FIXED_END: u64 = 0xF_0000_0000;
/// Shared memory segments (`shm.rs`).
pub const SHM_START: u64 = FIXED_END;

pub struct Task {
    pub state:      TaskState,
    pub ctx:        TaskContext,
    pub name:       [u8; 16],
    pub name_len:   usize,
    pub first_run:  bool,
    pub entry:      u64,
    pub cr3:        u64,
    pub pid:        Pid,
    /// Slot of the first thread of this task's process; its own if it is that.
    pub leader:     usize,
    /// Signal that ended the process, or 0; the exit code alone can't tell.
    pub killed_by:  u8,
    /// Where to store 0 and wake a waiter when the thread ends; 0 = nowhere.
    pub clear_tid:  u64,
    /// For a task in `TaskState::Futex`: when it came, and its wake-up bits.
    futex_seq:      u64,
    futex_bits:     u32,
    /// What can end its `TaskState::Event`.
    interest: Interest,
    /// Deadline of the call the task is making again after `wait_for_event`.
    pub resume:     Option<Resume>,
    /// PID of the parent that fork'd this task; 0 = no parent.
    pub parent_pid: Pid,
    /// Process group: those a terminal's Ctrl+C is for together.
    pub pgid:       Pid,
    /// Session: those that share a controlling terminal, by the pid of the
    /// first. 0: started by the kernel, or from there; theirs is the console.
    pub sid:        Pid,
    /// IA32_FS_BASE MSR value for this task's TLS pointer (set via arch_prctl).
    pub fs_base:    u64,
    /// The same for IA32_GS_BASE, which programs may use as they like. Firefox
    /// keeps the memory of WebAssembly there.
    pub gs_base:    u64,
    /// Current userspace heap break (virtual address).
    pub heap_end:   u64,
    /// Per-process open file-descriptor table.
    /// FDs 0/1/2 (stdin/stdout/stderr) are reserved; real files start at FD 3.
    pub fd_table:   smp::Of<FdTable>,
    /// Current working directory (null-terminated UTF-8 path).
    pub cwd:        [u8; CWD_MAX],
    pub cwd_len:    usize,
    /// Permissions that files made by the process don't get (`umask`).
    pub umask:      u32,
    /// Which container the process is in; 0 is none. See `container`.
    pub container:  u16,
    /// It is to end, as there is no memory for it. See `limits`.
    pub out_of_memory: bool,
    /// It is `oci` itself, which has gone in and not yet become a program of the
    /// container: it may still make the calls of native programs.
    pub guest:      bool,
    /// The user and groups it runs as.
    pub ids:        super::ids::Ids,
    /// Path of the program being run, cut short if it is very long.
    exe:            [u8; CWD_MAX],
    exe_len:        usize,
    /// Its arguments, each ended by a 0.
    pub args:       alloc::vec::Vec<u8>,
    /// Its environment; see `env`.
    pub env:        alloc::vec::Vec<u8>,
    /// Whoever sits at the console or the desktop started it there. It ends when they
    /// log out, and only such a process gets what is typed on the console.
    pub seat:       bool,
    /// Cycles of the processor that the process had, and the tick at which it began.
    pub cycles:     u64,
    /// The same of its children that ended and that it waited for.
    pub children_cycles: u64,
    /// The signal that stopped the process; 0: it is not stopped. For the first thread.
    pub stopped_by: u8,
    /// It was stopped or goes on, and its parent was not told by `wait` yet.
    pub stop_news: bool,
    pub began:      u64,
    /// Bitmask of pending signals (bit N = signal N+1 is pending).
    pub pending_signals: u64,
    /// Bitmask of blocked signals (sigprocmask). SIGKILL/SIGSTOP can't be blocked.
    pub signal_mask: u64,
    /// Saved mask to restore after sigsuspend's signal handler returns.
    pub saved_signal_mask: u64,
    /// The signals that sigtimedwait waits for now.
    pub awaits: u64,
    /// Set while a sigsuspend is in progress; cleared by sigreturn.
    pub in_sigsuspend: bool,
    /// Time at which SIGALRM fires; 0 = no alarm armed.
    pub alarm_deadline: u64,
    /// After that, SIGALRM comes again every so many nanoseconds; 0 = never.
    pub alarm_interval: u64,
    /// What it waited for has come: it goes before those that only compute.
    hurry: bool,
    /// What the process does about each signal (index = signal number).
    pub signal_actions: [Action; NSIG],
    /// Where handlers that ask for it run.
    pub alt_stack: AltStack,
    /// The error of the program behind a pending signal.
    pub fault: Option<signals::Fault>,
    /// `ctx` is just before a system call that is to be made again.
    pub restarting: bool,
    /// Shared memory attachments for this process.
    pub shm_attaches: [crate::kernel::shm::ShmAttach; crate::kernel::shm::MAX_ATTACH],
    /// Initial RSP for the first-run launch — points to the argc value on the
    /// user stack (System V AMD64 ABI). Set by spawn() / exec_binary().
    pub initial_rsp: u64,
    /// Address space handed out by anonymous mmap.
    pub mmap:       smp::Of<MmapTable>,
    /// x87/SSE registers while the task is not running.
    pub fpu:        FpuState,
}

impl Task {
    const fn empty() -> Self {
        let mut cwd = [0u8; CWD_MAX];
        cwd[0] = b'/';
        Self {
            state:      TaskState::Empty,
            ctx:        TaskContext::zeroed(),
            name:       [0u8; 16],
            name_len:   0,
            first_run:  true,
            entry:      USER_CODE_ADDR,
            cr3:        0,
            pid:        0,
            leader:     0,
            killed_by:  0,
            clear_tid:  0,
            futex_seq:  0,
            futex_bits: 0,
            interest:   Interest::ALL,
            resume:     None,
            parent_pid: 0,
            pgid:       0,
            sid:        0,
            fs_base:    0,
            gs_base:    0,
            heap_end:   0,
            fd_table:   smp::Of::new(&smp::FILES, FdTable::new()),
            cwd,
            cwd_len:    1, // "/"
            umask:      DEFAULT_UMASK,
            container:  0,
            out_of_memory: false,
            guest:      false,
            ids:        super::ids::Ids::new(USER, USER),
            exe:        [0u8; CWD_MAX],
            exe_len:    0,
            args:       alloc::vec::Vec::new(),
            env:        alloc::vec::Vec::new(),
            seat:       false,
            cycles:     0,
            children_cycles: 0,
            stopped_by: 0,
            stop_news:  false,
            began:      0,
            pending_signals: 0,
            signal_mask: 0,
            saved_signal_mask: 0,
            awaits: 0,
            in_sigsuspend: false,
            alarm_deadline: 0,
            alarm_interval: 0,
            hurry: false,
            signal_actions: [Action::DEFAULT; NSIG],
            alt_stack: AltStack::NONE,
            fault: None,
            restarting: false,
            shm_attaches: [const { crate::kernel::shm::ShmAttach::empty() }; crate::kernel::shm::MAX_ATTACH],
            initial_rsp: 0,
            mmap:       smp::Of::new(&smp::MEMORY, MmapTable::new()),
            fpu:        FpuState::new(),
        }
    }

    pub fn name_str(&self) -> &str {
        core::str::from_utf8(&self.name[..self.name_len]).unwrap_or("?")
    }
}

// ── Scheduler state ────────────────────────────────────────────────────────

pub struct Scheduler {
    pub tasks:           [Task; MAX_TASKS],
    /// The task that began to run last, on any core.
    pub current:         usize,
}

impl Scheduler {
    const fn new() -> Self {
        Self {
            tasks:           [const { Task::empty() }; MAX_TASKS],
            current:         0,
        }
    }
}

pub static mut SCHED: Scheduler = Scheduler::new();

// ── Output capture ─────────────────────────────────────────────────────────

/// What programs wrote to the console and the desktop hasn't shown yet. One
/// buffer for all, so that it stays in the order it was written.
static mut OUTPUT: [u8; 64 * 1024] = [0; 64 * 1024];
static mut OUTPUT_LEN: usize = 0;

/// Called from `user_mode::output_write` on every Write(fd=1) syscall. What
/// doesn't fit is lost.
pub fn output_push(bytes: &[u8]) {
    unsafe {
        let buffer = &mut *(&raw mut OUTPUT);
        let n = bytes.len().min(buffer.len() - OUTPUT_LEN);
        buffer[OUTPUT_LEN..OUTPUT_LEN + n].copy_from_slice(&bytes[..n]);
        OUTPUT_LEN += n;
    }
}

/// Take all of it.
pub fn output_drain(f: impl FnOnce(&[u8])) {
    unsafe {
        if OUTPUT_LEN == 0 { return; }
        f(&(&*(&raw const OUTPUT))[..OUTPUT_LEN]);
        OUTPUT_LEN = 0;
    }
}

// ── Public API ─────────────────────────────────────────────────────────────

/// Snapshot used by the `ps` terminal command.
#[derive(Clone, Copy)]
pub struct TaskInfo {
    pub pid:      Pid,
    pub name:     [u8; 16],
    pub name_len: usize,
    pub state:    TaskState,
}

pub fn task_infos() -> alloc::vec::Vec<TaskInfo> {
    unsafe {
        let sched = &raw const SCHED;
        let mut out = alloc::vec![TaskInfo { pid: 0, name: [0u8; 16], name_len: 0, state: TaskState::Empty }; USED];
        for i in slots() {
            let t = &(*sched).tasks[i];
            if is_extra_thread(i) { continue; }
            out[i] = TaskInfo {
                pid:      t.pid,
                name:     t.name,
                name_len: t.name_len,
                state:    match t.state {
                    TaskState::Futex(..) | TaskState::Event(_) | TaskState::ThreadDone(_) => TaskState::Sleeping(0),
                    other => other,
                },
            };
        }
        out
    }
}

/// Spawn a task from a binary blob (flat `org 0x400000` or ELF64).
///
/// Finds a free slot, creates a per-process page table, maps code + stack,
/// and marks the task Ready.  Returns the 1-based PID on success.
pub unsafe fn spawn(code: &[u8], name: &str) -> Result<Pid, &'static str> { unsafe { spawn_with(code, name, &[]) } }

/// The same for the shell on the console.
#[cfg_attr(feature = "gui", allow(dead_code))]
pub unsafe fn spawn_at_console(code: &[u8], name: &str) -> Result<Pid, &'static str> {
    let pid = unsafe { spawn(code, name)? };
    if let Some(slot) = find_live(pid) { (*(&raw mut SCHED)).tasks[slot].seat = true; }
    Ok(pid)
}

/// The same with arguments behind the name. It runs as the user for whom the desktop
/// does this, or as the computer's owner.
pub unsafe fn spawn_with(code: &[u8], name: &str, args: &[&[u8]]) -> Result<Pid, &'static str> {
    use super::{accounts, env, ids};
    let who = if ids::acting() { accounts::session().cloned() } else { None };
    let (seat, who) = (who.is_some(), who.unwrap_or_else(accounts::owner));
    let (env, ids) = (env::defaults(&who), who.ids());
    let sched = &raw mut SCHED;

    // Find a free slot.
    let slot = free_slot().ok_or("too many programs and threads are running")?;

    let argv: alloc::vec::Vec<&[u8]> = core::iter::once(name.as_bytes()).chain(args.iter().copied()).collect();
    let image = unsafe { super::image::build_native(&super::binary::Binary::Bytes(code.into()), &argv, &env, &ids) }.map_err(|e| e.message())?;

    // Initialise the task slot.
    let pid  = (slot + 1) as Pid;
    let task = &raw mut (*sched).tasks[slot];

    (*task).state           = ready();
    (*task).first_run       = true;
    (*task).ctx             = TaskContext::zeroed();
    (*task).entry           = image.entry;
    (*task).cr3             = image.cr3;
    (*task).initial_rsp     = image.rsp;
    (*task).pid             = pid;
    (*task).leader          = slot;
    (*task).killed_by       = 0;
    (*task).clear_tid       = 0;
    (*task).resume          = None;
    (*task).parent_pid      = 0;
    (*task).pgid            = pid;
    (*task).sid             = 0;
    (*task).fs_base         = 0;
    (*task).gs_base         = 0;
    (*task).heap_end        = image.heap;
    *(*task).fd_table           = FdTable::new();
    (*task).cwd                 = [0u8; CWD_MAX];
    let home = if crate::kernel::fs::rootfs::is_dir(&who.home) && who.home.len() < CWD_MAX { &who.home[..] } else { "/" };
    (&mut (*task).cwd)[..home.len()].copy_from_slice(home.as_bytes());
    (*task).cwd_len             = home.len();
    (*task).umask               = DEFAULT_UMASK;
    (*task).container           = 0;
    (*task).out_of_memory       = false;
    (*task).guest               = false;
    (*task).ids                 = ids;
    (*task).env                 = env;
    (*task).seat                = seat;
    (*task).set_exe(name.as_bytes());
    (*task).args                = image.args;
    (*task).cycles              = 0;
    (*task).children_cycles     = 0;
    ((*task).stopped_by, (*task).stop_news) = (0, false);
    (*task).began               = crate::kernel::timer::get_ticks();
    (*task).pending_signals     = 0;
    (*task).signal_mask         = 0;
    (*task).saved_signal_mask   = 0;
    (*task).awaits              = 0;
    (*task).in_sigsuspend       = false;
    (*task).alarm_deadline      = 0;
    (*task).alarm_interval      = 0;
    super::timers::forget((*task).pid);
    (*task).signal_actions      = [Action::DEFAULT; NSIG];
    (*task).alt_stack           = AltStack::NONE;
    (*task).fault               = None;
    (*task).restarting          = false;
    (*task).shm_attaches    = [const { crate::kernel::shm::ShmAttach::empty() }; crate::kernel::shm::MAX_ATTACH];
    *(*task).mmap           = image.mmap;
    (*task).fpu             = FpuState::new();

    let bytes = name.as_bytes();
    let len   = bytes.len().min(16);
    let name_dst = core::ptr::addr_of_mut!((*task).name) as *mut u8;
    unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), name_dst, len); }
    (*task).name_len = len;

    unsafe {
        SERIAL_PORT.write_str("scheduler: spawned '");
        SERIAL_PORT.write_str(name);
        SERIAL_PORT.write_str("' pid=");
        SERIAL_PORT.write_decimal(pid as u32);
        SERIAL_PORT.write_str(" slot=");
        SERIAL_PORT.write_decimal(slot as u32);
        SERIAL_PORT.write_str(" entry=");
        SERIAL_PORT.write_hex64(image.entry);
        SERIAL_PORT.write_str("\n");
    }

    Ok(pid)
}

/// Start a program that has a pseudo-terminal: it is the first of a session there.
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
pub unsafe fn spawn_in_terminal(code: &[u8], name: &str, terminal: usize) -> Result<Pid, &'static str> {
    use crate::kernel::{fs::ramfs::{FdBackend, FdEntry}, kobj, pty};
    let pid = unsafe { spawn(code, name)? };
    let task = &mut (*(&raw mut SCHED)).tasks[pid as usize - 1];
    task.sid = pid;
    pty::give(terminal, pid, task.ids.real().0, task.ids.real().1);
    let slave = FdEntry::new(FdBackend::Object, kobj::pty_slave(terminal).map_err(|_| "there are too many files open")?, true);
    for fd in 0..3 { task.fd_table.entries[fd] = Some(slave); }
    for _ in 0..2 { slave.addref(); }
    Ok(pid)
}

/// True if a new task may take the slot: nothing of the old one is left, not
/// even memory that `reap_killed` has yet to free.
fn slot_is_free(task: &Task) -> bool {
    match task.state {
        TaskState::Empty => true,
        TaskState::Dead(_) => task.cr3 == 0,
        _ => false,
    }
}

/// A slot for a new task. One that still holds an exit code its parent has not
/// asked for is only taken when there is no other.
unsafe fn free_slot() -> Option<usize> {
    let sched = &raw const SCHED;
    // The pid comes with the slot. It must not be that of a group or session
    // whose first process ended before the others, nor of one whose end is still to be told.
    let unused = |i: usize| !(*(&raw const ENDED)).iter().any(|e| e.0 as usize == i + 1) && !slots().any(|j| {
        let t = &(*sched).tasks[j];
        t.state != TaskState::Empty && j != i && (t.pgid as usize == i + 1 || t.sid as usize == i + 1)
    });
    let slot = slots().find(|&i| (*sched).tasks[i].state == TaskState::Empty && unused(i))
        .or_else(|| slots().find(|&i| slot_is_free(&(*sched).tasks[i]) && (*sched).tasks[i].parent_pid == 0 && unused(i)))
        .or_else(|| (USED < MAX_TASKS).then_some(USED))
        .or_else(|| slots().find(|&i| slot_is_free(&(*sched).tasks[i])))?;
    USED = USED.max(slot + 1);
    Some(slot)
}

/// True for a thread that is not the first of its process.
unsafe fn is_extra_thread(i: usize) -> bool {
    let sched = &raw const SCHED;
    (*sched).tasks[i].state != TaskState::Empty && (*sched).tasks[i].leader != i
}

/// The threads of the process in slot `proc` that have not ended.
unsafe fn live_threads(proc: usize) -> impl Iterator<Item = usize> {
    slots().filter(move |&i| {
        let task = unsafe { &(*(&raw const SCHED)).tasks[i] };
        task.leader == proc && !matches!(task.state,
            TaskState::Empty | TaskState::Dead(_) | TaskState::ThreadDone(_))
    })
}

/// Do away with every thread of `proc` but the first.
unsafe fn drop_threads(proc: usize) {
    let sched = &raw mut SCHED;
    for i in slots() {
        if i != proc && is_extra_thread(i) && (*sched).tasks[i].leader == proc {
            (*sched).tasks[i].state = TaskState::Empty;
            (*sched).tasks[i].pid   = 0;
        }
    }
}

/// End the process in slot `proc` with all its threads, and tell its parent.
/// Must run on the kernel's page table: the process's own is freed at once,
/// since waitpid only needs the exit code.
unsafe fn end_process(proc: usize, code: i64) -> (Pid, i64) {
    let sched = &raw mut SCHED;
    let task  = &raw mut (*sched).tasks[proc];
    smp::evict(proc);
    (*task).state = TaskState::Dead(code);
    (*task).stopped_by = 0;
    LOOK_AT_ALL = true;
    drop_threads(proc);
    if (*task).sid == (*task).pid { crate::kernel::pty::leave((*task).sid); }
    close_files(proc);
    if (*task).cr3 != 0 {
        super::vm::free((*task).cr3, core::mem::replace(&mut *(*task).mmap, MmapTable::new()));
        (*task).cr3 = 0;
    }
    super::container::process_ended(proc);
    // Nobody is left who could let the jobs go on that it had stopped: they end, unless they
    // chose not to.
    for i in slots() {
        let child = &(*sched).tasks[i];
        if child.parent_pid != (*task).pid || !is_stopped(i) || child.pgid == (*task).pgid || has_keeper(i) { continue; }
        let group = child.pgid;
        for signum in [SIGHUP, SIGCONT] { signal_group(group, signum); }
    }
    // Nobody will ask for its children, and who gets this pid next is not their parent.
    for i in slots() {
        if (*sched).tasks[i].parent_pid == (*task).pid { (*sched).tasks[i].parent_pid = 0; }
    }
    // So that bash and other shells notice.
    if (*task).parent_pid != 0 { send_signal((*task).parent_pid, SIGCHLD); }
    ((*task).pid, code)
}

/// A process that was killed from outside may not have been looked at yet: free its
/// memory now, before its slot is given up. It must not be the running one. The console or
/// the desktop is told, too: the process may have had windows.
pub unsafe fn finish_killed(proc: usize) {
    let task = unsafe { &(*(&raw const SCHED)).tasks[proc] };
    if let TaskState::Dead(code) = task.state && task.cr3 != 0 {
        unsafe { (*(&raw mut ENDED)).push_back(end_process(proc, code)); }
        smp::wake_first();
    }
}

/// Some task could run right now, so the main loop should come straight back
/// instead of idling until the next interrupt.
pub fn has_more_to_run() -> bool {
    slots().any(|i| unsafe { can_run(i) })
}

/// Ready, and not of a stopped process.
unsafe fn can_run(i: usize) -> bool {
    let tasks = unsafe { &(*(&raw const SCHED)).tasks };
    tasks[i].state == TaskState::Ready && tasks[tasks[i].leader].stopped_by == 0
}

/// Close the files of the task in slot `idx`, which has ended.
unsafe fn close_files(idx: usize) {
    let sched = &raw mut SCHED;
    let pid = (*sched).tasks[idx].pid;
    (*sched).tasks[idx].fd_table.close_from(pid, 0);
    crate::kernel::fs::locks::on_exit(pid);
    *(*sched).tasks[idx].fd_table = FdTable::new();
}

/// Advance the scheduler by one GUI frame (round-robin).
///
/// Runs one task for a slice. When it blocks before the slice is over, the next
/// one gets its turn right away, for up to a timer tick: threads that hand work
/// to each other must not wait for a frame every time.
/// Returns `Some((pid, exit_code))` when a process ends, else `None`.
pub unsafe fn tick() -> Option<(Pid, i64)> {
    crate::kernel::tty::suspend_if_asked();
    if let Some(ended) = also_ended() { return Some(ended); }
    turns()
}

/// One more process that ended, without running any.
pub fn also_ended() -> Option<(Pid, i64)> { unsafe { (*(&raw mut ENDED)).pop_front() } }

/// Processes that ended on other cores than the first, or that their parent was told of
/// first. The first core tells the console or the desktop of them.
static mut ENDED: VecDeque<(Pid, i64)> = VecDeque::new();

/// The same for the other cores.
pub unsafe fn take_turns() {
    if let Some(ended) = turns() { (*(&raw mut ENDED)).push_back(ended); smp::wake_first(); }
}

unsafe fn turns() -> Option<(Pid, i64)> {
    let start = crate::kernel::timer::get_ticks();
    crate::kernel::procfs::count_load(start);
    loop {
        let (ran, ended) = run_next();
        if ended.is_some() || !ran || crate::kernel::timer::get_ticks() != start { return ended; }
    }
}

/// Something happened that a waiting task may have to be told: a process
/// ended or was killed, or a message queue is being waited for.
static mut LOOK_AT_ALL: bool = false;
/// The tick at which all tasks were looked at last.
static mut LOOKED_AT: u64 = u64::MAX;

/// See whether the wait of the task in slot `i` is over. Returns the process
/// if this is one that was killed from outside: its memory is freed here.
unsafe fn look_at(i: usize) -> Option<(Pid, i64)> {
    let sched = &raw mut SCHED;
    let task  = &raw mut (*sched).tasks[i];
    match (*task).state {
        TaskState::Dead(code) if (*task).cr3 != 0 => return Some(end_process(i, code)),
        // A message in the queue it waits for?
        TaskState::WaitingForMsg(queue_id, msg_ptr) => {
            LOOK_AT_ALL = true; // next time too
            let mut msg = crate::kernel::ipc::Message::empty();
            if crate::kernel::ipc::take(queue_id, &mut msg) == 0 {
                // The address is one of that program, and none is running now.
                let cr3 = (*sched).tasks[(*task).leader].cr3;
                let taken = paging_allocator::with_page_table(cr3, || {
                    let ok = paging_allocator::user_can_write(msg_ptr, size_of_val(&msg) as u64);
                    if ok { core::ptr::write_unaligned(msg_ptr as *mut crate::kernel::ipc::Message, msg); }
                    ok
                });
                (*task).ctx.set_result(if taken { 0 } else { -14 }); // EFAULT
                (*task).state   = ready();
            }
        }
        // Has the child died? Then this is the end of it.
        TaskState::Waiting(child_pid) => {
            let child = slots().find(|&j| (*sched).tasks[j].pid == child_pid).map(|j| &raw mut (*sched).tasks[j]);
            let result = match child.map(|c| (*c).state) {
                Some(TaskState::Dead(code)) => code,
                Some(_) => return None,
                None    => ECHILD, // another thread was told first
            };
            if let Some(child) = child {
                finish_killed((*child).leader);
                (*child).state      = TaskState::Empty;
                (*child).pid        = 0;
                (*child).parent_pid = 0;
            }
            (*task).ctx.set_result(result);
            (*task).state   = ready();
        }
        _ => {}
    }
    None
}

/// The state of a task whose time has come, or that gets a signal.
unsafe fn hurry(i: usize) {
    let task = &raw mut (*(&raw mut SCHED)).tasks[i];
    ((*task).state, (*task).hurry) = (ready(), true);
    HURRY = true;
}
/// The running task only goes back to the scheduler to be told of a signal, or comes from its
/// handler: that is not the end of its turn.
pub unsafe fn go_on_soon() {
    (*(&raw mut SCHED)).tasks[current_task()].hurry = true;
    HURRY = true;
}
/// There may be such a task.
static mut HURRY: bool = false;

/// Whether such a task may have this core before its turn. Together they get no more of it
/// than the others, or one that computes long and sleeps for a moment would keep them out.
fn may_hurry() -> bool {
    let core = smp::this();
    let now = if smp::is_running() { crate::kernel::timer::nanos().saturating_sub(core.begun) } else { 0 };
    (if core.hurried { core.ahead + now } else { core.ahead.saturating_sub(now) }) < due::TICK_NS / 2
}

/// Wake the tasks whose time has come, send the signals that are due, and find out when the
/// next is.
pub unsafe fn wake_due() {
    let now = crate::kernel::timer::nanos();
    let mut next = u64::MAX;
    for i in slots() {
        let task = &raw mut (*(&raw mut SCHED)).tasks[i];
        match (*task).state {
            TaskState::Empty | TaskState::Dead(_) => continue,
            TaskState::Sleeping(until) | TaskState::Event(until) if now >= until => hurry(i),
            TaskState::Futex(_, until) if now >= until => { wake_futex_task(i, ETIMEDOUT); hurry(i); }
            TaskState::Sleeping(until) | TaskState::Event(until) | TaskState::Futex(_, until) => next = next.min(until),
            _ => {}
        }
        if (*task).alarm_deadline == 0 { continue; }
        if now >= (*task).alarm_deadline {
            let (due, every) = ((*task).alarm_deadline, (*task).alarm_interval);
            (*task).alarm_deadline = if every == 0 { 0 } else { due + ((now - due) / every + 1) * every };
            send_signal((*task).pid, SIGALRM);
        }
        if (*task).alarm_deadline != 0 { next = next.min((*task).alarm_deadline); }
    }
    due::all_until(next.min(super::timers::send_due(now)));
}

/// Wake the tasks whose wait is over, then run the next Ready one. Returns
/// whether there was one, and what ended.
unsafe fn run_next() -> (bool, Option<(Pid, i64)>) {
    let sched = &raw mut SCHED;
    let now   = crate::kernel::timer::get_ticks();

    // With hundreds of tasks this must not be done at every switch: only the
    // task that ran last can have begun to wait since.
    if LOOK_AT_ALL || LOOKED_AT != now {
        LOOK_AT_ALL = false;
        for i in slots() {
            let killed = look_at(i);
            if killed.is_some() { return (true, killed); } // LOOK_AT_ALL is set again
        }
        // Programs that read the clock themselves rely on it that somebody checks it.
        crate::kernel::syscall::realtime_base(now);
        LOOKED_AT = now;
    } else {
        look_at(current_task());
    }
    if due::is_now() { wake_due(); }

    if HURRY && may_hurry() {
        HURRY = slots().any(|i| (*sched).tasks[i].hurry);
        if let Some(idx) = slots().find(|&i| (*sched).tasks[i].hurry && can_run(i)) { return (true, run(idx, true)); }
    }

    // Round-robin: find the next Ready task starting after `current`.
    let start  = (*sched).current + 1;
    let is_ready = |&i: &usize| can_run(i);
    let Some(idx) = (start..USED).find(is_ready).or_else(|| (0..start.min(USED)).find(is_ready)) else {
        return (false, None);
    };
    (*sched).current = idx;
    (true, run(idx, false))
}

/// Run the task in slot `idx` until it waits or its time is up. `hurried`: before its turn.
/// Returns the process if it ended.
unsafe fn run(idx: usize, hurried: bool) -> Option<(Pid, i64)> {
    let sched = &raw mut SCHED;
    (*sched).tasks[idx].hurry = false;
    let proc = (*sched).tasks[idx].leader;
    smp::begin(idx, proc, hurried);

    // Deliver any pending signals before the task runs.
    if (*sched).tasks[idx].pending_signals != 0 {
        if let Some(signum) = signals::deliver(idx) {
            (*sched).tasks[proc].killed_by = signum;
            smp::end();
            return Some(end_process(proc, 128 + signum as i64));
        }
        // One that it had blocked until now may have stopped it.
        if (*sched).tasks[proc].stopped_by != 0 { smp::end(); return None; }
    }
    (*sched).tasks[idx].restarting = false;

    (*sched).tasks[idx].state = TaskState::Running;

    let first  = (*sched).tasks[idx].first_run;
    let entry  = (*sched).tasks[idx].entry;
    let cr3    = (*sched).tasks[proc].cr3;

    let initial_rsp = (*sched).tasks[idx].initial_rsp;

    set_segment_bases((*sched).tasks[idx].fs_base, (*sched).tasks[idx].gs_base);

    let fpu = &raw mut (*sched).tasks[idx].fpu;
    FpuState::load(fpu);

    if smp::any_idle() && has_more_to_run() { smp::more_to_run(); }
    let (begun, container) = (cpu::cycles(), (*sched).tasks[proc].container);
    let exit_code = if first {
        (*sched).tasks[idx].first_run = false;
        crate::kernel::user_mode::launch_at(entry, initial_rsp, cr3)
    } else {
        let ctx_ptr = &raw const (*sched).tasks[idx].ctx;
        crate::kernel::user_mode::resume_user_context(&*ctx_ptr, cr3)
    };

    smp::end();
    let core = smp::this();
    let ran = crate::kernel::timer::nanos().saturating_sub(core.begun);
    core.ahead = if hurried { core.ahead + ran } else { core.ahead.saturating_sub(ran) };
    let had = cpu::cycles().saturating_sub(begun);
    smp::this().cycles += had;
    if exit_code == EXIT_EVICTED { return None; }
    super::container::ran(container, had);
    (*sched).tasks[proc].cycles += had;
    if idx != proc { (*sched).tasks[idx].cycles += had; }

    // A thread that exec'd has taken over the slot of the first one.
    let idx = current_task();
    // A task that exec'd starts over with the clean state exec gave it.
    if !(*sched).tasks[idx].first_run {
        FpuState::save(&raw mut (*sched).tasks[idx].fpu);
        (*sched).tasks[idx].fs_base = thread_base((*sched).tasks[idx].fs_base);
    }

    match exit_code {
        EXIT_PREEMPTED => {
            // Unless it was killed meanwhile.
            if (*sched).tasks[idx].state == TaskState::Running {
                (*sched).tasks[idx].state = ready();
            }
            None
        }
        EXIT_SLEEPING => None,
        code => {
            let (pid, _) = end_process(proc, code);
            unsafe {
                SERIAL_PORT.write_str("scheduler: pid=");
                SERIAL_PORT.write_decimal(pid as u32);
                SERIAL_PORT.write_str(" '");
                let nlen = (*sched).tasks[proc].name_len;
                let mut nb = [0u8; 16];
                let nsrc = core::ptr::addr_of!((*sched).tasks[proc].name) as *const u8;
                core::ptr::copy_nonoverlapping(nsrc, nb.as_mut_ptr(), nlen);
                if let Ok(s) = core::str::from_utf8(&nb[..nlen]) {
                    SERIAL_PORT.write_str(s);
                }
                SERIAL_PORT.write_str("' exited (code ");
                SERIAL_PORT.write_decimal(code as u32);
                SERIAL_PORT.write_str(")\n");
            }

            Some((pid, code))
        }
    }
}

/// After an interrupt: wake those whose time has come. Whether the program that was running
/// has to make room, for `preempt`.
pub unsafe fn interrupted(in_program: bool) -> bool {
    due::look(in_program);
    if !in_program || !smp::is_running() { return false; }
    let core = smp::this();
    // One of its own timers may have ended it.
    (*(&raw const SCHED)).tasks[core.task].state != TaskState::Running
        || crate::kernel::timer::nanos() >= core.slice || is_wanted()
        // A core that has nothing to do takes them otherwise.
        || HURRY && !smp::any_idle() && may_hurry() && slots().any(|i| (*(&raw const SCHED)).tasks[i].hurry && can_run(i))
}

/// Whether the running program's call is a new one, and nothing is to be done before or after.
pub fn is_plain_call() -> bool {
    let task = unsafe { &(*(&raw const SCHED)).tasks[current_task()] };
    task.resume.is_none() && !task.restarting && !is_wanted()
}

/// Whether no other task uses the memory of the running program. Then none will until it
/// makes one.
pub fn is_alone() -> bool {
    let (me, proc) = (current_task(), current_proc());
    !slots().any(|i| i != me && unsafe { &(*(&raw const SCHED)).tasks[i] }.leader == proc
        && unsafe { &(*(&raw const SCHED)).tasks[i] }.state != TaskState::Empty)
}

/// A signal came for the running program, from another core. It is told before it goes on.
pub fn is_wanted() -> bool {
    let task = unsafe { &(*(&raw const SCHED)).tasks[current_task()] };
    smp::is_running() && task.state == TaskState::Running && (task.pending_signals & !task.signal_mask != 0 || is_stopped(task.leader))
}

/// Let the next program run, after `interrupted`. The interrupt controller must
/// have been told that the interrupt is dealt with: this does not return.
pub unsafe fn preempt(ctx: TaskContext) -> ! {
    let sched = &raw mut SCHED;
    let cur   = current_task();
    if is_wanted() { go_on_soon(); }
    (*sched).tasks[cur].ctx = ctx;
    crate::kernel::user_mode::exit_to_kernel(EXIT_PREEMPTED)
}

/// At the start of a system call. A signal may have come from another core just before it:
/// the program is told first and makes the call again, which could wait for ever otherwise.
pub unsafe fn signals_first(mut ctx: TaskContext) {
    if !is_wanted() { return; }
    // Was it waiting already, and only woke up to look again?
    let task = &raw mut (*(&raw mut SCHED)).tasks[current_task()];
    (*task).restarting = (*task).resume.is_some_and(|r| (r.rip, r.rsp) == (ctx.pc(), ctx.stack()));
    ctx.repeat_call();
    preempt(ctx)
}

/// Called by the Sleep syscall.  Yields until the time `until`.
pub unsafe fn sleep_task(until: u64, mut ctx: TaskContext) -> ! {
    ctx.set_result(0);
    let sched = &raw mut SCHED;
    let cur   = current_task();
    (*sched).tasks[cur].ctx   = ctx;
    (*sched).tasks[cur].state = TaskState::Sleeping(until);
    due::at(until);
    crate::kernel::user_mode::exit_to_kernel(EXIT_SLEEPING)
}

/// Park the current task until the time `until`, then run the system call it is in
/// the middle of again. `ctx` is the state at syscall entry, just past the
/// instruction and with the call's number and arguments still in place. A signal wakes the task
/// early; whether the call restarts after a handler is up to SA_RESTART.
pub unsafe fn sleep_and_restart_syscall(until: u64, mut ctx: TaskContext) -> ! {
    ctx.repeat_call();
    let sched = &raw mut SCHED;
    let cur   = current_task();
    (*sched).tasks[cur].restarting = true;
    (*sched).tasks[cur].ctx   = ctx;
    (*sched).tasks[cur].state = TaskState::Sleeping(until);
    due::at(until);
    crate::kernel::user_mode::exit_to_kernel(EXIT_SLEEPING)
}

/// Send `signum` to the process with the given pid.
///
/// SIGKILL kills immediately; all other signals set a pending bit for delivery
/// before the next time the task runs.  Returns `false` if pid not found.
pub unsafe fn send_signal(pid: Pid, signum: u8) -> bool {
    if signum == 0 || signum as usize >= NSIG { return false; }
    let Some(i) = find_live(pid) else { return false };
    let sched = &raw mut SCHED;
    let proc  = (*sched).tasks[i].leader;

    if signum == SIGKILL {
        // SIGKILL cannot be caught or ignored — kill immediately. The memory
        // is still in use if the process did it to itself; `look_at` frees it.
        smp::evict(proc);
        (*sched).tasks[proc].state = TaskState::Dead(128 + signum as i64);
        LOOK_AT_ALL = true;
        (*sched).tasks[proc].killed_by = signum;
        (*sched).tasks[proc].stopped_by = 0;
        drop_threads(proc);
        close_files(proc);
        return true;
    }

    if signum == SIGCONT { go_on(proc); }
    // One that waits for just this, or else any that lets the signal through.
    let open = live_threads(proc).find(|&t| (*sched).tasks[t].awaits & bit(signum) != 0)
        .or_else(|| live_threads(proc).find(|&t| (*sched).tasks[t].signal_mask & bit(signum) == 0));
    if let Some(t) = open.or_else(|| live_threads(proc).next()) { queue_signal(t, signum); }
    true
}

// ── Stopping ────────────────────────────────────────────────────────────────
//
// The threads of a stopped process keep their state, also what they wait for; they only
// don't get their turn.

pub fn is_stopped(proc: usize) -> bool { unsafe { (*(&raw const SCHED)).tasks[proc].stopped_by != 0 } }

#[allow(dead_code)] // for the desktop's Terminal
pub fn is_stopped_pid(pid: Pid) -> bool { unsafe { find_live(pid) }.is_some_and(is_stopped) }

/// Is there somebody who could let it go on: a parent of the same session, but of another
/// group, as a shell is? What the console and the desktop start has no parent.
fn has_keeper(proc: usize) -> bool {
    let tasks = unsafe { &(*(&raw const SCHED)).tasks };
    let (group, session) = (tasks[proc].pgid, tasks[proc].sid);
    slots().filter(|&i| tasks[i].leader == i && tasks[i].pgid == group && tasks[i].sid == session).any(|i| {
        unsafe { find_live(tasks[i].parent_pid) }.is_some_and(|p| tasks[p].pgid != group && tasks[p].sid == session)
    })
}

/// Stop the process in slot `proc`. Only SIGSTOP does that if nobody could let it go on.
pub unsafe fn stop(proc: usize, signum: u8) {
    let task = &raw mut (*(&raw mut SCHED)).tasks[proc];
    let started_by_us = (*task).parent_pid == 0 && (*task).sid == 0;
    if (*task).stopped_by != 0 || signum != SIGSTOP && !started_by_us && !has_keeper(proc) { return; }
    (*task).stopped_by = signum;
    for t in live_threads(proc) { smp::nudge(t); }
    tell_parent(proc);
}

unsafe fn go_on(proc: usize) {
    let task = &raw mut (*(&raw mut SCHED)).tasks[proc];
    for t in live_threads(proc) { (*(&raw mut SCHED)).tasks[t].pending_signals &= !signals::STOPPING; }
    if (*task).stopped_by == 0 { return; }
    (*task).stopped_by = 0;
    wake_event_waiters(); // such as one that may read from its terminal now
    smp::more_to_run();
    tell_parent(proc);
}

unsafe fn tell_parent(proc: usize) {
    let task = &raw mut (*(&raw mut SCHED)).tasks[proc];
    (*task).stop_news = true;
    let Some(parent) = find_live((*task).parent_pid) else { return };
    if (*(&raw const SCHED)).tasks[parent].signal_actions[SIGCHLD as usize].flags & signals::SA_NOCLDSTOP == 0 {
        send_signal((*task).parent_pid, SIGCHLD);
    }
}

/// The running process reads from its terminal without being in front. `Some`: it may not
/// at all, as nobody could put it there; else it was stopped, or has a handler to run.
pub unsafe fn reads_from_behind() -> Option<i64> {
    let (proc, task) = (current_proc(), current_task());
    let tasks = &(*(&raw const SCHED)).tasks;
    if tasks[task].signal_mask & bit(SIGTTIN) != 0 || tasks[proc].signal_actions[SIGTTIN as usize].handler == signals::SIG_IGN
        || !has_keeper(proc) { return Some(-5); } // EIO
    signal_group(tasks[proc].pgid, SIGTTIN);
    None
}

/// End the process in slot `proc` the next time it is its turn, as the kernel may
/// be at work for it now.
pub unsafe fn end_soon(proc: usize) {
    (*(&raw mut SCHED)).tasks[proc].stopped_by = 0;
    if let Some(t) = live_threads(proc).next() {
        (*(&raw mut SCHED)).tasks[t].signal_mask &= !bit(SIGKILL);
        queue_signal(t, SIGKILL);
    }
}

/// Send `signum` to one thread. The default action still ends the whole process.
pub unsafe fn send_signal_to_thread(tid: Pid, signum: u8) -> bool {
    if signum == SIGKILL { return send_signal(tid, signum); }
    if signum == 0 || signum as usize >= NSIG { return false; }
    match find_live(tid) {
        Some(i) => { queue_signal(i, signum); true }
        None => false,
    }
}

/// Send `signum` to every process of a group. Returns whether there was one.
pub unsafe fn signal_group(group: Pid, signum: u8) -> bool {
    let sched = &raw const SCHED;
    let mut any = false;
    for i in slots() {
        let task = &raw const (*sched).tasks[i];
        if group == 0 || (*task).pgid != group || is_extra_thread(i) { continue; }
        any |= signum == 0 && find_live((*task).pid).is_some() || send_signal((*task).pid, signum);
    }
    any
}

/// The folder `old` is `new` now: programs that were in it still are.
pub fn folder_moved(old: &str, new: &str) {
    for task in unsafe { (*(&raw mut SCHED)).tasks.iter_mut() } {
        let Some(rest) = task.cwd[..task.cwd_len].strip_prefix(old.as_bytes()).filter(|r| r.is_empty() || r[0] == b'/') else { continue };
        let cwd = [new.as_bytes(), rest].concat();
        if cwd.len() > CWD_MAX { continue; }
        task.cwd[..cwd.len()].copy_from_slice(&cwd);
        task.cwd_len = cwd.len();
    }
}

pub fn is_thread_of(tid: Pid, process: Pid) -> bool {
    unsafe { find_live(tid).is_some_and(|i| (*(&raw const SCHED)).tasks[i].leader + 1 == process as usize) }
}

/// Whether the session has such a group; processes that nobody waited for count.
pub fn group_exists(group: Pid, session: Pid) -> bool {
    group != 0 && slots().any(|i| {
        let task = unsafe { &(*(&raw const SCHED)).tasks[i] };
        task.state != TaskState::Empty && task.pgid == group && task.sid == session
    })
}

/// Process id, group and session of the running process.
pub fn current_ids() -> (Pid, Pid, Pid) {
    let task = unsafe { &(*(&raw const SCHED)).tasks[current_proc()] };
    (task.pid, task.pgid, task.sid)
}

/// The session of a process; 0 is the running one.
pub fn session_of(pid: i32) -> Option<Pid> {
    if pid == 0 { return Some(current_ids().2); }
    let slot = unsafe { find_live(Pid::try_from(pid).ok()?)? };
    let tasks = unsafe { &(*(&raw const SCHED)).tasks };
    Some(tasks[tasks[slot].leader].sid)
}

/// `setsid`: the running process becomes the first of a new session, which has
/// no terminal yet. Not for one that leads a group already.
pub fn new_session() -> i64 {
    let task = unsafe { &mut (*(&raw mut SCHED)).tasks[current_proc()] };
    if group_exists_for(task.pid) { return -1; } // EPERM
    task.seat = false;
    task.sid  = task.pid;
    task.pgid = task.pid;
    task.pid as i64
}

/// Whether anybody is in the group that has the number of process `pid`.
fn group_exists_for(pid: Pid) -> bool {
    slots().any(|i| {
        let task = unsafe { &(*(&raw const SCHED)).tasks[i] };
        task.state != TaskState::Empty && task.pgid == pid
    })
}

/// The slot of the task with this pid or thread id, unless it has ended.
pub unsafe fn find_live(pid: Pid) -> Option<usize> {
    let sched = &raw const SCHED;
    slots().find(|&i| (*sched).tasks[i].pid == pid && pid != 0
        && !matches!((*sched).tasks[i].state, TaskState::Empty | TaskState::Dead(_)))
}

/// Signals that came while they were blocked, counted.
static mut BLOCKED_COUNT: u32 = 0;

/// The threads whose signals the running one can take: itself, and the first of its
/// process, which has those sent to the process when all threads block them.
fn own_signals() -> [usize; 2] { unsafe { [current_task(), current_proc()] } }

/// The blocked signals that wait for the running thread, and a number that changes when
/// there are new ones.
pub fn blocked_signals() -> (u64, u32) {
    let tasks = unsafe { &(*(&raw const SCHED)).tasks };
    (own_signals().iter().fold(0, |all, &i| all | tasks[i].pending_signals & tasks[i].signal_mask), unsafe { BLOCKED_COUNT })
}

/// Take one of the signals in `set`, so that it does nothing else.
pub fn take_blocked_signal(set: u64) -> Option<u8> {
    let tasks = unsafe { &mut (*(&raw mut SCHED)).tasks };
    own_signals().iter().find_map(|&i| {
        let found = tasks[i].pending_signals & tasks[i].signal_mask & set;
        if found == 0 { return None; }
        let signum = found.trailing_zeros() as u8 + 1;
        tasks[i].pending_signals &= !bit(signum);
        Some(signum)
    })
}

/// Mark `signum` pending for the task in slot `i` and end its sleep.
unsafe fn queue_signal(i: usize, signum: u8) {
    let sched = &raw mut SCHED;
    let task  = &raw mut (*sched).tasks[i];
    if (*task).signal_mask & bit(signum) != 0 {
        (*task).pending_signals |= bit(signum);
        BLOCKED_COUNT = BLOCKED_COUNT.wrapping_add(1);
        wake_event_waiters(); // one of them may read signals
        if (*task).awaits & bit(signum) != 0 && matches!((*task).state, TaskState::Event(_)) { hurry(i); }
        return;
    }
    let proc = (*task).leader;
    if bit(signum) & signals::STOPPING != 0 {
        (*task).pending_signals &= !bit(SIGCONT);
        if (*sched).tasks[proc].signal_actions[signum as usize].handler == signals::SIG_DFL { stop(proc, signum); return; }
    }
    // Only a signal that does something interrupts a wait.
    if (*sched).tasks[(*task).leader].signal_actions[signum as usize].ignores(signum) { return; }
    (*task).pending_signals |= bit(signum);
    match (*task).state {
        TaskState::Running => smp::nudge(i),
        TaskState::Sleeping(_) => {
            if !(*task).restarting { (*task).ctx.set_result(EINTR); }
            hurry(i);
        }
        TaskState::Futex(..) => { wake_futex_task(i, EINTR); hurry(i); }
        TaskState::Event(_) => {
            // Calls that wait for a set of descriptors end; reads and the like
            // are made again.
            if (*task).ctx.waits_for_many() {
                (*task).ctx.skip_call();
                (*task).ctx.set_result(EINTR);
                (*task).resume = None;
                (*task).restarting = false;
                (*task).awaits = 0;
            }
            hurry(i);
        }
        _ => {}
    }
}

/// Fix up every task's open files after RamFS removed inode `idx`, which had `data` in it.
pub fn on_ramfs_inode_removed(idx: usize, data: &[u8]) {
    let mut file = None;
    for task in unsafe { (*(&raw mut SCHED)).tasks.iter_mut() } {
        task.fd_table.on_inode_removed(idx, data, &mut file);
    }
    crate::kernel::kobj::on_inode_removed(idx, data, &mut file);
    crate::kernel::fs::locks::on_inode_removed(idx, file);
    if let Some(id) = file { crate::kernel::kobj::release(id); } // they have their own holds
}

/// Forcibly terminate the task with the given pid (sends SIGKILL).
/// Kept for backward compatibility; callers can also use `send_signal`.
pub unsafe fn kill(pid: Pid) -> bool {
    unsafe { send_signal(pid, SIGKILL) }
}

/// End a process and all that it started, as far as that still has its parent.
/// Programs with a session of their own stay, as in `interrupt_foreground`.
#[allow(dead_code)] // for the desktop's Terminal
pub fn kill_tree(pid: Pid) {
    let mut doomed = alloc::vec![pid];
    let mut at = 0;
    while let Some(&parent) = doomed.get(at) {
        for i in slots() {
            let t = unsafe { &(*(&raw const SCHED)).tasks[i] };
            if t.leader == i && t.parent_pid == parent && t.sid == session(pid) && !doomed.contains(&t.pid)
                && !matches!(t.state, TaskState::Empty | TaskState::Dead(_)) { doomed.push(t.pid); }
        }
        at += 1;
    }
    for pid in doomed { unsafe { kill(pid); } }
}

/// The call a task was making when it began to wait, by where it returns to and
/// the stack pointer, the time at which the call gives up, and how many bytes
/// it has sent already.
#[derive(Clone, Copy)]
pub struct Resume { pub rip: u64, pub rsp: u64, pub deadline: u64, pub done: usize }

/// Let the running task wait until something happens to a pipe or a kernel
/// object, or until the time `until`; then it makes its system call again.
/// `deadline` is when the whole call gives up, and `done` what it has sent, for
/// the next attempt to know.
pub unsafe fn wait_for_event(until: u64, deadline: u64, done: usize, mut ctx: TaskContext) -> ! {
    let task = &raw mut (*(&raw mut SCHED)).tasks[current_task()];
    (*task).resume = Some(Resume { rip: ctx.pc(), rsp: ctx.stack(), deadline, done });
    ctx.repeat_call();
    (*task).restarting = true;
    (*task).ctx    = ctx;
    (*task).interest = core::mem::replace(&mut *(&raw mut INTEREST), Interest::ALL);
    (*task).state  = TaskState::Event(until);
    due::at(until);
    for (a, b) in WAITED_FOR.iter().zip((*task).interest.0) { a.fetch_or(b, Relaxed); }
    crate::kernel::user_mode::exit_to_kernel(EXIT_SLEEPING)
}

/// The session of a process; 0 is that of the console.
#[allow(dead_code)] // the desktop has no console
pub fn session(pid: Pid) -> Pid { slots().map(|i| unsafe { &(*(&raw const SCHED)).tasks[i] }).find(|t| t.pid == pid).map_or(0, |t| t.sid) }

/// Ask every process outside of containers to end, as if its terminal were gone:
/// shells don't heed SIGTERM. Returns whether there was one.
pub fn ask_all_to_end() -> bool {
    let mut any = false;
    for i in slots() {
        let t = unsafe { &(*(&raw const SCHED)).tasks[i] };
        if t.leader != i || t.container != 0 || matches!(t.state, TaskState::Empty | TaskState::Dead(_)) { continue; }
        any = true;
        for signum in [SIGTERM, SIGHUP, SIGCONT] { unsafe { send_signal(t.pid, signum); } }
    }
    any
}

fn each_process(which: impl Fn(&Task) -> bool, signum: u8) -> bool {
    let mut any = false;
    for i in slots() {
        let t = unsafe { &(*(&raw const SCHED)).tasks[i] };
        if t.leader != i || matches!(t.state, TaskState::Empty | TaskState::Dead(_)) || !which(t) { continue; }
        any = true;
        if signum != 0 { unsafe { send_signal(t.pid, signum); } }
    }
    any
}

/// Send a signal to what was started at the console or desktop; 0 only asks whether
/// there is something.
pub fn signal_seat(signum: u8) -> bool { each_process(|t| t.seat, signum) }

/// End everything that a user runs, but not containers.
pub fn end_user(user: u32) { each_process(|t| t.container == 0 && t.ids.user.contains(&user), SIGKILL); }

/// May the running process send signals to the one in this slot? Only to those of the
/// same user, unless it may do everything.
pub fn may_signal(slot: usize) -> bool {
    let (me, them) = (super::ids::current().user, unsafe { (*(&raw const SCHED)).tasks[(*(&raw const SCHED)).tasks[slot].leader].ids.user });
    super::ids::is_owner() || [them[0], them[2]].iter().any(|u| me[..2].contains(u))
}

pub fn may_signal_pid(pid: Pid) -> bool { unsafe { find_live(pid) }.is_none_or(may_signal) }

/// Send a signal to those of a group that the running process may send one to.
pub unsafe fn signal_group_if_allowed(group: Pid, signum: u8) -> i64 {
    let (mut sent, mut refused) = (false, false);
    for i in slots() {
        let t = &(*(&raw const SCHED)).tasks[i];
        if group == 0 || t.pgid != group || is_extra_thread(i) || find_live(t.pid).is_none() { continue; }
        if !may_signal(i) { refused = true; continue; }
        sent |= signum == 0 || send_signal(t.pid, signum);
    }
    if sent { 0 } else if refused { -1 } else { -3 } // EPERM, ESRCH
}

pub fn is_alive(pid: Pid) -> bool { unsafe { find_live(pid) }.is_some() }

/// Whether any process is left.
pub fn any_left() -> bool {
    slots().any(|i| !matches!(unsafe { &(*(&raw const SCHED)).tasks[i] }.state, TaskState::Empty | TaskState::Dead(_)))
}

/// What a task waits for, or what has changed: a bit for each thing. Several things share
/// one, so a task may be woken for nothing, but never forgotten.
#[derive(Clone, Copy)]
pub struct Interest([u64; 4]);

impl Interest {
    pub const NONE: Self = Self([0; 4]);
    pub const ALL: Self = Self([!0; 4]);
    /// Any internet connection: what arrived is known only for all of them together.
    pub const INTERNET: Self = Self([1, 0, 0, 0]);

    fn bit(n: u32) -> Self { let mut all = [0; 4]; all[n as usize / 64] = 1 << (n % 64); Self(all) }
    pub fn object(id: i32) -> Self { Self::bit(1 + id as u32 % 191) }
    pub fn pipe(index: usize) -> Self { Self::bit(192 + index as u32 % 64) }
    pub fn is_none(&self) -> bool { self.0 == [0; 4] }
    pub fn add(&mut self, other: Self) { for (a, b) in self.0.iter_mut().zip(other.0) { *a |= b; } }
    fn meets(&self, other: Self) -> bool { self.0.iter().zip(other.0).any(|(a, b)| a & b != 0) }
}

/// What the running call waits for, if it goes to sleep in `wait_for_event`.
static mut INTEREST: Interest = Interest::ALL;
pub fn waits_only_for(what: Interest) { unsafe { INTEREST = what; } }

/// Something that a task may be waiting for has happened. They all look again.
pub fn wake_event_waiters() { wake_waiting_for(Interest::ALL); }

/// The same for those that wait for one of these things. A program like a browser has
/// hundreds of threads that wait, and something changes many thousand times a second.
pub fn wake_waiting_for(what: Interest) {
    if !smp::held() {
        // Whoever waits for something of a part looked at it with its lock, and so is here.
        if WAITED_FOR.iter().zip(what.0).any(|(a, b)| a.load(Relaxed) & b != 0) { smp::wake_later(what); }
        return;
    }
    let mut left = Interest::NONE;
    for i in slots() {
        let task = unsafe { &mut (*(&raw mut SCHED)).tasks[i] };
        if !matches!(task.state, TaskState::Event(_)) { continue; }
        if task.interest.meets(what) { task.state = ready(); } else { left.add(task.interest); }
    }
    for (a, b) in WAITED_FOR.iter().zip(left.0) { a.store(b, Relaxed); }
}

/// All that tasks wait for, and maybe some that they did.
static WAITED_FOR: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Create a child process that is a full copy of the process of the task at
/// `parent_idx`. Of its threads only that one exists in the child.
///
/// `child_ctx` is the register snapshot to use for the child (caller sets
/// `rax = 0` so the child returns 0 from `fork`).  Returns the child's PID
/// on success.
pub unsafe fn fork_task(
    parent_idx: usize,
    child_ctx:  crate::kernel::user_mode::TaskContext,
) -> Result<Pid, &'static str> {
    let sched = &raw mut SCHED;

    let child_slot    = free_slot().ok_or("max tasks reached")?;
    let parent_fsbase = thread_base((*sched).tasks[parent_idx].fs_base);
    let (mask, alt_stack) = ((*sched).tasks[parent_idx].signal_mask, (*sched).tasks[parent_idx].alt_stack);
    let parent_idx    = (*sched).tasks[parent_idx].leader; // the rest is shared

    let parent_cr3 = (*sched).tasks[parent_idx].cr3;

    // Build the child's page table with copy-on-write sharing.
    let child_cr3 = unsafe {
        paging_allocator::cow_fork_user_page_table(parent_cr3)
    }.ok_or("OOM: fork page table")?;

    let child_pid  = (child_slot + 1) as Pid;
    let parent_pid = (*sched).tasks[parent_idx].pid;

    // Copy all task fields from parent; override the child-specific ones.
    let parent_fd       = FdTable::clone(&(*sched).tasks[parent_idx].fd_table);
    let parent_heap     = (*sched).tasks[parent_idx].heap_end;
    let parent_mmap     = (*sched).tasks[parent_idx].mmap.duplicate();
    let parent_entry   = (*sched).tasks[parent_idx].entry;
    let parent_name    = (*sched).tasks[parent_idx].name;
    let parent_nlen    = (*sched).tasks[parent_idx].name_len;
    let parent_cwd     = (*sched).tasks[parent_idx].cwd;
    let parent_cwdl    = (*sched).tasks[parent_idx].cwd_len;
    let parent_actions = (*sched).tasks[parent_idx].signal_actions;

    let child = &raw mut (*sched).tasks[child_slot];
    (*child).state      = ready();
    (*child).ctx        = child_ctx;
    (*child).first_run  = false;   // resume via context restore
    (*child).entry      = parent_entry;
    (*child).cr3        = child_cr3;
    (*child).pid        = child_pid;
    (*child).leader     = child_slot;
    (*child).killed_by  = 0;
    (*child).clear_tid  = 0;
    (*child).resume     = None;
    (*child).parent_pid = parent_pid;
    (*child).pgid       = (*sched).tasks[parent_idx].pgid;
    (*child).sid        = (*sched).tasks[parent_idx].sid;
    (*child).heap_end   = parent_heap;
    *(*child).mmap      = parent_mmap;
    (*child).fs_base    = parent_fsbase; // same TLS block, at the same address
    (*child).gs_base    = (*sched).tasks[parent_idx].gs_base;
    // The parent is the running task, so its registers are still in the CPU.
    FpuState::save(&raw mut (*child).fpu);
    *(*child).fd_table  = parent_fd;
    (*child).cwd             = parent_cwd;
    (*child).cwd_len         = parent_cwdl;
    (*child).umask           = (*sched).tasks[parent_idx].umask;
    (*child).container       = (*sched).tasks[parent_idx].container;
    (*child).out_of_memory   = false;
    (*child).guest           = (*sched).tasks[parent_idx].guest;
    (*child).ids             = (*sched).tasks[parent_idx].ids;
    (*child).exe             = (*sched).tasks[parent_idx].exe;
    (*child).exe_len         = (*sched).tasks[parent_idx].exe_len;
    (*child).args            = (&(*sched).tasks[parent_idx].args).clone();
    (*child).env             = (&(*sched).tasks[parent_idx].env).clone();
    (*child).seat            = (*sched).tasks[parent_idx].seat;
    (*child).cycles          = 0;
    (*child).children_cycles = 0;
    ((*child).stopped_by, (*child).stop_news) = (0, false);
    (*child).began           = crate::kernel::timer::get_ticks();
    // Children inherit handlers and blocked signals, but not pending ones, alarm and shm.
    (*child).pending_signals   = 0;
    (*child).signal_mask       = mask;
    (*child).saved_signal_mask = 0;
    (*child).awaits            = 0;
    (*child).in_sigsuspend     = false;
    (*child).alarm_deadline    = 0;
    (*child).alarm_interval    = 0;
    super::timers::forget((*child).pid);
    (*child).signal_actions    = parent_actions;
    (*child).alt_stack         = alt_stack;
    (*child).fault             = None;
    (*child).restarting        = false;
    (*child).shm_attaches    = [const { crate::kernel::shm::ShmAttach::empty() }; crate::kernel::shm::MAX_ATTACH];
    // The child holds every file and pipe end it inherited.
    for e in (&(*child).fd_table).entries.iter().flatten() { e.addref(); }
    (*child).name       = parent_name;
    (*child).name_len   = parent_nlen;

    unsafe {
        SERIAL_PORT.write_str("scheduler: fork parent=");
        SERIAL_PORT.write_decimal(parent_pid as u32);
        SERIAL_PORT.write_str(" child=");
        SERIAL_PORT.write_decimal(child_pid as u32);
        SERIAL_PORT.write_str(" slot=");
        SERIAL_PORT.write_decimal(child_slot as u32);
        SERIAL_PORT.write_str("\n");
    }

    Ok(child_pid)
}

/// Start a thread in the process of the running task. `ctx` is the state it
/// starts in, `fs_base` its TLS pointer. Returns the thread id.
pub unsafe fn spawn_thread(ctx: TaskContext, fs_base: u64, clear_tid: u64) -> Option<Pid> {
    let sched  = &raw mut SCHED;
    let slot   = free_slot()?;
    let maker  = &raw const (*sched).tasks[current_task()];
    let thread = &raw mut (*sched).tasks[slot];
    (*thread).state             = ready();
    (*thread).ctx               = ctx;
    (*thread).first_run         = false; // resume via context restore
    (*thread).cr3               = 0;     // the leader's is used
    (*thread).pid               = (slot + 1) as Pid;
    (*thread).leader            = current_proc();
    (*thread).killed_by         = 0;
    (*thread).clear_tid         = clear_tid;
    (*thread).container         = 0; // the leader's counts
    (*thread).parent_pid        = 0;
    (*thread).cycles            = 0;
    (*thread).children_cycles   = 0;
    ((*thread).stopped_by, (*thread).stop_news) = (0, false);
    (*thread).began             = crate::kernel::timer::get_ticks();
    (*thread).pgid              = 0; // the leader's count
    (*thread).sid               = 0;
    (*thread).fs_base           = fs_base;
    (*thread).gs_base           = (*maker).gs_base;
    (*thread).pending_signals   = 0;
    (*thread).signal_mask       = (*maker).signal_mask;
    (*thread).saved_signal_mask = 0;
    (*thread).awaits            = 0;
    (*thread).in_sigsuspend     = false;
    (*thread).alarm_deadline    = 0;
    (*thread).alarm_interval    = 0;
    (*thread).alt_stack         = AltStack::NONE;
    (*thread).fault             = None;
    (*thread).restarting        = false;
    (*thread).name              = (*maker).name;
    (*thread).name_len          = (*maker).name_len;
    // Rounding mode and the like carry over; they are still in the CPU.
    FpuState::save(&raw mut (*thread).fpu);
    Some((*thread).pid)
}

/// End the running thread. The last one takes the process with it.
pub unsafe fn exit_thread(code: i64) -> ! {
    use crate::kernel::user_mode::exit_to_kernel;
    let sched = &raw mut SCHED;
    let idx   = current_task();
    let proc  = current_proc();
    let task  = &raw mut (*sched).tasks[idx];

    if live_threads(proc).all(|t| t == idx) {
        // The first thread's code is the one that counts.
        let first = (*sched).tasks[proc].state;
        exit_to_kernel(if let TaskState::ThreadDone(c) = first { c } else { code });
    }

    // This is what pthread_join waits for.
    let addr = (*task).clear_tid;
    if addr != 0 && paging_allocator::put_user_u32(addr, 0) {
        futex_wake(futex_key(addr), 1, !0);
    }
    if idx == proc {
        (*task).state = TaskState::ThreadDone(code);
    } else {
        (*task).state = TaskState::Empty;
        (*task).pid   = 0;
    }
    exit_to_kernel(EXIT_SLEEPING)
}

/// exec: the running thread becomes the only one of its process, and moves to
/// the first thread's slot so that the process keeps its id.
pub unsafe fn become_only_thread() {
    let sched = &raw mut SCHED;
    let idx   = current_task();
    let proc  = current_proc();
    let first = &raw mut (*sched).tasks[proc];
    smp::evict(proc);
    if idx != proc {
        (*first).state           = TaskState::Running;
        (*first).signal_mask     = (*sched).tasks[idx].signal_mask;
        (*first).pending_signals |= (*sched).tasks[idx].pending_signals;
        smp::this().task = proc;
    }
    (*first).clear_tid = 0;
    drop_threads(proc);
}

impl Task {
    /// What lists of programs call it: at most 15 bytes, as on Linux.
    pub fn set_name(&mut self, name: &[u8]) {
        let name = &name[..name.len().min(15)];
        self.name = [0; 16];
        self.name[..name.len()].copy_from_slice(name);
        self.name_len = name.len();
    }

    /// Remember which program this is. A bare name is one in /bin.
    pub fn set_exe(&mut self, path: &[u8]) {
        let dir: &[u8] = if path.starts_with(b"/") { b"" } else { b"/bin/" };
        self.exe_len = 0;
        for (slot, &b) in self.exe.iter_mut().zip(dir.iter().chain(path)) {
            *slot = b;
            self.exe_len += 1;
        }
    }

    pub fn exe(&self) -> &[u8] { &self.exe[..self.exe_len] }
}

/// True while the process of the running task has not been killed.
pub unsafe fn current_process_alive() -> bool {
    !matches!((*(&raw const SCHED)).tasks[current_proc()].state,
        TaskState::Empty | TaskState::Dead(_))
}

/// Let the other tasks run first. Returns at once when there are none.
pub unsafe fn yield_now(mut ctx: TaskContext) {
    if !has_more_to_run() { return; }
    ctx.set_result(0);
    let sched = &raw mut SCHED;
    let cur   = current_task();
    (*sched).tasks[cur].ctx   = ctx;
    (*sched).tasks[cur].state = ready();
    crate::kernel::user_mode::exit_to_kernel(EXIT_SLEEPING)
}

// ── Futexes ────────────────────────────────────────────────────────────────

// What the wait returns (Linux error numbers).
const EINTR:     i64 = -4;
const ECHILD:    i64 = -10;
const ETIMEDOUT: i64 = -110;

/// What the futex at `addr` in the running process is waited for by.
pub unsafe fn futex_key(addr: u64) -> FutexKey {
    for a in &(*(&raw const SCHED)).tasks[current_proc()].shm_attaches {
        if !a.active || addr < a.vaddr { continue; }
        let len = (crate::kernel::shm::segment_pages(a.shmid) * PAGE_SIZE) as u64;
        if addr - a.vaddr < len { return FutexKey::Shared(a.shmid as u32, addr - a.vaddr); }
    }
    match paging_allocator::shared_frame_at(addr) {
        Some(frame) => FutexKey::Physical(frame + addr % PAGE_SIZE as u64),
        None => FutexKey::Private(current_proc(), addr),
    }
}

/// Block the running task until it is woken with one of `bits`, or until the
/// time `until`. The caller has compared the futex's value.
pub unsafe fn futex_wait(key: FutexKey, bits: u32, until: u64, mut ctx: TaskContext) -> ! {
    static mut ARRIVALS: u64 = 0;
    ARRIVALS += 1;
    ctx.set_result(0);
    let task = &raw mut (*(&raw mut SCHED)).tasks[current_task()];
    (*task).ctx        = ctx;
    (*task).futex_seq  = ARRIVALS;
    (*task).futex_bits = bits;
    (*task).state      = TaskState::Futex(key, until);
    due::at(until);
    crate::kernel::user_mode::exit_to_kernel(EXIT_SLEEPING)
}

unsafe fn wake_futex_task(i: usize, result: i64) {
    let task = &raw mut (*(&raw mut SCHED)).tasks[i];
    (*task).ctx.set_result(result);
    (*task).state   = ready();
}

/// The task that has waited longest on `key` for one of `bits`.
unsafe fn first_waiter(key: FutexKey, bits: u32) -> Option<usize> {
    let sched = &raw const SCHED;
    (slots())
        .filter(|&i| matches!((*sched).tasks[i].state, TaskState::Futex(k, _) if k == key)
            && (*sched).tasks[i].futex_bits & bits != 0)
        .min_by_key(|&i| (*sched).tasks[i].futex_seq)
}

/// Wake up to `max` waiters, longest-waiting first. Returns how many.
pub unsafe fn futex_wake(key: FutexKey, max: u32, bits: u32) -> i64 {
    let mut n = 0;
    while n < max {
        let Some(i) = first_waiter(key, bits) else { break };
        wake_futex_task(i, 0);
        n += 1;
    }
    n as i64
}

/// In the value of a lock with an owner (`FUTEX_LOCK_PI`): the owner's thread id, and
/// that others wait for it.
pub const FUTEX_TID:     u32 = 0x3FFF_FFFF;
pub const FUTEX_WAITERS: u32 = 0x8000_0000;

/// The value of such a lock once the longest-waiting task has it. 0: none waits.
pub unsafe fn futex_next_owner(key: FutexKey) -> u32 {
    let sched = &raw const SCHED;
    let Some(next) = first_waiter(key, !0) else { return 0 };
    let more = (slots()).any(|i| i != next && matches!((*sched).tasks[i].state, TaskState::Futex(k, _) if k == key));
    (*sched).tasks[next].pid as u32 | if more { FUTEX_WAITERS } else { 0 }
}

/// Make up to `max` waiters of `from` wait on `to` instead.
pub unsafe fn futex_requeue(from: FutexKey, to: FutexKey, max: u32) -> i64 {
    if from == to { return 0; }
    let sched = &raw mut SCHED;
    let mut n = 0;
    while n < max {
        let Some(i) = first_waiter(from, !0) else { break };
        if let TaskState::Futex(_, until) = (*sched).tasks[i].state {
            (*sched).tasks[i].state = TaskState::Futex(to, until);
        }
        n += 1;
    }
    n as i64
}

/// Block the task at `parent_idx` until the child with `child_pid` dies.
///
/// Sets the parent's state to `Waiting(child_pid)`, saves its context, then
/// jumps back to the scheduler via `exit_to_kernel(EXIT_SLEEPING)`.
pub unsafe fn wait_for_pid(
    parent_idx: usize,
    child_pid:  Pid,
    mut ctx:    crate::kernel::user_mode::TaskContext,
) -> ! {
    ctx.set_result(0); // will be overwritten with the exit code on wakeup
    let sched = &raw mut SCHED;
    (*sched).tasks[parent_idx].ctx   = ctx;
    (*sched).tasks[parent_idx].state = TaskState::Waiting(child_pid);
    unsafe { crate::kernel::user_mode::exit_to_kernel(EXIT_SLEEPING) }
}

/// Block the current task until a message arrives on `queue_id`.
///
/// On wakeup, `tick()` will have already written the message to `msg_ptr`
/// and set `rax = 0`.  If the queue already has a message the task is placed
/// in WaitingForMsg and will be woken on the very next tick.
pub unsafe fn wait_for_msg(
    queue_id: u32,
    msg_ptr:  u64,
    mut ctx:  crate::kernel::user_mode::TaskContext,
) -> ! {
    ctx.set_result(0);
    let sched = &raw mut SCHED;
    let cur   = current_task();
    (*sched).tasks[cur].ctx   = ctx;
    (*sched).tasks[cur].state = TaskState::WaitingForMsg(queue_id, msg_ptr);
    unsafe { crate::kernel::user_mode::exit_to_kernel(EXIT_SLEEPING) }
}

/// Returns `true` when at least one non-finished task exists.
pub fn has_task() -> bool {
    unsafe {
        let sched = &raw const SCHED;
        slots().any(|i| !matches!((*sched).tasks[i].state,
            TaskState::Empty | TaskState::Dead(_)))
    }
}

/// Count of tasks currently Ready, Running, Sleeping, or Waiting.
pub fn task_count() -> usize {
    unsafe {
        let sched = &raw const SCHED;
        slots().filter(|&i| matches!((*sched).tasks[i].state,
            TaskState::Ready | TaskState::Running
            | TaskState::Sleeping(_) | TaskState::Waiting(_)
            | TaskState::WaitingForMsg(_, _) | TaskState::Futex(..) | TaskState::Event(_)
            | TaskState::ThreadDone(_)) && !is_extra_thread(i)).count()
    }
}
