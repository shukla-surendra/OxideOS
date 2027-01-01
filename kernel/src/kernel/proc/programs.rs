//! Built-in user programs embedded as flat binaries.
//!
//! Each binary is a position-independent flat binary assembled by NASM
//! (`nasm -f bin`) and linked at org 0x400000 (USER_CODE_ADDR).
//! They use the `int 0x80` syscall ABI defined in syscall_core.rs.

/// "Hello, World" — prints a greeting and exits.
pub static HELLO: &[u8] =
    include_bytes!("../../../../userspace/bin/hello.bin");

/// Counter — prints the digits 1–9 one per line.
pub static COUNTER: &[u8] =
    include_bytes!("../../../../userspace/bin/counter.bin");

/// Sysinfo — calls GetSystemInfo and prints uptime + memory.
pub static SYSINFO: &[u8] =
    include_bytes!("../../../../userspace/bin/sysinfo.bin");

/// Input — echoes stdin characters, exits on Ctrl+C.
pub static INPUT: &[u8] =
    include_bytes!("../../../../userspace/bin/input.bin");

/// Fib — prints the first 15 Fibonacci numbers.
pub static FIB: &[u8] =
    include_bytes!("../../../../userspace/bin/fib.bin");

/// Primes — prints all primes up to 100.
pub static PRIMES: &[u8] =
    include_bytes!("../../../../userspace/bin/primes.bin");

/// Countdown — counts down from 10 to 1 with 500 ms delays, then "Liftoff!".
pub static COUNTDOWN: &[u8] =
    include_bytes!("../../../../userspace/bin/countdown.bin");

/// Spinner — animates a spinning cursor for ~3 seconds.
pub static SPINNER: &[u8] =
    include_bytes!("../../../../userspace/bin/spinner.bin");

/// Filetest — creates a file, writes to it, reads it back.
pub static FILETEST: &[u8] =
    include_bytes!("../../../../userspace/bin/filetest.bin");

/// Hello Rust — "Hello from Rust on OxideOS!" (compiled from Rust/no_std).
pub static HELLO_RUST: &[u8] =
    include_bytes!("../../../../userspace/bin/hello_rust.elf");

/// sh — minimal userspace shell (fork/exec/waitpid, built-in ls/cat/echo).
pub static SH: &[u8] =
    include_bytes!("../../../../userspace/bin/sh.elf");

// ── Coreutils ────────────────────────────────────────────────────────────────

/// ls — list directory contents.
pub static LS: &[u8] =
    include_bytes!("../../../../userspace/bin/ls.elf");

/// cat — concatenate and print files.
pub static CAT: &[u8] =
    include_bytes!("../../../../userspace/bin/cat.elf");

/// ps — show running processes.
pub static PS: &[u8] =
    include_bytes!("../../../../userspace/bin/ps.elf");

/// cp — copy a file.
pub static CP: &[u8] =
    include_bytes!("../../../../userspace/bin/cp.elf");

/// mkdir — create a directory.
pub static MKDIR: &[u8] =
    include_bytes!("../../../../userspace/bin/mkdir.elf");

/// pwd — print working directory.
pub static PWD: &[u8] =
    include_bytes!("../../../../userspace/bin/pwd.elf");

/// wget — minimal HTTP/1.0 GET client (TCP socket, interactive).
pub static WGET: &[u8] =
    include_bytes!("../../../../userspace/bin/wget.elf");

/// edit — nano-like full-screen text editor (compositor IPC, Ctrl+S/Q).
pub static EDIT: &[u8] =
    include_bytes!("../../../../userspace/bin/edit.elf");

/// nc — minimal netcat: TCP/UDP listen and connect.
pub static NC: &[u8] =
    include_bytes!("../../../../userspace/bin/nc.elf");

/// rm — remove a file.
pub static RM: &[u8] =
    include_bytes!("../../../../userspace/bin/rm.elf");

/// mv — rename/move a file.
pub static MV: &[u8] =
    include_bytes!("../../../../userspace/bin/mv.elf");

/// filemanager — GUI file manager with directory navigation.
pub static FILEMANAGER: &[u8] =
    include_bytes!("../../../../userspace/bin/filemanager.elf");

// ── New coreutils (Phase 10.5) ───────────────────────────────────────────────

/// echo — print arguments.
pub static ECHO: &[u8] =
    include_bytes!("../../../../userspace/bin/echo.elf");

/// grep — filter lines matching a pattern.
pub static GREP: &[u8] =
    include_bytes!("../../../../userspace/bin/grep.elf");

/// wc — word, line, and byte count.
pub static WC: &[u8] =
    include_bytes!("../../../../userspace/bin/wc.elf");

/// head — output first N lines.
pub static HEAD: &[u8] =
    include_bytes!("../../../../userspace/bin/head.elf");

/// tail — output last N lines.
pub static TAIL: &[u8] =
    include_bytes!("../../../../userspace/bin/tail.elf");

/// sort — sort lines.
pub static SORT: &[u8] =
    include_bytes!("../../../../userspace/bin/sort.elf");

/// login — ask for name and password, and start that user's shell.
pub static LOGIN: &[u8] =
    include_bytes!("../../../../userspace/bin/login.elf");

/// passwd — change a password.
pub static PASSWD: &[u8] =
    include_bytes!("../../../../userspace/bin/passwd.elf");

/// The name to log in with, the computer's name, and who and what this is.
pub static USERMOD: &[u8] = include_bytes!("../../../../userspace/bin/usermod.elf");
pub static HOSTNAME: &[u8] = include_bytes!("../../../../userspace/bin/hostname.elf");
pub static WHOAMI: &[u8] = include_bytes!("../../../../userspace/bin/whoami.elf");
pub static UNAME: &[u8] = include_bytes!("../../../../userspace/bin/uname.elf");
pub static DATE: &[u8] = include_bytes!("../../../../userspace/bin/date.elf");
pub static OXFETCH: &[u8] = include_bytes!("../../../../userspace/bin/oxfetch.elf");

/// adduser — add a user.
pub static ADDUSER: &[u8] =
    include_bytes!("../../../../userspace/bin/adduser.elf");

/// deluser — remove a user.
pub static DELUSER: &[u8] =
    include_bytes!("../../../../userspace/bin/deluser.elf");

/// su — become another user.
pub static SU: &[u8] =
    include_bytes!("../../../../userspace/bin/su.elf");

/// calltest — every system call with addresses that are not allowed.
pub static CALLTEST: &[u8] =
    include_bytes!("../../../../userspace/bin/calltest.elf");

/// sleep — pause for N seconds.
pub static SLEEP: &[u8] =
    include_bytes!("../../../../userspace/bin/sleep.elf");

/// kill — send signal to process.
pub static KILL: &[u8] =
    include_bytes!("../../../../userspace/bin/kill.elf");

/// touch — create file if not exists.
pub static TOUCH: &[u8] =
    include_bytes!("../../../../userspace/bin/touch.elf");

/// true — exit 0.
pub static TRUE: &[u8] =
    include_bytes!("../../../../userspace/bin/true.elf");

/// false — exit 1.
pub static FALSE: &[u8] =
    include_bytes!("../../../../userspace/bin/false.elf");

/// forktest — exercises fork() copy-on-write semantics.
pub static FORKTEST: &[u8] =
    include_bytes!("../../../../userspace/bin/forktest.elf");

/// hello_c — "Hello from C on OxideOS!" compiled from C with gcc (Linux syscall ABI).
pub static HELLO_C: &[u8] =
    include_bytes!("../../../../userspace/bin/hello_c.elf");

/// install — interactive disk installer; writes OxideOS to the secondary ATA disk.
pub static INSTALL: &[u8] =
    include_bytes!("../../../../userspace/bin/install.elf");

/// hello_musl — "Hello from musl libc!" compiled with musl-gcc -static.
pub static HELLO_MUSL: &[u8] =
    include_bytes!("../../../../userspace/bin/hello_musl.elf");

/// musl_test — tests malloc/free, envp, clock_gettime, getcwd via musl libc.
pub static MUSL_TEST: &[u8] =
    include_bytes!("../../../../userspace/bin/musl_test.elf");

/// threadtest — exercises pthreads: clone, futex, thread exit.
pub static THREADTEST: &[u8] =
    include_bytes!("../../../../userspace/bin/threadtest.elf");

/// ipctest — exercises Unix sockets, epoll, eventfd, timerfd and shared memory.
pub static IPCTEST: &[u8] =
    include_bytes!("../../../../userspace/bin/ipctest.elf");

/// disktest — tests the disk's file system: links, directories, big files.
pub static DISKTEST: &[u8] =
    include_bytes!("../../../../userspace/bin/disktest.elf");

/// signaltest — tests signals: handlers, masks, interrupted calls, crashes.
pub static SIGNALTEST: &[u8] =
    include_bytes!("../../../../userspace/bin/signaltest.elf");

/// nettest — tests the network inside this machine.
pub static NETTEST: &[u8] =
    include_bytes!("../../../../userspace/bin/nettest.elf");

/// coretest — tests what goes on at the same time on several processor cores.
pub static CORETEST: &[u8] =
    include_bytes!("../../../../userspace/bin/coretest.elf");

/// ptytest — tests pseudo-terminals, and the shell in one.
pub static PTYTEST: &[u8] =
    include_bytes!("../../../../userspace/bin/ptytest.elf");

/// vmtest — tests memory management, and other things that large programs need.
pub static VMTEST: &[u8] =
    include_bytes!("../../../../userspace/bin/vmtest.elf");

/// pkg — installs programs from Alpine package repositories.
pub static PKG: &[u8] =
    include_bytes!("../../../../userspace/bin/pkg.elf");

/// oci — gets container images and runs them.
pub static OCI: &[u8] =
    include_bytes!("../../../../userspace/bin/oci.elf");

/// cloud — sets up a server on EC2 at boot.
pub static CLOUD: &[u8] =
    include_bytes!("../../../../userspace/bin/cloud.elf");

/// wayland — shows the windows of graphical Linux programs.
pub static WAYLAND: &[u8] =
    include_bytes!("../../../../userspace/bin/wayland.elf");

/// waylandtest — a small client of it, for tools/test-wayland.py.
pub static WAYLANDTEST: &[u8] =
    include_bytes!("../../../../userspace/bin/waylandtest.elf");

/// sharedtest — exercises shared libraries: dynamic linking and dlopen.
pub static SHAREDTEST: &[u8] =
    include_bytes!("../../../../userspace/bin/sharedtest.elf");

/// musl's C library, which is also its dynamic linker. Copied from the
/// toolchain that builds the C programs.
pub static MUSL_LIBC: &[u8] =
    include_bytes!("../../../../userspace/bin/musl-libc.so");

/// lua — Lua 5.4.7 interpreter compiled with musl-gcc -static (optional).
#[cfg(has_lua)]
pub static LUA: &[u8] =
    include_bytes!("../../../../userspace/bin/lua.elf");

/// busybox — BusyBox 1.36.1 compiled with musl-gcc -static (optional).
#[cfg(has_busybox)]
pub static BUSYBOX: &[u8] =
    include_bytes!("../../../../userspace/bin/busybox.elf");

/// bash — GNU Bash 5.2 compiled with musl-gcc -static (optional).
#[cfg(has_bash)]
pub static BASH: &[u8] =
    include_bytes!("../../../../userspace/bin/bash.elf");

/// sysmon — GUI system monitor showing memory, uptime, and process count.
pub static SYSMON: &[u8] =
    include_bytes!("../../../../userspace/bin/sysmon.elf");

/// browser — text web browser (HTTP + HTTPS/TLS 1.3) with link navigation.
pub static BROWSER: &[u8] =
    include_bytes!("../../../../userspace/bin/browser.elf");

/// netsurf — the NetSurf web browser: CSS, pictures, basic JavaScript
/// (optional; built by userspace/netsurf/build.sh).
#[cfg(has_netsurf)]
pub static NETSURF: &[u8] =
    include_bytes!("../../../../userspace/bin/netsurf.elf");

/// photos — shows pictures, and makes the small ones in Files and the screenshots (GUI).
pub static PHOTOS: &[u8] =
    include_bytes!("../../../../userspace/bin/photos.elf");

/// calculator — four-function desktop calculator (GUI).
pub static CALCULATOR: &[u8] =
    include_bytes!("../../../../userspace/bin/calculator.elf");

/// The dynamic linker at `path`, if the kernel brings it.
pub fn linker(path: &str) -> Option<&'static [u8]> { (path == "/lib/ld-musl-x86_64.so.1").then_some(MUSL_LIBC) }

/// Look up a built-in program by name.
pub fn find(name: &str) -> Option<&'static [u8]> {
    match name {
        "hello"     => Some(HELLO),
        "counter"   => Some(COUNTER),
        "sysinfo"   => Some(SYSINFO),
        "input"     => Some(INPUT),
        "fib"       => Some(FIB),
        "primes"    => Some(PRIMES),
        "countdown" => Some(COUNTDOWN),
        "spinner"   => Some(SPINNER),
        "filetest"  => Some(FILETEST),
        "hello_rust" => Some(HELLO_RUST),
        "sh"        => Some(SH),
        "ls"        => Some(LS),
        "cat"       => Some(CAT),
        "ps"        => Some(PS),
        "cp"        => Some(CP),
        "mkdir"     => Some(MKDIR),
        "pwd"       => Some(PWD),
        "wget"      => Some(WGET),
        "edit"      => Some(EDIT),
        "nc"        => Some(NC),
        "rm"          => Some(RM),
        "mv"          => Some(MV),
        "filemanager" => Some(FILEMANAGER),
        "echo"  => Some(ECHO),
        "grep"  => Some(GREP),
        "wc"    => Some(WC),
        "head"  => Some(HEAD),
        "tail"  => Some(TAIL),
        "sort"  => Some(SORT),
        "sleep" => Some(SLEEP),
        "login" => Some(LOGIN),
        "passwd" => Some(PASSWD),
        "adduser" => Some(ADDUSER),
        "usermod" => Some(USERMOD),
        "hostname" => Some(HOSTNAME),
        "whoami" => Some(WHOAMI),
        "uname" => Some(UNAME),
        "date" => Some(DATE),
        "oxfetch" => Some(OXFETCH),
        "deluser" => Some(DELUSER),
        "su" => Some(SU),
        "calltest" => Some(CALLTEST),
        "kill"  => Some(KILL),
        "touch" => Some(TOUCH),
        "true"    => Some(TRUE),
        "false"   => Some(FALSE),
        "forktest" => Some(FORKTEST),
        "hello_c" => Some(HELLO_C),
        "install"    => Some(INSTALL),
        "hello_musl" => Some(HELLO_MUSL),
        "musl_test"  => Some(MUSL_TEST),
        "threadtest" => Some(THREADTEST),
        "sharedtest" => Some(SHAREDTEST),
        "ipctest"    => Some(IPCTEST),
        "disktest"   => Some(DISKTEST),
        "signaltest" => Some(SIGNALTEST),
        "nettest" => Some(NETTEST),
        "ptytest" => Some(PTYTEST),
        "coretest" => Some(CORETEST),
        "vmtest"     => Some(VMTEST),
        "pkg"        => Some(PKG),
        "oci"        => Some(OCI),
        "cloud"      => Some(CLOUD),
        "wayland"    => Some(WAYLAND),
        "waylandtest" => Some(WAYLANDTEST),
        #[cfg(has_lua)]
        "lua"        => Some(LUA),
        #[cfg(has_busybox)]
        "busybox"    => Some(BUSYBOX),
        #[cfg(has_bash)]
        "bash"       => Some(BASH),
        "sysmon"     => Some(SYSMON),
        #[cfg(has_netsurf)]
        "browser" | "netsurf" => Some(NETSURF),
        #[cfg(not(has_netsurf))]
        "browser"    => Some(BROWSER),
        "textbrowser" => Some(BROWSER),
        "calculator" => Some(CALCULATOR),
        "photos"     => Some(PHOTOS),
        _            => None,
    }
}

/// List of available program names (shown by `run` with no arguments).
pub const NAMES: &[&str] = &[
    "hello", "counter", "sysinfo", "input",
    "fib", "primes", "countdown", "spinner", "filetest",
    "hello_rust", "sh",
    "ls", "cat", "ps", "cp", "mkdir", "pwd", "wget", "edit", "nc", "rm", "mv",
    "filemanager",
    "echo", "grep", "wc", "head", "tail", "sort", "sleep", "kill", "touch",
    "login", "passwd", "adduser", "deluser", "su", "calltest",
    "usermod", "hostname", "whoami", "uname", "date", "oxfetch",
    "true", "false", "forktest",
    "hello_c",
    "install",
    "hello_musl",
    "musl_test",
    "threadtest",
    "sharedtest",
    "ipctest",
    "disktest",
    "signaltest",
    "nettest",
    "ptytest",
    "coretest",
    "vmtest",
    "pkg",
    "oci",
    "cloud",
    "wayland",
    "waylandtest",
    "lua",
    "busybox",
    "bash",
    "sysmon",
    "browser",
    "textbrowser",
    "calculator",
    "photos",
];
