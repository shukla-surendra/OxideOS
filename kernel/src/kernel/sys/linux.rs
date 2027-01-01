//! System calls that only Linux programs make: descriptors with Linux's flags,
//! sockets between programs, and waiting for many things at once. The objects
//! behind them are in `ipc/kobj.rs`.
//!
//! A call that has to wait parks its task and is made again from the start
//! when something changed (`scheduler::wait_for_event`). Two rules follow:
//! nothing is changed or written to the program before it is certain that the
//! call will finish, and nothing on the kernel's heap is held while parking,
//! because `wait` does not return and so would never free it.

extern crate alloc;
use alloc::vec::Vec;

use super::syscall::{handle_syscall, realtime_base};
use crate::kernel::fs::locks;
use crate::kernel::fs::ramfs::{FdBackend, FdEntry, FdTable, MAX_FD};
use crate::kernel::kobj::{self, Change, Credentials, Id, SocketType, Source};
use crate::kernel::kobj::{EAGAIN, EBADF, EINVAL, ENOENT, ENOTCONN, ENOTSOCK, EPERM};
use crate::kernel::net::socket as internet;
use crate::kernel::paging_allocator as pa;
use crate::kernel::proc::container;
use crate::kernel::scheduler::{self, Interest, Resume, SCHED};
use crate::kernel::smp::{current_proc, current_task};
use crate::kernel::timer::get_ticks;
use super::linux_entry::Call;
use crate::kernel::smp::syscall_ctx;

const EFAULT:       i64 = -14;
const EMFILE:       i64 = -24;
const ENOTTY:       i64 = -25;
const ENOPROTOOPT:  i64 = -92;
const EOPNOTSUPP:   i64 = -95;
const EAFNOSUPPORT: i64 = -97;
const EADDRINUSE:   i64 = -98;

/// O_NONBLOCK and O_CLOEXEC; the flags of sockets, pipes, eventfd and the like
/// have the same values.
const NONBLOCK: u64 = 0x800;
const CLOEXEC:  u64 = 0x8_0000;

/// Make the call `c` asks for. `None`: it is not one of these.
///
/// Must run in the calling program's address space.
pub unsafe fn call(c: &Call) -> Option<i64> {
    unsafe {
        begin();
        let (a, b, d, e, f) = (c.arg(0), c.arg(1), c.arg(2), c.arg(3), c.arg(4));
        let fd = a as i32;
        let forward = || handle_syscall(c.call_number(), a, b, d, e, f).value;
        Some(match c.call_number() {
            // read, write, readv, writev
            0  => receive_into(fd, One(b, d), 0, 0, 0).unwrap_or_else(|| or_wait_for_key(fd, pipe_error(fd, forward()))),
            1  => send_from(fd, One(b, d), 0, 0, 0).unwrap_or_else(|| pipe_error(fd, forward())),
            19 => receive_into(fd, Many(b, d), 0, 0, 0).unwrap_or_else(|| or_wait_for_key(fd, pipe_error(fd, forward()))),
            20 => send_from(fd, Many(b, d), 0, 0, 0).unwrap_or_else(|| pipe_error(fd, forward())),
            7  => poll(a, b, ms(d as i32)),
            16 => ioctl(fd, b as u32, d)?,
            23 => select(a, b, d, e, match f { 0 => None, _ => match timeout(f, 1_000) { Ok(t) => Some(t), Err(e) => return Some(e) } }),
            32 => dup(fd, 0, false),
            33 => dup_to(fd, b as i32, false),
            292 if a as i32 == b as i32 || d & !CLOEXEC != 0 => EINVAL,
            292 => dup_to(fd, b as i32, d & CLOEXEC != 0),
            40 => send_file(fd, b as i32, d, e),
            // copy_file_range, unless it is to write somewhere else than where the file is
            326 if e == 0 => send_file(d as i32, fd, b, f),
            326 => -38,
            41 => socket(a, b, d),
            42 => connect(fd, b, d),
            43 => accept(fd, b, d, 0),
            44 => send_from(fd, One(b, d), e, f, c.arg(5)).unwrap_or(ENOTSOCK),
            45 => receive_into(fd, One(b, d), e, f, c.arg(5)).unwrap_or(ENOTSOCK),
            46 => send_message(fd, b, d),
            47 => receive_message(fd, b, d),
            299 | 307 => many_messages(fd, b, d, e, c.call_number() == 307),
            48 => match unix(fd) {
                _ if internet_socket(fd).is_some() => 0, // closed when the program closes it
                Ok(_) if b > 2 => EINVAL,
                Ok(id) => kobj::shutdown(id, b != 1, b != 0),
                Err(e) => e,
            },
            49 if internet_socket(fd).is_none() => bind(fd, b, d),
            50 if internet_socket(fd).is_none() => unix(fd).map_or_else(|e| e, |id| kobj::listen(id, (b as i32).clamp(0, 4096) as usize)),
            51 | 52 => name_of(fd, c.call_number() == 52, b, d),
            53 => socket_pair(a, b, d, e),
            54 => set_option(fd, b, d, e, f),
            55 => get_option(fd, b, d, e, f),
            62 => kill(a as i32, b),
            72 => fcntl(fd, b, d),
            73 => flock(fd, b as u32),
            213 if fd <= 0 => EINVAL,
            213 => install(kobj::epoll(), 0),
            291 => install(kobj::epoll(), a),
            // inotify_init, inotify_init1, inotify_add_watch, inotify_rm_watch
            253 => install(kobj::new_watcher(), 0),
            294 => install(kobj::new_watcher(), a),
            254 => super::files::watch(fd, b, d as u32),
            255 => object(fd).map_or_else(|e| e, |id| kobj::watcher(id).map_or(EINVAL, |w| w.remove(b as i32))),
            232 | 281 => epoll_wait(fd, b, d as i32, ms(e as i32)),
            233 => epoll_control(fd, b, d as i32, e),
            270 | 271 => {
                let limit = if c.call_number() == 270 { f } else { d };
                let limit = match limit { 0 => None, _ => match timeout(limit, 1) { Ok(t) => Some(t), Err(e) => return Some(e) } };
                if c.call_number() == 270 { select(a, b, d, e, limit) } else { poll(a, b, limit) }
            }
            283 if !matches!(a, 0 | 1 | 7 | 8 | 9) => EINVAL,
            283 => install(kobj::timer(a == 0 || a == 8), b),
            282 => unsafe { signal_fd(fd, b, d, 0) },
            289 => unsafe { signal_fd(fd, b, d, e) },
            284 => install(kobj::event(a as u32 as u64, false), 0),
            285 => allocate(fd, b, d, e),
            286 => set_timer(fd, b, d, e),
            287 => get_timer(fd, b),
            288 => accept(fd, b, d, e),
            290 if b & !(NONBLOCK | CLOEXEC | 1) != 0 => EINVAL,
            290 => install(kobj::event(a as u32 as u64, b & 1 != 0), b),
            25  => crate::kernel::proc::vm::remap(a, b, d, e, f),
            26  => crate::kernel::proc::vm::sync(a, b),
            22  => pipe(a, 0),
            293 => pipe(a, b),
            319 => memory_file(a, b),
            436 => close_range(a, b, d),
            _ => return super::files::call(c).or_else(|| super::process::call(c)),
        })
    }
}

// ── Waiting ─────────────────────────────────────────────────────────────────

/// What the task noted when it began to wait, if this is the call it waits in.
static mut RESUME: Option<Resume> = None;

/// Before each call: get what the task noted.
pub unsafe fn begin() { unsafe { RESUME = (*(&raw mut SCHED)).tasks[current_task()].resume.take(); } }

fn resumed() -> Option<Resume> {
    unsafe {
        let c = (*(syscall_ctx())).as_ref()?;
        (*(&raw const RESUME)).filter(|r| r.rip == c.pc() && r.rsp == c.stack())
    }
}

/// What the call noted in `done` when it began to wait; 0 if it did not.
pub(super) fn waited_with() -> usize { resumed().map_or(0, |r| r.done) }

/// The tick at which a call gives up that may wait for `ticks`.
fn deadline(ticks: Option<u64>) -> u64 {
    match (resumed(), ticks) {
        (Some(r), _)    => r.deadline,
        (None, Some(t)) => unsafe { get_ticks() }.saturating_add(t),
        (None, None)    => u64::MAX,
    }
}

/// Make this call again when something changed, at the tick `look_at` at the
/// latest. Returns only if the call may wait no longer.
pub unsafe fn wait(ticks: Option<u64>, look_at: u64, done: usize) {
    let deadline = deadline(ticks);
    unsafe {
        if get_ticks() >= deadline { return; }
        RESUME = None;
        if let Some(ctx) = core::ptr::replace(syscall_ctx(), None) {
            scheduler::wait_for_event(look_at.min(deadline), deadline, done, ctx);
        }
    }
}

/// Wait until an object that was asked in vain has changed, unless it is not
/// to be waited for. Returns if so, or if the time is over, `ticks` from when
/// the call was made. `done`: see `wait`.
pub unsafe fn wait_for_object(id: Id, ticks: Option<u64>, done: usize) {
    if kobj::is_nonblock(id) { return; }
    unsafe { wait(ticks, kobj::readiness(Source::Object(id)).look_at, done); }
}

/// `result` of reading `fd`. If that is the terminal and nothing was typed yet,
/// read again when something may have been, unless the program won't wait.
unsafe fn or_wait_for_key(fd: i32, result: i64) -> i64 {
    if result == EAGAIN && entry(fd).is_ok_and(|e| e.backend == FdBackend::DevTty && !terminal_nonblock(&e)) {
        unsafe { wait(None, kobj::readiness(Source::Terminal).look_at, 0); }
    }
    result
}

/// Descriptors of the terminal have no other use for `raw_fd`.
fn terminal_nonblock(e: &FdEntry) -> bool { e.raw_fd == TERMINAL_NONBLOCK }
const TERMINAL_NONBLOCK: i32 = 1;

/// Milliseconds, negative for no limit, as ticks. Part of the current tick is
/// over already, so there is one more.
/// The ticks from now until `ns` nanoseconds are over.
fn ticks_for(ns: u64) -> u64 { crate::kernel::timer::tick_after(ns).saturating_sub(unsafe { get_ticks() }).max(1) }

fn ms(ms: i32) -> Option<u64> {
    match ms { ..0 => None, 0 => Some(0), _ => Some(ticks_for(ms as u64 * 1_000_000)) }
}

/// A `timespec`, or a `timeval` if a unit of its second half is `scale`
/// nanoseconds, in nanoseconds.
unsafe fn read_time(ptr: u64, scale: i64) -> Result<u64, i64> {
    let [sec, part]: [i64; 2] = unsafe { get(ptr)? };
    if sec < 0 || !(0..1_000_000_000 / scale).contains(&part) { return Err(EINVAL); }
    Ok((sec as u64).saturating_mul(1_000_000_000).saturating_add((part * scale) as u64))
}

unsafe fn timeout(ptr: u64, scale: i64) -> Result<u64, i64> {
    let ns = unsafe { read_time(ptr, scale)? };
    Ok(if ns == 0 { 0 } else { ticks_for(ns) })
}

/// Sleep until the clock `clock` shows the time at `ptr`.
pub(super) unsafe fn sleep_until(clock: u64, ptr: u64) -> i64 {
    let until = match unsafe { read_time(ptr, 1) } { Ok(t) => t, Err(e) => return e };
    let now = crate::kernel::timer::nanos();
    let begin = if clock == 0 { super::syscall::realtime_base(now / kobj::TICK_NS) * 1_000_000_000 } else { 0 };
    let left = until.saturating_sub(begin).saturating_sub(now);
    if left > 0 { super::syscall_core::SyscallRuntime::sleep_until_tick(&mut super::syscall::KernelRuntime, crate::kernel::timer::tick_after(left)); }
    0
}

// ── The program's memory ────────────────────────────────────────────────────

pub(in crate::kernel) unsafe fn get<T: Copy>(ptr: u64) -> Result<T, i64> {
    unsafe {
        if !pa::user_can_access(ptr, size_of::<T>() as u64) { return Err(EFAULT); }
        Ok((ptr as *const T).read_unaligned())
    }
}

pub(in crate::kernel) unsafe fn put<T: Copy>(ptr: u64, value: T) -> Result<(), i64> {
    unsafe {
        if !pa::user_can_write(ptr, size_of::<T>() as u64) { return Err(EFAULT); }
        (ptr as *mut T).write_unaligned(value);
    }
    Ok(())
}

/// Memory to read.
pub(in crate::kernel) unsafe fn bytes(ptr: u64, len: u64) -> Result<&'static [u8], i64> {
    if len == 0 { return Ok(&[]); }
    unsafe {
        if !pa::user_can_access(ptr, len) { return Err(EFAULT); }
        Ok(core::slice::from_raw_parts(ptr as *const u8, len as usize))
    }
}

/// Memory to fill.
pub(in crate::kernel) unsafe fn fillable(ptr: u64, len: u64) -> Result<&'static mut [u8], i64> {
    if len == 0 { return Ok(&mut []); }
    unsafe {
        if !pa::user_can_write(ptr, len) { return Err(EFAULT); }
        Ok(core::slice::from_raw_parts_mut(ptr as *mut u8, len as usize))
    }
}

/// The memory a call reads or fills: address and length, or the address and
/// length of an array of `iovec`.
#[derive(Clone, Copy)]
enum Buffers { One(u64, u64), Many(u64, u64) }
use Buffers::*;

impl Buffers {
    /// What is to be sent.
    unsafe fn filled(self) -> Result<Vec<&'static [u8]>, i64> { unsafe { self.each(|ptr, len| bytes(ptr, len)) } }

    /// Where to put what arrives.
    unsafe fn empty(self) -> Result<Vec<&'static mut [u8]>, i64> { unsafe { self.each(|ptr, len| fillable(ptr, len)) } }

    unsafe fn each<T>(self, part: impl Fn(u64, u64) -> Result<T, i64>) -> Result<Vec<T>, i64> {
        match self {
            One(ptr, len) => Ok(alloc::vec![part(ptr, len)?]),
            Many(_, count) if count > 1024 => Err(kobj::EMSGSIZE),
            Many(array, count) => (0..count).map(|i| unsafe {
                let [ptr, len]: [u64; 2] = get(array + i * 16)?;
                part(ptr, len)
            }).collect(),
        }
    }
}

// ── Descriptors ─────────────────────────────────────────────────────────────

fn table() -> &'static mut FdTable {
    unsafe { &mut (*(&raw mut SCHED)).tasks[current_proc()].fd_table }
}

/// What `fd` stands for. The first three are the terminal if nothing else.
pub(super) fn entry(fd: i32) -> Result<FdEntry, i64> {
    match table().entries.get(usize::try_from(fd).map_err(|_| EBADF)?) {
        Some(Some(e)) => Ok(*e),
        Some(None) if fd < 3 => Ok(FdEntry::new(FdBackend::DevTty, 0, true)),
        _ => Err(EBADF),
    }
}

fn object(fd: i32) -> Result<Id, i64> {
    let e = entry(fd)?;
    if e.backend == FdBackend::Object { Ok(e.raw_fd) } else { Err(EINVAL) }
}

fn unix(fd: i32) -> Result<Id, i64> {
    let e = entry(fd)?;
    if e.backend == FdBackend::Object && kobj::is_socket(e.raw_fd) { Ok(e.raw_fd) } else { Err(ENOTSOCK) }
}

/// The number of the internet socket that `fd` stands for.
fn internet_socket(fd: i32) -> Option<i64> {
    entry(fd).ok().filter(|e| e.backend == FdBackend::Internet).map(|e| e.raw_fd as i64)
}

fn source(fd: i32) -> Option<Source> {
    entry(fd).ok().map(|e| Source::of(&e))
}

/// Give a new object a descriptor. The program's hold becomes the only one.
fn install(object: Result<Id, i64>, flags: u64) -> i64 {
    let id = match object { Ok(id) => id, Err(e) => return e };
    kobj::set_nonblock(id, flags & NONBLOCK != 0);
    insert(FdEntry { cloexec: flags & CLOEXEC != 0, ..FdEntry::new(FdBackend::Object, id, true) }, 3)
}

pub(super) fn insert(entry: FdEntry, first: usize) -> i64 {
    // An empty slot among the first three is not free: it is the terminal.
    match table().insert(entry, first.max(3)) {
        Some(fd) => fd as i64,
        None => { entry.release(); EMFILE }
    }
}

pub fn set_cloexec(fd: i32, on: bool) {
    if let Some(Some(e)) = table().entries.get_mut(fd as usize) { e.cloexec = on; }
}

/// From now on, the open file `fd` can't be written through this descriptor.
pub fn only_read(fd: i32) {
    if let Some(Some(e)) = table().entries.get_mut(fd as usize) && !matches!(e.backend, FdBackend::Pipe | FdBackend::DevTty) { e.writable = false; }
}

/// Pipes and the terminal have error numbers of their own.
fn pipe_error(fd: i32, result: i64) -> i64 {
    match (result, entry(fd).map(|e| e.backend)) {
        (-5, Ok(FdBackend::Pipe | FdBackend::DevTty) | Err(_)) => EBADF,
        (-6, Ok(FdBackend::Pipe | FdBackend::DevTty)) => EAGAIN,
        _ => result,
    }
}

fn close(fd: i32) { table().close(scheduler::current_ids().0, fd); }

fn dup(fd: i32, first: usize, cloexec: bool) -> i64 {
    match entry(fd) {
        Ok(e) => { e.addref(); insert(FdEntry { cloexec, ..e }, first) }
        Err(e) => e,
    }
}

fn dup_to(fd: i32, new: i32, cloexec: bool) -> i64 {
    let e = match entry(fd) { Ok(e) => e, Err(e) => return e };
    if !(0..MAX_FD as i32).contains(&new) { return EBADF; }
    if fd == new { return new as i64; }
    e.addref();
    let old = table().entries[new as usize].replace(FdEntry { cloexec, ..e });
    if let Some(old) = old { old.close(scheduler::current_ids().0); }
    new as i64
}

fn close_range(first: u64, last: u64, flags: u64) -> i64 {
    const ONLY_ON_EXEC: u64 = 4;
    let last = last.min(MAX_FD as u64 - 1);
    if first > last { return if first < MAX_FD as u64 { EINVAL } else { 0 }; }
    for slot in &mut table().entries[first as usize..=last as usize] {
        if flags & ONLY_ON_EXEC != 0 {
            if let Some(e) = slot { e.cloexec = true; }
        } else if let Some(e) = slot.take() { e.close(scheduler::current_ids().0); }
    }
    0
}

unsafe fn pipe(fds: u64, flags: u64) -> i64 {
    if let Err(e) = unsafe { get::<[i32; 2]>(fds) } { return e; }
    let r = unsafe { handle_syscall(22, fds, fds + 4, 0, 0, 0).value };
    if r < 0 { return if r == -6 { kobj::ENFILE } else { r }; }
    for fd in unsafe { (fds as *const [i32; 2]).read_unaligned() } {
        set_cloexec(fd as i32, flags & CLOEXEC != 0);
        if let Ok(e) = entry(fd) { unsafe { crate::kernel::pipe::set_nonblock(e.raw_fd, flags & NONBLOCK != 0); } }
    }
    r
}

unsafe fn fcntl(fd: i32, command: u64, arg: u64) -> i64 {
    let e = match entry(fd) { Ok(e) => e, Err(e) => return e };
    let nonblock = match e.backend {
        FdBackend::Pipe   => unsafe { crate::kernel::pipe::is_nonblock(e.raw_fd) },
        FdBackend::Object => kobj::is_nonblock(e.raw_fd),
        FdBackend::Internet => internet::is_nonblock(e.raw_fd as i64),
        FdBackend::DevTty => terminal_nonblock(&e),
        _ => false,
    };
    match command {
        0 | 1030 if arg >= MAX_FD as u64 => EINVAL,
        0    => dup(fd, arg as usize, false),
        1030 => dup(fd, arg as usize, true),
        1 => e.cloexec as i64,
        2 => {
            if let Some(e) = &mut table().entries[fd as usize] { e.cloexec = arg & 1 != 0; }
            0
        }
        // F_GETFL: how it was opened, as far as that is known
        3 => {
            let access = match e.backend {
                FdBackend::Pipe => e.writable as i64,
                _ if e.writable => 2,
                _ => 0,
            };
            access | (if e.append { 0x400 } else { 0 }) | (if nonblock { NONBLOCK as i64 } else { 0 })
        }
        4 => {
            let on = arg & NONBLOCK != 0;
            match e.backend {
                FdBackend::Pipe   => unsafe { crate::kernel::pipe::set_nonblock(e.raw_fd, on) },
                FdBackend::Object => kobj::set_nonblock(e.raw_fd, on),
                FdBackend::Internet => internet::set_nonblock(e.raw_fd as i64, on),
                // One of the first three may have no entry of its own yet.
                FdBackend::DevTty => table().entries[fd as usize] = Some(FdEntry { raw_fd: if on { TERMINAL_NONBLOCK } else { 0 }, ..e }),
                _ => {}
            }
            0
        }
        5..=7 | 36..=38 => unsafe { record_lock(&e, command, arg) }.unwrap_or_else(|e| e),
        // Who gets signals about it: nobody
        8..=11 => 0,
        1033 => object(fd).map_or_else(|e| e, |id| kobj::add_seals(id, arg as u32)),
        1034 => object(fd).ok().and_then(kobj::seals).map_or(EINVAL, |s| s as i64),
        _ => EINVAL,
    }
}

/// `fcntl` about locks on a range of bytes: for the process, or with the commands from
/// 36 for the open file. The first asks which lock is in the way, the next two set or
/// give up one, and the last waits for it.
unsafe fn record_lock(e: &FdEntry, command: u64, arg: u64) -> Result<i64, i64> {
    const EOVERFLOW: i64 = -75;
    const EDEADLK:   i64 = -35;
    const F_RDLCK: i16 = 0;
    const F_WRLCK: i16 = 1;
    const F_UNLCK: i16 = 2;
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Flock { kind: i16, whence: i16, _pad: u32, start: i64, len: i64, pid: i32, _pad2: u32 }

    let for_file = command >= 36;
    let command = if for_file { command - 31 } else { command };
    let mut wanted = unsafe { get::<Flock>(arg) }?;
    if for_file && wanted.pid != 0 { return Err(EINVAL); }
    let from = match wanted.whence {
        0 => 0,
        1 => unsafe { position(e, 1) },
        2 => unsafe { position(e, 2) },
        _ => return Err(EINVAL),
    };
    let start = from.checked_add(wanted.start).ok_or(EOVERFLOW)?;
    // A negative length is that of what is before `start`; 0 is up to the end.
    let (start, end) = match wanted.len {
        0    => (start, locks::END as i64),
        1..  => (start, start.checked_add(wanted.len - 1).ok_or(EOVERFLOW)?),
        ..0  => (start.checked_add(wanted.len).ok_or(EINVAL)?, start - 1),
    };
    if start < 0 { return Err(EINVAL); }
    let (start, end) = (start as u64, end as u64);
    let write = match wanted.kind {
        F_RDLCK => Some(false),
        F_WRLCK => Some(true),
        F_UNLCK if command != 5 => None,
        _ => return Err(EINVAL),
    };

    let owner = if for_file { locks::open_file(e) } else { locks::process() };
    let other = write.and_then(|w| locks::conflict(e, locks::Kind::Record, owner, start, end, w));
    if command == 5 {
        match other {
            None => wanted.kind = F_UNLCK,
            Some(l) => wanted = Flock {
                kind: if l.write { F_WRLCK } else { F_RDLCK }, whence: 0, start: l.start as i64,
                len: if l.end == locks::END { 0 } else { (l.end - l.start + 1) as i64 },
                pid: match l.owner {
                    locks::Owner::Process(pid) => if container::sees(pid) { pid as i32 } else { 0 },
                    locks::Owner::Open(..) => -1,
                },
                ..wanted
            },
        }
        unsafe { put(arg, wanted)?; }
        return Ok(0);
    }
    if write == Some(true) && !e.writable { return Err(EBADF); }
    if let Some(l) = other {
        if command != locks::SET_AND_WAIT { return Err(EAGAIN); }
        let call = unsafe { (*(syscall_ctx())).as_ref() }.map_or(0, |c| c.call_number());
        if !for_file && !locks::may_wait_for(l.owner, call) { return Err(EDEADLK); }
        unsafe { wait(None, u64::MAX, 0); }
        return Err(EAGAIN);
    }
    locks::set(e, locks::Kind::Record, owner, start, end, write);
    Ok(0)
}

/// Where a file is read or written next (`whence` 1), or its size (2).
unsafe fn position(e: &FdEntry, whence: u32) -> i64 {
    use crate::kernel::{ext2, fs::RAMFS};
    unsafe {
        match (e.backend, whence) {
            (FdBackend::Ext2, 1)   => ext2::seek(e.raw_fd, 0, 1),
            (FdBackend::Ext2, _)   => ext2::size_of(e.raw_fd) as i64,
            (FdBackend::RamFS, 1)  => e.offset() as i64,
            (FdBackend::RamFS, _)  => RAMFS.get().and_then(|fs| fs.inodes.get(e.inode_idx)).map_or(0, |n| n.data.len() as i64),
            (FdBackend::Object, 1) => kobj::seek(e.raw_fd, 0, 1).max(0),
            (FdBackend::Object, _) => kobj::mode_and_size(e.raw_fd).1 as i64,
            _ => 0,
        }
    }
}

/// `flock`: a lock on the whole file, for the open file.
pub(super) unsafe fn flock(fd: i32, op: u32) -> i64 {
    const NOT_WAIT: u32 = 4;
    let write = match op & !NOT_WAIT { 1 => Some(false), 2 => Some(true), 8 => None, _ => return EINVAL };
    let e = match entry(fd) { Ok(e) => e, Err(e) => return e };
    let (kind, owner) = (locks::Kind::Whole, locks::open_file(&e));
    let has = locks::whole(&e, owner);
    if has == write { return 0; }
    // As on Linux, it gives up what it has before it asks for another: two that both
    // want to write after reading would else wait for each other.
    if has.is_some() { locks::set(&e, kind, owner, 0, locks::END, None); }
    let Some(write) = write else { return 0 };
    if locks::conflict(&e, kind, owner, 0, locks::END, write).is_some() {
        if op & NOT_WAIT == 0 { unsafe { wait(None, u64::MAX, 0); } }
        return EAGAIN;
    }
    locks::set(&e, kind, owner, 0, locks::END, Some(write));
    0
}

/// `kill`: a process, a group (negative, or 0 for the caller's own), or with
/// the signal 0 only the question whether it is there.
unsafe fn kill(pid: i32, signum: u64) -> i64 {
    const ESRCH: i64 = -3;
    if signum > 64 { return EINVAL; }
    let signum = signum as u8;
    let number = |n: i32| scheduler::Pid::try_from(n).unwrap_or(0);
    if pid > 0 && container::sees(number(pid)) && !scheduler::may_signal_pid(number(pid)) { return EPERM; }
    let found = unsafe { match pid {
        // everybody
        -1 if container::current().is_some() => return container::signal_others(signum),
        -1 => return EPERM,
        0 if !container::sees_group(scheduler::current_ids().1) => return EPERM,
        1.. if !container::sees(number(pid)) => return ESRCH,
        ..0 if !container::sees_group(number(pid.wrapping_neg())) => return ESRCH,
        ..=0 => {
            let group = if pid == 0 { scheduler::current_ids().1 } else { number(pid.wrapping_neg()) };
            let r = scheduler::signal_group_if_allowed(group, signum);
            super::syscall::stop_if_killed();
            return r;
        }
        _ if signum == 0 => scheduler::find_live(number(pid)).is_some(),
        _ => scheduler::send_signal(number(pid), signum),
    } };
    unsafe { super::syscall::stop_if_killed(); }
    if found { 0 } else { ESRCH }
}

/// `sendfile`, for what web servers do with it: from a file on the disk to a
/// connection that does not wait. Programs do the others themselves if this
/// refuses them.
unsafe fn send_file(to: i32, from: i32, offset: u64, count: u64) -> i64 {
    use crate::kernel::ext2;
    let (to, from) = match (entry(to), entry(from)) { (Ok(t), Ok(f)) => (t, f), (Err(e), _) | (_, Err(e)) => return e };
    let socket = to.raw_fd as i64;
    if from.backend != FdBackend::Ext2 || to.backend != FdBackend::Internet || !internet::is_nonblock(socket) { return EINVAL; }
    let start = if offset == 0 { unsafe { ext2::seek(from.raw_fd, 0, 1) } } else {
        match unsafe { get::<i64>(offset) } { Ok(o) => o, Err(e) => return e }
    };
    if start < 0 { return if offset == 0 { start } else { EINVAL }; }
    let mut chunk = alloc::vec![0u8; count.min(64 * 1024) as usize];
    let read = unsafe { ext2::read_at(from.raw_fd, start as u64, &mut chunk) };
    if read <= 0 { return read; }
    let sent = unsafe { internet::sys_send(socket, chunk.as_ptr(), read as usize, 0) };
    if sent <= 0 { return sent; }
    if offset == 0 { unsafe { ext2::seek(from.raw_fd, sent, 1); } }
    else if let Err(e) = unsafe { put(offset, start + sent) } { return e; }
    sent
}

/// `None`: the terminal answers.
pub(super) unsafe fn ioctl(fd: i32, request: u32, arg: u64) -> Option<i64> {
    const FIONREAD: u32 = 0x541B;
    const FIONBIO:  u32 = 0x5421;
    let written = |r: Result<(), i64>| Some(r.err().unwrap_or(0));
    let e = match entry(fd) { Ok(e) => e, Err(e) => return Some(e) };
    match (request, e.backend) {
        (0x5450 | 0x5451, _) => { // FIONCLEX and FIOCLEX
            if let Some(e) = &mut table().entries[fd as usize] { e.cloexec = request == 0x5451; }
            Some(0)
        }
        (FIONBIO, FdBackend::Pipe | FdBackend::Object | FdBackend::Internet) => match unsafe { get::<i32>(arg) } {
            Ok(on) => Some(unsafe { fcntl(fd, 4, if on != 0 { NONBLOCK } else { 0 }) }),
            Err(e) => Some(e),
        },
        (FIONREAD, FdBackend::Object) if kobj::is_socket(e.raw_fd) || kobj::watcher(e.raw_fd).is_some() =>
            written(unsafe { put(arg, kobj::available(e.raw_fd) as i32) }),
        // FIOASYNC: SIGIO when something arrives. Nobody gets it, but nginx,
        // which sets this for its workers, goes without.
        (0x5452, FdBackend::Pipe | FdBackend::Object | FdBackend::Internet) => Some(0),
        // FS_IOC_SETFLAGS; the one flag there is says that the file is shared
        (0x4008_6602, FdBackend::Ext2) => match unsafe { get::<u32>(arg) } {
            Ok(2)  => Some(crate::kernel::fs::permissions::owns_open(e.raw_fd).map_or_else(|e| e, |_| unsafe { crate::kernel::ext2::share(e.raw_fd) })),
            Ok(_)  => Some(EOPNOTSUPP),
            Err(e) => Some(e),
        },
        (FIONREAD, FdBackend::Pipe) => written(unsafe { put(arg, crate::kernel::pipe::available(e.raw_fd) as i32) }),
        (_, FdBackend::Object) if let Some((n, master)) = kobj::pty(e.raw_fd) =>
            Some(unsafe { crate::kernel::pty::ioctl(n, master, request, arg) }),
        (_, FdBackend::Object) if let Some(sound) = kobj::sound_of(e.raw_fd) => Some(match sound {
            Some(n) => unsafe { play(e.raw_fd, n, request, arg) },
            None => unsafe { crate::kernel::ipc::pcm::control(request, arg) },
        }),
        // Python's prompt asks for the rest of an arrow key with it.
        (FIONREAD, FdBackend::DevTty) => written(unsafe { put(arg, if crate::kernel::stdin::is_ready() { crate::kernel::stdin::available() as i32 } else { 0 }) }),
        (_, FdBackend::DevTty) => None,
        // So that `isatty` can tell.
        _ => Some(ENOTTY),
    }
}

/// A call about the sound that `id` plays. Two of them may have to wait.
unsafe fn play(id: Id, n: usize, request: u32, arg: u64) -> i64 {
    use crate::kernel::ipc::pcm::{self, Later};
    let done = resumed().map_or(0, |r| r.done);
    match unsafe { pcm::ioctl(n, kobj::is_nonblock(id), request, arg, done) } {
        Ok(v) => v,
        Err(Later::Error(e)) => e,
        Err(Later::Wait(done)) => {
            unsafe { wait(None, get_ticks() + 1, done); }
            EAGAIN
        }
    }
}

// ── Sockets ─────────────────────────────────────────────────────────────────

const AF_UNIX: u64 = 1;
const AF_INET: u64 = 2;

fn socket_type(kind: u64) -> Result<SocketType, i64> {
    if kind & !(0xF | NONBLOCK | CLOEXEC) != 0 { return Err(EINVAL); }
    match kind & 0xF {
        1 => Ok(SocketType::Stream),
        2 => Ok(SocketType::Datagram),
        5 => Ok(SocketType::Packets),
        _ => Err(-94), // ESOCKTNOSUPPORT
    }
}

unsafe fn socket(family: u64, kind: u64, protocol: u64) -> i64 {
    match family {
        AF_UNIX if protocol > 1 => -93, // EPROTONOSUPPORT
        AF_UNIX => install(socket_type(kind).and_then(kobj::socket), kind),
        AF_INET => unsafe {
            let fd = handle_syscall(41, family, kind & 0xF, protocol, 0, 0).value;
            set_up_internet(fd, kind);
            fd
        },
        _ => EAFNOSUPPORT,
    }
}

unsafe fn socket_pair(family: u64, kind: u64, protocol: u64, out: u64) -> i64 {
    if family != AF_UNIX { return if family == AF_INET { EOPNOTSUPP } else { EAFNOSUPPORT }; }
    if protocol > 1 { return -93; }
    if let Err(e) = unsafe { get::<[i32; 2]>(out) } { return e; }
    let (a, b) = match socket_type(kind).and_then(kobj::socket_pair) { Ok(pair) => pair, Err(e) => return e };
    let first = install(Ok(a), kind);
    if first < 0 { kobj::release(b); return first; }
    let second = install(Ok(b), kind);
    if second < 0 { close(first as i32); return second; }
    unsafe { put(out, [first as i32, second as i32]).err().unwrap_or(0) }
}

/// A `sockaddr_un`: the address without its family, and the key by which the
/// socket is found. An empty address is no name at all.
unsafe fn unix_address(ptr: u64, len: u64) -> Result<(Vec<u8>, Vec<u8>), i64> {
    if !(2..=110).contains(&len) { return Err(EINVAL); }
    let raw = crate::kernel::smp::keep(unsafe { bytes(ptr, len)? });
    if u16::from_ne_bytes([raw[0], raw[1]]) as u64 != AF_UNIX { return Err(EINVAL); }
    let name = &raw[2..];
    if name.first().is_none_or(|&b| b == 0) { return Ok((name.into(), name.into())); }
    let path = name.split(|&b| b == 0).next().unwrap();
    let text = core::str::from_utf8(path).map_err(|_| EINVAL)?;
    let mut stored: Vec<u8> = path.into();
    stored.push(0);
    Ok((stored, crate::kernel::vfs::locate(text, true)?.into_bytes()))
}

/// Tell the program an address, cut off if there is no room; the length it is
/// told is that of the whole.
unsafe fn put_address(ptr: u64, len_ptr: u64, name: &[u8]) -> Result<(), i64> {
    if ptr == 0 { return Ok(()); }
    let room: u32 = unsafe { get(len_ptr)? };
    let len = unsafe { fill_address(ptr, room, name)? };
    unsafe { put(len_ptr, len) }
}

unsafe fn fill_address(ptr: u64, room: u32, name: &[u8]) -> Result<u32, i64> {
    let mut address = (AF_UNIX as u16).to_ne_bytes().to_vec();
    address.extend_from_slice(name);
    let n = address.len().min(room as usize);
    unsafe { fillable(ptr, n as u64)? }.copy_from_slice(&address[..n]);
    Ok(address.len() as u32)
}

/// Whoever may write to a socket's file may speak to it.
fn may_reach(name: &[u8], key: &[u8]) -> Result<(), i64> {
    use crate::kernel::fs::permissions::{may, W};
    if name.first().is_none_or(|&b| b == 0) { return Ok(()); }
    may(core::str::from_utf8(key).unwrap_or(""), W)
}

fn file_exists(path: &str) -> bool {
    let mut stat = crate::kernel::vfs::LinuxStat::zeroed();
    unsafe { crate::kernel::vfs::vfs_stat_linux(path, &mut stat) == 0 }
}

unsafe fn bind(fd: i32, address: u64, len: u64) -> i64 {
    let id = match unix(fd) { Ok(id) => id, Err(e) => return e };
    let (name, key) = match unsafe { unix_address(address, len) } { Ok(a) => a, Err(e) => return e };
    if kobj::has_name(id) { return EINVAL; }
    if name.is_empty() {
        // Any abstract name that is free
        static mut NEXT: u32 = 0;
        let n = unsafe { NEXT = NEXT.wrapping_add(1); NEXT };
        let name = alloc::format!("\0{:05x}", n & 0xF_FFFF).into_bytes();
        return kobj::bind(id, &name, name.clone());
    }
    if kobj::is_bound(&key) { return EADDRINUSE; }
    if name[0] == 0 { return kobj::bind(id, &name, key); }
    let path = core::str::from_utf8(&key).unwrap_or("");
    if file_exists(path) { return EADDRINUSE; }
    // The file is empty and only there to be seen, and removed.
    let file = unsafe { crate::kernel::vfs::vfs_open(path, crate::kernel::fs::O_CREAT | crate::kernel::fs::O_WRONLY) };
    if file < 0 { return file; }
    close(file as i32);
    super::files::made(path, 0o777);
    kobj::bind(id, &name, key)
}

unsafe fn connect(fd: i32, address: u64, len: u64) -> i64 {
    if let Some(socket) = internet_socket(fd) { return unsafe { internet_connect(socket, address, len) }; }
    let id = match unix(fd) { Ok(id) => id, Err(e) => return e };
    let r = match unsafe { unix_address(address, len) } {
        Err(e) => e,
        Ok((name, _)) if name.is_empty() => EINVAL,
        Ok((name, key)) if let Err(e) = may_reach(&name, &key) => e,
        Ok((name, key)) => match kobj::connect(id, &key) {
            kobj::ECONNREFUSED if name[0] != 0 && !file_exists(core::str::from_utf8(&key).unwrap_or("")) => ENOENT,
            r => r,
        },
    };
    unsafe { or_wait(id, r, 0, true) }
}

unsafe fn accept(fd: i32, address: u64, len_ptr: u64, flags: u64) -> i64 {
    if let Some(socket) = internet_socket(fd) {
        let new = unsafe { handle_syscall(43, fd as u64, 0, 0, 0, 0).value };
        set_up_internet(new, flags);
        if new >= 0 && address != 0 { unsafe { name_of(new as i32, true, address, len_ptr); } }
        return unsafe { or_wait_internet(socket, new, 0) };
    }
    let id = match unix(fd) { Ok(id) => id, Err(e) => return e };
    if flags & !(NONBLOCK | CLOEXEC) != 0 { return EINVAL; }
    let new = match kobj::accept(id) {
        Ok(new) => new,
        Err(e) => return unsafe { or_wait(id, e, 0, false) },
    };
    if let Err(e) = unsafe { put_address(address, len_ptr, &kobj::peer_name(new).unwrap_or_default()) } {
        kobj::release(new);
        return e;
    }
    install(Ok(new), flags)
}

const DONTWAIT: u64 = 0x40;

/// `result`, unless it is `EAGAIN` and the socket may be waited for.
unsafe fn or_wait(id: Id, result: i64, flags: u64, sending: bool) -> i64 {
    if result == EAGAIN { unsafe { wait_for_socket(id, flags, sending, 0); } }
    result
}

unsafe fn wait_for_socket(id: Id, flags: u64, sending: bool, done: usize) {
    if flags & DONTWAIT != 0 || kobj::is_nonblock(id) { return; }
    let limit = kobj::socket_options(id).map_or(0, |o| if sending { o.send_timeout } else { o.receive_timeout });
    unsafe { wait((limit != 0).then_some(limit), u64::MAX, done); }
}

/// Send what is in `data`, to `address` if that is not 0. `None`: not a socket.
unsafe fn send_from(fd: i32, data: Buffers, flags: u64, address: u64, len: u64) -> Option<i64> {
    if let Some(socket) = internet_socket(fd) { return Some(unsafe { internet_send(socket, data, address, flags) }); }
    let id = match unix(fd) { Ok(id) => id, Err(e) => return (flags | address != 0 || fd < 0).then_some(e) };
    Some(unsafe { send(id, data, 0, 0, address, len, flags) })
}

unsafe fn send(id: Id, data: Buffers, control: u64, control_len: u64, address: u64, len: u64, flags: u64) -> i64 {
    // A stream takes everything before a call returns that may wait. What was
    // sent before it waited is known from then.
    let before = resumed().map_or(0, |r| r.done);
    let (result, total) = match unsafe { send_once(id, data, before, (control, control_len), (address, len)) } {
        Ok(r) => r,
        Err(e) => (e, 0),
    };
    match result {
        EAGAIN => {
            unsafe { wait_for_socket(id, flags, true, before); }
            if before > 0 { before as i64 } else { EAGAIN }
        }
        ..0 if before > 0 => before as i64,
        ..0 => result,
        sent => {
            let done = before + sent as usize;
            if done < total { unsafe { wait_for_socket(id, flags, true, done); } }
            done as i64
        }
    }
}

/// One attempt to send all but the first `skip` bytes. Returns the result, and
/// how many bytes there are in all.
unsafe fn send_once(id: Id, data: Buffers, skip: usize, control: (u64, u64), address: (u64, u64)) -> Result<(i64, usize), i64> {
    let buffers = unsafe { data.filled()? };
    let total = buffers.iter().map(|b| b.len()).sum();
    let mut skip_left = skip;
    let parts: Vec<&[u8]> = buffers.iter().map(|b| {
        let n = skip_left.min(b.len());
        skip_left -= n;
        &b[n..]
    }).collect();
    let to = match address.0 {
        0 => None,
        ptr => {
            let (name, key) = unsafe { unix_address(ptr, address.1)? };
            may_reach(&name, &key)?;
            Some(key)
        }
    };
    let (mut fds, mut by) = (Vec::new(), Credentials::current());
    if control.0 != 0 && control.1 != 0 {
        unsafe { read_control(control.0, control.1, &mut fds, &mut by)?; }
    }
    if skip > 0 { fds.clear(); }
    Ok((kobj::send(id, &parts, &fds, to.as_deref(), by), total))
}

const SOL_SOCKET:      i32 = 1;
const SCM_RIGHTS:      i32 = 1;
const SCM_CREDENTIALS: i32 = 2;
/// Size of a `cmsghdr`.
const HEADER: usize = 16;

/// Go through the control messages of a `sendmsg`.
unsafe fn read_control(ptr: u64, len: u64, fds: &mut Vec<FdEntry>, by: &mut Credentials) -> Result<(), i64> {
    if len > 64 * 1024 { return Err(-105); } // ENOBUFS
    let control = crate::kernel::smp::keep(unsafe { bytes(ptr, len)? });
    let mut at = 0;
    while at + HEADER <= control.len() {
        let size = u64::from_ne_bytes(control[at..at + 8].try_into().unwrap()) as usize;
        let word = |o: usize| i32::from_ne_bytes(control[at + o..at + o + 4].try_into().unwrap());
        if size < HEADER || size > control.len() - at { return Err(EINVAL); }
        let data = &control[at + HEADER..at + size];
        match (word(8), word(12)) {
            (SOL_SOCKET, SCM_RIGHTS) => for fd in data.chunks_exact(4) {
                const MAX: usize = 253;
                if fds.len() == MAX { return Err(EINVAL); }
                fds.push(entry(i32::from_ne_bytes(fd.try_into().unwrap()))?);
            },
            (SOL_SOCKET, SCM_CREDENTIALS) if data.len() == size_of::<Credentials>() => {
                // Nobody may pass for someone else.
                let claimed = Credentials { pid: word(16) as u32, uid: word(20) as u32, gid: word(24) as u32 };
                if claimed != *by { return Err(EPERM); }
            }
            _ => return Err(EINVAL),
        }
        at += size.next_multiple_of(8);
    }
    Ok(())
}

/// `struct msghdr`
#[derive(Clone, Copy)]
#[repr(C)]
struct MessageHeader {
    name: u64, name_len: u32, _pad: u32,
    parts: u64, part_count: u64,
    control: u64, control_len: u64,
    flags: u32, _pad2: u32,
}

unsafe fn send_message(fd: i32, header: u64, flags: u64) -> i64 {
    let h: MessageHeader = match unsafe { get(header) } { Ok(h) => h, Err(e) => return e };
    let data = Many(h.parts, h.part_count);
    if let Some(socket) = internet_socket(fd) { return unsafe { internet_send(socket, data, h.name, flags) }; }
    match unix(fd) {
        Ok(id) => unsafe { send(id, data, h.control, h.control_len, h.name, h.name_len as u64, flags) },
        Err(e) => e,
    }
}

const PEEK:    u64 = 0x2;
const WAITALL: u64 = 0x100;

/// Fill `data` with what a socket received. `None`: not a socket.
unsafe fn receive_into(fd: i32, data: Buffers, flags: u64, address: u64, len_ptr: u64) -> Option<i64> {
    if let Some(socket) = internet_socket(fd) { return Some(unsafe { internet_receive(socket, data, address, len_ptr, flags) }); }
    let id = match unix(fd) { Ok(id) => id, Err(e) => return (flags | address != 0 || fd < 0).then_some(e) };
    let r = match unsafe { receive_once(id, data, flags) } {
        Ok(message) => {
            let full = message.full;
            let r = unsafe { put_address(address, len_ptr, &message.from) };
            kobj::discard(message.fds);
            match r {
                Err(e) => e,
                Ok(()) if flags & 0x20 != 0 => full as i64, // MSG_TRUNC
                Ok(()) => message.len as i64,
            }
        }
        Err(e) => e,
    };
    Some(unsafe { or_wait(id, r, flags, false) })
}

unsafe fn receive_once(id: Id, data: Buffers, flags: u64) -> Result<kobj::Message, i64> {
    let mut buffers = unsafe { data.empty()? };
    let size = buffers.iter().map(|b| b.len()).sum();
    if flags & (WAITALL | DONTWAIT) == WAITALL && !kobj::is_nonblock(id) && !kobj::has_all(id, size) {
        return Err(EAGAIN);
    }
    kobj::receive(id, &mut buffers, flags & PEEK != 0)
}

unsafe fn receive_message(fd: i32, header: u64, flags: u64) -> i64 {
    let mut h: MessageHeader = match unsafe { get(header) } { Ok(h) => h, Err(e) => return e };
    let data = Many(h.parts, h.part_count);
    if let Some(socket) = internet_socket(fd) {
        // `name_len` lies in the header as a length of its own would.
        let r = unsafe { internet_receive(socket, data, h.name, header + 8, flags) };
        if r >= 0 { let _ = unsafe { put(header + 40, [0u64; 2]) }; }
        return r;
    }
    let id = match unix(fd) { Ok(id) => id, Err(e) => return e };
    let r = unsafe { receive_message_once(id, data, &mut h, flags) };
    let r = unsafe { or_wait(id, r, flags, false) };
    if r >= 0 { if let Err(e) = unsafe { put(header, h) } { return e; } }
    r
}

/// `recvmmsg` and `sendmmsg`: `count` messages with one call. Each has a header and after it
/// room for how long it was. Only the first is waited for; what had come by then counts.
unsafe fn many_messages(fd: i32, list: u64, count: u64, flags: u64, sending: bool) -> i64 {
    const SIZE: u64 = size_of::<MessageHeader>() as u64 + 8;
    let mut done = 0;
    while done < count.min(1024) {
        let header = list + done * SIZE;
        let flags = if done > 0 { flags | DONTWAIT } else { flags };
        let r = unsafe { if sending { send_message(fd, header, flags) } else { receive_message(fd, header, flags) } };
        if r < 0 { return if done > 0 { done as i64 } else { r }; }
        if let Err(e) = unsafe { put(header + SIZE - 8, r as u32) } { return e; }
        done += 1;
    }
    done as i64
}

unsafe fn receive_message_once(id: Id, data: Buffers, h: &mut MessageHeader, flags: u64) -> i64 {
    const CONTROL_CUT: u32 = 0x8;
    const DATA_CUT:    u32 = 0x20;
    const CMSG_CLOEXEC: u64 = 0x4000_0000;
    // Everything must be right before a message is taken: it can't be put back.
    let room = if h.control == 0 { 0 } else { h.control_len.min(64 * 1024) };
    let control = match unsafe { fillable(h.control, room) } { Ok(c) => c, Err(e) => return e };
    let message = match unsafe { receive_once(id, data, flags) } { Ok(m) => m, Err(e) => return e };

    h.flags = if message.full > message.len { DATA_CUT } else { 0 };
    if h.name != 0 {
        h.name_len = if message.from.is_empty() { 0 } else {
            unsafe { fill_address(h.name, h.name_len, &message.from) }.unwrap_or(0)
        };
    } else { h.name_len = 0; }

    let mut used = 0;
    let mut add = |used: &mut usize, kind: i32, data: &[u8]| {
        let at = *used;
        control[at..at + 8].copy_from_slice(&((HEADER + data.len()) as u64).to_ne_bytes());
        control[at + 8..at + 12].copy_from_slice(&SOL_SOCKET.to_ne_bytes());
        control[at + 12..at + 16].copy_from_slice(&kind.to_ne_bytes());
        control[at + 16..at + 16 + data.len()].copy_from_slice(data);
        *used = (at + HEADER + data.len()).next_multiple_of(8).min(room as usize);
    };
    let end = message.full == 0 && message.by == Credentials::UNKNOWN;
    if kobj::socket_options(id).is_some_and(|o| o.pass_credentials) && !end {
        let raw = message.by.to_bytes();
        if used + HEADER + raw.len() <= room as usize { add(&mut used, SCM_CREDENTIALS, &raw); }
        else { h.flags |= CONTROL_CUT; }
    }
    if !message.fds.is_empty() {
        let fit = (room as usize).saturating_sub(used + HEADER) / 4;
        let mut numbers = Vec::new();
        for (i, e) in message.fds.into_iter().enumerate() {
            let cloexec = flags & CMSG_CLOEXEC != 0;
            let fd = if i < fit { insert(FdEntry { cloexec, ..e }, 3) } else { e.release(); -1 };
            if fd < 0 { h.flags |= CONTROL_CUT; } else { numbers.extend_from_slice(&(fd as i32).to_ne_bytes()); }
        }
        if !numbers.is_empty() { add(&mut used, SCM_RIGHTS, &numbers); }
    }
    h.control_len = used as u64;
    if flags & CMSG_CLOEXEC != 0 { h.flags |= CMSG_CLOEXEC as u32; }
    if flags & DATA_CUT as u64 != 0 { message.full as i64 } else { message.len as i64 }
}

unsafe fn name_of(fd: i32, peer: bool, address: u64, len_ptr: u64) -> i64 {
    if let Some(socket) = internet_socket(fd) {
        let Some(name) = (unsafe { internet::address(socket, peer) }) else { return ENOTCONN };
        let room: u32 = match unsafe { get(len_ptr) } { Ok(r) => r, Err(e) => return e };
        let n = room.min(16) as usize;
        return match unsafe { fillable(address, n as u64) } {
            Ok(out) => { out.copy_from_slice(&name[..n]); unsafe { put(len_ptr, 16u32).err().unwrap_or(0) } }
            Err(e) => e,
        };
    }
    let id = match unix(fd) { Ok(id) => id, Err(e) => return e };
    let name = if peer { kobj::peer_name(id) } else { Some(kobj::name(id)) };
    match name {
        Some(name) if address != 0 => unsafe { put_address(address, len_ptr, &name).err().unwrap_or(0) },
        Some(_) => EFAULT,
        None => ENOTCONN,
    }
}

const SO_TYPE:       u64 = 3;
const SO_ERROR:      u64 = 4;
const SO_SNDBUF:     u64 = 7;
const SO_RCVBUF:     u64 = 8;
const SO_PASSCRED:   u64 = 16;
const SO_PEERCRED:   u64 = 17;
const SO_RCVTIMEO:   u64 = 20;
const SO_SNDTIMEO:   u64 = 21;
const SO_ACCEPTCONN: u64 = 30;
const SO_PROTOCOL:   u64 = 38;
const SO_DOMAIN:     u64 = 39;

unsafe fn set_option(fd: i32, level: u64, option: u64, value: u64, len: u64) -> i64 {
    if internet_socket(fd).is_some() {
        // Everything about UDP would have to be done if it were accepted.
        return if level == 17 { ENOPROTOOPT } else { 0 };
    }
    let id = match unix(fd) { Ok(id) => id, Err(e) => return e };
    if level != SOL_SOCKET as u64 { return EOPNOTSUPP; }
    let Some(options) = kobj::socket_options(id) else { return ENOTSOCK };
    match option {
        SO_RCVTIMEO | SO_SNDTIMEO if len < 16 => EINVAL,
        SO_RCVTIMEO | SO_SNDTIMEO => match unsafe { read_time(value, 1_000) } {
            Ok(ns) => {
                // For waits that begin at any time within a tick.
                let ticks = if ns == 0 { 0 } else { ns.div_ceil(kobj::TICK_NS) + 1 };
                if option == SO_RCVTIMEO { options.receive_timeout = ticks } else { options.send_timeout = ticks }
                0
            }
            Err(e) => e,
        },
        _ if len < 4 => EINVAL,
        SO_PASSCRED => match unsafe { get::<i32>(value) } {
            Ok(on) => { options.pass_credentials = on != 0; 0 }
            Err(e) => e,
        },
        // Reuse of addresses, buffer sizes and the like change nothing here.
        2 | 5 | 6 | SO_SNDBUF | SO_RCVBUF | 9 | 12 | 13 | 15 | 32 | 33 => 0,
        _ => ENOPROTOOPT,
    }
}

unsafe fn get_option(fd: i32, level: u64, option: u64, value: u64, len_ptr: u64) -> i64 {
    let room: u32 = match unsafe { get(len_ptr) } { Ok(r) => r, Err(e) => return e };
    let answer = |data: &[u8]| unsafe {
        let n = data.len().min(room as usize);
        match fillable(value, n as u64) {
            Ok(out) => { out.copy_from_slice(&data[..n]); put(len_ptr, n as u32).err().unwrap_or(0) }
            Err(e) => e,
        }
    };
    let number = |n: i32| answer(&n.to_ne_bytes());
    let time = |ticks: u64| {
        let timeval = ((ticks % 100 * 10_000) as u128) << 64 | (ticks / 100) as u128;
        answer(&timeval.to_le_bytes())
    };
    if let Some(socket) = internet_socket(fd) {
        let (bits, _) = unsafe { internet::readiness(socket) };
        return match (level, option) {
            (1, SO_ERROR)  => number(if bits & kobj::ERR != 0 { 111 } else { 0 }),
            (1, SO_TYPE)   => number(internet::kind(socket) as i32),
            (1, SO_DOMAIN) => number(AF_INET as i32),
            _ => number(0),
        };
    }
    let id = match unix(fd) { Ok(id) => id, Err(e) => return e };
    if level != SOL_SOCKET as u64 { return EOPNOTSUPP; }
    let (Some(info), Some(options)) = (kobj::socket_info(id), kobj::socket_options(id)) else { return ENOTSOCK };
    match option {
        SO_TYPE       => number(info.kind as i32),
        SO_ERROR      => number(kobj::take_error(id) as i32),
        SO_SNDBUF | SO_RCVBUF => number(kobj::BUFFER as i32),
        SO_PASSCRED   => number(options.pass_credentials as i32),
        SO_ACCEPTCONN => number(info.listening as i32),
        SO_DOMAIN     => number(AF_UNIX as i32),
        SO_PROTOCOL | 2 | 5 | 6 | 9 | 13 | 15 => number(0),
        SO_RCVTIMEO   => time(options.receive_timeout),
        SO_SNDTIMEO   => time(options.send_timeout),
        SO_PEERCRED   => {
            let by = if info.connected { info.peer_by } else { Credentials { pid: 0, uid: !0, gid: !0 } };
            answer(&by.to_bytes())
        }
        _ => ENOPROTOOPT,
    }
}

// ── Internet sockets: what the calls above do for them. ────────────────

fn set_up_internet(fd: i64, flags: u64) {
    if let Some(socket) = internet_socket(fd as i32) {
        internet::set_nonblock(socket, flags & NONBLOCK != 0);
        set_cloexec(fd as i32, flags & CLOEXEC != 0);
    }
}

/// `result`, unless it is `EAGAIN` and the socket may be waited for.
unsafe fn or_wait_internet(socket: i64, result: i64, flags: u64) -> i64 {
    if result == EAGAIN && flags & DONTWAIT == 0 && !internet::is_nonblock(socket) {
        unsafe { wait(None, kobj::readiness(Source::Internet(socket as i32)).look_at, 0); }
    }
    result
}

unsafe fn internet_connect(socket: i64, address: u64, len: u64) -> i64 {
    use internet::Connection::*;
    unsafe {
        if let Err(e) = bytes(address, len) { return e; }
        let start = || internet::sys_connect(socket, address as *const u8, len as usize);
        if internet::kind(socket) != internet::SOCK_STREAM { return start(); }
        match internet::connection(socket) {
            Idle => {
                let r = start();
                if r < 0 { return r; }
                if internet::is_nonblock(socket) { return -115; } // EINPROGRESS
            }
            Connecting if internet::is_nonblock(socket) => return -114, // EALREADY
            Connecting => {}
            Connected => return if resumed().is_some() { 0 } else { -106 }, // EISCONN
            Failed => return kobj::ECONNREFUSED,
        }
        or_wait_internet(socket, EAGAIN, 0)
    }
}

unsafe fn internet_send(socket: i64, data: Buffers, address: u64, flags: u64) -> i64 {
    // Data along with the first packet of a connection is not supported. Programs, such as
    // VLC, connect as usual when they are told so.
    const FAST_OPEN: u64 = 0x2000_0000;
    if flags & FAST_OPEN != 0 { return -95; } // EOPNOTSUPP
    unsafe {
        let whole = match data.filled() { Ok(parts) => parts.concat(), Err(e) => return e };
        let r = if address == 0 || internet::kind(socket) == internet::SOCK_STREAM {
            internet::sys_send(socket, whole.as_ptr(), whole.len(), 0)
        } else {
            if let Err(e) = bytes(address, 16) { return e; }
            internet::sys_sendto(socket, whole.as_ptr(), whole.len(), 0, address as *const u8, 16)
        };
        or_wait_internet(socket, r, flags)
    }
}

unsafe fn internet_receive(socket: i64, data: Buffers, address: u64, len_ptr: u64, flags: u64) -> i64 {
    unsafe {
        let mut parts = match data.empty() { Ok(parts) => parts, Err(e) => return e };
        let mut whole = alloc::vec![0u8; parts.iter().map(|p| p.len()).sum::<usize>().min(256 * 1024)];
        let mut from = [0u8; 16];
        let mut from_len = 0u32;
        let r = if internet::kind(socket) == internet::SOCK_STREAM {
            internet::sys_recv(socket, whole.as_mut_ptr(), whole.len(), 0)
        } else {
            internet::sys_recvfrom(socket, whole.as_mut_ptr(), whole.len(), 0, from.as_mut_ptr(), &mut from_len)
        };
        if r < 0 { return or_wait_internet(socket, r, flags); }
        let mut rest = &whole[..r as usize];
        for part in &mut parts {
            let n = part.len().min(rest.len());
            part[..n].copy_from_slice(&rest[..n]);
            rest = &rest[n..];
        }
        if address != 0 {
            let room: u32 = match get(len_ptr) { Ok(r) => r, Err(e) => return e };
            let n = room.min(from_len) as usize;
            match fillable(address, n as u64) { Ok(out) => out.copy_from_slice(&from[..n]), Err(e) => return e }
            if let Err(e) = put(len_ptr, from_len) { return e; }
        }
        r
    }
}

// ── Waiting for many ────────────────────────────────────────────────────────

/// There is nothing to report: wait, or if the time is over say so.
/// Only what was looked at since `kobj::watch_from_here` ends the wait.
unsafe fn nothing_yet(ticks: Option<u64>, look_at: u64) -> i64 {
    scheduler::waits_only_for(kobj::watched());
    unsafe { wait(ticks, look_at, 0); }
    scheduler::waits_only_for(Interest::ALL); // it did not wait
    0
}

#[derive(Clone, Copy)]
#[repr(C)]
struct PollFd { fd: i32, events: i16, revents: i16 }

unsafe fn poll(fds: u64, count: u64, ticks: Option<u64>) -> i64 {
    if count > 1024 { return EINVAL; }
    if count > 0 && !unsafe { pa::user_can_write(fds, count * size_of::<PollFd>() as u64) } { return EFAULT; }
    let mut look_at = u64::MAX;
    let mut ready = 0;
    kobj::watch_from_here();
    for i in 0..count {
        let at = (fds + i * size_of::<PollFd>() as u64) as *mut PollFd;
        let mut p = unsafe { at.read_unaligned() };
        let bits = if p.fd < 0 { 0 } else if let Some(source) = source(p.fd) {
            let now = kobj::readiness(source);
            look_at = look_at.min(now.look_at);
            // POLLRDNORM and POLLWRNORM are other names for the same.
            let same = (if now.bits & kobj::IN != 0 { 0x40 } else { 0 }) | (if now.bits & kobj::OUT != 0 { 0x100 } else { 0 });
            (now.bits | same) & (p.events as u16 as u32 | kobj::ERR | kobj::HUP | kobj::NVAL)
        } else { kobj::NVAL };
        p.revents = bits as i16;
        ready += (bits != 0) as i64;
        unsafe { at.write_unaligned(p); }
    }
    if ready > 0 { return ready; }
    unsafe { nothing_yet(ticks, look_at) }
}

unsafe fn select(count: u64, reads: u64, writes: u64, excepts: u64, ticks: Option<u64>) -> i64 {
    const WORDS: usize = 16;
    if count > 1024 { return EINVAL; }
    let words = count.div_ceil(64) as usize;
    let mut asked = [[0u64; WORDS]; 3];
    let sets = [reads, writes, excepts];
    for (set, &ptr) in asked.iter_mut().zip(&sets) {
        if ptr == 0 { continue; }
        for w in 0..words {
            match unsafe { get(ptr + w as u64 * 8) } { Ok(v) => set[w] = v, Err(e) => return e }
        }
    }
    let mut answer = [[0u64; WORDS]; 3];
    let mut look_at = u64::MAX;
    let mut ready = 0;
    kobj::watch_from_here();
    for fd in 0..count as usize {
        let (w, bit) = (fd / 64, 1u64 << (fd % 64));
        if (asked[0][w] | asked[1][w] | asked[2][w]) & bit == 0 { continue; }
        let Some(source) = source(fd as i32) else { return EBADF };
        let now = kobj::readiness(source);
        look_at = look_at.min(now.look_at);
        let causes = [kobj::IN | kobj::HUP | kobj::ERR, kobj::OUT | kobj::ERR, 0];
        for k in 0..3 {
            if asked[k][w] & bit != 0 && now.bits & causes[k] != 0 {
                answer[k][w] |= bit;
                ready += 1;
            }
        }
    }
    if ready == 0 { unsafe { nothing_yet(ticks, look_at); } }
    for (set, &ptr) in answer.iter().zip(&sets) {
        if ptr == 0 { continue; }
        for w in 0..words { let _ = unsafe { put(ptr + w as u64 * 8, set[w]) }; }
    }
    ready
}

/// Size of `struct epoll_event`, which is packed on x86-64, and where its data is.
const EPOLL_EVENT: u64 = if cfg!(target_arch = "x86_64") { 12 } else { 16 };
const EPOLL_DATA:  u64 = EPOLL_EVENT - 8;

unsafe fn epoll_control(fd: i32, operation: u64, target: i32, event: u64) -> i64 {
    let id = match object(fd) { Ok(id) => id, Err(e) => return e };
    let Some(on) = source(target) else { return EBADF };
    let change = match operation { 1 => Change::Add, 2 => Change::Remove, 3 => Change::Modify, _ => return EINVAL };
    let (mut events, mut data) = (0u32, 0u64);
    if change != Change::Remove {
        match unsafe { (get(event), get(event.wrapping_add(EPOLL_DATA))) } {
            (Ok(e), Ok(d)) => (events, data) = (e, d),
            (Err(e), _) | (_, Err(e)) => return e,
        }
    }
    kobj::epoll_change(id, change, target, on, events, data)
}

unsafe fn epoll_wait(fd: i32, events: u64, max: i32, ticks: Option<u64>) -> i64 {
    let id = match object(fd) { Ok(id) if kobj::is_epoll(id) => id, Ok(_) => return EINVAL, Err(e) => return e };
    if max <= 0 { return EINVAL; }
    // More than there can be descriptors.
    let max = (max as u64).min(1024);
    if !unsafe { pa::user_can_write(events, max * EPOLL_EVENT) } { return EFAULT; }
    let mut found = Vec::new();
    kobj::watch_from_here();
    let look_at = kobj::epoll_collect(id, max as usize, &mut found);
    for (i, &(bits, data)) in found.iter().enumerate() {
        let at = events + i as u64 * EPOLL_EVENT;
        let _ = unsafe { put(at, bits).and_then(|_| put(at + EPOLL_DATA, data)) };
    }
    let count = found.len() as i64;
    drop(found);
    if count > 0 { return count; }
    unsafe { nothing_yet(ticks, look_at) }
}

// ── Timers and files in memory ──────────────────────────────────────────────

fn timespec(ns: u64) -> [u64; 2] { [ns / 1_000_000_000, ns % 1_000_000_000] }

unsafe fn get_timer(fd: i32, out: u64) -> i64 {
    match object(fd).map(kobj::timer_get) {
        Ok(Some((left, interval))) => unsafe { put(out, [timespec(interval), timespec(left)]).err().unwrap_or(0) },
        Ok(None) => EINVAL,
        Err(e) => e,
    }
}

unsafe fn set_timer(fd: i32, flags: u64, new: u64, old: u64) -> i64 {
    const ABSOLUTE: u64 = 1;
    let id = match object(fd) { Ok(id) => id, Err(e) => return e };
    let Some(realtime) = kobj::timer_is_realtime(id) else { return EINVAL };
    if flags & !3 != 0 { return EINVAL; }
    // `struct itimerspec`: the interval, then the first time
    let (interval, value) = match unsafe { (read_time(new, 1), read_time(new.wrapping_add(16), 1)) } {
        (Ok(i), Ok(v)) => (i, v),
        (Err(e), _) | (_, Err(e)) => return e,
    };
    if old != 0 {
        let r = unsafe { get_timer(fd, old) };
        if r < 0 { return r; }
    }
    let next = if value == 0 { 0 } else if flags & ABSOLUTE == 0 {
        // Part of the current tick is over already.
        kobj::now_ns().saturating_add(kobj::TICK_NS).saturating_add(value)
    } else {
        let base = if realtime { realtime_base(unsafe { get_ticks() }).saturating_mul(1_000_000_000) } else { 0 };
        value.saturating_sub(base).max(1)
    };
    kobj::timer_set(id, next, interval);
    0
}

unsafe fn memory_file(name: u64, flags: u64) -> i64 {
    const ON_EXEC:  u64 = 1;
    const SEALABLE: u64 = 2;
    if flags & !(ON_EXEC | SEALABLE | 8 | 16) != 0 { return EINVAL; }
    let Some(name) = (unsafe { super::syscall::user_string(name) }) else { return EFAULT };
    if name.len() > 249 { return EINVAL; }
    // The flag 8 (no execution) seals that, so it allows seals.
    install(kobj::memory_file(flags & (SEALABLE | 8) != 0), if flags & ON_EXEC != 0 { CLOEXEC } else { 0 })
}

/// `signalfd`: signals to read, as 128 bytes each. `fd` is -1 for a new descriptor.
unsafe fn signal_fd(fd: i32, set: u64, size: u64, flags: u64) -> i64 {
    if size != 8 || flags & !(CLOEXEC | NONBLOCK) != 0 { return EINVAL; }
    let set = match unsafe { get::<u64>(set) } { Ok(s) => s & !(1 << 8 | 1 << 18), Err(e) => return e }; // SIGKILL, SIGSTOP
    if fd == -1 { return install(kobj::signals(None, set), flags); }
    match object(fd).and_then(|id| kobj::signals(Some(id), set)) { Ok(_) => fd as i64, Err(e) => e }
}

/// `fallocate`, for files in memory: only making room.
fn allocate(fd: i32, mode: u64, offset: u64, len: u64) -> i64 {
    let id = match entry(fd) {
        Ok(e) if e.backend == FdBackend::Object && kobj::is_memory_file(e.raw_fd) => e.raw_fd,
        Ok(_) => return EOPNOTSUPP,
        Err(e) => return e,
    };
    if mode != 0 { return EOPNOTSUPP; }
    if len == 0 || (offset | len | offset.wrapping_add(len)) as i64 <= 0 { return EINVAL; }
    let (_, size) = kobj::mode_and_size(id);
    if offset + len <= size { return 0; }
    kobj::resize(id, offset + len)
}

/// The file in memory that `fd` stands for.
pub fn memory_object(fd: i32) -> Option<Id> { object(fd).ok().filter(|&id| kobj::is_memory_file(id)) }
