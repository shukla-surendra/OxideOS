//! Kernel objects that a descriptor can stand for, besides files and pipes:
//! Unix sockets, event counters (eventfd), timers (timerfd), sets of watched
//! descriptors (epoll), files that live in memory only (memfd), and the ends of
//! pseudo-terminals (`pty.rs`).
//!
//! An object lives as long as something holds it: a slot of a descriptor
//! table, a message on its way through a socket, or a listener's queue. Nothing
//! here waits. A call that would have to returns `EAGAIN`, and `sys/linux.rs`
//! parks the task until `wake_event_waiters` announces a change.
//!
//! All of this runs with interrupts off on the only processor, so the table
//! needs no lock.

extern crate alloc;
use alloc::{boxed::Box, collections::VecDeque, string::String, vec::Vec};

use super::{pcm, pty};
use crate::kernel::fs::ramfs::{FdBackend, FdEntry};
use crate::kernel::fs::watch::Watcher;
use crate::kernel::paging_allocator as pa;
use crate::kernel::scheduler::{wake_event_waiters, wake_waiting_for, Interest};
use crate::kernel::timer::get_ticks;

// ── Error numbers (Linux's) ─────────────────────────────────────────────────

pub const EPERM:        i64 = -1;
pub const ENOENT:       i64 = -2;
pub const EBADF:        i64 = -9;
pub const EAGAIN:       i64 = -11;
pub const EEXIST:       i64 = -17;
pub const EINVAL:       i64 = -22;
pub const ENFILE:       i64 = -23;
pub const ENOSPC:       i64 = -28;
pub const ENOTTY:       i64 = -25;
pub const ESPIPE:       i64 = -29;
pub const EPIPE:        i64 = -32;
pub const ELOOP:        i64 = -40;
pub const ENOTSOCK:     i64 = -88;
pub const EMSGSIZE:     i64 = -90;
pub const EPROTOTYPE:   i64 = -91;
pub const EOPNOTSUPP:   i64 = -95;
pub const ECONNRESET:   i64 = -104;
pub const EISCONN:      i64 = -106;
pub const ENOTCONN:     i64 = -107;
pub const ECONNREFUSED: i64 = -111;

// ── What `poll` and `epoll` report ──────────────────────────────────────────

pub const IN:    u32 = 0x001;
pub const OUT:   u32 = 0x004;
pub const ERR:   u32 = 0x008;
pub const HUP:   u32 = 0x010;
/// `poll` only: not an open descriptor.
pub const NVAL:  u32 = 0x020;
/// The other side will send no more.
pub const RDHUP: u32 = 0x2000;

const ONESHOT: u32 = 1 << 30;
const EDGE:    u32 = 1 << 31;

// ── The object table ────────────────────────────────────────────────────────

/// Index of an object in the table; `FdEntry::raw_fd` of its descriptors.
pub type Id = i32;

const MAX_OBJECTS: usize = 4096;

struct Object {
    refs:     u32,
    /// O_NONBLOCK. Shared by all descriptors of the object, as on Linux.
    nonblock: bool,
    /// Counts what happened to it, for edge-triggered epoll.
    version:  u32,
    kind:     Kind,
}

enum Kind {
    Unix(Box<Unix>),
    Event { count: u64, semaphore: bool },
    Timer(Timer),
    Epoll { watches: Vec<Watch>, next: usize },
    Memory(Memory),
    /// An end of a pseudo-terminal: its number, and whether this is the master.
    Pty(usize, bool),
    /// Something open that plays sound, by its number, or else the sound card itself.
    Sound(Option<usize>),
    /// `signalfd`: the blocked signals that whoever reads takes from its own.
    Signals(u64),
    /// `inotify`
    Watcher(Watcher),
}

static mut OBJECTS: Vec<Option<Object>> = Vec::new();

fn objects() -> &'static mut Vec<Option<Object>> { unsafe { &mut *(&raw mut OBJECTS) } }

fn get(id: Id) -> Option<&'static mut Object> { objects().get_mut(id as usize)?.as_mut() }

fn unix(id: Id) -> Option<&'static mut Unix> {
    match &mut get(id)?.kind { Kind::Unix(u) => Some(u), _ => None }
}

/// Add an object with one holder: the caller.
fn create(kind: Kind) -> Result<Id, i64> {
    let object = Some(Object { refs: 1, nonblock: false, version: 0, kind });
    let table = objects();
    if let Some(i) = table.iter().position(|o| o.is_none()) {
        table[i] = object;
        return Ok(i as Id);
    }
    if table.len() == MAX_OBJECTS { return Err(ENFILE); }
    table.push(object);
    Ok(table.len() as Id - 1)
}

pub fn addref(id: Id) {
    if let Some(o) = get(id) { o.refs += 1; }
}

/// Drop one hold on an object. The last one ends it, and with it the holds that
/// it had on others. Those are worked off in a list, because a chain of sockets
/// sent through one another can be longer than the stack is deep.
pub fn release(id: Id) {
    let mut todo = alloc::vec![FdEntry::new(FdBackend::Object, id, true)];
    while let Some(entry) = todo.pop() {
        if entry.backend != FdBackend::Object { entry.release(); continue; }
        entry.release_ramfs_file();
        let id = entry.raw_fd;
        let Some(object) = get(id) else { continue };
        object.refs -= 1;
        if object.refs > 0 { continue; }
        let Some(object) = objects()[id as usize].take() else { continue };
        forget(Source::Object(id));
        crate::kernel::fs::locks::on_last_close(FdBackend::Object, id);
        match object.kind {
            Kind::Unix(socket) => end_socket(id, *socket, &mut todo),
            Kind::Memory(m) => for frame in m.frames { if frame != 0 { pa::release_frame(frame); } },
            Kind::Pty(n, true)  => pty::close_master(n),
            Kind::Pty(n, false) => pty::close_slave(n),
            Kind::Sound(Some(n)) => pcm::close(n),
            _ => {}
        }
        wake_event_waiters();
    }
}

/// Something happened to the object: whoever waits for it should look.
fn changed(id: Id) {
    if let Some(o) = get(id) { o.version = o.version.wrapping_add(1); }
    wake_waiting_for(Interest::object(id));
}

pub fn is_nonblock(id: Id) -> bool { get(id).is_some_and(|o| o.nonblock) }

pub fn set_nonblock(id: Id, on: bool) {
    if let Some(o) = get(id) { o.nonblock = on; }
}

/// The RamFS inode at `removed` is gone: descriptors on their way through
/// sockets are treated like those in tables (`FdTable::on_inode_removed`).
pub fn on_inode_removed(removed: usize, data: &[u8], file: &mut Option<Id>) {
    for object in objects().iter_mut().flatten() {
        let Kind::Unix(socket) = &mut object.kind else { continue };
        for packet in &mut socket.inbox {
            packet.fds.retain_mut(|e| e.after_removal(removed, data, file));
        }
    }
}

/// For `fstat`: the kind of file, with its permissions, and the size.
pub fn mode_and_size(id: Id) -> (u32, u64) {
    match get(id).map(|o| &o.kind) {
        Some(Kind::Unix(_))   => (S_IFSOCK | 0o777, 0),
        Some(Kind::Memory(m)) => (0o100777, m.size),
        Some(Kind::Sound(_))  => (0o020666, 0),
        _ => (0o600, 0),
    }
}
pub const S_IFSOCK: u32 = 0o140000;

/// Read without waiting. A socket also takes messages with `receive`.
pub unsafe fn read(id: Id, buf: &mut [u8]) -> i64 {
    let Some(object) = get(id) else { return EBADF };
    match &mut object.kind {
        Kind::Unix(_) => match receive(id, &mut [buf], false) {
            Ok(message) => { let n = message.len as i64; discard(message.fds); n }
            Err(e) => e,
        },
        Kind::Event { count, semaphore } => {
            if buf.len() < 8 { return EINVAL; }
            if *count == 0 { return EAGAIN; }
            let value = if *semaphore { 1 } else { *count };
            *count -= value;
            buf[..8].copy_from_slice(&value.to_ne_bytes());
            changed(id);
            8
        }
        Kind::Timer(t) => {
            if buf.len() < 8 { return EINVAL; }
            let value = t.expirations();
            if value == 0 { return EAGAIN; }
            t.acknowledge(value);
            buf[..8].copy_from_slice(&value.to_ne_bytes());
            8
        }
        Kind::Memory(m) => {
            let n = m.read(m.pos, buf);
            m.pos += n as u64;
            n as i64
        }
        Kind::Pty(n, master) => pty::read(*n, *master, buf),
        Kind::Epoll { .. } => EINVAL,
        Kind::Watcher(w) => w.read(buf).map_or(EAGAIN, |n| if n == 0 { EINVAL } else { n as i64 }),
        Kind::Sound(_) => EAGAIN, // events of the card, which has none
        Kind::Signals(set) => {
            // struct signalfd_siginfo: who sent it is not noted.
            const SIZE: usize = 128;
            if buf.len() < SIZE { return EINVAL; }
            let mut done = 0;
            for to in buf.chunks_exact_mut(SIZE) {
                let Some(signum) = crate::kernel::scheduler::take_blocked_signal(*set) else { break };
                to.fill(0);
                to[..4].copy_from_slice(&(signum as u32).to_ne_bytes());
                done += SIZE;
            }
            if done == 0 { EAGAIN } else { done as i64 }
        }
    }
}

/// Write without waiting. A socket also takes messages with `send`.
pub unsafe fn write(id: Id, buf: &[u8]) -> i64 {
    let Some(object) = get(id) else { return EBADF };
    match &mut object.kind {
        Kind::Unix(_) => send(id, &[buf], &[], None, Credentials::current()),
        Kind::Event { count, .. } => {
            let Some(value) = buf.first_chunk().map(|b| u64::from_ne_bytes(*b)) else { return EINVAL };
            if value == u64::MAX { return EINVAL; }
            let Some(sum) = count.checked_add(value).filter(|&s| s < u64::MAX) else { return EAGAIN };
            *count = sum;
            changed(id);
            8
        }
        Kind::Memory(m) => {
            let r = m.write(m.pos, buf);
            if r > 0 { m.pos += r as u64; }
            r
        }
        Kind::Pty(n, master) => pty::write(*n, *master, buf),
        Kind::Timer(_) | Kind::Epoll { .. } | Kind::Sound(_) | Kind::Signals(_) | Kind::Watcher(_) => EINVAL,
    }
}

// ── Unix sockets ────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SocketType { Stream = 1, Datagram = 2, Packets = 5 }

/// Who sent a message or made a connection (`struct ucred`).
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct Credentials { pub pid: u32, pub uid: u32, pub gid: u32 }

impl Credentials {
    pub const UNKNOWN: Self = Self { pid: 0, uid: 65534, gid: 65534 };

    /// As `struct ucred` lies in memory.
    pub fn to_bytes(self) -> [u8; 12] { unsafe { core::mem::transmute(self) } }

    pub fn current() -> Self {
        use crate::kernel::scheduler::SCHED;
        use crate::kernel::smp::current_proc;
        let (uid, gid) = crate::kernel::proc::ids::effective();
        Self {
            pid: unsafe { (*(&raw const SCHED)).tasks[current_proc()].pid as u32 },
            uid,
            gid,
        }
    }
}

/// Bytes that may be under way to a socket.
pub const BUFFER: usize = 208 * 1024;
/// Bytes that may be under way to all sockets together. They are on the kernel's
/// heap, which a program that never reads must not use up.
const ALL_BUFFERS: usize = 16 * 1024 * 1024;
static mut ALL_QUEUED: usize = 0;

/// Messages that may be; empty ones take no other room.
const MAX_PACKETS: usize = 1024;

struct Packet {
    data:  Vec<u8>,
    /// How much of `data` was read already (streams only).
    start: usize,
    /// Descriptors sent along. The packet holds the open files.
    fds:   Vec<FdEntry>,
    /// Address of the sender, as `Unix::name`.
    from:  Vec<u8>,
    by:    Credentials,
}

struct Unix {
    kind:       SocketType,
    /// The address as the program gave it, without the family; empty: none.
    name:       Vec<u8>,
    /// What others find it by: the absolute path of the socket file, or the
    /// abstract name with its leading zero byte.
    key:        Option<Vec<u8>>,
    /// For a listener: connections not yet accepted, and how many may wait.
    pending:    Option<(VecDeque<Id>, usize)>,
    peer:       Option<Id>,
    /// Had a peer at some point.
    connected:  bool,
    peer_by:    Credentials,
    inbox:      VecDeque<Packet>,
    /// Bytes in `inbox`.
    queued:     usize,
    /// Nothing more will come in; nothing more can go out.
    in_closed:  bool,
    out_closed: bool,
    /// To be reported by the next call, once.
    error:      i64,
    options:    SocketOptions,
}

#[derive(Clone, Copy, Default)]
pub struct SocketOptions {
    /// Tell the receiver who sent each message (SO_PASSCRED).
    pub pass_credentials: bool,
    /// Ticks that a receive or send waits at most; 0 = as long as it takes.
    pub receive_timeout:  u64,
    pub send_timeout:     u64,
}

impl Unix {
    fn new(kind: SocketType) -> Self {
        Self {
            kind, name: Vec::new(), key: None, pending: None, peer: None, connected: false,
            peer_by: Credentials::UNKNOWN, inbox: VecDeque::new(), queued: 0,
            in_closed: false, out_closed: false, error: 0, options: SocketOptions::default(),
        }
    }

    fn room(&self) -> usize {
        if self.inbox.len() >= MAX_PACKETS { return 0; }
        let all = ALL_BUFFERS.saturating_sub(unsafe { ALL_QUEUED });
        BUFFER.saturating_sub(self.queued).min(all)
    }

    fn count(&mut self, came: usize, went: usize) {
        self.queued = self.queued + came - went;
        unsafe { ALL_QUEUED = ALL_QUEUED + came - went; }
    }

    fn take_error(&mut self) -> i64 { core::mem::take(&mut self.error) }

    fn join(&mut self, peer: Id, by: Credentials) {
        self.peer = Some(peer);
        self.peer_by = by;
        self.connected = true;
    }
}

pub fn is_socket(id: Id) -> bool { unix(id).is_some() }

pub fn socket(kind: SocketType) -> Result<Id, i64> { create(Kind::Unix(Box::new(Unix::new(kind)))) }

/// Two sockets connected to each other.
pub fn socket_pair(kind: SocketType) -> Result<(Id, Id), i64> {
    let a = socket(kind)?;
    let b = socket(kind).inspect_err(|_| release(a))?;
    let by = Credentials::current();
    unix(a).unwrap().join(b, by);
    unix(b).unwrap().join(a, by);
    Ok((a, b))
}

fn find_by_key(key: &[u8]) -> Option<Id> {
    objects().iter().position(|o| matches!(o, Some(Object { kind: Kind::Unix(s), .. })
        if s.key.as_deref() == Some(key))).map(|i| i as Id)
}

/// Whether a socket has the address `key`: an absolute path, or an abstract
/// name, which begins with a zero byte.
pub fn is_bound(key: &[u8]) -> bool { find_by_key(key).is_some() }

/// The file at `path` was removed: nobody can connect to the socket any more.
pub fn on_unlink(path: &str) {
    if let Some(socket) = find_by_key(path.as_bytes()).and_then(unix) { socket.key = None; }
}

pub fn has_name(id: Id) -> bool { unix(id).is_some_and(|s| !s.name.is_empty()) }

/// Give the socket an address. For one that is a path, the caller made the file.
pub fn bind(id: Id, name: &[u8], key: Vec<u8>) -> i64 {
    let Some(socket) = unix(id) else { return ENOTSOCK };
    socket.name = name.into();
    socket.key  = Some(key);
    0
}

pub fn listen(id: Id, backlog: usize) -> i64 {
    let Some(socket) = unix(id) else { return ENOTSOCK };
    if socket.kind == SocketType::Datagram { return EOPNOTSUPP; }
    if socket.name.is_empty() || socket.connected { return EINVAL; }
    socket.peer_by = Credentials::current();
    match &mut socket.pending {
        Some((_, max)) => *max = backlog,
        None => socket.pending = Some((VecDeque::new(), backlog)),
    }
    0
}

/// Connect to the socket with address `key`. `EAGAIN`: too many are waiting to
/// be accepted there.
pub fn connect(id: Id, key: &[u8]) -> i64 {
    let Some(socket) = unix(id) else { return ENOTSOCK };
    let Some(target) = find_by_key(key) else { return ECONNREFUSED };
    let other = unix(target).unwrap();
    if other.kind != socket.kind { return EPROTOTYPE; }
    let me = Credentials::current();
    if socket.kind == SocketType::Datagram {
        socket.join(target, other.peer_by);
        return 0;
    }
    if socket.connected { return EISCONN; }
    if socket.pending.is_some() { return EINVAL; }
    let Some((pending, max)) = &mut other.pending else { return ECONNREFUSED };
    if pending.len() > *max { return EAGAIN; }

    // The other end exists from now on, whether it is accepted yet or not.
    let end = match self::socket(socket.kind) { Ok(end) => end, Err(e) => return e };
    let accepted = unix(end).unwrap();
    accepted.name = other.name.clone();
    accepted.join(id, me);
    socket.join(end, other.peer_by);
    pending.push_back(end);
    changed(target);
    changed(id);
    0
}

/// Take the next connection from a listener's queue. The caller holds it then.
pub fn accept(id: Id) -> Result<Id, i64> {
    let socket = unix(id).ok_or(ENOTSOCK)?;
    if socket.kind == SocketType::Datagram { return Err(EOPNOTSUPP); }
    let (pending, _) = socket.pending.as_mut().ok_or(EINVAL)?;
    let end = pending.pop_front().ok_or(EAGAIN)?;
    wake_event_waiters(); // there is room for another one
    Ok(end)
}

pub fn shutdown(id: Id, receiving: bool, sending: bool) -> i64 {
    let Some(socket) = unix(id) else { return ENOTSOCK };
    if !socket.connected { return ENOTCONN; }
    socket.in_closed  |= receiving;
    socket.out_closed |= sending;
    if let Some(peer) = socket.peer {
        if socket.kind != SocketType::Datagram {
            if let Some(p) = unix(peer) {
                p.in_closed  |= sending;
                p.out_closed |= receiving;
            }
        }
        changed(peer);
    }
    changed(id);
    0
}

/// Send one message, or as much of it as there is room for if the socket is a
/// stream. `to` is the key of the receiver, for a datagram that names one. The
/// message gets its own holds on the files in `fds`.
pub fn send(id: Id, data: &[&[u8]], fds: &[FdEntry], to: Option<&[u8]>, by: Credentials) -> i64 {
    let Some(socket) = unix(id) else { return ENOTSOCK };
    let stream = socket.kind == SocketType::Stream;
    let error = socket.take_error();
    if error != 0 { return error; }
    if socket.out_closed { return EPIPE; }
    let target = match to {
        Some(key) if socket.kind == SocketType::Datagram => match find_by_key(key) {
            Some(t) if unix(t).unwrap().kind == SocketType::Datagram => t,
            Some(_) => return EPROTOTYPE,
            None    => return ECONNREFUSED,
        },
        _ => match socket.peer {
            Some(peer) => peer,
            None if socket.connected && socket.kind != SocketType::Datagram => return EPIPE,
            None => return ENOTCONN,
        },
    };
    let from = socket.name.clone();
    let Some(receiver) = unix(target) else { return ECONNREFUSED };
    if receiver.in_closed { return EPIPE; }

    let total: usize = data.iter().map(|d| d.len()).sum();
    let room = receiver.room();
    let len = if stream {
        if total == 0 { return 0; }
        if room == 0 { return EAGAIN; }
        total.min(room)
    } else {
        if total > BUFFER { return EMSGSIZE; }
        if total > room || receiver.inbox.len() >= MAX_PACKETS { return EAGAIN; }
        total
    };

    // Small pieces of a stream are kept together.
    const JOIN: usize = 16 * 1024;
    let join = stream && fds.is_empty() && receiver.inbox.back()
        .is_some_and(|p| p.by == by && p.fds.is_empty() && p.data.len() + len <= JOIN);
    if !join {
        for entry in fds { entry.addref(); }
        receiver.inbox.push_back(Packet { data: Vec::with_capacity(len), start: 0, fds: fds.into(), from, by });
    }
    let packet = &mut receiver.inbox.back_mut().unwrap().data;
    let mut left = len;
    for part in data {
        let n = part.len().min(left);
        packet.extend_from_slice(&part[..n]);
        left -= n;
    }
    receiver.count(len, 0);
    changed(target);
    len as i64
}

pub struct Message {
    /// Bytes stored.
    pub len:  usize,
    /// Bytes there were, more than `len` if a datagram was cut off.
    pub full: usize,
    /// The caller holds these files now.
    pub fds:  Vec<FdEntry>,
    pub from: Vec<u8>,
    pub by:   Credentials,
}

/// Take the next message, or what there is of a stream, up to the size of
/// `out`. With `peek` it stays there. No bytes and no error: the end.
pub fn receive(id: Id, out: &mut [&mut [u8]], peek: bool) -> Result<Message, i64> {
    let socket = unix(id).ok_or(ENOTSOCK)?;
    let stream = socket.kind == SocketType::Stream;
    let mut message = Message {
        len: 0, full: 0, fds: Vec::new(), from: Vec::new(), by: Credentials::UNKNOWN,
    };
    if socket.inbox.is_empty() {
        let error = socket.take_error();
        if error != 0 { return Err(error); }
        if socket.in_closed { return Ok(message); }
        if stream && !socket.connected { return Err(EINVAL); }
        if socket.kind == SocketType::Packets && !socket.connected { return Err(ENOTCONN); }
        return Err(EAGAIN);
    }

    let size: usize = out.iter().map(|o| o.len()).sum();
    let (mut part, mut at) = (0, 0); // where in `out` the next byte goes
    let mut seen = 0;                // packets looked at with `peek`
    while let Some(packet) = socket.inbox.get_mut(seen) {
        if seen == 0 && message.full == 0 {
            message.by = packet.by;
            message.from = packet.from.clone();
        } else if packet.by != message.by { break; }

        let rest = &packet.data[packet.start..];
        let n = rest.len().min(size - message.len);
        let mut copied = 0;
        while copied < n {
            let space = &mut out[part][at..];
            if space.is_empty() { part += 1; at = 0; continue; }
            let k = space.len().min(n - copied);
            space[..k].copy_from_slice(&rest[copied..copied + k]);
            copied += k;
            at += k;
        }
        message.len  += n;
        message.full += if stream { n } else { rest.len() };

        // A stream ends its answer at the message that brought descriptors, so
        // that it is clear which bytes they belong to.
        let has_fds = !packet.fds.is_empty();
        let done = n == rest.len();
        // What goes: of a datagram also the part that did not fit.
        let gone = if stream { n } else { rest.len() };
        if peek {
            for e in &packet.fds { e.addref(); }
            message.fds = packet.fds.clone();
            seen += 1;
        } else {
            message.fds = core::mem::take(&mut packet.fds);
            if stream && !done {
                packet.start += n;
            } else {
                socket.inbox.pop_front();
            }
            socket.count(0, gone);
        }
        if !stream || !done || has_fds || message.len == size { break; }
    }

    if !peek {
        // There is room now for whoever sends here.
        match socket.kind {
            SocketType::Datagram => for (i, o) in objects().iter_mut().enumerate() {
                if let Some(Object { kind: Kind::Unix(s), version, .. }) = o {
                    if s.peer == Some(id) && i as Id != id { *version = version.wrapping_add(1); }
                }
            },
            _ => {
                if let Some(peer) = socket.peer { changed(peer); }
                return Ok(message);
            }
        }
        wake_event_waiters();
    }
    Ok(message)
}

/// Close files that came with a message and that nobody wants.
pub fn discard(fds: Vec<FdEntry>) { for e in fds { e.release(); } }

/// Bytes that the next reads would return (FIONREAD).
pub fn available(id: Id) -> usize {
    match get(id).map(|o| &o.kind) {
        Some(Kind::Unix(s)) if s.kind == SocketType::Stream => s.queued,
        Some(Kind::Unix(s)) => s.inbox.front().map_or(0, |p| p.data.len()),
        Some(Kind::Watcher(w)) => w.available(),
        _ => 0,
    }
}

/// Whether a stream has `len` bytes to read, or will never have.
pub fn has_all(id: Id, len: usize) -> bool {
    let Some(s) = unix(id) else { return true };
    s.kind != SocketType::Stream || s.queued >= len.min(BUFFER / 2) || s.in_closed || s.error != 0
        || s.inbox.iter().any(|p| !p.fds.is_empty())
}

/// The socket is gone, held by nobody. Its peer is told, and what was under way
/// to it goes to `todo` to be released.
fn end_socket(id: Id, mut socket: Unix, todo: &mut Vec<FdEntry>) {
    if let Some((pending, _)) = socket.pending.take() {
        todo.extend(pending.into_iter().map(|end| FdEntry::new(FdBackend::Object, end, true)));
    }
    let unread = !socket.inbox.is_empty();
    socket.count(0, socket.queued);
    for packet in socket.inbox { todo.extend(packet.fds); }
    for (i, object) in objects().iter_mut().enumerate() {
        let Some(Object { kind: Kind::Unix(other), version, .. }) = object else { continue };
        if other.peer != Some(id) || i as Id == id { continue; }
        other.peer = None;
        if other.kind == SocketType::Datagram {
            other.error = ECONNREFUSED;
        } else {
            other.in_closed = true;
            if unread { other.error = ECONNRESET; }
        }
        *version = version.wrapping_add(1);
    }
}

pub struct SocketInfo {
    pub kind:      SocketType,
    pub listening: bool,
    pub connected: bool,
    pub peer_by:   Credentials,
}

pub fn socket_info(id: Id) -> Option<SocketInfo> {
    let s = unix(id)?;
    Some(SocketInfo { kind: s.kind, listening: s.pending.is_some(), connected: s.connected, peer_by: s.peer_by })
}

pub fn socket_options(id: Id) -> Option<&'static mut SocketOptions> { Some(&mut unix(id)?.options) }

/// The error waiting to be reported (SO_ERROR), as a positive number.
pub fn take_error(id: Id) -> i64 { unix(id).map_or(0, |s| -s.take_error()) }

pub fn name(id: Id) -> Vec<u8> { unix(id).map_or(Vec::new(), |s| s.name.clone()) }

/// Address of the other end. `None`: there is none.
pub fn peer_name(id: Id) -> Option<Vec<u8>> { Some(name(unix(id)?.peer?)) }

fn socket_readiness(s: &Unix) -> u32 {
    let mut bits = if s.error != 0 { ERR } else { 0 };
    if let Some((pending, _)) = &s.pending {
        return if pending.is_empty() { bits } else { bits | IN };
    }
    if !s.inbox.is_empty() || s.in_closed || s.error != 0 { bits |= IN; }
    if s.kind == SocketType::Datagram {
        let full = s.peer.and_then(unix).is_some_and(|p| p.room() == 0);
        return if full { bits } else { bits | OUT };
    }
    if !s.connected { return bits | OUT | HUP; }
    if s.in_closed { bits |= RDHUP; }
    if s.peer.is_none() || (s.in_closed && s.out_closed) { bits |= HUP; }
    match s.peer.and_then(unix) {
        // Not for every few bytes that become free.
        Some(p) if !s.out_closed && p.room() < BUFFER / 4 => {}
        _ => bits |= OUT, // or an error, but the write won't wait
    }
    bits
}

// ── Pseudo-terminals ────────────────────────────────────────────────────────

/// A new terminal: its master (`/dev/ptmx`).
pub fn pty_master() -> Result<Id, i64> {
    let n = pty::create()?;
    create(Kind::Pty(n, true)).inspect_err(|_| pty::close_master(n))
}

/// Open the slave of terminal `n` (`/dev/pts/n`).
pub fn pty_slave(n: usize) -> Result<Id, i64> {
    pty::open_slave(n)?;
    create(Kind::Pty(n, false)).inspect_err(|_| pty::close_slave(n))
}

/// The terminal's number and whether this is its master, if it is an end of one.
pub fn pty(id: Id) -> Option<(usize, bool)> {
    match get(id)?.kind { Kind::Pty(n, master) => Some((n, master)), _ => None }
}

// ── Sound ───────────────────────────────────────────────────────────────────

/// Open `controlC0`, or else `pcmC0D0p`.
pub fn sound(card: bool) -> Result<Id, i64> {
    let n = if card { None } else { Some(pcm::open()?) };
    create(Kind::Sound(n)).inspect_err(|_| if let Some(n) = n { pcm::close(n) })
}

/// What of the sound card `id` stands for, if it does: see `Kind::Sound`.
pub fn sound_of(id: Id) -> Option<Option<usize>> {
    match get(id)?.kind { Kind::Sound(n) => Some(n), _ => None }
}

// ── Event counters ──────────────────────────────────────────────────────────

/// `signalfd`: a new one for the signals in `set`, or that `old` is for them now.
pub fn signals(old: Option<Id>, set: u64) -> Result<Id, i64> {
    let Some(id) = old else { return create(Kind::Signals(set)) };
    match get(id).map(|o| &mut o.kind) { Some(Kind::Signals(s)) => *s = set, _ => return Err(EINVAL) }
    changed(id);
    Ok(id)
}

pub fn new_watcher() -> Result<Id, i64> { create(Kind::Watcher(Watcher::new())) }
pub fn watcher(id: Id) -> Option<&'static mut Watcher> { match &mut get(id)?.kind { Kind::Watcher(w) => Some(w), _ => None } }

/// Do `f` with each; it returns whether there is something new to read.
pub fn each_watcher(mut f: impl FnMut(&mut Watcher) -> bool) {
    for id in 0..objects().len() as Id { if watcher(id).is_some_and(&mut f) { changed(id); } }
}

pub fn event(count: u64, semaphore: bool) -> Result<Id, i64> { create(Kind::Event { count, semaphore }) }

// ── Timers ──────────────────────────────────────────────────────────────────

/// Length of a timer tick. Timers count in nanoseconds since boot, but are
/// looked at once a tick.
pub const TICK_NS: u64 = 10_000_000;

pub fn now_ns() -> u64 { unsafe { get_ticks() * TICK_NS } }

#[derive(Default)]
struct Timer {
    /// When it runs out next; 0 = it is not set.
    next:     u64,
    /// Then again every so often; 0 = only once.
    interval: u64,
    /// Set to times of day rather than times since boot.
    realtime: bool,
    /// Times it ran out that were read, for `version`.
    read:     u64,
}

impl Timer {
    /// How often it ran out since the last read.
    fn expirations(&self) -> u64 {
        let now = now_ns();
        if self.next == 0 || now < self.next { return 0; }
        1 + (now - self.next).checked_div(self.interval).unwrap_or(0)
    }

    fn acknowledge(&mut self, times: u64) {
        self.read += times;
        self.next = if self.interval == 0 { 0 } else { self.next + times * self.interval };
    }
}

pub fn timer(realtime: bool) -> Result<Id, i64> { create(Kind::Timer(Timer { realtime, ..Timer::default() })) }

/// `None`: not a timer.
pub fn timer_is_realtime(id: Id) -> Option<bool> {
    match &get(id)?.kind { Kind::Timer(t) => Some(t.realtime), _ => None }
}

/// Time until the timer runs out, and its interval, in nanoseconds.
pub fn timer_get(id: Id) -> Option<(u64, u64)> {
    let Kind::Timer(t) = &get(id)?.kind else { return None };
    let past = t.expirations();
    let next = match (t.next, past, t.interval) {
        (0, ..) => return Some((0, t.interval)),
        (_, 1.., 0) => return Some((0, 0)),
        (next, past, interval) => next + past * interval,
    };
    // One tick was added for the one that had begun: never say more than asked.
    Some((next.saturating_sub(now_ns() + TICK_NS).max(1), t.interval))
}

/// Set the timer to run out at `next`, in nanoseconds since boot; 0 stops it.
pub fn timer_set(id: Id, next: u64, interval: u64) {
    if let Some(Object { kind: Kind::Timer(t), .. }) = get(id) {
        t.next = next;
        t.interval = interval;
        changed(id);
    }
}

// ── Files in memory ─────────────────────────────────────────────────────────

pub const SEAL_SEAL:   u32 = 1;
pub const SEAL_SHRINK: u32 = 2;
pub const SEAL_GROW:   u32 = 4;
/// Both kinds: no writing at all, and no new writable mappings.
pub const SEAL_WRITE:  u32 = 8 | 16;

#[derive(Default)]
struct Memory {
    /// Physical address of each page; 0 = not written yet, reads as zeros. The
    /// file holds every frame once, and so does every page mapped to it.
    frames: Vec<u64>,
    size:   u64,
    pos:    u64,
    seals:  u32,
}

impl Memory {
    /// The frame of a page inside the file, made now if there is none.
    fn frame(&mut self, page: usize) -> Option<u64> {
        let frame = self.frames.get_mut(page)?;
        if *frame == 0 { *frame = pa::alloc_frame()?; }
        Some(*frame)
    }

    /// Call `f` for each piece of `len` bytes at `pos` that lies in one page,
    /// with its page, the place in the page, and the place in the whole.
    fn pieces(pos: u64, len: usize, mut f: impl FnMut(usize, usize, core::ops::Range<usize>) -> bool) -> usize {
        let mut done = 0;
        while done < len {
            let at = pos + done as u64;
            let start = (at % 4096) as usize;
            let n = (4096 - start).min(len - done);
            if !f((at / 4096) as usize, start, done..done + n) { break; }
            done += n;
        }
        done
    }

    fn read(&self, pos: u64, buf: &mut [u8]) -> usize {
        let len = (self.size.saturating_sub(pos)).min(buf.len() as u64) as usize;
        Self::pieces(pos, len, |page, start, range| {
            let n = range.len();
            match self.frames[page] {
                0 => buf[range].fill(0),
                frame => buf[range].copy_from_slice(&pa::frame_bytes(frame)[start..start + n]),
            }
            true
        })
    }

    fn write(&mut self, pos: u64, buf: &[u8]) -> i64 {
        if buf.is_empty() { return 0; }
        if self.seals & SEAL_WRITE != 0 { return EPERM; }
        let end = pos + buf.len() as u64;
        let old = self.size;
        if end > old {
            let r = self.resize(end);
            if r < 0 { return r; }
        }
        let n = Self::pieces(pos, buf.len(), |page, start, range| {
            let Some(frame) = self.frame(page) else { return false };
            pa::frame_bytes(frame)[start..start + range.len()].copy_from_slice(&buf[range]);
            true
        });
        if n < buf.len() { self.resize(old.max(pos + n as u64)); }
        if n == 0 { ENOSPC } else { n as i64 }
    }

    fn resize(&mut self, size: u64) -> i64 {
        // More than programs can map, and the list of pages stays small.
        const MAX: u64 = 4 << 30;
        if size > MAX { return -27; } // EFBIG
        if size > self.size && self.seals & SEAL_GROW != 0 { return EPERM; }
        if size < self.size && self.seals & SEAL_SHRINK != 0 { return EPERM; }
        let pages = size.div_ceil(4096) as usize;
        for &frame in self.frames.iter().skip(pages) {
            if frame != 0 { pa::release_frame(frame); }
        }
        self.frames.resize(pages, 0);
        // What is cut off must not show again when the file grows.
        if size < self.size && size % 4096 != 0 && self.frames[pages - 1] != 0 {
            pa::frame_bytes(self.frames[pages - 1])[(size % 4096) as usize..].fill(0);
        }
        self.size = size;
        0
    }
}

fn memory(id: Id) -> Option<&'static mut Memory> {
    match &mut get(id)?.kind { Kind::Memory(m) => Some(m), _ => None }
}

pub fn memory_file(sealable: bool) -> Result<Id, i64> {
    create(Kind::Memory(Memory { seals: if sealable { 0 } else { SEAL_SEAL }, ..Memory::default() }))
}

/// Files in memory that have a name in `/dev/shm`, where `shm_open` puts them.
/// The name holds the file, until it is removed.
/// Then its mode and owner.
static mut SHARED: Vec<(String, Id, (u16, u32, u32))> = Vec::new();

fn shared() -> &'static mut Vec<(String, Id, (u16, u32, u32))> { unsafe { &mut *(&raw mut SHARED) } }
fn find_shared(name: &str) -> Option<usize> { shared().iter().position(|(n, ..)| n == name) }

pub fn shared_names() -> impl Iterator<Item = &'static str> { shared().iter().map(|(n, ..)| n.as_str()) }
pub fn shared_size(name: &str) -> Option<u64> { memory(shared()[find_shared(name)?].1).map(|m| m.size) }

pub fn shared_owner(name: &str) -> Option<&'static mut (u16, u32, u32)> { Some(&mut shared()[find_shared(name)?].2) }

/// Whoever opens it holds it, too. Unlike on Linux, the place where `read` and
/// `write` go on is the same for all; programs map these files.
pub fn open_shared(name: &str, flags: u32) -> Result<Id, i64> {
    use crate::kernel::fs::{O_CREAT, O_TRUNC};
    if name.len() > 255 { return Err(-36); } // ENAMETOOLONG
    if name.contains('/') { return Err(ENOENT); }
    let id = match find_shared(name) {
        Some(i) => shared()[i].1,
        None if flags & O_CREAT == 0 => return Err(ENOENT),
        None => {
            let id = memory_file(false)?;
            shared().push((String::from(name), id, (0o600, crate::kernel::scheduler::USER, crate::kernel::scheduler::USER)));
            id
        }
    };
    if flags & O_TRUNC != 0 { resize(id, 0); }
    addref(id);
    Ok(id)
}

pub fn unlink_shared(name: &str) -> i64 {
    let Some(i) = find_shared(name) else { return ENOENT };
    release(shared().remove(i).1);
    0
}

pub fn is_memory_file(id: Id) -> bool { memory(id).is_some() }

/// `ftruncate`.
pub fn resize(id: Id, size: u64) -> i64 {
    match memory(id) {
        Some(m) if size <= i64::MAX as u64 => m.resize(size),
        _ => EINVAL,
    }
}

pub fn seek(id: Id, offset: i64, whence: u32) -> i64 {
    let Some(m) = memory(id) else { return ESPIPE };
    let from = match whence { 0 => 0, 1 => m.pos, 2 => m.size, _ => return EINVAL };
    match from.checked_add_signed(offset).filter(|&p| p <= i64::MAX as u64) {
        Some(pos) => { m.pos = pos; pos as i64 }
        None => EINVAL,
    }
}

/// The frame behind a page of the file, to be mapped. `Ok(None)`: past its end.
pub fn page_frame(id: Id, page: u64) -> Result<Option<u64>, ()> {
    let m = memory(id).ok_or(())?;
    if page >= m.frames.len() as u64 { return Ok(None); }
    m.frame(page as usize).map(Some).ok_or(())
}

pub fn seals(id: Id) -> Option<u32> { Some(memory(id)?.seals) }

pub fn add_seals(id: Id, seals: u32) -> i64 {
    let Some(m) = memory(id) else { return EINVAL };
    if seals & !0x1F != 0 { return EINVAL; }
    if m.seals & SEAL_SEAL != 0 { return EPERM; }
    m.seals |= seals;
    0
}

// ── Readiness, and sets of watched descriptors ──────────────────────────────

/// Something whose state can be waited for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Object(Id),
    /// A pipe end, by the kernel's number for it.
    Pipe(i32),
    /// An internet socket, by its number.
    Internet(i32),
    Terminal,
    /// A file or directory: reads and writes never wait.
    File,
}

impl Source {
    pub fn of(entry: &FdEntry) -> Self {
        match entry.backend {
            FdBackend::Object => Self::Object(entry.raw_fd),
            FdBackend::Pipe   => Self::Pipe(entry.raw_fd),
            FdBackend::DevTty => Self::Terminal,
            FdBackend::Internet => Self::Internet(entry.raw_fd),
            _ => Self::File,
        }
    }
}

pub struct Readiness {
    pub bits:    u32,
    /// Different if something happened since the last look.
    version:     u32,
    /// Tick at which to look again; changes before that are announced.
    pub look_at: u64,
}

/// What was asked for its readiness since `watch_from_here`.
static mut WATCHED: Interest = Interest::NONE;
/// A call begins to look at the things that it may have to wait for.
pub fn watch_from_here() { unsafe { WATCHED = Interest::NONE; } }
/// These were all.
pub fn watched() -> Interest { unsafe { WATCHED } }

pub fn readiness(source: Source) -> Readiness {
    let watched = match source {
        Source::Object(id) => Interest::object(id),
        Source::Pipe(end) => super::pipe::interest(end),
        Source::Internet(_) => Interest::INTERNET,
        // These are looked at again at the next tick, or never change.
        Source::Terminal | Source::File => Interest::NONE,
    };
    unsafe { (*(&raw mut WATCHED)).add(watched); }
    let next_tick = || unsafe { get_ticks() } + 1;
    let id = match source {
        Source::Object(id) => id,
        Source::Pipe(end) => {
            let (bits, version) = super::pipe::readiness(end);
            return Readiness { bits, version, look_at: u64::MAX };
        }
        Source::Internet(fd) => {
            let (bits, version) = unsafe { crate::kernel::net::socket::readiness(fd as i64) };
            return Readiness { bits, version, look_at: next_tick() };
        }
        Source::Terminal => {
            let bits = if super::stdin::is_ready() { IN | OUT } else { OUT };
            return Readiness { bits, version: 0, look_at: next_tick() };
        }
        Source::File => return Readiness { bits: IN | OUT, version: 0, look_at: u64::MAX },
    };
    let Some(object) = get(id) else { return Readiness { bits: NVAL, version: 0, look_at: u64::MAX } };
    let mut version = object.version;
    let mut look_at = u64::MAX;
    let bits = match &object.kind {
        Kind::Unix(s) => socket_readiness(s),
        Kind::Event { count, .. } => (if *count > 0 { IN } else { 0 }) | (if *count < u64::MAX - 1 { OUT } else { 0 }),
        Kind::Timer(t) => {
            let past = t.expirations();
            version = version.wrapping_add((t.read + past) as u32);
            if t.next != 0 {
                let next = if past == 0 { t.next } else { t.next + past * t.interval };
                if past == 0 || t.interval != 0 { look_at = next.div_ceil(TICK_NS); }
            }
            if past > 0 { IN } else { 0 }
        }
        Kind::Memory(_) => IN | OUT,
        Kind::Pty(n, master) => {
            // A terminal's two ends are two objects, and it knows neither.
            unsafe { (*(&raw mut WATCHED)).add(Interest::ALL); }
            let (bits, changes) = pty::readiness(*n, *master);
            version = version.wrapping_add(changes);
            bits
        }
        Kind::Sound(None) => 0,
        Kind::Watcher(w) => if w.has_events() { IN } else { 0 },
        Kind::Signals(set) => {
            let (blocked, count) = crate::kernel::scheduler::blocked_signals();
            version = version.wrapping_add(count);
            if blocked & set != 0 { IN } else { 0 }
        }
        Kind::Sound(Some(n)) => {
            let (bits, changes, moving) = pcm::readiness(*n);
            version = version.wrapping_add(changes);
            if moving { look_at = next_tick(); }
            bits
        }
        Kind::Epoll { watches, .. } => {
            let mut any = 0;
            for watch in watches {
                let r = readiness(watch.on);
                look_at = look_at.min(r.look_at);
                version = version.wrapping_add(r.version);
                if watch.news(&r) != 0 { any = IN; }
            }
            any
        }
    };
    Readiness { bits, version, look_at }
}

/// One descriptor in an epoll set. It is watched by what it stands for, and the
/// watch ends when that is closed for good, not when the descriptor is.
struct Watch {
    fd:      i32,
    on:      Source,
    events:  u32,
    data:    u64,
    /// What an edge-triggered watch reported last.
    version: Option<u32>,
    bits:    u32,
    /// Reported once and not to be reported again (EPOLLONESHOT).
    spent:   bool,
}

impl Watch {
    /// What there is to report.
    fn news(&self, now: &Readiness) -> u32 {
        let bits = now.bits & (self.events | ERR | HUP);
        if self.spent { return 0; }
        if self.events & EDGE != 0 && self.version == Some(now.version) && bits & !self.bits == 0 { return 0; }
        bits
    }
}

pub fn epoll() -> Result<Id, i64> { create(Kind::Epoll { watches: Vec::new(), next: 0 }) }

/// Whether the epoll set `id` watches `target`, itself or through other sets.
fn watches(id: Id, target: Id) -> bool {
    let Some(Object { kind: Kind::Epoll { watches: list, .. }, .. }) = get(id) else { return false };
    id == target || list.iter().any(|w| matches!(w.on, Source::Object(o) if watches(o, target)))
}

pub fn is_epoll(id: Id) -> bool { matches!(get(id), Some(Object { kind: Kind::Epoll { .. }, .. })) }

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Change { Add, Remove, Modify }

pub fn epoll_change(id: Id, change: Change, fd: i32, on: Source, events: u32, data: u64) -> i64 {
    if !is_epoll(id) || on == Source::Object(id) { return EINVAL; }
    if on == Source::File || matches!(on, Source::Object(o) if is_memory_file(o)) { return EPERM; }
    if change == Change::Add {
        if let Source::Object(other) = on { if watches(other, id) { return ELOOP; } }
    }
    let Some(Object { kind: Kind::Epoll { watches, .. }, .. }) = get(id) else { return EINVAL };
    let at = watches.iter().position(|w| w.fd == fd && w.on == on);
    let watch = Watch { fd, on, events, data, version: None, bits: 0, spent: false };
    match (change, at) {
        (Change::Add, Some(_))    => return EEXIST,
        (Change::Add, None)       => watches.push(watch),
        (_, None)                 => return ENOENT,
        (Change::Modify, Some(i)) => watches[i] = watch,
        (Change::Remove, Some(i)) => { watches.remove(i); }
    }
    changed(id); // it may have something to report now
    0
}

/// Collect up to `max` reports, as events and the watch's `data`, and return
/// the tick at which to look again if there are none.
pub fn epoll_collect(id: Id, max: usize, out: &mut Vec<(u32, u64)>) -> u64 {
    unsafe { (*(&raw mut WATCHED)).add(Interest::object(id)); } // for changes to the set
    let Some(Object { kind: Kind::Epoll { watches, next }, .. }) = get(id) else { return u64::MAX };
    let count = watches.len();
    let first = *next;
    let mut look_at = u64::MAX;
    // Start after the last one reported, so that all get their turn.
    for k in 0..count {
        if out.len() >= max { break; }
        let i = (first + k) % count;
        let watch = &mut watches[i];
        let now = readiness(watch.on);
        look_at = look_at.min(now.look_at);
        let news = watch.news(&now);
        watch.bits &= now.bits;
        if news == 0 { continue; }
        watch.version = Some(now.version);
        watch.bits    = now.bits;
        watch.spent   = watch.events & ONESHOT != 0;
        out.push((news, watch.data));
        *next = i + 1;
    }
    look_at
}

/// `source` was closed for good: no set watches it any longer.
pub fn forget(source: Source) {
    for object in objects().iter_mut().flatten() {
        if let Kind::Epoll { watches, .. } = &mut object.kind { watches.retain(|w| w.on != source); }
    }
}
