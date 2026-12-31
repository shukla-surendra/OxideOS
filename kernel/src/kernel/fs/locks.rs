//! Locks on files, which programs ask for to keep out of each other's way. Nothing
//! else heeds them: who does not ask reads and writes as before.
//!
//! There are two kinds, which know nothing of each other, as on Linux:
//!
//! * records (`fcntl`): ranges of bytes, held by a process or, with the `OFD`
//!   commands, by an open file. Those of a process end when it closes any descriptor
//!   of the file.
//! * whole files (`flock`), held by an open file.
//!
//! What an open file holds ends with its last descriptor. The backends tell when that is.

extern crate alloc;
use alloc::vec::Vec;

use super::ramfs::{FdBackend, FdEntry, RAMFS};
use crate::kernel::kobj;
use crate::kernel::scheduler::{self, Pid, TaskState, SCHED};
use crate::kernel::smp::{current_proc, current_task};
use crate::kernel::{ext2, vfs};

/// The last byte a lock can cover, which also stands for "to the end, however long
/// the file gets".
pub const END: u64 = i64::MAX as u64;

/// Which file it is, whatever it is called and however often it is open.
#[derive(Clone, Copy, PartialEq, Eq)]
enum File {
    /// By its inode's number.
    Ext2(u32),
    /// By its inode's place in the table, which `on_inode_removed` keeps right.
    Ram(usize),
    /// A file in memory without a name in RamFS.
    Object(kobj::Id),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    Process(Pid),
    /// Backend and number of an open file.
    Open(FdBackend, i32),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind { Record, Whole }

#[derive(Clone, Copy)]
struct Lock {
    file:  File,
    kind:  Kind,
    owner: Owner,
    /// First and last byte.
    start: u64,
    end:   u64,
    /// Nobody else may have one, not even to read.
    write: bool,
}

/// Those of one owner, kind and file do not overlap, and are not next to one that is alike.
static mut LOCKS: Vec<Lock> = Vec::new();
fn locks() -> &'static mut Vec<Lock> { unsafe { &mut *(&raw mut LOCKS) } }

/// The lock that is in the way, for `F_GETLK`.
#[derive(Clone, Copy)]
pub struct Holder { pub owner: Owner, pub start: u64, pub end: u64, pub write: bool }

fn file_of(e: &FdEntry) -> Option<File> {
    match e.backend {
        FdBackend::Ext2  => unsafe { ext2::inode_of(e.raw_fd) }.map(File::Ext2),
        FdBackend::RamFS => Some(File::Ram(e.inode_idx)),
        FdBackend::Object if kobj::is_memory_file(e.raw_fd) => Some(File::Object(e.raw_fd)),
        FdBackend::Dir => match vfs::resolve(e.dir_path()) {
            vfs::Resolved::Ext2 { path }  => unsafe { ext2::stat(path) }.map(|s| File::Ext2(s.ino)),
            vfs::Resolved::RamFS { path } => unsafe { RAMFS.get() }?.resolve(path).map(File::Ram),
            _ => None,
        },
        _ => None,
    }
}

/// The running process, as an owner.
pub fn process() -> Owner { Owner::Process(scheduler::current_ids().0) }

/// The open file behind a descriptor, as an owner.
pub fn open_file(e: &FdEntry) -> Owner {
    match e.ramfs_file() {
        Some(file) => Owner::Open(FdBackend::RamFS, file),
        None => Owner::Open(e.backend, e.raw_fd),
    }
}

/// A lock of somebody else that does not go together with the wanted one.
pub fn conflict(e: &FdEntry, kind: Kind, owner: Owner, start: u64, end: u64, write: bool) -> Option<Holder> {
    if locks().is_empty() { return None; }
    let file = file_of(e)?;
    locks().iter()
        .filter(|l| l.file == file && l.kind == kind && l.owner != owner && l.start <= end && start <= l.end && (write || l.write))
        .min_by_key(|l| l.start)
        .map(|l| Holder { owner: l.owner, start: l.start, end: l.end, write: l.write })
}

/// Whether `owner` has a lock on the whole file, and one for writing.
pub fn whole(e: &FdEntry, owner: Owner) -> Option<bool> {
    let file = file_of(e)?;
    locks().iter().find(|l| l.file == file && l.kind == Kind::Whole && l.owner == owner).map(|l| l.write)
}

/// From `start` to `end`, `owner` has this lock from now on instead of what it had
/// there: one for writing or for reading, or `None`. The caller has seen that no other
/// is in the way.
pub fn set(e: &FdEntry, kind: Kind, owner: Owner, mut start: u64, mut end: u64, write: Option<bool>) {
    let Some(file) = file_of(e) else { return };
    let mut rest = Vec::new();
    let mut gave_up = false;
    locks().retain(|l| {
        if l.file != file || l.kind != kind || l.owner != owner { return true; }
        let same = write == Some(l.write);
        if l.end < start || end < l.start {
            if !same || l.end + 1 != start && end + 1 != l.start { return true; }
        }
        if same {
            // They become one.
            (start, end) = (start.min(l.start), end.max(l.end));
        } else {
            gave_up = true;
            if l.start < start { rest.push(Lock { end: start - 1, ..*l }); }
            if l.end > end { rest.push(Lock { start: end + 1, ..*l }); }
        }
        false
    });
    locks().append(&mut rest);
    if let Some(write) = write { locks().push(Lock { file, kind, owner, start, end, write }); }
    if gave_up { scheduler::wake_event_waiters(); }
}

fn drop_if(f: impl Fn(&Lock) -> bool) {
    let before = locks().len();
    locks().retain(|l| !f(l));
    if locks().len() != before { scheduler::wake_event_waiters(); }
}

// ── When they end ───────────────────────────────────────────────────────────

/// The process `pid` is about to close the descriptor `e`, one of maybe several for
/// this file. That ends its record locks there: POSIX wants it so.
pub fn on_close(pid: Pid, e: &FdEntry) {
    let owner = Owner::Process(pid);
    if !locks().iter().any(|l| l.owner == owner) { return; }
    if let Some(file) = file_of(e) { drop_if(|l| l.owner == owner && l.file == file); }
}

/// The process has ended. Its pid will be another's.
pub fn on_exit(pid: Pid) { drop_if(|l| l.owner == Owner::Process(pid)); }

/// The last descriptor of an open file is closed.
pub fn on_last_close(backend: FdBackend, number: i32) { drop_if(|l| l.owner == Owner::Open(backend, number)); }

/// The RamFS inode `removed` is gone, and those after it move up. Who has it open keeps
/// it as `file`, with its locks. `None`: nobody has, or there was no memory for that.
pub fn on_inode_removed(removed: usize, file: Option<kobj::Id>) {
    let before = locks().len();
    locks().retain_mut(|l| {
        match (l.file, file) {
            (File::Ram(i), _) if i > removed => l.file = File::Ram(i - 1),
            (File::Ram(i), Some(id)) if i == removed => l.file = File::Object(id),
            (File::Ram(i), None) => return i != removed,
            _ => {}
        }
        true
    });
    if locks().len() != before { scheduler::wake_event_waiters(); }
}

// ── Processes that wait for each other ──────────────────────────────────────

/// A task that waits for a record lock of the process `holder`. It may be over: then
/// the task waits no longer, or in another call than `call`.
struct Wait { task: usize, call: u64, holder: Pid }
static mut WAITS: Vec<Wait> = Vec::new();

/// `F_SETLKW`; no other command of `fcntl` waits, except the one for open files.
pub const SET_AND_WAIT: u64 = 7;

/// The running task is about to wait until `holder` gives up a lock, in the call with
/// the number `call`. False: it must not, because `holder` waits for this process, maybe
/// by way of others, and so they all would for ever.
pub fn may_wait_for(holder: Owner, call: u64) -> bool {
    let waits = unsafe { &mut *(&raw mut WAITS) };
    let tasks = unsafe { &(*(&raw const SCHED)).tasks };
    let (me, task) = unsafe { (current_proc(), current_task()) };
    waits.retain(|w| {
        let t = &tasks[w.task];
        w.task != task && matches!(t.state, TaskState::Event(_)) && t.ctx.call_number() == w.call && t.ctx.arg(1) == SET_AND_WAIT
    });
    // An open file may be shared by many, and any of them can give up its locks.
    let Owner::Process(holder) = holder else { return true };
    let mut next = holder;
    for _ in 0..=waits.len() {
        if next == tasks[me].pid { return false; }
        let Some(w) = waits.iter().find(|w| tasks[tasks[w.task].leader].pid == next) else { break };
        next = w.holder;
    }
    waits.push(Wait { task, call, holder });
    true
}
