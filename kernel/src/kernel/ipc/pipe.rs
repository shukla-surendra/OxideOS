//! Anonymous in-kernel pipes for OxideOS.
//!
//! Provides up to 8 concurrent pipes. File descriptor assignment:
//!   read  end of pipe N → FD  80 + N*2
//!   write end of pipe N → FD  81 + N*2
//!
//! Range is therefore FDs 80-95 (16 FDs for 8 pipes).

pub const PIPE_FD_BASE: i32 = 80;
const PIPE_COUNT: usize = 8;
const PIPE_BUF: usize = 4096;

struct Pipe {
    buf:         [u8; PIPE_BUF],
    head:        usize, // next read position
    tail:        usize, // next write position
    read_open:   bool,
    write_open:  bool,
    /// Reference counts: how many FD-table entries (or raw fds) reference each end.
    write_refs:  u8,
    read_refs:   u8,
    /// O_NONBLOCK, per end. Shared by every fd that refers to the end, as on Linux.
    write_nonblock: bool,
    read_nonblock:  bool,
}

impl Pipe {
    const fn new() -> Self {
        Self {
            buf:        [0; PIPE_BUF],
            head:       0,
            tail:       0,
            read_open:  false,
            write_open: false,
            write_refs: 0,
            read_refs:  0,
            write_nonblock: false,
            read_nonblock:  false,
        }
    }

    fn is_empty(&self) -> bool { self.head == self.tail }

    fn len(&self) -> usize { (self.tail + PIPE_BUF - self.head) % PIPE_BUF }

    fn available_write(&self) -> usize { PIPE_BUF - 1 - self.len() }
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

/// Allocate a new pipe. Returns `(read_fd, write_fd)` on success.
pub unsafe fn alloc() -> Option<(i32, i32)> {
    let pipes = &raw mut PIPES;
    for i in 0..PIPE_COUNT {
        let p = &raw mut (*pipes)[i];
        if !(*p).read_open && !(*p).write_open {
            (*p).head       = 0;
            (*p).tail       = 0;
            (*p).read_open  = true;
            (*p).write_open = true;
            (*p).read_refs  = 1;
            (*p).write_refs = 1;
            (*p).write_nonblock = false;
            (*p).read_nonblock  = false;
            let read_fd  = PIPE_FD_BASE + (i as i32) * 2;
            let write_fd = read_fd + 1;
            return Some((read_fd, write_fd));
        }
    }
    None
}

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
    avail == 0 || (len < PIPE_BUF && avail < len)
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
    if !data.is_empty() && (*p).available_write() == 0 { return -6; } // EAGAIN

    let mut written = 0usize;
    for &byte in data {
        if (*p).available_write() == 0 { break; }
        let next = ((*p).tail + 1) % PIPE_BUF;
        (*p).buf[(*p).tail] = byte;
        (*p).tail = next;
        written += 1;
    }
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
        buf[read] = (*p).buf[(*p).head];
        (*p).head = ((*p).head + 1) % PIPE_BUF;
        read += 1;
    }
    read as i64
}

/// Close (decref) one end of a pipe. Marks the end closed when refs reach 0.
pub unsafe fn close(fd: i32) -> i64 {
    if !is_pipe_fd(fd) { return -5; }
    let pipes = &raw mut PIPES;
    let p = &raw mut (*pipes)[pipe_index(fd)];
    if is_read_fd(fd) {
        if (*p).read_refs > 0 { (*p).read_refs -= 1; }
        if (*p).read_refs == 0 { (*p).read_open = false; }
    } else {
        if (*p).write_refs > 0 { (*p).write_refs -= 1; }
        if (*p).write_refs == 0 { (*p).write_open = false; }
    }
    0
}
