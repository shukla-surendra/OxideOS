//! Kernel-facing syscall adapter for OxideOS.
//!
//! The actual syscall rules live in [`super::syscall_core`]. This file wires
//! those rules to live kernel services such as the serial port and timer.

extern crate alloc;
use crate::kernel::smp::{current_proc, current_task, syscall_ctx};
use crate::kernel::fs::permissions;
use crate::kernel::proc::binary::Binary;
use crate::kernel::proc::due;
use crate::kernel::serial::SERIAL_PORT;
use crate::kernel::arch::cpu;
#[cfg(feature = "user_syscalls")]
use core::arch::asm;

pub use super::syscall_core::{Syscall, SyscallRequest, SyscallResult, SystemInfo};
use super::syscall_core::{dispatch, SyscallRuntime};

/// Log every syscall by name to serial. For debugging only: the serial port is
/// slow, and a program like the browser makes thousands of calls a second.
const SYSCALL_TRACE_LOGGING: bool = false;

pub(in crate::kernel) struct KernelRuntime;

impl SyscallRuntime for KernelRuntime {
    fn trace(&mut self, syscall: Syscall) {
        if !SYSCALL_TRACE_LOGGING { return; }
        unsafe {
            SERIAL_PORT.write_str("SYSCALL: ");
            SERIAL_PORT.write_str(syscall.name());
            SERIAL_PORT.write_str("\n");
        }
    }

    fn trace_unknown(&mut self, num: u64) {
        unsafe {
            SERIAL_PORT.write_str("SYSCALL: unknown#");
            SERIAL_PORT.write_decimal(num as u32);
            SERIAL_PORT.write_str("\n");
        }
    }

    fn current_ticks(&self) -> u64 {
        unsafe { crate::kernel::timer::get_ticks() }
    }

    fn write_console(&mut self, bytes: &[u8]) {
        crate::kernel::user_mode::console_write(bytes);
    }

    fn fill_system_info(&self, info: &mut SystemInfo) {
        *info = snapshot_system_info();
    }

    fn sleep_until_tick(&mut self, target_tick: u64) {
        self.sleep_for(target_tick.saturating_mul(due::TICK_NS).saturating_sub(crate::kernel::timer::nanos()));
    }

    fn sleep_for(&mut self, ns: u64) {
        let until = due::after(ns);
        unsafe {
            // If the scheduler is managing the calling task, yield so the
            // kernel can render GUI frames while the task sleeps.
            let ctx_opt = core::ptr::replace(
                syscall_ctx(),
                None,
            );
            if let Some(ctx) = ctx_opt {
                if crate::kernel::scheduler::has_task() {
                    crate::kernel::scheduler::sleep_task(until, ctx);
                    // ^^^ noreturn — resumes in ring-3 after sleep expires
                }
            }
            // Fallback: busy-wait (used during boot before scheduler is live).
            while crate::kernel::timer::nanos() < until {
                cpu::wait_for_interrupt();
            }
        }
    }

    fn get_char(&mut self) -> i64 {
        // In a pseudo-terminal, that is where someone types.
        if let Some((n, false)) = object_id(0).and_then(crate::kernel::kobj::pty) {
            let mut byte = [0];
            return if crate::kernel::pty::read(n, false, &mut byte) == 1 { byte[0] as i64 } else { -6 };
        }
        crate::kernel::stdin::note_reader(false);
        match crate::kernel::stdin::take() {
            Some(ch) => ch as i64,
            None     => -6, // EAGAIN
        }
    }

    fn exit(&mut self, code: i32) -> ! {
        if crate::kernel::user_mode::is_active() {
            // The scheduler reports the end of a process.
            unsafe { crate::kernel::scheduler::exit_thread(code as i64); }
        }
        unsafe {
            SERIAL_PORT.write_str("Process exiting with code: ");
            SERIAL_PORT.write_decimal(code as u32);
            SERIAL_PORT.write_str("\n");
        }
        loop { cpu::wait_for_interrupt(); }
    }

    fn exit_group(&mut self, code: i32) -> ! {
        if crate::kernel::user_mode::is_active() {
            // The scheduler ends every thread of the process.
            unsafe { crate::kernel::user_mode::exit_to_kernel(code as i64); }
        }
        self.exit(code)
    }

    // ── Threads ─────────────────────────────────────────────────────────────

    fn gettid_impl(&mut self) -> i64 {
        use crate::kernel::scheduler::SCHED;
        unsafe { (*(&raw const SCHED)).tasks[current_task()].pid as i64 }
    }

    fn set_tid_address_impl(&mut self, addr: u64) -> i64 {
        use crate::kernel::scheduler::SCHED;
        unsafe { (*(&raw mut SCHED)).tasks[current_task()].clear_tid = addr; }
        self.gettid_impl()
    }

    fn sched_yield_impl(&mut self) -> i64 {
        unsafe {
            if let Some(ctx) = (*syscall_ctx()) {
                crate::kernel::scheduler::yield_now(ctx);
            }
        }
        0
    }

    fn clone_impl(&mut self, flags: u64, stack: u64, parent_tid: u64, child_tid: u64, tls: u64) -> i64 {
        use crate::kernel::scheduler::{self, SCHED};
        use crate::kernel::paging_allocator as pa;
        use crate::kernel::user_mode::thread_base;
        const VM:             u64 = 0x100;
        const FS:             u64 = 0x200;
        const FILES:          u64 = 0x400;
        const SIGHAND:        u64 = 0x800;
        const THREAD:         u64 = 0x1_0000;
        const SETTLS:         u64 = 0x8_0000;
        const PARENT_SETTID:  u64 = 0x10_0000;
        const CHILD_CLEARTID: u64 = 0x20_0000;
        const CHILD_SETTID:   u64 = 0x100_0000;
        const NAMESPACES:     u64 = 0x7E02_0000;

        if flags & NAMESPACES != 0 { return -1; } // EPERM
        let shares = flags & (VM | FS | FILES | SIGHAND);
        let thread = flags & THREAD != 0;
        // A thread shares all of these here; anything in between is not offered.
        if thread && (shares != VM | FS | FILES | SIGHAND || stack == 0) { return -22; }
        if flags & SETTLS != 0 && tls >= 1 << 47 { return -1; }

        unsafe {
            let Some(mut ctx) = (*syscall_ctx()) else { return -38 };
            ctx.set_result(0);
            if stack != 0 { ctx.set_stack(stack); }

            let sched = &raw mut SCHED;
            let clear = if flags & CHILD_CLEARTID != 0 { child_tid } else { 0 };
            let tid = if thread {
                let fs = if flags & SETTLS != 0 { tls } else { thread_base((*sched).tasks[current_task()].fs_base) };
                let Some(tid) = scheduler::spawn_thread(ctx, fs, clear) else { return -11 }; // EAGAIN
                if flags & CHILD_SETTID != 0 { pa::put_user_u32(child_tid, tid as u32); }
                tid
            } else {
                // A new process. With CLONE_VM (vfork, posix_spawn) it gets a
                // copy of the memory all the same, as `vfork` does here.
                let Ok(pid) = scheduler::fork_task(current_task(), ctx) else { return -11 };
                let child = &raw mut (*sched).tasks[pid as usize - 1];
                if flags & SETTLS != 0 { (*child).fs_base = tls; }
                (*child).clear_tid = clear;
                if flags & CHILD_SETTID != 0 {
                    // In the child's memory only.
                    pa::with_page_table((*child).cr3, || pa::put_user_u32(child_tid, pid as u32));
                }
                pid
            };
            if flags & PARENT_SETTID != 0 { pa::put_user_u32(parent_tid, tid as u32); }
            tid as i64
        }
    }

    fn futex_impl(&mut self, addr: u64, op: u32, val: u32, arg4: u64, addr2: u64) -> i64 {
        use crate::kernel::scheduler as sched;
        use crate::kernel::paging_allocator::{get_user_u32, swap_user_u32};
        const REALTIME: u32 = 256;
        const PRIVATE:  u32 = 128; // only a hint: the key says what is shared
        if addr % 4 != 0 { return -22; }
        unsafe {
            let ctx  = (*syscall_ctx());
            let val3 = ctx.map_or(0, |c| c.arg(5) as u32); // the sixth argument
            let Some(now_val) = get_user_u32(addr) else { return -14 }; // EFAULT
            let key = sched::futex_key(addr);
            let now = crate::kernel::timer::nanos();
            let cmd = op & !(REALTIME | PRIVATE);
            // The time until which to wait, from the time at `arg4`.
            let until = || -> Result<u64, i64> {
                if arg4 == 0 { return Ok(u64::MAX); }
                if crate::kernel::syscall_core::validate_user_range(arg4, 16).is_err()
                    || !crate::kernel::paging_allocator::is_page_mapped_current(arg4)
                    || !crate::kernel::paging_allocator::is_page_mapped_current(arg4 + 15) { return Err(-14); }
                let [sec, nsec] = core::ptr::read_unaligned(arg4 as *const [i64; 2]);
                if sec < 0 || !(0..1_000_000_000).contains(&nsec) { return Err(-22); }
                let time = (sec as u64).saturating_mul(1_000_000_000).saturating_add(nsec as u64);
                Ok(if cmd == 0 {
                    now.saturating_add(time)
                } else if op & REALTIME != 0 || cmd == 6 {
                    time.saturating_sub(realtime_base(now / due::TICK_NS) * 1_000_000_000)
                } else { time })
            };
            match cmd {
                // WAIT, with a time to wait, and WAIT_BITSET, with a time of day
                0 | 9 => {
                    let bits = if cmd == 9 { val3 } else { !0 };
                    if bits == 0 { return -22; }
                    let until = match until() { Ok(t) => t, Err(e) => return e };
                    if now_val != val { return -11; } // EAGAIN
                    if until <= now { return -110; }  // ETIMEDOUT
                    let Some(ctx) = ctx else { return -11 };
                    sched::futex_wait(key, bits, until, ctx)
                }
                1 => sched::futex_wake(key, val, !0),
                10 if val3 == 0 => -22,
                10 => sched::futex_wake(key, val, val3),
                // REQUEUE and CMP_REQUEUE: wake some, move the rest
                cmd @ (3 | 4) => {
                    if addr2 % 4 != 0 { return -22; }
                    if get_user_u32(addr2).is_none() { return -14; }
                    if cmd == 4 && now_val != val3 { return -11; }
                    let woken = sched::futex_wake(key, val, !0);
                    woken + sched::futex_requeue(key, sched::futex_key(addr2), arg4 as u32)
                }
                // WAKE_OP: change the second value, wake waiters of the first, and those of
                // the second if it was as `val3` asks. Qt's semaphores use it.
                5 => {
                    if addr2 % 4 != 0 { return -22; }
                    // Two numbers of 12 bits, with sign
                    let (mut by, than) = ((val3 << 8) as i32 >> 20, (val3 << 20) as i32 >> 20);
                    if val3 >> 31 != 0 { by = 1i32.wrapping_shl(by as u32); }
                    let old = loop {
                        let Some(old) = get_user_u32(addr2) else { return -14 };
                        let new = match val3 >> 28 & 7 {
                            0 => by as u32,
                            1 => old.wrapping_add(by as u32),
                            2 => old | by as u32,
                            3 => old & !(by as u32),
                            4 => old ^ by as u32,
                            _ => return -38,
                        };
                        match swap_user_u32(addr2, old, new) { Some(true) => break old, Some(false) => {} None => return -14 }
                    };
                    let was = old as i32;
                    let both = match val3 >> 24 & 15 {
                        0 => was == than,
                        1 => was != than,
                        2 => was < than,
                        3 => was <= than,
                        4 => was > than,
                        5 => was >= than,
                        _ => return -38,
                    };
                    let woken = sched::futex_wake(key, val, !0);
                    woken + if both { sched::futex_wake(sched::futex_key(addr2), arg4 as u32, !0) } else { 0 }
                }
                // LOCK_PI, TRYLOCK_PI and LOCK_PI2: a lock whose value is the thread that
                // has it. Threads have no priorities here, so there is none to inherit.
                // Its owner may give it up, and others take it, without the kernel: until
                // the value says that somebody waits.
                6 | 8 | 13 => loop {
                    let me = self.gettid_impl() as u32;
                    let Some(now_val) = get_user_u32(addr) else { return -14 };
                    let owner = now_val & sched::FUTEX_TID;
                    if owner == me { return -35; } // EDEADLK
                    if owner == 0 {
                        // Free, perhaps because its owner died, which the new one is told.
                        match swap_user_u32(addr, now_val, now_val | me) { Some(true) => return 0, Some(false) => continue, None => return -14 }
                    }
                    if cmd == 8 { return -11; }
                    if sched::find_live(owner as sched::Pid).is_none() { return -3; } // ESRCH
                    let until = match until() { Ok(t) => t, Err(e) => return e };
                    if until <= now { return -110; }
                    let Some(ctx) = ctx else { return -11 };
                    // Now its owner has to call UNLOCK_PI.
                    match swap_user_u32(addr, now_val, now_val | sched::FUTEX_WAITERS) { Some(true) => {} Some(false) => continue, None => return -14 }
                    sched::futex_wait(key, !0, until, ctx)
                },
                // UNLOCK_PI
                7 => {
                    if now_val & sched::FUTEX_TID != self.gettid_impl() as u32 { return -1; } // EPERM
                    let next = sched::futex_next_owner(key);
                    if !crate::kernel::paging_allocator::put_user_u32(addr, next) { return -14; }
                    if next != 0 { sched::futex_wake(key, 1, !0); }
                    0
                }
                _ => -38, // ENOSYS
            }
        }
    }

    fn tgkill_impl(&mut self, pid: Option<u64>, tid: u64, signum: u64) -> i64 {
        use crate::kernel::scheduler as sched;
        if signum > 64 { return -22; }
        unsafe {
            let slot = u16::try_from(tid).ok().and_then(|t| sched::find_live(t));
            let Some(slot) = slot else { return -3 }; // ESRCH
            let tasks = &raw const (*(&raw const sched::SCHED)).tasks;
            if pid.is_some_and(|p| (*tasks)[(*tasks)[slot].leader].pid as u64 != p) { return -3; }
            if !crate::kernel::proc::container::sees(tid as sched::Pid) { return -3; }
            if !sched::may_signal(slot) { return -1; } // EPERM
            if signum == 0 { return 0; } // only asks whether it is there
            let sent = sched::send_signal_to_thread(tid as crate::kernel::scheduler::Pid, signum as u8);
            stop_if_killed();
            if sent { 0 } else { -22 }
        }
    }

    fn mprotect_impl(&mut self, addr: u64, len: u64, prot: u64) -> i64 {
        unsafe { crate::kernel::proc::vm::protect(addr, len, prot) }
    }

    fn mincore_impl(&mut self, addr: u64, len: u64, out: u64) -> i64 {
        unsafe { crate::kernel::proc::vm::in_memory(addr, len, out) }
    }

    fn madvise_impl(&mut self, addr: u64, len: u64, advice: u32) -> i64 {
        unsafe { crate::kernel::proc::vm::advise(addr, len, advice as u64) }
    }

    // ── Filesystem ──────────────────────────────────────────────────────────

    fn current_pid(&self) -> u64 {
        unsafe {
            let sched = &raw const crate::kernel::scheduler::SCHED;
            let idx   = current_proc();
            (*sched).tasks[idx].pid as u64
        }
    }

    fn exec_program(&mut self, path: &[u8]) -> i64 {
        self.exec_native(path, b"")
    }

    fn exec_program_args(&mut self, path: &[u8], args: &[u8]) -> i64 {
        self.exec_native(path, args)
    }

    fn fork_child(&mut self) -> i64 {
        unsafe {
            use crate::kernel::scheduler::SCHED;

            let parent_idx = current_task();

            // Capture the parent's context — child will resume at the same RIP
            // (instruction after int 0x80) but with rax = 0.
            let mut child_ctx = match (*syscall_ctx()) {
                Some(ctx) => ctx,
                None      => return -1,
            };
            child_ctx.set_result(0); // child returns 0 from fork

            match crate::kernel::scheduler::fork_task(parent_idx, child_ctx) {
                Ok(child_pid) => child_pid as i64,
                Err(_)        => -4, // ENOMEM
            }
        }
    }

    fn waitpid_impl(&mut self, pid: u64) -> i64 {
        unsafe {
            use crate::kernel::scheduler::{SCHED, slots, TaskState};

            let target_pid = pid as crate::kernel::scheduler::Pid;
            let parent_idx = current_task();
            let parent_pid = self.current_pid() as crate::kernel::scheduler::Pid; // any thread may wait

            // Check if the child is already dead.
            let sched = &raw mut SCHED;
            for i in slots() {
                if (*sched).tasks[i].pid        == target_pid
                && (*sched).tasks[i].parent_pid == parent_pid
                {
                    if let TaskState::Dead(code) = (*sched).tasks[i].state {
                        crate::kernel::scheduler::finish_killed(i);
                        (*sched).tasks[i].state   = TaskState::Empty;
                        (*sched).tasks[i].pid     = 0;
                        (*sched).tasks[i].parent_pid = 0;
                        return code;
                    }
                    // Child exists but still alive — fall through to block.
                    let ctx_opt = core::ptr::replace(syscall_ctx(), None);
                    if let Some(ctx) = ctx_opt {
                        crate::kernel::scheduler::wait_for_pid(parent_idx, target_pid, ctx);
                        // ^^^ diverges — resumes in ring-3 when child dies
                    }
                    return -6; // EAGAIN (only if context was not available)
                }
            }
            -3 // EACCES — no such child of this process
        }
    }

    fn brk_program(&mut self, new_end: u64) -> i64 {
        unsafe {
            use crate::kernel::scheduler::SCHED;
            use crate::kernel::paging_allocator as pa;

            use crate::kernel::scheduler::FIXED_END;
            const PAGE_SIZE: u64 = 4096;

            let sched   = &raw mut SCHED;
            let idx     = current_proc();
            let cr3     = (*sched).tasks[idx].cr3;
            let cur_end = (*sched).tasks[idx].heap_end;

            // brk(0) — query current break.
            if new_end == 0 {
                return cur_end as i64;
            }
            // Refuse to shrink below heap base or to move backwards (keep it simple).
            if new_end > FIXED_END || new_end <= cur_end {
                return cur_end as i64;
            }

            // Map new pages from cur_end up to new_end.
            let first_page = (cur_end + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
            let last_page  = (new_end + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
            if last_page > first_page {
                let npages = ((last_page - first_page) / PAGE_SIZE) as usize;
                if !crate::kernel::proc::limits::may_take(idx, npages) { return cur_end as i64; }
                if pa::map_user_region_in(cr3, first_page, npages, true, false).is_err() {
                    return -4; // ENOMEM
                }
            }

            (*sched).tasks[idx].heap_end = new_end;
            new_end as i64
        }
    }

    fn mmap_anon(&mut self, _hint: u64, len: u64) -> i64 {
        unsafe { crate::kernel::proc::vm::map_anonymous(len) }
    }

    fn munmap_impl(&mut self, addr: u64, len: u64) -> i64 {
        unsafe { crate::kernel::proc::vm::unmap(addr, len) }
    }

    fn kill_pid_sig(&mut self, pid: u64, signum: u8) -> i64 {
        if !crate::kernel::scheduler::may_signal_pid(pid as crate::kernel::scheduler::Pid) { return -1; } // EPERM
        let ok = unsafe { crate::kernel::scheduler::send_signal(pid as crate::kernel::scheduler::Pid, signum) };
        unsafe { stop_if_killed(); }
        if ok { 0 } else { -3 }
    }

    fn getppid_impl(&mut self) -> i64 {
        unsafe {
            let sched = &raw const crate::kernel::scheduler::SCHED;
            let idx   = current_proc();
            (*sched).tasks[idx].parent_pid as i64
        }
    }

    fn getpgid_impl(&mut self, pid: u32) -> i64 {
        unsafe {
            let sched = &raw const crate::kernel::scheduler::SCHED;
            let idx   = current_proc();
            // pid == 0 means calling process
            let target = if pid == 0 {
                idx
            } else {
                let mut found = idx;
                for i in crate::kernel::scheduler::slots() {
                    if (*sched).tasks[i].pid == pid as crate::kernel::scheduler::Pid { found = i; break; }
                }
                found
            };
            let task = &(*sched).tasks[target];
            task.pgid as i64
        }
    }

    fn setpgid_impl(&mut self, pid: u32, pgid: u32) -> i64 {
        unsafe {
            let sched = &raw mut crate::kernel::scheduler::SCHED;
            let cur_idx = current_proc();
            let cur_pid = (*sched).tasks[cur_idx].pid;
            let target_pid = if pid == 0 { cur_pid as u32 } else { pid };
            let new_pgid   = if pgid == 0 { target_pid as crate::kernel::scheduler::Pid } else { pgid as crate::kernel::scheduler::Pid };
            for i in crate::kernel::scheduler::slots() {
                if (*sched).tasks[i].pid == target_pid as crate::kernel::scheduler::Pid {
                    (*sched).tasks[i].pgid = new_pgid;
                    return 0;
                }
            }
            -3 // ESRCH
        }
    }

    fn setsid_impl(&mut self) -> i64 { crate::kernel::scheduler::new_session() }

    fn getpgrp_impl(&mut self) -> i64 {
        self.getpgid_impl(0)
    }

    fn arch_prctl_impl(&mut self, code: u64, addr: u64) -> i64 {
        use crate::kernel::scheduler::SCHED;
        use crate::kernel::user_mode::set_segment_bases;
        unsafe {
            let task = &raw mut (*(&raw mut SCHED)).tasks[current_task()];
            let slot = match code {
                0x1001 | 0x1004 => &raw mut (*task).gs_base,
                0x1002 | 0x1003 => &raw mut (*task).fs_base,
                _ => return -22, // EINVAL
            };
            if code >= 0x1003 {
                return super::linux::put(addr, *slot).err().unwrap_or(0);
            }
            if addr >= 1 << 47 { return -1; } // EPERM
            *slot = addr;
            set_segment_bases((*task).fs_base, (*task).gs_base);
        }
        0
    }

    fn uname_impl(&mut self, buf_ptr: u64) -> i64 { uname(buf_ptr, false) }

    fn clock_gettime_impl(&mut self, clk_id: u64, tp_ptr: u64) -> i64 {
        if !fillable(tp_ptr, 16) { return EFAULT; }
        // Since boot. Videos keep in step with their sound by this clock.
        let now = crate::kernel::timer::nanos();
        let ticks = now / 10_000_000;
        // CLOCK_REALTIME (0) and CLOCK_REALTIME_COARSE (5) are wall-clock
        // time: the RTC, read once, plus the ticks since then. Everything
        // else is monotonic time since boot.
        let base = if clk_id == 0 || clk_id == 5 { realtime_base(ticks) } else { 0 };
        let secs  = base + now / 1_000_000_000;
        let nsecs = now % 1_000_000_000;
        unsafe {
            core::ptr::write_unaligned(tp_ptr as *mut u64, secs);
            core::ptr::write_unaligned((tp_ptr + 8) as *mut u64, nsecs);
        }
        0
    }

    fn flock_impl(&mut self, fd: i32, op: u32) -> i64 { unsafe { super::linux::flock(fd, op) } }

    fn fcntl_impl(&mut self, fd: i32, cmd: u64, arg: u64) -> i64 {
        // F_GETFL=3 → return O_RDWR (2); F_SETFL=4 → return 0; others → 0.
        match cmd {
            1 => { // F_DUPFD: dup fd to first available ≥ arg
                unsafe {
                    use crate::kernel::scheduler::SCHED;
                    let sched = &raw mut SCHED;
                    let idx   = current_proc();
                    let table = &mut (*sched).tasks[idx].fd_table;
                    let src = fd as usize;
                    if src >= crate::kernel::fs::ramfs::MAX_FD { return -9; }
                    let entry = match table.entries[src] { Some(e) => e, None => return -9 };
                    let start = arg as usize;
                    for new_fd in start..crate::kernel::fs::ramfs::MAX_FD {
                        if table.entries[new_fd].is_none() {
                            entry.addref();
                            table.entries[new_fd] = Some(crate::kernel::fs::ramfs::FdEntry { cloexec: false, ..entry });
                            return new_fd as i64;
                        }
                    }
                    -24 // EMFILE
                }
            }
            2 => { // F_GETFD: return close-on-exec flag (always 0)
                0
            }
            3 => { // F_GETFL: O_RDWR, plus O_NONBLOCK on a non-blocking pipe
                let nonblock = pipe_raw_fd(fd).is_some_and(|p| unsafe { crate::kernel::pipe::is_nonblock(p) });
                if nonblock { 2 | O_NONBLOCK } else { 2 }
            }
            4 => { // F_SETFL: only O_NONBLOCK on pipes has an effect
                if let Some(p) = pipe_raw_fd(fd) {
                    unsafe { crate::kernel::pipe::set_nonblock(p, arg as i64 & O_NONBLOCK != 0); }
                }
                0
            }
            _ => 0,
        }
    }

    // ── Socket syscalls ────────────────────────────────────────────────────

    fn socket_impl(&mut self, domain: u32, type_: u32, proto: u32) -> i64 {
        descriptor(unsafe { crate::kernel::net::socket::sys_socket(domain, type_, proto) })
    }

    unsafe fn bind_impl(&mut self, sfd: u64, addr_ptr: u64, addr_len: usize) -> i64 {
        let mut addr = [0u8; 16];
        if addr_len < 8 || !crate::kernel::paging_allocator::user_can_access(addr_ptr, 8) { return -22; }
        unsafe { core::ptr::copy_nonoverlapping(addr_ptr as *const u8, addr.as_mut_ptr(), 8); }
        unsafe { crate::kernel::net::socket::sys_bind(raw_socket(sfd), addr.as_ptr(), addr.len()) }
    }

    unsafe fn connect_impl(&mut self, sfd: u64, addr_ptr: u64, addr_len: usize) -> i64 {
        if !usable(addr_ptr, addr_len as u64) { return EFAULT; }
        unsafe { crate::kernel::net::socket::sys_connect(raw_socket(sfd), addr_ptr as *const u8, addr_len) }
    }

    fn listen_impl(&mut self, sfd: u64, backlog: i32) -> i64 {
        unsafe { crate::kernel::net::socket::sys_listen(raw_socket(sfd), backlog) }
    }

    fn accept_impl(&mut self, sfd: u64) -> i64 {
        descriptor(unsafe { crate::kernel::net::socket::sys_accept(raw_socket(sfd)) })
    }

    unsafe fn send_impl(&mut self, sfd: u64, buf_ptr: u64, len: usize, flags: u32) -> i64 {
        if !usable(buf_ptr, len as u64) { return EFAULT; }
        unsafe { crate::kernel::net::socket::sys_send(raw_socket(sfd), buf_ptr as *const u8, len, flags) }
    }

    unsafe fn recv_impl(&mut self, sfd: u64, buf_ptr: u64, len: usize, flags: u32) -> i64 {
        if !fillable(buf_ptr, len as u64) { return EFAULT; }
        unsafe { crate::kernel::net::socket::sys_recv(raw_socket(sfd), buf_ptr as *mut u8, len, flags) }
    }

    fn close_socket_impl(&mut self, sfd: u64) -> i64 {
        if raw_socket(sfd) < 0 { -9 } else { self.fs_close(sfd as i32) }
    }

    unsafe fn sendto_impl(&mut self, sfd: u64, buf_ptr: u64, len: usize, flags: u32,
                          addr_ptr: u64, addr_len: usize) -> i64 {
        if !usable(buf_ptr, len as u64) || !usable(addr_ptr, addr_len as u64) { return EFAULT; }
        unsafe { crate::kernel::net::socket::sys_sendto(
            raw_socket(sfd), buf_ptr as *const u8, len, flags,
            addr_ptr as *const u8, addr_len,
        )}
    }

    unsafe fn recvfrom_impl(&mut self, sfd: u64, buf_ptr: u64, len: usize, flags: u32,
                            addr_ptr: u64, addr_len_ptr: u64) -> i64 {
        let address_ok = (addr_ptr == 0 || fillable(addr_ptr, 16)) && (addr_len_ptr == 0 || fillable(addr_len_ptr, 4));
        if !fillable(buf_ptr, len as u64) || !address_ok { return EFAULT; }
        unsafe { crate::kernel::net::socket::sys_recvfrom(
            raw_socket(sfd), buf_ptr as *mut u8, len, flags,
            addr_ptr as *mut u8, addr_len_ptr as *mut u32,
        )}
    }

    fn getdents64_impl(&mut self, fd: i32, buf: &mut [u8]) -> i64 {
        // struct linux_dirent64: d_ino(8) d_off(8) d_reclen(2) d_type(1) d_name(n+1)
        // d_type: 4=DT_DIR, 8=DT_REG, 0=DT_UNKNOWN

        unsafe {
            use crate::kernel::scheduler::SCHED;
            use crate::kernel::fs::ramfs::FdBackend;

            if fd < 0 || fd as usize >= crate::kernel::fs::ramfs::MAX_FD { return -9; }
            let sched = &raw mut SCHED;
            let idx = current_proc();
            let entry = match (&(&(*sched).tasks[idx].fd_table).entries)[fd as usize] {
                None => return -9,
                Some(e) => e,
            };

            if !matches!(entry.backend, FdBackend::Dir) { return -20; } // ENOTDIR

            let mut buf_pos = 0usize;
            loop {
                let Some((next, name, ino, kind)) = super::files::next_entry(&entry) else { break };
                // dirent64 size: 8+8+2+1 = 19 + name + NUL, rounded up to 8
                let reclen = (19 + name.len() + 1).next_multiple_of(8);
                if buf_pos + reclen > buf.len() {
                    if buf_pos == 0 { return -22; } // EINVAL: no room for even one
                    break;
                }
                let record = &mut buf[buf_pos..buf_pos + reclen];
                record.fill(0);
                record[..8].copy_from_slice(&(ino as u64).to_le_bytes());
                record[8..16].copy_from_slice(&(next as u64).to_le_bytes());
                record[16..18].copy_from_slice(&(reclen as u16).to_le_bytes());
                record[18] = kind;
                record[19..19 + name.len()].copy_from_slice(name);
                buf_pos += reclen;
                entry.set_offset(next);
            }

            buf_pos as i64
        }
    }

    fn readdir_impl(&mut self, path: &[u8], buf: &mut [u8]) -> i64 {
        let path_str = match core::str::from_utf8(path) {
            Ok(s)  => s,
            Err(_) => return -22, // EINVAL
        };
        let path_str = &match crate::kernel::vfs::locate(path_str, true) { Ok(p) => p, Err(e) => return e };
        if let Err(e) = permissions::may(path_str, permissions::R) { return e; }
        crate::kernel::vfs::vfs_readdir(path_str, buf)
    }

    fn mkdir_impl(&mut self, path: &[u8]) -> i64 {
        let path_str = match core::str::from_utf8(path) {
            Ok(s)  => s,
            Err(_) => return -22,
        };
        let path_str = &match crate::kernel::vfs::locate(path_str, false) { Ok(p) => p, Err(e) => return e };
        unsafe { crate::kernel::vfs::vfs_mkdir(path_str) }
    }

    fn chdir_impl(&mut self, path: &[u8]) -> i64 {
        let path_str = match core::str::from_utf8(path) {
            Ok(s)  => s,
            Err(_) => return -22,
        };
        let path_str = &match crate::kernel::vfs::locate(path_str, true) { Ok(p) => p, Err(e) => return e };
        unsafe { crate::kernel::vfs::vfs_chdir(path_str) }
    }

    fn getcwd_impl(&mut self, buf: &mut [u8]) -> i64 {
        unsafe {
            let sched = &raw const crate::kernel::scheduler::SCHED;
            let idx   = current_proc();
            let task  = &(*sched).tasks[idx];
            // As on Linux: NUL-terminated, and the length counts the NUL.
            let cwd   = crate::kernel::proc::container::seen(&task.cwd[..task.cwd_len]);
            let len   = cwd.len();
            if len + 1 > buf.len() { return -34; } // ERANGE
            buf[..len].copy_from_slice(&cwd);
            buf[len] = 0;
            (len + 1) as i64
        }
    }

    fn stat_impl(&mut self, path: &[u8], buf_ptr: u64) -> i64 {
        let path_str = match core::str::from_utf8(path) {
            Ok(s)  => s,
            Err(_) => return -22,
        };
        let path_str = &match crate::kernel::vfs::locate(path_str, true) { Ok(p) => p, Err(e) => return e };
        unsafe {
            // Written at the end, as the program's address can be a crooked one.
            let mut stat = crate::kernel::vfs::LinuxStat::zeroed();
            let out = &raw mut stat;
            let r = crate::kernel::vfs::vfs_stat_linux(path_str, out);
            if r == 0 && crate::kernel::kobj::is_bound(path_str.as_bytes()) {
                (*out).st_mode = crate::kernel::kobj::S_IFSOCK | (*out).st_mode & 0o7777;
            }
            if r == 0 { (buf_ptr as *mut crate::kernel::vfs::LinuxStat).write_unaligned(stat); }
            r
        }
    }

    fn lseek_impl(&mut self, fd: i32, offset: i64, whence: u32) -> i64 {
        unsafe {
            use crate::kernel::scheduler::SCHED;
            use crate::kernel::fs::ramfs::FdBackend;

            if fd < 0 || fd as usize >= crate::kernel::fs::ramfs::MAX_FD { return -9; }
            let sched = &raw mut SCHED;
            let idx   = current_proc();
            let entry = match (&(&(*sched).tasks[idx].fd_table).entries)[fd as usize] {
                None if fd < 3 => return -29, // the terminal: ESPIPE
                None    => return -9, // EBADF
                Some(e) => e,
            };
            match entry.backend {
                FdBackend::Fat16 => {
                    // fat::seek(raw_fd, offset, whence) → new position or negative
                    let new_pos = crate::kernel::fat::file_seek(entry.raw_fd, offset, whence);
                    new_pos
                }
                FdBackend::Ext2 => crate::kernel::ext2::seek(entry.raw_fd, offset, whence),
                FdBackend::Object => crate::kernel::kobj::seek(entry.raw_fd, offset, whence),
                FdBackend::Dir => super::files::seek_dir(&entry, offset, whence),
                FdBackend::RamFS => {
                    if let Some(fs) = crate::kernel::fs::ramfs::RAMFS.get() {
                        let inode = &fs.inodes[entry.inode_idx];
                        let size = inode.data.len() as i64;
                        let cur  = entry.offset() as i64;
                        let new_off = match whence {
                            0 => offset,          // SEEK_SET
                            1 => cur + offset,    // SEEK_CUR
                            2 => size + offset,   // SEEK_END
                            _ => return -22,
                        };
                        if new_off < 0 { return -22; }
                        entry.set_offset(new_off as usize);
                        new_off
                    } else { -9 }
                }
                _ => -29, // ESPIPE (pipes, ttys, sockets)
            }
        }
    }

    fn readv_impl(&mut self, fd: i32, iov_ptr: u64, iovcnt: u32) -> i64 {
        if iovcnt > 1024 { return -22; } // EINVAL
        if !usable(iov_ptr, iovcnt as u64 * 16) { return EFAULT; }
        let mut total: i64 = 0;
        for i in 0..iovcnt as u64 {
            let iov_entry = iov_ptr + i * 16;
            let base = unsafe { core::ptr::read_unaligned(iov_entry as *const u64) };
            let len  = unsafe { core::ptr::read_unaligned((iov_entry + 8) as *const u64) };
            if len == 0 { continue; }
            if !fillable(base, len) { return if total > 0 { total } else { EFAULT }; }
            let buf = unsafe { super::syscall_core::user_bytes_mut(base, len as usize) };
            // Wait only before the first byte: a wait restarts the whole call.
            let r = if total == 0 { self.fs_read(fd, buf) } else { self.read_now(fd, buf) };
            if r < 0 { return if total > 0 { total } else { r }; }
            total += r;
            if r < len as i64 { break; }
        }
        total
    }

    fn writev_impl(&mut self, fd: i32, iov_ptr: u64, iovcnt: u32) -> i64 {
        if iovcnt > 1024 { return -22; } // EINVAL
        if !usable(iov_ptr, iovcnt as u64 * 16) { return EFAULT; }
        let mut pieces = alloc::vec::Vec::new();
        for i in 0..iovcnt as u64 {
            let [base, len] = unsafe { core::ptr::read_unaligned((iov_ptr + i * 16) as *const [u64; 2]) };
            if len == 0 { continue; }
            if !usable(base, len) { if pieces.is_empty() { return EFAULT; } else { break; } }
            pieces.push(unsafe { super::syscall_core::user_data(base, len as usize) });
        }
        if pieces.is_empty() { return 0; }
        let r = self.write_pieces(fd, &pieces);
        // Like write(2): stdout/stderr go to the console unless redirected.
        if (fd == 1 || fd == 2) && r == crate::kernel::fs::EBADF {
            for p in &pieces { self.write_console(p); }
            return pieces.iter().map(|p| p.len() as i64).sum();
        }
        r
    }

    fn access_impl(&mut self, path: &[u8], _mode: u32) -> i64 {
        // Just check existence via stat
        let path_str = match core::str::from_utf8(path) {
            Ok(s) => s,
            Err(_) => return -22,
        };
        let path_str = &match crate::kernel::vfs::locate(path_str, true) { Ok(p) => p, Err(e) => return e };
        let mut dummy = crate::kernel::vfs::LinuxStat::zeroed();
        unsafe { crate::kernel::vfs::vfs_stat_linux(path_str, &mut dummy) }
    }

    fn dup_impl(&mut self, fd: i32) -> i64 {
        unsafe {
            use crate::kernel::scheduler::SCHED;
            use crate::kernel::fs::ramfs::{FdEntry, MAX_FD};
            if fd < 0 || fd as usize >= MAX_FD { return -9; }
            let sched = &raw mut SCHED;
            let idx = current_proc();
            let entry = match (&(&(*sched).tasks[idx].fd_table).entries)[fd as usize] {
                None if fd < 3 => FdEntry::new(crate::kernel::fs::ramfs::FdBackend::DevTty, 0, true),
                None => return -9,
                Some(e) => e,
            };
            // Lowest unused fd. An empty slot among the first three isn't: it is
            // the terminal.
            for new_fd in 3..MAX_FD {
                if (&(&(*sched).tasks[idx].fd_table).entries)[new_fd].is_none() {
                    entry.addref();
                    (&mut (&mut (*sched).tasks[idx].fd_table).entries)[new_fd] = Some(FdEntry { cloexec: false, ..entry });
                    return new_fd as i64;
                }
            }
            -24 // EMFILE
        }
    }

    fn ftruncate_impl(&mut self, fd: i32, length: u64) -> i64 {
        // Same operation as the fd-based truncate (RamFS and ext2).
        self.truncate_impl(fd, length)
    }

    fn readlink_impl(&mut self, path: &[u8], buf_ptr: u64, size: u64) -> i64 {
        super::files::read_link(None, path, buf_ptr, size)
    }

    fn lstat_impl(&mut self, path: &[u8], buf_ptr: u64) -> i64 {
        super::files::stat_at(None, path, buf_ptr, false)
    }

    fn fsync_impl(&mut self, _fd: i32) -> i64 { self.sync_impl() }
    fn fdatasync_impl(&mut self, _fd: i32) -> i64 { if unsafe { crate::kernel::ext2::sync_data() } { 0 } else { crate::kernel::fs::EIO } }
    fn sync_impl(&mut self) -> i64 {
        if unsafe { crate::kernel::ext2::sync() } { 0 } else { crate::kernel::fs::EIO }
    }

    fn rmdir_impl(&mut self, path: &[u8]) -> i64 {
        let Ok(name) = core::str::from_utf8(path) else { return -22 };
        let name = &match crate::kernel::vfs::locate(name, false) { Ok(p) => p, Err(e) => return e };
        if matches!(crate::kernel::vfs::resolve(name), crate::kernel::vfs::Resolved::Fat16 { .. }) {
            // The FAT driver removes empty directories like files.
            return self.unlink_impl(path);
        }
        if let Err(e) = permissions::may_remove(name) { return e; }
        match crate::kernel::fs::rootfs::remove_dir(name) { Ok(()) => 0, Err(e) => e }
    }

    fn fchdir_impl(&mut self, fd: i32) -> i64 {
        match super::files::directory(fd) {
            Ok(path) => unsafe { crate::kernel::vfs::vfs_chdir(&path) },
            Err(e)   => e,
        }
    }

    fn getrlimit_impl(&mut self, resource: u32, rlim_ptr: u64) -> i64 {
        // struct rlimit { rlim_cur: u64, rlim_max: u64 } = 16 bytes
        if rlim_ptr == 0 { return -22; }
        if !fillable(rlim_ptr, 16) { return EFAULT; }
        const RLIM_INF: u64 = u64::MAX;
        let limit = match resource {
            3 => crate::kernel::scheduler::USER_STACK_SIZE,      // RLIMIT_STACK
            7 => crate::kernel::fs::ramfs::MAX_FD as u64, // RLIMIT_NOFILE
            _ => RLIM_INF,
        };
        unsafe {
            core::ptr::write_unaligned(rlim_ptr as *mut u64, limit);
            core::ptr::write_unaligned((rlim_ptr + 8) as *mut u64, limit);
        }
        0
    }

    fn prlimit64_impl(&mut self, _pid: u32, resource: u32, _new_ptr: u64, old_ptr: u64) -> i64 {
        // Setting one is accepted, but changes nothing.
        if old_ptr == 0 { return 0; }
        if !unsafe { crate::kernel::paging_allocator::user_can_write(old_ptr, 16) } { return -14; }
        self.getrlimit_impl(resource, old_ptr)
    }

    fn getrusage_impl(&mut self, who: i32, buf_ptr: u64) -> i64 {
        use crate::kernel::{procfs::in_ticks, scheduler::SCHED, smp::current_task};
        let tasks = unsafe { &(*(&raw const SCHED)).tasks };
        usage(buf_ptr, in_ticks(match who {
            0  => tasks[current_proc()].cycles,
            -1 => tasks[current_proc()].children_cycles,
            1  => tasks[current_task()].cycles,
            _  => return -22,
        }))
    }

    fn sysinfo_impl(&mut self, buf_ptr: u64) -> i64 {
        // struct sysinfo (Linux) = 112 bytes
        if buf_ptr == 0 { return -22; }
        if !fillable(buf_ptr, 112) { return EFAULT; }
        unsafe {
            let (total, free) = crate::kernel::proc::limits::seen();
            core::ptr::write_bytes(buf_ptr as *mut u8, 0, 112);
            let (load, processes) = crate::kernel::procfs::load_and_count();
            // Seconds since the start, load, memory in all and unused.
            let numbers = [crate::kernel::timer::get_ticks() / 100, load[0], load[1], load[2], total, free];
            core::ptr::write_unaligned(buf_ptr as *mut [u64; 6], numbers);
            core::ptr::write_unaligned((buf_ptr + 80) as *mut u16, processes as u16);
            core::ptr::write_unaligned((buf_ptr + 104) as *mut u32, 1); // mem_unit
        }
        0
    }

    fn pread64_impl(&mut self, fd: i32, buf_ptr: u64, count: u64, offset: i64) -> i64 {
        // Save position, seek, read, restore
        let saved = self.lseek_impl(fd, 0, 1); // SEEK_CUR
        if saved < 0 { return saved; }
        let r = self.lseek_impl(fd, offset, 0); // SEEK_SET
        if r < 0 { return r; }
        let buf = unsafe { super::syscall_core::user_bytes_mut(buf_ptr, count as usize) };
        let n = self.fs_read(fd, buf);
        let _ = self.lseek_impl(fd, saved, 0); // restore
        n
    }

    fn pwrite64_impl(&mut self, fd: i32, buf_ptr: u64, count: u64, offset: i64) -> i64 {
        let saved = self.lseek_impl(fd, 0, 1);
        if saved < 0 { return saved; }
        let r = self.lseek_impl(fd, offset, 0);
        if r < 0 { return r; }
        let buf = unsafe { super::syscall_core::user_data(buf_ptr, count as usize) };
        let n = self.fs_write_file(fd, buf);
        let _ = self.lseek_impl(fd, saved, 0);
        n
    }

    fn fstat_impl(&mut self, fd: i32, buf_ptr: u64) -> i64 {
        unsafe {
            use crate::kernel::scheduler::SCHED;
            use crate::kernel::fs::ramfs::FdBackend;
            use crate::kernel::vfs::{LinuxStat, S_IFIFO};

            if fd < 0 || fd as usize >= crate::kernel::fs::ramfs::MAX_FD { return -9; }
            let sched = &raw const SCHED;
            let idx   = current_proc();
            let entry = match (&(&(*sched).tasks[idx].fd_table).entries)[fd as usize] {
                None if fd < 3 => crate::kernel::fs::ramfs::FdEntry::new(FdBackend::DevTty, 0, true),
                None    => return -9,
                Some(e) => e,
            };
            let mut stat = LinuxStat::zeroed();
            let out = &raw mut stat;
            let r = match entry.backend {
                FdBackend::DevNull | FdBackend::DevZero | FdBackend::DevRandom | FdBackend::DevTty => {
                    *out = LinuxStat::fill_chardev(fd as u64 + 1);
                    0
                }
                FdBackend::Fat16 => {
                    let size = crate::kernel::fat::file_size(entry.raw_fd) as u64;
                    *out = LinuxStat::open_fat(size, entry.inode_idx as u64);
                    0
                }
                FdBackend::RamFS => {
                    let Some(fs) = crate::kernel::fs::ramfs::RAMFS.get() else { return -5 };
                    let size = fs.inodes[entry.inode_idx].data.len() as u64;
                    *out = LinuxStat::open_ramfs(size, &fs.path_of(entry.inode_idx));
                    0
                }
                FdBackend::Pipe => {
                    (*out).st_mode = S_IFIFO | 0o666;
                    (*out).st_ino  = 500 + fd as u64;
                    0
                }
                FdBackend::Ext2 => {
                    match crate::kernel::ext2::fstat(entry.raw_fd) {
                        Some(st) => { *out = LinuxStat::from_ext2(&st); 0 }
                        None     => -5, // EIO
                    }
                }
                FdBackend::Dir => {
                    // The same as by its name: programs compare the two before they remove a folder.
                    *out = super::files::stat(entry.dir_path()).unwrap_or(LinuxStat::fill_dir(600 + fd as u64));
                    0
                }
                FdBackend::Internet => {
                    *out = LinuxStat::fill_file(0, entry.raw_fd as u64);
                    (*out).st_dev  = 7;
                    (*out).st_mode = 0o140777; // a socket
                    0
                }
                FdBackend::Object if let Some((n, master)) = crate::kernel::kobj::pty(entry.raw_fd) => {
                    *out = LinuxStat::terminal((!master).then_some(n));
                    0
                }
                FdBackend::Object => {
                    let (mode, size) = crate::kernel::kobj::mode_and_size(entry.raw_fd);
                    *out = LinuxStat::fill_file(size, entry.raw_fd as u64 + 1);
                    (*out).st_dev  = 6;
                    (*out).st_mode = mode;
                    0
                }
            };
            if r == 0 { (buf_ptr as *mut LinuxStat).write_unaligned(stat); }
            r
        }
    }

    fn poll_impl(&mut self, fds_ptr: u64, nfds: u64, timeout_ms: i64) -> i64 {
        use crate::kernel::fs::ramfs::{FdBackend, MAX_FD};
        use crate::kernel::scheduler::SCHED;
        use super::syscall_core::TIMER_HZ;

        #[repr(C)]
        struct PollFd { fd: i32, events: i16, revents: i16 }
        const POLLIN:  i16 = 0x0001;
        const POLLOUT: i16 = 0x0004;
        const POLLHUP: i16 = 0x0010;

        let n = nfds as usize;
        if n == 0 { return 0; }
        if n > 64 || fds_ptr < 0x1000 || fds_ptr % align_of::<PollFd>() as u64 != 0 { return -22; } // EINVAL
        if !fillable(fds_ptr, nfds * size_of::<PollFd>() as u64) { return EFAULT; }

        let fds = unsafe {
            core::slice::from_raw_parts_mut(fds_ptr as *mut PollFd, n)
        };

        let mut ready = 0i64;
        unsafe {
            let sched = &raw const SCHED;
            let task  = &(*sched).tasks[current_proc()];

            for pfd in fds.iter_mut() {
                pfd.revents = 0;
                let fd = pfd.fd;
                if fd < 0 { continue; }

                if fd as usize >= MAX_FD { continue; }

                let entry = match task.fd_table.entries[fd as usize] {
                    None    => { pfd.revents = POLLHUP; ready += 1; continue; }
                    Some(e) => e,
                };

                match entry.backend {
                    FdBackend::DevTty => {
                        if (pfd.events & POLLIN) != 0
                            && crate::kernel::stdin::is_ready()
                        {
                            pfd.revents |= POLLIN;
                        }
                        if (pfd.events & POLLOUT) != 0 { pfd.revents |= POLLOUT; }
                    }
                    FdBackend::DevNull | FdBackend::DevZero | FdBackend::DevRandom => {
                        if (pfd.events & POLLIN)  != 0 { pfd.revents |= POLLIN; }
                        if (pfd.events & POLLOUT) != 0 { pfd.revents |= POLLOUT; }
                    }
                    FdBackend::Pipe => {
                        if entry.writable {
                            if (pfd.events & POLLOUT) != 0 { pfd.revents |= POLLOUT; }
                        } else {
                            if (pfd.events & POLLIN) != 0
                                && crate::kernel::pipe::read_ready(entry.raw_fd)
                            {
                                pfd.revents |= POLLIN;
                            }
                        }
                    }
                    FdBackend::Object | FdBackend::Internet => {
                        use crate::kernel::kobj::{readiness, Source};
                        let bits = readiness(Source::of(&entry)).bits as i16;
                        pfd.revents = bits & (pfd.events | POLLHUP | 0x8);
                    }
                    FdBackend::RamFS | FdBackend::Fat16 | FdBackend::Ext2 | FdBackend::Dir => {
                        if (pfd.events & POLLIN)  != 0 { pfd.revents |= POLLIN; }
                        if (pfd.events & POLLOUT) != 0 { pfd.revents |= POLLOUT; }
                    }
                }
                if pfd.revents != 0 { ready += 1; }
            }
        }

        if ready > 0 || timeout_ms == 0 {
            return ready;
        }

        // Nothing ready — sleep then return 0 (user retries poll).
        let ms = if timeout_ms < 0 {
            20  // yield so other tasks can produce data
        } else { timeout_ms as u64 };
        self.sleep_for(ms * 1_000_000);
        0  // reached only in busy-wait fallback
    }

    // ── select() ──────────────────────────────────────────────────────────────
    // fd_set is 128 bytes (1024 bits). We look at the first 64 file descriptors.
    // Input fd_sets are snapshotted, cleared, then repopulated with ready fds.
    fn select_impl(&mut self, nfds: u64, read_ptr: u64, write_ptr: u64,
                   _except_ptr: u64, timeout_ptr: u64) -> i64 {
        use crate::kernel::fs::ramfs::{FdBackend, MAX_FD};
        use crate::kernel::scheduler::SCHED;
        use crate::kernel::syscall_core::TIMER_HZ;

        if nfds > 1024 { return -22; } // EINVAL
        // Those below 0x1000 count as none.
        let sets_ok = [read_ptr, write_ptr].iter().all(|&set| set < 0x1000 || fillable(set, FD_SET));
        if !sets_ok || timeout_ptr >= 0x1000 && !usable(timeout_ptr, 16) { return EFAULT; }

        // Parse struct timeval { tv_sec: i64, tv_usec: i64 }
        let timeout_ms: i64 = if timeout_ptr == 0 {
            -1 // NULL → block
        } else if timeout_ptr < 0x1000 {
            return -22;
        } else {
            unsafe {
                if !usable(timeout_ptr, 16) { return EFAULT; }
                let [secs, micros] = core::ptr::read_unaligned(timeout_ptr as *const [i64; 2]);
                secs.saturating_mul(1000).saturating_add(micros / 1000).max(0)
            }
        };

        let n = nfds.min(64) as usize;

        // Snapshot input fd_set bits (two u64 words cover fds 0-127).
        let snap_read  = read_from_fdset(read_ptr,  n);
        let snap_write = read_from_fdset(write_ptr, n);

        // Clear output sets — select replaces them with only the ready fds.
        clear_fdset(read_ptr);
        clear_fdset(write_ptr);

        let mut ready = 0i64;

        for fd in 0..n {
            let word = fd / 64;
            let bit  = fd % 64;
            if word >= 2 { break; }

            // Check readability.
            if (snap_read[word] >> bit) & 1 != 0 {
                let r = fd_read_ready(fd);
                if r {
                    set_fdset_bit(read_ptr, fd);
                    ready += 1;
                }
            }
            // Check writability (files / tty / sockets always writable).
            if (snap_write[word] >> bit) & 1 != 0 {
                set_fdset_bit(write_ptr, fd);
                ready += 1;
            }
        }

        if ready > 0 || timeout_ms == 0 {
            return ready;
        }

        // Nothing ready — yield (sleep one tick) and return 0; caller retries.
        let ms = if timeout_ms < 0 {
            20
        } else { timeout_ms as u64 };
        self.sleep_for(ms * 1_000_000);
        0
    }

    fn dup2_impl(&mut self, old_fd: i32, new_fd: i32) -> i64 {
        unsafe {
            let sched = &raw mut crate::kernel::scheduler::SCHED;
            let idx   = current_proc();
            (*sched).tasks[idx].fd_table.dup2((*sched).tasks[idx].pid, old_fd, new_fd)
        }
    }

    fn ioctl_impl(&mut self, fd: i32, request: u64, arg: u64) -> i64 {
        match super::linux::entry(fd) {
            Ok(e) if e.backend == crate::kernel::fs::ramfs::FdBackend::DevTty => unsafe { crate::kernel::tty::ioctl(fd, request, arg) },
            Ok(_)  => unsafe { super::linux::ioctl(fd, request as u32, arg) }.unwrap_or(-25),
            Err(e) => e,
        }
    }

    fn chmod_impl(&mut self, path: &[u8], mode: u16) -> i64 {
        let path_str = match core::str::from_utf8(path) {
            Ok(s)  => s,
            Err(_) => return -22,
        };
        match crate::kernel::vfs::locate(path_str, true) { Ok(p) => Self::chmod_at(&p, mode), Err(e) => e }
    }

    fn chown_impl(&mut self, path: &[u8], uid: u32, gid: u32) -> i64 {
        let path_str = match core::str::from_utf8(path) {
            Ok(s)  => s,
            Err(_) => return -22,
        };
        match crate::kernel::vfs::locate(path_str, true) { Ok(p) => Self::chown_at(&p, uid, gid), Err(e) => e }
    }

    fn rename_impl(&mut self, old_path: &[u8], new_path: &[u8]) -> i64 {
        let old = match core::str::from_utf8(old_path) { Ok(s) => s, Err(_) => return -22 };
        let new = match core::str::from_utf8(new_path) { Ok(s) => s, Err(_) => return -22 };
        let old = &match crate::kernel::vfs::locate(old, false) { Ok(p) => p, Err(e) => return e };
        let new = &match crate::kernel::vfs::locate(new, false) { Ok(p) => p, Err(e) => return e };
        Self::rename_at(old, new)
    }
    fn unlink_impl(&mut self, path: &[u8]) -> i64 {
        let path_str = match core::str::from_utf8(path) { Ok(s) => s, Err(_) => return -22 };
        let path_str = &match crate::kernel::vfs::locate(path_str, false) { Ok(p) => p, Err(e) => return e };
        let r = Self::unlink_file(path_str);
        if r == 0 { crate::kernel::kobj::on_unlink(path_str); }
        r
    }

    fn truncate_impl(&mut self, fd: i32, length: u64) -> i64 {
        unsafe {
            use crate::kernel::scheduler::SCHED;
            use crate::kernel::fs::ramfs::{FdBackend, RAMFS};

            if fd < 0 || fd as usize >= crate::kernel::fs::ramfs::MAX_FD { return -9; }
            let sched = &raw const SCHED;
            let idx   = current_proc();
            let entry = match (&(&(*sched).tasks[idx].fd_table).entries)[fd as usize] {
                None    => return -9,
                Some(e) => e,
            };
            match entry.backend {
                FdBackend::RamFS => {
                    if !entry.writable { return -22; }
                    if let Some(fs) = RAMFS.get() {
                        fs.truncate_by_idx(entry.inode_idx, length as usize)
                    } else { -2 }
                }
                FdBackend::Ext2 => crate::kernel::ext2::truncate(entry.raw_fd, length),
                FdBackend::Object if !entry.writable => -22,
                FdBackend::Object => crate::kernel::kobj::resize(entry.raw_fd, length),
                _ => -38, // ENOTSOCK — not a regular file
            }
        }
    }

    fn getenv_impl(&mut self, key: &[u8], buf: &mut [u8]) -> i64 {
        match crate::kernel::env::get(key) {
            None => -7, // ENOENT
            Some(val) => {
                let n = val.len().min(buf.len());
                buf[..n].copy_from_slice(&val[..n]);
                n as i64
            }
        }
    }

    fn setenv_impl(&mut self, key: &[u8], val: &[u8]) -> i64 {
        if crate::kernel::env::set(key, val) { 0 } else { -1 }
    }

    fn shmget_impl(&mut self, key: u32, size: u64, flags: u32) -> i64 {
        unsafe { crate::kernel::shm::shmget(key, size, flags) }
    }

    fn shmat_impl(&mut self, shmid: u32, _addr_hint: u64) -> i64 {
        unsafe {
            use crate::kernel::scheduler::SCHED;
            let sched = &raw mut SCHED;
            let idx   = current_proc();
            let cr3   = (*sched).tasks[idx].cr3;
            let att   = &raw mut (*sched).tasks[idx].shm_attaches;
            crate::kernel::shm::shmat(shmid, &mut *att, cr3)
        }
    }

    fn shmdt_impl(&mut self, addr: u64) -> i64 {
        unsafe {
            use crate::kernel::scheduler::SCHED;
            let sched = &raw mut SCHED;
            let idx   = current_proc();
            let cr3   = (*sched).tasks[idx].cr3;
            let att   = &raw mut (*sched).tasks[idx].shm_attaches;
            crate::kernel::shm::shmdt(addr, &mut *att, cr3)
        }
    }

    fn sigaction_impl(&mut self, signum: u32, handler: u64, old_ptr: u64) -> i64 {
        use crate::kernel::proc::signals::{Action, set_action};
        if old_ptr != 0 && crate::kernel::syscall_core::validate_user_room(old_ptr, 8).is_err() { return -14; } // EFAULT
        match unsafe { set_action(signum as u64, Action::native(handler)) } {
            Ok(old) => {
                if old_ptr != 0 { unsafe { core::ptr::write_unaligned(old_ptr as *mut u64, old.handler); } }
                0
            }
            Err(e) => e,
        }
    }

    fn sigprocmask_impl(&mut self, how: u32, set_ptr: u64, old_ptr: u64) -> i64 {
        unsafe { crate::kernel::proc::signals::change_mask(how as u64, set_ptr, old_ptr).err().unwrap_or(0) }
    }

    fn alarm_impl(&mut self, seconds: u32) -> i64 {
        use crate::kernel::scheduler::SCHED;
        unsafe {
            let sched = &raw mut SCHED;
            let idx   = current_proc();
            let task  = &raw mut (*sched).tasks[idx];
            let now   = crate::kernel::timer::nanos();

            // Compute remaining seconds on any existing alarm.
            let remaining = if (*task).alarm_deadline > now {
                ((*task).alarm_deadline - now).div_ceil(1_000_000_000)
            } else {
                0
            };

            (*task).alarm_interval = 0;
            if seconds == 0 {
                (*task).alarm_deadline = 0; // cancel alarm
            } else {
                (*task).alarm_deadline = now + seconds as u64 * 1_000_000_000;
                due::at((*task).alarm_deadline);
            }

            remaining as i64
        }
    }

    fn fs_open(&mut self, path: &[u8], flags: u32) -> i64 {
        let path_str = match core::str::from_utf8(path) {
            Ok(s)  => s,
            Err(_) => return -22, // EINVAL
        };
        let path_str = &match crate::kernel::vfs::locate(path_str, true) { Ok(p) => p, Err(e) => return e };
        unsafe { crate::kernel::vfs::vfs_open(path_str, flags) }
    }

    fn fs_close(&mut self, fd: i32) -> i64 {
        // FdTable::close dispatches to the right backend (pipe/FAT16/RamFS/dev).
        unsafe {
            let sched = &raw mut crate::kernel::scheduler::SCHED;
            let idx   = current_proc();
            (*sched).tasks[idx].fd_table.close((*sched).tasks[idx].pid, fd)
        }
    }

    fn fs_read(&mut self, fd: i32, buf: &mut [u8]) -> i64 {
        if let Some(p) = pipe_raw_fd(fd) {
            if !buf.is_empty() && unsafe { crate::kernel::pipe::read_would_block(p) } {
                unsafe { wait_for_change_and_restart_syscall(); }
            }
        }
        let r = self.read_now(fd, buf);
        if let (EAGAIN, Some(id)) = (r, object_id(fd)) {
            let limit = crate::kernel::kobj::pty(id).and_then(|(n, master)| if master { None } else { crate::kernel::pty::read_timeout(n) });
            unsafe { super::linux::wait_for_object(id, limit, 0); }
            // A terminal that was told to wait so long (VTIME) has nothing.
            if limit.is_some() && !crate::kernel::kobj::is_nonblock(id) { return 0; }
        }
        r
    }

    fn fs_write_file(&mut self, fd: i32, buf: &[u8]) -> i64 {
        if buf.is_empty() { self.write_now(fd, buf) } else { self.write_pieces(fd, &[buf]) }
    }

    fn pipe_alloc(&mut self, read_fd_ptr: u64, write_fd_ptr: u64) -> i64 {
        unsafe {
            let (raw_r, raw_w) = match crate::kernel::pipe::alloc() {
                Some(pair) => pair,
                None       => return -6, // EAGAIN: out of raw pipes
            };
            let sched = &raw mut crate::kernel::scheduler::SCHED;
            let idx   = current_proc();
            let fdt   = &raw mut (*sched).tasks[idx].fd_table;
            match (*fdt).open_pipe(raw_r, raw_w) {
                Some((rslot, wslot)) => {
                    core::ptr::write_unaligned(read_fd_ptr  as *mut i32, rslot as i32);
                    core::ptr::write_unaligned(write_fd_ptr as *mut i32, wslot as i32);
                    0
                }
                None => {
                    // No room in FD table; release the raw pipe.
                    crate::kernel::pipe::close(raw_r);
                    crate::kernel::pipe::close(raw_w);
                    -24 // EMFILE
                }
            }
        }
    }

    fn msgq_create(&mut self, id: u32) -> i64 {
        unsafe { crate::kernel::ipc::msgq_create(id) }
    }

    fn msgsnd(&mut self, id: u32, type_id: u32, data: &[u8]) -> i64 {
        unsafe { crate::kernel::ipc::msgsnd(id, type_id, data) }
    }

    fn msgrcv(&mut self, id: u32, msg_out_ptr: u64) -> i64 {
        unsafe {
            let mut msg = crate::kernel::ipc::Message::empty();
            let res = crate::kernel::ipc::msgrcv(id, &mut msg);
            if res == 0 {
                core::ptr::write_unaligned(msg_out_ptr as *mut crate::kernel::ipc::Message, msg);
            }
            res
        }
    }

    fn msgq_destroy(&mut self, id: u32) -> i64 {
        unsafe { crate::kernel::ipc::msgq_destroy(id) }
    }

    /// Blocking receive.  If the queue is empty the task is suspended via the
    /// scheduler (same mechanism as Sleep / Waitpid).  `tick()` will dequeue
    /// the message and wake the task on the next frame that has data.
    fn msgrcv_wait(&mut self, id: u32, msg_out_ptr: u64) -> i64 {
        unsafe {
            // Fast path: queue already has data — dequeue immediately.
            let mut msg = crate::kernel::ipc::Message::empty();
            if crate::kernel::ipc::msgrcv(id, &mut msg) == 0 {
                core::ptr::write_unaligned(msg_out_ptr as *mut crate::kernel::ipc::Message, msg);
                return 0;
            }

            // Slow path: block the task until a message arrives.
            let ctx_opt = core::ptr::replace(
                syscall_ctx(),
                None,
            );
            if let Some(ctx) = ctx_opt {
                // Diverges — control returns to the GUI main loop.
                crate::kernel::scheduler::wait_for_msg(id, msg_out_ptr, ctx);
            }
            // Fallback if no scheduler context (should not happen in normal use).
            -11 // EAGAIN with no scheduler
        }
    }

    fn msgq_len(&mut self, id: u32) -> i64 {
        unsafe { crate::kernel::ipc::msgq_len(id) }
    }

    // ── GUI process syscalls ───────────────────────────────────────────────
    // Headless builds leave these out, so the `ENOSYS` defaults in
    // syscall_core apply.

    #[cfg(feature = "gui")]
    unsafe fn gui_create_impl(&mut self, pid: u64, title: &[u8], w: u32, h: u32) -> i64 {
        if !crate::kernel::accounts::at_desktop() { return -1; } // EPERM
        unsafe { crate::kernel::gui_proc::create_window(pid as u32, title, w, h) }
    }

    #[cfg(feature = "gui")]
    fn gui_destroy_impl(&mut self, pid: u64, win_id: u32) -> i64 {
        unsafe { crate::kernel::gui_proc::destroy_window(pid as u32, win_id) }
    }

    #[cfg(feature = "gui")]
    fn gui_fill_rect_impl(&mut self, pid: u64, win_id: u32,
                          x: u32, y: u32, w: u32, h: u32, color: u32) -> i64 {
        unsafe { crate::kernel::gui_proc::fill_rect(pid as u32, win_id, x, y, w, h, color) }
    }

    #[cfg(feature = "gui")]
    unsafe fn gui_draw_text_impl(&mut self, pid: u64, win_id: u32,
                                 x: u32, y: u32, color: u32, text: &[u8]) -> i64 {
        unsafe { crate::kernel::gui_proc::draw_text(pid as u32, win_id, x, y, color, text) }
    }

    #[cfg(feature = "gui")]
    fn gui_present_impl(&mut self, pid: u64, win_id: u32) -> i64 {
        unsafe { crate::kernel::gui_proc::present(pid as u32, win_id) }
    }

    #[cfg(feature = "gui")]
    fn gui_poll_event_impl(&mut self, pid: u64, win_id: u32, event_ptr: u64) -> i64 {
        unsafe { crate::kernel::gui_proc::poll_event(pid as u32, win_id, event_ptr) }
    }

    #[cfg(feature = "gui")]
    fn gui_get_size_impl(&mut self, pid: u64, win_id: u32, w_ptr: u64, h_ptr: u64) -> i64 {
        unsafe { crate::kernel::gui_proc::get_size(pid as u32, win_id, w_ptr, h_ptr) }
    }

    #[cfg(feature = "gui")]
    fn gui_blit_shm_impl(&mut self, pid: u64, win_id: u32, shm_id: u32,
                         sx: u32, sy: u32, sw: u32, sh: u32, dx: u32, dy: u32) -> i64 {
        unsafe { crate::kernel::gui_proc::blit_shm(pid as u32, win_id, shm_id,
                                                    sx, sy, sw, sh, dx, dy) }
    }

    #[cfg(feature = "gui")]
    fn gui_blit_impl(&mut self, pid: u64, win_id: u32, pixels: &[u32], stride: u32,
                     x: u32, y: u32, w: u32, h: u32) -> i64 {
        unsafe { crate::kernel::gui_proc::blit(pid as u32, win_id, pixels, stride, x, y, w, h) }
    }

    #[cfg(feature = "gui")]
    fn gui_control_impl(&mut self, pid: u64, win_id: u32, what: u32, a: u64, b: u64, title: &[u8]) -> i64 {
        use crate::kernel::gui_proc;
        if what == gui_proc::CONTROL_TITLE { return unsafe { gui_proc::set_title(pid as u32, win_id, title) }; }
        if what == gui_proc::CONTROL_DRAW { return unsafe { gui_proc::draw(pid as u32, win_id, title) }; }
        if what == gui_proc::CONTROL_APP { return unsafe { gui_proc::set_app(pid as u32, win_id, title) }; }
        let events = if what == gui_proc::CONTROL_EVENTS { object_id(a as i32) } else { None };
        unsafe { gui_proc::control(pid as u32, win_id, what, a, b, events) }
    }

    #[cfg(feature = "gui")]
    fn clipboard_set_impl(&mut self, data: &[u8]) -> i64 {
        if !crate::kernel::accounts::at_desktop() { return -1; } // EPERM
        crate::gui::clipboard::set(data);
        0
    }

    fn account_impl(&mut self, what: u64, text: &str) -> i64 { crate::kernel::accounts::call(what, text) }

    #[cfg(feature = "gui")]
    fn clipboard_get_impl(&mut self, out: &mut [u8]) -> i64 {
        if crate::kernel::accounts::at_desktop() { crate::gui::clipboard::read_into(out) as i64 } else { -1 }
    }

    #[cfg(target_arch = "x86_64")]
    /// `what` 0: target disk size in sectors. 1: whether it can be updated.
    fn install_query_impl(&mut self, what: u64) -> i64 {
        use crate::kernel::installer;
        match what {
            1 => unsafe { installer::existing_install() }.is_some() as i64,
            _ => installer::target_sectors(),
        }
    }

    #[cfg(target_arch = "x86_64")]
    fn install_begin_impl(&mut self, keep_files: bool) -> i64 {
        unsafe { crate::kernel::installer::do_install(keep_files) }
    }

    fn random_impl(&mut self, buf: &mut [u8]) -> bool {
        crate::kernel::random::fill(buf)
    }

    fn dns_resolve_impl(&mut self, hostname: &[u8]) -> i64 {
        // Returns packed IPv4 > 0, -6 (EAGAIN), or -105 (ENONET).
        // Userspace loops with sleep_ms between EAGAIN retries so the
        // scheduler can run other tasks between each poll.
        crate::kernel::net::dns_resolve(hostname)
    }
}

// ── select() helpers ───────────────────────────────────────────────────────

/// Read first two u64 words from an fd_set pointer (covers fds 0-127).
fn read_from_fdset(ptr: u64, n: usize) -> [u64; 2] {
    if ptr == 0 || ptr < 0x1000 || n == 0 { return [0u64; 2]; }
    unsafe { core::ptr::read_unaligned(ptr as *const [u64; 2]) }
}

const EFAULT: i64 = -14;

/// May the running program use these bytes? The kernel must not touch them for it
/// otherwise.
fn usable(ptr: u64, len: u64) -> bool {
    len == 0 || unsafe { crate::kernel::paging_allocator::user_can_access(ptr, len) }
}

/// May it write there, too, and so the kernel for it?
fn fillable(ptr: u64, len: u64) -> bool {
    len == 0 || unsafe { crate::kernel::paging_allocator::user_can_write(ptr, len) }
}

/// Bytes of an fd_set.
const FD_SET: u64 = 128;

/// Zero the entire fd_set.
fn clear_fdset(ptr: u64) {
    if ptr == 0 || ptr < 0x1000 { return; }
    unsafe { core::ptr::write_bytes(ptr as *mut u8, 0, FD_SET as usize); }
}

/// Set a single bit in an fd_set.
fn set_fdset_bit(ptr: u64, fd: usize) {
    if ptr == 0 || ptr < 0x1000 { return; }
    unsafe {
        let word = fd / 64;
        let bit  = fd % 64;
        let p = (ptr as *mut u64).add(word);
        p.write_unaligned(p.read_unaligned() | 1 << bit);
    }
}

/// Returns true if the given fd has data available for reading right now.
fn fd_read_ready(fd: usize) -> bool {
    use crate::kernel::fs::ramfs::{FdBackend, MAX_FD};
    use crate::kernel::scheduler::SCHED;

    if fd >= MAX_FD { return false; }
    unsafe {
        let sched = &raw const SCHED;
        let task  = &(*sched).tasks[current_proc()];
        match task.fd_table.entries[fd] {
            None    => true, // closed fd is "readable" (returns EOF)
            Some(e) => match e.backend {
                FdBackend::DevTty =>
                    crate::kernel::stdin::is_ready(),
                FdBackend::Pipe if !e.writable =>
                    crate::kernel::pipe::read_ready(e.raw_fd),
                FdBackend::Object | FdBackend::Internet => {
                    use crate::kernel::kobj::{readiness, Source, HUP, IN};
                    readiness(Source::of(&e)).bits & (IN | HUP) != 0
                }
                _ => true, // regular files, /dev/null, dirs always ready
            }
        }
    }
}

// ── Blocking pipe I/O ────────────────────────────────────────────────────────

const O_NONBLOCK: i64 = 0x800;

/// The kernel pipe end behind the calling task's `fd`, if it is one.
fn pipe_raw_fd(fd: i32) -> Option<i32> {
    use crate::kernel::fs::ramfs::FdBackend;
    use crate::kernel::scheduler::SCHED;
    let task  = unsafe { &(*(&raw const SCHED)).tasks[current_proc()] };
    let entry = (*task.fd_table.entries.get(usize::try_from(fd).ok()?)?)?;
    (entry.backend == FdBackend::Pipe).then_some(entry.raw_fd)
}

const EAGAIN: i64 = crate::kernel::kobj::EAGAIN;

/// The kernel object behind the calling task's `fd`, if it is one.
fn object_id(fd: i32) -> Option<crate::kernel::kobj::Id> {
    use crate::kernel::fs::ramfs::FdBackend;
    use crate::kernel::scheduler::SCHED;
    let task  = unsafe { &(*(&raw const SCHED)).tasks[current_proc()] };
    let entry = (*task.fd_table.entries.get(usize::try_from(fd).ok()?)?)?;
    (entry.backend == FdBackend::Object).then_some(entry.raw_fd)
}

/// The number of the internet socket behind the calling task's `fd`, or -1.
fn raw_socket(fd: u64) -> i64 {
    use crate::kernel::fs::ramfs::FdBackend;
    super::linux::entry(fd as i32).ok().filter(|e| e.backend == FdBackend::Internet).map_or(-1, |e| e.raw_fd as i64)
}

/// Give a new internet socket a descriptor. Errors pass through.
fn descriptor(socket: i64) -> i64 {
    use crate::kernel::fs::ramfs::{FdBackend, FdEntry};
    if socket < 0 { return socket; }
    super::linux::insert(FdEntry::new(FdBackend::Internet, socket as i32, true), 3)
}

/// Do not go back to a process that has just killed itself.
pub(super) unsafe fn stop_if_killed() {
    use crate::kernel::{scheduler, user_mode};
    unsafe {
        if user_mode::is_active() && !scheduler::current_process_alive() {
            user_mode::exit_to_kernel(scheduler::EXIT_SLEEPING);
        }
    }
}

/// Put the calling task to sleep for one tick, then run its current syscall
/// again. Only returns if the task can't be parked (it entered through the
/// `syscall` instruction, which doesn't save a full context); the caller then
/// carries on without waiting and reports EAGAIN.
unsafe fn wait_and_restart_syscall() {
    if let Some(ctx) = unsafe { core::ptr::replace(syscall_ctx(), None) } {
        unsafe { crate::kernel::scheduler::sleep_and_restart_syscall(due::next_tick(), ctx) };
    }
}

/// The same, but sleep until something happens to a pipe or kernel object.
unsafe fn wait_for_change_and_restart_syscall() {
    if let Some(ctx) = unsafe { core::ptr::replace(syscall_ctx(), None) } {
        unsafe { crate::kernel::scheduler::wait_for_event(u64::MAX, u64::MAX, 0, ctx) };
    }
}

// ── exec helpers (not part of the trait; called via exec_program) ─────────

impl KernelRuntime {
    // The next three take paths that `vfs::locate` gave.

    pub(super) fn chmod_at(path: &str, mode: u16) -> i64 {
        match permissions::owns(path) { Ok(()) => crate::kernel::vfs::set_mode(path, permissions::allowed_mode(path, mode)), Err(e) => e }
    }

    pub(super) fn chown_at(path: &str, uid: u32, gid: u32) -> i64 {
        match permissions::may_chown(path, uid, gid) { Ok(()) => { permissions::changed(path); crate::kernel::vfs::set_owner(path, uid, gid) } Err(e) => e }
    }

    pub(super) fn rename_at(old: &str, new: &str) -> i64 {
        if let Err(e) = permissions::may_rename(old, new) { return e; }
        let old_fat = matches!(crate::kernel::vfs::resolve(old), crate::kernel::vfs::Resolved::Fat16 { .. });
        let new_fat = matches!(crate::kernel::vfs::resolve(new), crate::kernel::vfs::Resolved::Fat16 { .. });

        if old_fat && new_fat {
            if !crate::kernel::ata::is_present() { return -19; } // ENODEV
            return unsafe { crate::kernel::fat::rename(old.as_bytes(), new.as_bytes()) };
        }

        let old_ext2 = matches!(crate::kernel::vfs::resolve(old), crate::kernel::vfs::Resolved::Ext2 { .. });
        let new_ext2 = matches!(crate::kernel::vfs::resolve(new), crate::kernel::vfs::Resolved::Ext2 { .. });
        if old_ext2 && new_ext2 {
            if !crate::kernel::ext2::is_ready() { return -19; } // ENODEV
            let r = unsafe { crate::kernel::ext2::rename(old.as_bytes(), new.as_bytes()) };
            if r == 0 { crate::kernel::scheduler::folder_moved(old, new); }
            return r;
        }

        if old_fat != new_fat || old_ext2 != new_ext2 { return -18; } // EXDEV: can't move across filesystems

        match unsafe { crate::kernel::fs::ramfs::RAMFS.get() } {
            None => -2,
            Some(fs) => match fs.rename(old, new) { Ok(()) => 0, Err(e) => e },
        }
    }

    /// Remove the file at an absolute path.
    pub(super) fn unlink_file(path_str: &str) -> i64 {
        if let Err(e) = permissions::may_remove(path_str) { return e; }
        if let crate::kernel::vfs::Resolved::Shm { name } = crate::kernel::vfs::resolve(path_str) {
            return crate::kernel::kobj::unlink_shared(name);
        }

        if matches!(crate::kernel::vfs::resolve(path_str), crate::kernel::vfs::Resolved::Fat16 { .. }) {
            if !crate::kernel::ata::is_present() { return -19; } // ENODEV
            return unsafe { crate::kernel::fat::unlink(path_str.as_bytes()) };
        }

        if matches!(crate::kernel::vfs::resolve(path_str), crate::kernel::vfs::Resolved::Ext2 { .. }) {
            if !crate::kernel::ext2::is_ready() { return -19; } // ENODEV
            return unsafe { crate::kernel::ext2::unlink(path_str.as_bytes()) };
        }

        match unsafe { crate::kernel::fs::ramfs::RAMFS.get() } {
            None => -2,
            Some(fs) => {
                match fs.remove_file(path_str) {
                    Ok(_) => 0,
                    Err(e) => e,
                }
            }
        }
    }

    /// Read without waiting for a pipe to fill.
    fn read_now(&mut self, fd: i32, buf: &mut [u8]) -> i64 {
        // FdTable::read_fd handles all backends including pipes and FAT16.
        unsafe {
            let sched = &raw mut crate::kernel::scheduler::SCHED;
            let idx   = current_proc();
            let fdt   = &raw mut (*sched).tasks[idx].fd_table;
            match crate::kernel::fs::ramfs::RAMFS.get() {
                Some(fs) => (*fdt).read_fd(fs, fd, buf),
                None     => -2,
            }
        }
    }

    /// Write all that is in `pieces`. To a pipe or terminal that means to wait as often as
    /// it is full, unless the program won't: few look at how much was written.
    fn write_pieces(&mut self, fd: i32, pieces: &[&[u8]]) -> i64 {
        use crate::kernel::{kobj, pipe};
        let (pipe, object) = (pipe_raw_fd(fd), object_id(fd));
        let all = pipe.is_some_and(|p| unsafe { !pipe::is_nonblock(p) })
            || object.is_some_and(|id| !kobj::is_nonblock(id) && kobj::pty(id).is_some_and(|(_, master)| !master));
        // The call is made again after each wait, and begins with what was left then.
        let total = pieces.iter().map(|p| p.len()).sum::<usize>();
        let mut done = if all { super::linux::waited_with().min(total) } else { 0 };
        let (mut skip, left) = (done, total - done);
        if pipe.is_some_and(|p| unsafe { pipe::write_would_block(p, left) }) { unsafe { super::linux::wait(None, u64::MAX, done); } }
        for piece in pieces {
            let before = skip.min(piece.len());
            skip -= before;
            let mut rest = &piece[before..];
            while !rest.is_empty() {
                let r = self.write_now(fd, rest);
                if r <= 0 {
                    match (pipe, object) {
                        (Some(_), _) if all && r == pipe::FULL => unsafe { super::linux::wait(None, u64::MAX, done); },
                        (_, Some(id)) if r == EAGAIN => unsafe { super::linux::wait_for_object(id, None, done); },
                        _ => {}
                    }
                    return if done > 0 { done as i64 } else { r };
                }
                done += r as usize;
                rest = &rest[r as usize..];
                if !all && !rest.is_empty() { return done as i64; }
            }
        }
        done as i64
    }

    /// Write without waiting for room in a pipe.
    fn write_now(&mut self, fd: i32, buf: &[u8]) -> i64 {
        // FdTable::write_fd handles all backends.
        // For fd=1/2 with no FdTable entry, returns EBADF; caller falls back to console.
        unsafe {
            let sched = &raw mut crate::kernel::scheduler::SCHED;
            let idx   = current_proc();
            let fdt   = &raw mut (*sched).tasks[idx].fd_table;
            match crate::kernel::fs::ramfs::RAMFS.get() {
                Some(fs) => (*fdt).write_fd(fs, fd, buf),
                None     => -2,
            }
        }
    }

    /// exec for native programs: `args` is separated by blanks, or has a NUL
    /// behind each argument; argv[0] is the
    /// program as it was typed (Python finds its virtual environment by the folder),
    /// and the environment is the system's.
    fn exec_native(&mut self, path: &[u8], args: &[u8]) -> i64 {
        let path = path.trim_ascii_end();
        let mut argv = alloc::vec![path];
        match args.strip_suffix(&[0]) {
            Some(args) => argv.extend(args.split(|&b| b == 0)),
            None => argv.extend(args.split(u8::is_ascii_whitespace).filter(|a| !a.is_empty())),
        }
        let mut exe = ProgramName::new();
        let image = match Self::load_program(path, &argv, &mut exe) {
            Ok((binary, argv)) => {
                let argv: alloc::vec::Vec<&[u8]> = argv.iter().map(|a| &a[..]).collect();
                let ids = crate::kernel::proc::ids::current().running(&binary);
                unsafe { crate::kernel::proc::image::build_native(&binary, &argv, crate::kernel::env::mine(), &ids) }.map(|image| (image, ids))
            }
            Err(e) => return e,
        };
        // `exec_image` does not return on success: nothing would free this later.
        drop(argv);
        self.exec_image(exe.get(), image, false)
    }

    /// Find the program to run for `path`. A script (`#!interpreter argument`)
    /// is run by its interpreter, which gets the script's path as an argument.
    /// Notes in `exe` which program it is in the end.
    fn load_program(
        path: &[u8], argv: &[&[u8]], exe: &mut ProgramName,
    ) -> Result<(Binary<'static>, alloc::vec::Vec<alloc::vec::Vec<u8>>), i64> {
        use alloc::vec::Vec;
        const ELOOP: i64 = -40;
        let mut path: Vec<u8> = path.into();
        let mut argv: Vec<Vec<u8>> = argv.iter().map(|a| a.to_vec()).collect();
        let contained = crate::kernel::proc::container::current().is_some();
        for _ in 0..5 {
            if !crate::kernel::proc::ids::is_owner() && (contained || path.contains(&b'/')) {
                use crate::kernel::fs::permissions::{may, X};
                let text = core::str::from_utf8(&path).map_err(|_| crate::kernel::fs::ENOENT)?;
                may(&crate::kernel::vfs::locate(text, true)?, X)?;
            }
            let binary = Self::find_program(&path).ok_or(crate::kernel::fs::ENOENT)?;
            let head = binary.read(0, binary.len().min(257)).ok_or(crate::kernel::fs::EIO)?;
            let Some(line) = head.strip_prefix(b"#!") else {
                drop(head);
                exe.set(&path);
                return Ok((binary, argv));
            };
            // The interpreter does not search for the script.
            if !path.contains(&b'/') && !contained {
                for dir in PROGRAM_DIRS {
                    let full = alloc::format!("{dir}/{}", core::str::from_utf8(&path).unwrap_or("")).into_bytes();
                    if crate::kernel::fs::rootfs::program(core::str::from_utf8(&full).unwrap_or("")).is_some() { path = full; break; }
                }
            }
            let line = &line[..line.len().min(255)];
            let line = line.split(|&b| b == b'\n').next().unwrap().trim_ascii();
            // What follows the interpreter is one argument, blanks and all.
            let mut parts = line.splitn(2, u8::is_ascii_whitespace);
            let interpreter = parts.next().filter(|i| !i.is_empty()).ok_or(-8i64)?; // ENOEXEC
            let mut new: Vec<Vec<u8>> = alloc::vec![interpreter.into()];
            new.extend(parts.next().map(|a| a.trim_ascii().into()));
            new.push(path);
            new.extend(argv.into_iter().skip(1));
            argv = new;
            path = interpreter.into();
        }
        Err(ELOOP)
    }

    /// The program that `path` names. A bare name means a built-in
    /// program first, then what is installed; a path means the file there, and
    /// only if there is none the built-in program that `/bin/<name>` stands for.
    fn find_program(path: &[u8]) -> Option<Binary<'static>> {
        use alloc::format;
        use crate::kernel::fs::rootfs;
        use crate::kernel::programs::find as built_in;
        let path = core::str::from_utf8(path).ok()?.trim_end_matches('\0');
        let installed = |path: &str| rootfs::program(path).filter(|b| b.len() != 0);
        let built_in = |name: &str| built_in(name).map(|b| Binary::Bytes(b.into()));
        // In a container there is only what its files have.
        if crate::kernel::proc::container::current().is_some() {
            return installed(&crate::kernel::vfs::locate(path, true).ok()?);
        }

        // 1. The built-in programs and the root filesystem.
        let abs = if path.contains('/') { crate::kernel::vfs::locate(path, true).ok()? } else { format!("/bin/{path}") };
        let found = if path.contains('/') {
            let name = path.trim_start_matches('/');
            let name = name.strip_prefix("usr/").unwrap_or(name);
            installed(&abs).or_else(|| built_in(name.strip_prefix("bin/").unwrap_or(name)))
        } else {
            built_in(path).or_else(|| PROGRAM_DIRS.iter().find_map(|d| installed(&format!("{d}/{path}"))))
        };
        if found.is_some() { return found; }

        // 2. FAT16
        if abs.starts_with("/disk/") { return Self::read_fat(&abs).map(|b| Binary::Bytes(b.into())); }
        None
    }

    fn read_fat(path: &str) -> Option<alloc::vec::Vec<u8>> {
        let fd = unsafe { crate::kernel::fat::open(path.as_bytes(), 0) };
        if fd < 0 { return None; }
        let mut buf = alloc::vec::Vec::new();
        let mut tmp = [0u8; 512];
        loop {
            let n = unsafe { crate::kernel::fat::read_fd(fd as i32, &mut tmp) };
            if n <= 0 { break; }
            buf.extend_from_slice(&tmp[..n as usize]);
        }
        let _ = unsafe { crate::kernel::fat::close(fd as i32) };
        (!buf.is_empty()).then_some(buf)
    }

    /// Replace the current program with `image`, whose process is then another user's if
    /// the program wants that. On success this never returns.
    fn exec_image(
        &mut self, path: &[u8],
        image: Result<(crate::kernel::proc::image::Image, crate::kernel::proc::ids::Ids), crate::kernel::elf_loader::LoadError>,
        keep_files: bool,
    ) -> i64 {
        use crate::kernel::elf_loader::LoadError;
        use crate::kernel::scheduler::{SCHED, EXIT_PREEMPTED};
        use crate::kernel::paging_allocator as pa;

        let (image, ids) = match image {
            Ok(image) => image,
            Err(e) => {
                unsafe {
                    SERIAL_PORT.write_str("exec: cannot start '");
                    SERIAL_PORT.write_str(core::str::from_utf8(path).unwrap_or("?"));
                    SERIAL_PORT.write_str("': ");
                    SERIAL_PORT.write_str(e.message());
                    SERIAL_PORT.write_str("\n");
                }
                return match e {
                    LoadError::Invalid(_)       => -1,
                    LoadError::NoMemory         => -4,
                    LoadError::NoInterpreter    => -2, // ENOENT, as on Linux
                    LoadError::TooManyArguments => -7, // E2BIG, as on Linux
                };
            }
        };

        let mut exe = [0u8; crate::kernel::scheduler::CWD_MAX];
        let exe = {
            let path = core::str::from_utf8(path).unwrap_or("").trim_end_matches('\0');
            let abs = if path.contains('/') || crate::kernel::proc::container::current().is_some() { crate::kernel::vfs::locate(path, true).unwrap_or_default() } else { path.into() };
            let len = abs.len().min(exe.len());
            exe[..len].copy_from_slice(&abs.as_bytes()[..len]);
            &exe[..len]
        };

        // Nothing can fail from here on. The other threads end now.
        unsafe { crate::kernel::scheduler::become_only_thread(); }

        // Update current task: new image, and the open files that it inherits.
        let (old_cr3, old_mmap) = unsafe {
            let s    = &raw mut SCHED;
            let idx  = current_proc();
            let task = &raw mut (*s).tasks[idx];
            let old = (core::mem::replace(&mut (*task).cr3, image.cr3), core::mem::replace(&mut *(*task).mmap, image.mmap));
            (*task).entry       = image.entry;
            (*task).set_exe(exe);
            // The name it was called by: that of a link to BusyBox, say.
            (*task).set_name(path.split(|&b| b == 0).next().and_then(|p| p.rsplit(|&b| b == b'/').next()).unwrap_or(exe));
            (*task).args        = image.args;
            (*task).guest       = false;
            (*task).ids         = ids;
            (*task).first_run   = true;
            (*task).initial_rsp = image.rsp;
            (*task).fd_table.close_on_exec((*task).pid);
            if !keep_files { (*task).fd_table.close_from((*task).pid, 3); }
            // The new image has none of the old one's memory or registers.
            (*task).heap_end    = image.heap;
            (*task).fs_base     = 0;
            (*task).gs_base     = 0;
            (*task).fpu         = crate::kernel::arch::fpu::FpuState::new();
            crate::kernel::proc::timers::forget((*task).pid);
            for a in &mut (*task).signal_actions { *a = a.after_exec(); }
            (*task).alt_stack   = crate::kernel::proc::signals::AltStack::NONE;
            (*task).fault       = None;
            old
        };

        // Free old page table (user half only; kernel half is shared).
        if old_cr3 != 0 {
            unsafe { crate::kernel::proc::vm::free(old_cr3, old_mmap); }
        }

        // Non-local goto back to tick().  tick() will see EXIT_PREEMPTED,
        // mark the task Ready, and on the next tick launch_at(entry, initial_rsp, new_cr3).
        unsafe {
            *syscall_ctx() = None;
            crate::kernel::user_mode::exit_to_kernel(EXIT_PREEMPTED);
        }
    }
}

/// Where a program with a bare name is looked for.
const PROGRAM_DIRS: [&str; 5] = ["/bin", "/usr/bin", "/sbin", "/usr/sbin", "/usr/local/bin"];

/// A program's path, kept off the heap because a successful exec never frees.
struct ProgramName { bytes: [u8; 256], len: usize }

impl ProgramName {
    fn new() -> Self { Self { bytes: [0; 256], len: 0 } }
    fn set(&mut self, path: &[u8]) {
        self.len = path.len().min(self.bytes.len());
        self.bytes[..self.len].copy_from_slice(&path[..self.len]);
    }
    fn get(&self) -> &[u8] { &self.bytes[..self.len] }
}

/// `execve` as Linux programs call it: `argv` and `envp` are arrays of string
/// pointers, ended by a null one. Returns only if it fails.
pub unsafe fn linux_execve(path: u64, argv: u64, envp: u64) -> i64 {
    const EFAULT: i64 = -14;
    let mut runtime = KernelRuntime;
    let strings = unsafe { (user_string(path), user_strings(argv), user_strings(envp)) };
    let (Some(path), Some(args), Some(env)) = strings else { return EFAULT };

    // The program that is running, under the name that Linux has for it.
    let path = if path == b"/proc/self/exe" {
        use crate::kernel::scheduler::SCHED;
        &crate::kernel::proc::container::seen(unsafe { (*(&raw const SCHED)).tasks[current_proc()].exe() })[..]
    } else { path };

    let mut exe = ProgramName::new();
    let image = match KernelRuntime::load_program(path, &args, &mut exe) {
        Ok((binary, argv)) => {
            let argv: alloc::vec::Vec<&[u8]> = argv.iter().map(|a| &a[..]).collect();
            let ids = crate::kernel::proc::ids::current().running(&binary);
            unsafe { crate::kernel::proc::image::build(&binary, &argv, &env, &ids) }.map(|image| (image, ids))
        }
        Err(e) => return e,
    };
    // As in `exec_native`: what follows does not return.
    drop(args);
    let kept = env.iter().flat_map(|e| e.iter().copied().chain([0])).collect();
    drop(env);
    if image.is_ok() { *crate::kernel::env::mine() = kept; }
    match runtime.exec_image(exe.get(), image, true) {
        -1 => -8,  // ENOEXEC
        -4 => -12, // ENOMEM
        e  => e,
    }
}

const ECHILD: i64 = -10;

/// What a parent is told about a child: how it ended, which signal stopped it, or that it goes on.
enum News { Ended, Stopped(u8), GoesOn }

const WSTOPPED:   u64 = 2;
const WCONTINUED: u64 = 8;

/// A child with news of the kinds in `options`; that it ended always counts. `None`: there
/// is none yet. `pid` says which children: -1 all, 0 those of the caller's process group,
/// below that those of the group `-pid`.
unsafe fn child_with_news(pid: i32, options: u64) -> Result<Option<(usize, News)>, i64> {
    use crate::kernel::scheduler::{SCHED, slots, TaskState};
    let (me, my_group, _) = crate::kernel::scheduler::current_ids();
    let group = match pid { 0 => Some(my_group), ..-1 => Some(pid.unsigned_abs() as crate::kernel::scheduler::Pid), _ => None };
    let (mut any, mut stop) = (false, None);
    for slot in slots() {
        let task = unsafe { &(*(&raw const SCHED)).tasks[slot] };
        if task.leader != slot || task.parent_pid != me || task.state == TaskState::Empty
            || pid > 0 && task.pid as i32 != pid || group.is_some_and(|g| task.pgid != g) { continue; }
        any = true;
        match task.state {
            // One that still has its memory is about to be cleaned up.
            TaskState::Dead(_) => if task.cr3 == 0 { return Ok(Some((slot, News::Ended))); },
            _ if !task.stop_news => {}
            _ if task.stopped_by != 0 => if options & WSTOPPED != 0 { stop = stop.or(Some((slot, News::Stopped(task.stopped_by)))); },
            _ => if options & WCONTINUED != 0 { stop = stop.or(Some((slot, News::GoesOn))); },
        }
    }
    if any { Ok(stop) } else { Err(ECHILD) }
}

/// The caller was told.
unsafe fn told_of(slot: usize, news: &News) {
    if let News::Ended = news { unsafe { forget_child(slot); } }
    else { unsafe { (*(&raw mut crate::kernel::scheduler::SCHED)).tasks[slot].stop_news = false; } }
}

/// Forget the child in `slot`, which was waited for.
unsafe fn forget_child(slot: usize) {
    let task = unsafe { &raw mut (*(&raw mut crate::kernel::scheduler::SCHED)).tasks[slot] };
    unsafe {
        (*(&raw mut crate::kernel::scheduler::SCHED)).tasks[current_proc()].children_cycles += (*task).cycles + (*task).children_cycles;
        (*task).state      = crate::kernel::scheduler::TaskState::Empty;
        (*task).pid        = 0;
        (*task).parent_pid = 0;
    }
}

/// The name and version of the system. `linux`: for a Linux program.
pub fn uname(buf_ptr: u64, linux: bool) -> i64 {
    // Linux utsname: 6 fields × 65 bytes each = 390 bytes.
    // Fields: sysname, nodename, release, version, machine, domainname.
    if !fillable(buf_ptr, 390) { return EFAULT; }
    let buf = buf_ptr as *mut u8;
    let field = 65usize;
    unsafe {
        let write_field = |offset: usize, s: &[u8]| {
            let dst = buf.add(offset);
            core::ptr::write_bytes(dst, 0, field);
            let n = s.len().min(field - 1);
            core::ptr::copy_nonoverlapping(s.as_ptr(), dst, n);
        };
        // Linux programs choose by the name what to do; cmake and many build scripts stop
        // at one that they don't know. glibc refuses to run on what it takes for an ancient Linux.
        let (system, node, release) = match crate::kernel::proc::container::current() {
            Some(c) => ("Linux", c.host_name(), "6.1.0"),
            None if linux => ("Linux", crate::kernel::proc::hostname::get(), "6.1.0"),
            None    => ("OxideOS", crate::kernel::proc::hostname::get(), "0.1.0"),
        };
        write_field(0,         system.as_bytes());
        write_field(field,     node.as_bytes());
        write_field(field * 2, release.as_bytes());
        write_field(field * 3, b"#1 SMP");
        write_field(field * 4, crate::version::ARCH.as_bytes());
        write_field(field * 5, b"(none)");
    }
    0
}

/// Fill in `struct rusage`: processor time. OxideOS does not tell apart the time in
/// programs and in the kernel, so all of it counts for the program.
pub fn usage(ptr: u64, ticks: u64) -> i64 {
    if !fillable(ptr, 144) { return EFAULT; }
    unsafe {
        core::ptr::write_bytes(ptr as *mut u8, 0, 144);
        (ptr as *mut [u64; 2]).write_unaligned([ticks / 100, ticks % 100 * 10_000]);
    }
    0
}

/// `wait4` as Linux programs call it: returns the child's pid and describes its
/// end in `*status`. (The native call returns the exit code instead.)
pub unsafe fn linux_wait4(pid: i32, status: u64, options: u64, used: u64) -> i64 {
    use crate::kernel::scheduler::SCHED;
    const WNOHANG: u64  = 1;
    const EFAULT:  i64  = -14;
    unsafe {
        match child_with_news(pid, options) {
            Err(e) => e,
            Ok(None) if options & WNOHANG != 0 => 0,
            Ok(None) => {
                wait_and_restart_syscall();
                -11 // EAGAIN: could not wait
            }
            Ok(Some((slot, news))) => {
                let task = &(*(&raw const SCHED)).tasks[slot];
                let (child, code) = (task.pid, task.state.exit_code().unwrap_or(0));
                let word = match news {
                    News::Stopped(signal) => (signal as u32) << 8 | 0x7F,
                    News::GoesOn => 0xFFFF,
                    News::Ended if task.killed_by != 0 => task.killed_by as u32,
                    News::Ended => (code as u32 & 0xFF) << 8,
                };
                if status != 0 && !crate::kernel::paging_allocator::put_user_u32(status, word) { return EFAULT; }
                if used != 0 && usage(used, crate::kernel::procfs::in_ticks(task.cycles + task.children_cycles)) < 0 { return EFAULT; }
                told_of(slot, &news);
                child as i64
            }
        }
    }
}

/// `waitid(which, id, info, options)`
pub unsafe fn linux_waitid(which: u64, id: i32, info: u64, options: u64) -> i64 {
    use crate::kernel::scheduler::{SCHED, SIGCHLD, SIGCONT};
    const WNOHANG: u64 = 1;
    const WEXITED: u64 = 4;
    const WNOWAIT: u64 = 0x100_0000;
    if which > 2 || options & (WEXITED | WSTOPPED | WCONTINUED) == 0 { return -22; }
    let pid = match which { 0 => -1, 1 => id, _ => -id };
    unsafe {
        let found = match child_with_news(pid, options) {
            // Not asked for ends: the next time it looks, one may have been stopped.
            Ok(Some((_, News::Ended))) if options & WEXITED == 0 => Ok(None),
            other => other,
        };
        let (told, fields) = match found {
            Err(e) => return e,
            Ok(None) if options & WNOHANG != 0 => (None, [0; 7]),
            Ok(None) => {
                wait_and_restart_syscall();
                return -11;
            }
            Ok(Some((slot, news))) => {
                let task = &(*(&raw const SCHED)).tasks[slot];
                let (code, status) = match news {
                    News::Stopped(signal) => (5, signal as i32), // CLD_STOPPED
                    News::GoesOn => (6, SIGCONT as i32),         // CLD_CONTINUED
                    News::Ended if task.killed_by != 0 => (2, task.killed_by as i32), // CLD_KILLED
                    News::Ended => (1, task.state.exit_code().unwrap_or(0) as i32 & 0xFF), // CLD_EXITED
                };
                // si_signo, si_errno, si_code, padding, si_pid, si_uid, si_status
                (Some((slot, news)), [SIGCHLD as i32, 0, code, 0, task.pid as i32, 1000, status])
            }
        };
        if info != 0 {
            if let Err(e) = super::linux::put(info, fields) { return e; }
        }
        if let Some((slot, news)) = told.filter(|_| options & WNOWAIT == 0) { told_of(slot, &news); }
        0
    }
}

/// A NUL-terminated string of the running program, or `None` if the pointer
/// is bad. One that never ends is cut at 64 KB, which is too long for `exec`.
pub unsafe fn user_string(ptr: u64) -> Option<&'static [u8]> {
    use crate::kernel::paging_allocator::is_page_mapped_current;
    super::syscall_core::validate_user_range(ptr, 1).ok()?;
    if !unsafe { is_page_mapped_current(ptr) } { return None; }
    let mut len = 0;
    while len < 64 * 1024 {
        let at = ptr + len;
        if at % 4096 == 0 && !unsafe { is_page_mapped_current(at) } { return None; }
        if unsafe { *(at as *const u8) } == 0 { break; }
        len += 1;
    }
    Some(unsafe { super::syscall_core::user_bytes(ptr, len as usize) })
}

/// The strings of an `argv` or `envp` array. A null array is an empty one.
unsafe fn user_strings(array: u64) -> Option<alloc::vec::Vec<&'static [u8]>> {
    use crate::kernel::paging_allocator::is_page_mapped_current;
    let mut list = alloc::vec::Vec::new();
    if array == 0 { return Some(list); }
    if array % 8 != 0 { return None; }
    // More of them, or longer ones, cannot fit on the new stack anyway.
    let mut room = 128 * 1024;
    while list.len() <= 8192 && room > 0 {
        let at = array.checked_add(list.len() as u64 * 8)?;
        super::syscall_core::validate_user_range(at, 8).ok()?;
        if !unsafe { is_page_mapped_current(at) } { return None; }
        match unsafe { *(at as *const u64) } {
            0 => break,
            s => {
                let string = unsafe { user_string(s)? };
                room -= string.len() as i64;
                list.push(string);
            }
        }
    }
    Some(list)
}

/// Main system call entry used by the interrupt dispatcher.
pub unsafe fn handle_syscall(
    syscall_num: u64,
    arg1: u64,
    arg2: u64,
    arg3: u64,
    arg4: u64,
    arg5: u64,
) -> SyscallResult {
    let mut runtime = KernelRuntime;
    dispatch(
        &mut runtime,
        SyscallRequest::new(syscall_num, arg1, arg2, arg3, arg4, arg5),
    )
}

/// Lightweight boot-time smoke tests for the dispatcher.
///
/// Pointer-carrying syscalls are covered by host-side tests because kernel
/// pointers live in the higher half and should be rejected by user-pointer
/// validation.
pub unsafe fn run_boot_self_tests() {
    SERIAL_PORT.write_str("\n=== SYSCALL BOOT SELF-TESTS ===\n");

    let pid = handle_syscall(Syscall::GetPid as u64, 0, 0, 0, 0, 0);
    SERIAL_PORT.write_str("  getpid -> ");
    SERIAL_PORT.write_decimal(pid.value as u32);
    SERIAL_PORT.write_str("\n");

    let ticks = handle_syscall(Syscall::GetTime as u64, 0, 0, 0, 0, 0);
    SERIAL_PORT.write_str("  gettime -> ");
    SERIAL_PORT.write_decimal(ticks.value as u32);
    SERIAL_PORT.write_str(" ticks\n");

    let unsupported = handle_syscall(0xFFFF, 0, 0, 0, 0, 0);
    SERIAL_PORT.write_str("  invalid syscall -> ");
    SERIAL_PORT.write_decimal(unsupported.value as u32);
    SERIAL_PORT.write_str("\n");

    SERIAL_PORT.write_str("=== SYSCALL BOOT SELF-TESTS COMPLETE ===\n\n");
}

pub fn snapshot_system_info() -> SystemInfo {
    use crate::kernel::{paging_allocator::frame_stats, scheduler};
    let ticks = unsafe { crate::kernel::timer::get_ticks() };
    let (used, total) = frame_stats();
    let running = scheduler::task_infos().iter().filter(|t| !matches!(t.state, scheduler::TaskState::Empty)).count();
    SystemInfo {
        total_memory: total as u64 * 4096,
        free_memory: (total - used) as u64 * 4096,
        uptime_ms: ticks * 1000 / super::syscall_core::TIMER_HZ,
        process_count: running as u32,
    }
}

#[cfg(feature = "user_syscalls")]
pub mod user {
    use super::*;

    /// Make a system call from user space using the fast `syscall` instruction.
    ///
    /// This is intentionally feature-gated because OxideOS does not yet have
    /// the full user-mode/TSS stack switching work needed to make this path
    /// production-ready.
    #[inline]
    pub unsafe fn syscall0(num: u64) -> i64 {
        let ret: i64;
        asm!(
            "syscall",
            inlateout("rax") num => ret,
            out("rcx") _,
            out("r11") _,
            options(nostack, preserves_flags)
        );
        ret
    }

    #[inline]
    pub unsafe fn syscall1(num: u64, arg1: u64) -> i64 {
        let ret: i64;
        asm!(
            "syscall",
            inlateout("rax") num => ret,
            in("rdi") arg1,
            out("rcx") _,
            out("r11") _,
            options(nostack, preserves_flags)
        );
        ret
    }

    #[inline]
    pub unsafe fn syscall2(num: u64, arg1: u64, arg2: u64) -> i64 {
        let ret: i64;
        asm!(
            "syscall",
            inlateout("rax") num => ret,
            in("rdi") arg1,
            in("rsi") arg2,
            out("rcx") _,
            out("r11") _,
            options(nostack, preserves_flags)
        );
        ret
    }

    #[inline]
    pub unsafe fn syscall3(num: u64, arg1: u64, arg2: u64, arg3: u64) -> i64 {
        let ret: i64;
        asm!(
            "syscall",
            inlateout("rax") num => ret,
            in("rdi") arg1,
            in("rsi") arg2,
            in("rdx") arg3,
            out("rcx") _,
            out("r11") _,
            options(nostack, preserves_flags)
        );
        ret
    }

    pub fn exit(code: i32) -> ! {
        unsafe {
            syscall1(Syscall::Exit as u64, code as u64);
            loop {
                asm!("hlt");
            }
        }
    }

    pub fn getpid() -> i32 {
        unsafe { syscall0(Syscall::GetPid as u64) as i32 }
    }

    pub fn print(msg: &str) -> isize {
        unsafe { syscall2(Syscall::Print as u64, msg.as_ptr() as u64, msg.len() as u64) as isize }
    }

    pub fn write(fd: i32, buf: &[u8]) -> isize {
        unsafe {
            syscall3(
                Syscall::Write as u64,
                fd as u64,
                buf.as_ptr() as u64,
                buf.len() as u64,
            ) as isize
        }
    }

    pub fn gettime() -> u64 {
        unsafe { syscall0(Syscall::GetTime as u64) as u64 }
    }

    pub fn sleep(ms: u64) {
        unsafe { syscall1(Syscall::Sleep as u64, ms) };
    }

    pub fn get_system_info() -> SystemInfo {
        let mut info = SystemInfo::default();

        unsafe {
            syscall1(Syscall::GetSystemInfo as u64, &mut info as *mut _ as u64);
        }

        info
    }
}

/// Unix time at tick 0, from the RTC on first use. Reading the CMOS for every
/// call would be slow and would make the clock jump in 1-second steps. Every ten
/// minutes it is compared, in case the ticks went wrong, as when a machine was paused.
pub fn realtime_base(ticks_now: u64) -> u64 {
    use core::sync::atomic::{AtomicU64, Ordering};
    static BASE: AtomicU64 = AtomicU64::new(0);
    static CHECKED: AtomicU64 = AtomicU64::new(0);
    let old = BASE.load(Ordering::Relaxed);
    if old != 0 && ticks_now.saturating_sub(CHECKED.load(Ordering::Relaxed)) < 60_000 { return old; }
    CHECKED.store(ticks_now, Ordering::Relaxed);
    let b = crate::kernel::rtc::unix_time().saturating_sub(ticks_now / 100).max(1);
    // Both count whole seconds, so a difference of one means nothing.
    if old != 0 && b.abs_diff(old) <= 1 { return old; }
    BASE.store(b, Ordering::Relaxed);
    #[cfg(target_arch = "aarch64")]
    crate::kernel::proc::vdso::tell(b);
    b
}
