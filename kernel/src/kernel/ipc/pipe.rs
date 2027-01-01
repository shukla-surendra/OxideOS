//! Anonymous in-kernel pipes for OxideOS.
//!
//! Provides up to 64 concurrent pipes. Their ends are known to the kernel as
//!   read  end of pipe N → 80 + N*2
//!   write end of pipe N → 81 + N*2
//! which are not a program's descriptors: those are slots of its `FdTable`.

extern crate alloc;
use alloc::vec::Vec;
use super::kobj::{self, Source};
use crate::kernel::scheduler::{self, Interest};

pub const PIPE_FD_BASE: i32 = 80;
const PIPE_COUNT: usize = 256;
/// Bytes a pipe holds, less one.
const PIPE_SIZE: usize = 64 * 1024;
/// A write of up to this much is never split.
const PIPE_BUF: usize = 4096;
/// What `write` says if there is no room, or too little for a write that is not to be split.
pub const FULL: i64 = -6;

struct Pipe {
    /// Allocated while the pipe is in use.
    buf:         Vec<u8>,
    head:        usize, // next read position
    tail:        usize, // next write position
    read_open:   bool,
    write_open:  bool,
    /// Reference counts: how many FD-table entries (or raw fds) reference each end.
    write_refs:  u32,
    read_refs:   u32,
    /// O_NONBLOCK, per end. Shared by every fd that refers to the end, as on Linux.
    write_nonblock: bool,
    read_nonblock:  bool,
    /// The file that stands for it, if it has a name (`mkfifo`).
    inode:       u32,
    /// Somebody opened one end and waits for the other.
    lonely:      bool,
    /// Counts what happened to the pipe, for edge-triggered epoll.
    version:     u32,
}

impl Pipe {
    const fn new() -> Self {
        Self {
            buf:        Vec::new(),
            head:       0,
            tail:       0,
            read_open:  false,
            write_open: false,
            write_refs: 0,
            read_refs:  0,
            write_nonblock: false,
            read_nonblock:  false,
            inode:      0,
            lonely:     false,
            version:    0,
        }
    }

    fn is_empty(&self) -> bool { self.head == self.tail }

    fn len(&self) -> usize { (self.tail + PIPE_SIZE - self.head) % PIPE_SIZE }

    fn available_write(&self) -> usize { PIPE_SIZE - 1 - self.len() }

    /// Something changed: whoever waits for the pipe should look again.
    fn changed(&mut self) {
        self.version = self.version.wrapping_add(1);
        let index = (self as *const Pipe as usize - &raw const PIPES as usize) / size_of::<Pipe>();
        scheduler::wake_waiting_for(Interest::pipe(index));
    }

    /// One end was closed for good.
    fn end_closed(&mut self, fd: i32) {
        kobj::forget(Source::Pipe(fd));
        if !self.read_open && !self.write_open { self.buf = Vec::new(); }
        self.changed();
    }
}

static mut PIPES: [Pipe; PIPE_COUNT] = [const { Pipe::new() }; PIPE_COUNT];

// ── FD helpers ─────────────────────────────────────────────────────────────

/// Returns true if `fd` belongs to the pipe FD range.
pub fn is_pipe_fd(fd: i32) -> bool {
    fd >= PIPE_FD_BASE && fd < PIPE_FD_BASE + (PIPE_COUNT as i32) * 2
}

fn pipe_index(fd: i32) -> usize { ((fd - PIPE_FD_BASE) / 2) as usize }
pub fn is_read_fd(fd: i32) -> bool { (fd - PIPE_FD_BASE) % 2 == 0 }

// ── Public API ─────────────────────────────────────────────────────────────

/// Returns true if a read would not have to wait: there is data, or every
/// writer is gone and the read reports end of file (for poll/select).
pub fn read_ready(raw_fd: i32) -> bool {
    if !is_pipe_fd(raw_fd) || !is_read_fd(raw_fd) { return false; }
    let idx = pipe_index(raw_fd);
    unsafe { !PIPES[idx].is_empty() || PIPES[idx].write_refs == 0 }
}

/// What to wait for, for something to happen to this pipe.
pub fn interest(fd: i32) -> Interest { if is_pipe_fd(fd) { Interest::pipe(pipe_index(fd)) } else { Interest::NONE } }

/// Bytes that can be read now.
pub fn available(fd: i32) -> usize {
    if !is_pipe_fd(fd) { return 0; }
    unsafe { (*(&raw const PIPES))[pipe_index(fd)].len() }
}

/// What `poll` says about a pipe end, and the count of changes to the pipe.
pub fn readiness(fd: i32) -> (u32, u32) {
    if !is_pipe_fd(fd) { return (kobj::NVAL, 0); }
    let p = unsafe { &(*(&raw const PIPES))[pipe_index(fd)] };
    let bits = if is_read_fd(fd) {
        (if p.is_empty() { 0 } else { kobj::IN }) | (if p.write_refs == 0 { kobj::HUP } else { 0 })
    } else if p.read_refs == 0 {
        kobj::OUT | kobj::ERR
    } else if p.available_write() >= PIPE_BUF {
        kobj::OUT
    } else { 0 };
    (bits, p.version)
}

/// Allocate a new pipe. Returns `(read_fd, write_fd)` on success.
pub unsafe fn alloc() -> Option<(i32, i32)> {
    let pipes = &raw mut PIPES;
    for i in 0..PIPE_COUNT {
        let p = &raw mut (*pipes)[i];
        if !(*p).read_open && !(*p).write_open {
            (*p).buf        = alloc::vec![0; PIPE_SIZE];
            (*p).head       = 0;
            (*p).tail       = 0;
            (*p).read_open  = true;
            (*p).write_open = true;
            (*p).read_refs  = 1;
            (*p).write_refs = 1;
            (*p).write_nonblock = false;
            (*p).read_nonblock  = false;
            (*p).inode  = 0;
            (*p).lonely = false;
            let read_fd  = PIPE_FD_BASE + (i as i32) * 2;
            let write_fd = read_fd + 1;
            return Some((read_fd, write_fd));
        }
    }
    None
}

fn named(inode: u32) -> Option<usize> {
    unsafe { (*(&raw const PIPES)).iter().position(|p| p.inode == inode && (p.read_open || p.write_open)) }
}

pub fn has_reader(inode: u32) -> bool { named(inode).is_some_and(|i| unsafe { PIPES[i].read_open }) }

/// Open an end of the pipe that the file `inode` stands for. It lasts as long as somebody
/// has an end of it open. `waits`: not without the other end; see `is_lonely`.
pub fn open_named(inode: u32, write: bool, waits: bool) -> Option<i32> {
    let i = match named(inode) {
        Some(i) => i,
        None => {
            let i = pipe_index(unsafe { alloc() }?.0);
            let p = unsafe { &mut (*(&raw mut PIPES))[i] };
            (p.inode, p.read_open, p.write_open, p.read_refs, p.write_refs) = (inode, false, false, 0, 0);
            i
        }
    };
    let p = unsafe { &mut (*(&raw mut PIPES))[i] };
    let (open, refs, other) = if write { (&mut p.write_open, &mut p.write_refs, p.read_open) } else { (&mut p.read_open, &mut p.read_refs, p.write_open) };
    *refs += 1;
    // Flags belong to an open file, but here to the end. The first who opens it sets them.
    if !*open { *(if write { &mut p.write_nonblock } else { &mut p.read_nonblock }) = !waits; }
    *open = true;
    p.lonely = !other && (p.lonely || waits);
    p.changed();
    Some(PIPE_FD_BASE + i as i32 * 2 + write as i32)
}

/// Whether this end was opened and the other one not since then.
pub fn is_lonely(fd: i32) -> bool { is_pipe_fd(fd) && unsafe { PIPES[pipe_index(fd)].lonely } }

/// Increment reference count for one end of a pipe (used when dup2'ing or forking).
pub unsafe fn addref(fd: i32) {
    if !is_pipe_fd(fd) { return; }
    let pipes = &raw mut PIPES;
    let p = &raw mut (*pipes)[pipe_index(fd)];
    if is_read_fd(fd) {
        (*p).read_refs = (*p).read_refs.saturating_add(1);
    } else {
        (*p).write_refs = (*p).write_refs.saturating_add(1);
    }
}

/// Set or clear O_NONBLOCK on one end of a pipe.
pub unsafe fn set_nonblock(fd: i32, on: bool) {
    if !is_pipe_fd(fd) { return; }
    let pipes = &raw mut PIPES;
    let p = &raw mut (*pipes)[pipe_index(fd)];
    if is_read_fd(fd) { (*p).read_nonblock = on } else { (*p).write_nonblock = on }
}

pub unsafe fn is_nonblock(fd: i32) -> bool {
    if !is_pipe_fd(fd) { return false; }
    let pipes = &raw const PIPES;
    let p = &raw const (*pipes)[pipe_index(fd)];
    if is_read_fd(fd) { (*p).read_nonblock } else { (*p).write_nonblock }
}

/// True if a write of `len` bytes to pipe end `fd` should wait: a reader still
/// exists but there isn't room. Writes that fit in an empty pipe are
/// all-or-nothing, so callers that ignore short writes don't lose data; larger
/// ones wait only while the pipe is completely full.
pub unsafe fn write_would_block(fd: i32, len: usize) -> bool {
    if !is_pipe_fd(fd) || is_read_fd(fd) || len == 0 { return false; }
    let pipes = &raw const PIPES;
    let p = &raw const (*pipes)[pipe_index(fd)];
    if !(*p).write_open || !(*p).read_open || (*p).write_nonblock { return false; }
    let avail = (*p).available_write();
    avail == 0 || (len <= PIPE_BUF && avail < len)
}

/// True if a read from pipe end `fd` should wait: the pipe is empty but a
/// writer still holds it open.
pub unsafe fn read_would_block(fd: i32) -> bool {
    if !is_pipe_fd(fd) || !is_read_fd(fd) { return false; }
    let pipes = &raw const PIPES;
    let p = &raw const (*pipes)[pipe_index(fd)];
    (*p).read_open && !(*p).read_nonblock && (*p).is_empty() && (*p).write_refs > 0
}

/// Write bytes to a pipe's write end. Returns bytes written or negative error.
/// Never waits: the syscall layer does that, using `write_would_block`.
pub unsafe fn write(fd: i32, data: &[u8]) -> i64 {
    if !is_pipe_fd(fd) || is_read_fd(fd) { return -5; } // EBADF
    let pipes = &raw mut PIPES;
    let p = &raw mut (*pipes)[pipe_index(fd)];
    if !(*p).write_open { return -5; }
    if !(*p).read_open { return -32; } // EPIPE: no reader left
    let room = (*p).available_write();
    if room < data.len() && (room == 0 || data.len() <= PIPE_BUF) { return FULL; }

    let mut written = 0usize;
    for &byte in data {
        if (*p).available_write() == 0 { break; }
        let next = ((*p).tail + 1) % PIPE_SIZE;
        let at = (*p).tail;
        (&mut (*p).buf)[at] = byte;
        (*p).tail = next;
        written += 1;
    }
    if written > 0 { (*p).changed(); }
    written as i64
}

/// Read bytes from a pipe's read end. Returns bytes read, 0 for EOF, or negative error.
pub unsafe fn read(fd: i32, buf: &mut [u8]) -> i64 {
    if !is_pipe_fd(fd) || !is_read_fd(fd) { return -5; } // EBADF
    let pipes = &raw mut PIPES;
    let p = &raw mut (*pipes)[pipe_index(fd)];
    if !(*p).read_open { return -5; }
    if (*p).is_empty() {
        // No write end holders remain → EOF
        if (*p).write_refs == 0 { return 0; }
        return -6; // EAGAIN
    }

    let mut read = 0usize;
    while read < buf.len() && !(*p).is_empty() {
        buf[read] = (&(*p).buf)[(*p).head];
        (*p).head = ((*p).head + 1) % PIPE_SIZE;
        read += 1;
    }
    if read > 0 { (*p).changed(); }
    read as i64
}

/// Close (decref) one end of a pipe. Marks the end closed when refs reach 0.
pub unsafe fn close(fd: i32) -> i64 {
    if !is_pipe_fd(fd) { return -5; }
    let pipes = &raw mut PIPES;
    let p = &raw mut (*pipes)[pipe_index(fd)];
    if is_read_fd(fd) {
        if (*p).read_refs > 0 { (*p).read_refs -= 1; }
        if (*p).read_refs == 0 { (*p).read_open = false; (*p).end_closed(fd); }
    } else {
        if (*p).write_refs > 0 { (*p).write_refs -= 1; }
        if (*p).write_refs == 0 { (*p).write_open = false; (*p).end_closed(fd); }
    }
    0
}
