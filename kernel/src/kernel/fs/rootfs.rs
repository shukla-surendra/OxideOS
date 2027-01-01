//! The root filesystem: ext2 when a disk is present, RamFS otherwise.
//!
//! `on_ext2` is the single place that decides which of the two owns a path;
//! `vfs::resolve` and the helpers below all go through it. The helpers are for
//! kernel code that works on whole files by path (Notepad, the desktop
//! terminal). Programs go through `vfs` and file descriptors instead.
//!
//! `/tmp` is on the disk, too, so that it has room, times of files and links; it is emptied at
//! each start. `/diskinfo` is in RAM, and generated at boot.

extern crate alloc;
use alloc::{string::String, vec, vec::Vec};

use super::permissions;
use crate::kernel::proc::{binary::Binary, ids};
use crate::kernel::{ata, ext2, mbr, fs::ramfs::{RAMFS, NodeKind}};
use crate::kernel::serial::SERIAL_PORT;
use crate::kernel::fs::{EIO, ENOENT, O_CREAT, O_TRUNC, O_WRONLY};

/// True if `path`, already known not to be under another mount point such as
/// `/disk` or `/proc`, lives on the ext2 root.
pub fn on_ext2(path: &str) -> bool {
    ext2::is_ready() && path != "/diskinfo"
}

/// Mounts that keep their contents in RamFS or have no ext2 presence.
fn is_other_mount(path: &str) -> bool {
    ["/dev", "/proc", "/sys", "/store", "/disk"].iter().any(|m| under(path, m))
}

fn under(path: &str, dir: &str) -> bool {
    path.strip_prefix(dir).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn use_ext2(path: &str) -> bool { on_ext2(path) && !is_other_mount(path) }

const ELOOP: i64 = -40;

/// Turn the absolute `path` into one without `.`, `..`, repeated slashes and
/// symbolic links, except that a link at its very end stays with `last` unset
/// (to delete or rename the link itself, say). It need not exist.
pub fn follow(path: &str, last: bool) -> Result<String, i64> { walk(path, last, &|p| p.into(), None) }

/// The same in a container. `place` says where one of its paths without links
/// really is, and so does the result. `held`: the process must have the right to go through
/// the directories, except for the first ones, where it is already.
pub fn walk(path: &str, last: bool, place: &dyn Fn(&str) -> String, held: Option<usize>) -> Result<String, i64> {
    let plain = place(&plain(path));
    if !ext2::is_ready() && held.is_none() { return Ok(plain); }
    let last = last || path.ends_with('/');
    // `..` after a link means the parent of where the link leads.
    let up = path.split('/').any(|p| p == "..");
    if held.is_none() && !up && !(on_ext2(&plain) && unsafe { ext2::has_link(plain.as_bytes(), last) }) { return Ok(plain); }

    let mut done = String::new(); // free of links; empty is the root
    let mut rest: Vec<String> = path.rsplit('/').map(String::from).collect();
    let mut links = 0;
    let mut passed = 0;
    while let Some(part) = rest.pop() {
        if matches!(&part[..], "" | ".") { continue; }
        if held.is_some_and(|first| passed >= first) {
            super::permissions::may(&place(if done.is_empty() { "/" } else { &done }), super::permissions::X)?;
        }
        passed += 1;
        match &part[..] {
            ".." => { done.truncate(done.rfind('/').unwrap_or(0)); continue; }
            _ => {}
        }
        let parent = done.len();
        done.push('/');
        done.push_str(&part);
        let at_end = rest.iter().all(|p| p.is_empty() || p == ".");
        if at_end && !last { continue; }
        let there = place(&done);
        if !on_ext2(&there) { continue; }
        let Some(target) = (unsafe { ext2::readlink(there.as_bytes()) }) else { continue };
        links += 1;
        if links > 40 { return Err(ELOOP); }
        let target = String::from_utf8(target).map_err(|_| ENOENT)?;
        done.truncate(if target.starts_with('/') { 0 } else { parent });
        rest.extend(target.rsplit('/').map(String::from));
    }
    if done.is_empty() { done.push('/'); }
    Ok(place(&done))
}

fn plain(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for p in path.split('/') {
        match p {
            "" | "." => {}
            ".."     => { out.pop(); }
            p        => out.push(p),
        }
    }
    let mut abs = String::from("/");
    abs.push_str(&out.join("/"));
    abs
}

/// Where `path` leads, if the user for whom the desktop asks may go there.
fn target(path: &str) -> Result<String, i64> { place(path, true) }
/// The same, but a link at the end is meant itself.
fn itself(path: &str) -> Result<String, i64> { place(path, false) }
fn place(path: &str, last: bool) -> Result<String, i64> { walk(path, last, &|p| p.into(), checked().then_some(0)) }

/// The desktop does this for a user who may not do everything. The kernel's own use of
/// files is not checked, nor that of programs here: `vfs` does it.
fn checked() -> bool { ids::acting() && !ids::is_owner() }

fn may(path: &str, want: u32) -> Result<(), i64> { if checked() { permissions::may(path, want) } else { Ok(()) } }

/// Do `make`, which writes to `path` and may bring it into being.
fn making(path: &str, make: impl FnOnce() -> Result<(), i64>) -> Result<(), i64> {
    if !checked() { return make(); }
    let new = permissions::owner(path).is_none();
    if new { permissions::may_make(path)? } else { permissions::may(path, permissions::W)? }
    make()?;
    if new { permissions::take(path); }
    Ok(())
}

/// Find an ext2 root and mount it: a whole disk (the secondary slave first,
/// where the Makefile attaches it), else a Linux partition on the first disk. The
/// other way round if that is an NVMe or SATA disk, as on servers and real computers:
/// further disks have data then.
/// Call after `RAMFS`, the disks and `mbr` are initialised.
pub unsafe fn mount() {
    #[cfg(target_arch = "x86_64")]
    let (from_disk, may) = (ata::is_present_at(0) && !ata::is_ide(0), |d, lba| unsafe { ata::may_be_root(d, lba) });
    #[cfg(not(target_arch = "x86_64"))]
    let (from_disk, may) = (false, |_, _| true);
    let whole = || [3, 0, 1, 2].into_iter().any(|d| ata::is_present_at(d) && may(d, 0) && unsafe { ext2::init(d, 0) });
    let partition = || unsafe { mbr::ext2_lba_offset() }.is_some_and(|lba| lba > 0 && may(0, lba) && unsafe { ext2::init(0, lba) });
    let mounted = if from_disk { partition() || whole() } else { whole() || partition() };
    // A larger EBS volume than the image was made for.
    if from_disk && ext2::can_grow() && let Some((sectors, ..)) = ata::disk_info(0) && let Some(size) = unsafe { mbr::enlarge(sectors) } {
        unsafe { ext2::grow(size); }
    }
    if mounted { populate(); }
    unsafe {
        SERIAL_PORT.write_str(if mounted {
            "✓ Root filesystem: ext2 (persistent)\n"
        } else {
            "! Root filesystem: RamFS — files will be lost at power-off\n"
        });
    }
}

/// Prepare a freshly mounted ext2 root: create the standard directories and
/// the default `/etc` files. Existing files are the user's and stay as they
/// are, except `/etc/version`, which describes the running kernel.
fn populate() {
    if !ext2::is_ready() { return; }
    // The empty ones are mount points, there so `ls /` shows them.
    for dir in ["/bin", "/dev", "/disk", "/etc", "/home", "/lib", "/proc", "/store", "/sys", "/tmp"] {
        unsafe { ext2::mkdir(dir.as_bytes()); }
    }
    // Not if somebody made it a link to another folder: that one is not ours to empty.
    if unsafe { ext2::is_dir(b"/tmp") } {
        empty("/tmp");
        unsafe { ext2::chmod(b"/tmp", 0o1777); }
    }
    // Fails if there is one.
    unsafe { ext2::symlink(b"/proc/net/pnp", b"/etc/resolv.conf"); }
    for path in ["/etc/hostname", "/etc/hosts", "/etc/passwd", "/etc/group", "/etc/motd", "/etc/version"] {
        let Some(wanted) = unsafe { RAMFS.get() }.and_then(|fs| fs.read_file(path)) else { continue };
        let keep = match read(path) {
            Some(cur) => path != "/etc/version" || cur == wanted,
            None      => false,
        };
        if !keep { let _ = write(path, wanted); }
    }
}

/// Delete what is in a folder of the disk.
fn empty(dir: &str) {
    let mut found = Vec::new();
    unsafe { ext2::list_dir(dir.as_bytes(), |name, _, kind| found.push((name.to_vec(), kind))); }
    for (name, kind) in found {
        if name == b"." || name == b".." { continue; }
        let path = [dir.as_bytes(), b"/", &name].concat();
        if kind == 4 && let Ok(path) = core::str::from_utf8(&path) { empty(path); }
        unsafe { ext2::unlink(&path); }
    }
}

pub fn is_dir(path: &str) -> bool {
    let Ok(path) = &target(path) else { return false };
    if use_ext2(path) { return unsafe { ext2::is_dir(path.as_bytes()) }; }
    unsafe { RAMFS.get() }.is_some_and(|fs| fs.is_dir(path))
}

/// List a directory as `(name, is_dir)`, or `None` if it isn't one.
pub fn list(path: &str) -> Option<Vec<(String, bool)>> {
    let path = &target(path).ok()?[..];
    may(path, permissions::R).ok()?;
    if !use_ext2(path) {
        let entries = unsafe { RAMFS.get() }?.list_dir(path)?;
        return Some(entries.into_iter().map(|(n, k)| (n, k == NodeKind::Directory)).collect());
    }
    let mut found = Vec::new();
    let r = unsafe {
        ext2::list_dir(path.as_bytes(), |name, _, kind| found.push((String::from_utf8_lossy(name).into_owned(), kind)))
    };
    if r < 0 { return None; }
    const DT_DIR: u8 = 4;
    const DT_LNK: u8 = 10;
    Some(found.into_iter().map(|(name, kind)| {
        let dir = kind == DT_DIR || kind == DT_LNK && is_dir(&alloc::format!("{path}/{name}"));
        (name, dir)
    }).collect())
}

/// Read a whole file.
pub fn read(path: &str) -> Option<Vec<u8>> {
    let path = &target(path).ok()?[..];
    may(path, permissions::R).ok()?;
    if !use_ext2(path) {
        return unsafe { RAMFS.get() }?.read_file(path).map(|d| d.to_vec());
    }
    let fd = unsafe { ext2::open(path.as_bytes(), 0) };
    if fd < 0 { return None; }
    let size = unsafe { ext2::fstat(fd as i32) }.map_or(0, |s| s.size as usize);
    let mut data  = Vec::with_capacity(size);
    let mut chunk = vec![0u8; 64 * 1024];
    let ok = loop {
        let n = unsafe { ext2::read_fd(fd as i32, &mut chunk) };
        if n <= 0 { break n == 0; }
        data.extend_from_slice(&chunk[..n as usize]);
    };
    unsafe { ext2::close(fd as i32); }
    ok.then_some(data)
}

/// The file of a program that is to be started.
pub fn program(path: &str) -> Option<Binary<'static>> {
    let path = &target(path).ok()?[..];
    may(path, permissions::R).ok()?;
    if use_ext2(path) { return Binary::on_disk(path); }
    unsafe { RAMFS.get() }?.read_file(path).map(|d| Binary::Bytes(d.to_vec().into()))
}

/// Create or replace a file.
pub fn write(path: &str, data: &[u8]) -> Result<(), i64> {
    let path = &target(path)?[..];
    making(path, || write_at(path, data))
}

fn write_at(path: &str, data: &[u8]) -> Result<(), i64> {
    if !use_ext2(path) {
        return unsafe { RAMFS.get() }.ok_or(ENOENT)?.write_file(path, data);
    }
    let fd = unsafe { ext2::open(path.as_bytes(), O_WRONLY | O_CREAT | O_TRUNC) };
    if fd < 0 { return Err(fd); }
    let n = unsafe { ext2::write_fd(fd as i32, data) };
    unsafe { ext2::close(fd as i32); }
    if n < 0 { Err(n) } else if n as usize != data.len() { Err(EIO) } else { Ok(()) }
}

/// Create an empty file if there is none; an existing one keeps its contents.
pub fn touch(path: &str) -> Result<(), i64> {
    let path = &target(path)?[..];
    making(path, || touch_at(path))
}

fn touch_at(path: &str) -> Result<(), i64> {
    if !use_ext2(path) {
        let fs = unsafe { RAMFS.get() }.ok_or(ENOENT)?;
        return if fs.exists(path) { Ok(()) } else { fs.create_file(path).map(|_| ()) };
    }
    let fd = unsafe { ext2::open(path.as_bytes(), O_WRONLY | O_CREAT) };
    if fd < 0 { return Err(fd); }
    unsafe { ext2::close(fd as i32); }
    Ok(())
}

pub fn mkdir(path: &str) -> Result<(), i64> {
    let path = &itself(path)?[..];
    making(path, || mkdir_at(path))
}

fn mkdir_at(path: &str) -> Result<(), i64> {
    if !use_ext2(path) {
        return unsafe { RAMFS.get() }.ok_or(ENOENT)?.create_dir(path).map(|_| ());
    }
    match unsafe { ext2::mkdir(path.as_bytes()) } { 0 => Ok(()), e => Err(e) }
}

/// Remove a file.
pub fn remove(path: &str) -> Result<(), i64> {
    let path = &itself(path)?[..];
    if checked() { permissions::may_remove(path)?; }
    if !use_ext2(path) {
        if is_dir(path) { return Err(crate::kernel::fs::EISDIR); }
        unsafe { RAMFS.get() }.ok_or(ENOENT)?.remove_file(path)?;
        return Ok(());
    }
    if unsafe { ext2::is_dir(path.as_bytes()) } { return Err(crate::kernel::fs::EISDIR); }
    match unsafe { ext2::unlink(path.as_bytes()) } { 0 => Ok(()), e => Err(e) }
}

/// Remove an empty directory.
pub fn remove_dir(path: &str) -> Result<(), i64> {
    let path = &itself(path)?[..];
    if checked() { permissions::may_remove(path)?; }
    if !use_ext2(path) {
        unsafe { RAMFS.get() }.ok_or(ENOENT)?.remove_dir(path)?;
        return Ok(());
    }
    match unsafe { ext2::stat(path.as_bytes()) } {
        None => return Err(ENOENT),
        Some(s) if s.mode & 0xF000 != 0x4000 => return Err(crate::kernel::fs::ENOTDIR),
        _ => {}
    }
    match unsafe { ext2::unlink(path.as_bytes()) } { 0 => Ok(()), e => Err(e) }
}

/// `(is_dir, size, mtime)`. RamFS keeps no times, so its `mtime` is 0.
pub fn stat(path: &str) -> Option<(bool, u64, u32)> {
    let path = &target(path).ok()?[..];
    if use_ext2(path) {
        let st = unsafe { ext2::stat(path.as_bytes()) }?;
        return Some((st.mode & 0xF000 == 0x4000, st.size as u64, st.mtime));
    }
    let fs = unsafe { RAMFS.get() }?;
    if fs.is_dir(path) { return Some((true, 0, 0)); }
    fs.file_size(path).map(|n| (false, n as u64, 0))
}

/// Rename within one filesystem. `None` means it can't be done in place (the
/// paths are on different filesystems, or it is a RamFS directory).
pub fn rename(from: &str, to: &str) -> Option<Result<(), i64>> {
    let (from, to) = match (itself(from), itself(to)) { (Ok(f), Ok(t)) => (f, t), (Err(e), _) | (_, Err(e)) => return Some(Err(e)) };
    let (from, to) = (&from[..], &to[..]);
    if checked() && let Err(e) = permissions::may_rename(from, to) { return Some(Err(e)); }
    match (use_ext2(from), use_ext2(to)) {
        (true, true) => Some(match unsafe { ext2::rename(from.as_bytes(), to.as_bytes()) } {
            0 => Ok(()),
            e => Err(e),
        }),
        (false, false) if !is_dir(from) => Some(unsafe { RAMFS.get() }.ok_or(ENOENT).and_then(|fs| fs.rename(from, to))),
        _ => None,
    }
}
