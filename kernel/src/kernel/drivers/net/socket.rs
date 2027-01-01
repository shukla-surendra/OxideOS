//! Internet sockets and the calls on them.
//!
//! A socket is known by a number from 200 up (`FIRST`). Programs don't see it:
//! their descriptors have entries that name the socket (`FdBackend::Internet`).
//! Nothing here waits; the callers do, if the program wants that. Sockets
//! between programs on this machine are something else: see `ipc/kobj.rs`.
//!
//! Containers have a network each, as far as they can see: an address of their
//! own (10.88.0.x; .1 is the system outside), their own 127.0.0.1 and all
//! ports. On the network there is nothing of this. A socket that a container
//! binds gets a port of the system instead, the published one or one that only
//! this machine can reach, and the addresses that programs give and get are
//! translated here (`route`, `shown`).

extern crate alloc;
use alloc::vec::Vec;

use smoltcp::iface::SocketHandle;
use smoltcp::socket::tcp::Socket as TcpSocket;
use smoltcp::socket::udp::Socket as UdpSocket;
use smoltcp::wire::{IpAddress, IpEndpoint, IpListenEndpoint, Ipv4Address};

use super::stack;
use crate::kernel::proc::container;

// ── Socket types ───────────────────────────────────────────────────────────

pub const SOCK_STREAM: u32 = 1;
pub const SOCK_DGRAM:  u32 = 2;
pub const AF_INET:     u32 = 2;

// ── Socket table ───────────────────────────────────────────────────────────

const MAX_SOCKETS: usize = 256;
/// Number of the first socket.
const FIRST: i64 = 200;

pub struct SocketEntry {
    pub handle:    SocketHandle,
    pub sock_type: u32,
    /// The local port on the network, 0 if there is none yet.
    real_port: u16,
    /// The same as the program knows it.
    port: u16,
    /// The container that made it, 0 for the system.
    owner: u16,
    /// The address it is bound to on the network, if only to one.
    only: Option<Ipv4Address>,
    /// Bound to 127.0.0.1: other containers must not reach it.
    private: bool,
    /// A port of a container that is not published.
    hidden: bool,
    /// The own address, as the program knows it.
    local: Option<IpEndpoint>,
    /// The other end is on this machine.
    here: bool,
    /// UDP: it has sent something to another machine.
    been_out: bool,
    /// UDP: the port that was last sent to on this machine, and by what address.
    last: Option<(u16, IpEndpoint)>,
    /// True if this is a passive (listening) socket.
    pub listening: bool,
    /// The other sockets of a listener. Each can take one connection that
    /// nobody has accepted yet, as `handle` can.
    more: Vec<SocketHandle>,
    /// Descriptors that stand for it, in all programs.
    refs: u32,
    /// O_NONBLOCK.
    nonblock: bool,
    /// `connect` was called.
    started: bool,
    /// The other end, as the program knows it. Where a UDP socket sends to
    /// when nothing else is said.
    peer: Option<IpEndpoint>,
}

impl SocketEntry {
    fn new(handle: SocketHandle, sock_type: u32) -> Self {
        Self { handle, sock_type, real_port: 0, port: 0, owner: container::number(), only: None, private: false, hidden: false,
               local: None, here: false, been_out: false, last: None, listening: false, more: Vec::new(), refs: 1, nonblock: false, started: false, peer: None }
    }
}

impl SocketEntry {
    /// Where on the network it listens.
    fn place(&self) -> IpListenEndpoint { IpListenEndpoint { addr: self.only.map(IpAddress::Ipv4), port: self.real_port } }

    /// Whether others can send to its port.
    fn is_bound(&self) -> bool { if self.sock_type == SOCK_STREAM { self.listening } else { self.real_port != 0 } }
}

// ── Addresses and ports of containers ──────────────────────────────────────

const ANY: Ipv4Address = Ipv4Address::UNSPECIFIED;
const REFUSED: i64 = -111;
const IN_USE: i64 = -98;

fn sockets() -> impl Iterator<Item = &'static SocketEntry> { unsafe { (*core::ptr::addr_of!(SOCK_TABLE)).iter().flatten() } }
fn v4(addr: IpAddress) -> Ipv4Address { let IpAddress::Ipv4(ip) = addr; ip }
fn end(ip: Ipv4Address, port: u16) -> IpEndpoint { IpEndpoint::new(IpAddress::Ipv4(ip), port) }

/// The address of a container, or for 0 that of the system for containers.
fn address_of(owner: u16) -> Ipv4Address { Ipv4Address::new(10, 88, 0, owner as u8 + 1) }

enum Route {
    /// To another machine, or to an address that all share.
    Out,
    /// To a socket on this machine that is really there.
    Here(IpEndpoint),
    Nowhere,
}

/// Where a program of `owner` gets to with the address `to`.
fn route(owner: u16, kind: u32, to: IpEndpoint) -> Route {
    let ip = v4(to.addr);
    let own = ip.0[0] == 127 || ip == ANY;
    let target = match ip.0 {
        _ if own => owner,
        [10, 88, 0, n] if (1..=254).contains(&n) => n as u16 - 1,
        // EC2's metadata service gives this server's rights to whoever asks, and the user
        // data. With Docker, containers don't get there by default either.
        [169, 254, 169, 254] if owner != 0 => return Route::Nowhere,
        _ => return Route::Out,
    };
    let direct = sockets().find(|e| e.is_bound() && e.sock_type == kind && e.owner == target && e.port == to.port && (own || target == owner || !e.private));
    // A published port is one of this system, so it is found here as well.
    let published = || sockets().find(|e| target == 0 && e.owner != 0 && !e.hidden && e.is_bound() && e.sock_type == kind && e.real_port == to.port);
    match direct.or_else(published) {
        Some(e) => Route::Here(end(e.only.unwrap_or(stack::LOCAL), e.real_port)),
        None => Route::Nowhere,
    }
}

/// What a program of `owner` is told about another end that `ip` and `port` are
/// on the network. `client`: the socket there, if it is on this machine.
fn shown(owner: u16, ip: Ipv4Address, port: u16, client: Option<&SocketEntry>) -> IpEndpoint {
    match client {
        _ if !stack::is_here(ip.0) => end(ip, port),
        // Only its own programs may look like 127.0.0.1: some trust that one.
        Some(c) if c.owner == owner && c.peer.is_none_or(|p| v4(p.addr).0[0] == 127) => end(stack::LOCAL, c.port),
        Some(c) if c.owner != owner || owner != 0 => end(address_of(c.owner), c.port),
        None if owner != 0 => end(address_of(0), port),
        _ => end(ip, port),
    }
}

/// A port for a container's socket that is not published.
fn hidden_port() -> u16 {
    use core::sync::atomic::{AtomicU16, Ordering};
    static NEXT: AtomicU16 = AtomicU16::new(0);
    loop {
        let port = 33000 + NEXT.fetch_add(1, Ordering::Relaxed) % 16000;
        if !sockets().any(|e| e.real_port == port) { return port; }
    }
}

/// Would `a` get what is for `b`?
fn in_the_way(a: &SocketEntry, b: &SocketEntry) -> bool {
    let wide = |e: &SocketEntry| e.local.is_none_or(|l| v4(l.addr) == ANY);
    a.handle != b.handle && a.is_bound() && a.sock_type == b.sock_type
        && ((a.owner == b.owner && a.port == b.port && (wide(a) || wide(b) || a.only == b.only))
            || (a.real_port == b.real_port && (a.only.is_none() || b.only.is_none() || a.only == b.only)))
}

/// Give a socket the port that a program asked for.
fn bind(e: &mut SocketEntry, to: IpEndpoint) -> i64 {
    if e.real_port != 0 { return -22; }
    let (ip, lan) = (v4(to.addr), Ipv4Address(stack::get_ip()));
    if !(ip == ANY || ip.0[0] == 127 || ip == address_of(e.owner) || (ip == lan && lan != ANY)) { return -99; } // EADDRNOTAVAIL
    e.port = if to.port == 0 { next_ephemeral_port() } else { to.port };
    e.private = ip.0[0] == 127;
    e.local = Some(end(ip, e.port));
    e.only = if ip == ANY || ip == lan && e.owner != 0 { None } else if ip == lan { Some(lan) } else { Some(stack::LOCAL) };
    e.real_port = e.port;
    if e.owner != 0 {
        let published = container::published(e.owner, e.port).filter(|_| !e.private);
        e.hidden = published.is_none();
        e.real_port = published.unwrap_or_else(hidden_port);
        // A UDP socket may also be meant to ask other machines.
        e.only = if e.private || e.hidden && e.sock_type == SOCK_STREAM { Some(stack::LOCAL) } else { None };
    }
    if sockets().any(|other| in_the_way(other, e)) { (e.real_port, e.port, e.local) = (0, 0, None); return IN_USE; }
    0
}

/// Let what was just sent on this machine arrive.
fn deliver() { unsafe { stack::poll(); } }

static mut SOCK_TABLE: [Option<SocketEntry>; MAX_SOCKETS] = [const { None }; MAX_SOCKETS];

fn entry(sfd: i64) -> Option<&'static mut SocketEntry> {
    let slot = slot_from_fd(sfd)?;
    unsafe { (&mut (*core::ptr::addr_of_mut!(SOCK_TABLE)))[slot].as_mut() }
}

/// Another descriptor stands for the socket.
pub fn addref(sfd: i64) { if let Some(e) = entry(sfd) { e.refs += 1; } }

/// One less does. The last one closes it.
pub fn release(sfd: i64) {
    let Some(e) = entry(sfd) else { return };
    e.refs -= 1;
    if e.refs == 0 { unsafe { sys_close_socket(sfd); } }
}

pub fn set_nonblock(sfd: i64, on: bool) { if let Some(e) = entry(sfd) { e.nonblock = on; } }
pub fn is_nonblock(sfd: i64) -> bool { entry(sfd).is_none_or(|e| e.nonblock) }

/// How far a TCP socket is with `connect`.
pub enum Connection { Idle, Connecting, Connected, Failed }

pub unsafe fn connection(sfd: i64) -> Connection {
    use smoltcp::socket::tcp::State;
    let Some(e) = entry(sfd) else { return Connection::Failed };
    let Some(net) = (unsafe { &mut *core::ptr::addr_of_mut!(stack::NET) }) else { return Connection::Failed };
    match net.sockets.get_mut::<TcpSocket>(e.handle).state() {
        State::SynSent | State::SynReceived => Connection::Connecting,
        State::Closed if e.started => Connection::Failed,
        State::Closed | State::Listen => Connection::Idle,
        _ => Connection::Connected,
    }
}

/// Counts the calls that took data or found that they would have to wait. An
/// edge-triggered epoll watch reports again after one.
static mut CALLS: [u32; MAX_SOCKETS] = [0; MAX_SOCKETS];

fn count_call(slot: usize) {
    unsafe { CALLS[slot] = CALLS[slot].wrapping_add(1); }
}

pub fn is_open(sfd: i64) -> bool { slot_from_fd(sfd).is_some() }

/// SOCK_STREAM or SOCK_DGRAM; 0 if there is no such socket.
pub fn kind(sfd: i64) -> u32 {
    slot_from_fd(sfd).map_or(0, |s| unsafe { (*core::ptr::addr_of!(SOCK_TABLE))[s].as_ref().unwrap().sock_type })
}

/// The socket's own address, or that of the other end, as a `sockaddr_in`.
pub unsafe fn address(sfd: i64, peer: bool) -> Option<[u8; 16]> {
    let entry = entry(sfd)?;
    let net   = unsafe { (*core::ptr::addr_of_mut!(stack::NET)).as_mut()? };
    let real  = (entry.sock_type == SOCK_STREAM).then(|| net.sockets.get_mut::<TcpSocket>(entry.handle));
    let end = if peer {
        match real { Some(sock) => { let real = sock.remote_endpoint()?; entry.peer.unwrap_or(real) } None => entry.peer? }
    } else {
        entry.local.or_else(|| real?.local_endpoint()).unwrap_or(end(ANY, entry.port))
    };
    let mut out = [0u8; 16];
    out[0] = AF_INET as u8;
    out[2..4].copy_from_slice(&end.port.to_be_bytes());
    out[4..8].copy_from_slice(&v4(end.addr).0);
    Some(out)
}

/// What `poll` says about a socket, and the count of calls for epoll.
pub unsafe fn readiness(sfd: i64) -> (u32, u32) {
    use crate::kernel::kobj::{ERR, HUP, IN, NVAL, OUT, RDHUP};
    use smoltcp::socket::tcp::State;
    let Some(slot) = slot_from_fd(sfd) else { return (NVAL, 0) };
    unsafe {
        let entry = (*core::ptr::addr_of!(SOCK_TABLE))[slot].as_ref().unwrap();
        let Some(net) = &mut *core::ptr::addr_of_mut!(stack::NET) else { return (ERR, 0) };
        let bits = if entry.sock_type == SOCK_STREAM {
            let sock = net.sockets.get_mut::<TcpSocket>(entry.handle);
            match sock.state() {
                _ if entry.listening => if waiting(net, entry).is_some() { IN } else { 0 },
                State::SynSent | State::SynReceived => 0,
                // Refused, reset or closed by both sides
                State::Closed | State::TimeWait => IN | OUT | HUP | RDHUP | if sock.can_recv() { 0 } else { ERR },
                _ => (if sock.can_recv() { IN } else { 0 })
                    | (if sock.may_recv() { 0 } else { IN | RDHUP })
                    | (if sock.can_send() { OUT } else { 0 }),
            }
        } else {
            let sock = net.sockets.get_mut::<UdpSocket>(entry.handle);
            (if sock.can_recv() { IN } else { 0 }) | (if sock.can_send() || !sock.is_open() { OUT } else { 0 })
        };
        (bits, CALLS[slot])
    }
}

/// How many connections can wait for `accept`. Each takes 80 KB.
const MOST_WAITING: usize = 16;

/// Which socket of a listener has a connection: 0 is `handle`, then `more`.
/// Those whose connection broke off before anybody took it listen again.
fn waiting(net: &mut stack::NetState, entry: &SocketEntry) -> Option<usize> {
    let mut found = None;
    for (i, &handle) in core::iter::once(&entry.handle).chain(&entry.more).enumerate() {
        let sock = net.sockets.get_mut::<TcpSocket>(handle);
        if sock.is_active() { found = found.or(Some(i)); } else if !sock.is_listening() { let _ = sock.listen(entry.place()); }
    }
    found
}

fn alloc_slot() -> Option<usize> {
    unsafe {
        let table = &*core::ptr::addr_of!(SOCK_TABLE);
        table.iter().position(|s| s.is_none())
    }
}

fn slot_from_fd(sfd: i64) -> Option<usize> {
    let idx = sfd.wrapping_sub(FIRST) as usize;
    if idx >= MAX_SOCKETS { return None; }
    unsafe {
        let table = &*core::ptr::addr_of!(SOCK_TABLE);
        if table[idx].is_some() { Some(idx) } else { None }
    }
}

// ── sockaddr_in layout (16 bytes, C ABI) ──────────────────────────────────
//   u16 sin_family   (AF_INET = 2, little-endian)
//   u16 sin_port     (big-endian)
//   u8  sin_addr[4]  (big-endian IPv4)
//   u8  _pad[8]

fn parse_sockaddr(buf: &[u8]) -> Option<IpEndpoint> {
    if buf.len() < 8 { return None; }
    let family = u16::from_le_bytes([buf[0], buf[1]]);
    if family as u32 != AF_INET { return None; }
    let port = u16::from_be_bytes([buf[2], buf[3]]);
    let ip   = Ipv4Address::new(buf[4], buf[5], buf[6], buf[7]);
    Some(IpEndpoint::new(IpAddress::Ipv4(ip), port))
}

// ── Syscall implementations ────────────────────────────────────────────────

pub unsafe fn sys_socket(domain: u32, sock_type: u32, _proto: u32) -> i64 {
    if domain != AF_INET { return -22; }

    let slot = match alloc_slot() { Some(s) => s, None => return -24 };

    let handle = match sock_type {
        SOCK_STREAM => match unsafe { stack::tcp_socket_new() } {
            Some(h) => h, None => return -12,
        },
        SOCK_DGRAM => match unsafe { stack::udp_socket_new() } {
            Some(h) => h, None => return -12,
        },
        _ => return -22,
    };

    unsafe {
        let table = &mut *core::ptr::addr_of_mut!(SOCK_TABLE);
        table[slot] = Some(SocketEntry::new(handle, sock_type));
    }
    (slot as i64) + FIRST
}

/// Bind a socket to a local address/port.
pub unsafe fn sys_bind(sfd: i64, addr_ptr: *const u8, addr_len: usize) -> i64 {
    let Some(e) = entry(sfd) else { return -9 };
    let addr_buf = unsafe { core::slice::from_raw_parts(addr_ptr, addr_len) };
    let Some(endpoint) = parse_sockaddr(addr_buf) else { return -22 };
    let r = bind(e, endpoint);
    // TCP listens later; see `sys_listen`.
    if r < 0 || e.sock_type == SOCK_STREAM { return r; }
    let Some(net) = (unsafe { &mut *core::ptr::addr_of_mut!(stack::NET) }) else { return -100 };
    // Any address must be none here; an explicit 0.0.0.0 would become the
    // packets' source address (see dns.rs).
    if net.sockets.get_mut::<UdpSocket>(e.handle).bind(e.place()).is_ok() { 0 } else { IN_USE }
}

/// Put a TCP socket into passive listen mode.
pub unsafe fn sys_listen(sfd: i64, backlog: i32) -> i64 {
    let Some(e) = entry(sfd) else { return -9 };
    if e.sock_type != SOCK_STREAM { return -95; } // EOPNOTSUPP
    if e.listening { return 0; }
    if e.real_port == 0 {
        let r = bind(e, end(ANY, 0));
        if r < 0 { return r; }
    }
    // Two may be bound, but not listen.
    if sockets().any(|other| in_the_way(other, e)) { return IN_USE; }
    unsafe {
        let Some(state) = &mut *core::ptr::addr_of_mut!(stack::NET) else { return -100 };
        if state.sockets.get_mut::<TcpSocket>(e.handle).listen(e.place()).is_err() { return -22; }
        e.listening = true;
        while e.more.len() + 1 < (backlog.max(1) as usize).min(MOST_WAITING) {
            let Some(new) = stack::tcp_socket_new() else { break };
            let _ = state.sockets.get_mut::<TcpSocket>(new).listen(e.place());
            e.more.push(new);
        }
    }
    0
}

/// Accept an incoming connection on a listening TCP socket.
///
/// Returns a new socket fd on success, -11 (EAGAIN) if no connection is
/// ready yet, or a negative error code.
pub unsafe fn sys_accept(sfd: i64) -> i64 {
    let slot = match slot_from_fd(sfd) { Some(s) => s, None => return -9 };
    count_call(slot);

    // Check there is an incoming connection.
    let which = unsafe {
        let table = &*core::ptr::addr_of!(SOCK_TABLE);
        let Some(e) = table[slot].as_ref().filter(|e| e.sock_type == SOCK_STREAM && e.listening) else { return -22 };
        let Some(net) = &mut *core::ptr::addr_of_mut!(stack::NET) else { return -100 };
        waiting(net, e)
    };
    let Some(which) = which else { return -11 }; // EAGAIN — no connection yet

    // Allocate a new socket slot for the accepted connection.
    // The accepted socket shares the same smoltcp handle for now (single-connection server).
    let new_slot = match alloc_slot() { Some(s) => s, None => return -24 };

    // Create a new TCP socket for future incoming connections (re-arm the listener).
    let new_handle = match unsafe { stack::tcp_socket_new() } {
        Some(h) => h,
        None    => return -12,
    };

    // The new one listens in its place, and the connection keeps the old one.
    let listener = entry(sfd).unwrap();
    let place = if which == 0 { &mut listener.handle } else { &mut listener.more[which - 1] };
    let handle = core::mem::replace(place, new_handle);
    let mut new = SocketEntry::new(handle, SOCK_STREAM);
    (new.owner, new.port, new.real_port) = (listener.owner, listener.port, listener.real_port);
    unsafe {
        let Some(state) = &mut *core::ptr::addr_of_mut!(stack::NET) else { return -100 };
        let _ = state.sockets.get_mut::<TcpSocket>(new_handle).listen(listener.place());
        let sock = state.sockets.get_mut::<TcpSocket>(handle);
        if let (Some(from), Some(at)) = (sock.remote_endpoint(), sock.local_endpoint()) {
            let ip = v4(from.addr);
            new.here = stack::is_here(ip.0);
            let client = sockets().find(|e| new.here && e.sock_type == SOCK_STREAM && !e.listening && e.started && e.real_port == from.port);
            new.peer = Some(shown(new.owner, ip, from.port, client));
            let own = match client {
                Some(c) if c.owner == new.owner => c.peer.map_or(v4(at.addr), |p| v4(p.addr)),
                _ if new.here && new.owner != 0 => address_of(new.owner),
                Some(c) if c.owner != 0 && v4(at.addr) == stack::LOCAL => address_of(0),
                _ => v4(at.addr),
            };
            new.local = Some(end(own, new.port));
            if new.here { quick(sock); }
        }
        (*core::ptr::addr_of_mut!(SOCK_TABLE))[new_slot] = Some(new);
    }
    (new_slot as i64) + FIRST
}

/// On this machine there is no use in waiting for more to send at once.
fn quick(sock: &mut TcpSocket) {
    sock.set_nagle_enabled(false);
    sock.set_ack_delay(None);
}

/// Send a datagram to a specific address (UDP).
pub unsafe fn sys_sendto(
    sfd: i64, buf_ptr: *const u8, len: usize,
    _flags: u32, addr_ptr: *const u8, addr_len: usize,
) -> i64 {
    let Some(e) = entry(sfd) else { return -9 };
    if e.sock_type != SOCK_DGRAM { return -38; }
    let buf      = unsafe { core::slice::from_raw_parts(buf_ptr, len) };
    let addr_buf = unsafe { core::slice::from_raw_parts(addr_ptr, addr_len) };
    let Some(to) = parse_sockaddr(addr_buf) else { return -22 };

    let Some(state) = (unsafe { &mut *core::ptr::addr_of_mut!(stack::NET) }) else { return -100 };
    let sock = state.sockets.get_mut::<UdpSocket>(e.handle);
    bind_any(e, sock);
    let real = match route(e.owner, SOCK_DGRAM, to) {
        Route::Out => { e.been_out = true; to }
        Route::Here(real) => { e.last = Some((real.port, to)); real }
        // As if it got lost on the way
        Route::Nowhere => return len as i64,
    };
    if sock.send_slice(buf, real).is_err() { return -11; }
    if stack::is_here(v4(real.addr).0) { deliver(); }
    len as i64
}

/// A UDP socket that sends without having been bound gets some port.
fn bind_any(e: &mut SocketEntry, sock: &mut UdpSocket) {
    if sock.is_open() { return; }
    e.port = next_ephemeral_port();
    e.real_port = e.port;
    let _ = sock.bind(e.port);
}

/// Receive a datagram from any source (UDP).
/// `addr_ptr` and `addr_len_ptr` are optional out-params for the source address.
pub unsafe fn sys_recvfrom(
    sfd: i64, buf_ptr: *mut u8, len: usize,
    _flags: u32, addr_ptr: *mut u8, addr_len_ptr: *mut u32,
) -> i64 {
    let slot = match slot_from_fd(sfd) { Some(s) => s, None => return -9 };
    count_call(slot);
    let e = entry(sfd).unwrap();
    if e.sock_type != SOCK_DGRAM { return -38; }
    let buf = unsafe { core::slice::from_raw_parts_mut(buf_ptr, len) };
    let Some(state) = (unsafe { &mut *core::ptr::addr_of_mut!(stack::NET) }) else { return -100 };
    let sock = state.sockets.get_mut::<UdpSocket>(e.handle);
    loop {
        if !sock.can_recv() { return -11; } // EAGAIN
        let Ok((n, meta)) = sock.recv_slice(buf) else { return -5 };
        let (ip, port) = (v4(meta.endpoint.addr), meta.endpoint.port);
        let here = stack::is_here(ip.0);
        // Not published, so nobody else is to know of it, unless it asked.
        if !here && e.hidden && !e.been_out { continue; }
        let from = match e.last {
            Some((p, to)) if here && p == port => to,
            _ => shown(e.owner, ip, port, sockets().find(|o| here && o.sock_type == SOCK_DGRAM && o.real_port == port)),
        };
        if !addr_ptr.is_null() && !addr_len_ptr.is_null() {
            let mut out = [0u8; 16];
            out[0] = AF_INET as u8;
            out[2..4].copy_from_slice(&from.port.to_be_bytes());
            out[4..8].copy_from_slice(&v4(from.addr).0);
            unsafe {
                core::ptr::copy_nonoverlapping(out.as_ptr(), addr_ptr, 16);
                *addr_len_ptr = 16;
            }
        }
        return n as i64;
    }
}

/// Next local port for an outgoing TCP connection.
///
/// Ports rotate through the IANA dynamic range instead of being derived from
/// the socket slot: reusing `49152 + slot` meant a quick reconnect to the
/// same server (an HTTP redirect, a retry) reused the exact 4-tuple of a
/// connection still in TIME_WAIT on the server, which drops or resets it.
fn next_ephemeral_port() -> u16 {
    use core::sync::atomic::{AtomicU16, Ordering};
    static NEXT: AtomicU16 = AtomicU16::new(0);
    // Seed from the tick counter so ports also differ across reboots.
    if NEXT.load(Ordering::Relaxed) == 0 {
        let seed = unsafe { crate::kernel::timer::get_ticks() } as u16;
        let _ = NEXT.compare_exchange(0, 1 + seed % 16000, Ordering::Relaxed, Ordering::Relaxed);
    }
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    49152 + (n % 16384)
}

pub unsafe fn sys_connect(sfd: i64, addr_ptr: *const u8, addr_len: usize) -> i64 {
    let Some(e) = entry(sfd) else { return -9 };
    let addr_buf = unsafe { core::slice::from_raw_parts(addr_ptr, addr_len) };
    let Some(mut to) = parse_sockaddr(addr_buf) else { return -22 };
    let Some(state) = (unsafe { &mut *core::ptr::addr_of_mut!(stack::NET) }) else { return -100 };
    if v4(to.addr) == ANY { to = end(stack::LOCAL, to.port); }
    let route = route(e.owner, e.sock_type, to);
    // The own address: what a program is told, and what it really is.
    let own = match (v4(to.addr).0, &route) {
        ([127, ..], _) => stack::LOCAL,
        (_, Route::Out) => Ipv4Address(stack::get_ip()),
        _ => address_of(e.owner),
    };
    if e.sock_type != SOCK_STREAM {
        bind_any(e, state.sockets.get_mut::<UdpSocket>(e.handle));
        e.peer  = Some(to);
        e.local = Some(end(own, e.port));
        return 0;
    }

    let (real, from) = match route {
        Route::Out => (to, None),
        Route::Here(real) => (real, Some(real.addr)),
        Route::Nowhere => return REFUSED,
    };
    if e.real_port == 0 {
        e.port = next_ephemeral_port();
        e.real_port = e.port;
    }
    let sock = state.sockets.get_mut::<TcpSocket>(e.handle);
    if sock.connect(state.iface.context(), real, IpListenEndpoint { addr: from, port: e.real_port }).is_err() { return REFUSED; }
    e.started = true;
    e.peer    = Some(to);
    e.local   = Some(end(own, e.port));
    e.here    = stack::is_here(v4(real.addr).0);
    if e.here { quick(sock); deliver(); }
    0
}

/// Send on a connected socket.
pub unsafe fn sys_send(sfd: i64, buf_ptr: *const u8, len: usize, _flags: u32) -> i64 {
    let slot = match slot_from_fd(sfd) { Some(s) => s, None => return -9 };

    let handle = unsafe {
        let table = &*core::ptr::addr_of!(SOCK_TABLE);
        match table[slot].as_ref() {
            Some(e) if e.sock_type == SOCK_STREAM => e.handle,
            Some(SocketEntry { peer: Some(IpEndpoint { addr: IpAddress::Ipv4(ip), port }), .. }) => {
                let mut to = [0u8; 16];
                to[0] = AF_INET as u8;
                to[2..4].copy_from_slice(&port.to_be_bytes());
                to[4..8].copy_from_slice(&ip.0);
                return sys_sendto(sfd, buf_ptr, len, 0, to.as_ptr(), 16);
            }
            _ => return -89, // EDESTADDRREQ
        }
    };

    let buf = unsafe { core::slice::from_raw_parts(buf_ptr, len) };

    unsafe {
        let net_ptr = core::ptr::addr_of_mut!(stack::NET);
        let state   = match &mut *net_ptr { Some(s) => s, None => return -100 };
        let sock    = state.sockets.get_mut::<TcpSocket>(handle);
        if !sock.can_send() {
            use smoltcp::socket::tcp::State;
            let connecting = matches!(sock.state(), State::SynSent | State::SynReceived);
            count_call(slot);
            // Refused, reset or closed: it will never take data again.
            return if connecting || sock.may_send() { -11 } else { -32 };
        }
        let sent = match sock.send_slice(buf) {
            Ok(n)  => n as i64,
            Err(_) => -32,
        };
        if entry(sfd).unwrap().here { deliver(); }
        sent
    }
}

pub unsafe fn sys_recv(sfd: i64, buf_ptr: *mut u8, len: usize, _flags: u32) -> i64 {
    let slot = match slot_from_fd(sfd) { Some(s) => s, None => return -9 };
    count_call(slot);

    let handle = unsafe {
        let table = &*core::ptr::addr_of!(SOCK_TABLE);
        match table[slot].as_ref() {
            Some(e) if e.sock_type == SOCK_STREAM => e.handle,
            _ => return -38,
        }
    };

    let buf = unsafe { core::slice::from_raw_parts_mut(buf_ptr, len) };

    unsafe {
        let net_ptr = core::ptr::addr_of_mut!(stack::NET);
        let state   = match &mut *net_ptr { Some(s) => s, None => return -100 };
        let sock    = state.sockets.get_mut::<TcpSocket>(handle);
        if !sock.can_recv() {
            use smoltcp::socket::tcp::State;
            // The peer closed its side (or the connection is gone) and all it
            // sent has been read: end of file. Before the handshake is done
            // there is simply nothing yet.
            let connecting = matches!(sock.state(), State::SynSent | State::SynReceived | State::Listen);
            return if connecting || sock.may_recv() { -11 } else { 0 };
        }
        // Did the other end have to stop, because this was full?
        let was_full = sock.recv_queue() * 2 > sock.recv_capacity();
        let got = match sock.recv_slice(buf) {
            Ok(n)  => n as i64,
            Err(_) => -5,
        };
        if was_full && entry(sfd).unwrap().here { deliver(); }
        got
    }
}

/// Returns `true` if the socket has data ready to read (for poll/select).
pub unsafe fn socket_read_ready(sfd: i64) -> bool {
    let slot = match slot_from_fd(sfd) { Some(s) => s, None => return false };
    let (handle, sock_type) = unsafe {
        let table = &*core::ptr::addr_of!(SOCK_TABLE);
        match table[slot].as_ref() {
            Some(e) => (e.handle, e.sock_type),
            None    => return false,
        }
    };
    unsafe {
        let net_ptr = core::ptr::addr_of_mut!(stack::NET);
        let state   = match &mut *net_ptr { Some(s) => s, None => return false };
        if sock_type == SOCK_STREAM {
            state.sockets.get_mut::<TcpSocket>(handle).can_recv()
        } else {
            state.sockets.get_mut::<UdpSocket>(handle).can_recv()
        }
    }
}

/// Returns `true` once the TCP handshake is complete (socket can send data).
/// Used by the kernel-side connectivity probe — does not consume or send any data.
pub unsafe fn tcp_is_connected(sfd: i64) -> bool {
    let slot = match slot_from_fd(sfd) { Some(s) => s, None => return false };

    let handle = unsafe {
        let table = &*core::ptr::addr_of!(SOCK_TABLE);
        match table[slot].as_ref() {
            Some(e) if e.sock_type == SOCK_STREAM => e.handle,
            _ => return false,
        }
    };

    unsafe {
        let net_ptr = core::ptr::addr_of_mut!(stack::NET);
        let state   = match &mut *net_ptr { Some(s) => s, None => return false };
        let sock    = state.sockets.get_mut::<TcpSocket>(handle);
        sock.can_send()
    }
}

pub unsafe fn sys_close_socket(sfd: i64) -> i64 {
    let slot = match slot_from_fd(sfd) { Some(s) => s, None => return -9 };

    let handle = unsafe {
        let table = &*core::ptr::addr_of!(SOCK_TABLE);
        table[slot].as_ref().unwrap().handle
    };

    let here = entry(sfd).is_some_and(|e| e.here);
    unsafe { stack::socket_close(handle); }
    if here { deliver(); }
    for other in entry(sfd).map(|e| core::mem::take(&mut e.more)).unwrap_or_default() {
        unsafe { stack::socket_close(other); }
    }

    unsafe {
        let table = &mut *core::ptr::addr_of_mut!(SOCK_TABLE);
        table[slot] = None;
    }
    crate::kernel::kobj::forget(crate::kernel::kobj::Source::Internet(sfd as i32));
    0
}
