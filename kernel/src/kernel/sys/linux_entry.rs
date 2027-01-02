//! Where system calls of Linux programs arrive, on both processors.
//!
//! Inside the kernel they have the numbers and the order of arguments of x86-64.
//! ARM's entry translates them (`arch/aarch64/linux_calls.rs`).

use super::syscall::handle_syscall;
use super::syscall_core::{Syscall, SyscallResult};
use crate::kernel::{ext2, fs::ramfs::{FdBackend, FdEntry}, net::socket as internet, smp};
use crate::kernel::paging_allocator::{user_can_access, user_has_now};
use crate::kernel::proc::{container, scheduler::{self, SIGPIPE}, signals, vm};
use crate::kernel::serial::SERIAL_PORT;
use crate::kernel::user_mode::TaskContext;
use crate::kernel::smp::syscall_ctx;

/// A system call, and the registers of the program that makes it.
pub struct Call {
    pub ctx:    TaskContext,
    pub number: u64,
    pub args:   [u64; 6],
}

impl Call {
    pub fn with_x86_numbers(ctx: TaskContext) -> Self {
        Self { ctx, number: ctx.call_number(), args: core::array::from_fn(|n| ctx.arg(n)) }
    }
    pub fn call_number(&self) -> u64 { self.number }
    pub fn arg(&self, n: usize) -> u64 { self.args[n] }
    /// Where the program's stack is.
    pub fn stack(&self) -> u64 { self.ctx.stack() }
}

/// The calls that are made most often, if they need only a part of the kernel: see
/// `smp::quick`. None: nothing was done.
pub unsafe fn answer_quickly(number: u64, args: [u64; 6]) -> Option<i64> {
    let [fd, ptr, len, offset, ..] = args;
    match number {
        0  => unsafe { read_quickly(fd as i32, ptr, len, None) },
        1  => unsafe { send_quickly(fd as i32, ptr, len, 0, 0) },
        44 => unsafe { send_quickly(fd as i32, ptr, len, offset, args[4]) },
        45 => unsafe { receive_quickly(fd as i32, ptr, len, offset, args[4], args[5]) },
        17 => unsafe { read_quickly(fd as i32, ptr, len, Some(offset)) },
        _  => None,
    }
}

/// What a descriptor stands for. `smp::FILES` must be held.
unsafe fn entry(fd: i32) -> Option<FdEntry> {
    let table = unsafe { &(*(&raw const scheduler::SCHED)).tasks[smp::current_proc()].fd_table };
    table.entries.get(usize::try_from(fd).ok()?).copied()?
}

/// The socket behind a descriptor. It stays there: who closes it asks us out first.
unsafe fn internet_socket(fd: i32) -> Option<i64> {
    let _part = smp::FILES.hold()?;
    unsafe { entry(fd) }.filter(|e| e.backend == FdBackend::Internet).map(|e| e.raw_fd as i64)
}

const DONTWAIT: u64 = 0x40;
const MOST_SENT: u64 = 256 * 1024;

/// `result` of a call, unless the program has to wait or get a signal for it.
fn if_final(socket: i64, result: i64, flags: u64) -> Option<i64> {
    match result {
        -11 if flags & DONTWAIT == 0 && !internet::is_nonblock(socket) => None, // EAGAIN
        -32 => None, // EPIPE
        r => Some(r),
    }
}

unsafe fn send_quickly(fd: i32, ptr: u64, len: u64, flags: u64, address: u64) -> Option<i64> {
    const NOSIGNAL: u64 = 0x4000;
    if !(1..=MOST_SENT).contains(&len) || flags & !(DONTWAIT | NOSIGNAL) != 0 { return None; }
    smp::quick(|| unsafe {
        if !scheduler::is_plain_call() || !user_has_now(ptr, len, false) || address != 0 && !user_has_now(address, 16, false) { return None; }
        let to = if address != 0 { Some((address as *const [u8; 16]).read_unaligned()) } else { None };
        let socket = internet_socket(fd)?;
        let _part = smp::NETWORK.hold()?;
        let (data, len) = (ptr as *const u8, len as usize);
        let sent = match to {
            Some(to) if internet::kind(socket) != internet::SOCK_STREAM => internet::sys_sendto(socket, data, len, 0, to.as_ptr(), 16),
            _ => internet::sys_send(socket, data, len, 0),
        };
        if_final(socket, sent, flags)
    })
}

unsafe fn receive_quickly(fd: i32, ptr: u64, len: u64, flags: u64, address: u64, len_ptr: u64) -> Option<i64> {
    if !(1..=MOST_SENT).contains(&len) { return None; }
    smp::quick(|| unsafe {
        if !scheduler::is_plain_call() || !user_has_now(ptr, len, true) { return None; }
        let mut room = 0;
        if address != 0 {
            if !user_has_now(len_ptr, 4, true) { return None; }
            room = (len_ptr as *const u32).read_unaligned().min(16) as usize;
            if room > 0 && !user_has_now(address, room as u64, true) { return None; }
        }
        let socket = internet_socket(fd)?;
        let (mut from, mut from_len) = ([0u8; 16], 0u32);
        let result = {
            let _part = smp::NETWORK.hold()?;
            let (data, len) = (ptr as *mut u8, len as usize);
            let got = if internet::kind(socket) == internet::SOCK_STREAM { internet::sys_recv(socket, data, len, 0) }
                else { internet::sys_recvfrom(socket, data, len, 0, from.as_mut_ptr(), &mut from_len) };
            if_final(socket, got, flags)?
        };
        if address != 0 && result >= 0 {
            (address as *mut u8).copy_from_nonoverlapping(from.as_ptr(), room.min(from_len as usize));
            (len_ptr as *mut u32).write_unaligned(from_len);
        }
        Some(result)
    })
}

/// From a file on the disk, or the internet.
unsafe fn read_quickly(fd: i32, ptr: u64, len: u64, offset: Option<u64>) -> Option<i64> {
    const MOST: u64 = 1024 * 1024;
    if !(1..=MOST).contains(&len) { return None; }
    smp::quick(|| unsafe {
        if !scheduler::is_plain_call() || !user_has_now(ptr, len, true) { return None; }
        let found = {
            let _part = smp::FILES.hold()?;
            let entry = entry(fd).filter(|e| e.backend == FdBackend::Ext2)?;
            ext2::gather(entry.raw_fd, offset, len as usize)?
        };
        found.copy_to(ptr as *mut u8);
        Some(found.len() as i64)
    })
}

/// Make the call and return its result. Does not return if the program has to wait.
pub unsafe fn enter(mut c: Call) -> i64 {
    unsafe {
        // preadv2 and pwritev2, which musl uses for pwrite, are another of the
        // reads and writes unless they ask for something special. RWF_NOAPPEND
        // (0x20) is how our pwrite is anyway.
        if let 327 | 328 = c.number && c.args[5] & !0x20 == 0 {
            let write = c.number - 327;
            if c.args[3] as i64 == -1 {
                c.number = 19 + write;
            } else if c.args[2] == 1 && user_can_access(c.args[1], 16) {
                let [ptr, len] = (c.args[1] as *const [u64; 2]).read_unaligned();
                (c.number, c.args[1], c.args[2]) = (17 + write, ptr, len);
            }
        }
        *syscall_ctx() = Some(c.ctx);
        let result = dispatch(&c);
        *syscall_ctx() = None;
        if result == -32 && breaks_pipe(&c) { scheduler::send_signal_to_thread(scheduler::current_ids().0, SIGPIPE); }
        signals::after_call(&c.ctx, result);
        result
    }
}

/// Is this a write that ends the program, if nobody is left to read and it says nothing else?
fn breaks_pipe(c: &Call) -> bool {
    const MSG_NOSIGNAL: u64 = 0x4000;
    match c.number {
        1 | 20 | 40 => true, // write, writev, sendfile
        44 | 307 => c.args[3] & MSG_NOSIGNAL == 0, // sendto, sendmmsg
        46 => c.args[2] & MSG_NOSIGNAL == 0, // sendmsg
        _ => false,
    }
}

unsafe fn dispatch(c: &Call) -> i64 {
    unsafe {
        if let Some(result) = super::linux::call(c).or_else(|| signals::call(c)).or_else(|| crate::kernel::proc::timers::call(c)) { return result; }
        // Linux's sleep calls take a timespec; see `Syscall::Nanosleep`.
        const NANOSLEEP: u64 = 440;
        let [a, b, d, e, f, g] = c.args;
        let result = match c.number {
            // Six arguments, one more than `handle_syscall` takes.
            9 => return vm::map(a, b, d, e, f as i32, g),
            // OxideOS's own calls start at 400, where Linux has others by now:
            // its pidfd_open is our InstallBegin. Programs that enter here find
            // ours 1000 higher.
            // io_uring and pidfd_open: programs try them and do well without.
            425..=427 | 434 => SyscallResult::err(-38),
            n @ 400..1000 => {
                SERIAL_PORT.write_fmt(format_args!("[sys] no such Linux call: {n}\n"));
                SyscallResult::err(-38) // ENOSYS
            }
            1900 => {
                let text = if b != 0 && user_can_access(b, d) {
                    core::str::from_utf8(super::syscall_core::user_bytes(b, d as usize)).ok()
                } else { None };
                SyscallResult::ok(text.map_or(-14, |t| container::call(a, t, e)))
            }
            // These know nothing of containers, and can do anything.
            n @ 1400..2000 if container::confined(n - 1000) => SyscallResult::err(-38),
            n @ 1400..2000 => handle_syscall(n - 1000, a, b, d, e, f),
            // chdir(path) and mkdir(path, mode); ours take the path's length
            80 | 83 => match super::syscall::user_string(a) {
                Some(path) => handle_syscall(c.number, a, path.len() as u64, 0, 0, 0),
                None       => SyscallResult::err(-14), // EFAULT
            },
            61 => SyscallResult::ok(super::syscall::linux_wait4(a as i32, b, d, e)),
            63 => SyscallResult::ok(super::syscall::uname(a, true)),
            // sethostname(name, length); a container's is not ours
            170 if container::number() != 0 || !crate::kernel::proc::ids::is_owner() => SyscallResult::err(-1), // EPERM
            170 => {
                let name = if b <= 64 && user_can_access(a, b) { core::str::from_utf8(super::syscall_core::user_bytes(a, b as usize)).ok() } else { None };
                SyscallResult::ok(name.map_or(-14, |n| crate::kernel::proc::hostname::set_for_now(n).err().unwrap_or(0)))
            }
            // membarrier(command): make every thread see memory the same way.
            // Going through the kernel does that. 0 asks what there
            // is: the global, private and register-private commands.
            324 => { crate::kernel::smp::barrier(); SyscallResult::ok(if a == 0 { 0x19 } else { 0 }) }
            59 => SyscallResult::err(super::syscall::linux_execve(a, b, d)),
            35 => handle_syscall(NANOSLEEP, a, 0, 0, 0, 0),
            // clock_nanosleep(clock, flags, request, _)
            230 if b == 0 => handle_syscall(NANOSLEEP, d, 0, 0, 0, 0),
            230 => SyscallResult::ok(super::linux::sleep_until(a, d)),
            n if Syscall::from(n) == Syscall::Invalid => {
                handle_syscall(n, 0, 0, 0, 0, 0); // logs it
                SyscallResult::err(-38) // ENOSYS
            }
            n => handle_syscall(n, a, b, d, e, f),
        };
        result.value
    }
}
