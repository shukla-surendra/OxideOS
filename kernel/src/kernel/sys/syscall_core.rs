// src/kernel/syscall_core.rs
//! Core syscall types and dispatch rules.
//!
//! Written against `core` only so the same logic can be reused from the
//! kernel and from host-side unit-tests.

use core::{mem::size_of, ptr, slice};

pub const TIMER_HZ: u64 = 100;
pub const USER_SPACE_START: u64 = 0x1000;
pub const KERNEL_SPACE_BASE: u64 = crate::kernel::arch::page_table::DIRECT_MAP;

// ── Syscall numbers (Linux x86-64 ABI) ────────────────────────────────────
//
// Standard syscalls use Linux x86-64 numbers so that musl-compiled binaries
// work without translation.  OxideOS-specific calls use numbers ≥ 400 to
// avoid conflicting with any current or future Linux syscall.
#[repr(u64)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Syscall {
    // ── POSIX / Linux-compatible (Linux x86-64 numbers) ─────────────────
    Read          = 0,
    Write         = 1,
    Open          = 2,
    Close         = 3,   // closes files and sockets
    Stat          = 4,
    Fstat         = 5,
    Pread64       = 17,  // positioned read
    Pwrite64      = 18,  // positioned write
    Writev        = 20,  // scatter write
    Access        = 21,  // access(path, mode)
    SchedYield    = 24,  // sched_yield
    Msync         = 26,  // msync — stub
    Mincore       = 27,  // mincore — stub
    Madvise       = 28,  // madvise — stub
    Shmctl        = 31,  // shmctl
    Dup           = 32,  // dup(fd)
    Pause         = 34,  // pause — stub
    Getitimer     = 36,  // getitimer — stub
    Alarm         = 37,  // alarm — stub
    Setitimer     = 38,  // setitimer — stub
    Sendfile      = 40,  // sendfile — stub
    Vfork         = 58,  // vfork — alias to fork
    Flock         = 73,  // flock
    Fsync         = 74,  // fsync — stub
    Fdatasync     = 75,  // fdatasync — stub
    Sync          = 162, // sync — flush all dirty filesystem buffers to disk
    Ftruncate     = 77,  // ftruncate(fd, length)
    Fchdir        = 81,  // fchdir(fd)
    Rmdir         = 84,  // rmdir(path)
    Creat         = 85,  // creat(path, mode) → open(O_CREAT|O_WRONLY|O_TRUNC)
    Readlink      = 89,  // readlink — EINVAL (no symlinks)
    Fchmod        = 91,  // fchmod — stub
    Fchown        = 93,  // fchown — stub
    Lchown        = 94,  // lchown — stub
    Umask         = 95,  // umask — see `files.rs`
    Getrlimit     = 97,  // getrlimit — returns sensible max
    Getrusage     = 98,  // getrusage — returns zeros
    Sysinfo       = 99,  // sysinfo — fills struct sysinfo
    Times         = 100, // times — stub
    Syslog        = 103, // syslog — stub
    Setpgid       = 109, // setpgid — stub
    Getpgrp       = 111, // getpgrp → getpid
    Setsid        = 112, // setsid → getpid
    Setreuid      = 113, // setreuid — stub
    Setregid      = 114, // setregid — stub
    Getgroups     = 115, // getgroups — returns []
    Setresuid     = 117, // setresuid — stub
    Getresuid     = 118, // getresuid — stub (was wrongly 121)
    Setresgid     = 119, // setresgid — stub
    Getresgid     = 120, // getresgid — stub
    Getpgid       = 121, // getpgid(pid) → pgid
    Prlimit64     = 302, // prlimit64 — resource limit with pid
    Select        = 23,  // select(nfds, readfds, writefds, exceptfds, timeval)
    Poll          = 7,   // poll(fds, nfds, timeout_ms)
    Pselect6      = 270, // pselect6 — wrapper around select
    Mmap          = 9,   // already matched Linux
    Munmap        = 11,
    Brk           = 12,
    Sigaction     = 13,  // rt_sigaction
    Sigreturn     = 15,  // rt_sigreturn
    Ioctl         = 16,
    Pipe          = 22,
    Dup2          = 33,
    Sleep         = 35,  // nanosleep (OxideOS accepts seconds in rdi)
    GetPid        = 39,
    Socket        = 41,
    Connect       = 42,
    Accept        = 43,
    Sendto        = 44,
    Recvfrom      = 45,
    Bind          = 49,
    Listen        = 50,
    Fork          = 57,
    Exec          = 59,  // execve
    Clone         = 56,  // new thread or process
    Exit          = 60,
    Wait          = 61,  // wait4
    Kill          = 62,
    Uname         = 63,
    Fcntl         = 72,
    Truncate      = 76,
    ReadDir       = 78,  // getdents64
    Getcwd        = 79,
    Chdir         = 80,
    Rename        = 82,
    Mkdir         = 83,
    Unlink        = 87,
    Chmod         = 90,
    Chown         = 92,
    Lseek         = 8,
    Lstat         = 6,   // stat for symlinks → alias to stat
    Readv         = 19,  // scatter read
    Mremap        = 25,  // memory remap — stub
    Sigprocmask   = 14,  // rt_sigprocmask
    SigPending    = 127, // rt_sigpending
    SigSuspend    = 130, // rt_sigsuspend
    GetTime       = 96,  // gettimeofday
    Mprotect      = 10,
    Getppid       = 110,
    Getuid        = 102,
    Getgid        = 104,
    Setuid        = 105, // stub → 0
    Setgid        = 106, // stub → 0
    Geteuid       = 107, // → 0 (same as uid)
    Getegid       = 108, // → 0 (same as gid)
    Gettid        = 186,
    Futex         = 202,
    Tkill         = 200,
    Tgkill        = 234,
    ArchPrctl     = 158,
    SetTidAddress = 218,
    ClockGettime  = 228,
    ExitGroup     = 231, // musl uses this instead of exit(60)
    Openat        = 257, // openat(dirfd, path, flags[, mode]) — treat AT_FDCWD as open()
    Pipe2         = 293, // pipe with flags — ignore flags, call pipe
    // ── SysV shared memory (Linux x86-64 numbers) ───────────────────────
    Shmget        = 29,
    Shmat         = 30,
    Shmdt         = 67,
    // ── OxideOS-specific (≥ 400, no Linux conflict) ──────────────────────
    Print         = 400,
    GetChar       = 401,
    GetSystemInfo = 402,
    Getenv        = 403,
    Setenv        = 404,
    ExecArgs      = 405,
    Send          = 406,
    Recv          = 407,
    CloseSocket   = 408,
    MsgqCreate    = 415,
    Msgsnd        = 416,
    Msgrcv        = 417,
    MsgqDestroy   = 418,
    MsgrcvWait    = 419,
    MsgqLen       = 420,
    // ── GUI syscalls (OxideOS-specific, 425–432) ─────────────────────────
    GuiCreate     = 425,
    GuiDestroy    = 426,
    GuiFillRect   = 427,
    GuiDrawText   = 428,
    GuiPresent    = 429,
    GuiPollEvent  = 430,
    GuiGetSize    = 431,
    GuiBlitShm    = 432,
    // ── Installer syscalls (OxideOS-specific, 433–434) ────────────────────
    /// Returns sector count of secondary disk, or negative if not present.
    InstallQuery  = 433,
    /// Run full installation to secondary disk; blocks until done.
    InstallBegin  = 434,
    /// DNS A-record resolve: arg1=hostname_ptr, arg2=hostname_len → packed IPv4 u32
    DnsResolve    = 435,
    // ── Clipboard (OxideOS-specific, 436–437) ─────────────────────────────
    /// Replace the system clipboard: arg1=data_ptr, arg2=len → 0
    GuiClipboardSet = 436,
    /// Read the system clipboard: arg1=buf_ptr, arg2=cap → full clipboard
    /// length (may exceed cap; only `cap` bytes are written).
    GuiClipboardGet = 437,
    /// OxideOS path-based readdir(path, path_len, buf, buf_len): fills
    /// `buf` with `name\n` lines (`name/\n` for directories).
    ReadDirPath   = 438,
    GuiBlit       = 439,
    /// For display servers: arg1=win_id, arg2=what (`gui_proc::CONTROL_*`), arg3, arg4
    GuiControl    = 441,
    /// Logging in, passwords, adding users: arg1=what, arg2=text, arg3=its length; see
    /// `accounts::call`.
    Account       = 442,
    /// Linux nanosleep(const struct timespec *). The `syscall` entry maps
    /// Linux's own numbers to this one; number 35 through `int 0x80` is
    /// OxideOS's sleep in milliseconds.
    Nanosleep     = 440,
    /// getrandom(buf, len, flags)
    GetRandom     = 318,
    Getdents64    = 217, // getdents64(fd, buf, count) — what musl uses
    Invalid       = u64::MAX,
}

impl Syscall {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Clone         => "clone",
            Self::Exit          => "exit",
            Self::Fork          => "fork",
            Self::Wait          => "wait",
            Self::GetPid        => "getpid",
            Self::Exec          => "exec",
            Self::ExecArgs      => "exec_args",
            Self::Mmap          => "mmap",
            Self::Munmap        => "munmap",
            Self::Brk           => "brk",
            Self::Read          => "read",
            Self::Write         => "write",
            Self::Open          => "open",
            Self::Close         => "close",
            Self::Print         => "print",
            Self::GetChar       => "getchar",
            Self::GetTime       => "gettime",
            Self::Sleep         => "sleep",
            Self::GetSystemInfo => "get_system_info",
            Self::Pipe          => "pipe",
            Self::ReadDir       => "readdir",
            Self::Mkdir         => "mkdir",
            Self::Chdir         => "chdir",
            Self::Getcwd        => "getcwd",
            Self::Stat          => "stat",
            Self::Fstat         => "fstat",
            Self::Poll          => "poll",
            Self::Unlink        => "unlink",
            Self::Rename        => "rename",
            Self::Truncate      => "truncate",
            Self::Getenv        => "getenv",
            Self::Setenv        => "setenv",
            Self::Dup2          => "dup2",
            Self::Kill          => "kill",
            Self::Uname         => "uname",
            Self::Fcntl         => "fcntl",
            Self::Lseek         => "lseek",
            Self::Lstat         => "lstat",
            Self::Readv         => "readv",
            Self::Mremap        => "mremap",
            Self::Sigprocmask   => "sigprocmask",
            Self::SigPending    => "sigpending",
            Self::SigSuspend    => "sigsuspend",
            Self::Getuid        => "getuid",
            Self::Getgid        => "getgid",
            Self::Setuid        => "setuid",
            Self::Setgid        => "setgid",
            Self::Geteuid       => "geteuid",
            Self::Getegid       => "getegid",
            Self::Gettid        => "gettid",
            Self::Futex         => "futex",
            Self::Tkill         => "tkill",
            Self::Tgkill        => "tgkill",
            Self::Openat        => "openat",
            Self::Pipe2         => "pipe2",
            Self::Mprotect      => "mprotect",
            Self::Getppid       => "getppid",
            Self::ArchPrctl     => "arch_prctl",
            Self::SetTidAddress => "set_tid_address",
            Self::ClockGettime  => "clock_gettime",
            Self::ExitGroup     => "exit_group",
            Self::Ioctl         => "ioctl",
            Self::Sigaction     => "sigaction",
            Self::Sigreturn     => "sigreturn",
            Self::Chmod         => "chmod",
            Self::Chown         => "chown",
            Self::Socket        => "socket",
            Self::Bind          => "bind",
            Self::Connect       => "connect",
            Self::Listen        => "listen",
            Self::Accept        => "accept",
            Self::Send          => "send",
            Self::Recv          => "recv",
            Self::CloseSocket   => "close_socket",
            Self::Sendto        => "sendto",
            Self::Recvfrom      => "recvfrom",
            Self::MsgqCreate    => "msgq_create",
            Self::Msgsnd        => "msgsnd",
            Self::Msgrcv        => "msgrcv",
            Self::MsgqDestroy   => "msgq_destroy",
            Self::MsgrcvWait    => "msgrcv_wait",
            Self::MsgqLen       => "msgq_len",
            Self::Shmget        => "shmget",
            Self::Shmat         => "shmat",
            Self::Shmdt         => "shmdt",
            Self::GuiCreate     => "gui_create",
            Self::GuiDestroy    => "gui_destroy",
            Self::GuiFillRect   => "gui_fill_rect",
            Self::GuiDrawText   => "gui_draw_text",
            Self::GuiPresent    => "gui_present",
            Self::GuiPollEvent  => "gui_poll_event",
            Self::GuiGetSize    => "gui_get_size",
            Self::GuiBlitShm    => "gui_blit_shm",
            Self::GuiBlit       => "gui_blit",
            Self::GuiControl    => "gui_control",
            Self::Account       => "account",
            Self::GetRandom     => "getrandom",
            Self::Nanosleep     => "nanosleep",
            Self::InstallQuery  => "install_query",
            Self::InstallBegin  => "install_begin",
            Self::DnsResolve    => "dns_resolve",
            Self::GuiClipboardSet => "gui_clipboard_set",
            Self::GuiClipboardGet => "gui_clipboard_get",
            Self::ReadDirPath   => "readdir_path",
            Self::Getdents64    => "getdents64",
            Self::Pread64       => "pread64",
            Self::Pwrite64      => "pwrite64",
            Self::Writev        => "writev",
            Self::Access        => "access",
            Self::SchedYield    => "sched_yield",
            Self::Msync         => "msync",
            Self::Mincore       => "mincore",
            Self::Madvise       => "madvise",
            Self::Shmctl        => "shmctl",
            Self::Dup           => "dup",
            Self::Pause         => "pause",
            Self::Getitimer     => "getitimer",
            Self::Alarm         => "alarm",
            Self::Setitimer     => "setitimer",
            Self::Sendfile      => "sendfile",
            Self::Vfork         => "vfork",
            Self::Flock         => "flock",
            Self::Fsync         => "fsync",
            Self::Fdatasync     => "fdatasync",
            Self::Sync          => "sync",
            Self::Ftruncate     => "ftruncate",
            Self::Fchdir        => "fchdir",
            Self::Rmdir         => "rmdir",
            Self::Creat         => "creat",
            Self::Readlink      => "readlink",
            Self::Fchmod        => "fchmod",
            Self::Fchown        => "fchown",
            Self::Lchown        => "lchown",
            Self::Umask         => "umask",
            Self::Getrlimit     => "getrlimit",
            Self::Getrusage     => "getrusage",
            Self::Sysinfo       => "sysinfo",
            Self::Times         => "times",
            Self::Syslog        => "syslog",
            Self::Setpgid       => "setpgid",
            Self::Getpgrp       => "getpgrp",
            Self::Setsid        => "setsid",
            Self::Setreuid      => "setreuid",
            Self::Setregid      => "setregid",
            Self::Getgroups     => "getgroups",
            Self::Setresuid     => "setresuid",
            Self::Setresgid     => "setresgid",
            Self::Getresuid     => "getresuid",
            Self::Getresgid     => "getresgid",
            Self::Getpgid       => "getpgid",
            Self::Select        => "select",
            Self::Pselect6      => "pselect6",
            Self::Prlimit64     => "prlimit64",
            Self::Invalid       => "invalid",
        }
    }
}

impl From<u64> for Syscall {
    fn from(num: u64) -> Self {
        match num {
            // ── POSIX / Linux-compatible ─────────────────────────────────
            0   => Self::Read,
            1   => Self::Write,
            2   => Self::Open,
            3   => Self::Close,
            4   => Self::Stat,
            5   => Self::Fstat,
            7   => Self::Poll,
            6   => Self::Lstat,
            8   => Self::Lseek,
            9   => Self::Mmap,
            10  => Self::Mprotect,
            11  => Self::Munmap,
            12  => Self::Brk,
            13  => Self::Sigaction,
            15  => Self::Sigreturn,
            16  => Self::Ioctl,
            22  => Self::Pipe,
            29  => Self::Shmget,
            30  => Self::Shmat,
            33  => Self::Dup2,
            35  => Self::Sleep,
            39  => Self::GetPid,
            41  => Self::Socket,
            42  => Self::Connect,
            43  => Self::Accept,
            44  => Self::Sendto,
            45  => Self::Recvfrom,
            49  => Self::Bind,
            50  => Self::Listen,
            56  => Self::Clone,
            57  => Self::Fork,
            58  => Self::Vfork,
            59  => Self::Exec,
            60  => Self::Exit,
            61  => Self::Wait,
            62  => Self::Kill,
            63  => Self::Uname,
            67  => Self::Shmdt,
            72  => Self::Fcntl,
            73  => Self::Flock,
            74  => Self::Fsync,
            75  => Self::Fdatasync,
            162 => Self::Sync,
            76  => Self::Truncate,
            77  => Self::Ftruncate,
            78  => Self::ReadDir,
            79  => Self::Getcwd,
            80  => Self::Chdir,
            81  => Self::Fchdir,
            82  => Self::Rename,
            83  => Self::Mkdir,
            84  => Self::Rmdir,
            85  => Self::Creat,
            87  => Self::Unlink,
            89  => Self::Readlink,
            90  => Self::Chmod,
            91  => Self::Fchmod,
            92  => Self::Chown,
            93  => Self::Fchown,
            94  => Self::Lchown,
            95  => Self::Umask,
            96  => Self::GetTime,
            97  => Self::Getrlimit,
            98  => Self::Getrusage,
            99  => Self::Sysinfo,
            100 => Self::Times,
            103 => Self::Syslog,
            109 => Self::Setpgid,
            111 => Self::Getpgrp,
            112 => Self::Setsid,
            113 => Self::Setreuid,
            114 => Self::Setregid,
            115 => Self::Getgroups,
            117 => Self::Setresuid,
            118 => Self::Getresuid,
            119 => Self::Setresgid,
            120 => Self::Getresgid,
            121 => Self::Getpgid,
            23  => Self::Select,
            270 => Self::Pselect6,
            302 => Self::Prlimit64,
            17  => Self::Pread64,
            18  => Self::Pwrite64,
            14  => Self::Sigprocmask,
            127 => Self::SigPending,
            130 => Self::SigSuspend,
            19  => Self::Readv,
            20  => Self::Writev,
            21  => Self::Access,
            24  => Self::SchedYield,
            25  => Self::Mremap,
            26  => Self::Msync,
            27  => Self::Mincore,
            28  => Self::Madvise,
            31  => Self::Shmctl,
            32  => Self::Dup,
            34  => Self::Pause,
            36  => Self::Getitimer,
            37  => Self::Alarm,
            38  => Self::Setitimer,
            40  => Self::Sendfile,
            102 => Self::Getuid,
            104 => Self::Getgid,
            105 => Self::Setuid,
            106 => Self::Setgid,
            107 => Self::Geteuid,
            108 => Self::Getegid,
            110 => Self::Getppid,
            158 => Self::ArchPrctl,
            186 => Self::Gettid,
            200 => Self::Tkill,
            202 => Self::Futex,
            218 => Self::SetTidAddress,
            228 => Self::ClockGettime,
            231 => Self::ExitGroup,
            234 => Self::Tgkill,
            257 => Self::Openat,
            293 => Self::Pipe2,
            // ── OxideOS-specific ─────────────────────────────────────────
            400 => Self::Print,
            401 => Self::GetChar,
            402 => Self::GetSystemInfo,
            403 => Self::Getenv,
            404 => Self::Setenv,
            405 => Self::ExecArgs,
            406 => Self::Send,
            407 => Self::Recv,
            408 => Self::CloseSocket,
            415 => Self::MsgqCreate,
            416 => Self::Msgsnd,
            417 => Self::Msgrcv,
            418 => Self::MsgqDestroy,
            419 => Self::MsgrcvWait,
            420 => Self::MsgqLen,
            425 => Self::GuiCreate,
            426 => Self::GuiDestroy,
            427 => Self::GuiFillRect,
            428 => Self::GuiDrawText,
            429 => Self::GuiPresent,
            430 => Self::GuiPollEvent,
            431 => Self::GuiGetSize,
            432 => Self::GuiBlitShm,
            433 => Self::InstallQuery,
            434 => Self::InstallBegin,
            435 => Self::DnsResolve,
            436 => Self::GuiClipboardSet,
            437 => Self::GuiClipboardGet,
            438 => Self::ReadDirPath,
            439 => Self::GuiBlit,
            441 => Self::GuiControl,
            442 => Self::Account,
            318 => Self::GetRandom,
            440 => Self::Nanosleep,
            217 => Self::Getdents64,
            _   => Self::Invalid,
        }
    }
}

// ── Result / request types ─────────────────────────────────────────────────
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyscallResult {
    pub value: i64,
    pub error: bool,
}

impl SyscallResult {
    pub const fn ok(value: i64) -> Self { Self { value, error: false } }
    pub const fn err(error_code: i64) -> Self { Self { value: error_code, error: true } }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SystemInfo {
    pub total_memory:  u64,
    pub free_memory:   u64,
    pub uptime_ms:     u64,
    pub process_count: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyscallRequest {
    pub number: u64,
    pub arg1:   u64,
    pub arg2:   u64,
    pub arg3:   u64,
    pub arg4:   u64,
    pub arg5:   u64,
}

impl SyscallRequest {
    pub const fn new(number: u64, arg1: u64, arg2: u64,
                     arg3: u64, arg4: u64, arg5: u64) -> Self {
        Self { number, arg1, arg2, arg3, arg4, arg5 }
    }
    pub fn syscall(self) -> Syscall { Syscall::from(self.number) }
}

// ── Error codes ────────────────────────────────────────────────────────────
pub const EINVAL: i64 = -1;
const EFAULT: i64 = -14;
pub const ENOSYS: i64 = -2;
pub const EACCES: i64 = -3;
pub const ENOMEM: i64 = -4;
pub const EBADF:  i64 = -5;
pub const EAGAIN: i64 = -6;
pub const ENOENT: i64 = -7;

// ── Runtime trait ──────────────────────────────────────────────────────────
pub trait SyscallRuntime {
    fn trace(&mut self, _syscall: Syscall) {}
    fn trace_unknown(&mut self, _num: u64) {}  // override to log unrecognized syscall numbers
    fn current_pid(&self) -> u64 { 1 }
    fn current_ticks(&self) -> u64;
    fn write_console(&mut self, bytes: &[u8]);

    fn fill_system_info(&self, info: &mut SystemInfo) {
        *info = SystemInfo {
            total_memory:  128 * 1024 * 1024,
            free_memory:   64  * 1024 * 1024,
            uptime_ms:     self.current_ticks() * 1000 / TIMER_HZ,
            process_count: 1,
        };
    }

    fn sleep_until_tick(&mut self, target_tick: u64);
    fn exit(&mut self, code: i32) -> !;

    // ── stdin ──────────────────────────────────────────────────────────────
    /// Pop one byte from the stdin ring. Returns EAGAIN (-6) if empty.
    fn get_char(&mut self) -> i64 { EAGAIN }

    // ── Process model ──────────────────────────────────────────────────────
    /// Replace the current process image with the ELF at `path`.
    /// On success this never returns (jumps directly into the new image).
    /// On failure it returns a negative error code.
    fn exec_program(&mut self, _path: &[u8]) -> i64 { ENOSYS }

    /// Like `exec_program` but also passes a space-separated argument string.
    /// `args` is the argv[1..] content (does NOT include the program name).
    fn exec_program_args(&mut self, path: &[u8], _args: &[u8]) -> i64 {
        self.exec_program(path) // default: ignore args
    }

    /// Fork the current process.  Returns child PID to parent, 0 to child.
    fn fork_child(&mut self) -> i64 { ENOSYS }

    /// Block until the child with `pid` exits; return its exit code.
    /// May never return if it blocks (calls exit_to_kernel internally).
    fn waitpid_impl(&mut self, _pid: u64) -> i64 { ENOSYS }

    /// Set/query the userspace heap break.  `new_end == 0` returns current end.
    fn brk_program(&mut self, _new_end: u64) -> i64 { ENOSYS }

    /// Map `len` bytes of anonymous zeroed memory.
    /// `addr` is a hint (0 = kernel chooses). Returns the mapped virtual address
    /// or a negative error code. Only MAP_ANONYMOUS|MAP_PRIVATE is supported.
    fn mmap_anon(&mut self, _addr: u64, _len: u64) -> i64 { ENOSYS }

    /// Unmap a previously mapped region and free its physical frames.
    fn munmap_impl(&mut self, _addr: u64, _len: u64) -> i64 { 0 }

    /// Change memory protection on a range — stub, returns 0 (success).
    fn mprotect_impl(&mut self, _addr: u64, _len: u64, _prot: u64) -> i64 { 0 }

    /// Return the parent PID of the calling process.
    fn getppid_impl(&mut self) -> i64 { 0 }

    /// Write kernel version info into a `utsname`-like struct at `buf_ptr`.
    fn uname_impl(&mut self, _buf_ptr: u64) -> i64 { ENOSYS }

    /// Where to store 0 when the calling thread ends.  Returns its thread id.
    fn set_tid_address_impl(&mut self, _addr: u64) -> i64 { self.gettid_impl() }

    /// clone — start a thread or a process, by `flags` (Linux ABI).
    fn clone_impl(&mut self, _flags: u64, _stack: u64, _ptid: u64, _ctid: u64, _tls: u64) -> i64 { -38 }

    /// tkill, and tgkill if `pid` is given — signal one thread.
    fn tgkill_impl(&mut self, _pid: Option<u64>, _tid: u64, _signum: u64) -> i64 { -38 }

    /// arch_prctl — stub returning EINVAL (no TLS support yet).
    fn arch_prctl_impl(&mut self, _code: u64, _addr: u64) -> i64 { -22 }

    /// clock_gettime — fill a `timespec` at `tp_ptr` with CLOCK_MONOTONIC time.
    fn clock_gettime_impl(&mut self, _clk_id: u64, _tp_ptr: u64) -> i64 { ENOSYS }

    /// fcntl — basic file-descriptor control (F_GETFL / F_SETFL / F_DUPFD).
    fn fcntl_impl(&mut self, _fd: i32, _cmd: u64, _arg: u64) -> i64 { 0 }

    /// lseek — reposition file offset.  Returns new offset or negative error.
    fn lseek_impl(&mut self, _fd: i32, _offset: i64, _whence: u32) -> i64 { -29 } // ESPIPE

    /// exit_group — terminate all threads (musl uses this).
    fn exit_group(&mut self, code: i32) -> ! { self.exit(code) }

    /// sigprocmask — stub returns 0 (no signals blocked, single-threaded).
    fn sigprocmask_impl(&mut self, _how: u32, _set_ptr: u64, _old_ptr: u64) -> i64 { 0 }

    /// lstat — like stat but for symlinks; alias to stat (no symlinks in OxideOS).
    fn lstat_impl(&mut self, path: &[u8], buf_ptr: u64) -> i64 { self.stat_impl(path, buf_ptr) }

    /// readv — scatter read: read into multiple iovec buffers.
    fn readv_impl(&mut self, _fd: i32, _iov_ptr: u64, _iovcnt: u32) -> i64 { ENOSYS }

    /// mremap — stub returns ENOMEM (not implemented).
    fn mremap_impl(&mut self, _old_addr: u64, _old_len: u64, _new_len: u64) -> i64 { -12 }

    /// getuid — stub returns 1000 (unprivileged user).
    fn getuid_impl(&mut self) -> i64 { 1000 }

    /// getgid — stub returns 1000.
    fn getgid_impl(&mut self) -> i64 { 1000 }

    /// setuid — stub returns 0 (success, single-user OS).
    fn setuid_impl(&mut self, _uid: u32) -> i64 { 0 }

    /// gettid — thread id; the first thread's is the process id.
    fn gettid_impl(&mut self) -> i64 { self.current_pid() as i64 }

    /// futex — wait for, or wake, the threads interested in an address.
    fn futex_impl(&mut self, _uaddr: u64, _op: u32, _val: u32, _arg4: u64, _uaddr2: u64) -> i64 { -38 }

    /// pipe2 — like pipe but with flags; ignore flags, delegate to pipe_alloc.
    fn pipe2_impl(&mut self, read_fd_ptr: u64, write_fd_ptr: u64, _flags: u32) -> i64 {
        self.pipe_alloc(read_fd_ptr, write_fd_ptr)
    }

    /// writev — scatter write from multiple iovec buffers.
    fn writev_impl(&mut self, _fd: i32, _iov_ptr: u64, _iovcnt: u32) -> i64 { ENOSYS }

    /// access — check if file exists/is accessible. Returns 0 if exists, -ENOENT if not.
    fn access_impl(&mut self, _path: &[u8], _mode: u32) -> i64 { ENOSYS }

    /// sched_yield — yield the CPU. Returns 0.
    fn sched_yield_impl(&mut self) -> i64 { 0 }

    /// msync — flush mapped memory. Stub returns 0.
    fn msync_impl(&mut self, _addr: u64, _len: u64, _flags: u32) -> i64 { 0 }

    /// mincore — check if pages are in core. Stub returns ENOMEM.
    fn mincore_impl(&mut self, _addr: u64, _len: u64, _vec_ptr: u64) -> i64 { -12 }

    /// madvise — advise on memory usage. Stub returns 0.
    fn madvise_impl(&mut self, _addr: u64, _len: u64, _advice: u32) -> i64 { 0 }

    /// dup — duplicate fd to the lowest available fd.
    fn dup_impl(&mut self, _fd: i32) -> i64 { ENOSYS }

    /// vfork — call fork (no copy-on-write distinction yet).
    fn vfork_impl(&mut self) -> i64 { self.fork_child() }

    /// flock — lock a whole file, or give the lock up.
    fn flock_impl(&mut self, _fd: i32, _op: u32) -> i64 { ENOSYS }

    /// fsync — flush file to disk. Stub returns 0.
    fn fsync_impl(&mut self, _fd: i32) -> i64 { 0 }

    /// fdatasync — flush file data. Stub returns 0.
    fn fdatasync_impl(&mut self, _fd: i32) -> i64 { 0 }

    /// sync — flush all dirty filesystem buffers to disk. Default: no-op,
    /// since every filesystem backend here is currently write-through.
    /// TODO(12.2): flush block cache here once one exists.
    fn sync_impl(&mut self) -> i64 { 0 }

    /// ftruncate — truncate an open fd to length bytes.
    fn ftruncate_impl(&mut self, _fd: i32, _length: u64) -> i64 { ENOSYS }

    /// fchdir — change directory via open fd. Stub: resolves fd path.
    fn fchdir_impl(&mut self, _fd: i32) -> i64 { ENOSYS }

    /// rmdir — remove an empty directory.
    fn rmdir_impl(&mut self, _path: &[u8]) -> i64 { ENOSYS }

    /// creat — create or truncate a file (open shorthand).
    fn creat_impl(&mut self, path: &[u8], _mode: u32) -> i64 {
        // O_WRONLY|O_CREAT|O_TRUNC = 0x241
        self.fs_open(path, 0x241)
    }

    /// readlink — no symlinks in OxideOS; always returns EINVAL.
    fn readlink_impl(&mut self, _path: &[u8], _buf_ptr: u64, _bufsiz: u64) -> i64 { -22 }

    /// fchmod — stub returns 0.
    fn fchmod_impl(&mut self, _fd: i32, _mode: u16) -> i64 { 0 }

    /// fchown — stub returns 0.
    fn fchown_impl(&mut self, _fd: i32, _uid: u32, _gid: u32) -> i64 { 0 }

    /// lchown — stub returns 0 (no symlinks).
    fn lchown_impl(&mut self, _path: &[u8], _uid: u32, _gid: u32) -> i64 { 0 }

    /// umask — stub; `files.rs` has the real one.
    fn umask_impl(&mut self, _mask: u32) -> i64 { 0o022 }

    /// getrlimit — returns generous limits.
    fn getrlimit_impl(&mut self, _resource: u32, _rlim_ptr: u64) -> i64 { ENOSYS }

    /// getrusage — returns zeroed struct rusage.
    fn getrusage_impl(&mut self, _who: i32, _buf_ptr: u64) -> i64 { ENOSYS }

    /// sysinfo — fills a minimal struct sysinfo.
    fn sysinfo_impl(&mut self, _buf_ptr: u64) -> i64 { ENOSYS }

    /// times — fills tms struct with zeros.
    fn times_impl(&mut self, _buf_ptr: u64) -> i64 { 0 }

    /// syslog — stub returns 0.
    fn syslog_impl(&mut self, _type_: u32, _buf_ptr: u64, _len: u32) -> i64 { 0 }

    /// setpgid — stub returns 0.
    fn setpgid_impl(&mut self, _pid: u32, _pgid: u32) -> i64 { 0 }

    /// getpgrp — returns current PID.
    fn getpgrp_impl(&mut self) -> i64 { self.current_pid() as i64 }

    fn account_impl(&mut self, _what: u64, _text: &str) -> i64 { ENOSYS }

    /// setsid — returns the session's number.
    fn setsid_impl(&mut self) -> i64 { self.current_pid() as i64 }

    /// setreuid/setregid/setresuid/setresgid — stubs return 0.
    fn setreuid_impl(&mut self, _ruid: u32, _euid: u32) -> i64 { 0 }
    fn setregid_impl(&mut self, _rgid: u32, _egid: u32) -> i64 { 0 }
    fn setresuid_impl(&mut self, _ruid: u32, _euid: u32, _suid: u32) -> i64 { 0 }
    fn setresgid_impl(&mut self, _rgid: u32, _egid: u32, _sgid: u32) -> i64 { 0 }

    /// getgroups — returns 0 groups.
    fn getgroups_impl(&mut self, _size: u32, _list_ptr: u64) -> i64 { 0 }

    /// getresuid — writes (1000, 1000, 1000) to the three u32 pointers.
    fn getresuid_impl(&mut self, _ruid_ptr: u64, _euid_ptr: u64, _suid_ptr: u64) -> i64 { 0 }
    /// getresgid — stub → 0
    fn getresgid_impl(&mut self, _rgid: u64, _egid: u64, _sgid: u64) -> i64 { 0 }
    /// getpgid(pid) → process group id. 0 means calling process.
    fn getpgid_impl(&mut self, _pid: u32) -> i64 { 1 }
    /// select(nfds, readfds, writefds, exceptfds, timeval_ptr)
    fn select_impl(&mut self, nfds: u64, read_ptr: u64, write_ptr: u64, except_ptr: u64, timeout_ptr: u64) -> i64;
    /// pselect6 — wrapper for select ignoring sigmask argument.
    fn pselect6_impl(&mut self, nfds: u64, read_ptr: u64, write_ptr: u64, except_ptr: u64, timeout_ptr: u64) -> i64 {
        self.select_impl(nfds, read_ptr, write_ptr, except_ptr, timeout_ptr)
    }

    /// pread64 — positioned read without changing offset.
    fn pread64_impl(&mut self, _fd: i32, _buf_ptr: u64, _count: u64, _offset: i64) -> i64 { ENOSYS }

    /// pwrite64 — positioned write without changing offset.
    fn pwrite64_impl(&mut self, _fd: i32, _buf_ptr: u64, _count: u64, _offset: i64) -> i64 { ENOSYS }

    /// sendfile — copy between fds. Stub returns ENOSYS.
    fn sendfile_impl(&mut self, _out_fd: i32, _in_fd: i32, _offset_ptr: u64, _count: u64) -> i64 { ENOSYS }

    /// prlimit64 — get/set resource limits. Returns 0 (no enforcement).
    fn prlimit64_impl(&mut self, _pid: u32, _resource: u32, _new_ptr: u64, _old_ptr: u64) -> i64 { 0 }

    /// alarm — stub returns 0 (no previous alarm).
    fn alarm_impl(&mut self, _seconds: u32) -> i64 { 0 }

    /// pause — block until signal. Stub returns -EINTR.
    fn pause_impl(&mut self) -> i64 { -4 }

    /// rt_sigpending — write set of pending-but-masked signals to user ptr.
    fn sigpending_impl(&mut self, _set_ptr: u64, _sigset_size: u64) -> i64 { 0 }

    /// rt_sigsuspend — atomically set mask and sleep until signal.
    fn sigsuspend_impl(&mut self, _mask_ptr: u64, _sigset_size: u64) -> i64 { -4 } // EINTR

    /// Send `signum` to the process with the given PID.  Returns 0 on success.
    fn kill_pid_sig(&mut self, _pid: u64, _signum: u8) -> i64 { ENOSYS }

    /// Perform a device-specific control operation.
    /// `fd`: file descriptor (0=stdin, 1=stdout), `request`: ioctl code, `arg`: pointer/value.
    fn ioctl_impl(&mut self, _fd: i32, _request: u64, _arg: u64) -> i64 { ENOSYS }

    /// Register a signal handler. `handler` = user fn ptr, `SIG_DFL` (0), or `SIG_IGN` (1).
    /// If `old_ptr` is non-zero it receives the previous handler address.
    fn sigaction_impl(&mut self, _signum: u32, _handler: u64, _old_ptr: u64) -> i64 { ENOSYS }

    /// Restore the pre-signal execution context (called by the trampoline after a handler returns).
    fn sigreturn_impl(&mut self) -> i64 { ENOSYS }

    // ── File permission syscalls ───────────────────────────────────────────
    /// Change permission bits on a file at `path`.  `mode` is the POSIX mode (e.g. 0o644).
    fn chmod_impl(&mut self, _path: &[u8], _mode: u16) -> i64 { ENOSYS }
    /// Change owner/group of a file at `path`.
    fn chown_impl(&mut self, _path: &[u8], _uid: u32, _gid: u32) -> i64 { ENOSYS }

    // ── Shared memory syscalls ─────────────────────────────────────────────
    /// Create or open a shared memory segment. Returns a shm-id ≥ 0 or negative error.
    fn shmget_impl(&mut self, _key: u32, _size: u64, _flags: u32) -> i64 { ENOSYS }
    /// Attach a shared memory segment into the calling process's address space.
    /// Returns the virtual address on success, or a negative error.
    fn shmat_impl(&mut self, _shmid: u32, _addr_hint: u64) -> i64 { ENOSYS }
    /// Detach a shared memory segment previously attached at `addr`.
    fn shmdt_impl(&mut self, _addr: u64) -> i64 { ENOSYS }

    // ── Socket syscalls ────────────────────────────────────────────────────
    fn socket_impl(&mut self, _domain: u32, _type_: u32, _proto: u32) -> i64 { ENOSYS }
    unsafe fn bind_impl(&mut self, _sfd: u64, _addr_ptr: u64, _addr_len: usize) -> i64 { ENOSYS }
    unsafe fn connect_impl(&mut self, _sfd: u64, _addr_ptr: u64, _addr_len: usize) -> i64 { ENOSYS }
    fn listen_impl(&mut self, _sfd: u64, _backlog: i32) -> i64 { ENOSYS }
    fn accept_impl(&mut self, _sfd: u64) -> i64 { ENOSYS }
    unsafe fn send_impl(&mut self, _sfd: u64, _buf_ptr: u64, _len: usize, _flags: u32) -> i64 { ENOSYS }
    unsafe fn recv_impl(&mut self, _sfd: u64, _buf_ptr: u64, _len: usize, _flags: u32) -> i64 { ENOSYS }
    fn close_socket_impl(&mut self, _sfd: u64) -> i64 { ENOSYS }
    unsafe fn sendto_impl(&mut self, _sfd: u64, _buf_ptr: u64, _len: usize, _flags: u32,
                          _addr_ptr: u64, _addr_len: usize) -> i64 { ENOSYS }
    unsafe fn recvfrom_impl(&mut self, _sfd: u64, _buf_ptr: u64, _len: usize, _flags: u32,
                            _addr_ptr: u64, _addr_len_ptr: u64) -> i64 { ENOSYS }

    /// Linux getdents64 — fill `buf` with struct linux_dirent64 entries from a directory fd.
    /// Returns bytes written, 0 on end, or negative error.
    fn getdents64_impl(&mut self, _fd: i32, _buf: &mut [u8]) -> i64 { ENOSYS }

    /// Fill `buf` with newline-separated directory entries under `path`.
    /// Each entry is `<name>\n` for files, `<name>/\n` for directories.
    /// Returns bytes written, or negative on error.
    fn readdir_impl(&mut self, _path: &[u8], _buf: &mut [u8]) -> i64 { ENOSYS }

    /// Create a directory at `path`.  Returns 0 on success.
    fn mkdir_impl(&mut self, _path: &[u8]) -> i64 { ENOSYS }

    /// Change the calling process's working directory.  Returns 0 on success.
    fn chdir_impl(&mut self, _path: &[u8]) -> i64 { ENOSYS }

    /// Copy the current working directory into `buf`.  Returns bytes written.
    fn getcwd_impl(&mut self, _buf: &mut [u8]) -> i64 { ENOSYS }

    /// Stat a file by path.  Writes a `FileStat` into the buffer at `buf_ptr`.
    /// Returns 0 on success or a negative error code.
    fn stat_impl(&mut self, _path: &[u8], _buf_ptr: u64) -> i64 { ENOSYS }

    /// Stat an open file descriptor.  Writes a `FileStat` into `buf_ptr`.
    fn fstat_impl(&mut self, _fd: i32, _buf_ptr: u64) -> i64 { ENOSYS }

    /// poll(fds, nfds, timeout_ms) — check FD readiness.
    /// Returns number of ready FDs, 0 on timeout, or negative error.
    fn poll_impl(&mut self, _fds_ptr: u64, _nfds: u64, _timeout_ms: i64) -> i64 { ENOSYS }

    /// Remove a file at `path`.
    fn unlink_impl(&mut self, _path: &[u8]) -> i64 { ENOSYS }

    /// Rename/move a file from `old_path` to `new_path`.
    fn rename_impl(&mut self, _old_path: &[u8], _new_path: &[u8]) -> i64 { ENOSYS }

    /// Truncate an open file descriptor to `length` bytes.
    fn truncate_impl(&mut self, _fd: i32, _length: u64) -> i64 { ENOSYS }

    /// Read the value of environment variable `key` into `buf`.
    /// Returns bytes written on success, -ENOENT if not found.
    fn getenv_impl(&mut self, _key: &[u8], _buf: &mut [u8]) -> i64 { ENOSYS }

    /// Set environment variable `key` to `val`.  Empty val deletes the key.
    /// Returns 0 on success.
    fn setenv_impl(&mut self, _key: &[u8], _val: &[u8]) -> i64 { ENOSYS }

    /// Duplicate `old_fd` to `new_fd`.  Returns `new_fd` on success.
    fn dup2_impl(&mut self, _old_fd: i32, _new_fd: i32) -> i64 { ENOSYS }

    // ── Filesystem hooks (default: not supported) ──────────────────────────
    /// Open a file; `path` is raw bytes from user space.
    fn fs_open(&mut self, path: &[u8], flags: u32) -> i64 { ENOSYS }
    /// Close a file descriptor.
    fn fs_close(&mut self, fd: i32) -> i64 { ENOSYS }
    /// Read from a file descriptor into `buf`.
    fn fs_read(&mut self, fd: i32, buf: &mut [u8]) -> i64 { ENOSYS }
    /// Write `buf` to a file descriptor ≥ 3 (FD 1/2 go to `write_console`).
    fn fs_write_file(&mut self, fd: i32, buf: &[u8]) -> i64 { ENOSYS }

    // ── IPC ────────────────────────────────────────────────────────────────
    /// Allocate a pipe; write (read_fd, write_fd) to the two user pointers.
    fn pipe_alloc(&mut self, read_fd_ptr: u64, write_fd_ptr: u64) -> i64 { ENOSYS }

    /// Create or open a message queue.
    fn msgq_create(&mut self, _id: u32) -> i64 { ENOSYS }
    /// Send a message to a queue.
    fn msgsnd(&mut self, _id: u32, _type_id: u32, _data: &[u8]) -> i64 { ENOSYS }
    /// Non-blocking receive from a queue (EAGAIN if empty).
    fn msgrcv(&mut self, _id: u32, _msg_out_ptr: u64) -> i64 { ENOSYS }
    /// Destroy a message queue and free its slot.
    fn msgq_destroy(&mut self, _id: u32) -> i64 { ENOSYS }
    /// Blocking receive — task sleeps until a message is available.
    fn msgrcv_wait(&mut self, _id: u32, _msg_out_ptr: u64) -> i64 { ENOSYS }
    /// Return the number of pending messages in the queue.
    fn msgq_len(&mut self, _id: u32) -> i64 { ENOSYS }

    // ── GUI process syscalls ───────────────────────────────────────────────
    /// Create a window for this process.  Returns window_id or negative error.
    unsafe fn gui_create_impl(&mut self, _pid: u64, _title: &[u8], _w: u32, _h: u32) -> i64 { ENOSYS }
    /// Destroy a window owned by this process.
    fn gui_destroy_impl(&mut self, _pid: u64, _win_id: u32) -> i64 { ENOSYS }
    /// Fill a rectangle in the window's content area (window-relative coords).
    fn gui_fill_rect_impl(&mut self, _pid: u64, _win_id: u32,
                          _x: u32, _y: u32, _w: u32, _h: u32, _color: u32) -> i64 { ENOSYS }
    /// Draw text in the window's content area (window-relative coords).
    unsafe fn gui_draw_text_impl(&mut self, _pid: u64, _win_id: u32,
                                 _x: u32, _y: u32, _color: u32, _text: &[u8]) -> i64 { ENOSYS }
    /// Signal that the process is done composing a frame.
    fn gui_present_impl(&mut self, _pid: u64, _win_id: u32) -> i64 { ENOSYS }
    /// Read the next pending GUI event.  Returns 0 on success, -EAGAIN if empty.
    fn gui_poll_event_impl(&mut self, _pid: u64, _win_id: u32, _event_ptr: u64) -> i64 { ENOSYS }
    /// Write the content-area width and height to `w_ptr` / `h_ptr`.
    fn gui_get_size_impl(&mut self, _pid: u64, _win_id: u32, _w_ptr: u64, _h_ptr: u64) -> i64 { ENOSYS }
    /// Blit a shared-memory framebuffer into the window.
    /// Copy a rectangle of the program's own ARGB pixels into its window.
    fn gui_blit_impl(&mut self, _pid: u64, _win_id: u32, _pixels: &[u32], _stride: u32,
                     _x: u32, _y: u32, _w: u32, _h: u32) -> i64 { ENOSYS }
    /// `title` is what a and b describe if `what` is 0.
    fn gui_control_impl(&mut self, _pid: u64, _win_id: u32, _what: u32, _a: u64, _b: u64, _title: &[u8]) -> i64 { ENOSYS }
    fn gui_blit_shm_impl(&mut self, _pid: u64, _win_id: u32, _shm_id: u32,
                         _sx: u32, _sy: u32, _sw: u32, _sh: u32,
                         _dx: u32, _dy: u32) -> i64 { ENOSYS }
    /// Return secondary disk sector count (positive), or -1 if no disk.
    fn install_query_impl(&mut self, _what: u64) -> i64 { -1 }
    /// Run the full installer to the secondary disk. Blocks until done.
    fn install_begin_impl(&mut self, _keep_files: bool) -> i64 { ENOSYS }
    /// DNS A-record lookup. Returns packed IPv4 (ip[0] | ip[1]<<8 | ...) or negative.
    fn dns_resolve_impl(&mut self, _hostname: &[u8]) -> i64 { ENOSYS }
    /// Fill `buf` with random bytes; false if there is no good source.
    fn random_impl(&mut self, _buf: &mut [u8]) -> bool { false }
    /// Replace the system clipboard with `data`.
    fn clipboard_set_impl(&mut self, _data: &[u8]) -> i64 { ENOSYS }
    /// Copy the clipboard into `out`; returns the clipboard's full length.
    fn clipboard_get_impl(&mut self, _out: &mut [u8]) -> i64 { ENOSYS }
}

// ── Validation ─────────────────────────────────────────────────────────────
pub fn validate_user_range(ptr_addr: u64, len: u64) -> Result<(), i64> {
    if len == 0 { return Ok(()); }
    if ptr_addr < USER_SPACE_START || len > usize::MAX as u64 { return Err(EINVAL); }
    let end = ptr_addr.checked_add(len - 1).ok_or(EINVAL)?;
    if end >= KERNEL_SPACE_BASE { return Err(EINVAL); }
    if end >= 1 << 47 { return Err(EFAULT); }
    // Also gives pages their memory that were not used before, so that none has
    // to be read from the disk in the middle of a call.
    let mut page = ptr_addr;
    while page <= end {
        if !unsafe { crate::kernel::paging_allocator::is_page_mapped_current(page) } { return Err(EFAULT); }
        page = (page & !0xFFF) + 4096;
    }
    Ok(())
}

/// The same for memory that the kernel will fill, which the program must be allowed to write.
pub fn validate_user_room(ptr_addr: u64, len: u64) -> Result<(), i64> {
    validate_user_range(ptr_addr, len)?;
    if len == 0 || unsafe { crate::kernel::paging_allocator::user_can_write(ptr_addr, len) } { Ok(()) } else { Err(EFAULT) }
}

/// A copy of the bytes, for whatever is looked at: a path, a name.
pub(super) unsafe fn user_bytes(ptr: u64, len: usize) -> &'static [u8] {
    crate::kernel::smp::keep(unsafe { user_data(ptr, len) })
}

/// Bytes that `validate_user_range` allows, which are only passed on: another thread may
/// change them meanwhile. If there are none, the address can be anything, also null,
/// which Rust's slices must not have.
pub(super) unsafe fn user_data(ptr: u64, len: usize) -> &'static [u8] {
    if len == 0 { return &[]; }
    unsafe { slice::from_raw_parts(ptr as *const u8, len) }
}

pub(super) unsafe fn user_bytes_mut(ptr: u64, len: usize) -> &'static mut [u8] {
    if len == 0 { return &mut []; }
    unsafe { slice::from_raw_parts_mut(ptr as *mut u8, len) }
}

unsafe fn write_user_value<T>(ptr_addr: u64, value: T) -> Result<(), i64> {
    validate_user_room(ptr_addr, size_of::<T>() as u64)?;
    unsafe { ptr::write_unaligned(ptr_addr as *mut T, value); }
    Ok(())
}

// ── Dispatcher ─────────────────────────────────────────────────────────────
pub unsafe fn dispatch<R: SyscallRuntime>(
    runtime: &mut R, request: SyscallRequest,
) -> SyscallResult {
    let syscall = request.syscall();
    if syscall == Syscall::Invalid {
        runtime.trace_unknown(request.number);
    } else {
        runtime.trace(syscall);
    }

    match syscall {
        Syscall::Exit          => runtime.exit(request.arg1 as i32),
        Syscall::Fork          => sys_fork(runtime),
        Syscall::Wait          => sys_waitpid(runtime, request.arg1),
        Syscall::Exec          => unsafe { sys_exec(runtime, request.arg1, request.arg2) },
        Syscall::ExecArgs      => unsafe { sys_exec_args(runtime, request.arg1, request.arg2,
                                                          request.arg3, request.arg4) },
        Syscall::GetPid        => SyscallResult::ok(runtime.current_pid() as i64),
        Syscall::Mmap          => {
            // arg1=addr, arg2=len (prot/flags/fd/offset ignored — anon only)
            let r = runtime.mmap_anon(request.arg1, request.arg2);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::Munmap        => {
            let r = runtime.munmap_impl(request.arg1, request.arg2);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::Brk           => sys_brk(runtime, request.arg1),
        Syscall::Read          => unsafe { sys_read(runtime, request.arg1 as i32,
                                                    request.arg2, request.arg3) },
        Syscall::Write         => unsafe { sys_write(runtime, request.arg1 as i32,
                                                     request.arg2, request.arg3) },
        Syscall::Open          => unsafe { sys_open(runtime, request.arg1,
                                                    request.arg2, request.arg3) },
        Syscall::Close         => sys_close(runtime, request.arg1 as i32),
        Syscall::Print         => unsafe { sys_print(runtime, request.arg1, request.arg2) },
        Syscall::GetChar       => {
            let r = runtime.get_char();
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::GetTime       => SyscallResult::ok(runtime.current_ticks() as i64),
        Syscall::Sleep         => sys_sleep(runtime, request.arg1),
        Syscall::Nanosleep     => {
            if let Err(e) = validate_user_range(request.arg1, 16) { return SyscallResult::err(e); }
            let [secs, nanos] = unsafe { ptr::read_unaligned(request.arg1 as *const [u64; 2]) };
            if secs > i64::MAX as u64 || nanos >= 1_000_000_000 { return SyscallResult::err(EINVAL); }
            // Never wake early: round up, plus the tick already under way.
            let ticks = secs.saturating_mul(TIMER_HZ)
                .saturating_add((nanos * TIMER_HZ).div_ceil(1_000_000_000));
            if ticks != 0 {
                let target = runtime.current_ticks().saturating_add(ticks).saturating_add(1);
                runtime.sleep_until_tick(target);
            }
            SyscallResult::ok(0)
        }
        Syscall::GetSystemInfo => unsafe { sys_get_system_info(runtime, request.arg1) },
        Syscall::Pipe          => unsafe { sys_pipe(runtime, request.arg1, request.arg2) },
        // getdents(fd, buf, count) / getdents64(fd, buf, count). Both return
        // linux_dirent64 records (nothing here uses the old getdents layout).
        Syscall::ReadDir | Syscall::Getdents64 => unsafe {
            let fd = request.arg1 as i32;
            let buf_ptr = request.arg2;
            let count   = request.arg3 as usize;
            if let Err(e) = validate_user_room(buf_ptr, count as u64) { return SyscallResult::err(e); }
            let buf = user_bytes_mut(buf_ptr, count);
            result(runtime.getdents64_impl(fd, buf))
        },
        Syscall::ReadDirPath   => unsafe {
            sys_readdir(runtime, request.arg1, request.arg2, request.arg3, request.arg4)
        },
        Syscall::Mkdir         => unsafe { sys_mkdir(runtime, request.arg1, request.arg2) },
        Syscall::Chdir         => unsafe { sys_chdir(runtime, request.arg1, request.arg2) },
        Syscall::Getcwd        => unsafe { sys_getcwd(runtime, request.arg1, request.arg2) },
        Syscall::Stat          => unsafe { sys_stat(runtime, request.arg1, request.arg2, request.arg3) },
        Syscall::Fstat         => {
            if let Err(e) = validate_user_room(request.arg2, STAT_SIZE) { return SyscallResult::err(e); }
            let r = runtime.fstat_impl(request.arg1 as i32, request.arg2);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::Poll => {
            // arg1=fds_ptr, arg2=nfds, arg3=timeout_ms (signed)
            let r = runtime.poll_impl(request.arg1, request.arg2, request.arg3 as i64);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::Unlink => unsafe {
            // unlink(const char *path)
            let path = match user_path(request.arg1) { Ok(p) => p, Err(e) => return SyscallResult::err(e) };
            result(runtime.unlink_impl(path))
        }
        Syscall::Rename => unsafe {
            // rename(const char *old, const char *new)
            let old_path = match user_path(request.arg1) { Ok(p) => p, Err(e) => return SyscallResult::err(e) };
            let new_path = match user_path(request.arg2) { Ok(p) => p, Err(e) => return SyscallResult::err(e) };
            result(runtime.rename_impl(old_path, new_path))
        }
        Syscall::Truncate => unsafe {
            // truncate(const char *path, off_t length): open, ftruncate, close.
            let path = match user_path(request.arg1) { Ok(p) => p, Err(e) => return SyscallResult::err(e) };
            let fd = runtime.fs_open(path, 1 /* O_WRONLY */);
            if fd < 0 { return SyscallResult::err(fd); }
            let r = runtime.truncate_impl(fd as i32, request.arg2);
            runtime.fs_close(fd as i32);
            result(r)
        }
        Syscall::Getenv => unsafe { sys_getenv(runtime, request.arg1, request.arg2, request.arg3, request.arg4) },
        Syscall::Setenv => unsafe { sys_setenv(runtime, request.arg1, request.arg2, request.arg3, request.arg4) },
        Syscall::Dup2          => sys_dup2(runtime, request.arg1 as i32, request.arg2 as i32),
        Syscall::Kill          => sys_kill(runtime, request.arg1, request.arg2),
        Syscall::Ioctl         => {
            let r = runtime.ioctl_impl(request.arg1 as i32, request.arg2, request.arg3);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::Sigaction     => {
            let r = runtime.sigaction_impl(request.arg1 as u32, request.arg2, request.arg3);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::Sigreturn     => {
            let r = runtime.sigreturn_impl();
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::Chmod => unsafe {
            // chmod(const char *path, mode_t mode)
            let path = match user_path(request.arg1) { Ok(p) => p, Err(e) => return SyscallResult::err(e) };
            result(runtime.chmod_impl(path, request.arg2 as u16))
        }
        Syscall::Chown => unsafe {
            // chown(const char *path, uid_t uid, gid_t gid)
            let path = match user_path(request.arg1) { Ok(p) => p, Err(e) => return SyscallResult::err(e) };
            result(runtime.chown_impl(path, request.arg2 as u32, request.arg3 as u32))
        }
        // ── Socket syscalls ──────────────────────────────────────────────
        Syscall::Socket => {
            let r = runtime.socket_impl(request.arg1 as u32, request.arg2 as u32, request.arg3 as u32);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::Bind => unsafe {
            let r = runtime.bind_impl(request.arg1, request.arg2, request.arg3 as usize);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::Connect => unsafe {
            let r = runtime.connect_impl(request.arg1, request.arg2, request.arg3 as usize);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::Listen => {
            let r = runtime.listen_impl(request.arg1, request.arg2 as i32);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::Accept => {
            let r = runtime.accept_impl(request.arg1);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::Send => unsafe {
            let r = runtime.send_impl(request.arg1, request.arg2, request.arg3 as usize, request.arg4 as u32);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::Recv => unsafe {
            let r = runtime.recv_impl(request.arg1, request.arg2, request.arg3 as usize, request.arg4 as u32);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::CloseSocket => {
            let r = runtime.close_socket_impl(request.arg1);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::Sendto => unsafe {
            let r = runtime.sendto_impl(request.arg1, request.arg2, request.arg3 as usize,
                                        request.arg4 as u32, request.arg5, 16);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::Recvfrom => unsafe {
            let r = runtime.recvfrom_impl(request.arg1, request.arg2, request.arg3 as usize,
                                          request.arg4 as u32, request.arg5, 0);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::MsgqCreate    => sys_msgq_create(runtime, request.arg1 as u32),
        Syscall::Msgsnd        => unsafe { sys_msgsnd(runtime, request.arg1 as u32, request.arg2 as u32, request.arg3, request.arg4) },
        Syscall::Msgrcv        => unsafe { sys_msgrcv(runtime, request.arg1 as u32, request.arg2) },
        Syscall::MsgqDestroy   => sys_msgq_destroy(runtime, request.arg1 as u32),
        Syscall::MsgrcvWait    => unsafe { sys_msgrcv_wait(runtime, request.arg1 as u32, request.arg2) },
        Syscall::MsgqLen       => sys_msgq_len(runtime, request.arg1 as u32),
        Syscall::Shmget => {
            let r = runtime.shmget_impl(request.arg1 as u32, request.arg2, request.arg3 as u32);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::Shmat => {
            let r = runtime.shmat_impl(request.arg1 as u32, request.arg2);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::Shmdt => {
            let r = runtime.shmdt_impl(request.arg1);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        // ── GUI syscalls ─────────────────────────────────────────────────
        Syscall::GuiCreate  => unsafe { sys_gui_create(runtime, request) },
        Syscall::GuiDestroy => {
            let pid = runtime.current_pid();
            let r = runtime.gui_destroy_impl(pid, request.arg1 as u32);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::GuiFillRect => {
            // Encoding: arg1=win_id, arg2=packed(x,y), arg3=packed(w,h), arg4=color
            let win_id = request.arg1 as u32;
            let x      = (request.arg2 & 0xFFFF_FFFF) as u32;
            let y      = ((request.arg2 >> 32) & 0xFFFF_FFFF) as u32;
            let w      = (request.arg3 & 0xFFFF_FFFF) as u32;
            let h      = ((request.arg3 >> 32) & 0xFFFF_FFFF) as u32;
            let color  = request.arg4 as u32;
            let pid    = runtime.current_pid();
            let r = runtime.gui_fill_rect_impl(pid, win_id, x, y, w, h, color);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::GuiDrawText => unsafe { sys_gui_draw_text(runtime, request) },
        Syscall::GuiPresent  => {
            let pid = runtime.current_pid();
            let r = runtime.gui_present_impl(pid, request.arg1 as u32);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::GuiPollEvent => {
            let pid = runtime.current_pid();
            let r = runtime.gui_poll_event_impl(pid, request.arg1 as u32, request.arg2);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::GuiGetSize => {
            let pid = runtime.current_pid();
            let r = runtime.gui_get_size_impl(pid, request.arg1 as u32, request.arg2, request.arg3);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::GuiBlit => {
            // arg1=win_id, arg2=pixel at the rectangle's top left, arg3=stride
            // in pixels, arg4=packed(x,y) in the window, arg5=packed(w,h)
            let (x, y) = (request.arg4 as u32, (request.arg4 >> 32) as u32);
            let (w, h) = (request.arg5 as u32, (request.arg5 >> 32) as u32);
            let stride = request.arg3 as u32;
            if w == 0 || h == 0 { return SyscallResult::ok(0); }
            if w > stride || request.arg2 % 4 != 0 { return SyscallResult::err(EINVAL); }
            let count = (h as u64 - 1) * stride as u64 + w as u64;
            // Both factors are below 2^32, so only the size in bytes can wrap.
            let Some(bytes) = count.checked_mul(4) else { return SyscallResult::err(EINVAL) };
            if let Err(e) = validate_user_range(request.arg2, bytes) { return SyscallResult::err(e); }
            let pixels = unsafe { core::slice::from_raw_parts(request.arg2 as *const u32, count as usize) };
            let pid = runtime.current_pid();
            let r = runtime.gui_blit_impl(pid, request.arg1 as u32, pixels, stride, x, y, w, h);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::GuiControl => {
            let (a, b) = (request.arg3, request.arg4);
            let title: &[u8] = if !matches!(request.arg2, 0 | 7) || b == 0 { &[] } else {
                if b > 4096 { return SyscallResult::err(EINVAL); }
                if let Err(e) = validate_user_range(a, b) { return SyscallResult::err(e); }
                unsafe { user_bytes(a, b as usize) }
            };
            let pid = runtime.current_pid();
            let r = runtime.gui_control_impl(pid, request.arg1 as u32, request.arg2 as u32, a, b, title);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::GuiBlitShm => {
            // arg1=win_id, arg2=shm_id, arg3=packed(sx,sy), arg4=packed(sw,sh), arg5=packed(dx,dy)
            let win_id = request.arg1 as u32;
            let shm_id = request.arg2 as u32;
            let sx     = (request.arg3 & 0xFFFF_FFFF) as u32;
            let sy     = ((request.arg3 >> 32) & 0xFFFF_FFFF) as u32;
            let sw     = (request.arg4 & 0xFFFF_FFFF) as u32;
            let sh     = ((request.arg4 >> 32) & 0xFFFF_FFFF) as u32;
            let dx     = (request.arg5 & 0xFFFF_FFFF) as u32;
            let dy     = ((request.arg5 >> 32) & 0xFFFF_FFFF) as u32;
            let pid    = runtime.current_pid();
            let r = runtime.gui_blit_shm_impl(pid, win_id, shm_id, sx, sy, sw, sh, dx, dy);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::InstallQuery => {
            let r = runtime.install_query_impl(request.arg1);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::InstallBegin => {
            let r = runtime.install_begin_impl(request.arg1 == 1);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::Mprotect => {
            let r = runtime.mprotect_impl(request.arg1, request.arg2, request.arg3);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::Getppid => SyscallResult::ok(runtime.getppid_impl()),
        Syscall::Uname   => {
            let r = runtime.uname_impl(request.arg1);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::SetTidAddress => SyscallResult::ok(runtime.set_tid_address_impl(request.arg1)),
        Syscall::ArchPrctl => {
            let r = runtime.arch_prctl_impl(request.arg1, request.arg2);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::ClockGettime => {
            let r = runtime.clock_gettime_impl(request.arg1, request.arg2);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::Fcntl => {
            let r = runtime.fcntl_impl(request.arg1 as i32, request.arg2, request.arg3);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::Lseek => {
            let r = runtime.lseek_impl(request.arg1 as i32, request.arg2 as i64, request.arg3 as u32);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::ExitGroup => runtime.exit_group(request.arg1 as i32),
        Syscall::Sigprocmask => {
            let r = runtime.sigprocmask_impl(request.arg1 as u32, request.arg2, request.arg3);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::Lstat => unsafe {
            // lstat(const char *path, struct stat *buf)
            let path = match user_path(request.arg1) { Ok(p) => p, Err(e) => return SyscallResult::err(e) };
            if let Err(e) = validate_user_room(request.arg2, STAT_SIZE) { return SyscallResult::err(e); }
            result(runtime.lstat_impl(path, request.arg2))
        }
        Syscall::Readv => {
            let r = runtime.readv_impl(request.arg1 as i32, request.arg2, request.arg3 as u32);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::Mremap => {
            let r = runtime.mremap_impl(request.arg1, request.arg2, request.arg3);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::Getuid    => SyscallResult::ok(runtime.getuid_impl()),
        Syscall::Geteuid   => SyscallResult::ok(runtime.getuid_impl()),  // euid = uid (no setuid)
        Syscall::Getgid    => SyscallResult::ok(runtime.getgid_impl()),
        Syscall::Getegid   => SyscallResult::ok(runtime.getgid_impl()),  // egid = gid
        Syscall::Setuid    => SyscallResult::ok(runtime.setuid_impl(request.arg1 as u32)),
        Syscall::Setgid    => SyscallResult::ok(0),
        Syscall::Gettid    => SyscallResult::ok(runtime.gettid_impl()),
        Syscall::Futex     => {
            let r = runtime.futex_impl(request.arg1, request.arg2 as u32, request.arg3 as u32,
                                       request.arg4, request.arg5);
            result(r)
        }
        Syscall::Clone => result(runtime.clone_impl(request.arg1, request.arg2, request.arg3,
                                                    request.arg4, request.arg5)),
        Syscall::Tkill  => result(runtime.tgkill_impl(None, request.arg1, request.arg2)),
        Syscall::Tgkill => result(runtime.tgkill_impl(Some(request.arg1), request.arg2, request.arg3)),
        Syscall::Openat => unsafe {
            // openat(dirfd, path_ptr, flags[, mode])
            // AT_FDCWD = -100; we ignore dirfd for now and treat as open().
            let path_len = strnlen_user(request.arg2, 4096);
            if path_len == 0 { return SyscallResult::err(EINVAL); }
            if let Err(code) = validate_user_range(request.arg2, path_len) { return SyscallResult::err(code); }
            let path = user_bytes(request.arg2, path_len as usize);
            let r = runtime.fs_open(path, request.arg3 as u32);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::Pipe2 => unsafe {
            if let Err(code) = validate_user_room(request.arg1, 4) { return SyscallResult::err(code); }
            if let Err(code) = validate_user_room(request.arg2, 4) { return SyscallResult::err(code); }
            let r = runtime.pipe2_impl(request.arg1, request.arg2, request.arg3 as u32);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::Writev => {
            let r = runtime.writev_impl(request.arg1 as i32, request.arg2, request.arg3 as u32);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::Access => unsafe {
            // Linux ABI: access(path_ptr, mode) — arg2 is mode flags, not path_len.
            let path_len = strnlen_user(request.arg1, 4096);
            if path_len == 0 { return SyscallResult::err(EINVAL); }
            if let Err(e) = validate_user_range(request.arg1, path_len) { return SyscallResult::err(e); }
            let path = user_bytes(request.arg1, path_len as usize);
            let r = runtime.access_impl(path, request.arg2 as u32);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::SchedYield  => SyscallResult::ok(runtime.sched_yield_impl()),
        Syscall::Msync       => SyscallResult::ok(runtime.msync_impl(request.arg1, request.arg2, request.arg3 as u32)),
        Syscall::Mincore     => { let r = runtime.mincore_impl(request.arg1, request.arg2, request.arg3); if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) } }
        Syscall::Madvise     => SyscallResult::ok(runtime.madvise_impl(request.arg1, request.arg2, request.arg3 as u32)),
        Syscall::Dup         => { let r = runtime.dup_impl(request.arg1 as i32); if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) } }
        Syscall::Vfork       => { let r = runtime.vfork_impl(); if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) } }
        Syscall::Flock       => SyscallResult::ok(runtime.flock_impl(request.arg1 as i32, request.arg2 as u32)),
        Syscall::Fsync       => SyscallResult::ok(runtime.fsync_impl(request.arg1 as i32)),
        Syscall::Fdatasync   => SyscallResult::ok(runtime.fdatasync_impl(request.arg1 as i32)),
        Syscall::Sync        => SyscallResult::ok(runtime.sync_impl()),
        Syscall::Ftruncate   => result(runtime.ftruncate_impl(request.arg1 as i32, request.arg2)),
        Syscall::Fchdir      => { let r = runtime.fchdir_impl(request.arg1 as i32); if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) } }
        Syscall::Rmdir       => unsafe {
            // rmdir(const char *path)
            let path = match user_path(request.arg1) { Ok(p) => p, Err(e) => return SyscallResult::err(e) };
            result(runtime.rmdir_impl(path))
        }
        Syscall::Creat => unsafe {
            // creat(const char *path, mode_t mode)
            let path = match user_path(request.arg1) { Ok(p) => p, Err(e) => return SyscallResult::err(e) };
            result(runtime.creat_impl(path, request.arg2 as u32))
        }
        Syscall::Readlink => unsafe {
            // Linux ABI: readlink(path_ptr, buf_ptr, bufsiz)
            let path_len = strnlen_user(request.arg1, 4096);
            if path_len == 0 { return SyscallResult::err(EINVAL); }
            if let Err(e) = validate_user_range(request.arg1, path_len) { return SyscallResult::err(e); }
            let path = user_bytes(request.arg1, path_len as usize);
            let r = runtime.readlink_impl(path, request.arg2, request.arg3);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::Fchmod  => SyscallResult::ok(runtime.fchmod_impl(request.arg1 as i32, request.arg2 as u16)),
        Syscall::Fchown  => SyscallResult::ok(runtime.fchown_impl(request.arg1 as i32, request.arg2 as u32, request.arg3 as u32)),
        Syscall::Lchown  => unsafe {
            // lchown(const char *path, uid_t uid, gid_t gid)
            let path = match user_path(request.arg1) { Ok(p) => p, Err(e) => return SyscallResult::err(e) };
            result(runtime.lchown_impl(path, request.arg2 as u32, request.arg3 as u32))
        }
        Syscall::Umask       => SyscallResult::ok(runtime.umask_impl(request.arg1 as u32)),
        Syscall::Getrlimit   => { let r = runtime.getrlimit_impl(request.arg1 as u32, request.arg2); if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) } }
        Syscall::Getrusage   => { let r = runtime.getrusage_impl(request.arg1 as i32, request.arg2); if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) } }
        Syscall::Sysinfo     => { let r = runtime.sysinfo_impl(request.arg1); if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) } }
        Syscall::Times       => SyscallResult::ok(runtime.times_impl(request.arg1)),
        Syscall::Syslog      => SyscallResult::ok(runtime.syslog_impl(request.arg1 as u32, request.arg2, request.arg3 as u32)),
        Syscall::Setpgid     => SyscallResult::ok(runtime.setpgid_impl(request.arg1 as u32, request.arg2 as u32)),
        Syscall::Getpgrp     => SyscallResult::ok(runtime.getpgrp_impl()),
        Syscall::Setsid      => SyscallResult::ok(runtime.setsid_impl()),
        Syscall::Setreuid    => SyscallResult::ok(runtime.setreuid_impl(request.arg1 as u32, request.arg2 as u32)),
        Syscall::Setregid    => SyscallResult::ok(runtime.setregid_impl(request.arg1 as u32, request.arg2 as u32)),
        Syscall::Getgroups   => SyscallResult::ok(runtime.getgroups_impl(request.arg1 as u32, request.arg2)),
        Syscall::Setresuid   => SyscallResult::ok(runtime.setresuid_impl(request.arg1 as u32, request.arg2 as u32, request.arg3 as u32)),
        Syscall::Setresgid   => SyscallResult::ok(runtime.setresgid_impl(request.arg1 as u32, request.arg2 as u32, request.arg3 as u32)),
        Syscall::Getresuid   => SyscallResult::ok(runtime.getresuid_impl(request.arg1, request.arg2, request.arg3)),
        Syscall::Getresgid   => SyscallResult::ok(runtime.getresgid_impl(request.arg1, request.arg2, request.arg3)),
        Syscall::Getpgid     => SyscallResult::ok(runtime.getpgid_impl(request.arg1 as u32)),
        Syscall::Select      => {
            let r = runtime.select_impl(request.arg1, request.arg2, request.arg3, request.arg4, request.arg5);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::Pselect6    => {
            let r = runtime.pselect6_impl(request.arg1, request.arg2, request.arg3, request.arg4, request.arg5);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::Pread64     => { if let Err(e) = validate_user_room(request.arg2, request.arg3) { return SyscallResult::err(e); } let r = runtime.pread64_impl(request.arg1 as i32, request.arg2, request.arg3, request.arg4 as i64); if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) } }
        Syscall::Pwrite64    => { if let Err(e) = validate_user_range(request.arg2, request.arg3) { return SyscallResult::err(e); } let r = runtime.pwrite64_impl(request.arg1 as i32, request.arg2, request.arg3, request.arg4 as i64); if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) } }
        Syscall::Sendfile    => { let r = runtime.sendfile_impl(request.arg1 as i32, request.arg2 as i32, request.arg3, request.arg4); if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) } }
        Syscall::Shmctl      => SyscallResult::ok(0),
        Syscall::Alarm       => SyscallResult::ok(runtime.alarm_impl(request.arg1 as u32)),
        Syscall::Pause       => { let r = runtime.pause_impl(); if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) } }
        Syscall::SigPending  => { let r = runtime.sigpending_impl(request.arg1, request.arg2); if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) } }
        Syscall::SigSuspend  => { let r = runtime.sigsuspend_impl(request.arg1, request.arg2); if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) } }
        Syscall::Getitimer   => SyscallResult::ok(0),
        Syscall::Setitimer   => SyscallResult::ok(0),
        Syscall::Prlimit64   => SyscallResult::ok(runtime.prlimit64_impl(request.arg1 as u32, request.arg2 as u32, request.arg3, request.arg4)),
        Syscall::GetRandom => unsafe {
            let len = request.arg2.min(256);
            if len == 0 { return SyscallResult::ok(0); }
            if let Err(e) = validate_user_room(request.arg1, len) { return SyscallResult::err(e); }
            let buf = user_bytes_mut(request.arg1, len as usize);
            if runtime.random_impl(buf) { SyscallResult::ok(len as i64) } else { SyscallResult::err(ENOSYS) }
        }
        Syscall::DnsResolve => unsafe {
            let host_ptr = request.arg1;
            let host_len = request.arg2 as usize;
            if host_len == 0 || host_len > 253 { return SyscallResult::err(EINVAL); }
            if let Err(e) = validate_user_range(host_ptr, host_len as u64) { return SyscallResult::err(e); }
            let hostname = user_bytes(host_ptr, host_len);
            let r = runtime.dns_resolve_impl(hostname);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::Account => {
            if request.arg3 > 4096 { return SyscallResult::err(EINVAL); }
            if let Err(e) = validate_user_range(request.arg2, request.arg3) { return SyscallResult::err(e); }
            let text = unsafe { user_bytes(request.arg2, request.arg3 as usize) };
            let r = core::str::from_utf8(text).map_or(EINVAL, |t| runtime.account_impl(request.arg1, t));
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::GuiClipboardSet => unsafe {
            let (ptr, len) = (request.arg1, request.arg2 as usize);
            if len > 1 << 20 { return SyscallResult::err(EINVAL); }
            let data: &[u8] = if len == 0 { &[] } else {
                if let Err(e) = validate_user_range(ptr, len as u64) { return SyscallResult::err(e); }
                user_bytes(ptr, len)
            };
            let r = runtime.clipboard_set_impl(data);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::GuiClipboardGet => unsafe {
            let (ptr, cap) = (request.arg1, request.arg2 as usize);
            if cap > 1 << 20 { return SyscallResult::err(EINVAL); }
            let out: &mut [u8] = if cap == 0 { &mut [] } else {
                if let Err(e) = validate_user_room(ptr, cap as u64) { return SyscallResult::err(e); }
                user_bytes_mut(ptr, cap)
            };
            let r = runtime.clipboard_get_impl(out);
            if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
        }
        Syscall::Invalid       => SyscallResult::err(ENOSYS),
    }
}

// ── Individual syscall implementations ────────────────────────────────────

unsafe fn sys_open<R: SyscallRuntime>(
    runtime: &mut R, path_ptr: u64, flags: u64, _mode: u64,
) -> SyscallResult {
    // Always Linux ABI: open(path_ptr, flags[, mode]) — path is NUL-terminated.
    let path_len = unsafe { strnlen_user(path_ptr, 4096) };
    if path_len == 0 { return SyscallResult::err(EINVAL); }
    if let Err(code) = validate_user_range(path_ptr, path_len) {
        return SyscallResult::err(code);
    }
    let path = unsafe { user_bytes(path_ptr, path_len as usize) };
    let result = runtime.fs_open(path, flags as u32);
    if result < 0 { SyscallResult::err(result) } else { SyscallResult::ok(result) }
}

fn sys_close<R: SyscallRuntime>(runtime: &mut R, fd: i32) -> SyscallResult {
    let result = runtime.fs_close(fd);
    if result < 0 { SyscallResult::err(result) } else { SyscallResult::ok(result) }
}

unsafe fn sys_read<R: SyscallRuntime>(
    runtime: &mut R, fd: i32, buf_ptr: u64, count: u64,
) -> SyscallResult {
    if count == 0 { return SyscallResult::ok(0); }
    if let Err(code) = validate_user_room(buf_ptr, count) {
        return SyscallResult::err(code);
    }
    let buf = unsafe { user_bytes_mut(buf_ptr, count as usize) };
    if fd == 0 {
        // Try FD-table first (supports dup2-redirected stdin from a pipe).
        // fs_read returns fs::EBADF (-9) when fd=0 has no FdTable entry.
        let r = runtime.fs_read(fd, buf);
        if r != EBADF && r != crate::kernel::fs::EBADF {
            return if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) };
        }
        // Fallback: stdin ring buffer (one byte per call).
        let r = runtime.get_char();
        if r < 0 { return SyscallResult::err(r); }
        buf[0] = r as u8;
        return SyscallResult::ok(1);
    }
    let result = runtime.fs_read(fd, buf);
    if result < 0 { SyscallResult::err(result) } else { SyscallResult::ok(result) }
}

unsafe fn sys_write<R: SyscallRuntime>(
    runtime: &mut R, fd: i32, buf_ptr: u64, count: u64,
) -> SyscallResult {
    if fd < 0 { return SyscallResult::err(EBADF); }
    if let Err(code) = validate_user_range(buf_ptr, count) {
        return SyscallResult::err(code);
    }
    let buf = unsafe { user_data(buf_ptr, count as usize) };
    if fd == 1 || fd == 2 {
        // Try FD-table first (supports dup2-redirected stdout/stderr to a pipe).
        // write_fd returns fs::EBADF (-9) when fd=1/2 has no FdTable entry.
        let r = runtime.fs_write_file(fd, buf);
        if r != crate::kernel::fs::EBADF {
            return if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) };
        }
        // Fallback: plain console.
        runtime.write_console(buf);
        return SyscallResult::ok(count as i64);
    }
    // fd >= 3 (or fd == 0 which is always EBADF for writes)
    if fd >= 3 {
        let result = runtime.fs_write_file(fd, buf);
        return if result < 0 { SyscallResult::err(result) } else { SyscallResult::ok(result) };
    }
    SyscallResult::err(EBADF)
}

unsafe fn sys_print<R: SyscallRuntime>(
    runtime: &mut R, msg_ptr: u64, len: u64,
) -> SyscallResult {
    if let Err(code) = validate_user_range(msg_ptr, len) {
        return SyscallResult::err(code);
    }
    // The console, unless stdout is something else.
    unsafe { sys_write(runtime, 1, msg_ptr, len) }
}

fn sys_sleep<R: SyscallRuntime>(runtime: &mut R, ms: u64) -> SyscallResult {
    let start = runtime.current_ticks();
    let ticks = ms.saturating_mul(TIMER_HZ) / 1000;
    runtime.sleep_until_tick(start.saturating_add(ticks));
    SyscallResult::ok(0)
}

unsafe fn sys_get_system_info<R: SyscallRuntime>(
    runtime: &mut R, info_ptr: u64,
) -> SyscallResult {
    let mut info = SystemInfo::default();
    runtime.fill_system_info(&mut info);
    match unsafe { write_user_value(info_ptr, info) } {
        Ok(())     => SyscallResult::ok(0),
        Err(code)  => SyscallResult::err(code),
    }
}

unsafe fn sys_exec<R: SyscallRuntime>(
    runtime: &mut R, path_ptr: u64, arg2: u64,
) -> SyscallResult {
    // Linux execve ABI: execve(const char *path, argv, envp). argv/envp are
    // not used here; programs that pass arguments use ExecArgs (405).
    let _ = arg2;
    let path_len = unsafe { strnlen_user(path_ptr, 4096) };
    if path_len == 0 { return SyscallResult::err(EINVAL); }
    if let Err(code) = validate_user_range(path_ptr, path_len) {
        return SyscallResult::err(code);
    }
    let path = unsafe { user_bytes(path_ptr, path_len as usize) };
    let err = runtime.exec_program(path);
    SyscallResult::err(err)
}

/// ExecArgs syscall: like Exec but also receives the arguments, separated by blanks. If
/// there is a NUL among them, each ends with one instead, and may have blanks.
/// arg1=path_ptr, arg2=path_len, arg3=args_ptr, arg4=args_len
unsafe fn sys_exec_args<R: SyscallRuntime>(
    runtime: &mut R,
    path_ptr: u64, path_len: u64,
    args_ptr: u64, args_len: u64,
) -> SyscallResult {
    if let Err(code) = validate_user_range(path_ptr, path_len) {
        return SyscallResult::err(code);
    }
    if path_len == 0 { return SyscallResult::err(EINVAL); }
    let path = unsafe { user_bytes(path_ptr, path_len as usize) };
    let args = if args_len > 0 {
        if let Err(code) = validate_user_range(args_ptr, args_len) {
            return SyscallResult::err(code);
        }
        unsafe { user_bytes(args_ptr, args_len as usize) }
    } else {
        b""
    };
    let err = runtime.exec_program_args(path, args);
    SyscallResult::err(err)
}

unsafe fn sys_pipe<R: SyscallRuntime>(
    runtime: &mut R, read_fd_ptr: u64, write_fd_ptr: u64,
) -> SyscallResult {
    if let Err(code) = validate_user_room(read_fd_ptr, 4) { return SyscallResult::err(code); }
    if let Err(code) = validate_user_room(write_fd_ptr, 4) { return SyscallResult::err(code); }
    let r = runtime.pipe_alloc(read_fd_ptr, write_fd_ptr);
    if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
}

fn sys_fork<R: SyscallRuntime>(runtime: &mut R) -> SyscallResult {
    let r = runtime.fork_child();
    if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
}

fn sys_waitpid<R: SyscallRuntime>(runtime: &mut R, pid: u64) -> SyscallResult {
    // waitpid_impl either returns immediately (child already dead) or
    // diverges via exit_to_kernel (blocks the calling task).
    let r = runtime.waitpid_impl(pid);
    if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
}

fn sys_brk<R: SyscallRuntime>(runtime: &mut R, new_end: u64) -> SyscallResult {
    let r = runtime.brk_program(new_end);
    if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
}

fn sys_kill<R: SyscallRuntime>(runtime: &mut R, pid: u64, signum: u64) -> SyscallResult {
    // arg2 = 0 is treated as SIGKILL for backward compatibility.
    let sig = if signum == 0 { 9 } else { signum };
    let r = runtime.kill_pid_sig(pid, sig as u8);
    if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
}

unsafe fn sys_readdir<R: SyscallRuntime>(
    runtime: &mut R, path_ptr: u64, path_len: u64, buf_ptr: u64, buf_len: u64,
) -> SyscallResult {
    if let Err(e) = validate_user_range(path_ptr, path_len) { return SyscallResult::err(e); }
    if let Err(e) = validate_user_room(buf_ptr,  buf_len)  { return SyscallResult::err(e); }
    let path = unsafe { user_bytes(path_ptr, path_len as usize) };
    let buf  = unsafe { user_bytes_mut(buf_ptr, buf_len as usize) };
    let r = runtime.readdir_impl(path, buf);
    if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
}

unsafe fn sys_mkdir<R: SyscallRuntime>(
    runtime: &mut R, path_ptr: u64, _mode: u64,
) -> SyscallResult {
    // mkdir(const char *path, mode_t mode)
    let path = match unsafe { user_path(path_ptr) } { Ok(p) => p, Err(e) => return SyscallResult::err(e) };
    result(runtime.mkdir_impl(path))
}

unsafe fn sys_chdir<R: SyscallRuntime>(
    runtime: &mut R, path_ptr: u64, _arg2: u64,
) -> SyscallResult {
    // Linux ABI: chdir(path_ptr) — single NUL-terminated argument.
    let path_len = unsafe { strnlen_user(path_ptr, 4096) };
    if path_len == 0 { return SyscallResult::err(EINVAL); }
    if let Err(e) = validate_user_range(path_ptr, path_len) { return SyscallResult::err(e); }
    let path = unsafe { user_bytes(path_ptr, path_len as usize) };
    let r = runtime.chdir_impl(path);
    if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
}

unsafe fn sys_getcwd<R: SyscallRuntime>(
    runtime: &mut R, buf_ptr: u64, buf_len: u64,
) -> SyscallResult {
    if let Err(e) = validate_user_room(buf_ptr, buf_len) { return SyscallResult::err(e); }
    let buf = unsafe { user_bytes_mut(buf_ptr, buf_len as usize) };
    let r = runtime.getcwd_impl(buf);
    if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
}

/// stat(const char *path, struct stat *buf) — fills a 144-byte Linux `struct stat`.
unsafe fn sys_stat<R: SyscallRuntime>(
    runtime: &mut R, path_ptr: u64, stat_buf: u64, _arg3: u64,
) -> SyscallResult {
    let path = match unsafe { user_path(path_ptr) } { Ok(p) => p, Err(e) => return SyscallResult::err(e) };
    if let Err(e) = validate_user_room(stat_buf, STAT_SIZE) { return SyscallResult::err(e); }
    result(runtime.stat_impl(path, stat_buf))
}

/// Size of the Linux x86-64 `struct stat` that stat/lstat/fstat fill in.
const STAT_SIZE: u64 = size_of::<crate::kernel::vfs::LinuxStat>() as u64;

/// Turn a runtime return value (negative = errno) into a SyscallResult.
fn result(r: i64) -> SyscallResult {
    if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
}

/// Read a NUL-terminated path argument from user memory. Every
/// Linux-numbered syscall takes paths this way (OxideOS-only syscalls >= 400
/// may pass explicit lengths). Returns the bytes without the NUL.
unsafe fn user_path<'a>(ptr: u64) -> Result<&'a [u8], i64> {
    let len = unsafe { strnlen_user(ptr, 4096) };
    if len == 0 { return Err(EINVAL); }
    validate_user_range(ptr, len)?;
    Ok(unsafe { user_bytes(ptr, len as usize) })
}

/// Measure length of a NUL-terminated user string (excluding the NUL), up to `max` bytes.
/// Returns 0 if an unmapped page is encountered before the NUL terminator.
unsafe fn strnlen_user(ptr: u64, max: usize) -> u64 {
    use crate::kernel::paging_allocator::is_page_mapped_current;
    let mut i = 0usize;
    let mut checked_page = u64::MAX; // sentinel: no page checked yet
    while i < max {
        let addr = ptr + i as u64;
        let page = addr & !0xFFF_u64;
        if page != checked_page {
            if !unsafe { is_page_mapped_current(addr) } {
                return 0; // unmapped — signal failure to caller
            }
            checked_page = page;
        }
        let b = unsafe { core::ptr::read_unaligned(addr as *const u8) };
        if b == 0 { break; }
        i += 1;
    }
    i as u64
}

/// Getenv: arg1=key_ptr, arg2=key_len, arg3=val_buf_ptr, arg4=val_buf_len
unsafe fn sys_getenv<R: SyscallRuntime>(
    runtime: &mut R, key_ptr: u64, key_len: u64, buf_ptr: u64, buf_len: u64,
) -> SyscallResult {
    if let Err(e) = validate_user_range(key_ptr, key_len) { return SyscallResult::err(e); }
    if let Err(e) = validate_user_room(buf_ptr, buf_len)  { return SyscallResult::err(e); }
    let key = unsafe { user_bytes(key_ptr, key_len as usize) };
    let buf = unsafe { user_bytes_mut(buf_ptr, buf_len as usize) };
    let r = runtime.getenv_impl(key, buf);
    if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
}

/// Setenv: arg1=key_ptr, arg2=key_len, arg3=val_ptr, arg4=val_len
unsafe fn sys_setenv<R: SyscallRuntime>(
    runtime: &mut R, key_ptr: u64, key_len: u64, val_ptr: u64, val_len: u64,
) -> SyscallResult {
    if let Err(e) = validate_user_range(key_ptr, key_len) { return SyscallResult::err(e); }
    let key = unsafe { user_bytes(key_ptr, key_len as usize) };
    let val = if val_len > 0 {
        if let Err(e) = validate_user_range(val_ptr, val_len) { return SyscallResult::err(e); }
        unsafe { user_bytes(val_ptr, val_len as usize) }
    } else {
        &[]
    };
    let r = runtime.setenv_impl(key, val);
    if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
}

fn sys_dup2<R: SyscallRuntime>(runtime: &mut R, old_fd: i32, new_fd: i32) -> SyscallResult {
    let r = runtime.dup2_impl(old_fd, new_fd);
    if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
}

fn sys_msgq_create<R: SyscallRuntime>(runtime: &mut R, id: u32) -> SyscallResult {
    let r = runtime.msgq_create(id);
    if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
}

unsafe fn sys_msgsnd<R: SyscallRuntime>(
    runtime: &mut R, id: u32, type_id: u32, data_ptr: u64, data_len: u64,
) -> SyscallResult {
    if let Err(e) = validate_user_range(data_ptr, data_len) { return SyscallResult::err(e); }
    let data = unsafe { user_data(data_ptr, data_len as usize) };
    let r = runtime.msgsnd(id, type_id, data);
    if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
}

unsafe fn sys_msgrcv<R: SyscallRuntime>(
    runtime: &mut R, id: u32, msg_out_ptr: u64,
) -> SyscallResult {
    if let Err(e) = validate_user_room(msg_out_ptr, size_of::<crate::kernel::ipc::Message>() as u64) {
        return SyscallResult::err(e);
    }
    let r = runtime.msgrcv(id, msg_out_ptr);
    if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
}

fn sys_msgq_destroy<R: SyscallRuntime>(runtime: &mut R, id: u32) -> SyscallResult {
    let r = runtime.msgq_destroy(id);
    if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
}

/// Blocking receive.  Returns ENOSYS if the runtime does not implement it
/// (e.g. test/stub runtimes); real kernel runtime diverges into the scheduler.
unsafe fn sys_msgrcv_wait<R: SyscallRuntime>(
    runtime: &mut R, id: u32, msg_out_ptr: u64,
) -> SyscallResult {
    if let Err(e) = validate_user_room(msg_out_ptr, size_of::<crate::kernel::ipc::Message>() as u64) {
        return SyscallResult::err(e);
    }
    let r = runtime.msgrcv_wait(id, msg_out_ptr);
    // If the call diverged (blocking path), we never reach here.
    if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
}

fn sys_msgq_len<R: SyscallRuntime>(runtime: &mut R, id: u32) -> SyscallResult {
    let r = runtime.msgq_len(id);
    if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
}

// ── GUI syscall helpers ────────────────────────────────────────────────────────

/// GuiCreate: arg1=title_ptr, arg2=title_len, arg3=packed(w,h)
unsafe fn sys_gui_create<R: SyscallRuntime>(
    runtime: &mut R, request: SyscallRequest,
) -> SyscallResult {
    let title_ptr = request.arg1;
    let title_len = request.arg2 as usize;
    let width     = (request.arg3 & 0xFFFF_FFFF) as u32;
    let height    = ((request.arg3 >> 32) & 0xFFFF_FFFF) as u32;

    if let Err(e) = validate_user_range(title_ptr, title_len as u64) {
        return SyscallResult::err(e);
    }
    let title = unsafe { user_bytes(title_ptr, title_len) };
    let pid = runtime.current_pid();
    let r = unsafe { runtime.gui_create_impl(pid, title, width, height) };
    if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
}

/// GuiDrawText: arg1=win_id, arg2=packed(x,y), arg3=color, arg4=text_ptr, arg5=text_len
unsafe fn sys_gui_draw_text<R: SyscallRuntime>(
    runtime: &mut R, request: SyscallRequest,
) -> SyscallResult {
    let win_id   = request.arg1 as u32;
    let x        = (request.arg2 & 0xFFFF) as u32;
    let y        = ((request.arg2 >> 32) & 0xFFFF) as u32;
    let color    = request.arg3 as u32;
    let text_ptr = request.arg4;
    let text_len = request.arg5 as usize;

    if let Err(e) = validate_user_range(text_ptr, text_len as u64) {
        return SyscallResult::err(e);
    }
    let text = unsafe { user_bytes(text_ptr, text_len) };
    let pid = runtime.current_pid();
    let r = unsafe { runtime.gui_draw_text_impl(pid, win_id, x, y, color, text) };
    if r < 0 { SyscallResult::err(r) } else { SyscallResult::ok(r) }
}
