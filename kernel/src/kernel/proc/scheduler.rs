//! Multi-process preemptive round-robin scheduler for OxideOS.
//!
//! Supports up to `MAX_TASKS` concurrent user-mode tasks, each with its own
//! CR3 (per-process page table), captured stdout buffer, and saved register
//! context.  The timer ISR preempts the running task; `tick()` selects the
//! next ready task in round-robin order.
//!
//! # Address layout (per task)
//! Code: `0x0040_0000`  Stack top: `0x0080_0000`
//! All tasks share the same virtual addresses — per-process CR3 maps them to
//! different physical frames.
//!
//! # Threads
//! Every thread is a task of its own: registers, TLS pointer, signal mask,
//! pending signals. What the threads of a process share (memory, open files,
//! working directory, signal handlers, terminal output) lives in the slot of
//! the process's first thread, which `Task::leader` names; for that one it is
//! its own slot. The slot is kept until the last thread is gone. A thread id
//! is the task's `pid`, and the process id is the `pid` of the leader.

use crate::kernel::paging_allocator;
use crate::kernel::serial::SERIAL_PORT;
use crate::kernel::user_mode::TaskContext;
use crate::kernel::fs::ramfs::FdTable;
use super::fpu::FpuState;
use super::mmap::MmapTable;

pub const MAX_TASKS:       usize = 64;
const  PAGE_SIZE:          usize = 4096;
const  USER_CODE_ADDR:     u64   = 0x0040_0000;
const  USER_STACK_TOP:     u64   = 0x0080_0000;
const  USER_STACK_PAGES:   usize = 64; // 256 KB — Rust programs need deep stacks
const  TASK_OUTPUT_CAP:    usize = 2048;

/// Timer ticks a task runs before being preempted (100 Hz → 20 ms).
pub const TICKS_PER_SLICE: u64 = 2;

/// Sentinel: timer ISR preempted the task.
pub const EXIT_PREEMPTED: i64 = i64::MIN;
/// Sentinel: task called the Sleep syscall.
pub const EXIT_SLEEPING:  i64 = i64::MIN + 1;

// ── Task state ─────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum TaskState {
    Empty,
    Ready,
    Running,
    Sleeping(u64),           // wake at this tick
    Waiting(u8),             // waiting for child with this PID to die
    WaitingForMsg(u32, u64), // blocking msgrcv: (queue_id, user msg_out ptr)
    /// Blocked in FUTEX_WAIT on this key, until this tick.
    Futex(FutexKey, u64),
    /// The first thread of a process ended, with this code; others still run.
    ThreadDone(i64),
    Dead(i64),               // exit code (pages already freed)
}

/// What a futex address stands for: a process (its slot) and an address in it,
/// or a shared memory segment and an offset, equal in every process.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum FutexKey { Private(usize, u64), Shared(u32, u64) }

impl TaskState {
    pub fn exit_code(self) -> Option<i64> {
        if let TaskState::Dead(code) = self { Some(code) } else { None }
    }
}

pub const CWD_MAX: usize = 128;

/// Number of signal slots (POSIX requires at least 32).
pub const NSIG: usize = 32;

/// SIG_DFL — use the default action for this signal (0).
pub const SIG_DFL: u64 = 0;
/// SIG_IGN — ignore this signal (1).
pub const SIG_IGN: u64 = 1;

// Common signal numbers (POSIX).
pub const SIGHUP:  u8 = 1;
pub const SIGINT:  u8 = 2;
pub const SIGQUIT: u8 = 3;
pub const SIGALRM: u8 = 14;
pub const SIGKILL: u8 = 9;
pub const SIGTERM: u8 = 15;
pub const SIGCHLD: u8 = 17;
pub const SIGCONT: u8 = 18;
pub const SIGSTOP: u8 = 19;
pub const SIGTSTP: u8 = 20;

// sigprocmask "how" values (Linux ABI)
pub const SIG_BLOCK:   u32 = 0;
pub const SIG_UNBLOCK: u32 = 1;
pub const SIG_SETMASK: u32 = 2;

/// Virtual address of the signal-return trampoline page mapped into every process.
/// Sits between the stack (tops at 0x0080_0000) and the heap base (0x0100_0000).
pub const USER_SIGTRAMP: u64 = 0x0090_0000;

/// Trampoline machine code: `mov rax, 95; int 0x80; ud2`
/// When a signal handler returns, it `ret`s here, which calls SIGRETURN.
pub const SIGTRAMP_BYTES: &[u8] = &[
    0x48, 0xc7, 0xc0, 95, 0, 0, 0,  // mov rax, 95
    0xcd, 0x80,                       // int 0x80
    0x0f, 0x0b,                       // ud2 (should not reach here)
];

/// Signal frame saved on the user stack during signal delivery.
/// The kernel pushes this before jumping to the handler; SIGRETURN pops it.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SignalFrame {
    pub rip:    u64,
    pub rax:    u64,
    pub rbx:    u64,
    pub rcx:    u64,
    pub rdx:    u64,
    pub rsi:    u64,
    pub rdi:    u64,
    pub r8:     u64,
    pub r9:     u64,
    pub r10:    u64,
    pub r11:    u64,
    pub r12:    u64,
    pub r13:    u64,
    pub r14:    u64,
    pub r15:    u64,
    pub rbp:    u64,
    pub rflags: u64,
}

pub struct Task {
    pub state:      TaskState,
    pub ctx:        TaskContext,
    pub name:       [u8; 16],
    pub name_len:   usize,
    pub first_run:  bool,
    pub entry:      u64,
    pub cr3:        u64,
    pub pid:        u8,
    /// Slot of the first thread of this task's process; its own if it is that.
    pub leader:     usize,
    /// Where to store 0 and wake a waiter when the thread ends; 0 = nowhere.
    pub clear_tid:  u64,
    /// For a task in `TaskState::Futex`: when it came, and its wake-up bits.
    futex_seq:      u64,
    futex_bits:     u32,
    /// PID of the parent that fork'd this task; 0 = no parent.
    pub parent_pid: u8,
    /// Process group ID. 0 means "same as pid" (set on first use).
    pub pgid:       u8,
    /// IA32_FS_BASE MSR value for this task's TLS pointer (set via arch_prctl).
    pub fs_base:    u64,
    /// Current userspace heap break (virtual address).  0 = unset (use USER_HEAP_BASE).
    pub heap_end:   u64,
    pub output:     [u8; TASK_OUTPUT_CAP],
    pub output_len: usize,
    /// Per-process open file-descriptor table.
    /// FDs 0/1/2 (stdin/stdout/stderr) are reserved; real files start at FD 3.
    pub fd_table:   FdTable,
    /// Current working directory (null-terminated UTF-8 path).
    pub cwd:        [u8; CWD_MAX],
    pub cwd_len:    usize,
    /// Bitmask of pending signals (bit N = signal N+1 is pending).
    pub pending_signals: u32,
    /// Bitmask of blocked signals (sigprocmask). SIGKILL/SIGSTOP can't be blocked.
    pub signal_mask: u32,
    /// Saved mask to restore after sigsuspend's signal handler returns.
    pub saved_signal_mask: u32,
    /// Set while a sigsuspend is in progress; cleared by sigreturn.
    pub in_sigsuspend: bool,
    /// Tick at which SIGALRM fires; 0 = no alarm armed.
    pub alarm_deadline: u64,
    /// Per-signal handler addresses (index = signal number).
    /// 0 (SIG_DFL) = default action; 1 (SIG_IGN) = ignore.
    pub signal_handlers: [u64; NSIG],
    /// Shared memory attachments for this process.
    pub shm_attaches: [crate::kernel::shm::ShmAttach; crate::kernel::shm::MAX_ATTACH],
    /// Initial RSP for the first-run launch — points to the argc value on the
    /// user stack (System V AMD64 ABI). Set by spawn() / exec_binary().
    pub initial_rsp: u64,
    /// Address space handed out by anonymous mmap.
    pub mmap:       MmapTable,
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
            clear_tid:  0,
            futex_seq:  0,
            futex_bits: 0,
            parent_pid: 0,
            pgid:       0,
            fs_base:    0,
            heap_end:   0,
            output:     [0u8; TASK_OUTPUT_CAP],
            output_len: 0,
            fd_table:   FdTable::new(),
            cwd,
            cwd_len:    1, // "/"
            pending_signals: 0,
            signal_mask: 0,
            saved_signal_mask: 0,
            in_sigsuspend: false,
            alarm_deadline: 0,
            signal_handlers: [0u64; NSIG],
            shm_attaches: [const { crate::kernel::shm::ShmAttach::empty() }; crate::kernel::shm::MAX_ATTACH],
            initial_rsp: USER_STACK_TOP - 16,
            mmap:       MmapTable::new(),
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
    pub current:         usize,
    pub slice_remaining: u64,
}

impl Scheduler {
    const fn new() -> Self {
        Self {
            tasks:           [const { Task::empty() }; MAX_TASKS],
            current:         0,
            slice_remaining: 0,
        }
    }
}

pub static mut SCHED: Scheduler = Scheduler::new();

/// Index of the task currently executing (set before every launch/resume).
/// Read by the timer ISR and by `output_write_for_task`.
pub static mut CURRENT_TASK_IDX: usize = 0;

/// Slot holding what the threads of the current task's process share.
pub static mut CURRENT_PROC_IDX: usize = 0;

// ── Per-task output capture ────────────────────────────────────────────────

/// Append bytes to the running task's output buffer.
/// Called from `user_mode::output_write` on every Write(fd=1) syscall.
pub fn output_write_for_task(idx: usize, bytes: &[u8]) {
    if idx >= MAX_TASKS { return; }
    unsafe {
        let used  = SCHED.tasks[idx].output_len;
        let space = TASK_OUTPUT_CAP - used;
        let n     = bytes.len().min(space);
        SCHED.tasks[idx].output[used..used + n].copy_from_slice(&bytes[..n]);
        SCHED.tasks[idx].output_len = used + n;
    }
}

/// Drain task `idx`'s output buffer, calling `f` for each `\n`-terminated
/// line.  Clears the buffer afterwards.
pub fn output_drain_task(idx: usize, mut f: impl FnMut(&str)) {
    if idx >= MAX_TASKS { return; }
    unsafe {
        let len = SCHED.tasks[idx].output_len;
        if len == 0 { return; }
        // Copy to stack buffer to avoid holding a reference into the static.
        let mut tmp = [0u8; TASK_OUTPUT_CAP];
        tmp[..len].copy_from_slice(&SCHED.tasks[idx].output[..len]);
        SCHED.tasks[idx].output_len = 0;
        let data = core::str::from_utf8(&tmp[..len]).unwrap_or("");
        for line in data.split('\n') {
            if !line.is_empty() { f(line); }
        }
    }
}

// ── argv/argc helpers ──────────────────────────────────────────────────────

/// Build a System V AMD64 ABI argv+envp block at the top of the user stack
/// and copy it into the page table at `cr3`.
///
/// Stack layout (little-endian u64 values):
///   [rsp +  0]                        = argc
///   [rsp +  8 .. 8+argc*8]            = argv[0..argc] ptrs
///   [rsp +  8+argc*8]                 = NULL  (end of argv)
///   [rsp +  8+(argc+1)*8 .. ...]      = envp[0..envc] ptrs
///   [rsp +  8+(argc+1+envc)*8]        = NULL  (end of envp)
///   then the auxiliary vector: (type, value) pairs, ended by (0, 0)
///   [rsp + ptr_section_size]          = 16 random bytes, argv strings, then
///                                       envp "K=V\0" strings
///
/// `stack_top` is the first byte **above** the mapped stack region.
/// `phdrs` is what `elf_loader::program_headers` says about the program.
pub unsafe fn write_argv_to_stack(
    cr3: u64, stack_top: u64, args: &[&str], phdrs: Option<(u64, u64, u64)>,
) -> u64 {
    let argc = args.len().min(31);

    // Collect all env vars as "KEY=VALUE\0" strings into a temporary buffer.
    let mut env_raw = [0u8; 1024];
    let (envc, env_raw_len) = crate::kernel::env::write_env_strings(&mut env_raw);

    // Auxiliary vector (Linux numbers).
    const AT_PHDR: u64 = 3;
    const AT_PHENT: u64 = 4;
    const AT_PHNUM: u64 = 5;
    const AT_PAGESZ: u64 = 6;
    const AT_RANDOM: u64 = 25;
    let mut random = [0u8; 16];
    let mut aux = [(0u64, 0u64); 6];
    aux[0] = (AT_PAGESZ, PAGE_SIZE as u64);
    let mut auxc = 1;
    if let Some((addr, size, count)) = phdrs {
        aux[1..4].copy_from_slice(&[(AT_PHDR, addr), (AT_PHENT, size), (AT_PHNUM, count)]);
        auxc = 4;
    }
    let random_aux = crate::kernel::random::fill(&mut random).then_some(auxc);
    if random_aux.is_some() { auxc += 1; } // its address is not known yet

    // Pointer table: [argc] + [argv*argc] + [NULL] + [envp*envc] + [NULL] + aux + (0, 0)
    let aux_off = 8 * (1 + argc + 1 + envc + 1);
    let ptr_table_bytes = aux_off + 16 * (auxc + 1);

    let mut argv_str_bytes = 0usize;
    for a in &args[..argc] { argv_str_bytes += a.len() + 1; }

    // Total = pointer table + argv strings + envp strings, aligned.
    let raw_total = ptr_table_bytes + random.len() + argv_str_bytes + env_raw_len;
    let total = ((raw_total + 15) & !15) + 8;

    if total > 2048 { return stack_top - 8; }

    let initial_rsp = stack_top - total as u64;
    let mut buf = [0u8; 2048];

    // argc
    buf[0..8].copy_from_slice(&(argc as u64).to_le_bytes());

    if let Some(i) = random_aux { aux[i] = (AT_RANDOM, initial_rsp + ptr_table_bytes as u64); }
    for (i, (kind, value)) in aux[..auxc].iter().enumerate() {
        let at = aux_off + 16 * i;
        buf[at..at + 8].copy_from_slice(&kind.to_le_bytes());
        buf[at + 8..at + 16].copy_from_slice(&value.to_le_bytes());
    }
    buf[ptr_table_bytes..ptr_table_bytes + random.len()].copy_from_slice(&random);

    // argv pointers + argv strings
    let mut str_off = ptr_table_bytes + random.len();
    for i in 0..argc {
        let va = initial_rsp + str_off as u64;
        let slot = 8 + i * 8;
        buf[slot..slot + 8].copy_from_slice(&va.to_le_bytes());
        let b = args[i].as_bytes();
        buf[str_off..str_off + b.len()].copy_from_slice(b);
        buf[str_off + b.len()] = 0;
        str_off += b.len() + 1;
    }
    // argv[argc] = NULL: slot = 8 + argc*8, already 0

    // Copy raw env strings after argv strings
    buf[str_off..str_off + env_raw_len].copy_from_slice(&env_raw[..env_raw_len]);

    // envp pointers: scan env_raw to find each "KEY=VAL\0" entry
    let envp_str_base_off = str_off; // buf offset where env strings begin
    let mut scan = 0usize;
    let mut ei   = 0usize;
    while scan < env_raw_len && ei < envc {
        // VA of the start of this env string
        let va = initial_rsp + (envp_str_base_off + scan) as u64;
        let slot = 8 + (argc + 1 + ei) * 8;
        buf[slot..slot + 8].copy_from_slice(&va.to_le_bytes());
        // Advance past this NUL-terminated string
        while scan < env_raw_len && env_raw[scan] != 0 { scan += 1; }
        scan += 1; // skip NUL
        ei   += 1;
    }
    // envp[envc] = NULL: slot = 8 + (argc+1+envc)*8, already 0

    unsafe { paging_allocator::copy_to_region_in(cr3, initial_rsp, &buf[..total]); }
    initial_rsp
}

// ── Public API ─────────────────────────────────────────────────────────────

/// Snapshot used by the `ps` terminal command.
#[derive(Clone, Copy)]
pub struct TaskInfo {
    pub pid:      u8,
    pub name:     [u8; 16],
    pub name_len: usize,
    pub state:    TaskState,
}

pub fn task_infos() -> [TaskInfo; MAX_TASKS] {
    unsafe {
        let sched = &raw const SCHED;
        let mut out = [TaskInfo { pid: 0, name: [0u8; 16], name_len: 0, state: TaskState::Empty }; MAX_TASKS];
        for i in 0..MAX_TASKS {
            let t = &(*sched).tasks[i];
            if is_extra_thread(i) { continue; }
            out[i] = TaskInfo {
                pid:      t.pid,
                name:     t.name,
                name_len: t.name_len,
                state:    match t.state {
                    TaskState::Futex(..) | TaskState::ThreadDone(_) => TaskState::Sleeping(0),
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
pub unsafe fn spawn(code: &[u8], name: &str) -> Result<u8, &'static str> {
    if code.is_empty() { return Err("empty binary"); }

    let sched = &raw mut SCHED;

    // Find a free slot.
    let slot = free_slot().ok_or("too many programs and threads are running")?;

    // Create per-process page table (copies kernel higher-half entries).
    let cr3 = paging_allocator::create_user_page_table()
        .ok_or("OOM: cannot allocate page table")?;

    // Map user stack in the new page table.
    let stack_base = USER_STACK_TOP - (USER_STACK_PAGES * PAGE_SIZE) as u64;
    unsafe {
        paging_allocator::map_user_region_in(cr3, stack_base, USER_STACK_PAGES, true, false)
            .map_err(|_| "OOM: stack")?;
    }

    // Map code / load ELF — all into `cr3` without switching the kernel CR3.
    let entry = if crate::kernel::elf_loader::is_elf(code) {
        unsafe { crate::kernel::elf_loader::load_in(code, cr3)? }
    } else {
        let program_pages = code.len().div_ceil(PAGE_SIZE);
        unsafe {
            paging_allocator::map_user_region_in(
                cr3, USER_CODE_ADDR, program_pages, true, true)
                .map_err(|_| "OOM: code")?;
            paging_allocator::copy_to_region_in(cr3, USER_CODE_ADDR, code);
        }
        USER_CODE_ADDR
    };

    // Initialise the task slot.
    let pid  = (slot + 1) as u8;
    let task = &raw mut (*sched).tasks[slot];

    (*task).state           = TaskState::Ready;
    (*task).first_run       = true;
    (*task).ctx             = TaskContext::zeroed();
    (*task).entry           = entry;
    (*task).cr3             = cr3;
    (*task).pid             = pid;
    (*task).leader          = slot;
    (*task).clear_tid       = 0;
    (*task).parent_pid      = 0;
    (*task).pgid            = 0;
    (*task).fs_base         = 0;
    (*task).heap_end        = 0;
    (*task).output_len          = 0;
    (*task).fd_table            = FdTable::new();
    (*task).cwd                 = [0u8; CWD_MAX];
    (*task).cwd[0]              = b'/';
    (*task).cwd_len             = 1;
    (*task).pending_signals     = 0;
    (*task).signal_mask         = 0;
    (*task).saved_signal_mask   = 0;
    (*task).in_sigsuspend       = false;
    (*task).alarm_deadline      = 0;
    (*task).signal_handlers     = [0u64; NSIG];
    (*task).shm_attaches    = [const { crate::kernel::shm::ShmAttach::empty() }; crate::kernel::shm::MAX_ATTACH];
    (*task).mmap            = MmapTable::new();
    (*task).fpu             = FpuState::new();

    // Map the signal-return trampoline page as writable so copy_to_region_in
    // can write to it in supervisor mode (CR0.WP faults on non-writable pages
    // regardless of privilege level).  User-writable is acceptable here.
    if paging_allocator::map_user_region_in(cr3, USER_SIGTRAMP, 1, true, true).is_ok() {
        paging_allocator::copy_to_region_in(cr3, USER_SIGTRAMP, SIGTRAMP_BYTES);
    }

    // Build the System V AMD64 argv block on the user stack (argv[0] = name).
    let initial_rsp = unsafe { write_argv_to_stack(cr3, USER_STACK_TOP, &[name],
        crate::kernel::elf_loader::program_headers(code)) };
    (*task).initial_rsp = initial_rsp;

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
        SERIAL_PORT.write_hex64(entry as u64);
        SERIAL_PORT.write_str("\n");
    }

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

/// A slot for a new task. One that still holds an exit code nobody has asked
/// for is only taken when there is no other.
unsafe fn free_slot() -> Option<usize> {
    let sched = &raw const SCHED;
    (0..MAX_TASKS).find(|&i| (*sched).tasks[i].state == TaskState::Empty)
        .or_else(|| (0..MAX_TASKS).find(|&i| slot_is_free(&(*sched).tasks[i])))
}

/// True for a thread that is not the first of its process.
unsafe fn is_extra_thread(i: usize) -> bool {
    let sched = &raw const SCHED;
    (*sched).tasks[i].state != TaskState::Empty && (*sched).tasks[i].leader != i
}

/// The threads of the process in slot `proc` that have not ended.
unsafe fn live_threads(proc: usize) -> impl Iterator<Item = usize> {
    (0..MAX_TASKS).filter(move |&i| {
        let task = unsafe { &(*(&raw const SCHED)).tasks[i] };
        task.leader == proc && !matches!(task.state,
            TaskState::Empty | TaskState::Dead(_) | TaskState::ThreadDone(_))
    })
}

/// Do away with every thread of `proc` but the first.
unsafe fn drop_threads(proc: usize) {
    let sched = &raw mut SCHED;
    for i in 0..MAX_TASKS {
        if i != proc && is_extra_thread(i) && (*sched).tasks[i].leader == proc {
            (*sched).tasks[i].state = TaskState::Empty;
            (*sched).tasks[i].pid   = 0;
        }
    }
}

/// End the process in slot `proc` with all its threads, and tell its parent.
/// Must run on the kernel's page table: the process's own is freed at once,
/// since waitpid only needs the exit code.
unsafe fn end_process(proc: usize, code: i64) -> (u8, i64) {
    let sched = &raw mut SCHED;
    let task  = &raw mut (*sched).tasks[proc];
    (*task).state = TaskState::Dead(code);
    drop_threads(proc);
    close_files(proc);
    if (*task).cr3 != 0 {
        paging_allocator::free_user_page_table((*task).cr3);
        (*task).cr3 = 0;
    }
    // So that bash and other shells notice.
    if (*task).parent_pid != 0 { send_signal((*task).parent_pid, SIGCHLD); }
    ((*task).pid, code)
}

/// Finish one task that SIGKILL ended from outside: free its memory, tell its
/// parent, and return its pid and exit code.
unsafe fn reap_killed() -> Option<(u8, i64)> {
    let sched = &raw const SCHED;
    for i in 0..MAX_TASKS {
        let TaskState::Dead(code) = (*sched).tasks[i].state else { continue };
        if (*sched).tasks[i].cr3 != 0 { return Some(end_process(i, code)); }
    }
    None
}

/// Some task could run right now, so the main loop should come straight back
/// instead of idling until the next interrupt.
pub fn has_more_to_run() -> bool {
    unsafe { (*(&raw const SCHED)).tasks.iter().any(|t| t.state == TaskState::Ready) }
}

/// Close the files and sockets of the task in slot `idx`, which has ended.
unsafe fn close_files(idx: usize) {
    let sched = &raw mut SCHED;
    (*sched).tasks[idx].fd_table.close_from(0);
    let pid = (*sched).tasks[idx].pid;
    let heir = (0..MAX_TASKS).find(|&i| (*sched).tasks[i].parent_pid == pid
        && !matches!((*sched).tasks[i].state, TaskState::Empty | TaskState::Dead(_)))
        .map(|i| (*sched).tasks[i].pid);
    crate::kernel::net::socket::on_process_exit(pid, heir);
}

/// Advance the scheduler by one GUI frame (round-robin).
///
/// Runs one task for a slice. When it blocks before the slice is over, the next
/// one gets its turn right away, for up to a timer tick: threads that hand work
/// to each other must not wait for a frame every time.
/// Returns `Some((pid, exit_code))` when a process ends, else `None`.
pub unsafe fn tick() -> Option<(u8, i64)> {
    let start = crate::kernel::timer::get_ticks();
    loop {
        let ended = run_next();
        if ended.is_some() || !has_more_to_run()
            || crate::kernel::timer::get_ticks() != start { return ended; }
    }
}

/// Wake the tasks whose wait is over, then run the next Ready one.
unsafe fn run_next() -> Option<(u8, i64)> {
    let sched = &raw mut SCHED;
    let now   = crate::kernel::timer::get_ticks();

    let killed = reap_killed();
    if killed.is_some() { return killed; }

    // Wake sleeping tasks.
    for i in 0..MAX_TASKS {
        if let TaskState::Sleeping(wake) = (*sched).tasks[i].state {
            if now >= wake { (*sched).tasks[i].state = TaskState::Ready; }
        }
        if let TaskState::Futex(_, until) = (*sched).tasks[i].state {
            if now >= until { wake_futex_task(i, ETIMEDOUT); }
        }
    }

    // Fire SIGALRM for any task whose alarm has expired.
    for i in 0..MAX_TASKS {
        let deadline = (*sched).tasks[i].alarm_deadline;
        if deadline != 0 && now >= deadline {
            (*sched).tasks[i].alarm_deadline = 0;
            let pid = (*sched).tasks[i].pid;
            if pid != 0 { unsafe { send_signal(pid, SIGALRM) }; }
        }
    }

    // Wake tasks blocked on msgrcv_wait if their queue now has a message.
    for i in 0..MAX_TASKS {
        if let TaskState::WaitingForMsg(queue_id, msg_ptr) = (*sched).tasks[i].state {
            let mut msg = crate::kernel::ipc::Message::empty();
            if unsafe { crate::kernel::ipc::msgrcv(queue_id, &mut msg) } == 0 {
                unsafe {
                    core::ptr::write_unaligned(
                        msg_ptr as *mut crate::kernel::ipc::Message, msg);
                }
                (*sched).tasks[i].ctx.rax = 0; // success
                (*sched).tasks[i].state   = TaskState::Ready;
            }
        }
    }

    // Wake tasks waiting for a child that has died, and reap the child.
    for i in 0..MAX_TASKS {
        if let TaskState::Waiting(child_pid) = (*sched).tasks[i].state {
            let mut found = false;
            for j in 0..MAX_TASKS {
                if (*sched).tasks[j].pid == child_pid {
                    found = true;
                    if let TaskState::Dead(code) = (*sched).tasks[j].state {
                        (*sched).tasks[i].ctx.rax = code as u64;
                        (*sched).tasks[i].state   = TaskState::Ready;
                        (*sched).tasks[j].state   = TaskState::Empty;
                        (*sched).tasks[j].pid     = 0;
                        (*sched).tasks[j].parent_pid = 0;
                    }
                    break;
                }
            }
            if !found { // another thread was told first
                (*sched).tasks[i].ctx.rax = ECHILD as u64;
                (*sched).tasks[i].state   = TaskState::Ready;
            }
        }
    }

    // Round-robin: find the next Ready task starting after `current`.
    let start = ((*sched).current + 1) % MAX_TASKS;
    let mut chosen = None;
    for i in 0..MAX_TASKS {
        let idx = (start + i) % MAX_TASKS;
        if (*sched).tasks[idx].state == TaskState::Ready {
            chosen = Some(idx);
            break;
        }
    }

    let idx = chosen?;
    (*sched).current     = idx;
    CURRENT_TASK_IDX     = idx;
    let proc = (*sched).tasks[idx].leader;
    CURRENT_PROC_IDX     = proc;

    // Deliver any pending signals before the task runs.
    if (*sched).tasks[idx].pending_signals != 0 {
        if let Some(code) = deliver_pending_signals(idx) {
            return Some(end_process(proc, code));
        }
    }

    (*sched).tasks[idx].state = TaskState::Running;
    (*sched).slice_remaining  = TICKS_PER_SLICE;

    let first  = (*sched).tasks[idx].first_run;
    let entry  = (*sched).tasks[idx].entry;
    let cr3    = (*sched).tasks[proc].cr3;

    let initial_rsp = (*sched).tasks[idx].initial_rsp;

    // Restore this task's FS_BASE MSR (thread-local storage pointer set by arch_prctl).
    let fs_base = (*sched).tasks[idx].fs_base;
    core::arch::asm!(
        "wrmsr",
        in("ecx") 0xC000_0100u32,  // IA32_FS_BASE
        in("eax") fs_base as u32,
        in("edx") (fs_base >> 32) as u32,
        options(nostack, nomem)
    );

    let fpu = &raw mut (*sched).tasks[idx].fpu;
    FpuState::load(fpu);

    let exit_code = if first {
        (*sched).tasks[idx].first_run = false;
        crate::kernel::user_mode::launch_at(entry, initial_rsp, cr3)
    } else {
        let ctx_ptr = &raw const (*sched).tasks[idx].ctx;
        crate::kernel::user_mode::resume_user_context(&*ctx_ptr, cr3)
    };

    // A thread that exec'd has taken over the slot of the first one.
    let idx = CURRENT_TASK_IDX;
    // A task that exec'd starts over with the clean state exec gave it.
    if !(*sched).tasks[idx].first_run { FpuState::save(&raw mut (*sched).tasks[idx].fpu); }

    match exit_code {
        EXIT_PREEMPTED => {
            // Unless it was killed meanwhile.
            if (*sched).tasks[idx].state == TaskState::Running {
                (*sched).tasks[idx].state = TaskState::Ready;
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

/// Called from the timer ISR when the running task's slice expires.
pub unsafe fn preempt(ctx: TaskContext) -> ! {
    let sched = &raw mut SCHED;
    let cur   = (*sched).current;
    (*sched).tasks[cur].ctx = ctx;
    crate::kernel::pic::send_eoi(0);
    crate::kernel::user_mode::exit_to_kernel(EXIT_PREEMPTED)
}

/// Called by the Sleep syscall.  Yields until `wake_tick`.
pub unsafe fn sleep_task(wake_tick: u64, mut ctx: TaskContext) -> ! {
    ctx.rax = 0;
    let sched = &raw mut SCHED;
    let cur   = (*sched).current;
    (*sched).tasks[cur].ctx   = ctx;
    (*sched).tasks[cur].state = TaskState::Sleeping(wake_tick);
    crate::kernel::user_mode::exit_to_kernel(EXIT_SLEEPING)
}

/// Park the current task until `wake_tick`, then run the system call it is in
/// the middle of again. `ctx` is the state at syscall entry: `rip` is just past
/// the 2-byte `int 0x80` and `rax` still holds the syscall number, so winding
/// `rip` back makes the task issue the same call. A signal wakes the task
/// early; its handler runs and the call then restarts, as with SA_RESTART.
pub unsafe fn sleep_and_restart_syscall(wake_tick: u64, mut ctx: TaskContext) -> ! {
    ctx.rip -= 2;
    let sched = &raw mut SCHED;
    let cur   = (*sched).current;
    (*sched).tasks[cur].ctx   = ctx;
    (*sched).tasks[cur].state = TaskState::Sleeping(wake_tick);
    crate::kernel::user_mode::exit_to_kernel(EXIT_SLEEPING)
}

/// Send `signum` to the process with the given pid.
///
/// SIGKILL kills immediately; all other signals set a pending bit for delivery
/// before the next time the task runs.  Returns `false` if pid not found.
pub unsafe fn send_signal(pid: u8, signum: u8) -> bool {
    if signum == 0 || signum as usize >= NSIG { return false; }
    let Some(i) = find_live(pid) else { return false };
    let sched = &raw mut SCHED;
    let proc  = (*sched).tasks[i].leader;

    if signum == SIGKILL {
        // SIGKILL cannot be caught or ignored — kill immediately. The memory
        // is still in use if the process did it to itself; `reap_killed` frees it.
        (*sched).tasks[proc].state = TaskState::Dead(128 + signum as i64);
        drop_threads(proc);
        close_files(proc);
        return true;
    }

    // Any thread that lets the signal through will do.
    let bit = 1u32 << (signum - 1);
    let open = live_threads(proc).find(|&t| (*sched).tasks[t].signal_mask & bit == 0);
    if let Some(t) = open.or_else(|| live_threads(proc).next()) { queue_signal(t, signum); }
    true
}

/// Send `signum` to one thread. The default action still ends the whole process.
pub unsafe fn send_signal_to_thread(tid: u8, signum: u8) -> bool {
    if signum == SIGKILL { return send_signal(tid, signum); }
    if signum == 0 || signum as usize >= NSIG { return false; }
    match find_live(tid) {
        Some(i) => { queue_signal(i, signum); true }
        None => false,
    }
}

/// The slot of the task with this pid or thread id, unless it has ended.
pub unsafe fn find_live(pid: u8) -> Option<usize> {
    let sched = &raw const SCHED;
    (0..MAX_TASKS).find(|&i| (*sched).tasks[i].pid == pid && pid != 0
        && !matches!((*sched).tasks[i].state, TaskState::Empty | TaskState::Dead(_)))
}

/// Mark `signum` pending for the task in slot `i` and end its sleep.
unsafe fn queue_signal(i: usize, signum: u8) {
    let sched = &raw mut SCHED;
    let task  = &raw mut (*sched).tasks[i];
    let bit   = 1u32 << (signum - 1);
    (*task).pending_signals |= bit;
    match (*task).state {
        TaskState::Sleeping(_) => (*task).state = TaskState::Ready,
        TaskState::Futex(..) => {
            // Only a signal that does something interrupts the wait.
            let ignored = match (*sched).tasks[(*task).leader].signal_handlers[signum as usize] {
                SIG_IGN => true,
                SIG_DFL => matches!(signum, SIGCHLD | SIGCONT),
                _ => false,
            };
            if !ignored && (*task).signal_mask & bit == 0 { wake_futex_task(i, EINTR); }
        }
        _ => {}
    }
}

/// Fix up every task's open files after `RamFs::remove_file` removed `idx`.
pub fn on_ramfs_inode_removed(idx: usize) {
    for task in unsafe { (*(&raw mut SCHED)).tasks.iter_mut() } {
        task.fd_table.on_inode_removed(idx);
    }
}

/// Forcibly terminate the task with the given pid (sends SIGKILL).
/// Kept for backward compatibility; callers can also use `send_signal`.
pub unsafe fn kill(pid: u8) -> bool {
    unsafe { send_signal(pid, SIGKILL) }
}

/// Deliver any pending signals for the task at `idx`.
///
/// Called from `tick()` just before running the task.
/// Returns the exit code if a default action ends the process.
unsafe fn deliver_pending_signals(idx: usize) -> Option<i64> {
    let sched = &raw mut SCHED;
    let task  = &raw mut (*sched).tasks[idx];
    let proc  = &raw const (*sched).tasks[(*task).leader];

    // SIGKILL (9) and SIGSTOP (19) cannot be blocked; all other signals
    // respect signal_mask.
    let always_deliverable = (1u32 << (SIGKILL as u32 - 1)) | (1u32 << (SIGSTOP as u32 - 1));
    let deliverable = ((*task).pending_signals & !(*task).signal_mask)
                    | ((*task).pending_signals &  always_deliverable);
    if deliverable == 0 { return None; }

    // Work only on deliverable bits; leave masked signals in pending_signals.
    let mut to_deliver = deliverable;
    (*task).pending_signals &= !deliverable; // will be restored if handler re-queues

    while to_deliver != 0 {
        // Find lowest set bit (signal number = bit position + 1).
        let bit    = to_deliver.trailing_zeros();
        let signum = (bit + 1) as u8;
        to_deliver &= !(1u32 << bit);

        let handler = if (signum as usize) < NSIG {
            (*proc).signal_handlers[signum as usize]
        } else {
            SIG_DFL
        };

        if handler == SIG_IGN {
            continue; // explicitly ignored
        }

        if handler == SIG_DFL {
            // Default action: most signals terminate the process.
            match signum {
                SIGCHLD | SIGCONT => continue, // default = ignore
                _ => return Some(128 + signum as i64),
            }
        }

        // User-defined handler: set up a signal frame on the user stack.
        let cr3 = (*proc).cr3;
        let rsp = (*task).ctx.rsp;

        // Push trampoline address (return address for the handler).
        let rsp = rsp - 8;
        let tramp = USER_SIGTRAMP;
        paging_allocator::copy_to_region_in(
            cr3, rsp, &tramp.to_ne_bytes());

        // Push SignalFrame below that.
        let frame = SignalFrame {
            rip:    (*task).ctx.rip,
            rax:    (*task).ctx.rax,
            rbx:    (*task).ctx.rbx,
            rcx:    (*task).ctx.rcx,
            rdx:    (*task).ctx.rdx,
            rsi:    (*task).ctx.rsi,
            rdi:    (*task).ctx.rdi,
            r8:     (*task).ctx.r8,
            r9:     (*task).ctx.r9,
            r10:    (*task).ctx.r10,
            r11:    (*task).ctx.r11,
            r12:    (*task).ctx.r12,
            r13:    (*task).ctx.r13,
            r14:    (*task).ctx.r14,
            r15:    (*task).ctx.r15,
            rbp:    (*task).ctx.rbp,
            rflags: (*task).ctx.rflags,
        };
        let frame_size = core::mem::size_of::<SignalFrame>() as u64;
        let rsp = rsp - frame_size;
        // Align to 16 bytes as required by the System V ABI.
        let rsp = rsp & !0xF;

        let frame_bytes = core::slice::from_raw_parts(
            &frame as *const SignalFrame as *const u8,
            frame_size as usize,
        );
        paging_allocator::copy_to_region_in(cr3, rsp, frame_bytes);

        // Redirect execution to the handler.
        (*task).ctx.rsp = rsp;
        (*task).ctx.rip = handler;
        (*task).ctx.rdi = signum as u64; // first argument: signal number

        // Only deliver one signal per tick to avoid stack overflow.
        break;
    }
    None
}

/// Create a child process that is a full copy of the process of the task at
/// `parent_idx`. Of its threads only that one exists in the child.
///
/// `child_ctx` is the register snapshot to use for the child (caller sets
/// `rax = 0` so the child returns 0 from `fork`).  Returns the child's PID
/// on success.
pub unsafe fn fork_task(
    parent_idx: usize,
    child_ctx:  crate::kernel::user_mode::TaskContext,
) -> Result<u8, &'static str> {
    let sched = &raw mut SCHED;

    let child_slot    = free_slot().ok_or("max tasks reached")?;
    let parent_fsbase = (*sched).tasks[parent_idx].fs_base;
    let parent_idx    = (*sched).tasks[parent_idx].leader; // the rest is shared

    let parent_cr3 = (*sched).tasks[parent_idx].cr3;

    // Build the shm exclude ranges (shared memory must remain truly shared
    // across fork, not become COW-private) and the stack range (always
    // deep-copied so kernel-side writes never hit a read-only COW page).
    let mut shm_ranges = [(0u64, 0u64); crate::kernel::shm::MAX_ATTACH];
    let mut shm_count  = 0;
    for attach in &(*sched).tasks[parent_idx].shm_attaches {
        if !attach.active { continue; }
        let pages = crate::kernel::shm::segment_pages(attach.shmid);
        if pages == 0 { continue; }
        shm_ranges[shm_count] = (attach.vaddr, attach.vaddr + (pages * PAGE_SIZE) as u64);
        shm_count += 1;
    }
    let stack_range = (USER_STACK_TOP - (USER_STACK_PAGES * PAGE_SIZE) as u64, USER_STACK_TOP);

    // Build the child's page table with copy-on-write sharing.
    let child_cr3 = unsafe {
        paging_allocator::cow_fork_user_page_table(parent_cr3, stack_range, &shm_ranges[..shm_count])
    }.ok_or("OOM: fork page table")?;

    let child_pid  = (child_slot + 1) as u8;
    let parent_pid = (*sched).tasks[parent_idx].pid;

    // Copy all task fields from parent; override the child-specific ones.
    let parent_fd       = (*sched).tasks[parent_idx].fd_table;
    let parent_heap     = (*sched).tasks[parent_idx].heap_end;
    let parent_mmap     = (*sched).tasks[parent_idx].mmap;
    let parent_entry   = (*sched).tasks[parent_idx].entry;
    let parent_name    = (*sched).tasks[parent_idx].name;
    let parent_nlen    = (*sched).tasks[parent_idx].name_len;
    let parent_cwd     = (*sched).tasks[parent_idx].cwd;
    let parent_cwdl    = (*sched).tasks[parent_idx].cwd_len;
    let parent_sighand = (*sched).tasks[parent_idx].signal_handlers;

    let child = &raw mut (*sched).tasks[child_slot];
    (*child).state      = TaskState::Ready;
    (*child).ctx        = child_ctx;
    (*child).first_run  = false;   // resume via context restore
    (*child).entry      = parent_entry;
    (*child).cr3        = child_cr3;
    (*child).pid        = child_pid;
    (*child).leader     = child_slot;
    (*child).clear_tid  = 0;
    (*child).parent_pid = parent_pid;
    (*child).pgid       = (*sched).tasks[parent_idx].pgid; // inherit parent's pgid
    (*child).heap_end   = parent_heap;
    (*child).mmap       = parent_mmap;
    (*child).fs_base    = parent_fsbase; // same TLS block, at the same address
    // The parent is the running task, so its registers are still in the CPU.
    FpuState::save(&raw mut (*child).fpu);
    (*child).output_len = 0;
    (*child).fd_table   = parent_fd;
    (*child).cwd             = parent_cwd;
    (*child).cwd_len         = parent_cwdl;
    // Children inherit signal handlers but start with clean pending mask, mask, alarm, and shm.
    (*child).pending_signals   = 0;
    (*child).signal_mask       = 0;
    (*child).saved_signal_mask = 0;
    (*child).in_sigsuspend     = false;
    (*child).alarm_deadline    = 0;
    (*child).signal_handlers   = parent_sighand;
    (*child).shm_attaches    = [const { crate::kernel::shm::ShmAttach::empty() }; crate::kernel::shm::MAX_ATTACH];
    // The child holds every file and pipe end it inherited.
    for e in (*child).fd_table.entries.iter().flatten() { e.addref(); }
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
pub unsafe fn spawn_thread(ctx: TaskContext, fs_base: u64, clear_tid: u64) -> Option<u8> {
    let sched  = &raw mut SCHED;
    let slot   = free_slot()?;
    let maker  = &raw const (*sched).tasks[CURRENT_TASK_IDX];
    let thread = &raw mut (*sched).tasks[slot];
    (*thread).state             = TaskState::Ready;
    (*thread).ctx               = ctx;
    (*thread).first_run         = false; // resume via context restore
    (*thread).cr3               = 0;     // the leader's is used
    (*thread).pid               = (slot + 1) as u8;
    (*thread).leader            = CURRENT_PROC_IDX;
    (*thread).clear_tid         = clear_tid;
    (*thread).parent_pid        = 0;
    (*thread).pgid              = 0;
    (*thread).fs_base           = fs_base;
    (*thread).output_len        = 0;
    (*thread).pending_signals   = 0;
    (*thread).signal_mask       = (*maker).signal_mask;
    (*thread).saved_signal_mask = 0;
    (*thread).in_sigsuspend     = false;
    (*thread).alarm_deadline    = 0;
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
    let idx   = CURRENT_TASK_IDX;
    let proc  = CURRENT_PROC_IDX;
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
    let idx   = CURRENT_TASK_IDX;
    let proc  = CURRENT_PROC_IDX;
    let first = &raw mut (*sched).tasks[proc];
    if idx != proc {
        (*first).state           = TaskState::Running;
        (*first).signal_mask     = (*sched).tasks[idx].signal_mask;
        (*first).pending_signals |= (*sched).tasks[idx].pending_signals;
        (*sched).current = proc;
        CURRENT_TASK_IDX = proc;
    }
    (*first).clear_tid = 0;
    drop_threads(proc);
}

/// True while the process of the running task has not been killed.
pub unsafe fn current_process_alive() -> bool {
    !matches!((*(&raw const SCHED)).tasks[CURRENT_PROC_IDX].state,
        TaskState::Empty | TaskState::Dead(_))
}

/// Let the other tasks run first. Returns at once when there are none.
pub unsafe fn yield_now(mut ctx: TaskContext) {
    if !has_more_to_run() { return; }
    ctx.rax = 0;
    let sched = &raw mut SCHED;
    let cur   = (*sched).current;
    (*sched).tasks[cur].ctx   = ctx;
    (*sched).tasks[cur].state = TaskState::Ready;
    crate::kernel::user_mode::exit_to_kernel(EXIT_SLEEPING)
}

// ── Futexes ────────────────────────────────────────────────────────────────

// What the wait returns (Linux error numbers).
const EINTR:     i64 = -4;
const ECHILD:    i64 = -10;
const ETIMEDOUT: i64 = -110;

/// What the futex at `addr` in the running process is waited for by.
pub unsafe fn futex_key(addr: u64) -> FutexKey {
    for a in &(*(&raw const SCHED)).tasks[CURRENT_PROC_IDX].shm_attaches {
        if !a.active || addr < a.vaddr { continue; }
        let len = (crate::kernel::shm::segment_pages(a.shmid) * PAGE_SIZE) as u64;
        if addr - a.vaddr < len { return FutexKey::Shared(a.shmid as u32, addr - a.vaddr); }
    }
    FutexKey::Private(CURRENT_PROC_IDX, addr)
}

/// Block the running task until it is woken with one of `bits`, or until the
/// tick `until`. The caller has compared the futex's value.
pub unsafe fn futex_wait(key: FutexKey, bits: u32, until: u64, mut ctx: TaskContext) -> ! {
    static mut ARRIVALS: u64 = 0;
    ARRIVALS += 1;
    ctx.rax = 0;
    let task = &raw mut (*(&raw mut SCHED)).tasks[CURRENT_TASK_IDX];
    (*task).ctx        = ctx;
    (*task).futex_seq  = ARRIVALS;
    (*task).futex_bits = bits;
    (*task).state      = TaskState::Futex(key, until);
    crate::kernel::user_mode::exit_to_kernel(EXIT_SLEEPING)
}

unsafe fn wake_futex_task(i: usize, result: i64) {
    let task = &raw mut (*(&raw mut SCHED)).tasks[i];
    (*task).ctx.rax = result as u64;
    (*task).state   = TaskState::Ready;
}

/// The task that has waited longest on `key` for one of `bits`.
unsafe fn first_waiter(key: FutexKey, bits: u32) -> Option<usize> {
    let sched = &raw const SCHED;
    (0..MAX_TASKS)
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
    child_pid:  u8,
    mut ctx:    crate::kernel::user_mode::TaskContext,
) -> ! {
    ctx.rax = 0; // will be overwritten with the exit code on wakeup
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
    ctx.rax = 0;
    let sched = &raw mut SCHED;
    let cur   = (*sched).current;
    (*sched).tasks[cur].ctx   = ctx;
    (*sched).tasks[cur].state = TaskState::WaitingForMsg(queue_id, msg_ptr);
    unsafe { crate::kernel::user_mode::exit_to_kernel(EXIT_SLEEPING) }
}

/// Returns `true` when at least one non-finished task exists.
pub fn has_task() -> bool {
    unsafe {
        let sched = &raw const SCHED;
        (0..MAX_TASKS).any(|i| !matches!((*sched).tasks[i].state,
            TaskState::Empty | TaskState::Dead(_)))
    }
}

/// Count of tasks currently Ready, Running, Sleeping, or Waiting.
pub fn task_count() -> usize {
    unsafe {
        let sched = &raw const SCHED;
        (0..MAX_TASKS).filter(|&i| matches!((*sched).tasks[i].state,
            TaskState::Ready | TaskState::Running
            | TaskState::Sleeping(_) | TaskState::Waiting(_)
            | TaskState::WaitingForMsg(_, _) | TaskState::Futex(..)
            | TaskState::ThreadDone(_)) && !is_extra_thread(i)).count()
    }
}
