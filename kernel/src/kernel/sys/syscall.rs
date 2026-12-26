//! Kernel-facing syscall adapter for OxideOS.
//!
//! The actual syscall rules live in [`super::syscall_core`]. This file wires
//! those rules to live kernel services such as the serial port and timer.

extern crate alloc;
use crate::kernel::serial::SERIAL_PORT;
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
        // Always echo to serial for debugging.
        unsafe {
            for &byte in bytes {
                SERIAL_PORT.write_byte(byte);
            }
        }
        // While a user program is running, also capture output for the GUI terminal.
        if crate::kernel::user_mode::is_active() {
            crate::kernel::user_mode::output_write(bytes);
        }
    }

    fn fill_system_info(&self, info: &mut SystemInfo) {
        let ticks = unsafe { crate::kernel::timer::get_ticks() };
        *info = SystemInfo {
            total_memory: 128 * 1024 * 1024,
            free_memory: 64 * 1024 * 1024,
            uptime_ms: ticks * 1000 / super::syscall_core::TIMER_HZ,
            process_count: 1,
        };
    }

    fn sleep_until_tick(&mut self, target_tick: u64) {
        unsafe {
            // If the scheduler is managing the calling task, yield so the
            // kernel can render GUI frames while the task sleeps.
            let ctx_opt = core::ptr::replace(
                &raw mut crate::kernel::user_mode::CURRENT_SYSCALL_CTX,
                None,
            );
            if let Some(ctx) = ctx_opt {
                if crate::kernel::scheduler::has_task() {
                    crate::kernel::scheduler::sleep_task(target_tick, ctx);
                    // ^^^ noreturn — resumes in ring-3 after sleep expires
                }
            }
            // Fallback: busy-wait (used during boot before scheduler is live).
            while crate::kernel::timer::get_ticks() < target_tick {
                asm!("hlt");
            }
        }
    }

    fn get_char(&mut self) -> i64 {
        match crate::kernel::stdin::pop() {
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
        loop { unsafe { asm!("hlt"); } }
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
        use crate::kernel::scheduler::{SCHED, CURRENT_TASK_IDX};
        unsafe { (*(&raw const SCHED)).tasks[CURRENT_TASK_IDX].pid as i64 }
    }

    fn set_tid_address_impl(&mut self, addr: u64) -> i64 {
        use crate::kernel::scheduler::{SCHED, CURRENT_TASK_IDX};
        unsafe { (*(&raw mut SCHED)).tasks[CURRENT_TASK_IDX].clear_tid = addr; }
        self.gettid_impl()
    }

    fn sched_yield_impl(&mut self) -> i64 {
        unsafe {
            if let Some(ctx) = crate::kernel::user_mode::CURRENT_SYSCALL_CTX {
                crate::kernel::scheduler::yield_now(ctx);
            }
        }
        0
    }

    fn clone_impl(&mut self, flags: u64, stack: u64, parent_tid: u64, child_tid: u64, tls: u64) -> i64 {
        use crate::kernel::scheduler::{self, SCHED, CURRENT_TASK_IDX};
        use crate::kernel::paging_allocator as pa;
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
            let Some(mut ctx) = crate::kernel::user_mode::CURRENT_SYSCALL_CTX else { return -38 };
            ctx.rax = 0;
            if stack != 0 { ctx.rsp = stack; }

            let sched = &raw mut SCHED;
            let clear = if flags & CHILD_CLEARTID != 0 { child_tid } else { 0 };
            let tid = if thread {
                let fs = if flags & SETTLS != 0 { tls } else { (*sched).tasks[CURRENT_TASK_IDX].fs_base };
                let Some(tid) = scheduler::spawn_thread(ctx, fs, clear) else { return -11 }; // EAGAIN
                if flags & CHILD_SETTID != 0 { pa::put_user_u32(child_tid, tid as u32); }
                tid
            } else {
                // A new process. With CLONE_VM (vfork, posix_spawn) it gets a
                // copy of the memory all the same, as `vfork` does here.
                let Ok(pid) = scheduler::fork_task(CURRENT_TASK_IDX, ctx) else { return -11 };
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
        use crate::kernel::paging_allocator::get_user_u32;
        const REALTIME: u32 = 256;
        const PRIVATE:  u32 = 128; // only a hint: the key says what is shared
        if addr % 4 != 0 { return -22; }
        unsafe {
            let ctx  = crate::kernel::user_mode::CURRENT_SYSCALL_CTX;
            let val3 = ctx.map_or(0, |c| c.r9 as u32); // the sixth argument
            let Some(now_val) = get_user_u32(addr) else { return -14 }; // EFAULT
            let key = sched::futex_key(addr);
            match op & !(REALTIME | PRIVATE) {
                // WAIT, with a time to wait, and WAIT_BITSET, with a time of day
                cmd @ (0 | 9) => {
                    let bits = if cmd == 9 { val3 } else { !0 };
                    if bits == 0 { return -22; }
                    let now = crate::kernel::timer::get_ticks();
                    let mut until = u64::MAX;
                    if arg4 != 0 {
                        if crate::kernel::syscall_core::validate_user_range(arg4, 16).is_err()
                            || !crate::kernel::paging_allocator::is_page_mapped_current(arg4)
                            || !crate::kernel::paging_allocator::is_page_mapped_current(arg4 + 15) { return -14; }
                        let [sec, nsec] = core::ptr::read_unaligned(arg4 as *const [i64; 2]);
                        if sec < 0 || !(0..1_000_000_000).contains(&nsec) { return -22; }
                        let ticks = (sec as u64).saturating_mul(100).saturating_add((nsec as u64).div_ceil(10_000_000));
                        until = if cmd == 0 {
                            // Part of the current tick is over already.
                            now.saturating_add(ticks).saturating_add((ticks > 0) as u64)
                        } else if op & REALTIME != 0 {
                            ticks.saturating_sub(realtime_base(now) * 100)
                        } else { ticks };
                    }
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
                _ => -38, // ENOSYS
            }
        }
    }

    fn tgkill_impl(&mut self, pid: Option<u64>, tid: u64, signum: u64) -> i64 {
        use crate::kernel::scheduler as sched;
        if signum > 64 { return -22; }
        unsafe {
            let slot = u8::try_from(tid).ok().and_then(|t| sched::find_live(t));
            let Some(slot) = slot else { return -3 }; // ESRCH
            let tasks = &raw const (*(&raw const sched::SCHED)).tasks;
            if pid.is_some_and(|p| (*tasks)[(*tasks)[slot].leader].pid as u64 != p) { return -3; }
            if signum == 0 { return 0; } // only asks whether it is there
            let sent = sched::send_signal_to_thread(tid as u8, signum as u8);
            stop_if_killed();
            if sent { 0 } else { -22 }
        }
    }

    fn mprotect_impl(&mut self, addr: u64, len: u64, prot: u64) -> i64 {
        // "No access" and "no code here" are enforced, and only for mmap
        // memory. Read-only is not: the kernel writes to a program's buffers
        // without checking, so it would fault on such a page itself.
        use crate::kernel::proc::mmap::{BASE, LIMIT};
        if addr % 4096 != 0 { return -22; }
        let end = addr.saturating_add(len).min(LIMIT);
        if addr >= BASE && addr < end {
            let pages = (end - addr).div_ceil(4096) as usize;
            unsafe { crate::kernel::paging_allocator::set_access_current(addr, pages, prot != 0, prot & PROT_EXEC != 0); }
        }
        0
    }

    // ── Filesystem ──────────────────────────────────────────────────────────

    fn current_pid(&self) -> u64 {
        unsafe {
            let sched = &raw const crate::kernel::scheduler::SCHED;
            let idx   = crate::kernel::scheduler::CURRENT_PROC_IDX;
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
            use crate::kernel::scheduler::{SCHED, CURRENT_TASK_IDX};
            use crate::kernel::user_mode::CURRENT_SYSCALL_CTX;

            let parent_idx = CURRENT_TASK_IDX;

            // Capture the parent's context — child will resume at the same RIP
            // (instruction after int 0x80) but with rax = 0.
            let mut child_ctx = match CURRENT_SYSCALL_CTX {
                Some(ctx) => ctx,
                None      => return -1,
            };
            child_ctx.rax = 0; // child returns 0 from fork

            match crate::kernel::scheduler::fork_task(parent_idx, child_ctx) {
                Ok(child_pid) => child_pid as i64,
                Err(_)        => -4, // ENOMEM
            }
        }
    }

    fn waitpid_impl(&mut self, pid: u64) -> i64 {
        unsafe {
            use crate::kernel::scheduler::{SCHED, CURRENT_TASK_IDX, MAX_TASKS, TaskState};
            use crate::kernel::user_mode::CURRENT_SYSCALL_CTX;

            let target_pid = pid as u8;
            let parent_idx = CURRENT_TASK_IDX;
            let parent_pid = self.current_pid() as u8; // any thread may wait

            // Check if the child is already dead.
            let sched = &raw mut SCHED;
            for i in 0..MAX_TASKS {
                if (*sched).tasks[i].pid        == target_pid
                && (*sched).tasks[i].parent_pid == parent_pid
                {
                    if let TaskState::Dead(code) = (*sched).tasks[i].state {
                        (*sched).tasks[i].state   = TaskState::Empty;
                        (*sched).tasks[i].pid     = 0;
                        (*sched).tasks[i].parent_pid = 0;
                        return code;
                    }
                    // Child exists but still alive — fall through to block.
                    let ctx_opt = core::ptr::replace(&raw mut CURRENT_SYSCALL_CTX, None);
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
            use crate::kernel::scheduler::{SCHED, CURRENT_PROC_IDX};
            use crate::kernel::paging_allocator as pa;

            const USER_HEAP_BASE: u64 = 0x0100_0000; // 16 MB — well above code+stack
            const PAGE_SIZE:      u64 = 4096;

            let sched   = &raw mut SCHED;
            let idx     = CURRENT_PROC_IDX;
            let cr3     = (*sched).tasks[idx].cr3;
            let cur_end = {
                let h = (*sched).tasks[idx].heap_end;
                if h == 0 { USER_HEAP_BASE } else { h }
            };

            // brk(0) — query current break.
            if new_end == 0 {
                return cur_end as i64;
            }
            // Refuse to shrink below heap base or to move backwards (keep it simple).
            if new_end < USER_HEAP_BASE || new_end <= cur_end {
                return cur_end as i64;
            }

            // Map new pages from cur_end up to new_end.
            let first_page = (cur_end + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
            let last_page  = (new_end + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
            if last_page > first_page {
                let npages = ((last_page - first_page) / PAGE_SIZE) as usize;
                if pa::map_user_region_in(cr3, first_page, npages, true, false).is_err() {
                    return -4; // ENOMEM
                }
            }

            (*sched).tasks[idx].heap_end = new_end;
            new_end as i64
        }
    }

    fn mmap_anon(&mut self, _hint: u64, len: u64) -> i64 {
        if len == 0 { return -22; } // EINVAL
        unsafe {
            use crate::kernel::scheduler::{SCHED, CURRENT_PROC_IDX};
            use crate::kernel::paging_allocator as pa;

            let task  = &raw mut (*(&raw mut SCHED)).tasks[CURRENT_PROC_IDX];
            let pages = len.div_ceil(4096);
            let Some(base) = (*task).mmap.reserve(pages) else { return -12 }; // ENOMEM
            if pa::map_user_region_in((*task).cr3, base, pages as usize, true, false).is_err() {
                pa::unmap_user_region_in((*task).cr3, base, pages as usize);
                (*task).mmap.release(base, pages);
                return -12;
            }
            base as i64
        }
    }

    fn munmap_impl(&mut self, addr: u64, len: u64) -> i64 {
        if len == 0 || addr % 4096 != 0 { return -22; } // EINVAL
        // Only mmap memory can be unmapped here; this also bounds the walk.
        use crate::kernel::proc::mmap::{BASE, LIMIT};
        let end = addr.saturating_add(len).min(LIMIT);
        let addr = addr.max(BASE);
        if addr >= end { return 0; }
        unsafe {
            use crate::kernel::scheduler::{SCHED, CURRENT_PROC_IDX};
            use crate::kernel::paging_allocator as pa;

            let task  = &raw mut (*(&raw mut SCHED)).tasks[CURRENT_PROC_IDX];
            let pages = (end - addr).div_ceil(4096);
            pa::unmap_user_region_in((*task).cr3, addr, pages as usize);
            (*task).mmap.release(addr, pages);
            0
        }
    }

    fn kill_pid_sig(&mut self, pid: u64, signum: u8) -> i64 {
        let ok = unsafe { crate::kernel::scheduler::send_signal(pid as u8, signum) };
        unsafe { stop_if_killed(); }
        if ok { 0 } else { -3 }
    }

    fn getppid_impl(&mut self) -> i64 {
        unsafe {
            let sched = &raw const crate::kernel::scheduler::SCHED;
            let idx   = crate::kernel::scheduler::CURRENT_PROC_IDX;
            (*sched).tasks[idx].parent_pid as i64
        }
    }

    fn getpgid_impl(&mut self, pid: u32) -> i64 {
        unsafe {
            let sched = &raw const crate::kernel::scheduler::SCHED;
            let idx   = crate::kernel::scheduler::CURRENT_PROC_IDX;
            // pid == 0 means calling process
            let target = if pid == 0 {
                idx
            } else {
                let mut found = idx;
                for i in 0..crate::kernel::scheduler::MAX_TASKS {
                    if (*sched).tasks[i].pid == pid as u8 { found = i; break; }
                }
                found
            };
            let task = &(*sched).tasks[target];
            // pgid == 0 means same as pid
            let pgid = if task.pgid == 0 { task.pid } else { task.pgid };
            pgid as i64
        }
    }

    fn setpgid_impl(&mut self, pid: u32, pgid: u32) -> i64 {
        unsafe {
            let sched = &raw mut crate::kernel::scheduler::SCHED;
            let cur_idx = crate::kernel::scheduler::CURRENT_PROC_IDX;
            let cur_pid = (*sched).tasks[cur_idx].pid;
            let target_pid = if pid == 0 { cur_pid as u32 } else { pid };
            let new_pgid   = if pgid == 0 { target_pid as u8 } else { pgid as u8 };
            for i in 0..crate::kernel::scheduler::MAX_TASKS {
                if (*sched).tasks[i].pid == target_pid as u8 {
                    (*sched).tasks[i].pgid = new_pgid;
                    return 0;
                }
            }
            -3 // ESRCH
        }
    }

    fn getpgrp_impl(&mut self) -> i64 {
        self.getpgid_impl(0)
    }

    fn arch_prctl_impl(&mut self, code: u64, addr: u64) -> i64 {
        const ARCH_SET_GS: u64 = 0x1001;
        const ARCH_SET_FS: u64 = 0x1002;
        const ARCH_GET_FS: u64 = 0x1003;
        const ARCH_GET_GS: u64 = 0x1004;
        const IA32_FS_BASE: u32 = 0xC000_0100;
        const IA32_GS_BASE: u32 = 0xC000_0101;

        match code {
            ARCH_SET_FS => {
                let idx = unsafe { crate::kernel::scheduler::CURRENT_TASK_IDX };
                unsafe { crate::kernel::scheduler::SCHED.tasks[idx].fs_base = addr; }
                unsafe {
                    core::arch::asm!(
                        "wrmsr",
                        in("ecx") IA32_FS_BASE,
                        in("eax") addr as u32,
                        in("edx") (addr >> 32) as u32,
                        options(nostack, nomem)
                    );
                }
                0
            }
            ARCH_GET_FS => {
                if addr == 0 { return -14; } // EFAULT
                let idx = unsafe { crate::kernel::scheduler::CURRENT_TASK_IDX };
                let fs = unsafe { crate::kernel::scheduler::SCHED.tasks[idx].fs_base };
                unsafe { core::ptr::write_unaligned(addr as *mut u64, fs); }
                0
            }
            ARCH_SET_GS => {
                unsafe {
                    core::arch::asm!(
                        "wrmsr",
                        in("ecx") IA32_GS_BASE,
                        in("eax") addr as u32,
                        in("edx") (addr >> 32) as u32,
                        options(nostack, nomem)
                    );
                }
                0
            }
            ARCH_GET_GS => {
                if addr == 0 { return -14; } // EFAULT
                let gs: u64;
                unsafe {
                    let lo: u32;
                    let hi: u32;
                    core::arch::asm!(
                        "rdmsr",
                        in("ecx") IA32_GS_BASE,
                        out("eax") lo,
                        out("edx") hi,
                        options(nostack, nomem)
                    );
                    gs = (lo as u64) | ((hi as u64) << 32);
                    core::ptr::write_unaligned(addr as *mut u64, gs);
                }
                0
            }
            _ => -22, // EINVAL
        }
    }

    fn uname_impl(&mut self, buf_ptr: u64) -> i64 {
        // Linux utsname: 6 fields × 65 bytes each = 390 bytes.
        // Fields: sysname, nodename, release, version, machine, domainname.
        if buf_ptr == 0 { return -14; } // EFAULT
        let buf = buf_ptr as *mut u8;
        let field = 65usize;
        unsafe {
            let write_field = |offset: usize, s: &[u8]| {
                let dst = buf.add(offset);
                core::ptr::write_bytes(dst, 0, field);
                let n = s.len().min(field - 1);
                core::ptr::copy_nonoverlapping(s.as_ptr(), dst, n);
            };
            write_field(0,         b"OxideOS");
            write_field(field,     b"oxideos");
            write_field(field * 2, b"0.1.0");
            write_field(field * 3, b"#1 SMP");
            write_field(field * 4, b"x86_64");
            write_field(field * 5, b"(none)");
        }
        0
    }

    fn clock_gettime_impl(&mut self, clk_id: u64, tp_ptr: u64) -> i64 {
        if tp_ptr == 0 { return -14; } // EFAULT
        // PIT ticks (100 Hz) since boot.
        let ticks = unsafe { crate::kernel::timer::get_ticks() };
        // CLOCK_REALTIME (0) and CLOCK_REALTIME_COARSE (5) are wall-clock
        // time: the RTC, read once, plus the ticks since then. Everything
        // else is monotonic time since boot.
        let base = if clk_id == 0 || clk_id == 5 { realtime_base(ticks) } else { 0 };
        let secs  = base + ticks / 100;
        let nsecs = (ticks % 100) * 10_000_000;
        unsafe {
            core::ptr::write_unaligned(tp_ptr as *mut u64, secs);
            core::ptr::write_unaligned((tp_ptr + 8) as *mut u64, nsecs);
        }
        0
    }

    fn fcntl_impl(&mut self, fd: i32, cmd: u64, arg: u64) -> i64 {
        // F_GETFL=3 → return O_RDWR (2); F_SETFL=4 → return 0; others → 0.
        match cmd {
            1 => { // F_DUPFD: dup fd to first available ≥ arg
                unsafe {
                    use crate::kernel::scheduler::{SCHED, CURRENT_PROC_IDX};
                    let sched = &raw mut SCHED;
                    let idx   = CURRENT_PROC_IDX;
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
        unsafe { crate::kernel::net::socket::sys_socket(domain, type_, proto) }
    }

    unsafe fn bind_impl(&mut self, sfd: u64, addr_ptr: u64, addr_len: usize) -> i64 {
        unsafe { crate::kernel::net::socket::sys_bind(sfd as i64, addr_ptr as *const u8, addr_len) }
    }

    unsafe fn connect_impl(&mut self, sfd: u64, addr_ptr: u64, addr_len: usize) -> i64 {
        unsafe { crate::kernel::net::socket::sys_connect(sfd as i64, addr_ptr as *const u8, addr_len) }
    }

    fn listen_impl(&mut self, sfd: u64, backlog: i32) -> i64 {
        unsafe { crate::kernel::net::socket::sys_listen(sfd as i64, backlog) }
    }

    fn accept_impl(&mut self, sfd: u64) -> i64 {
        unsafe { crate::kernel::net::socket::sys_accept(sfd as i64) }
    }

    unsafe fn send_impl(&mut self, sfd: u64, buf_ptr: u64, len: usize, flags: u32) -> i64 {
        unsafe { crate::kernel::net::socket::sys_send(sfd as i64, buf_ptr as *const u8, len, flags) }
    }

    unsafe fn recv_impl(&mut self, sfd: u64, buf_ptr: u64, len: usize, flags: u32) -> i64 {
        unsafe { crate::kernel::net::socket::sys_recv(sfd as i64, buf_ptr as *mut u8, len, flags) }
    }

    fn close_socket_impl(&mut self, sfd: u64) -> i64 {
        unsafe { crate::kernel::net::socket::sys_close_socket(sfd as i64) }
    }

    unsafe fn sendto_impl(&mut self, sfd: u64, buf_ptr: u64, len: usize, flags: u32,
                          addr_ptr: u64, addr_len: usize) -> i64 {
        unsafe { crate::kernel::net::socket::sys_sendto(
            sfd as i64, buf_ptr as *const u8, len, flags,
            addr_ptr as *const u8, addr_len,
        )}
    }

    unsafe fn recvfrom_impl(&mut self, sfd: u64, buf_ptr: u64, len: usize, flags: u32,
                            addr_ptr: u64, addr_len_ptr: u64) -> i64 {
        unsafe { crate::kernel::net::socket::sys_recvfrom(
            sfd as i64, buf_ptr as *mut u8, len, flags,
            addr_ptr as *mut u8, addr_len_ptr as *mut u32,
        )}
    }

    fn getdents64_impl(&mut self, fd: i32, buf: &mut [u8]) -> i64 {
        // struct linux_dirent64: d_ino(8) d_off(8) d_reclen(2) d_type(1) d_name(n+1)
        // d_type: 4=DT_DIR, 8=DT_REG, 0=DT_UNKNOWN

        unsafe {
            use crate::kernel::scheduler::{SCHED, CURRENT_PROC_IDX};
            use crate::kernel::fs::ramfs::FdBackend;

            if fd < 0 || fd as usize >= crate::kernel::fs::ramfs::MAX_FD { return -9; }
            let sched = &raw mut SCHED;
            let idx = CURRENT_PROC_IDX;
            let entry = match (*sched).tasks[idx].fd_table.entries[fd as usize] {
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
            let idx   = crate::kernel::scheduler::CURRENT_PROC_IDX;
            let task  = &(*sched).tasks[idx];
            // As on Linux: NUL-terminated, and the length counts the NUL.
            let len   = task.cwd_len;
            if len + 1 > buf.len() { return -34; } // ERANGE
            buf[..len].copy_from_slice(&task.cwd[..len]);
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
            let out = buf_ptr as *mut crate::kernel::vfs::LinuxStat;
            let r = crate::kernel::vfs::vfs_stat_linux(path_str, out);
            if r == 0 && crate::kernel::kobj::is_bound(path_str.as_bytes()) {
                (*out).st_mode = crate::kernel::kobj::S_IFSOCK | (*out).st_mode & 0o7777;
            }
            r
        }
    }

    fn lseek_impl(&mut self, fd: i32, offset: i64, whence: u32) -> i64 {
        unsafe {
            use crate::kernel::scheduler::{SCHED, CURRENT_PROC_IDX};
            use crate::kernel::fs::ramfs::FdBackend;

            if fd < 0 || fd as usize >= crate::kernel::fs::ramfs::MAX_FD { return -9; }
            let sched = &raw mut SCHED;
            let idx   = CURRENT_PROC_IDX;
            let entry = match (*sched).tasks[idx].fd_table.entries[fd as usize] {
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
        let mut total: i64 = 0;
        for i in 0..iovcnt as u64 {
            let iov_entry = iov_ptr + i * 16;
            let base = unsafe { core::ptr::read_unaligned(iov_entry as *const u64) };
            let len  = unsafe { core::ptr::read_unaligned((iov_entry + 8) as *const u64) };
            if len == 0 { continue; }
            let buf = unsafe { core::slice::from_raw_parts_mut(base as *mut u8, len as usize) };
            // Wait only before the first byte: a wait restarts the whole call.
            let r = if total == 0 { self.fs_read(fd, buf) } else { self.read_now(fd, buf) };
            if r < 0 { return if total > 0 { total } else { r }; }
            total += r;
            if r < len as i64 { break; }
        }
        total
    }

    fn writev_impl(&mut self, fd: i32, iov_ptr: u64, iovcnt: u32) -> i64 {
        let mut total: i64 = 0;
        for i in 0..iovcnt as u64 {
            let iov_entry = iov_ptr + i * 16;
            let base = unsafe { core::ptr::read_unaligned(iov_entry as *const u64) };
            let len  = unsafe { core::ptr::read_unaligned((iov_entry + 8) as *const u64) };
            if len == 0 { continue; }
            let buf = unsafe { core::slice::from_raw_parts(base as *const u8, len as usize) };
            // Like write(2): stdout/stderr go to the console unless redirected.
            // Wait only before the first byte: a wait restarts the whole call.
            let mut r = if total == 0 { self.fs_write_file(fd, buf) } else { self.write_now(fd, buf) };
            if (fd == 1 || fd == 2) && r == crate::kernel::fs::EBADF {
                self.write_console(buf);
                r = len as i64;
            }
            if r < 0 { return if total > 0 { total } else { r }; }
            total += r;
            if r < len as i64 { break; }
        }
        total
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
            use crate::kernel::scheduler::{SCHED, CURRENT_PROC_IDX};
            use crate::kernel::fs::ramfs::{FdEntry, MAX_FD};
            if fd < 0 || fd as usize >= MAX_FD { return -9; }
            let sched = &raw mut SCHED;
            let idx = CURRENT_PROC_IDX;
            let entry = match (*sched).tasks[idx].fd_table.entries[fd as usize] {
                None => return -9,
                Some(e) => e,
            };
            // Lowest unused fd. An empty slot among the first three isn't: it is
            // the terminal.
            for new_fd in 3..MAX_FD {
                if (*sched).tasks[idx].fd_table.entries[new_fd].is_none() {
                    entry.addref();
                    (*sched).tasks[idx].fd_table.entries[new_fd] = Some(FdEntry { cloexec: false, ..entry });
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
    fn fdatasync_impl(&mut self, _fd: i32) -> i64 { self.sync_impl() }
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
        // Return RLIM_INFINITY for all resources
        if rlim_ptr == 0 { return -22; }
        const RLIM_INF: u64 = u64::MAX;
        unsafe {
            core::ptr::write_unaligned(rlim_ptr as *mut u64, RLIM_INF);
            core::ptr::write_unaligned((rlim_ptr + 8) as *mut u64, RLIM_INF);
        }
        let _ = resource;
        0
    }

    fn getrusage_impl(&mut self, _who: i32, buf_ptr: u64) -> i64 {
        // struct rusage is 144 bytes — zero it out
        if buf_ptr == 0 { return -22; }
        unsafe {
            core::ptr::write_bytes(buf_ptr as *mut u8, 0, 144);
        }
        0
    }

    fn sysinfo_impl(&mut self, buf_ptr: u64) -> i64 {
        // struct sysinfo (Linux) = 112 bytes
        if buf_ptr == 0 { return -22; }
        unsafe {
            core::ptr::write_bytes(buf_ptr as *mut u8, 0, 112);
            // uptime at offset 0 (i64), totalram at 8 (u64)
            let ticks = crate::kernel::timer::get_ticks();
            core::ptr::write_unaligned(buf_ptr as *mut i64, (ticks / 100) as i64);
            core::ptr::write_unaligned((buf_ptr + 8) as *mut u64, 128 * 1024 * 1024); // 128MB total
            core::ptr::write_unaligned((buf_ptr + 16) as *mut u64, 64 * 1024 * 1024); // 64MB free
            core::ptr::write_unaligned((buf_ptr + 104) as *mut u32, 4096); // mem_unit
        }
        0
    }

    fn pread64_impl(&mut self, fd: i32, buf_ptr: u64, count: u64, offset: i64) -> i64 {
        // Save position, seek, read, restore
        let saved = self.lseek_impl(fd, 0, 1); // SEEK_CUR
        if saved < 0 { return saved; }
        let r = self.lseek_impl(fd, offset, 0); // SEEK_SET
        if r < 0 { return r; }
        let buf = unsafe { core::slice::from_raw_parts_mut(buf_ptr as *mut u8, count as usize) };
        let n = self.fs_read(fd, buf);
        let _ = self.lseek_impl(fd, saved, 0); // restore
        n
    }

    fn pwrite64_impl(&mut self, fd: i32, buf_ptr: u64, count: u64, offset: i64) -> i64 {
        let saved = self.lseek_impl(fd, 0, 1);
        if saved < 0 { return saved; }
        let r = self.lseek_impl(fd, offset, 0);
        if r < 0 { return r; }
        let buf = unsafe { core::slice::from_raw_parts(buf_ptr as *const u8, count as usize) };
        let n = self.fs_write_file(fd, buf);
        let _ = self.lseek_impl(fd, saved, 0);
        n
    }

    fn fstat_impl(&mut self, fd: i32, buf_ptr: u64) -> i64 {
        unsafe {
            use crate::kernel::scheduler::{SCHED, CURRENT_PROC_IDX};
            use crate::kernel::fs::ramfs::FdBackend;
            use crate::kernel::vfs::{LinuxStat, S_IFIFO};

            if fd < 0 || fd as usize >= crate::kernel::fs::ramfs::MAX_FD { return -9; }
            let sched = &raw const SCHED;
            let idx   = CURRENT_PROC_IDX;
            let entry = match (*sched).tasks[idx].fd_table.entries[fd as usize] {
                None    => return -9,
                Some(e) => e,
            };
            let out = buf_ptr as *mut LinuxStat;
            *out = LinuxStat::zeroed();

            match entry.backend {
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
                    *out = LinuxStat::fill_dir(600 + fd as u64);
                    0
                }
                FdBackend::Object => {
                    let (mode, size) = crate::kernel::kobj::mode_and_size(entry.raw_fd);
                    *out = LinuxStat::fill_file(size, entry.raw_fd as u64 + 1);
                    (*out).st_dev  = 6;
                    (*out).st_mode = mode;
                    0
                }
            }
        }
    }

    fn poll_impl(&mut self, fds_ptr: u64, nfds: u64, timeout_ms: i64) -> i64 {
        use crate::kernel::fs::ramfs::{FdBackend, MAX_FD};
        use crate::kernel::scheduler::{SCHED, CURRENT_PROC_IDX};
        use super::syscall_core::TIMER_HZ;

        #[repr(C)]
        struct PollFd { fd: i32, events: i16, revents: i16 }
        const POLLIN:  i16 = 0x0001;
        const POLLOUT: i16 = 0x0004;
        const POLLHUP: i16 = 0x0010;

        let n = nfds as usize;
        if n == 0 { return 0; }
        if n > 64 || fds_ptr < 0x1000 { return -22; } // EINVAL / EFAULT

        let fds = unsafe {
            core::slice::from_raw_parts_mut(fds_ptr as *mut PollFd, n)
        };

        let mut ready = 0i64;
        unsafe {
            let sched = &raw const SCHED;
            let task  = &(*sched).tasks[CURRENT_PROC_IDX];

            for pfd in fds.iter_mut() {
                pfd.revents = 0;
                let fd = pfd.fd;
                if fd < 0 { continue; }

                // Socket FDs (fd >= 200)
                if fd >= 200 {
                    if (pfd.events & POLLIN) != 0
                        && crate::kernel::net::socket::socket_read_ready(fd as i64)
                    {
                        pfd.revents |= POLLIN;
                    }
                    if (pfd.events & POLLOUT) != 0 { pfd.revents |= POLLOUT; }
                    if pfd.revents != 0 { ready += 1; }
                    continue;
                }

                if fd as usize >= MAX_FD { continue; }

                let entry = match task.fd_table.entries[fd as usize] {
                    None    => { pfd.revents = POLLHUP; ready += 1; continue; }
                    Some(e) => e,
                };

                match entry.backend {
                    FdBackend::DevTty => {
                        if (pfd.events & POLLIN) != 0
                            && crate::kernel::stdin::available() > 0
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
                    FdBackend::Object => {
                        use crate::kernel::kobj::{readiness, Source};
                        let bits = readiness(Source::Object(entry.raw_fd)).bits as i16;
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
        let ticks = if timeout_ms < 0 {
            2  // ~20 ms at 100 Hz: yield so other tasks can produce data
        } else {
            ((timeout_ms as u64 * TIMER_HZ) / 1000).max(1)
        };
        self.sleep_until_tick(self.current_ticks() + ticks);
        0  // reached only in busy-wait fallback
    }

    // ── select() ──────────────────────────────────────────────────────────────
    // fd_set is 128 bytes (1024 bits). We look at the first 64 file descriptors.
    // Input fd_sets are snapshotted, cleared, then repopulated with ready fds.
    fn select_impl(&mut self, nfds: u64, read_ptr: u64, write_ptr: u64,
                   _except_ptr: u64, timeout_ptr: u64) -> i64 {
        use crate::kernel::fs::ramfs::{FdBackend, MAX_FD};
        use crate::kernel::scheduler::{SCHED, CURRENT_PROC_IDX};
        use crate::kernel::syscall_core::TIMER_HZ;

        if nfds > 1024 { return -22; } // EINVAL

        // Parse struct timeval { tv_sec: i64, tv_usec: i64 }
        let timeout_ms: i64 = if timeout_ptr == 0 {
            -1 // NULL → block
        } else if timeout_ptr < 0x1000 {
            return -22;
        } else {
            unsafe {
                let tv_sec  = *(timeout_ptr as *const i64);
                let tv_usec = *((timeout_ptr + 8) as *const i64);
                tv_sec * 1000 + tv_usec / 1000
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
        let ticks = if timeout_ms < 0 {
            2u64
        } else {
            ((timeout_ms as u64 * TIMER_HZ) / 1000).max(1)
        };
        self.sleep_until_tick(self.current_ticks() + ticks);
        0
    }

    fn dup2_impl(&mut self, old_fd: i32, new_fd: i32) -> i64 {
        unsafe {
            let sched = &raw mut crate::kernel::scheduler::SCHED;
            let idx   = crate::kernel::scheduler::CURRENT_PROC_IDX;
            (*sched).tasks[idx].fd_table.dup2(old_fd, new_fd)
        }
    }

    fn ioctl_impl(&mut self, fd: i32, request: u64, arg: u64) -> i64 {
        unsafe { crate::kernel::tty::ioctl(fd, request, arg) }
    }

    fn chmod_impl(&mut self, path: &[u8], mode: u16) -> i64 {
        let path_str = match core::str::from_utf8(path) {
            Ok(s)  => s,
            Err(_) => return -22,
        };
        let path_str = &match crate::kernel::vfs::locate(path_str, true) { Ok(p) => p, Err(e) => return e };
        if let crate::kernel::vfs::Resolved::Ext2 { .. } = crate::kernel::vfs::resolve(path_str) {
            return unsafe { crate::kernel::ext2::chmod(path_str.as_bytes(), mode) };
        }
        match unsafe { crate::kernel::fs::ramfs::RAMFS.get() } {
            None     => -2,
            Some(fs) => {
                match fs.resolve(path_str) {
                    None      => -7, // ENOENT
                    Some(idx) => {
                        let fs_mut = unsafe {
                            &mut *(fs as *const _ as *mut crate::kernel::fs::ramfs::RamFs)
                        };
                        fs_mut.inodes[idx].mode = mode;
                        0
                    }
                }
            }
        }
    }

    fn chown_impl(&mut self, path: &[u8], uid: u32, gid: u32) -> i64 {
        let path_str = match core::str::from_utf8(path) {
            Ok(s)  => s,
            Err(_) => return -22,
        };
        let path_str = &match crate::kernel::vfs::locate(path_str, true) { Ok(p) => p, Err(e) => return e };
        if let crate::kernel::vfs::Resolved::Ext2 { .. } = crate::kernel::vfs::resolve(path_str) {
            return unsafe { crate::kernel::ext2::chown(path_str.as_bytes(), uid, gid) };
        }
        match unsafe { crate::kernel::fs::ramfs::RAMFS.get() } {
            None     => -2,
            Some(fs) => {
                match fs.resolve(path_str) {
                    None      => -7,
                    Some(idx) => {
                        let fs_mut = unsafe {
                            &mut *(fs as *const _ as *mut crate::kernel::fs::ramfs::RamFs)
                        };
                        fs_mut.inodes[idx].uid = uid;
                        fs_mut.inodes[idx].gid = gid;
                        0
                    }
                }
            }
        }
    }

    fn unlink_impl(&mut self, path: &[u8]) -> i64 {
        let path_str = match core::str::from_utf8(path) { Ok(s) => s, Err(_) => return -22 };
        let path_str = &match crate::kernel::vfs::locate(path_str, false) { Ok(p) => p, Err(e) => return e };
        let r = Self::unlink_file(path_str);
        if r == 0 { crate::kernel::kobj::on_unlink(path_str); }
        r
    }

    fn rename_impl(&mut self, old_path: &[u8], new_path: &[u8]) -> i64 {
        let old = match core::str::from_utf8(old_path) { Ok(s) => s, Err(_) => return -22 };
        let new = match core::str::from_utf8(new_path) { Ok(s) => s, Err(_) => return -22 };
        let old = &match crate::kernel::vfs::locate(old, false) { Ok(p) => p, Err(e) => return e };
        let new = &match crate::kernel::vfs::locate(new, false) { Ok(p) => p, Err(e) => return e };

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
            return unsafe { crate::kernel::ext2::rename(old.as_bytes(), new.as_bytes()) };
        }

        if old_fat != new_fat || old_ext2 != new_ext2 { return -18; } // EXDEV: can't move across filesystems

        match unsafe { crate::kernel::fs::ramfs::RAMFS.get() } {
            None => -2,
            Some(fs) => match fs.rename(old, new) { Ok(()) => 0, Err(e) => e },
        }
    }

    fn truncate_impl(&mut self, fd: i32, length: u64) -> i64 {
        unsafe {
            use crate::kernel::scheduler::{SCHED, CURRENT_PROC_IDX};
            use crate::kernel::fs::ramfs::{FdBackend, RAMFS};

            if fd < 0 || fd as usize >= crate::kernel::fs::ramfs::MAX_FD { return -9; }
            let sched = &raw const SCHED;
            let idx   = CURRENT_PROC_IDX;
            let entry = match (*sched).tasks[idx].fd_table.entries[fd as usize] {
                None    => return -9,
                Some(e) => e,
            };
            match entry.backend {
                FdBackend::RamFS => {
                    if let Some(fs) = RAMFS.get() {
                        fs.truncate_by_idx(entry.inode_idx, length as usize);
                        0
                    } else { -2 }
                }
                FdBackend::Ext2 => crate::kernel::ext2::truncate(entry.raw_fd, length),
                FdBackend::Object => crate::kernel::kobj::resize(entry.raw_fd, length),
                _ => -38, // ENOTSOCK — not a regular file
            }
        }
    }

    fn getenv_impl(&mut self, key: &[u8], buf: &mut [u8]) -> i64 {
        match crate::kernel::env::getenv(key) {
            None => -7, // ENOENT
            Some(val) => {
                let n = val.len().min(buf.len());
                buf[..n].copy_from_slice(&val[..n]);
                n as i64
            }
        }
    }

    fn setenv_impl(&mut self, key: &[u8], val: &[u8]) -> i64 {
        if crate::kernel::env::setenv(key, val) { 0 } else { -1 }
    }

    fn shmget_impl(&mut self, key: u32, size: u64, flags: u32) -> i64 {
        unsafe { crate::kernel::shm::shmget(key, size, flags) }
    }

    fn shmat_impl(&mut self, shmid: u32, _addr_hint: u64) -> i64 {
        unsafe {
            use crate::kernel::scheduler::{SCHED, CURRENT_PROC_IDX};
            let sched = &raw mut SCHED;
            let idx   = CURRENT_PROC_IDX;
            let cr3   = (*sched).tasks[idx].cr3;
            let att   = &raw mut (*sched).tasks[idx].shm_attaches;
            crate::kernel::shm::shmat(shmid, &mut *att, cr3)
        }
    }

    fn shmdt_impl(&mut self, addr: u64) -> i64 {
        unsafe {
            use crate::kernel::scheduler::{SCHED, CURRENT_PROC_IDX};
            let sched = &raw mut SCHED;
            let idx   = CURRENT_PROC_IDX;
            let att   = &raw mut (*sched).tasks[idx].shm_attaches;
            crate::kernel::shm::shmdt(addr, &mut *att)
        }
    }

    fn sigaction_impl(&mut self, signum: u32, handler: u64, old_ptr: u64) -> i64 {
        use crate::kernel::scheduler::{SCHED, CURRENT_PROC_IDX, NSIG};
        if signum == 0 || signum as usize >= NSIG { return -22; } // EINVAL
        unsafe {
            let sched = &raw mut SCHED;
            let idx   = CURRENT_PROC_IDX;
            let prev  = (*sched).tasks[idx].signal_handlers[signum as usize];
            if old_ptr != 0 {
                if let Err(_) = crate::kernel::syscall_core::validate_user_range(old_ptr, 8) {
                    return -14; // EFAULT
                }
                core::ptr::write_unaligned(old_ptr as *mut u64, prev);
            }
            (*sched).tasks[idx].signal_handlers[signum as usize] = handler;
        }
        0
    }

    fn sigreturn_impl(&mut self) -> i64 {
        use crate::kernel::scheduler::{SCHED, CURRENT_TASK_IDX, SignalFrame};
        use crate::kernel::paging_allocator;
        unsafe {
            let sched = &raw mut SCHED;
            let idx   = CURRENT_TASK_IDX;
            let task  = &raw mut (*sched).tasks[idx];
            let cr3   = (*task).cr3;

            // RSP currently points at the saved SignalFrame.
            let rsp = (*task).ctx.rsp;
            let frame_size = core::mem::size_of::<SignalFrame>() as u64;

            // Read the frame from user memory via a temporary CR3 switch.
            let mut frame = SignalFrame {
                rip: 0, rax: 0, rbx: 0, rcx: 0, rdx: 0,
                rsi: 0, rdi: 0, r8:  0, r9:  0, r10: 0,
                r11: 0, r12: 0, r13: 0, r14: 0, r15: 0,
                rbp: 0, rflags: 0,
            };
            {
                let saved_cr3: u64;
                core::arch::asm!("mov {}, cr3", out(reg) saved_cr3, options(nostack, nomem));
                core::arch::asm!("mov cr3, {}", in(reg) cr3, options(nostack, nomem));
                core::ptr::copy_nonoverlapping(
                    rsp as *const u8,
                    &raw mut frame as *mut u8,
                    frame_size as usize,
                );
                core::arch::asm!("mov cr3, {}", in(reg) saved_cr3, options(nostack, nomem));
            }

            // Restore all general-purpose registers and RIP.
            (*task).ctx.rip    = frame.rip;
            (*task).ctx.rax    = frame.rax;
            (*task).ctx.rbx    = frame.rbx;
            (*task).ctx.rcx    = frame.rcx;
            (*task).ctx.rdx    = frame.rdx;
            (*task).ctx.rsi    = frame.rsi;
            (*task).ctx.rdi    = frame.rdi;
            (*task).ctx.r8     = frame.r8;
            (*task).ctx.r9     = frame.r9;
            (*task).ctx.r10    = frame.r10;
            (*task).ctx.r11    = frame.r11;
            (*task).ctx.r12    = frame.r12;
            (*task).ctx.r13    = frame.r13;
            (*task).ctx.r14    = frame.r14;
            (*task).ctx.r15    = frame.r15;
            (*task).ctx.rbp    = frame.rbp;
            (*task).ctx.rflags = frame.rflags;
            // Pop frame + return address (8 bytes) off the stack.
            (*task).ctx.rsp    = rsp + frame_size + 8;

            // Restore signal mask if we were in sigsuspend.
            if (*task).in_sigsuspend {
                (*task).in_sigsuspend = false;
                (*task).signal_mask   = (*task).saved_signal_mask;
            }
        }
        0
    }

    fn sigprocmask_impl(&mut self, how: u32, set_ptr: u64, old_ptr: u64) -> i64 {
        use crate::kernel::scheduler::{SCHED, CURRENT_TASK_IDX, SIGKILL, SIGSTOP,
                                       SIG_BLOCK, SIG_UNBLOCK, SIG_SETMASK};
        unsafe {
            let sched = &raw mut SCHED;
            let idx   = CURRENT_TASK_IDX;
            let task  = &raw mut (*sched).tasks[idx];

            // Write old mask (8-byte sigset_t on x86-64) if caller wants it.
            if old_ptr != 0 {
                let old = (*task).signal_mask as u64;
                core::ptr::write_unaligned(old_ptr as *mut u64, old);
            }

            if set_ptr != 0 {
                // sigset_t is 8 bytes on x86-64 Linux; we use the low 32 bits.
                let raw = core::ptr::read_unaligned(set_ptr as *const u64) as u32;
                // SIGKILL and SIGSTOP can never be blocked.
                let unkillable = (1u32 << (SIGKILL as u32 - 1)) | (1u32 << (SIGSTOP as u32 - 1));
                let new_mask = raw & !unkillable;
                match how {
                    SIG_BLOCK   => (*task).signal_mask |= new_mask,
                    SIG_UNBLOCK => (*task).signal_mask &= !new_mask,
                    SIG_SETMASK => (*task).signal_mask  = new_mask,
                    _ => return -22, // EINVAL
                }
            }
        }
        0
    }

    fn alarm_impl(&mut self, seconds: u32) -> i64 {
        use crate::kernel::scheduler::{SCHED, CURRENT_PROC_IDX};
        unsafe {
            let sched = &raw mut SCHED;
            let idx   = CURRENT_PROC_IDX;
            let task  = &raw mut (*sched).tasks[idx];
            let now   = crate::kernel::timer::get_ticks();

            // Compute remaining seconds on any existing alarm.
            let remaining = if (*task).alarm_deadline > now {
                ((*task).alarm_deadline - now) / 100
            } else {
                0
            };

            if seconds == 0 {
                (*task).alarm_deadline = 0; // cancel alarm
            } else {
                (*task).alarm_deadline = now + (seconds as u64 * 100); // 100 Hz timer
            }

            remaining as i64
        }
    }

    fn sigpending_impl(&mut self, set_ptr: u64, _sigset_size: u64) -> i64 {
        use crate::kernel::scheduler::{SCHED, CURRENT_TASK_IDX};
        if set_ptr == 0 { return -14; } // EFAULT
        unsafe {
            let sched = &raw mut SCHED;
            let idx   = CURRENT_TASK_IDX;
            let task  = &raw mut (*sched).tasks[idx];
            // Only signals that are both pending AND blocked are "pending" per POSIX.
            let pending = ((*task).pending_signals & (*task).signal_mask) as u64;
            core::ptr::write_unaligned(set_ptr as *mut u64, pending);
        }
        0
    }

    fn sigsuspend_impl(&mut self, mask_ptr: u64, _sigset_size: u64) -> i64 {
        use crate::kernel::scheduler::{SCHED, CURRENT_TASK_IDX, TaskState, SIGKILL, SIGSTOP};
        unsafe {
            let sched = &raw mut SCHED;
            let idx   = CURRENT_TASK_IDX;
            let task  = &raw mut (*sched).tasks[idx];

            // Read the new temporary mask (8-byte sigset_t).
            let raw_mask = if mask_ptr != 0 {
                core::ptr::read_unaligned(mask_ptr as *const u64) as u32
            } else {
                0
            };
            let unkillable = (1u32 << (SIGKILL as u32 - 1)) | (1u32 << (SIGSTOP as u32 - 1));
            let effective = raw_mask & !unkillable;

            // Save current mask for restoration after signal handler returns.
            (*task).saved_signal_mask = (*task).signal_mask;
            (*task).in_sigsuspend     = true;
            (*task).signal_mask       = effective;

            // Put the task to sleep; send_signal will wake it when a signal arrives.
            (*task).state = TaskState::Sleeping(u64::MAX / 2);
        }
        -4 // EINTR — returned after signal wakes us and handler runs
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
            let idx   = crate::kernel::scheduler::CURRENT_PROC_IDX;
            (*sched).tasks[idx].fd_table.close(fd)
        }
    }

    fn fs_read(&mut self, fd: i32, buf: &mut [u8]) -> i64 {
        if let Some(p) = pipe_raw_fd(fd) {
            if !buf.is_empty() && unsafe { crate::kernel::pipe::read_would_block(p) } {
                unsafe { wait_for_change_and_restart_syscall(); }
            }
        }
        let r = self.read_now(fd, buf);
        if let (EAGAIN, Some(id)) = (r, object_id(fd)) { unsafe { super::linux::wait_for_object(id); } }
        r
    }

    fn fs_write_file(&mut self, fd: i32, buf: &[u8]) -> i64 {
        if let Some(p) = pipe_raw_fd(fd) {
            if unsafe { crate::kernel::pipe::write_would_block(p, buf.len()) } {
                unsafe { wait_for_change_and_restart_syscall(); }
            }
        }
        let r = self.write_now(fd, buf);
        if let (EAGAIN, Some(id)) = (r, object_id(fd)) { unsafe { super::linux::wait_for_object(id); } }
        r
    }

    fn pipe_alloc(&mut self, read_fd_ptr: u64, write_fd_ptr: u64) -> i64 {
        unsafe {
            let (raw_r, raw_w) = match crate::kernel::pipe::alloc() {
                Some(pair) => pair,
                None       => return -6, // EAGAIN: out of raw pipes
            };
            let sched = &raw mut crate::kernel::scheduler::SCHED;
            let idx   = crate::kernel::scheduler::CURRENT_PROC_IDX;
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
                &raw mut crate::kernel::user_mode::CURRENT_SYSCALL_CTX,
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
    fn clipboard_set_impl(&mut self, data: &[u8]) -> i64 {
        crate::gui::clipboard::set(data);
        0
    }

    #[cfg(feature = "gui")]
    fn clipboard_get_impl(&mut self, out: &mut [u8]) -> i64 {
        crate::gui::clipboard::read_into(out) as i64
    }

    /// `what` 0: target disk size in sectors. 1: whether it can be updated.
    fn install_query_impl(&mut self, what: u64) -> i64 {
        use crate::kernel::installer;
        match what {
            1 => unsafe { installer::existing_install() }.is_some() as i64,
            _ => installer::target_sectors(),
        }
    }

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
    unsafe { [*(ptr as *const u64), *((ptr + 8) as *const u64)] }
}

/// Zero the entire fd_set (128 bytes).
fn clear_fdset(ptr: u64) {
    if ptr == 0 || ptr < 0x1000 { return; }
    unsafe { core::ptr::write_bytes(ptr as *mut u8, 0, 128); }
}

/// Set a single bit in an fd_set.
fn set_fdset_bit(ptr: u64, fd: usize) {
    if ptr == 0 || ptr < 0x1000 { return; }
    unsafe {
        let word = fd / 64;
        let bit  = fd % 64;
        let p = (ptr as *mut u64).add(word);
        *p |= 1u64 << bit;
    }
}

/// Returns true if the given fd has data available for reading right now.
fn fd_read_ready(fd: usize) -> bool {
    use crate::kernel::fs::ramfs::{FdBackend, MAX_FD};
    use crate::kernel::scheduler::{SCHED, CURRENT_PROC_IDX};

    if fd >= 200 {
        return unsafe { crate::kernel::net::socket::socket_read_ready(fd as i64) };
    }
    if fd >= MAX_FD { return false; }
    unsafe {
        let sched = &raw const SCHED;
        let task  = &(*sched).tasks[CURRENT_PROC_IDX];
        match task.fd_table.entries[fd] {
            None    => true, // closed fd is "readable" (returns EOF)
            Some(e) => match e.backend {
                FdBackend::DevTty =>
                    crate::kernel::stdin::available() > 0,
                FdBackend::Pipe if !e.writable =>
                    crate::kernel::pipe::read_ready(e.raw_fd),
                FdBackend::Object => {
                    use crate::kernel::kobj::{readiness, Source, HUP, IN};
                    readiness(Source::Object(e.raw_fd)).bits & (IN | HUP) != 0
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
    use crate::kernel::scheduler::{SCHED, CURRENT_PROC_IDX};
    let task  = unsafe { &(*(&raw const SCHED)).tasks[CURRENT_PROC_IDX] };
    let entry = (*task.fd_table.entries.get(usize::try_from(fd).ok()?)?)?;
    (entry.backend == FdBackend::Pipe).then_some(entry.raw_fd)
}

const EAGAIN: i64 = crate::kernel::kobj::EAGAIN;

/// The kernel object behind the calling task's `fd`, if it is one.
fn object_id(fd: i32) -> Option<crate::kernel::kobj::Id> {
    use crate::kernel::fs::ramfs::FdBackend;
    use crate::kernel::scheduler::{SCHED, CURRENT_PROC_IDX};
    let task  = unsafe { &(*(&raw const SCHED)).tasks[CURRENT_PROC_IDX] };
    let entry = (*task.fd_table.entries.get(usize::try_from(fd).ok()?)?)?;
    (entry.backend == FdBackend::Object).then_some(entry.raw_fd)
}

/// Do not go back to a process that has just killed itself.
unsafe fn stop_if_killed() {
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
    use crate::kernel::user_mode::CURRENT_SYSCALL_CTX;
    if let Some(ctx) = unsafe { core::ptr::replace(&raw mut CURRENT_SYSCALL_CTX, None) } {
        let wake = unsafe { crate::kernel::timer::get_ticks() } + 1;
        unsafe { crate::kernel::scheduler::sleep_and_restart_syscall(wake, ctx) };
    }
}

/// The same, but sleep until something happens to a pipe or kernel object.
unsafe fn wait_for_change_and_restart_syscall() {
    use crate::kernel::user_mode::CURRENT_SYSCALL_CTX;
    if let Some(ctx) = unsafe { core::ptr::replace(&raw mut CURRENT_SYSCALL_CTX, None) } {
        unsafe { crate::kernel::scheduler::wait_for_event(u64::MAX, u64::MAX, 0, ctx) };
    }
}

// ── exec helpers (not part of the trait; called via exec_program) ─────────

impl KernelRuntime {
    /// Remove the file at an absolute path.
    pub(super) fn unlink_file(path_str: &str) -> i64 {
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
                    Ok(removed_idx) => {
                        // Fix up open FD tables in all tasks.
                        crate::kernel::scheduler::on_ramfs_inode_removed(removed_idx);
                        0
                    }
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
            let idx   = crate::kernel::scheduler::CURRENT_PROC_IDX;
            let fdt   = &raw mut (*sched).tasks[idx].fd_table;
            match crate::kernel::fs::ramfs::RAMFS.get() {
                Some(fs) => (*fdt).read_fd(fs, fd, buf),
                None     => -2,
            }
        }
    }

    /// Write without waiting for room in a pipe.
    fn write_now(&mut self, fd: i32, buf: &[u8]) -> i64 {
        // FdTable::write_fd handles all backends.
        // For fd=1/2 with no FdTable entry, returns EBADF; caller falls back to console.
        unsafe {
            let sched = &raw mut crate::kernel::scheduler::SCHED;
            let idx   = crate::kernel::scheduler::CURRENT_PROC_IDX;
            let fdt   = &raw mut (*sched).tasks[idx].fd_table;
            match crate::kernel::fs::ramfs::RAMFS.get() {
                Some(fs) => (*fdt).write_fd(fs, fd, buf),
                None     => -2,
            }
        }
    }

    /// exec for native programs: `args` is separated by blanks, argv[0] is the
    /// program's name, and the environment is the system's.
    fn exec_native(&mut self, path: &[u8], args: &[u8]) -> i64 {
        let path = path.trim_ascii_end();
        let name = path.rsplit(|&b| b == b'/').next().unwrap_or(path);
        let mut argv = alloc::vec![name];
        argv.extend(args.split(u8::is_ascii_whitespace).filter(|a| !a.is_empty()));
        let mut exe = ProgramName::new();
        let image = match Self::load_program(path, &argv, &mut exe) {
            Ok((binary, argv)) => {
                let argv: alloc::vec::Vec<&[u8]> = argv.iter().map(|a| &a[..]).collect();
                unsafe { crate::kernel::proc::image::build_native(&binary, &argv) }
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
    ) -> Result<(alloc::borrow::Cow<'static, [u8]>, alloc::vec::Vec<alloc::vec::Vec<u8>>), i64> {
        use alloc::vec::Vec;
        const ELOOP: i64 = -40;
        let mut path: Vec<u8> = path.into();
        let mut argv: Vec<Vec<u8>> = argv.iter().map(|a| a.to_vec()).collect();
        for _ in 0..5 {
            let binary = Self::find_program(&path).ok_or(crate::kernel::fs::ENOENT)?;
            let Some(line) = binary.strip_prefix(b"#!") else {
                exe.set(&path);
                return Ok((binary, argv));
            };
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

    /// The bytes of the program that `path` names. A bare name means a built-in
    /// program first, then what is installed; a path means the file there, and
    /// only if there is none the built-in program that `/bin/<name>` stands for.
    fn find_program(path: &[u8]) -> Option<alloc::borrow::Cow<'static, [u8]>> {
        use alloc::format;
        use crate::kernel::fs::rootfs;
        use crate::kernel::programs::find as built_in;
        const DIRS: [&str; 5] = ["/bin", "/usr/bin", "/sbin", "/usr/sbin", "/usr/local/bin"];
        let path = core::str::from_utf8(path).ok()?.trim_end_matches('\0');
        let installed = |path: &str| rootfs::read(path).filter(|d| !d.is_empty()).map(Into::into);

        // 1. The built-in programs and the root filesystem.
        let abs = if path.contains('/') { crate::kernel::vfs::locate(path, true).ok()? } else { format!("/bin/{path}") };
        let found = if path.contains('/') {
            let name = path.trim_start_matches('/');
            let name = name.strip_prefix("usr/").unwrap_or(name);
            installed(&abs).or_else(|| built_in(name.strip_prefix("bin/").unwrap_or(name)).map(Into::into))
        } else {
            built_in(path).map(Into::into).or_else(|| DIRS.iter().find_map(|d| installed(&format!("{d}/{path}"))))
        };
        if found.is_some() { return found; }

        // 2. FAT16
        if abs.starts_with("/disk/") { return Self::read_fat(&abs).map(Into::into); }

        // 3. PATH fallback: bare names (e.g. "python3") are looked up on the
        // FAT disk as `/disk/<name>` and `/disk/<name>.elf`. This lets large
        // optional interpreters (CPython, etc.) ship as plain files on the
        // disk image instead of being baked into the kernel binary.
        if path.contains('/') { return None; }
        Self::read_fat(&format!("/disk/{path}"))
            .or_else(|| Self::read_fat(&format!("/disk/{path}.elf")))
            .map(Into::into)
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

    /// Replace the current program with `image`. On success this never returns.
    fn exec_image(
        &mut self, path: &[u8],
        image: Result<crate::kernel::proc::image::Image, crate::kernel::elf_loader::LoadError>,
        keep_files: bool,
    ) -> i64 {
        use crate::kernel::elf_loader::LoadError;
        use crate::kernel::scheduler::{SCHED, CURRENT_PROC_IDX, EXIT_PREEMPTED};
        use crate::kernel::paging_allocator as pa;

        let image = match image {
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
            let abs = if path.contains('/') { crate::kernel::vfs::locate(path, true).unwrap_or_default() } else { path.into() };
            let len = abs.len().min(exe.len());
            exe[..len].copy_from_slice(&abs.as_bytes()[..len]);
            &exe[..len]
        };

        // Nothing can fail from here on. The other threads end now.
        unsafe { crate::kernel::scheduler::become_only_thread(); }

        // Capture old CR3 before overwriting.
        let old_cr3 = unsafe {
            let s = &raw const SCHED;
            (*s).tasks[CURRENT_PROC_IDX].cr3
        };

        // Update current task: new image, and the open files that it inherits.
        unsafe {
            let s    = &raw mut SCHED;
            let idx  = CURRENT_PROC_IDX;
            let task = &raw mut (*s).tasks[idx];
            (*task).cr3         = image.cr3;
            (*task).entry       = image.entry;
            (*task).set_exe(exe);
            (*task).first_run   = true;
            (*task).initial_rsp = image.rsp;
            (*task).fd_table.close_on_exec();
            if !keep_files { (*task).fd_table.close_from(3); }
            (*task).output_len  = 0;
            // The new image has none of the old one's memory or registers.
            (*task).heap_end    = 0;
            (*task).fs_base     = 0;
            (*task).mmap        = image.mmap;
            (*task).fpu         = crate::kernel::proc::fpu::FpuState::new();
        }

        // Free old page table (user half only; kernel half is shared).
        if old_cr3 != 0 {
            unsafe { pa::free_user_page_table(old_cr3); }
        }

        // Non-local goto back to tick().  tick() will see EXIT_PREEMPTED,
        // mark the task Ready, and on the next tick launch_at(entry, initial_rsp, new_cr3).
        unsafe {
            crate::kernel::user_mode::CURRENT_SYSCALL_CTX = None;
            crate::kernel::user_mode::exit_to_kernel(EXIT_PREEMPTED);
        }
    }
}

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
    // The strings stay readable where they are until the old memory is freed.
    let strings = unsafe { (user_string(path), user_strings(argv), user_strings(envp)) };
    let (Some(path), Some(args), Some(env)) = strings else { return EFAULT };

    // The program that is running, under the name that Linux has for it.
    let path = if path == b"/proc/self/exe" {
        use crate::kernel::scheduler::{SCHED, CURRENT_PROC_IDX};
        unsafe { (*(&raw const SCHED)).tasks[CURRENT_PROC_IDX].exe() }
    } else { path };

    let mut exe = ProgramName::new();
    let image = match KernelRuntime::load_program(path, &args, &mut exe) {
        Ok((binary, argv)) => {
            let argv: alloc::vec::Vec<&[u8]> = argv.iter().map(|a| &a[..]).collect();
            unsafe { crate::kernel::proc::image::build(&binary, &argv, &env) }
        }
        Err(e) => return e,
    };
    // As in `exec_native`: what follows does not return.
    drop(args);
    drop(env);
    match runtime.exec_image(exe.get(), image, true) {
        -1 => -8,  // ENOEXEC
        -4 => -12, // ENOMEM
        e  => e,
    }
}

/// `wait4` as Linux programs call it: returns the child's pid and describes its
/// end in `*status`. (The native call returns the exit code instead.)
pub unsafe fn linux_wait4(pid: i32, status: u64, options: u64) -> i64 {
    use crate::kernel::scheduler::{SCHED, MAX_TASKS, TaskState};
    const WNOHANG: u64  = 1;
    const EFAULT:  i64  = -14;
    const ECHILD:  i64  = -10;
    let me = KernelRuntime.current_pid() as u8;

    let mut any = false;
    for slot in 0..MAX_TASKS {
        let task = unsafe { &raw mut (*(&raw mut SCHED)).tasks[slot] };
        unsafe {
            // Process groups are not told apart: 0 and below mean any child.
            let wanted = (*task).leader == slot && (*task).parent_pid == me && (*task).state != TaskState::Empty
                && (pid <= 0 || (*task).pid as i32 == pid);
            if !wanted { continue; }
            any = true;
            // One that still has its memory is about to be cleaned up.
            let TaskState::Dead(code) = (*task).state else { continue };
            if (*task).cr3 != 0 { continue; }
            let word = match (*task).killed_by {
                0      => (code as u32 & 0xFF) << 8,
                signal => signal as u32,
            };
            if status != 0 && !crate::kernel::paging_allocator::put_user_u32(status, word) { return EFAULT; }
            let ended = (*task).pid;
            (*task).state      = TaskState::Empty;
            (*task).pid        = 0;
            (*task).parent_pid = 0;
            return ended as i64;
        }
    }
    if !any { return ECHILD; }
    if options & WNOHANG == 0 {
        unsafe { wait_and_restart_syscall(); }
        return -11; // EAGAIN: could not wait
    }
    0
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
    Some(unsafe { core::slice::from_raw_parts(ptr as *const u8, len as usize) })
}

/// The strings of an `argv` or `envp` array. A null array is an empty one.
unsafe fn user_strings(array: u64) -> Option<alloc::vec::Vec<&'static [u8]>> {
    use crate::kernel::paging_allocator::is_page_mapped_current;
    let mut list = alloc::vec::Vec::new();
    if array == 0 { return Some(list); }
    if array % 8 != 0 { return None; }
    // More pointers than this cannot fit on the new stack anyway.
    while list.len() <= 8192 {
        let at = array.checked_add(list.len() as u64 * 8)?;
        super::syscall_core::validate_user_range(at, 8).ok()?;
        if !unsafe { is_page_mapped_current(at) } { return None; }
        match unsafe { *(at as *const u64) } {
            0 => break,
            s => list.push(unsafe { user_string(s)? }),
        }
    }
    Some(list)
}

const PROT_WRITE: u64 = 2;
const PROT_EXEC:  u64 = 4;

/// `mmap` as Linux programs call it (native ones use `mmap_anon`).
///
/// A mapped file is a copy: its bytes are read in now, and nothing the program
/// writes goes back. That is what MAP_PRIVATE means; a shared mapping is
/// allowed only when it cannot be written. Files in memory (memfd) are the
/// exception: those are really shared.
///
/// Must run in the calling program's address space.
pub unsafe fn linux_mmap(hint: u64, len: u64, prot: u64, flags: u64, fd: i32, offset: u64) -> i64 {
    use crate::kernel::{kobj, paging_allocator as pa};
    use crate::kernel::scheduler::{SCHED, CURRENT_PROC_IDX};
    use crate::kernel::fs::{EBADF, EEXIST, EINVAL};
    const MAP_SHARED:          u64 = 0x01;
    const MAP_FIXED:           u64 = 0x10;
    const MAP_ANONYMOUS:       u64 = 0x20;
    const MAP_FIXED_NOREPLACE: u64 = 0x10_0000;
    const ENOMEM: i64 = -12;
    const ENODEV: i64 = -19;

    let from_file = flags & MAP_ANONYMOUS == 0;
    let no_replace = flags & MAP_FIXED_NOREPLACE != 0;
    let fixed = no_replace || flags & MAP_FIXED != 0;
    if len == 0 || (fixed && hint % 4096 != 0) { return EINVAL; }

    let mut runtime = KernelRuntime;
    let memory = if from_file { super::linux::memory_object(fd) } else { None };
    if from_file {
        if offset % 4096 != 0 || offset > i64::MAX as u64 { return EINVAL; }
        // Pipes, terminals and directories have no position, and no pages.
        match runtime.lseek_impl(fd, 0, 1) {
            EBADF           => return EBADF,
            e if e < 0      => return ENODEV,
            _ => {}
        }
        let writable = flags & MAP_SHARED != 0 && prot & PROT_WRITE != 0;
        match memory {
            Some(id) if writable && kobj::seals(id).unwrap_or(0) & kobj::SEAL_WRITE != 0 => return kobj::EPERM,
            None if writable => return ENODEV,
            _ => {}
        }
    }
    // Pages of a file in memory are mapped themselves if they are shared.
    let memory = memory.filter(|_| flags & MAP_SHARED != 0);

    unsafe {
        let task  = &raw mut (*(&raw mut SCHED)).tasks[CURRENT_PROC_IDX];
        let cr3   = (*task).cr3;
        let table = &mut (*task).mmap;
        let pages = len.div_ceil(4096);

        let base = if fixed {
            if no_replace && !table.is_free(hint, pages) { return EEXIST; }
            if !table.reserve_at(hint, pages) { return ENOMEM; }
            pa::unmap_user_region_in(cr3, hint, pages as usize);
            hint
        } else if table.is_free(hint, pages) && table.reserve_at(hint, pages) {
            hint
        } else {
            let Some(base) = table.reserve(pages) else { return ENOMEM };
            base
        };
        let undo = |error| {
            pa::unmap_user_region_in(cr3, base, pages as usize);
            (*task).mmap.release(base, pages);
            error
        };
        let execute = prot & PROT_EXEC != 0;
        if let Some(id) = memory {
            // Pages past the end of the file stay out of reach, as on Linux.
            for i in 0..pages {
                let frame = match kobj::page_frame(id, offset / 4096 + i) {
                    Ok(Some(frame)) => frame,
                    Ok(None) => break,
                    Err(()) => return undo(ENOMEM),
                };
                if pa::map_shared_frame_in(cr3, base + i * 4096, frame, execute).is_err() { return undo(ENOMEM); }
            }
            if prot == 0 { pa::set_access_current(base, pages as usize, false, false); }
            return base as i64;
        }
        if pa::map_user_region_in(cr3, base, pages as usize, true, execute).is_err() {
            return undo(ENOMEM);
        }
        // Children that are forked see what is written here, and the reverse.
        if !from_file && flags & MAP_SHARED != 0 { pa::mark_shared_current(base, pages as usize); }

        // What the file does not cover stays zero.
        let mut done = 0;
        while from_file && done < len {
            match runtime.pread64_impl(fd, base + done, len - done, (offset + done) as i64) {
                0          => break,
                e if e < 0 => return undo(crate::kernel::fs::EIO),
                n          => done += n as u64,
            }
        }

        if prot == 0 { pa::set_access_current(base, pages as usize, false, false); }
        base as i64
    }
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
    let ticks = unsafe { crate::kernel::timer::get_ticks() };
    SystemInfo {
        total_memory: 128 * 1024 * 1024,
        free_memory: 64 * 1024 * 1024,
        uptime_ms: ticks * 1000 / super::syscall_core::TIMER_HZ,
        process_count: 1,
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
/// call would be slow and would make the clock jump in 1-second steps.
pub(super) fn realtime_base(ticks_now: u64) -> u64 {
    use core::sync::atomic::{AtomicU64, Ordering};
    static BASE: AtomicU64 = AtomicU64::new(0);
    let b = BASE.load(Ordering::Relaxed);
    if b != 0 { return b; }
    let b = crate::kernel::rtc::unix_time().saturating_sub(ticks_now / 100).max(1);
    BASE.store(b, Ordering::Relaxed);
    b
}
