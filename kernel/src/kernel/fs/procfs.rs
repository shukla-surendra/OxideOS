//! `/proc`: what the system says about itself.
//!
//! - Files about the whole system are in RamFS. `populate` makes them at boot, and
//!   `refresh` writes those that change again whenever one is opened.
//! - What there is about each program (`/proc/PID`, `/proc/self`), and `stat` and
//!   `loadavg`, is not kept anywhere: `node` makes it when somebody asks.

extern crate alloc;
use alloc::{format, string::String, vec::Vec};
use core::fmt::Write;

use crate::kernel::proc::{container, ids, limits, mmap::Backing};
use crate::kernel::scheduler::{self, Pid, Task, TaskState, NSIG, SCHED};
use crate::kernel::smp::{self, current_proc};
use crate::kernel::fs::ramfs::FdBackend;

// ── tiny write-to-vec helpers ─────────────────────────────────────────────────

fn push_str(v: &mut Vec<u8>, s: &str) {
    v.extend_from_slice(s.as_bytes());
}

fn push_u64(v: &mut Vec<u8>, mut n: u64) {
    if n == 0 { v.push(b'0'); return; }
    let mut buf = [0u8; 20];
    let mut i = 20usize;
    while n > 0 { i -= 1; buf[i] = b'0' + (n % 10) as u8; n /= 10; }
    v.extend_from_slice(&buf[i..]);
}

// ── populate (called once at boot) ───────────────────────────────────────────

pub fn populate() {
    unsafe { BEGAN = (crate::kernel::cpu::cycles(), crate::kernel::timer::get_ticks()); }
    let Some(fs) = (unsafe { crate::kernel::fs::ramfs::RAMFS.get() }) else { return };

    let _ = fs.create_dir("/proc");

    // /proc/version — sourced from the central version module
    let _ = fs.write_file(
        "/proc/version",
        crate::version::PROC_VERSION.as_bytes(),
    );

    let _ = fs.write_file("/proc/cpuinfo", cpuinfo().as_bytes());

    // The programs in the kernel, for the shell: it completes their names.
    let _ = fs.write_file("/proc/programs", crate::kernel::programs::NAMES.join("\n").as_bytes());

    let _ = fs.create_dir("/proc/net");
    let _ = fs.write_file("/proc/net/pnp", b"\n");
    let _ = fs.write_file("/proc/net/hosts", b"\n");

    // placeholder content for the dynamic files (will be refreshed on open)
    let _ = fs.write_file("/proc/uptime",  b"0.00 0.00\n");
    let _ = fs.write_file("/proc/meminfo", b"MemTotal: 0 kB\n");
    // Who files of unknown users belong to. bwrap reads these before it finds out
    // that there are no namespaces.
    let _ = fs.create_dir("/proc/sys");
    let _ = fs.create_dir("/proc/sys/kernel");
    let _ = fs.write_file("/proc/sys/kernel/overflowuid", b"65534\n");
    let _ = fs.write_file("/proc/sys/kernel/overflowgid", b"65534\n");
    let _ = fs.write_file("/proc/sys/kernel/randomize_va_space", b"2\n");
}

/// The processors in `/sys`, where programs count them. To be called when all have begun.
pub fn cores() {
    let Some(fs) = (unsafe { crate::kernel::fs::ramfs::RAMFS.get() }) else { return };
    for dir in ["/sys", "/sys/devices", "/sys/devices/system", "/sys/devices/system/cpu"] { let _ = fs.create_dir(dir); }
    let many = crate::kernel::smp::count();
    for i in 0..many { let _ = fs.create_dir(&format!("/sys/devices/system/cpu/cpu{i}")); }
    for name in ["online", "possible", "present"] { let _ = fs.write_file(&format!("/sys/devices/system/cpu/{name}"), format!("0-{}\n", many - 1).as_bytes()); }
}

/// The processor's own name for itself.
pub fn processor() -> String {
    #[cfg(target_arch = "x86_64")]
    {
        use core::arch::x86_64::__cpuid;
        if __cpuid(0x8000_0000).eax >= 0x8000_0004 {
            let mut name = Vec::new();
            for leaf in 0x8000_0002..=0x8000_0004u32 {
                let r = __cpuid(leaf);
                for part in [r.eax, r.ebx, r.ecx, r.edx] { name.extend_from_slice(&part.to_le_bytes()); }
            }
            let name = String::from_utf8_lossy(&name);
            let name = name.trim_matches(|c: char| c == '\0' || c == ' ');
            if !name.is_empty() { return String::from(name); }
        }
    }
    String::from(if cfg!(target_arch = "x86_64") { "64-bit x86" } else { "64-bit ARM" })
}

fn cpuinfo() -> String {
    let name = processor();
    (0..smp::count()).map(|i| if cfg!(target_arch = "aarch64") {
        format!("processor\t: {i}\nmodel name\t: {name}\narch\t\t: aarch64\n\n")
    } else {
        format!("processor\t: {i}\nvendor_id\t: GenuineIntel\ncpu family\t: 6\nmodel name\t: {name}\narch\t\t: x86_64\n\n")
    }).collect()
}

// ── refresh (called on every vfs_open for /proc/* dynamic files) ─────────────

pub fn refresh(path: &str) {
    match path {
        "/proc/uptime"  => refresh_uptime(),
        "/proc/meminfo" => refresh_meminfo(),
        "/proc/cpuinfo" => write_proc_file(path, cpuinfo().as_bytes()),
        "/proc/net/pnp" => refresh_name_server(),
        "/proc/net/hosts" => write_proc_file(path, crate::kernel::proc::container::hosts().as_bytes()),
        _ => {}
    }
}

/// What DHCP said about name servers, in the form of `/etc/resolv.conf`, which
/// is a link to this (Linux has the file for the same purpose).
fn refresh_name_server() {
    let [a, b, c, d] = crate::kernel::net::stack::get_dns();
    write_proc_file("/proc/net/pnp", alloc::format!("nameserver {a}.{b}.{c}.{d}\n").as_bytes());
}

fn refresh_uptime() {
    let ticks  = unsafe { crate::kernel::timer::get_ticks() };
    let secs   = ticks / 100;
    let idle   = busy(ticks).map(|b| ticks - b).sum::<u64>();
    write_proc_file("/proc/uptime", format!("{secs}.{:02} {}.{:02}\n", ticks % 100, idle / 100, idle % 100).as_bytes());
}

fn refresh_meminfo() {
    let (total, free) = crate::kernel::proc::limits::seen();
    let (total_kb, free_kb) = (total / 1024, free / 1024);
    let used_kb = total_kb - free_kb;

    let mut buf: Vec<u8> = Vec::new();
    push_str(&mut buf, "MemTotal:     "); push_u64(&mut buf, total_kb); push_str(&mut buf, " kB\n");
    push_str(&mut buf, "MemFree:      "); push_u64(&mut buf, free_kb);  push_str(&mut buf, " kB\n");
    push_str(&mut buf, "MemAvailable: "); push_u64(&mut buf, free_kb);  push_str(&mut buf, " kB\n");
    // What there is none of. Programs such as cmake look for these lines.
    push_str(&mut buf, "Buffers:      0 kB\nCached:       0 kB\nSwapCached:   0 kB\nSwapTotal:    0 kB\nSwapFree:     0 kB\n");
    push_str(&mut buf, "MemUsed:      "); push_u64(&mut buf, used_kb);  push_str(&mut buf, " kB\n");

    write_proc_file("/proc/meminfo", &buf);
}

fn write_proc_file(path: &str, data: &[u8]) {
    let Some(fs) = (unsafe { crate::kernel::fs::ramfs::RAMFS.get() }) else { return };
    if let Some(idx) = fs.resolve(path) {
        fs.inodes[idx].data.clear();
        fs.inodes[idx].data.extend_from_slice(data);
    }
}

// ── Programs ─────────────────────────────────────────────────────────────────

/// Something that is made when it is asked for.
pub enum Node { File(String), Link(String), Dir(Vec<u8>) }

/// Whether `node` answers for this path, rather than RamFS.
pub fn is_made(path: &str) -> bool {
    path.strip_prefix("/proc/").is_some_and(|p| {
        let first = p.split('/').next().unwrap_or("");
        matches!(first, "self" | "stat" | "loadavg" | "mounts") || first.bytes().all(|b| b.is_ascii_digit()) && !first.is_empty()
    })
}

fn task(slot: usize) -> &'static Task { unsafe { &(*(&raw const SCHED)).tasks[slot] } }

/// Slots of the processes that the running one may know of.
fn processes() -> impl Iterator<Item = usize> {
    scheduler::slots().filter(|&i| {
        let t = task(i);
        // One that ended, and that nobody will ask about any more, is only an unused slot.
        t.leader == i && t.state != TaskState::Empty && !(ended(t) && t.parent_pid == 0) && container::sees(t.pid)
    })
}

/// What is at `path`. A directory is a line for each name, those of directories with a `/`.
pub fn node(path: &str) -> Option<Node> {
    let mut parts = path.strip_prefix("/proc/")?.trim_end_matches('/').splitn(3, '/');
    let slot = match parts.next()? {
        "stat" => return Some(Node::File(system_stat())),
        "loadavg" => return Some(Node::File(load())),
        "mounts" => return Some(Node::File(mounts())),
        "self" => unsafe { current_proc() },
        pid => { let pid = pid.parse::<Pid>().ok()?; processes().find(|&i| task(i).pid == pid)? }
    };
    let t = task(slot);
    let (name, below) = (parts.next(), parts.next());
    // Where its files are is only for the same user, and for those who may do everything.
    let mine = ids::is_owner() || ids::current().user[0] == t.ids.user[0] && ids::current().user[1] == t.ids.user[1];
    Some(match (name, below) {
        (None, None) => Node::Dir(b"cmdline\ncomm\ncwd\nexe\nfd/\nmaps\nmounts\nstat\nstatm\nstatus\ntask/\n".to_vec()),
        (Some("cmdline"), None) => Node::File(if ended(t) { String::new() } else { String::from_utf8_lossy(&t.args).into_owned() }),
        (Some("comm"), None) => Node::File(format!("{}\n", t.name_str())),
        (Some("stat"), None) => Node::File(stat(slot)),
        (Some("statm"), None) => {
            let (all, used) = memory(slot);
            Node::File(format!("{} {} 0 0 0 {} 0\n", all / 4096, used / 4096, all / 4096))
        }
        (Some("status"), None) => Node::File(status(slot)),
        (Some("task"), None) => {
            let mut list = String::new();
            for i in threads_of(slot) { let _ = writeln!(list, "{}/", task(i).pid); }
            Node::Dir(list.into_bytes())
        }
        (Some("task"), Some(below)) => {
            let (thread, name) = below.split_once('/').unwrap_or((below, ""));
            let thread = thread.parse::<Pid>().ok().and_then(|pid| threads_of(slot).find(|&i| task(i).pid == pid))?;
            match name {
                "" => Node::Dir(b"comm\nstat\nstatus\n".to_vec()),
                "comm" => Node::File(format!("{}\n", task(thread).name_str())),
                "stat" => Node::File(stat(thread)),
                "status" => Node::File(status(thread)),
                _ => return None,
            }
        }
        (Some("mounts"), None) => Node::File(mounts()),
        _ if !mine || ended(t) => return None,
        (Some("maps"), None) => Node::File(maps(slot)),
        (Some("exe"), None) => Node::Link(seen(t.exe())),
        (Some("cwd"), None) => Node::Link(seen(&t.cwd[..t.cwd_len])),
        (Some("fd"), None) => {
            let mut list = String::new();
            for (fd, _) in t.fd_table.entries.iter().enumerate().filter(|(_, e)| e.is_some()) { let _ = writeln!(list, "{fd}"); }
            Node::Dir(list.into_bytes())
        }
        (Some("fd"), Some(fd)) => Node::Link(open_file(t, fd.parse().ok()?)?),
        _ => return None,
    })
}

/// What else is in `/proc`, besides what is in RamFS.
pub fn made_names() -> Vec<u8> {
    let mut names = String::from("loadavg\nmounts\nself/\nstat\n");
    for i in processes() { let _ = writeln!(names, "{}/", task(i).pid); }
    names.into_bytes()
}

/// The user and group of the process that `path` tells of.
pub fn owner(path: &str) -> Option<(u32, u32)> {
    let slot = match path.strip_prefix("/proc/")?.split('/').next()? {
        "self" => unsafe { current_proc() },
        "stat" | "loadavg" | "mounts" => return Some((0, 0)),
        pid => { let pid = pid.parse::<Pid>().ok()?; processes().find(|&i| task(i).pid == pid)? }
    };
    Some((task(slot).ids.user[1], task(slot).ids.group[1]))
}

/// Where a link in `/proc` leads that stands for a file: the program or the directory
/// of a process, as that is outside of containers.
pub fn target(path: &str) -> Option<String> {
    if !path.starts_with("/proc/") || !path.ends_with("/exe") && !path.ends_with("/cwd") { return None; }
    match node(path)? { Node::Link(to) => Some(to), _ => None }
}

fn ended(t: &Task) -> bool { matches!(t.state, TaskState::Dead(_)) }
fn seen(path: &[u8]) -> String { String::from_utf8_lossy(&container::seen(path)).into_owned() }

/// What a descriptor stands for, if that has a name.
fn open_file(t: &Task, fd: usize) -> Option<String> {
    use crate::kernel::kobj;
    let e = t.fd_table.entries.get(fd)?.as_ref()?;
    Some(match e.backend {
        FdBackend::Dir => seen(e.dir_path().as_bytes()),
        FdBackend::DevNull => "/dev/null".into(),
        FdBackend::DevZero => "/dev/zero".into(),
        FdBackend::DevRandom => "/dev/urandom".into(),
        FdBackend::DevTty => "/dev/tty".into(),
        FdBackend::Pipe => format!("pipe:[{}]", e.raw_fd),
        FdBackend::Object => match kobj::pty(e.raw_fd) {
            Some((_, true)) => "/dev/ptmx".into(),
            Some((n, false)) => format!("/dev/pts/{n}"),
            None if kobj::is_socket(e.raw_fd) => format!("socket:[{}]", e.raw_fd),
            None => return None,
        },
        _ => return None,
    })
}

/// The letter for what a process does, by all its threads.
fn state(slot: usize) -> (char, &'static str) {
    if ended(task(slot)) { return ('Z', "zombie"); }
    if scheduler::is_stopped(slot) { return ('T', "stopped"); }
    let runs = scheduler::slots().any(|i| (i == slot || task(i).leader == slot) && matches!(task(i).state, TaskState::Ready | TaskState::Running));
    if runs { ('R', "running") } else { ('S', "sleeping") }
}

/// Slots of the threads of a process, the first one always being there.
fn threads_of(slot: usize) -> impl Iterator<Item = usize> {
    scheduler::slots().filter(move |&i| i == slot || task(i).leader == slot && !matches!(task(i).state, TaskState::Empty | TaskState::Dead(_) | TaskState::ThreadDone(_)))
}

/// Bytes of addresses that a process has, and bytes of memory.
fn memory(slot: usize) -> (u64, u64) {
    let used = limits::size(slot);
    let given: u64 = task(slot).mmap.regions().iter().map(|r| r.end - r.start).sum();
    (given.max(used), used)
}

/// Signals that it ignores, and those it handles.
fn handled(t: &Task) -> (u64, u64) {
    (1..NSIG).fold((0, 0), |(ignored, caught), n| match t.signal_actions[n].handler {
        0 => (ignored, caught),
        1 => (ignored | 1 << (n - 1), caught),
        _ => (ignored, caught | 1 << (n - 1)),
    })
}

/// For a process or, in `task`, one of its threads.
fn stat(slot: usize) -> String {
    let t = task(slot);
    let process = task(t.leader);
    let terminal = crate::kernel::pty::of_session(process.sid).map_or(0, |n| 136 << 8 | n);
    let ((all, used), (ignored, caught)) = (memory(t.leader), handled(process));
    // Of 52 numbers those that this system has; `man proc_pid_stat` names them all.
    format!("{} ({}) {} {} {} {} {terminal} -1 0 0 0 0 0 {} 0 0 0 20 0 {} 0 {} {all} {} 18446744073709551615 0 0 0 0 0 {} {} {ignored} {caught} 0 0 0 17 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n",
        t.pid, t.name_str(), state(slot).0, process.parent_pid, process.pgid, process.sid, in_ticks(t.cycles), threads_of(t.leader).count(),
        t.began, used / 4096, t.pending_signals, t.signal_mask)
}

fn status(slot: usize) -> String {
    let t = task(slot);
    let process = task(t.leader);
    let (letter, word) = state(slot);
    let ((all, used), (ignored, caught)) = (memory(t.leader), handled(process));
    let (u, g) = (process.ids.user, process.ids.group);
    let mut s = format!("Name:\t{}\nUmask:\t{:04o}\nState:\t{letter} ({word})\nTgid:\t{}\nNgid:\t0\nPid:\t{}\nPPid:\t{}\nTracerPid:\t0\n",
        t.name_str(), process.umask, process.pid, t.pid, process.parent_pid);
    let _ = write!(s, "Uid:\t{}\t{}\t{}\t{}\nGid:\t{}\t{}\t{}\t{}\nFDSize:\t{}\n", u[0], u[1], u[2], u[1], g[0], g[1], g[2], g[1], process.fd_table.entries.len());
    if !ended(t) { let _ = write!(s, "VmSize:\t{:8} kB\nVmRSS:\t{:8} kB\n", all / 1024, used / 1024); }
    let _ = write!(s, "Threads:\t{}\nSigPnd:\t{:016x}\nSigBlk:\t{:016x}\nSigIgn:\t{ignored:016x}\nSigCgt:\t{caught:016x}\nCpus_allowed:\t1\nCpus_allowed_list:\t0\n",
        threads_of(t.leader).count(), t.pending_signals, t.signal_mask);
    s
}

fn maps(slot: usize) -> String {
    let t = task(slot);
    let mut s = String::new();
    // A program that isn't position-independent, and its heap, are not in the table.
    for (start, end, [write, execute]) in unsafe { crate::kernel::paging_allocator::ranges(t.cr3, 0, crate::kernel::proc::mmap::BASE) } {
        let name = if execute { seen(t.exe()) } else { String::new() };
        let _ = writeln!(s, "{start:08x}-{end:08x} r{}{}p 00000000 00:00 0 {name}", if write { 'w' } else { '-' }, if execute { 'x' } else { '-' });
    }
    for r in t.mmap.regions() {
        let (page, shared) = match r.backing { Backing::Anonymous => (0, false), Backing::File { page, shared, .. } | Backing::Memory { page, shared, .. } => (page, shared) };
        let yes = |on: bool, c: char| if on { c } else { '-' };
        let _ = writeln!(s, "{:08x}-{:08x} {}{}{}{} {:08x} 00:00 0 {}", r.start, r.end, yes(r.access.any, 'r'), yes(r.access.write, 'w'), yes(r.access.execute, 'x'),
            if shared { 's' } else { 'p' }, page * 4096, if r.end == t.mmap.stack_end { "[stack]" } else if r.start == t.mmap.sigpage { "[sigpage]" } else { "" });
    }
    s
}

// ── The processor ────────────────────────────────────────────────────────────

/// The counter of cycles and that of ticks at the start.
static mut BEGAN: (u64, u64) = (0, 0);
/// The mean number of programs that wanted to run in the last 1, 5 and 15 minutes, in 1/2048.
static mut LOAD: [u64; 3] = [0; 3];
static mut NEXT_LOAD: u64 = 0;

/// Cycles as hundredths of a second, which Linux counts in, too.
pub fn in_ticks(cycles: u64) -> u64 {
    let (cycles_then, ticks_then) = unsafe { BEGAN };
    let gone = crate::kernel::cpu::cycles().wrapping_sub(cycles_then).max(1);
    let ticks = unsafe { crate::kernel::timer::get_ticks() }.saturating_sub(ticks_then);
    (cycles as u128 * ticks as u128 / gone as u128) as u64
}

/// Called often; every five seconds it counts who wants to run.
pub fn count_load(now: u64) {
    unsafe {
        if now < NEXT_LOAD { return; }
        // After a long pause of the machine, one look has to do for all that were missed.
        let missed = if NEXT_LOAD == 0 { 1 } else { (1 + (now - NEXT_LOAD) / 500).min(1000) };
        NEXT_LOAD = now + 500;
        let running = 2048 * scheduler::slots().filter(|&i| matches!(task(i).state, TaskState::Ready | TaskState::Running)).count() as u64;
        // e^(-5/60), e^(-5/300) and e^(-5/900)
        for (load, keep) in (*(&raw mut LOAD)).iter_mut().zip([1884, 2014, 2037]) {
            for _ in 0..missed { *load = (*load * keep + running * (2048 - keep)) / 2048; }
        }
    }
}

/// The same for `sysinfo`, which has it in 1/65536, and the number of processes.
pub fn load_and_count() -> ([u64; 3], usize) { (unsafe { LOAD }.map(|l| l * 32), processes().count()) }

fn load() -> String {
    let mut s = String::new();
    for l in unsafe { LOAD } { let _ = write!(s, "{}.{:02} ", l / 2048, l % 2048 * 100 / 2048); }
    let all = processes().count();
    let running = processes().filter(|&i| state(i).0 == 'R').count();
    let _ = writeln!(s, "{running}/{all} {}", task(unsafe { current_proc() }).pid);
    s
}

/// How many of the `ticks` since the start programs were running, on each core.
fn busy(ticks: u64) -> impl Iterator<Item = u64> { smp::cycles().map(move |c| in_ticks(c).min(ticks)) }

/// What is mounted where. A container sees its own folders, not where they really are.
fn mounts() -> String {
    let mut s = String::new();
    if container::current().is_some() || crate::kernel::fs::rootfs::on_ext2("/") {
        s.push_str("/dev/root / ext2 rw 0 0\n");
    } else {
        s.push_str("ramfs / ramfs rw 0 0\n");
        if crate::kernel::ext2::is_ready() { s.push_str("/dev/root /ext2 ext2 rw 0 0\n"); }
    }
    if container::current().is_none() && crate::kernel::ata::is_present() { s.push_str("/dev/disk /disk vfat rw 0 0\n"); }
    s.push_str("proc /proc proc rw 0 0\ndevtmpfs /dev devtmpfs rw 0 0\ntmpfs /dev/shm tmpfs rw 0 0\n");
    s
}

fn system_stat() -> String {
    let ticks = unsafe { crate::kernel::timer::get_ticks() };
    let mut lines = String::new();
    let mut total = (0, 0);
    for (i, busy) in busy(ticks).enumerate() {
        let idle = ticks - busy;
        total = (total.0 + busy, total.1 + idle);
        let _ = writeln!(lines, "cpu{i} {busy} 0 0 {idle} 0 0 0 0 0 0");
    }
    let began = (crate::kernel::ext2::current_time() as u64).saturating_sub(ticks / 100);
    let running = processes().filter(|&i| state(i).0 == 'R').count();
    format!("cpu  {} 0 0 {} 0 0 0 0 0 0\n{lines}intr 0\nctxt 0\nbtime {began}\nprocesses {}\nprocs_running {running}\nprocs_blocked 0\n", total.0, total.1, processes().count())
}
