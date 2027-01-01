//! What the running process may do with files: owner, group and mode, as on Linux.
//! `proc/ids.rs` says who is held to them. Whoever is not may do everything.
//!
//! The checks are made where programs' calls come in, with paths as `vfs::locate`
//! gives them. What the kernel does for itself is not checked. The right to go
//! through the directories on the way is checked by `rootfs::walk`.

use super::vfs::{self, LinuxStat, S_IFDIR};
use super::EACCES;
use crate::kernel::{ext2, proc::ids, scheduler::USER};

const EPERM: i64 = -1;

pub const R: u32 = 4;
pub const W: u32 = 2;
pub const X: u32 = 1;

/// A program with these runs as the user, or group, that it belongs to (`Ids::running`).
pub const SETUID: u32 = 0o4000;
pub const SETGID: u32 = 0o2000;

fn stat(path: &str) -> Option<LinuxStat> {
    let mut st = LinuxStat::zeroed();
    if unsafe { vfs::vfs_stat_linux(path, &mut st) } != 0 { return None; }
    // `/proc` is the system's, not that of a user who happens to have number 1000.
    if path == "/proc" || path.starts_with("/proc/") { (st.st_uid, st.st_gid) = (0, 0); }
    Some(st)
}

fn grants(st: &LinuxStat, want: u32, real: bool) -> bool {
    let me = ids::current();
    let mode = st.st_mode;
    let granted = if st.st_uid == me.user[!real as usize] { mode >> 6 } else if me.is_in(st.st_gid, real) { mode >> 3 } else { mode };
    granted & want == want
}

fn check(path: &str, want: u32, real: bool) -> Result<(), i64> {
    // What a process says about itself, such as how soon it is to end for lack of memory.
    if path.starts_with("/proc/self/") { return Ok(()); }
    match stat(path) {
        Some(st) if !grants(&st, want, real) => Err(EACCES),
        _ => Ok(()), // if there is nothing, somebody else says so
    }
}

/// The user that something belongs to.
pub fn owner(path: &str) -> Option<u32> { stat(path).map(|st| st.st_uid) }

/// May the process use the file or directory in this way?
pub fn may(path: &str, want: u32) -> Result<(), i64> {
    if ids::is_owner() { Ok(()) } else { check(path, want, false) }
}

/// The same for `access`, which asks for the user that started the program.
pub fn may_really(path: &str, want: u32) -> Result<(), i64> {
    if ids::is_owner_really() { Ok(()) } else { check(path, want, true) }
}

fn parent(path: &str) -> &str {
    match path.trim_end_matches('/').rfind('/') { None | Some(0) => "/", Some(i) => &path[..i] }
}

/// May it make something new at `path`?
pub fn may_make(path: &str) -> Result<(), i64> { may(parent(path), W | X) }

/// May it take away what is at `path`? In a directory like `/tmp`, only one's own.
pub fn may_remove(path: &str) -> Result<(), i64> {
    if ids::is_owner() { return Ok(()); }
    let there = stat(path);
    if there.is_none() { return Ok(()); } // which the caller finds out
    may_make(path)?;
    let me = ids::effective().0;
    match (stat(parent(path)), there) {
        (Some(dir), Some(st)) if dir.st_mode & 0o1000 != 0 && ![dir.st_uid, st.st_uid].contains(&me) => Err(EPERM),
        _ => Ok(()),
    }
}

/// May it move `old` to `new`?
pub fn may_rename(old: &str, new: &str) -> Result<(), i64> {
    may_remove(old)?;
    may_make(new)?;
    may_remove(new)?;
    // The `..` of a directory changes.
    let is_dir = |st: LinuxStat| st.st_mode & 0o170000 == S_IFDIR;
    if parent(old) != parent(new) && !ids::is_owner() && stat(old).is_some_and(is_dir) { may(old, W)?; }
    Ok(())
}

fn owns_it(uid: u32) -> Result<(), i64> { if ids::is_owner() || uid == ids::effective().0 { Ok(()) } else { Err(EPERM) } }

/// Only its owner changes a file's mode and times.
pub fn owns(path: &str) -> Result<(), i64> {
    if ids::is_owner() { return Ok(()); }
    stat(path).map_or(Ok(()), |st| owns_it(st.st_uid))
}

/// The same for an open file of `ext2`.
pub fn owns_open(raw: i32) -> Result<(), i64> {
    unsafe { ext2::fstat(raw) }.map_or(Ok(()), |st| owns_it(st.uid))
}

fn may_give(owner: u32, uid: u32, gid: u32) -> Result<(), i64> {
    if ids::is_owner() { return Ok(()); }
    owns_it(owner)?;
    if (uid == !0 || uid == owner) && (gid == !0 || ids::current().is_in(gid, false)) { Ok(()) } else { Err(EPERM) }
}

/// A file's owner may give it to one of their groups, but not to another user.
pub fn may_chown(path: &str, uid: u32, gid: u32) -> Result<(), i64> {
    if ids::is_owner() { return Ok(()); }
    stat(path).map_or(Ok(()), |st| may_give(st.st_uid, uid, gid))
}
pub fn may_chown_open(raw: i32, uid: u32, gid: u32) -> Result<(), i64> {
    unsafe { ext2::fstat(raw) }.map_or(Ok(()), |st| may_give(st.uid, uid, gid))
}

/// The mode without what makes a program run with the rights of its owner, if it has that.
fn plain(mode: u32) -> Option<u16> {
    (mode & 0o170000 == 0o100000 && mode & (SETUID | SETGID) != 0).then_some((mode & 0o1777) as u16)
}

/// A file gets another owner, or other contents: it is no longer the program that
/// somebody gave these rights to.
pub fn changed(path: &str) {
    if let Some(mode) = stat(path).and_then(|st| plain(st.st_mode)) { vfs::set_mode(path, mode); }
}
pub fn changed_open(raw: i32) {
    if let Some(mode) = unsafe { ext2::fstat(raw) }.and_then(|st| plain(st.mode as u32)) { unsafe { ext2::fchmod(raw, mode); } }
}

/// What of `mode` a file may get: nobody makes a program for a group that they are not in.
pub fn allowed_mode(path: &str, mode: u16) -> u16 {
    if ids::is_owner() || mode as u32 & SETGID == 0 { return mode; }
    stat(path).map_or(mode, |st| for_group(st.st_gid, mode))
}
pub fn allowed_mode_open(raw: i32, mode: u16) -> u16 {
    if ids::is_owner() { return mode; }
    unsafe { ext2::fstat(raw) }.map_or(mode, |st| for_group(st.gid, mode))
}
fn for_group(gid: u32, mode: u16) -> u16 { if ids::current().is_in(gid, false) { mode } else { mode & !(SETGID as u16) } }

/// Something new at `path` belongs to whoever made it; or to the group of its
/// directory, if that wants it so (setgid).
pub fn take(path: &str) {
    let (uid, mut gid) = ids::effective();
    if let Some(dir) = stat(parent(path)).filter(|d| d.st_mode & 0o2000 != 0) {
        gid = dir.st_gid;
        if let Some(st) = stat(path).filter(|st| st.st_mode & 0o170000 == S_IFDIR) { vfs::set_mode(path, st.st_mode as u16 & 0o7777 | 0o2000); }
    }
    // New files are the owner's anyway.
    if (uid, gid) != (USER, USER) { vfs::set_owner(path, uid, gid); }
}
