//! System calls that only this program makes.

use alloc::string::String;
use alloc::vec::Vec;
use alloc::format;
use oxide_rt as rt;

fn call(nr: u64, args: &[u64]) -> i64 {
    let mut all = [0; 6];
    all[..args.len()].copy_from_slice(args);
    // SAFETY: the callers in this file pass pointers to live memory of the
    // length they give.
    unsafe { rt::linux_call(nr, all) }
}

fn c_string(text: &str) -> Vec<u8> {
    let mut bytes: Vec<u8> = text.bytes().filter(|b| *b != 0).collect();
    bytes.push(0);
    bytes
}

// ── Containers ──────────────────────────────────────────────────────────────

/// The kernel's calls about containers; see `proc/container.rs` there.
fn container(what: u64, text: &str, signum: u64) -> i64 { call(1900, &[what, text.as_ptr() as u64, text.len() as u64, signum]) }

/// Make a container, with this process as its first.
pub fn enter(spec: &str) -> i64 { container(0, spec, 0) }
pub fn join(root: &str) -> i64 { container(1, root, 0) }
pub fn signal(root: &str, signum: u32) -> i64 { container(2, root, signum as u64) }
/// The pid of the first process, if the container is running.
pub fn running(root: &str) -> Option<i64> { Some(container(3, root, 0)).filter(|p| *p > 0) }

/// The last part of its address, 10.88.0.x.
pub fn address(root: &str) -> i64 { container(4, root, 0) }

/// Bytes of memory that it uses, and the most it may (0: no limit).
pub fn memory(root: &str) -> (u64, u64) { (container(5, root, 0).max(0) as u64, container(6, root, 0).max(0) as u64) }
/// Cycles of the processor that it had.
pub fn cycles(root: &str) -> u64 { container(7, root, 0).max(0) as u64 }
pub fn processes(root: &str) -> i64 { container(8, root, 0).max(0) }
/// Whether a process in it had to end for lack of memory, since the last time.
pub fn lacked_memory(root: &str) -> bool { container(9, root, 0) == 1 }

// ── Processes ───────────────────────────────────────────────────────────────

/// Become the program at `path`. Returns only if that fails.
pub fn exec(path: &str, args: &[String], env: &[String]) -> i64 {
    let strings = |list: &[String]| list.iter().map(|s| c_string(s)).collect::<Vec<_>>();
    let pointers = |list: &[Vec<u8>]| list.iter().map(|s| s.as_ptr() as u64).chain([0]).collect::<Vec<u64>>();
    let (path, args, env) = (c_string(path), strings(args), strings(env));
    let (args, env) = (pointers(&args), pointers(&env));
    call(59, &[path.as_ptr() as u64, args.as_ptr() as u64, env.as_ptr() as u64])
}

/// Become another user. False if that did not work: then nothing must run.
pub fn set_ids(uid: u32, gid: u32, groups: &[u32]) -> bool {
    call(116, &[groups.len() as u64, groups.as_ptr() as u64]) == 0 && call(106, &[gid as u64]) == 0 && call(105, &[uid as u64]) == 0
}
pub fn new_session() { call(112, &[]); }

/// Make the process group the one that Ctrl+C is for, if this is a terminal.
pub fn set_foreground(group: u32) { rt::ioctl(0, 0x5410, &raw const group as u64); }

// ── Files ───────────────────────────────────────────────────────────────────

pub const DIR: u8 = 4;
pub const FILE: u8 = 8;
pub const LINK: u8 = 10;

/// What is in a directory: names and kinds.
pub fn list(path: &str) -> Vec<(String, u8)> {
    const O_DIRECTORY: u64 = 0x1_0000;
    let mut found = Vec::new();
    let name = c_string(path);
    let fd = call(2, &[name.as_ptr() as u64, O_DIRECTORY, 0]);
    if fd < 0 { return found; }
    let mut buf = alloc::vec![0u8; 32 * 1024];
    loop {
        let n = call(217, &[fd as u64, buf.as_mut_ptr() as u64, buf.len() as u64]);
        if n <= 0 { break; }
        let mut rest = &buf[..n as usize];
        // inode (8), offset (8), length (2), kind (1), name
        while rest.len() > 19 {
            let len = u16::from_le_bytes([rest[16], rest[17]]) as usize;
            if len < 20 || len > rest.len() { break; }
            let name = rest[19..len].split(|b| *b == 0).next().unwrap_or(&[]);
            if let Ok(name) = core::str::from_utf8(name) && name != "." && name != ".." { found.push((name.into(), rest[18])); }
            rest = &rest[len..];
        }
    }
    rt::close(fd as i32);
    found
}

pub fn read_link(path: &str) -> Option<String> {
    let name = c_string(path);
    let mut buf = [0u8; 4096];
    let n = call(89, &[name.as_ptr() as u64, buf.as_mut_ptr() as u64, buf.len() as u64]);
    if n <= 0 { return None; }
    core::str::from_utf8(&buf[..n as usize]).ok().map(Into::into)
}

/// Permissions, user and group, not following a link at the end.
pub fn owner(path: &str) -> Option<(u32, u32, u32)> {
    let name = c_string(path);
    let mut st = [0u32; 36]; // struct stat, whose order differs between processors
    let (mode, uid) = if cfg!(target_arch = "aarch64") { (4, 6) } else { (6, 7) };
    (call(6, &[name.as_ptr() as u64, st.as_mut_ptr() as u64]) >= 0).then_some((st[mode] & 0o7777, st[uid], st[uid + 1]))
}

pub fn chown(path: &str, uid: u32, gid: u32) {
    let name = c_string(path);
    call(94, &[name.as_ptr() as u64, uid as u64, gid as u64]);
}
pub fn fchown(fd: i32, uid: u32, gid: u32) { call(93, &[fd as u64, uid as u64, gid as u64]); }

/// Mark a file as shared: who changes it later gets a copy.
pub fn share(fd: i32) {
    let flags = 2u32;
    call(16, &[fd as u64, 0x4008_6602, &raw const flags as u64]);
}

/// Remove a file, or a directory with all that is in it.
pub fn remove_all(path: &str) {
    if rt::lstat_mode(path).is_some_and(|m| m & 0o170000 == 0o040000) {
        for (name, _) in list(path) { remove_all(&format!("{path}/{name}")); }
        rt::rmdir(path);
    } else {
        rt::unlink(path);
    }
}
