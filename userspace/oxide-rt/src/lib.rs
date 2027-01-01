//! oxide-rt — Minimal runtime library for OxideOS user-space programs.
//!
//! Provides:
//!  - Raw `syscall!` macro for the kernel's own calls
//!  - High-level syscall wrappers (print, exit, sleep, …)
//!  - `#[panic_handler]` that prints the panic message and exits with code 1
//!  - `_start` entry point that calls the program's `fn oxide_main()`
//!
//! # Usage
//! In your program crate:
//! ```rust
//! #![no_std]
//! #![no_main]
//! use oxide_rt::println;
//!
//! #[no_mangle]
//! pub extern "C" fn oxide_main() {
//!     println!("Hello from Rust!");
//! }
//! ```

#![no_std]

extern crate alloc;

use core::fmt::{self, Write};

// ── Global allocator ─────────────────────────────────────────────────────
//
// Provides a `#[global_allocator]` for all OxideOS user-space programs so they
// can freely use `alloc::vec::Vec`, `alloc::string::String`, `Box`, etc.
//
// Strategy: sizes are rounded up to a power of two. Freed memory goes on a list
// for its size and is used again for the same size; new memory is taken from
// the end of the heap, which grows with the `brk` syscall. Programs have one
// thread, so there are no locks.

use core::alloc::{GlobalAlloc, Layout};
use core::sync::atomic::{AtomicUsize, Ordering};

struct BumpAlloc;

/// Virtual address of the next free byte in the heap.
/// Value 0 means "not yet initialised — call brk(0) on first use".
static HEAP_PTR: AtomicUsize = AtomicUsize::new(0);

/// For each power of two, the first free block; each starts with the address of
/// the next one.
static FREE: [AtomicUsize; 48] = [const { AtomicUsize::new(0) }; 48];

/// Which list a block belongs to; it holds `1 << class` bytes.
fn class_of(layout: Layout) -> usize {
    layout.size().max(layout.align()).max(16).next_power_of_two().trailing_zeros() as usize
}

unsafe impl GlobalAlloc for BumpAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let class = class_of(layout);
        if class >= FREE.len() { return core::ptr::null_mut(); }
        let free = FREE[class].load(Ordering::Relaxed);
        if free != 0 {
            FREE[class].store(unsafe { *(free as *const usize) }, Ordering::Relaxed);
            return free as *mut u8;
        }
        let size  = 1usize << class;
        // Large blocks need no more than whole pages.
        let align = size.min(4096).max(layout.align());

        // Lazy-initialise: ask the kernel for the current break.
        let current = {
            let c = HEAP_PTR.load(Ordering::Relaxed);
            if c == 0 {
                let base = unsafe { raw::syscall1(sys::BRK, 0) };
                if base <= 0 { return core::ptr::null_mut(); }
                HEAP_PTR.store(base as usize, Ordering::Relaxed);
                base as usize
            } else {
                c
            }
        };

        // Align the bump pointer up.
        let aligned  = (current + align - 1) & !(align - 1);
        let new_end  = aligned + size;

        // Extend the kernel's heap break to cover the new allocation.
        let result = unsafe { raw::syscall1(sys::BRK, new_end as u64) };
        if result < new_end as i64 {
            return core::ptr::null_mut();           // OOM
        }

        HEAP_PTR.store(new_end, Ordering::Relaxed);
        aligned as *mut u8
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let class = class_of(layout);
        unsafe { *(ptr as *mut usize) = FREE[class].load(Ordering::Relaxed); }
        FREE[class].store(ptr as usize, Ordering::Relaxed);
    }

    /// Growing within the block needs no copy.
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new = unsafe { Layout::from_size_align_unchecked(new_size, layout.align()) };
        if class_of(new) == class_of(layout) { return ptr; }
        let to = unsafe { self.alloc(new) };
        if !to.is_null() {
            unsafe {
                core::ptr::copy_nonoverlapping(ptr, to, layout.size().min(new_size));
                self.dealloc(ptr, layout);
            }
        }
        to
    }
}

#[global_allocator]
static ALLOCATOR: BumpAlloc = BumpAlloc;

// Re-export the most common alloc types so programs can write
// `use oxide_rt::alloc_prelude::*` instead of `extern crate alloc`.
pub mod alloc_prelude {
    pub use alloc::boxed::Box;
    pub use alloc::string::{String, ToString};
    pub use alloc::vec::Vec;
    pub use alloc::format;
}

// ── Raw syscall ABI ──────────────────────────────────────────────────────────
// rax = syscall number
// rdi, rsi, rdx, r10, r8, r9 = arguments
// return value in rax

#[macro_export]
macro_rules! syscall {
    ($nr:expr) => { $crate::raw::syscall0($nr) };
    ($nr:expr, $a1:expr) => { $crate::raw::syscall1($nr, $a1 as u64) };
    ($nr:expr, $a1:expr, $a2:expr) => { $crate::raw::syscall2($nr, $a1 as u64, $a2 as u64) };
    ($nr:expr, $a1:expr, $a2:expr, $a3:expr) => {
        $crate::raw::syscall3($nr, $a1 as u64, $a2 as u64, $a3 as u64)
    };
}

/// The way into the kernel: `int 0x80` on x86-64, `svc #1` on ARM, with the same
/// numbers and arguments.
pub mod raw {
    #[inline(always)]
    unsafe fn call(nr: u64, a: [u64; 5]) -> i64 {
        let ret: i64;
        unsafe {
            #[cfg(target_arch = "x86_64")]
            core::arch::asm!("int 0x80", inlateout("rax") nr => ret,
                in("rdi") a[0], in("rsi") a[1], in("rdx") a[2], in("r10") a[3], in("r8") a[4], options(nostack));
            #[cfg(target_arch = "aarch64")]
            core::arch::asm!("svc #1", in("x8") nr, inlateout("x0") a[0] => ret,
                in("x1") a[1], in("x2") a[2], in("x3") a[3], in("x4") a[4], options(nostack));
        }
        ret
    }

    #[inline(always)]
    pub unsafe fn syscall0(nr: u64) -> i64 { unsafe { call(nr, [0; 5]) } }
    #[inline(always)]
    pub unsafe fn syscall1(nr: u64, a: u64) -> i64 { unsafe { call(nr, [a, 0, 0, 0, 0]) } }
    #[inline(always)]
    pub unsafe fn syscall2(nr: u64, a: u64, b: u64) -> i64 { unsafe { call(nr, [a, b, 0, 0, 0]) } }
    #[inline(always)]
    pub unsafe fn syscall3(nr: u64, a: u64, b: u64, c: u64) -> i64 { unsafe { call(nr, [a, b, c, 0, 0]) } }
    #[inline(always)]
    pub unsafe fn syscall4(nr: u64, a: u64, b: u64, c: u64, d: u64) -> i64 { unsafe { call(nr, [a, b, c, d, 0]) } }
    #[inline(always)]
    pub unsafe fn syscall5(nr: u64, a: u64, b: u64, c: u64, d: u64, e: u64) -> i64 { unsafe { call(nr, [a, b, c, d, e]) } }
}

// ── Syscall numbers (Linux x86-64 ABI) ──────────────────────────────────────
// Standard syscalls match Linux x86-64 numbers.
// OxideOS-specific syscalls use numbers ≥ 400.
pub mod sys {
    // POSIX / Linux-compatible
    pub const READ:     u64 = 0;
    pub const WRITE:    u64 = 1;
    pub const OPEN:     u64 = 2;
    pub const CLOSE:    u64 = 3;
    pub const STAT:     u64 = 4;
    pub const FSTAT:    u64 = 5;
    pub const MMAP:     u64 = 9;
    pub const MUNMAP:   u64 = 11;
    pub const BRK:      u64 = 12;
    pub const SIGACTION: u64 = 13;
    pub const SIGRETURN: u64 = 15;
    pub const IOCTL:    u64 = 16;
    pub const PIPE:     u64 = 22;
    pub const SHMGET:   u64 = 29;
    pub const SHMAT:    u64 = 30;
    pub const DUP2:     u64 = 33;
    pub const SLEEP:    u64 = 35;
    pub const GETPID:   u64 = 39;
    pub const SOCKET:   u64 = 41;
    pub const CONNECT:  u64 = 42;
    pub const ACCEPT:   u64 = 43;
    pub const SENDTO:   u64 = 44;
    pub const RECVFROM: u64 = 45;
    pub const BIND:     u64 = 49;
    pub const LISTEN:   u64 = 50;
    pub const FORK:     u64 = 57;
    pub const EXEC:     u64 = 59;
    pub const EXIT:     u64 = 60;
    pub const WAIT:     u64 = 61;
    pub const KILL:     u64 = 62;
    pub const SHMDT:    u64 = 67;
    pub const FCNTL:    u64 = 72;
    pub const TRUNCATE: u64 = 76;
    pub const FTRUNCATE: u64 = 77;
    pub const READDIR:  u64 = 78;
    pub const GETCWD:   u64 = 79;
    pub const CHDIR:    u64 = 80;
    pub const RENAME:   u64 = 82;
    pub const MKDIR:    u64 = 83;
    pub const UNLINK:   u64 = 87;
    pub const CHMOD:    u64 = 90;
    pub const CHOWN:    u64 = 92;
    pub const GETTIME:  u64 = 96;
    pub const SETPGID:  u64 = 109;
    pub const GETPGRP:  u64 = 111;
    pub const CLOCK_GETTIME: u64 = 228;
    // OxideOS-specific (≥ 400)
    pub const PRINT:        u64 = 400;
    pub const GETCHAR:      u64 = 401;
    pub const GET_SYSTEM_INFO: u64 = 402;
    pub const GETENV:       u64 = 403;
    pub const SETENV:       u64 = 404;
    pub const EXEC_ARGS:    u64 = 405;
    pub const SEND:         u64 = 406;
    pub const RECV:         u64 = 407;
    pub const CLOSE_SOCKET: u64 = 408;
    pub const MSGQ_CREATE:  u64 = 415;
    pub const MSGSND:       u64 = 416;
    pub const MSGRCV:       u64 = 417;
    pub const MSGQ_DESTROY: u64 = 418;
    pub const MSGRCV_WAIT:  u64 = 419;
    pub const MSGQ_LEN:     u64 = 420;
    pub const DNS_RESOLVE:  u64 = 435;
    /// Path-based directory listing (OxideOS-specific; 78 is Linux getdents).
    pub const READDIR_PATH: u64 = 438;
    pub const ACCOUNT:      u64 = 442;
}

// ── TTY / termios structs ─────────────────────────────────────────────────────

/// POSIX termios (matching the kernel layout).
#[repr(C)]
#[derive(Copy, Clone)]
pub struct Termios {
    pub c_iflag: u32,
    pub c_oflag: u32,
    pub c_cflag: u32,
    pub c_lflag: u32,
    pub c_line:  u8,
    pub c_cc: [u8; 32],
    _pad: [u8; 3],
}

impl Termios {
    pub const fn zeroed() -> Self {
        Self { c_iflag: 0, c_oflag: 0, c_cflag: 0, c_lflag: 0,
               c_line: 0, c_cc: [0u8; 32], _pad: [0u8; 3] }
    }
}

/// Terminal window size returned by TIOCGWINSZ.
#[repr(C)]
#[derive(Copy, Clone)]
pub struct Winsize {
    pub ws_row:    u16,
    pub ws_col:    u16,
    pub ws_xpixel: u16,
    pub ws_ypixel: u16,
}

/// ioctl request codes.
pub mod ioctl {
    pub const TCGETS:     u64 = 0x5401;
    pub const TCSETS:     u64 = 0x5402;
    pub const TCSETSW:    u64 = 0x5403;
    pub const TCSETSF:    u64 = 0x5404;
    pub const TIOCGPGRP:  u64 = 0x540F;
    pub const TIOCSPGRP:  u64 = 0x5410;
    pub const TIOCGWINSZ: u64 = 0x5413;
    pub const TIOCSWINSZ: u64 = 0x5414;
    /// The session of a pseudo-terminal; the console has none.
    pub const TIOCGSID:   u64 = 0x5429;
}

/// Perform an ioctl on `fd`. `arg` is typically a pointer to a struct.
#[inline]
pub fn ioctl(fd: i32, request: u64, arg: u64) -> i64 {
    unsafe { raw::syscall3(sys::IOCTL, fd as u64, request, arg) }
}

// ── Signal handling ───────────────────────────────────────────────────────────

/// Standard signal numbers.
pub mod sig {
    pub const SIGHUP:  u32 = 1;
    pub const SIGINT:  u32 = 2;
    pub const SIGQUIT: u32 = 3;
    pub const SIGKILL: u32 = 9;
    pub const SIGTERM: u32 = 15;
    pub const SIGCHLD: u32 = 17;
    pub const SIGCONT: u32 = 18;
    pub const SIGSTOP: u32 = 19;
}

/// Default signal action (terminate the process for most signals).
pub const SIG_DFL: u64 = 0;
/// Ignore this signal.
pub const SIG_IGN: u64 = 1;

/// Type alias for a signal handler function pointer.
pub type SigHandler = unsafe extern "C" fn(signum: i32);

/// Register a signal handler for `signum`.
/// `handler` is the user-space function to call, or `SIG_DFL`/`SIG_IGN`.
/// Returns 0 on success, negative on error.
#[inline]
pub fn sigaction(signum: u32, handler: u64) -> i64 {
    unsafe { raw::syscall3(sys::SIGACTION, signum as u64, handler, 0) }
}

/// Restore the context saved before a signal handler was called.
/// Programs should not normally call this directly — the trampoline handles it.
#[inline]
pub fn sigreturn() -> i64 {
    unsafe { raw::syscall1(sys::SIGRETURN, 0) }
}

/// Send signal `signum` to process `pid`. Returns 0 on success.
#[inline]
pub fn kill_signal(pid: u32, signum: u32) -> i64 {
    unsafe { raw::syscall2(sys::KILL, pid as u64, signum as u64) }
}

// ── Shared memory ─────────────────────────────────────────────────────────────

/// Create or open a shared memory segment identified by `key`.
/// `size` is the minimum size in bytes.
/// Returns the segment id (≥ 0) or a negative error code.
#[inline]
pub fn shmget(key: u32, size: usize) -> i64 {
    unsafe { raw::syscall3(sys::SHMGET, key as u64, size as u64, 0x0200) } // IPC_CREAT
}

/// Attach shared memory segment `shmid` into this process.
/// Returns the virtual address as a positive i64, or negative on error.
#[inline]
pub fn shmat(shmid: u32) -> i64 {
    unsafe { raw::syscall2(sys::SHMAT, shmid as u64, 0) }
}

/// Detach the shared memory segment previously mapped at `addr`.
#[inline]
pub fn shmdt(addr: usize) -> i64 {
    unsafe { raw::syscall1(sys::SHMDT, addr as u64) }
}

// ── File permissions ──────────────────────────────────────────────────────────

/// Change permission bits on `path` (RamFS only for now).
/// `mode` is a POSIX octal mode, e.g. `0o644`.
#[inline]
pub fn chmod(path: &str, mode: u16) -> i64 {
    // Linux ABI: chmod(const char *path, mode_t mode).
    with_c_path(path, |p| unsafe { raw::syscall2(sys::CHMOD, p, mode as u64) })
}

/// Change owner and group of `path`.
#[inline]
pub fn chown(path: &str, uid: u32, gid: u32) -> i64 {
    // Linux ABI: chown(const char *path, uid_t uid, gid_t gid).
    with_c_path(path, |p| unsafe { raw::syscall3(sys::CHOWN, p, uid as u64, gid as u64) })
}

/// Read the value of environment variable `key` into `buf`.
/// Returns bytes written on success, negative if not found.
#[inline]
pub fn getenv_bytes(key: &str, buf: &mut [u8]) -> i64 {
    let kb = key.as_bytes();
    unsafe { raw::syscall4(sys::GETENV, kb.as_ptr() as u64, kb.len() as u64,
                           buf.as_mut_ptr() as u64, buf.len() as u64) }
}

/// Set (or create) environment variable `key=val`.
/// Passing an empty `val` removes the key. Returns 0 on success.
#[inline]
pub fn setenv(key: &str, val: &str) -> i64 {
    let kb = key.as_bytes();
    let vb = val.as_bytes();
    unsafe { raw::syscall4(sys::SETENV, kb.as_ptr() as u64, kb.len() as u64,
                           vb.as_ptr() as u64, vb.len() as u64) }
}

/// Logging in, passwords and users: `what` and `parts` are as in `accounts::call` of the
/// kernel. The result is the error, or 0.
pub fn account(what: u64, parts: &[&str]) -> i64 {
    let text = parts.join("\0");
    unsafe { raw::syscall3(sys::ACCOUNT, what, text.as_ptr() as u64, text.len() as u64) }
}

/// Remove (unlink) a file at `path`.  Returns 0 on success.
#[inline]
pub fn unlink(path: &str) -> i64 {
    // Linux ABI: unlink(const char *path).
    with_c_path(path, |p| unsafe { raw::syscall1(sys::UNLINK, p) })
}

/// Rename/move a file.  Returns 0 on success.
#[inline]
pub fn rename(old_path: &str, new_path: &str) -> i64 {
    // Linux ABI: rename(const char *old, const char *new).
    with_c_path(old_path, |o| with_c_path(new_path, |n| unsafe {
        raw::syscall2(sys::RENAME, o, n)
    }))
}

/// Truncate an open file descriptor to `length` bytes.  Returns 0 on success.
/// (This is POSIX `ftruncate`; the name is kept for existing callers.)
#[inline]
pub fn truncate(fd: i32, length: u64) -> i64 {
    unsafe { raw::syscall2(sys::FTRUNCATE, fd as u64, length) }
}

// ── High-level wrappers ──────────────────────────────────────────────────────

#[repr(C)]
#[derive(Copy, Clone)]
pub struct IpcMessage {
    pub type_id: u32,
    pub size: u32,
    pub data: [u8; 256],
}

impl IpcMessage {
    pub const fn empty() -> Self {
        Self { type_id: 0, size: 0, data: [0; 256] }
    }
}

/// Create or open a message queue. Returns the queue ID on success, or a negative error code.
#[inline]
pub fn msgq_create(id: u32) -> i64 {
    unsafe { raw::syscall1(sys::MSGQ_CREATE, id as u64) }
}

/// Send a message to the specified queue. Returns 0 on success, or a negative error code.
#[inline]
pub fn msgsnd(id: u32, type_id: u32, data: &[u8]) -> i64 {
    unsafe { raw::syscall4(sys::MSGSND, id as u64, type_id as u64, data.as_ptr() as u64, data.len() as u64) }
}

/// Non-blocking receive. Returns 0 on success, -EAGAIN if the queue is empty.
#[inline]
pub fn msgrcv(id: u32, msg_out: &mut IpcMessage) -> i64 {
    unsafe { raw::syscall2(sys::MSGRCV, id as u64, msg_out as *mut IpcMessage as u64) }
}

/// Destroy a message queue. Returns 0 on success or a negative error code.
#[inline]
pub fn msgq_destroy(id: u32) -> i64 {
    unsafe { raw::syscall1(sys::MSGQ_DESTROY, id as u64) }
}

/// Blocking receive. The task sleeps until a message is available.
/// Returns 0 on success or a negative error code.
#[inline]
pub fn msgrcv_wait(id: u32, msg_out: &mut IpcMessage) -> i64 {
    unsafe { raw::syscall2(sys::MSGRCV_WAIT, id as u64, msg_out as *mut IpcMessage as u64) }
}

/// Returns the number of pending messages in the queue, or a negative error code.
#[inline]
pub fn msgq_len(id: u32) -> i64 {
    unsafe { raw::syscall1(sys::MSGQ_LEN, id as u64) }
}

/// Print raw bytes to stdout: the console, unless redirected or piped.
#[inline]
pub fn print_bytes(s: &[u8]) {
    write(1, s);
}

/// Print a `&str` to stdout.
#[inline]
pub fn print_str(s: &str) {
    print_bytes(s.as_bytes());
}

/// Exit the current process.
#[inline]
pub fn exit(code: i32) -> ! {
    unsafe { raw::syscall1(sys::EXIT, code as u64) };
    loop {} // unreachable, satisfies `-> !`
}

/// Sleep for `ms` milliseconds.
#[inline]
pub fn sleep_ms(ms: u64) {
    unsafe { raw::syscall1(sys::SLEEP, ms) };
}

/// Read one character from stdin. Returns `None` if the buffer is empty.
#[inline]
pub fn getchar() -> Option<u8> {
    let r = unsafe { raw::syscall0(sys::GETCHAR) };
    if r < 0 { None } else { Some(r as u8) }
}

/// Return the current timer tick count.
#[inline]
pub fn get_time() -> u64 {
    unsafe { raw::syscall0(sys::GETTIME) as u64 }
}

/// Wall-clock time in seconds since 1970-01-01 UTC, from the hardware clock.
/// `None` if the kernel has no clock or it reads as before 2024 (unset).
pub fn unix_time() -> Option<u64> {
    let mut ts = [0u64; 2];
    let r = unsafe { raw::syscall2(sys::CLOCK_GETTIME, 0, ts.as_mut_ptr() as u64) };
    // 1_704_067_200 = 2024-01-01T00:00:00Z.
    if r < 0 || ts[0] < 1_704_067_200 { None } else { Some(ts[0]) }
}

/// Return the current process PID.
#[inline]
pub fn getpid() -> u32 {
    unsafe { raw::syscall0(sys::GETPID) as u32 }
}

/// Fork the current process.  Returns child PID to parent, 0 to child.
/// Returns negative on error.
#[inline]
pub fn fork() -> i64 {
    unsafe { raw::syscall0(sys::FORK) }
}

/// Move process `pid` to the process group `group`; 0 is the caller, or the
/// group that has the process's own number.
#[inline]
pub fn setpgid(pid: u32, group: u32) -> i64 {
    unsafe { raw::syscall2(sys::SETPGID, pid as u64, group as u64) }
}

/// The process group of the caller.
#[inline]
pub fn getpgrp() -> u32 {
    unsafe { raw::syscall0(sys::GETPGRP) as u32 }
}

/// Wait for child `pid` to exit.  Returns child's exit code.
#[inline]
pub fn waitpid(pid: u32) -> i64 {
    unsafe { raw::syscall1(sys::WAIT, pid as u64) }
}

/// Set the heap break to `new_end`.  Pass 0 to query current break.
/// Returns new (or current) break on success, negative on error.
#[inline]
pub fn brk(new_end: u64) -> i64 {
    unsafe { raw::syscall1(sys::BRK, new_end) }
}

/// Map `len` bytes of anonymous zeroed memory (MAP_ANONYMOUS|MAP_PRIVATE).
/// Returns a pointer to the mapped region, or null on failure.
/// The region persists until the process exits (munmap is a no-op).
#[inline]
pub fn mmap_anon(len: usize) -> *mut u8 {
    let r = unsafe { raw::syscall2(sys::MMAP, 0u64, len as u64) };
    if r <= 0 { core::ptr::null_mut() } else { r as *mut u8 }
}

/// Unmap a previously mapped region. Currently a no-op stub.
#[inline]
pub fn munmap(_ptr: *mut u8, _len: usize) -> i64 {
    unsafe { raw::syscall2(sys::MUNMAP, _ptr as u64, _len as u64) }
}

/// Send SIGKILL to `pid`.  Returns 0 on success.
#[inline]
pub fn kill(pid: u32) -> i64 {
    unsafe { raw::syscall1(sys::KILL, pid as u64) }
}

/// Duplicate `old_fd` to `new_fd`.  Returns `new_fd` on success.
#[inline]
pub fn dup2(old_fd: i32, new_fd: i32) -> i64 {
    unsafe { raw::syscall2(sys::DUP2, old_fd as u64, new_fd as u64) }
}

/// Allocate an anonymous pipe.  On success writes the read and write FDs into
/// `*r` and `*w` respectively and returns 0.  Returns negative on error.
#[inline]
pub fn pipe(r: *mut i32, w: *mut i32) -> i64 {
    unsafe { raw::syscall2(sys::PIPE, r as u64, w as u64) }
}

/// Make reads and writes on a pipe `fd` return EAGAIN (-6) instead of waiting.
#[inline]
pub fn set_nonblocking(fd: i32) -> i64 {
    const F_SETFL:    u64 = 4;
    const O_NONBLOCK: u64 = 0x800;
    unsafe { raw::syscall3(sys::FCNTL, fd as u64, F_SETFL, O_NONBLOCK) }
}

/// Read directory entries from `path` into `buf`.
/// Each entry is `<name>\n` for files, `<name>/\n` for directories.
/// Returns bytes written, or negative on error.
#[inline]
pub fn readdir(path: &str, buf: &mut [u8]) -> i64 {
    unsafe {
        raw::syscall4(sys::READDIR_PATH,
            path.as_ptr() as u64, path.len() as u64,
            buf.as_mut_ptr() as u64, buf.len() as u64)
    }
}

/// Execute the program at `path`, replacing the current process image.
/// On success this never returns.
#[inline]
pub fn exec(path: &str) -> i64 {
    // Linux ABI: execve(const char *path, argv, envp); argv/envp unused here.
    with_c_path(path, |p| unsafe { raw::syscall3(sys::EXEC, p, 0, 0) })
}

/// Execute the program at `path` with the given argument string.
/// `args` is a space-separated list of argv[1..] arguments (NOT including the
/// program name).  On success this never returns.
#[inline]
pub fn exec_args(path: &str, args: &str) -> i64 {
    unsafe {
        raw::syscall4(sys::EXEC_ARGS,
            path.as_ptr() as u64, path.len() as u64,
            args.as_ptr() as u64, args.len() as u64)
    }
}

/// Execute the program at `path` with exactly these arguments, which may be
/// empty or have blanks in them. Only returns on error.
pub fn exec_argv(path: &str, args: &[alloc::string::String]) -> i64 {
    let mut joined = alloc::string::String::new();
    for a in args { joined.push_str(a); joined.push('\0'); }
    exec_args(path, &joined)
}

/// Longest path, in bytes, that `open`, `stat` and `chdir` accept.
const PATH_MAX: usize = 512;

/// Call `f` with a NUL-terminated copy of `path`, as the kernel's Linux-ABI
/// path syscalls expect. Paths that don't fit are an error (ENAMETOOLONG).
fn with_c_path(path: &str, f: impl FnOnce(u64) -> i64) -> i64 {
    let mut buf = [0u8; PATH_MAX];
    if path.len() >= PATH_MAX { return -36; }
    buf[..path.len()].copy_from_slice(path.as_bytes());
    f(buf.as_ptr() as u64)
}

/// Open a file. `flags` are the Linux ones: 0 = read, 1 = write, 2 = both,
/// plus 0x40 = create, 0x200 = truncate, 0x400 = append.
/// Returns a file descriptor ≥ 3 on success, negative on error.
pub fn open(path: &str, flags: u32) -> i32 {
    with_c_path(path, |p| unsafe { raw::syscall3(sys::OPEN, p, flags as u64, 0o644) }) as i32
}

/// Close a file descriptor.
#[inline]
pub fn close(fd: i32) {
    unsafe { raw::syscall1(sys::CLOSE, fd as u64) };
}

/// Write bytes to an open fd (≥ 3). Returns bytes written.
#[inline]
pub fn write(fd: i32, buf: &[u8]) -> i64 {
    unsafe { raw::syscall3(sys::WRITE, fd as u64, buf.as_ptr() as u64, buf.len() as u64) }
}

/// Read bytes from an open fd. Returns bytes read.
#[inline]
pub fn read(fd: i32, buf: &mut [u8]) -> i64 {
    unsafe { raw::syscall3(sys::READ, fd as u64, buf.as_ptr() as u64, buf.len() as u64) }
}

/// The Linux system calls, for what the `int 0x80` table does not have.
/// Results below 0 are Linux error numbers.
unsafe fn linux(nr: u64, a: u64, b: u64, c: u64, d: u64) -> i64 {
    unsafe { linux_call(nr, [a, b, c, d, 0, 0]) }
}

/// Any Linux system call. The numbers and flags are those of x86-64, on ARM too
/// (`svc #2`).
///
/// # Safety
/// The arguments must be what the call expects; it may write to memory.
pub unsafe fn linux_call(nr: u64, [a, b, c, d, e, f]: [u64; 6]) -> i64 {
    let ret: i64;
    unsafe {
        #[cfg(target_arch = "x86_64")]
        core::arch::asm!("syscall", inlateout("rax") nr => ret,
            in("rdi") a, in("rsi") b, in("rdx") c, in("r10") d, in("r8") e, in("r9") f,
            lateout("rcx") _, lateout("r11") _, options(nostack));
        #[cfg(target_arch = "aarch64")]
        core::arch::asm!("svc #2", in("x8") nr, inlateout("x0") a => ret,
            in("x1") b, in("x2") c, in("x3") d, in("x4") e, in("x5") f, options(nostack));
    }
    ret
}

/// Move to `offset` from the start of an open file.
pub fn seek(fd: i32, offset: u64) -> i64 {
    unsafe { linux(8, fd as u64, offset, 0, 0) }
}

/// Make `path` a symbolic link to `target`.
pub fn symlink(target: &str, path: &str) -> i64 {
    with_c_path(target, |t| with_c_path(path, |p| unsafe { linux(88, t, p, 0, 0) }))
}

/// Give the file at `old` a second name.
pub fn link(old: &str, new: &str) -> i64 {
    with_c_path(old, |o| with_c_path(new, |n| unsafe { linux(86, o, n, 0, 0) }))
}

/// Remove an empty directory.
pub fn rmdir(path: &str) -> i64 {
    with_c_path(path, |p| unsafe { linux(84, p, 0, 0, 0) })
}

/// The kind and permission bits of `path` as in Linux's `st_mode`, without
/// following a link at its end. `None` if there is nothing.
pub fn lstat_mode(path: &str) -> Option<u32> {
    let mut st = [0u32; 36]; // struct stat: at most 144 bytes
    let mode = if cfg!(target_arch = "aarch64") { 4 } else { 6 };
    let r = with_c_path(path, |p| unsafe { linux(6, p, st.as_mut_ptr() as u64, 0, 0) });
    (r >= 0).then_some(st[mode])
}

/// Set the permission bits of an open file.
pub fn fchmod(fd: i32, mode: u32) -> i64 {
    unsafe { linux(91, fd as u64, mode as u64, 0, 0) }
}

/// Set when an open file was last changed, in seconds since 1970.
pub fn set_file_time(fd: i32, seconds: u64) -> i64 {
    let times = [seconds, 0, seconds, 0];
    unsafe { linux(280, fd as u64, 0, times.as_ptr() as u64, 0) }
}

/// Write everything that is still in memory to the disk.
pub fn sync() {
    unsafe { linux(162, 0, 0, 0, 0) };
}

/// Create a directory at `path`. Returns 0 on success.
#[inline]
pub fn mkdir(path: &str) -> i64 {
    // Linux ABI: mkdir(const char *path, mode_t mode).
    with_c_path(path, |p| unsafe { raw::syscall2(sys::MKDIR, p, 0o755) })
}

/// Change the current working directory. Returns 0 on success.
pub fn chdir(path: &str) -> i64 {
    with_c_path(path, |p| unsafe { raw::syscall1(sys::CHDIR, p) })
}

/// Get the current working directory into `buf`, which needs one byte more
/// than the path. Returns the path's length.
#[inline]
pub fn getcwd(buf: &mut [u8]) -> i64 {
    // The kernel's count includes the terminating NUL, as on Linux.
    let n = unsafe { raw::syscall2(sys::GETCWD, buf.as_mut_ptr() as u64, buf.len() as u64) };
    if n > 0 { n - 1 } else { n }
}

/// Minimal file metadata returned by `stat` / `fstat`.
#[repr(C)]
pub struct FileStat {
    /// File size in bytes.
    pub size: u64,
    /// Entry type: 0 = file, 1 = directory, 2 = device.
    pub kind: u32,
    pub _pad: u32,
    /// Filesystem and file number: together they identify the file.
    pub dev: u64,
    pub ino: u64,
}

impl FileStat {
    pub const KIND_FILE: u32 = 0;
    pub const KIND_DIR:  u32 = 1;
    pub const KIND_DEV:  u32 = 2;

    pub const fn zeroed() -> Self {
        Self { size: 0, kind: 0, _pad: 0, dev: 0, ino: 0 }
    }

    pub fn is_file(&self) -> bool { self.kind == Self::KIND_FILE }
    pub fn is_dir(&self)  -> bool { self.kind == Self::KIND_DIR  }
}

/// The kernel's `struct stat`: that of Linux, 144 bytes on x86-64 and 128 on ARM.
#[repr(C, align(8))]
struct RawStat([u8; 144]);

impl RawStat {
    fn unpack(&self, out: &mut FileStat) {
        let b = &self.0;
        const MODE: usize = if cfg!(target_arch = "x86_64") { 24 } else { 16 };
        let mode = u32::from_le_bytes([b[MODE], b[MODE + 1], b[MODE + 2], b[MODE + 3]]);
        out.kind = match mode & 0o170000 {
            0o040000 => FileStat::KIND_DIR,
            0o020000 => FileStat::KIND_DEV,
            _        => FileStat::KIND_FILE,
        };
        let word = |i: usize| u64::from_le_bytes([b[i], b[i+1], b[i+2], b[i+3], b[i+4], b[i+5], b[i+6], b[i+7]]);
        out.dev = word(0);
        out.ino = word(8);
        out.size = if out.kind == FileStat::KIND_FILE {
            word(48)
        } else { 0 };
    }
}

/// Stat `path`.  Fills `*out` and returns 0 on success.
pub fn stat(path: &str, out: &mut FileStat) -> i64 {
    let mut raw = RawStat([0; 144]);
    let r = with_c_path(path, |p| unsafe {
        raw::syscall2(sys::STAT, p, &mut raw as *mut RawStat as u64)
    });
    if r == 0 { raw.unpack(out); }
    r
}

/// Stat an open file descriptor.  Fills `*out` and returns 0 on success.
pub fn fstat(fd: i32, out: &mut FileStat) -> i64 {
    let mut raw = RawStat([0; 144]);
    let r = unsafe { raw::syscall2(sys::FSTAT, fd as u64, &mut raw as *mut RawStat as u64) };
    if r == 0 { raw.unpack(out); }
    r
}

// ── Networking ───────────────────────────────────────────────────────────────

/// AF_INET socket address (mirrors `struct sockaddr_in`, 16 bytes).
#[repr(C)]
pub struct SockAddrIn {
    pub sin_family: u16,  // 2 = AF_INET
    pub sin_port:   u16,  // big-endian port
    pub sin_addr:   [u8; 4], // IPv4 address (big-endian)
    pub _pad:       [u8; 8],
}

impl SockAddrIn {
    pub fn new(ip: [u8; 4], port: u16) -> Self {
        Self {
            sin_family: 2u16.to_le(),
            sin_port:   port.to_be(),
            sin_addr:   ip,
            _pad:       [0; 8],
        }
    }
}

pub const AF_INET:     u32 = 2;
pub const SOCK_STREAM: u32 = 1;
pub const SOCK_DGRAM:  u32 = 2;

/// Create a socket. Returns socket fd (≥ 200) on success.
#[inline]
pub fn socket(domain: u32, sock_type: u32, protocol: u32) -> i64 {
    unsafe { raw::syscall3(sys::SOCKET, domain as u64, sock_type as u64, protocol as u64) }
}

/// Connect to a remote address. Returns 0 on success.
#[inline]
pub fn connect(sfd: i64, addr: &SockAddrIn) -> i64 {
    unsafe {
        raw::syscall3(sys::CONNECT,
            sfd as u64,
            addr as *const SockAddrIn as u64,
            core::mem::size_of::<SockAddrIn>() as u64)
    }
}

/// Send data on a connected socket. Returns bytes sent.
#[inline]
pub fn send(sfd: i64, buf: &[u8]) -> i64 {
    unsafe { raw::syscall3(sys::SEND, sfd as u64, buf.as_ptr() as u64, buf.len() as u64) }
}

/// Receive data from a socket. Returns bytes received, 0 on EOF, -11 if no data yet.
#[inline]
pub fn recv(sfd: i64, buf: &mut [u8]) -> i64 {
    unsafe { raw::syscall3(sys::RECV, sfd as u64, buf.as_mut_ptr() as u64, buf.len() as u64) }
}

/// Close a socket.
#[inline]
pub fn close_socket(sfd: i64) -> i64 {
    unsafe { raw::syscall1(sys::CLOSE_SOCKET, sfd as u64) }
}

/// Bind a socket to a local address.
#[inline]
pub fn bind(sfd: i64, addr: &SockAddrIn) -> i64 {
    unsafe {
        raw::syscall3(sys::BIND,
            sfd as u64,
            addr as *const SockAddrIn as u64,
            core::mem::size_of::<SockAddrIn>() as u64)
    }
}

/// Put a TCP socket into passive listen mode.
#[inline]
pub fn listen(sfd: i64, backlog: i32) -> i64 {
    unsafe { raw::syscall2(sys::LISTEN, sfd as u64, backlog as u64) }
}

/// Accept a connection on a listening TCP socket.
/// Returns a new socket fd on success, -11 (EAGAIN) if no connection is ready.
#[inline]
pub fn accept(sfd: i64) -> i64 {
    unsafe { raw::syscall1(sys::ACCEPT, sfd as u64) }
}

/// Send a datagram to a specific address (UDP).
/// Kernel dispatch: arg1=sfd, arg2=buf, arg3=len, arg4=flags, arg5=addr_ptr (addr_len=16 implicit).
#[inline]
pub fn sendto(sfd: i64, buf: &[u8], addr: &SockAddrIn) -> i64 {
    unsafe {
        raw::syscall5(sys::SENDTO,
            sfd as u64,
            buf.as_ptr() as u64,
            buf.len() as u64,
            0u64, // flags
            addr as *const SockAddrIn as u64)
    }
}

/// Receive a datagram and optionally capture source address (UDP).
/// Kernel dispatch: arg1=sfd, arg2=buf, arg3=len, arg4=flags, arg5=addr_ptr.
/// If `src` is `Some`, the kernel fills it with the sender's address.
#[inline]
pub fn recvfrom(sfd: i64, buf: &mut [u8], src: Option<&mut SockAddrIn>) -> i64 {
    let addr_ptr = src.map(|a| a as *mut SockAddrIn as u64).unwrap_or(0);
    unsafe {
        raw::syscall5(sys::RECVFROM,
            sfd as u64,
            buf.as_mut_ptr() as u64,
            buf.len() as u64,
            0u64, // flags
            addr_ptr)
    }
}

/// Resolve a hostname to an IPv4 address via the kernel DNS client.
/// Returns `Some([a,b,c,d])` on success.
/// Also accepts dotted-decimal strings like "10.0.2.15".
pub fn dns_resolve(hostname: &[u8]) -> Option<[u8; 4]> {
    // The kernel does ONE smoltcp poll per call and returns EAGAIN (-6) when
    // the response hasn't arrived yet.  We sleep between retries so the
    // scheduler can run other processes (e.g. the GUI) between each poll.
    loop {
        let r = unsafe { raw::syscall2(sys::DNS_RESOLVE, hostname.as_ptr() as u64, hostname.len() as u64) };
        if r == -6 {
            sleep_ms(10); // yield for one scheduler tick; GUI stays responsive
            continue;
        }
        if r < 0 { return None; }
        let v = r as u32;
        return Some([v as u8, (v >> 8) as u8, (v >> 16) as u8, (v >> 24) as u8]);
    }
}

// ── Formatted printing ───────────────────────────────────────────────────────

/// A zero-allocation `Write` sink that flushes to the console byte-by-byte
/// using a small stack buffer.
pub struct Console;

impl fmt::Write for Console {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        print_str(s);
        Ok(())
    }
}

/// Print formatted output to the console (no newline).
#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => {{
        use core::fmt::Write;
        let _ = write!($crate::Console, $($arg)*);
    }};
}

/// Print formatted output to the console with a trailing newline.
#[macro_export]
macro_rules! println {
    ()            => { $crate::print_str("\n"); };
    ($($arg:tt)*) => {{
        use core::fmt::Write;
        let _ = write!($crate::Console, $($arg)*);
        $crate::print_str("\n");
    }};
}

// ── Compositor client helpers ────────────────────────────────────────────────
//
// Userspace programs draw into their window by sending IPC messages to the
// kernel compositor (queue ID 1).  All coordinates are relative to the
// window's content area top-left (0, 0).

pub const COMPOSITOR_QID: u32 = 1;

const MSG_FILL_RECT:  u32 = 1;
const MSG_DRAW_TEXT:  u32 = 2;
const MSG_PRESENT:    u32 = 3;
const MSG_CLEAR_RECT: u32 = 4;

fn u32_le(v: u32, buf: &mut [u8], off: usize) {
    buf[off]   = v as u8;
    buf[off+1] = (v >> 8)  as u8;
    buf[off+2] = (v >> 16) as u8;
    buf[off+3] = (v >> 24) as u8;
}

/// Fill a rectangle with `color` (0xAARRGGBB).
pub fn comp_fill_rect(x: u32, y: u32, w: u32, h: u32, color: u32) {
    let mut d = [0u8; 20];
    u32_le(x, &mut d, 0); u32_le(y, &mut d, 4);
    u32_le(w, &mut d, 8); u32_le(h, &mut d, 12);
    u32_le(color, &mut d, 16);
    msgsnd(COMPOSITOR_QID, MSG_FILL_RECT, &d);
}

/// Clear a rectangle to the window background colour.
pub fn comp_clear_rect(x: u32, y: u32, w: u32, h: u32) {
    let mut d = [0u8; 16];
    u32_le(x, &mut d, 0); u32_le(y, &mut d, 4);
    u32_le(w, &mut d, 8); u32_le(h, &mut d, 12);
    msgsnd(COMPOSITOR_QID, MSG_CLEAR_RECT, &d);
}

/// Draw a UTF-8 string.  `text` must be ≤ 236 bytes (IPC payload limit).
pub fn comp_draw_text(x: u32, y: u32, color: u32, text: &str) {
    let bytes = text.as_bytes();
    let len = bytes.len().min(236);
    let mut d = [0u8; 256];
    u32_le(x, &mut d, 0); u32_le(y, &mut d, 4);
    u32_le(color, &mut d, 8);
    u32_le(len as u32, &mut d, 12);
    d[16..16 + len].copy_from_slice(&bytes[..len]);
    msgsnd(COMPOSITOR_QID, MSG_DRAW_TEXT, &d[..16 + len]);
}

/// Signal to the compositor that the current frame is complete.
pub fn comp_present() {
    msgsnd(COMPOSITOR_QID, MSG_PRESENT, &[]);
}

/// Blit an ARGB framebuffer stored in shared memory segment `shmid` to the window.
///
/// `src_x/y` — top-left in the shm buffer; `src_w/h` — size of the region to blit.
/// `dst_x/y` — top-left in the window content area.
/// `stride`  — bytes per row in the shm buffer (typically `src_width * 4`).
pub fn comp_blit_shm(
    shmid: u32,
    src_x: u32, src_y: u32, src_w: u32, src_h: u32,
    dst_x: u32, dst_y: u32,
    stride: u32,
) {
    let mut d = [0u8; 32];
    u32_le(shmid,  &mut d, 0);
    u32_le(src_x,  &mut d, 4);
    u32_le(src_y,  &mut d, 8);
    u32_le(src_w,  &mut d, 12);
    u32_le(src_h,  &mut d, 16);
    u32_le(dst_x,  &mut d, 20);
    u32_le(dst_y,  &mut d, 24);
    u32_le(stride, &mut d, 28);
    msgsnd(COMPOSITOR_QID, 5, &d); // MSG_BLIT_SHM = 5
}

// ── GUI process API ──────────────────────────────────────────────────────────
//
// These syscalls let a userspace program create its own window, draw into it,
// and receive keyboard / mouse events — without sharing the compositor queue.
//
// # Lifecycle
// ```
// let win = gui_create("My App", 640, 480).unwrap();
// loop {
//     // draw
//     gui_fill_rect(win, 0, 0, 640, 480, 0xFF1A1A2E);
//     gui_draw_text(win, 10, 10, 0xFFFFFFFF, "Hello!");
//     gui_present(win);
//     // handle events
//     while let Some(ev) = gui_poll_event(win) {
//         if ev.is_close() { exit(0); }
//     }
//     sleep_ms(16);
// }
// ```

// GUI syscall numbers (OxideOS-specific, must match kernel/src/kernel/syscall_core.rs)
mod gui_sys {
    pub const GUI_CREATE:     u64 = 425;
    pub const GUI_DESTROY:    u64 = 426;
    pub const GUI_FILL_RECT:  u64 = 427;
    pub const GUI_DRAW_TEXT:  u64 = 428;
    pub const GUI_PRESENT:    u64 = 429;
    pub const GUI_POLL_EVENT: u64 = 430;
    pub const GUI_GET_SIZE:   u64 = 431;
    pub const GUI_BLIT_SHM:   u64 = 432;
    pub const GUI_CLIPBOARD_SET: u64 = 436;
    pub const GUI_CLIPBOARD_GET: u64 = 437;
    pub const GUI_BLIT:       u64 = 439;
    pub const GUI_CONTROL:    u64 = 441;
}

/// Put `data` on the system-wide clipboard, shared with every other window
/// (Terminal, Notepad, other apps). Returns false if the kernel refused it.
pub fn clipboard_set(data: &[u8]) -> bool {
    unsafe { raw::syscall2(gui_sys::GUI_CLIPBOARD_SET, data.as_ptr() as u64, data.len() as u64) >= 0 }
}

/// Copy the clipboard into `buf`. Returns the number of bytes written, which
/// is less than the clipboard's size if `buf` is too small.
pub fn clipboard_get(buf: &mut [u8]) -> usize {
    let total = unsafe {
        raw::syscall2(gui_sys::GUI_CLIPBOARD_GET, buf.as_mut_ptr() as u64, buf.len() as u64)
    };
    if total < 0 { 0 } else { (total as usize).min(buf.len()) }
}

/// A raw GUI event as written by the kernel.
///
/// `kind` values:
/// - 0 = key press (`data[0]` = ASCII byte)
/// - 1 = mouse move (`data[0..2]` = x u16 LE, `data[2..4]` = y u16 LE)
/// - 2 = mouse button (`data[0..2]` = x, `data[2..4]` = y, `data[4]` = button, `data[5]` = pressed)
/// - 3 = focus change (`data[0]` = 1 gained / 0 lost)
/// - 4 = close request
#[repr(C)]
#[derive(Copy, Clone)]
pub struct GuiEvent {
    pub kind: u32,
    pub data: [u8; 12],
}

impl GuiEvent {
    pub const KEY:        u32 = 0;
    pub const MOUSE_MOVE: u32 = 1;
    pub const MOUSE_BTN:  u32 = 2;
    pub const FOCUS:      u32 = 3;
    pub const CLOSE:      u32 = 4;
    pub const WHEEL:      u32 = 5;
    // Only after `GuiControl::Events`; see the kernel's gui_proc.rs.
    pub const RAW_KEY:    u32 = 6;
    pub const LEAVE:      u32 = 7;
    pub const RESIZE:     u32 = 8;

    const fn zero() -> Self { Self { kind: 0, data: [0; 12] } }

    /// Returns the key byte if this is a key event.
    #[inline]
    pub fn as_key(&self) -> Option<u8> {
        if self.kind == Self::KEY { Some(self.data[0]) } else { None }
    }

    /// Returns (x, y) if this is a mouse-move event.
    #[inline]
    pub fn as_mouse_move(&self) -> Option<(u16, u16)> {
        if self.kind != Self::MOUSE_MOVE { return None; }
        let x = u16::from_le_bytes([self.data[0], self.data[1]]);
        let y = u16::from_le_bytes([self.data[2], self.data[3]]);
        Some((x, y))
    }

    /// Returns (x, y, button, pressed) if this is a mouse-button event.
    #[inline]
    pub fn as_mouse_btn(&self) -> Option<(u16, u16, u8, bool)> {
        if self.kind != Self::MOUSE_BTN { return None; }
        let x       = u16::from_le_bytes([self.data[0], self.data[1]]);
        let y       = u16::from_le_bytes([self.data[2], self.data[3]]);
        let button  = self.data[4];
        let pressed = self.data[5] != 0;
        Some((x, y, button, pressed))
    }

    /// Returns `Some(true)` if focus gained, `Some(false)` if lost.
    #[inline]
    pub fn as_focus(&self) -> Option<bool> {
        if self.kind == Self::FOCUS { Some(self.data[0] != 0) } else { None }
    }

    /// True if this is a close request.
    #[inline]
    pub fn is_close(&self) -> bool { self.kind == Self::CLOSE }
}

/// A handle to a GUI window.  Drop (or call `gui_destroy`) to remove it.
/// What a display server asks of the desktop besides drawing.
pub enum GuiControl<'a> {
    Title(&'a str),
    /// The size of the window's content.
    Resize(u32, u32),
    /// 0: normal, 1: maximized, 2: minimized
    State(u8),
    /// Send all kinds of events, and count up this eventfd for each.
    Events(i32),
    /// Pictures for `gui_blit`, and their places, are in the screen's own pixels.
    Fine,
    /// The name of the program the window belongs to.
    App(&'a str),
    /// The user's own wallpaper is in its file: show it. Of any window.
    Wallpaper,
}

/// What the desktop's own windows are made of. Texts are in lines of 16 units, large ones of
/// 32; they are centred in `width`, or start at `x` where that is 0.
#[derive(Clone, Copy)]
pub enum GuiDraw<'a> {
    /// A rectangle with round corners.
    Round { width: u32, height: u32, radius: u32 },
    Text(&'a str, u32), Bold(&'a str, u32), Large(&'a str, u32),
    /// A picture in one colour, and its size.
    Sign(GuiSign, u32),
}

/// The order is that of `FOR_PROGRAMS` in the kernel's `gui/icons.rs`.
#[derive(Clone, Copy, PartialEq)]
pub enum GuiSign { Left, Right, Plus, Minus, Turn, Whole, Picture, Close, Chip, Pulse }

fn gui_draw_call(win: i32, words: [u32; 7], text: &str) -> i64 {
    let mut b = alloc::vec::Vec::with_capacity(28 + text.len());
    for w in words { b.extend_from_slice(&w.to_le_bytes()); }
    b.extend_from_slice(text.as_bytes());
    unsafe { raw::syscall4(gui_sys::GUI_CONTROL, win as u64, 8, b.as_ptr() as u64, b.len() as u64) }
}

/// Gives back how wide a text is.
pub fn gui_draw(win: i32, x: u32, y: u32, color: u32, what: GuiDraw) -> u32 {
    let (words, text) = match what {
        GuiDraw::Round { width, height, radius } => ([0, x, y, width, height, radius, color], ""),
        GuiDraw::Text(t, w)  => ([1, x, y, w, 0, 0, color], t),
        GuiDraw::Bold(t, w)  => ([2, x, y, w, 0, 0, color], t),
        GuiDraw::Large(t, w) => ([3, x, y, w, 0, 0, color], t),
        GuiDraw::Sign(s, size) => ([6, x, y, size, 0, s as u32, color], ""),
    };
    gui_draw_call(win, words, text).max(0) as u32
}

pub fn gui_text_width(win: i32, text: &str) -> u32 { gui_draw_call(win, [4, 0, 0, 0, 0, 0, 0], text).max(0) as u32 }
pub fn gui_large_width(win: i32, text: &str) -> u32 { gui_draw_call(win, [5, 0, 0, 0, 0, 0, 0], text).max(0) as u32 }

/// The colour that the user chose in Settings.
pub fn gui_accent() -> u32 {
    match unsafe { raw::syscall4(gui_sys::GUI_CONTROL, 0, 9, 0, 0) } { r if r > 0 => r as u32, _ => 0xFFDD6031 }
}

pub fn gui_control(win: i32, what: GuiControl) -> i64 {
    let (what, a, b) = match what {
        GuiControl::Title(t)     => (0, t.as_ptr() as u64, t.len() as u64),
        GuiControl::Resize(w, h) => (1, w as u64, h as u64),
        GuiControl::State(s)     => (2, s as u64, 0),
        GuiControl::Events(fd)   => (3, fd as u64, 0),
        GuiControl::Fine         => (6, 0, 0),
        GuiControl::App(t)       => (7, t.as_ptr() as u64, t.len() as u64),
        GuiControl::Wallpaper    => (10, 0, 0),
    };
    unsafe { raw::syscall4(gui_sys::GUI_CONTROL, win as u64, what, a, b) }
}

/// Width and height of a window's content; `None` if it is gone.
pub fn gui_size(win: i32) -> Option<(u32, u32)> {
    let (mut w, mut h) = (0u32, 0u32);
    let r = unsafe { raw::syscall4(gui_sys::GUI_GET_SIZE, win as u64, &mut w as *mut u32 as u64, &mut h as *mut u32 as u64, 0) };
    (r >= 0).then_some((w, h))
}

/// Width and height of the screen.
pub fn gui_screen() -> (u32, u32) {
    let r = unsafe { raw::syscall4(gui_sys::GUI_CONTROL, 0, 4, 0, 0) };
    if r < 0 { (0, 0) } else { (r as u32, (r >> 32) as u32) }
}

/// How many of the screen's pixels make one unit of a window's size: 1 or 2.
pub fn gui_scale() -> u32 { unsafe { raw::syscall4(gui_sys::GUI_CONTROL, 0, 5, 0, 0) }.clamp(1, 2) as u32 }

/// Copy a rectangle of pixels (rows `stride` apart, the first one at its top
/// left) to `x`, `y` in the window. False if the window is gone.
pub fn gui_blit(win: i32, pixels: &[u32], stride: u32, x: u32, y: u32, w: u32, h: u32) -> bool {
    if w == 0 || h == 0 { return true; }
    assert!(w <= stride && pixels.len() as u64 >= (h as u64 - 1) * stride as u64 + w as u64);
    unsafe {
        raw::syscall5(gui_sys::GUI_BLIT, win as u64, pixels.as_ptr() as u64, stride as u64,
                      x as u64 | (y as u64) << 32, w as u64 | (h as u64) << 32) >= 0
    }
}

#[derive(Copy, Clone)]
pub struct GuiWindow {
    pub id:     i32,
    pub width:  u32,
    pub height: u32,
}

/// Create a window titled `title` with `width` × `height` content area.
/// Returns `None` if the kernel could not create the window.
#[inline]
pub fn gui_create(title: &str, width: u32, height: u32) -> Option<GuiWindow> {
    let b = title.as_bytes();
    // arg1=title_ptr, arg2=title_len, arg3=packed(w,h)
    let packed_wh = (width as u64) | ((height as u64) << 32);
    let r = unsafe {
        raw::syscall3(gui_sys::GUI_CREATE, b.as_ptr() as u64, b.len() as u64, packed_wh)
    };
    if r < 0 { return None; }
    // Read back the actual content size
    let mut cw = 0u32;
    let mut ch = 0u32;
    let _ = unsafe {
        raw::syscall4(gui_sys::GUI_GET_SIZE,
            r as u64,
            &mut cw as *mut u32 as u64,
            &mut ch as *mut u32 as u64,
            0)
    };
    if cw == 0 { cw = width; }
    if ch == 0 { ch = height; }
    Some(GuiWindow { id: r as i32, width: cw, height: ch })
}

/// Destroy the window, removing it from the screen.
#[inline]
pub fn gui_destroy(win: GuiWindow) {
    unsafe { raw::syscall1(gui_sys::GUI_DESTROY, win.id as u64) };
}

/// Fill a rectangle in the window's content area with `color` (0xAARRGGBB).
///
/// Coordinates are relative to the window's top-left content corner.
#[inline]
pub fn gui_fill_rect(win: GuiWindow, x: u32, y: u32, w: u32, h: u32, color: u32) {
    // arg1=win_id, arg2=packed(x,y), arg3=packed(w,h), arg4=color
    let xy = (x as u64) | ((y as u64) << 32);
    let wh = (w as u64) | ((h as u64) << 32);
    unsafe {
        raw::syscall4(gui_sys::GUI_FILL_RECT, win.id as u64, xy, wh, color as u64)
    };
}

/// Draw UTF-8 text at `(x, y)` inside the window's content area.
#[inline]
pub fn gui_draw_text(win: GuiWindow, x: u32, y: u32, color: u32, text: &str) {
    let b = text.as_bytes();
    // arg1=win_id, arg2=packed(x,y), arg3=color, arg4=text_ptr, arg5=text_len
    let xy = (x as u64) | ((y as u64) << 32);
    unsafe {
        raw::syscall5(gui_sys::GUI_DRAW_TEXT,
            win.id as u64,
            xy,
            color as u64,
            b.as_ptr() as u64,
            b.len() as u64)
    };
}

/// Signal that the current frame is complete and should be displayed.
#[inline]
pub fn gui_present(win: GuiWindow) {
    unsafe { raw::syscall1(gui_sys::GUI_PRESENT, win.id as u64) };
}

/// Poll for the next pending event.  Returns `None` if no events are queued.
#[inline]
pub fn gui_poll_event(win: GuiWindow) -> Option<GuiEvent> {
    let mut ev = GuiEvent::zero();
    let r = unsafe {
        raw::syscall2(gui_sys::GUI_POLL_EVENT,
            win.id as u64,
            &mut ev as *mut GuiEvent as u64)
    };
    if r == 0 { Some(ev) } else { None }
}

/// Query the content area dimensions.  Useful after window creation.
#[inline]
pub fn gui_get_size(win: GuiWindow) -> (u32, u32) {
    let mut w = 0u32;
    let mut h = 0u32;
    unsafe {
        raw::syscall3(gui_sys::GUI_GET_SIZE,
            win.id as u64,
            &mut w as *mut u32 as u64,
            &mut h as *mut u32 as u64)
    };
    (w, h)
}

/// Blit a shared-memory ARGB framebuffer into the window.
///
/// `shm_id` is from `shmget()`.  Pixels are packed as 0xAARRGGBB u32 LE.
/// Stride is assumed to be `src_w` pixels.
#[inline]
pub fn gui_blit_shm(
    win: GuiWindow, shm_id: u32,
    src_x: u32, src_y: u32, src_w: u32, src_h: u32,
    dst_x: u32, dst_y: u32,
) {
    let src_xy = (src_x as u64) | ((src_y as u64) << 32);
    let src_wh = (src_w as u64) | ((src_h as u64) << 32);
    let dst_xy = (dst_x as u64) | ((dst_y as u64) << 32);
    unsafe {
        raw::syscall5(gui_sys::GUI_BLIT_SHM,
            win.id as u64,
            shm_id as u64,
            src_xy,
            src_wh,
            dst_xy)
    };
}

// ── argv/argc ────────────────────────────────────────────────────────────────
//
// The kernel writes a System V AMD64 ABI argv block at the initial RSP:
//
//   [rsp +  0]            = argc (u64)
//   [rsp +  8]            = argv[0] ptr
//   [rsp + 16]            = argv[1] ptr (or NULL)
//   ...
//   [rsp + 8*(argc+1)]    = NULL (end of argv)
//   [rsp + 8*(argc+2)]    = NULL (end of envp)
//   [string data follows]
//
// _start caches these so programs can call `oxide_rt::argc()` / `oxide_rt::arg(i)`.

static mut PROC_ARGC: usize = 0;
// Stores the raw pointer values — safe to read as long as the stack mapping exists.
static mut PROC_ARGV: [*const u8; 32] = [core::ptr::null(); 32];

/// Return the number of command-line arguments (including argv[0]).
#[inline]
pub fn argc() -> usize {
    unsafe { PROC_ARGC }
}

/// Return the i-th command-line argument as a `&str`, or `None` if out of range.
///
/// The lifetime is `'static` — the strings live in the process's initial stack
/// mapping for the entire program lifetime.
pub fn arg(i: usize) -> Option<&'static str> {
    unsafe {
        if i >= PROC_ARGC { return None; }
        let ptr = PROC_ARGV[i];
        if ptr.is_null() { return None; }
        // Walk the null-terminated string.
        let mut len = 0usize;
        while *ptr.add(len) != 0 { len += 1; }
        let s = core::slice::from_raw_parts(ptr, len);
        core::str::from_utf8(s).ok()
    }
}

// ── The processor's counter ──────────────────────────────────────────────────

/// A counter that runs all the time, at a constant speed.
pub fn counter() -> u64 {
    #[cfg(target_arch = "x86_64")]
    return unsafe { core::arch::x86_64::_rdtsc() };
    #[cfg(target_arch = "aarch64")]
    {
        let count: u64;
        unsafe { core::arch::asm!("mrs {}, cntvct_el0", out(reg) count, options(nomem, nostack, preserves_flags)); }
        count
    }
}

/// Fill `buf` with random bytes from the kernel. False if it has no source.
pub fn random(buf: &mut [u8]) -> bool {
    unsafe { linux(318, buf.as_mut_ptr() as u64, buf.len() as u64, 0, 0) == buf.len() as i64 }
}

// ── Entry point & panic handler ──────────────────────────────────────────────

unsafe extern "C" {
    /// The program must define this function.
    fn oxide_main();
}

#[cfg(target_arch = "aarch64")]
core::arch::global_asm!(
    ".global _start",
    "_start:",
    // At entry, sp points to argc. It is aligned already.
    "mov x0, sp",
    "mov x29, xzr",
    "mov x30, xzr",
    "bl oxide_rt_start",
    "brk #0", // oxide_rt_start never returns
);

#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(
    r#"
    .intel_syntax noprefix
    .global _start
    _start:
        /* At entry, rsp points to argc. Save it in rdi for oxide_rt_start. */
        mov rdi, rsp
        /* Align stack to 16 bytes for System V ABI. */
        and rsp, -16
        call oxide_rt_start
        /* oxide_rt_start never returns. */
        ud2
    "#
);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn oxide_rt_start(stack_ptr: *const u64) -> ! {
    unsafe {
        let argc = *stack_ptr as usize;
        PROC_ARGC = argc;
        let max = argc.min(32);
        for i in 0..max {
            let ptr_va = *stack_ptr.add(1 + i);
            PROC_ARGV[i] = ptr_va as *const u8;
        }
    }
    unsafe { oxide_main(); }
    exit(0);
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    use core::fmt::Write;
    let _ = write!(Console, "\nPANIC: {}\n", info);
    exit(1);
}
