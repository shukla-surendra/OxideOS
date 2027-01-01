//! Whole-file operations by path for desktop apps, across every mount:
//! `/disk` (FAT16) and the root filesystem (ext2 or RamFS).

extern crate alloc;
use alloc::{format, string::String, vec::Vec};
use core::sync::atomic::{AtomicU32, Ordering};

use crate::kernel::{accounts, fat, proc::ids};
use crate::kernel::fs::{rootfs, EACCES, EEXIST, EFBIG, EINVAL, EIO, EISDIR, ENOENT, ENOSPC,
                        ENOTDIR, ENOTEMPTY, O_CREAT, O_RDONLY, O_TRUNC, O_WRONLY};

#[derive(Clone)]
pub struct Entry {
    pub name:   String,
    pub is_dir: bool,
    pub size:   u64,
    /// Unix time, or 0 where the filesystem doesn't record it.
    pub mtime:  u32,
}

/// Bumped by every change made here, so open folder views know to reload.
static CHANGES: AtomicU32 = AtomicU32::new(0);

/// A program of ours changed something.
pub fn note_change() { CHANGES.fetch_add(1, Ordering::Relaxed); }

pub fn change_count() -> u32 { CHANGES.load(Ordering::Relaxed) }

fn changed(r: Result<(), i64>) -> Result<(), i64> {
    CHANGES.fetch_add(1, Ordering::Relaxed);
    r
}

fn check(code: i64) -> Result<(), i64> { if code < 0 { Err(code) } else { Ok(()) } }

// ── Paths ────────────────────────────────────────────────────────────────────

fn under(path: &str, dir: &str) -> bool {
    path.strip_prefix(dir).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn on_fat(path: &str) -> bool { under(path, "/disk") }

pub fn fat_ready() -> bool { unsafe { fat::is_directory(b"/disk") } }

pub fn join(dir: &str, name: &str) -> String {
    if dir == "/" { format!("/{}", name) } else { format!("{}/{}", dir, name) }
}

pub fn parent(path: &str) -> &str {
    match path.trim_end_matches('/').rfind('/') {
        Some(0) | None => "/",
        Some(i)        => &path[..i],
    }
}

pub fn file_name(path: &str) -> &str { path.rsplit('/').next().unwrap_or(path) }

/// Absolute form of `input` seen from `dir`, with `.` and `..` resolved.
pub fn resolve(dir: &str, input: &str) -> String {
    let full = if input.starts_with('/') { String::from(input) } else { join(dir, input) };
    let mut parts: Vec<&str> = Vec::new();
    for p in full.split('/') {
        match p { "" | "." => {} ".." => { parts.pop(); } p => parts.push(p) }
    }
    format!("/{}", parts.join("/"))
}

/// Whether files can be created in `dir`.
pub fn can_write_in(dir: &str) -> bool {
    !["/proc", "/dev", "/store", "/sys"].iter().any(|d| under(dir, d)) && (!on_fat(dir) || fat_ready())
}

/// Whether `path` may be renamed, moved or deleted. The folders the system
/// itself needs may not.
pub fn can_change(path: &str) -> bool {
    can_write_in(parent(path))
        && !["/", "/bin", "/dev", "/disk", "/etc", "/home", "/proc", "/store", "/sys", "/tmp"].contains(&path)
}

/// Where programs keep what belongs to whoever is logged in: nothing before the names
/// for the computer's owner, whose home is the root.
pub fn own() -> String { accounts::session().map_or(String::new(), |s| String::from(s.home.trim_end_matches('/'))) }

/// Where that person keeps their files.
pub fn home() -> String { let own = own(); if own.is_empty() { "/home".into() } else { own } }

/// The FAT disk knows no users. Only the computer's owner changes it.
fn fat_allowed() -> Result<(), i64> { if ids::is_owner() { Ok(()) } else { Err(EACCES) } }

// ── Queries ──────────────────────────────────────────────────────────────────

/// `(is_dir, size, mtime)`, or `None` if there is nothing at `path`.
pub fn stat(path: &str) -> Option<(bool, u64, u32)> {
    if !on_fat(path) || !fat_ready() { return rootfs::stat(path); }
    if unsafe { fat::is_directory(path.as_bytes()) } { return Some((true, 0, 0)); }
    let fd = unsafe { fat::open(path.as_bytes(), O_RDONLY) };
    if fd < 0 { return None; }
    let size = fat::file_size(fd as i32) as u64;
    unsafe { fat::close(fd as i32); }
    Some((false, size, 0))
}

pub fn is_dir(path: &str) -> bool { stat(path).is_some_and(|s| s.0) }

fn names(dir: &str) -> Option<Vec<(String, bool)>> {
    if on_fat(dir) && fat_ready() {
        return unsafe { fat::resolve_dir(dir.as_bytes()).map(|loc| fat::list_dir(loc)) };
    }
    rootfs::list(dir)
}

pub fn list(dir: &str) -> Option<Vec<Entry>> {
    Some(names(dir)?.into_iter()
        .filter(|(n, _)| n != "." && n != "..")
        .map(|(name, is_dir)| {
            let (_, size, mtime) = stat(&join(dir, &name)).unwrap_or((is_dir, 0, 0));
            Entry { name, is_dir, size, mtime }
        })
        .collect())
}

pub fn read(path: &str) -> Option<Vec<u8>> {
    if !on_fat(path) { return rootfs::read(path); }
    let fd = unsafe { fat::open(path.as_bytes(), O_RDONLY) };
    if fd < 0 { return None; }
    let mut data  = Vec::new();
    let mut chunk = [0u8; 512];
    let ok = loop {
        let n = unsafe { fat::read_fd(fd as i32, &mut chunk) };
        if n <= 0 { break n == 0; }
        data.extend_from_slice(&chunk[..n as usize]);
    };
    unsafe { fat::close(fd as i32); }
    ok.then_some(data)
}

// ── Changes ──────────────────────────────────────────────────────────────────

/// Create or replace a file.
pub fn write(path: &str, data: &[u8]) -> Result<(), i64> {
    changed(if on_fat(path) { write_fat(path, data) } else { rootfs::write(path, data) })
}

fn write_fat(path: &str, data: &[u8]) -> Result<(), i64> {
    fat_allowed()?;
    if !fat_ready() { return Err(EIO); }
    let fd = unsafe { fat::open(path.as_bytes(), O_WRONLY | O_CREAT | O_TRUNC) };
    check(fd)?;
    let mut off = 0;
    let r = loop {
        if off == data.len() { break Ok(()); }
        match unsafe { fat::write_fd(fd as i32, &data[off..]) } {
            0          => break Err(ENOSPC),
            n if n < 0 => break Err(n),
            n          => off += n as usize,
        }
    };
    unsafe { fat::close(fd as i32); }
    r
}

pub fn mkdir(path: &str) -> Result<(), i64> {
    if stat(path).is_some() { return Err(EEXIST); }
    changed(if on_fat(path) { fat_allowed().and_then(|()| check(unsafe { fat::mkdir(path.as_bytes()) })) } else { rootfs::mkdir(path) })
}

/// Delete a file, or a folder and everything in it.
pub fn delete(path: &str) -> Result<(), i64> {
    if !can_change(path) { return Err(EACCES); }
    changed(delete_tree(path))
}

fn delete_tree(path: &str) -> Result<(), i64> {
    let dir = is_dir(path);
    if dir {
        for (name, _) in names(path).ok_or(EIO)? {
            if name != "." && name != ".." { delete_tree(&join(path, &name))?; }
        }
    }
    if on_fat(path) { fat_allowed()?; return check(unsafe { fat::unlink(path.as_bytes()) }); }
    if dir { rootfs::remove_dir(path) } else { rootfs::remove(path) }
}

/// Copy a file or a whole folder to `to`, which must not exist yet.
pub fn copy(from: &str, to: &str) -> Result<(), i64> {
    if stat(to).is_some() { return Err(EEXIST); }
    if under(to, from) { return Err(EINVAL); }
    changed(copy_tree(from, to))
}

fn copy_tree(from: &str, to: &str) -> Result<(), i64> {
    if is_dir(from) {
        mkdir(to)?;
        for (name, _) in names(from).ok_or(EIO)? {
            if name != "." && name != ".." { copy_tree(&join(from, &name), &join(to, &name))?; }
        }
        return Ok(());
    }
    let data = read(from).ok_or(EIO)?;
    let r = write(to, &data);
    if r.is_err() { let _ = delete_tree(to); } // don't leave half a file behind
    r
}

/// Rename or move `from` to `to`, which must not exist yet.
pub fn rename(from: &str, to: &str) -> Result<(), i64> {
    if from == to { return Ok(()); }
    if !can_change(from) { return Err(EACCES); }
    if stat(to).is_some() { return Err(EEXIST); }
    if under(to, from) { return Err(EINVAL); }
    let direct = match (on_fat(from), on_fat(to)) {
        (true, true)   => Some(fat_allowed().and_then(|()| check(unsafe { fat::rename(from.as_bytes(), to.as_bytes()) }))),
        (false, false) => rootfs::rename(from, to),
        _              => None,
    };
    // Between filesystems: copy, and only then delete the original.
    changed(direct.unwrap_or_else(|| copy_tree(from, to).and_then(|_| delete_tree(from))))
}

/// `name` in `dir`, or "name (2)", "name (3)"... if that is taken.
pub fn unused_path(dir: &str, name: &str) -> String {
    let first = join(dir, name);
    if stat(&first).is_none() { return first; }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => name.split_at(i),
        _                => (name, ""),
    };
    (2u32..).map(|n| join(dir, &format!("{} ({}){}", stem, n, ext)))
        .find(|p| stat(p).is_none())
        .unwrap_or(first)
}

/// Why `name` can't be a file name, if it can't.
pub fn bad_name(name: &str) -> Option<&'static str> {
    if name.is_empty() { Some("Enter a name") }
    else if name == "." || name == ".." || name.contains('/') { Some("A name can't contain \"/\"") }
    else if name.len() > 255 { Some("That name is too long") }
    else { None }
}

pub fn describe(err: i64) -> &'static str {
    match err {
        ENOENT    => "It no longer exists",
        EEXIST    => "Something with that name already exists",
        EACCES if !ids::is_owner() => "You are not allowed to change this",
        EACCES    => "OxideOS needs this, so it can't be changed",
        ENOSPC    => "The disk is full",
        EFBIG     => "The file is too big for this disk",
        EINVAL    => "That name or location isn't allowed",
        ENOTDIR   => "That isn't a folder",
        EISDIR    => "That is a folder",
        ENOTEMPTY => "The folder isn't empty",
        _         => "The disk reported an error",
    }
}
