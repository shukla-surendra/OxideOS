//! The root filesystem: ext2 when a disk is present, RamFS otherwise.
//!
//! `on_ext2` is the single place that decides which of the two owns a path;
//! `vfs::resolve` and the helpers below all go through it. The helpers are for
//! kernel code that works on whole files by path (Notepad, the desktop
//! terminal). Programs go through `vfs` and file descriptors instead.
//!
//! `/tmp` is always in RAM. So is `/diskinfo`, which is generated at boot.

extern crate alloc;
use alloc::{string::String, vec, vec::Vec};

use crate::kernel::{ata, ext2, mbr, fs::ramfs::{RAMFS, NodeKind}};
use crate::kernel::serial::SERIAL_PORT;
use crate::kernel::fs::{EIO, ENOENT, O_CREAT, O_TRUNC, O_WRONLY};

/// True if `path`, already known not to be under another mount point such as
/// `/disk` or `/proc`, lives on the ext2 root.
pub fn on_ext2(path: &str) -> bool {
    ext2::is_ready() && !under(path, "/tmp") && path != "/diskinfo"
}

/// Mounts that keep their contents in RamFS or have no ext2 presence.
fn is_other_mount(path: &str) -> bool {
    ["/dev", "/proc", "/store", "/disk"].iter().any(|m| under(path, m))
}

fn under(path: &str, dir: &str) -> bool {
    path.strip_prefix(dir).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn use_ext2(path: &str) -> bool { on_ext2(path) && !is_other_mount(path) }

/// Find an ext2 root and mount it: a whole disk (the secondary slave first,
/// where the Makefile attaches it), else a Linux partition on the first disk.
/// Call after `RAMFS`, the disks and `mbr` are initialised.
pub unsafe fn mount() {
    let whole = [3, 0, 1, 2].into_iter().any(|d| ata::is_present_at(d) && unsafe { ext2::init(d, 0) });
    let mounted = whole || unsafe { mbr::ext2_lba_offset() }.is_some_and(|lba| lba > 0 && unsafe { ext2::init(0, lba) });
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
    for dir in ["/bin", "/dev", "/disk", "/etc", "/home", "/lib", "/proc", "/store", "/tmp"] {
        unsafe { ext2::mkdir(dir.as_bytes()); }
    }
    for path in ["/etc/hostname", "/etc/motd", "/etc/version"] {
        let Some(wanted) = unsafe { RAMFS.get() }.and_then(|fs| fs.read_file(path)) else { continue };
        let keep = match read(path) {
            Some(cur) => path != "/etc/version" || cur == wanted,
            None      => false,
        };
        if !keep { let _ = write(path, wanted); }
    }
}

pub fn is_dir(path: &str) -> bool {
    if use_ext2(path) { return unsafe { ext2::is_dir(path.as_bytes()) }; }
    unsafe { RAMFS.get() }.is_some_and(|fs| fs.is_dir(path))
}

/// List a directory as `(name, is_dir)`, or `None` if it isn't one.
pub fn list(path: &str) -> Option<Vec<(String, bool)>> {
    if !use_ext2(path) {
        let entries = unsafe { RAMFS.get() }?.list_dir(path)?;
        return Some(entries.into_iter().map(|(n, k)| (n, k == NodeKind::Directory)).collect());
    }
    let mut buf = vec![0u8; 16 * 1024];
    let n = unsafe { ext2::list_dir_raw(path.as_bytes(), &mut buf) };
    if n < 0 { return None; }
    Some(buf[..n as usize]
        .split(|&b| b == b'\n')
        .filter(|l| !l.is_empty())
        .map(|l| {
            let name = l.strip_suffix(b"/").unwrap_or(l);
            (String::from_utf8_lossy(name).into_owned(), name.len() != l.len())
        })
        .collect())
}

/// Read a whole file.
pub fn read(path: &str) -> Option<Vec<u8>> {
    if !use_ext2(path) {
        return unsafe { RAMFS.get() }?.read_file(path).map(|d| d.to_vec());
    }
    let fd = unsafe { ext2::open(path.as_bytes(), 0) };
    if fd < 0 { return None; }
    let mut data  = Vec::new();
    let mut chunk = vec![0u8; 4096];
    let ok = loop {
        let n = unsafe { ext2::read_fd(fd as i32, &mut chunk) };
        if n <= 0 { break n == 0; }
        data.extend_from_slice(&chunk[..n as usize]);
    };
    unsafe { ext2::close(fd as i32); }
    ok.then_some(data)
}

/// Create or replace a file.
pub fn write(path: &str, data: &[u8]) -> Result<(), i64> {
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
    if !use_ext2(path) {
        return unsafe { RAMFS.get() }.ok_or(ENOENT)?.create_dir(path).map(|_| ());
    }
    match unsafe { ext2::mkdir(path.as_bytes()) } { 0 => Ok(()), e => Err(e) }
}

/// Remove a file.
pub fn remove(path: &str) -> Result<(), i64> {
    if is_dir(path) { return Err(crate::kernel::fs::EISDIR); }
    if !use_ext2(path) {
        let idx = unsafe { RAMFS.get() }.ok_or(ENOENT)?.remove_file(path)?;
        crate::kernel::scheduler::on_ramfs_inode_removed(idx);
        return Ok(());
    }
    match unsafe { ext2::unlink(path.as_bytes()) } { 0 => Ok(()), e => Err(e) }
}

/// Remove an empty directory.
pub fn remove_dir(path: &str) -> Result<(), i64> {
    if !use_ext2(path) {
        let idx = unsafe { RAMFS.get() }.ok_or(ENOENT)?.remove_dir(path)?;
        crate::kernel::scheduler::on_ramfs_inode_removed(idx);
        return Ok(());
    }
    match unsafe { ext2::unlink(path.as_bytes()) } { 0 => Ok(()), e => Err(e) }
}

/// `(is_dir, size, mtime)`. RamFS keeps no times, so its `mtime` is 0.
pub fn stat(path: &str) -> Option<(bool, u64, u32)> {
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
    match (use_ext2(from), use_ext2(to)) {
        (true, true) => Some(match unsafe { ext2::rename(from.as_bytes(), to.as_bytes()) } {
            0 => Ok(()),
            e => Err(e),
        }),
        (false, false) if !is_dir(from) => Some(unsafe { RAMFS.get() }.ok_or(ENOENT).and_then(|fs| fs.rename(from, to))),
        _ => None,
    }
}
