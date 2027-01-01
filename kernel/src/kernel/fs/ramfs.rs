// src/kernel/fs/ramfs.rs
//! In-memory filesystem (RamFS) for OxideOS.
//!
//! Stores files and directories as a flat Vec<INode>.  Each inode knows its
//! parent inode index so the tree can be walked without a hash-map.
//!
//! The global singleton `RAMFS` is an `UnsafeCell<Option<RamFs>>` that is
//! initialised once by `RAMFS.init()` after the heap allocator is ready.
//!
//! # Per-task FD table
//! `FdTable` is a Copy-able, const-constructible struct that each `Task` owns.
//! It holds up to `MAX_FD` open file descriptors for one process.
//! `RamFs` itself no longer owns any FD state.

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::cell::UnsafeCell;

use crate::kernel::scheduler::Pid;
use super::{
    O_WRONLY, O_RDWR, O_CREAT, O_TRUNC, O_APPEND,
    ENOENT, EEXIST, EISDIR, ENOTDIR, EBADF, EINVAL, EMFILE, EACCES,
};

// ── Constants ──────────────────────────────────────────────────────────────
/// Maximum simultaneously open file descriptors per task (FDs 0–2 = stdin/stdout/stderr).
pub const MAX_FD: usize = 1024;
/// Sentinel: parent_idx of the root directory.
pub const ROOT_PARENT: usize = usize::MAX;

// ── Node kind ─────────────────────────────────────────────────────────────
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NodeKind {
    File,
    Directory,
}

// ── INode ─────────────────────────────────────────────────────────────────
pub struct INode {
    /// Filename (not full path).
    pub name: String,
    /// Index of the parent inode; `ROOT_PARENT` for the root directory.
    pub parent_idx: usize,
    pub kind: NodeKind,
    /// File content (always empty for directories).
    pub data: Vec<u8>,
    /// POSIX permission bits (e.g. 0o644 for rw-r--r--).
    pub mode: u16,
    /// Owner user ID.
    pub uid: u32,
    /// Owner group ID.
    pub gid: u32,
}

// ── FD backend tag ────────────────────────────────────────────────────────
/// Which underlying filesystem or subsystem backs an open file descriptor.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FdBackend {
    /// In-memory RamFS file; `inode_idx` identifies the node.
    RamFS,
    /// FAT16 disk file; `raw_fd` is the internal FAT slot (FAT_FD_BASE + i).
    Fat16,
    /// ext2 disk file; `raw_fd` is the ext2 slot (EXT2_FD_BASE + i).
    Ext2,
    /// Anonymous pipe end; `raw_fd` is the pipe's raw fd, `writable` tells direction.
    Pipe,
    /// /dev/null — writes discard, reads return EOF.
    DevNull,
    /// /dev/zero — reads give zeros; writes discard.
    DevZero,
    /// /dev/random and /dev/urandom — reads give random bytes; writes discard.
    DevRandom,
    /// /dev/tty  — reads come from stdin ring; writes go to console.
    DevTty,
    /// Open directory; its position is how much of the listing was returned.
    Dir,
    /// Socket, eventfd, timerfd, epoll or memfd; `raw_fd` is its id in `kobj`.
    Object,
    /// Internet socket; `raw_fd` is its number in `net::socket`.
    Internet,
}

// ── Open files ────────────────────────────────────────────────────────────
/// What descriptors made from one another by `dup` or `fork`, or sent through
/// a socket, have in common. For RamFS files and directories; the other
/// backends keep the like themselves.
struct OpenFile {
    refs:   u32,
    offset: usize,
    /// For a directory, its path, and what was in it when reading it began.
    path:   String,
    list:   Vec<u8>,
}

static mut OPEN_FILES: Vec<OpenFile> = Vec::new();

/// Record a new open file, held once. Returns the `raw_fd` that stands for it.
fn new_open_file(offset: usize, path: String) -> i32 {
    let files = unsafe { &mut *(&raw mut OPEN_FILES) };
    let file = OpenFile { refs: 1, offset, path, list: Vec::new() };
    match files.iter().position(|f| f.refs == 0) {
        Some(i) => { files[i] = file; i as i32 }
        None    => { files.push(file); files.len() as i32 - 1 }
    }
}

// ── Per-task file-descriptor entry ────────────────────────────────────────
/// A single open-file record stored inside a task's `FdTable`.
#[derive(Clone, Copy)]
pub struct FdEntry {
    pub backend:   FdBackend,
    /// RamFS: inode index. A file in memory that was in RamFS: 1 + the number of the
    /// `OpenFile` it still has, because its locks belong to that.
    pub inode_idx: usize,
    /// Which open file of the backend this is.
    pub raw_fd:    i32,
    pub writable:  bool,
    pub append:    bool,
    /// Close it when the program is replaced by another one (FD_CLOEXEC).
    /// Belongs to the descriptor, not to the open file.
    pub cloexec:   bool,
}

impl FdEntry {
    pub fn new(backend: FdBackend, raw_fd: i32, writable: bool) -> Self {
        Self { backend, inode_idx: 0, raw_fd, writable, append: false, cloexec: false }
    }

    fn open_file(&self) -> Option<&'static mut OpenFile> {
        if !matches!(self.backend, FdBackend::RamFS | FdBackend::Dir) { return None; }
        let files = unsafe { &mut *(&raw mut OPEN_FILES) };
        files.get_mut(self.raw_fd as usize)
    }

    /// The number of the `OpenFile` of a file that is or was in RamFS.
    pub fn ramfs_file(&self) -> Option<i32> {
        match self.backend {
            FdBackend::RamFS  => Some(self.raw_fd),
            FdBackend::Object => self.inode_idx.checked_sub(1).map(|n| n as i32),
            _ => None,
        }
    }

    /// Position in a RamFS file or directory listing.
    pub fn offset(&self) -> usize { self.open_file().map_or(0, |f| f.offset) }

    pub fn set_offset(&self, offset: usize) {
        if let Some(f) = self.open_file() { f.offset = offset; }
    }

    /// The listing of an open directory; `sys/files.rs` fills it.
    pub fn listing(&self) -> Option<&'static mut Vec<u8>> { self.open_file().map(|f| &mut f.list) }

    /// Path of an open directory.
    pub fn dir_path(&self) -> &'static str { self.open_file().map_or("", |f| &f.path) }

    /// The RamFS inode `removed` is gone, and had `data` in it. Those after it move up.
    /// Whoever has it open keeps it as a file in memory without a name, `file`, which is
    /// made when the first is found; they then share one position. False: there is no
    /// memory for that, and this is closed.
    pub fn after_removal(&mut self, removed: usize, data: &[u8], file: &mut Option<i32>) -> bool {
        use crate::kernel::kobj;
        if self.backend != FdBackend::RamFS || self.inode_idx < removed { return true; }
        if self.inode_idx > removed { self.inode_idx -= 1; return true; }
        let offset = self.offset();
        if file.is_none() && let Ok(id) = kobj::memory_file(false) {
            if data.is_empty() || unsafe { kobj::write(id, data) } == data.len() as i64 {
                kobj::seek(id, offset as i64, 0);
                *file = Some(id);
            } else { kobj::release(id); }
        }
        let Some(id) = *file else { self.release(); return false };
        (self.backend, self.raw_fd, self.inode_idx) = (FdBackend::Object, id, self.raw_fd as usize + 1);
        kobj::addref(id);
        true
    }

    /// Count another fd-table entry sharing this open file (dup, fork).
    pub fn addref(&self) {
        unsafe {
            match self.backend {
                FdBackend::Pipe  => crate::kernel::pipe::addref(self.raw_fd),
                FdBackend::Fat16 => crate::kernel::fat::addref(self.raw_fd),
                FdBackend::Ext2  => crate::kernel::ext2::addref(self.raw_fd),
                FdBackend::Object => {
                    crate::kernel::kobj::addref(self.raw_fd);
                    if let Some(n) = self.ramfs_file() { (&mut *(&raw mut OPEN_FILES))[n as usize].refs += 1; }
                }
                FdBackend::Internet => crate::kernel::net::socket::addref(self.raw_fd as i64),
                FdBackend::RamFS | FdBackend::Dir => {
                    if let Some(f) = self.open_file() { f.refs += 1; }
                }
                FdBackend::DevNull | FdBackend::DevZero | FdBackend::DevRandom | FdBackend::DevTty => {}
            }
        }
    }

    /// `release`, for a descriptor of the process `pid`.
    pub fn close(&self, pid: Pid) {
        super::locks::on_close(pid, self);
        self.release();
    }

    /// Drop this entry's hold on the open file; the last holder closes it.
    pub fn release(&self) {
        unsafe {
            match self.backend {
                FdBackend::Pipe  => { crate::kernel::pipe::close(self.raw_fd); }
                FdBackend::Fat16 => { crate::kernel::fat::close(self.raw_fd); }
                FdBackend::Ext2  => { crate::kernel::ext2::close(self.raw_fd); }
                FdBackend::Object => {
                    self.release_ramfs_file();
                    crate::kernel::kobj::release(self.raw_fd);
                }
                FdBackend::Internet => crate::kernel::net::socket::release(self.raw_fd as i64),
                FdBackend::RamFS | FdBackend::Dir => release_open_file(self.backend, self.raw_fd),
                FdBackend::DevNull | FdBackend::DevZero | FdBackend::DevRandom | FdBackend::DevTty => {}
            }
        }
    }
}

impl FdEntry {
    /// The part of `release` for the `OpenFile` of a file that was in RamFS.
    pub fn release_ramfs_file(&self) {
        if let Some(n) = self.ramfs_file() { release_open_file(FdBackend::RamFS, n); }
    }
}

fn release_open_file(backend: FdBackend, number: i32) {
    let files = unsafe { &mut *(&raw mut OPEN_FILES) };
    let Some(f) = files.get_mut(number as usize) else { return };
    f.refs = f.refs.saturating_sub(1);
    if f.refs == 0 {
        (f.path, f.list) = (String::new(), Vec::new());
        super::locks::on_last_close(backend, number);
    }
}

/// Whether a file in memory can grow so much. It is copied as it grows, and the rest of
/// the system needs memory too.
fn room_for(from: usize, to: usize) -> bool {
    let (used, total) = crate::kernel::paging_allocator::frame_stats();
    to <= from || to < total.saturating_sub(used) * 4096 / 2
}

// ── Per-task FD table ──────────────────────────────────────────────────────
/// Owned by each `Task`.  Holds up to `MAX_FD` open RamFS file descriptors.
///
/// FDs 0/1/2 (stdin/stdout/stderr) are reserved — `alloc_fd` never returns
/// them.  Their semantics are handled in `syscall_core.rs`.
#[derive(Clone)]
pub struct FdTable {
    pub entries: Entries,
}

/// `MAX_FD` entries. They take up memory once there is one to set.
#[derive(Clone)]
pub struct Entries(Vec<Option<FdEntry>>);

impl core::ops::Deref for Entries {
    type Target = [Option<FdEntry>];
    fn deref(&self) -> &Self::Target {
        static NONE: [Option<FdEntry>; MAX_FD] = [None; MAX_FD];
        if self.0.is_empty() { &NONE } else { &self.0 }
    }
}

impl core::ops::DerefMut for Entries {
    fn deref_mut(&mut self) -> &mut Self::Target {
        if self.0.is_empty() { self.0 = alloc::vec![None; MAX_FD]; }
        &mut self.0
    }
}

impl FdTable {
    /// Create an empty FD table (all slots vacant).
    pub const fn new() -> Self {
        Self { entries: Entries(Vec::new()) }
    }

    /// Find the lowest free FD slot >= 3.
    fn alloc_fd(&self) -> Option<usize> {
        (3..MAX_FD).find(|&i| self.entries[i].is_none())
    }

    /// Open `path` on `fs`, returning the new FD number or a negative error.
    pub fn open(&mut self, fs: &mut RamFs, path: &str, flags: u32) -> i64 {
        let writable = (flags & O_WRONLY != 0) || (flags & O_RDWR != 0);
        let create   = flags & O_CREAT  != 0;
        let truncate = flags & O_TRUNC  != 0;
        let append   = flags & O_APPEND != 0;

        let inode_idx = if let Some(idx) = fs.resolve(path) {
            if truncate && fs.inodes[idx].kind == NodeKind::File {
                fs.inodes[idx].data.clear();
            }
            idx
        } else if create {
            match fs.create_file(path) {
                Ok(idx) => idx,
                Err(_)  => return ENOENT,
            }
        } else {
            return ENOENT;
        };

        let fd = match self.alloc_fd() {
            Some(fd) => fd,
            None     => return EMFILE,
        };

        let initial_offset = if append { fs.inodes[inode_idx].data.len() } else { 0 };
        self.entries[fd] = Some(FdEntry {
            inode_idx,
            append,
            ..FdEntry::new(FdBackend::RamFS, new_open_file(initial_offset, String::new()), writable)
        });
        fd as i64
    }

    /// Give the open file `entry` the lowest free descriptor from `first` up.
    pub fn insert(&mut self, entry: FdEntry, first: usize) -> Option<usize> {
        let fd = (first..MAX_FD).find(|&i| self.entries[i].is_none())?;
        self.entries[fd] = Some(entry);
        Some(fd)
    }

    pub fn add(&mut self, entry: FdEntry) -> i64 {
        self.insert(entry, 3).map_or(EMFILE, |fd| fd as i64)
    }

    /// Allocate two FD slots backed by a raw pipe pair.  Returns `(read_slot, write_slot)`.
    pub fn open_pipe(&mut self, raw_read_fd: i32, raw_write_fd: i32) -> Option<(usize, usize)> {
        let rslot = self.insert(FdEntry::new(FdBackend::Pipe, raw_read_fd, false), 3)?;
        let Some(wslot) = self.insert(FdEntry::new(FdBackend::Pipe, raw_write_fd, true), 3) else {
            self.entries[rslot] = None; // the caller closes both pipe ends
            return None;
        };
        Some((rslot, wslot))
    }

    /// Allocate one FD slot backed by an internal FAT16 raw fd.
    pub fn open_fat(&mut self, fat_raw_fd: i32, writable: bool) -> i64 {
        self.add(FdEntry::new(FdBackend::Fat16, fat_raw_fd, writable))
    }

    /// Allocate one FD slot backed by an ext2 raw fd.
    pub fn open_ext2(&mut self, ext2_raw_fd: i32, writable: bool) -> i64 {
        self.add(FdEntry::new(FdBackend::Ext2, ext2_raw_fd, writable))
    }

    /// Allocate one FD slot for a /dev file.
    pub fn open_dev(&mut self, backend: FdBackend) -> i64 {
        self.add(FdEntry::new(backend, 0, backend != FdBackend::DevNull))
    }

    /// Allocate one FD slot for an open directory.
    pub fn open_dir(&mut self, path: &[u8]) -> i64 {
        let Some(fd) = self.alloc_fd() else { return EMFILE };
        let path = String::from(core::str::from_utf8(path).unwrap_or(""));
        self.entries[fd] = Some(FdEntry::new(FdBackend::Dir, new_open_file(0, path), false));
        fd as i64
    }

    /// Close `fd` of the process `pid`.  Runs backend-specific cleanup.
    pub fn close(&mut self, pid: Pid, fd: i32) -> i64 {
        if fd < 0 || fd as usize >= MAX_FD { return EBADF; }
        match self.entries[fd as usize].take() {
            // The first three are the terminal when nothing else is there.
            None if fd < 3 => 0,
            None    => EBADF,
            Some(e) => {
                e.close(pid);
                0
            }
        }
    }

    /// Close every fd from `first` up.  Used when a task exits or execs.
    pub fn close_from(&mut self, pid: Pid, first: usize) {
        if self.entries.0.is_empty() { return; }
        for slot in &mut self.entries[first..] {
            if let Some(e) = slot.take() { e.close(pid); }
        }
    }

    /// Close every fd that is marked close-on-exec.
    pub fn close_on_exec(&mut self, pid: Pid) {
        for slot in &mut self.entries.0 {
            if slot.is_some_and(|e| e.cloexec) { slot.take().unwrap().close(pid); }
        }
    }

    /// Read up to `buf.len()` bytes from `fd`.
    pub fn read_fd(&mut self, fs: &RamFs, fd: i32, buf: &mut [u8]) -> i64 {
        if fd < 0 || fd as usize >= MAX_FD { return EBADF; }
        let entry = match self.entries[fd as usize] {
            Some(e) => e,
            None    => return EBADF,
        };
        match entry.backend {
            FdBackend::Pipe => {
                return unsafe { crate::kernel::pipe::read(entry.raw_fd, buf) };
            }
            FdBackend::Fat16 => {
                return unsafe { crate::kernel::fat::read_fd(entry.raw_fd, buf) };
            }
            FdBackend::Ext2 => {
                return unsafe { crate::kernel::ext2::read_fd(entry.raw_fd, buf) };
            }
            FdBackend::DevNull => return 0,
            FdBackend::DevZero => { buf.fill(0); return buf.len() as i64; }
            FdBackend::DevRandom => return if crate::kernel::random::fill(buf) { buf.len() as i64 } else { super::EIO },
            FdBackend::DevTty  => {
                if buf.is_empty() { return 0; }
                return match crate::kernel::stdin::take() {
                    // Enter is `\n` here. A program that turned that off wants what the key sends:
                    // nano takes `\n` for Ctrl+J.
                    Some(b'\n') if !crate::kernel::tty::is_enter_newline() => { buf[0] = b'\r'; 1 }
                    Some(ch) => { buf[0] = ch; 1 }
                    None     => -6,
                };
            }
            FdBackend::Dir => return EISDIR,
            FdBackend::Object => return unsafe { crate::kernel::kobj::read(entry.raw_fd, buf) },
            FdBackend::Internet => return unsafe { crate::kernel::net::socket::sys_recv(entry.raw_fd as i64, buf.as_mut_ptr(), buf.len(), 0) },
            FdBackend::RamFS => {}
        }
        if entry.inode_idx >= fs.inodes.len() { return EBADF; }
        let inode = &fs.inodes[entry.inode_idx];
        if inode.kind != NodeKind::File { return EISDIR; }

        let available = inode.data.len().saturating_sub(entry.offset());
        if available == 0 { return 0; } // EOF

        let n = available.min(buf.len());
        buf[..n].copy_from_slice(&inode.data[entry.offset()..entry.offset() + n]);
        entry.set_offset(entry.offset() + n);
        n as i64
    }

    /// Write `buf` to `fd`.
    pub fn write_fd(&mut self, fs: &mut RamFs, fd: i32, buf: &[u8]) -> i64 {
        if fd < 0 || fd as usize >= MAX_FD { return EBADF; }
        let entry = match self.entries[fd as usize] {
            Some(e) => e,
            None    => return EBADF,
        };
        match entry.backend {
            FdBackend::Pipe  => {
                return unsafe { crate::kernel::pipe::write(entry.raw_fd, buf) };
            }
            FdBackend::Fat16 => {
                return unsafe { crate::kernel::fat::write_fd(entry.raw_fd, buf) };
            }
            FdBackend::Ext2 => {
                if !entry.writable { return EACCES; }
                return unsafe { crate::kernel::ext2::write_fd(entry.raw_fd, buf) };
            }
            FdBackend::DevNull | FdBackend::DevZero | FdBackend::DevRandom | FdBackend::DevTty => {
                // DevNull discards
                if entry.backend == FdBackend::DevTty {
                    crate::kernel::user_mode::console_write(buf);
                }
                return buf.len() as i64;
            }
            FdBackend::Dir => return EISDIR,
            FdBackend::Object if !entry.writable && crate::kernel::kobj::is_memory_file(entry.raw_fd) => return EBADF,
            FdBackend::Object => return unsafe { crate::kernel::kobj::write(entry.raw_fd, buf) },
            FdBackend::Internet => return unsafe { crate::kernel::net::socket::sys_send(entry.raw_fd as i64, buf.as_ptr(), buf.len(), 0) },
            FdBackend::RamFS => {}
        }
        if !entry.writable { return EACCES; }
        if entry.inode_idx >= fs.inodes.len() { return EBADF; }

        let inode = &mut fs.inodes[entry.inode_idx];
        if inode.kind != NodeKind::File { return EISDIR; }

        let offset = if entry.append { inode.data.len() } else { entry.offset() };
        let end = offset + buf.len();
        if !room_for(inode.data.len(), end) { return super::ENOSPC; }
        if offset == inode.data.len() {
            inode.data.extend_from_slice(buf);
        } else {
            // Writing past the end leaves a gap of zeros.
            if end > inode.data.len() { inode.data.resize(end, 0); }
            inode.data[offset..end].copy_from_slice(buf);
        }
        entry.set_offset(end);
        buf.len() as i64
    }

    /// Duplicate `old_fd` to `new_fd`.  Returns `new_fd` or negative error.
    /// `new_fd` 0–2 are allowed so that stdout/stdin can be redirected.
    pub fn dup2(&mut self, pid: Pid, old_fd: i32, new_fd: i32) -> i64 {
        if old_fd < 0 || old_fd as usize >= MAX_FD { return -5; }
        if new_fd < 0 || new_fd as usize >= MAX_FD { return -5; }
        match self.entries[old_fd as usize] {
            None    => -5,
            Some(e) => {
                // Addref below comes first: both may be the same open file.
                if old_fd == new_fd { return new_fd as i64; }
                e.addref();
                if let Some(old) = self.entries[new_fd as usize] { old.close(pid); }
                // The copy stays open across exec unless told otherwise.
                self.entries[new_fd as usize] = Some(FdEntry { cloexec: false, ..e });
                new_fd as i64
            }
        }
    }

    /// See `FdEntry::after_removal`.
    pub fn on_inode_removed(&mut self, removed_idx: usize, data: &[u8], file: &mut Option<i32>) {
        for slot in &mut self.entries.0 {
            if slot.as_mut().is_some_and(|e| !e.after_removal(removed_idx, data, file)) { *slot = None; }
        }
    }
}

// ── RamFs ─────────────────────────────────────────────────────────────────
/// The filesystem tree.  Owns only inodes — FD state lives in each task's
/// `FdTable` so it is naturally per-process.
pub struct RamFs {
    pub inodes: Vec<INode>,
}

impl RamFs {
    /// Build an empty filesystem and pre-populate standard directories/files.
    pub fn new() -> Self {
        let mut fs = Self { inodes: Vec::new() };

        // inode 0 = root directory
        fs.inodes.push(INode {
            name:       String::from("/"),
            parent_idx: ROOT_PARENT,
            kind:       NodeKind::Directory,
            data:       Vec::new(),
            mode:       0o755,
            uid:        1000,
            gid:        1000,
        });

        // Standard directories
        let _ = fs.create_dir("/etc");
        if let Ok(tmp) = fs.create_dir("/tmp") { fs.inodes[tmp].mode = 0o1777; }
        let _ = fs.create_dir("/home");
        let _ = fs.create_dir("/bin");
        let _ = fs.create_dir("/lib");

        // Pre-populated files
        let _ = fs.write_file("/etc/hostname", b"oxideos\n");
        let _ = fs.write_file("/etc/hosts", b"127.0.0.1\tlocalhost oxideos\n");
        // Who `getuid` says is there (`ssh` refuses to run for a user without a
        // name), and the owner of the system's files. Home is $HOME, see `env.rs`.
        let _ = fs.write_file("/etc/passwd", b"root:x:0:0:root:/:/bin/sh\noxide:x:1000:1000:OxideOS user:/:/bin/sh\n");
        let _ = fs.write_file("/etc/group", b"root:x:0:\noxide:x:1000:\n");
        let _ = fs.write_file("/etc/version",  crate::version::ETC_VERSION.as_bytes());
        let _ = fs.write_file(
            "/etc/motd",
            b"Welcome to OxideOS!\nType 'help' in the terminal for commands.\n",
        );

        fs
    }

    // ── Path helpers ──────────────────────────────────────────────────────

    /// Resolve an absolute path to an inode index.
    pub fn resolve(&self, path: &str) -> Option<usize> {
        if path == "/" || path.is_empty() {
            return Some(0);
        }
        let stripped = if path.starts_with('/') { &path[1..] } else { path };
        let mut cur = 0usize;
        for component in stripped.split('/') {
            if component.is_empty() { continue; }
            cur = self.find_child(cur, component)?;
        }
        Some(cur)
    }

    /// The absolute path of an inode.
    pub fn path_of(&self, mut idx: usize) -> String {
        let mut path = String::new();
        while self.inodes[idx].parent_idx != ROOT_PARENT {
            path.insert_str(0, &self.inodes[idx].name);
            path.insert(0, '/');
            idx = self.inodes[idx].parent_idx;
        }
        path
    }

    fn find_child(&self, parent_idx: usize, name: &str) -> Option<usize> {
        self.inodes.iter().position(|n| n.parent_idx == parent_idx && n.name == name)
    }

    /// Split "/foo/bar" → ("/foo", "bar").  Returns None for root.
    fn split_path(path: &str) -> Option<(&str, &str)> {
        let path = path.trim_end_matches('/');
        if path.is_empty() || path == "/" { return None; }
        match path.rfind('/') {
            Some(0)   => Some(("/", &path[1..])),
            Some(pos) => Some((&path[..pos], &path[pos + 1..])),
            None      => Some(("/", path)),
        }
    }

    // ── Directory operations ──────────────────────────────────────────────

    /// Create a directory.  Returns `EEXIST` if path already exists.
    pub fn create_dir(&mut self, path: &str) -> Result<usize, i64> {
        if self.resolve(path).is_some() { return Err(EEXIST); }
        let (parent_path, name) = Self::split_path(path).ok_or(EINVAL)?;
        let parent_idx = self.resolve(parent_path).ok_or(ENOENT)?;
        if self.inodes[parent_idx].kind != NodeKind::Directory { return Err(ENOTDIR); }
        let idx = self.inodes.len();
        self.inodes.push(INode {
            name:       String::from(name),
            parent_idx,
            kind:       NodeKind::Directory,
            data:       Vec::new(),
            mode:       0o755,
            uid:        1000,
            gid:        1000,
        });
        Ok(idx)
    }

    /// Write directory entries for `path` into `buf` as `<name>\n` (file)
    /// or `<name>/\n` (directory).  Returns bytes written, or negative error.
    pub fn read_dir_raw(&self, path: &str, buf: &mut [u8]) -> i64 {
        let dir_idx = match self.resolve(path) {
            Some(i) => i,
            None    => return -7, // ENOENT
        };
        if self.inodes[dir_idx].kind != NodeKind::Directory { return -1; } // EINVAL
        let mut pos = 0usize;
        for node in self.inodes.iter().filter(|n| n.parent_idx == dir_idx) {
            let name  = node.name.as_bytes();
            let trail = if node.kind == NodeKind::Directory { b"/" as &[u8] } else { b"" };
            let need  = name.len() + trail.len() + 1; // +1 for '\n'
            if pos + need > buf.len() { break; }
            buf[pos..pos + name.len()].copy_from_slice(name);
            pos += name.len();
            if !trail.is_empty() { buf[pos] = b'/'; pos += 1; }
            buf[pos] = b'\n'; pos += 1;
        }
        pos as i64
    }

    /// List a directory.  Returns `None` if path does not exist or is a file.
    pub fn list_dir(&self, path: &str) -> Option<Vec<(String, NodeKind)>> {
        let dir_idx = self.resolve(path)?;
        if self.inodes[dir_idx].kind != NodeKind::Directory { return None; }
        let entries = self.inodes.iter()
            .filter(|n| n.parent_idx == dir_idx)
            .map(|n| (n.name.clone(), n.kind))
            .collect();
        Some(entries)
    }

    // ── File operations ───────────────────────────────────────────────────

    /// Create or truncate a file.  Returns the inode index.
    pub fn create_file(&mut self, path: &str) -> Result<usize, i64> {
        if let Some(idx) = self.resolve(path) {
            if self.inodes[idx].kind == NodeKind::Directory { return Err(EISDIR); }
            self.inodes[idx].data.clear();
            return Ok(idx);
        }
        let (parent_path, name) = Self::split_path(path).ok_or(EINVAL)?;
        let parent_idx = self.resolve(parent_path).ok_or(ENOENT)?;
        if self.inodes[parent_idx].kind != NodeKind::Directory { return Err(ENOTDIR); }
        let idx = self.inodes.len();
        self.inodes.push(INode {
            name:       String::from(name),
            parent_idx,
            kind:       NodeKind::File,
            data:       Vec::new(),
            mode:       0o644,
            uid:        1000,
            gid:        1000,
        });
        Ok(idx)
    }

    /// Write `data` to a file, creating it if it does not exist.
    pub fn write_file(&mut self, path: &str, data: &[u8]) -> Result<(), i64> {
        let idx = self.create_file(path)?;
        self.inodes[idx].data.extend_from_slice(data);
        Ok(())
    }

    /// Append `data` to an existing file (creates it if needed).
    pub fn append_file(&mut self, path: &str, data: &[u8]) -> Result<(), i64> {
        if let Some(idx) = self.resolve(path) {
            if self.inodes[idx].kind != NodeKind::File { return Err(EISDIR); }
            self.inodes[idx].data.extend_from_slice(data);
            return Ok(());
        }
        self.write_file(path, data)
    }

    /// Read the full content of a file.
    pub fn read_file(&self, path: &str) -> Option<&[u8]> {
        let idx = self.resolve(path)?;
        if self.inodes[idx].kind != NodeKind::File { return None; }
        Some(&self.inodes[idx].data)
    }

    /// File size in bytes, or None if the path doesn't exist / is a dir.
    pub fn file_size(&self, path: &str) -> Option<usize> {
        let idx = self.resolve(path)?;
        if self.inodes[idx].kind != NodeKind::File { return None; }
        Some(self.inodes[idx].data.len())
    }

    /// Remove a file.  Directories must be removed with `remove_dir`.
    /// Returns the inode index of the removed entry so callers can call
    /// `FdTable::on_inode_removed(idx)` on all live tasks.
    pub fn remove_file(&mut self, path: &str) -> Result<usize, i64> {
        let idx = self.resolve(path).ok_or(ENOENT)?;
        if self.inodes[idx].kind == NodeKind::Directory { return Err(EISDIR); }
        Ok(self.remove_inode(idx))
    }

    /// Remove an empty directory. Returns its inode index, like `remove_file`.
    pub fn remove_dir(&mut self, path: &str) -> Result<usize, i64> {
        let idx = self.resolve(path).ok_or(ENOENT)?;
        if self.inodes[idx].kind != NodeKind::Directory { return Err(ENOTDIR); }
        if idx == 0 { return Err(EINVAL); }
        if self.inodes.iter().any(|n| n.parent_idx == idx) { return Err(super::ENOTEMPTY); }
        Ok(self.remove_inode(idx))
    }

    fn remove_inode(&mut self, idx: usize) -> usize {
        // Shift all inode parent references that are above the removed index.
        for inode in self.inodes.iter_mut() {
            if inode.parent_idx != ROOT_PARENT && inode.parent_idx > idx {
                inode.parent_idx -= 1;
            }
        }
        let gone = self.inodes.remove(idx);
        crate::kernel::scheduler::on_ramfs_inode_removed(idx, &gone.data);
        idx
    }

    /// Rename a file from `old_path` to `new_path`.
    /// Moves the file to a different directory if needed.
    pub fn rename(&mut self, old_path: &str, new_path: &str) -> Result<(), i64> {
        // Validate source.
        let _ = self.resolve(old_path).ok_or(ENOENT)?;
        if self.inodes[self.resolve(old_path).unwrap()].kind == NodeKind::Directory {
            return Err(EISDIR);
        }

        // If destination already exists, remove it first.
        if self.resolve(new_path).is_some() {
            let _ = self.remove_file(new_path)?;
        }

        // Re-resolve source (index may have changed after removal).
        let idx = self.resolve(old_path).ok_or(ENOENT)?;

        // Parse new path into (parent_dir, name).
        let (new_dir, new_name) = Self::split_path(new_path).ok_or(EINVAL)?;
        let new_parent = if new_dir == "/" || new_dir.is_empty() {
            0usize // root
        } else {
            self.resolve(new_dir).ok_or(ENOENT)?
        };

        // Update the inode in-place.
        self.inodes[idx].name  = String::from(new_name);
        self.inodes[idx].parent_idx = new_parent;
        Ok(())
    }

    /// Truncate a file to `length` bytes.
    #[allow(dead_code)]
    pub fn truncate(&mut self, path: &str, length: usize) -> Result<(), i64> {
        let idx = self.resolve(path).ok_or(ENOENT)?;
        if self.inodes[idx].kind == NodeKind::Directory { return Err(EISDIR); }
        self.inodes[idx].data.truncate(length);
        if length > self.inodes[idx].data.len() {
            self.inodes[idx].data.resize(length, 0);
        }
        Ok(())
    }

    /// Truncate an already-open inode by index.
    pub fn truncate_by_idx(&mut self, inode_idx: usize, length: usize) -> i64 {
        if self.inodes.get(inode_idx).is_some_and(|i| !room_for(i.data.len(), length)) { return super::ENOSPC; }
        if inode_idx < self.inodes.len() {
            self.inodes[inode_idx].data.truncate(length);
            if length > self.inodes[inode_idx].data.len() {
                self.inodes[inode_idx].data.resize(length, 0);
            }
        }
        0
    }

    /// Returns `true` if the path exists.
    pub fn exists(&self, path: &str) -> bool { self.resolve(path).is_some() }

    /// Returns `true` if the path exists and is a directory.
    pub fn is_dir(&self, path: &str) -> bool {
        self.resolve(path).map(|i| self.inodes[i].kind == NodeKind::Directory).unwrap_or(false)
    }
}

// ============================================================================
// GLOBAL SINGLETON
// ============================================================================

pub struct RamFsGlobal(UnsafeCell<Option<RamFs>>);

// Single-core hobby kernel – no concurrent access.
unsafe impl Sync for RamFsGlobal {}

impl RamFsGlobal {
    pub const fn new() -> Self { Self(UnsafeCell::new(None)) }

    /// Call once after the heap allocator is ready.
    pub unsafe fn init(&self) {
        *self.0.get() = Some(RamFs::new());
    }

    /// Get a mutable reference to the inner RamFs.
    pub unsafe fn get(&self) -> Option<&mut RamFs> {
        unsafe { (*self.0.get()).as_mut() }
    }
}

pub static RAMFS: RamFsGlobal = RamFsGlobal::new();
