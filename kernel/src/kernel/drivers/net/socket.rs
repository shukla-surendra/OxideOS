//! Internet sockets and the calls on them.
//!
//! A socket is known by a number from 200 up (`FIRST`). Programs don't see it:
//! their descriptors have entries that name the socket (`FdBackend::Internet`).
//! Nothing here waits; the callers do, if the program wants that. Sockets
//! between programs on this machine are something else: see `ipc/kobj.rs`.

extern crate alloc;

use smoltcp::iface::SocketHandle;
use smoltcp::socket::tcp::Socket as TcpSocket;
use smoltcp::socket::udp::Socket as UdpSocket;
use smoltcp::wire::{IpAddress, IpEndpoint, Ipv4Address};

use super::stack;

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
    /// For TCP listeners: the local port being listened on.
    pub listen_port: u16,
    /// True if this is a passive (listening) socket.
    pub listening: bool,
    /// Descriptors that stand for it, in all programs.
    refs: u32,
    /// O_NONBLOCK.
    nonblock: bool,
    /// `connect` was called.
    started: bool,
    /// Where a UDP socket sends to when nothing else is said.
    peer: Option<IpEndpoint>,
}

impl SocketEntry {
    fn new(handle: SocketHandle, sock_type: u32) -> Self {
        Self { handle, sock_type, listen_port: 0, listening: false, refs: 1, nonblock: false, started: false, peer: None }
    }
}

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
    let slot = slot_from_fd(sfd)?;
    let (end, port) = unsafe {
        let entry = (*core::ptr::addr_of!(SOCK_TABLE))[slot].as_ref()?;
        let net   = (*core::ptr::addr_of_mut!(stack::NET)).as_mut()?;
        if entry.sock_type == SOCK_STREAM {
            let sock = net.sockets.get_mut::<TcpSocket>(entry.handle);
            (if peer { Some(sock.remote_endpoint()?) } else { sock.local_endpoint() }, entry.listen_port)
        } else if peer { (Some(entry.peer?), 0) } else {
            let bound = net.sockets.get_mut::<UdpSocket>(entry.handle).endpoint();
            (bound.addr.map(|a| IpEndpoint::new(a, bound.port)), bound.port)
        }
    };
    let mut out = [0u8; 16];
    out[0] = AF_INET as u8;
    out[2..4].copy_from_slice(&end.map_or(port, |e| e.port).to_be_bytes());
    if let Some(IpEndpoint { addr: IpAddress::Ipv4(ip), .. }) = end { out[4..8].copy_from_slice(&ip.0); }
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
                _ if entry.listening => if sock.is_active() { IN } else { 0 },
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
    let slot = match slot_from_fd(sfd) { Some(s) => s, None => return -9 };
    let addr_buf = unsafe { core::slice::from_raw_parts(addr_ptr, addr_len) };
    let endpoint = match parse_sockaddr(addr_buf) { Some(e) => e, None => return -22 };

    let sock_type = unsafe {
        let table = &*core::ptr::addr_of!(SOCK_TABLE);
        table[slot].as_ref().map(|e| e.sock_type).unwrap_or(0)
    };

    match sock_type {
        SOCK_STREAM => {
            // For TCP, we just record the local port; listen() calls smoltcp listen.
            unsafe {
                let table = &mut *core::ptr::addr_of_mut!(SOCK_TABLE);
                if let Some(e) = &mut table[slot] {
                    e.listen_port = endpoint.port;
                }
            }
            0
        }
        SOCK_DGRAM => {
            // For UDP, bind the socket to the local endpoint immediately.
            unsafe {
                let net_ptr = core::ptr::addr_of_mut!(stack::NET);
                let state   = match &mut *net_ptr { Some(s) => s, None => return -100 };
                let handle  = { let table = &*core::ptr::addr_of!(SOCK_TABLE);
                                table[slot].as_ref().unwrap().handle };
                let sock    = state.sockets.get_mut::<UdpSocket>(handle);
                // INADDR_ANY must bind the port only; an explicit 0.0.0.0
                // would become the packets' source address (see dns.rs).
                // Port 0 means any.
                let port  = if endpoint.port == 0 { next_ephemeral_port() } else { endpoint.port };
                let bound = if endpoint.addr.is_unspecified() {
                    sock.bind(port)
                } else {
                    sock.bind(IpEndpoint::new(endpoint.addr, port))
                };
                match bound {
                    Ok(_)  => 0,
                    Err(_) => -98, // EADDRINUSE
                }
            }
        }
        _ => -22,
    }
}

/// Put a TCP socket into passive listen mode.
pub unsafe fn sys_listen(sfd: i64, _backlog: i32) -> i64 {
    let slot = match slot_from_fd(sfd) { Some(s) => s, None => return -9 };

    let (handle, port) = unsafe {
        let table = &*core::ptr::addr_of!(SOCK_TABLE);
        match table[slot].as_ref() {
            Some(e) if e.sock_type == SOCK_STREAM => (e.handle, e.listen_port),
            _ => return -38, // ENOTSOCK
        }
    };
    if port == 0 { return -22; } // must call bind first

    unsafe {
        let net_ptr = core::ptr::addr_of_mut!(stack::NET);
        let state   = match &mut *net_ptr { Some(s) => s, None => return -100 };
        let sock    = state.sockets.get_mut::<TcpSocket>(handle);
        match sock.listen(port) {
            Ok(_)  => {
                let table = &mut *core::ptr::addr_of_mut!(SOCK_TABLE);
                if let Some(e) = &mut table[slot] { e.listening = true; }
                0
            }
            Err(_) => -98,
        }
    }
}

/// Accept an incoming connection on a listening TCP socket.
///
/// Returns a new socket fd on success, -11 (EAGAIN) if no connection is
/// ready yet, or a negative error code.
pub unsafe fn sys_accept(sfd: i64) -> i64 {
    let slot = match slot_from_fd(sfd) { Some(s) => s, None => return -9 };
    count_call(slot);

    // Check there is an incoming connection.
    let handle = unsafe {
        let table = &*core::ptr::addr_of!(SOCK_TABLE);
        match table[slot].as_ref() {
            Some(e) if e.sock_type == SOCK_STREAM && e.listening => e.handle,
            _ => return -22,
        }
    };

    let is_active = unsafe {
        let net_ptr = core::ptr::addr_of_mut!(stack::NET);
        let state   = match &mut *net_ptr { Some(s) => s, None => return -100 };
        let sock    = state.sockets.get_mut::<TcpSocket>(handle);
        sock.is_active()
    };
    if !is_active { return -11; } // EAGAIN — no connection yet

    // Allocate a new socket slot for the accepted connection.
    // The accepted socket shares the same smoltcp handle for now (single-connection server).
    let new_slot = match alloc_slot() { Some(s) => s, None => return -24 };

    // Create a new TCP socket for future incoming connections (re-arm the listener).
    let new_handle = match unsafe { stack::tcp_socket_new() } {
        Some(h) => h,
        None    => return -12,
    };

    let port = unsafe {
        let table = &*core::ptr::addr_of!(SOCK_TABLE);
        table[slot].as_ref().map(|e| e.listen_port).unwrap_or(0)
    };

    // Replace the listener's handle with the new socket (re-arm for next connection).
    // The accepted connection keeps the old handle.
    let old_handle = unsafe {
        let table = &mut *core::ptr::addr_of_mut!(SOCK_TABLE);
        let entry  = table[slot].as_mut().unwrap();
        let old    = entry.handle;
        entry.handle      = new_handle;
        entry.listen_port = port;
        // Re-arm the new handle for listening.
        let net_ptr = core::ptr::addr_of_mut!(stack::NET);
        let state   = match &mut *net_ptr { Some(s) => s, None => return -100 };
        let _ = state.sockets.get_mut::<TcpSocket>(new_handle).listen(port);
        old
    };

    unsafe {
        let table = &mut *core::ptr::addr_of_mut!(SOCK_TABLE);
        table[new_slot] = Some(SocketEntry::new(old_handle, SOCK_STREAM)); // not a listener
    }
    (new_slot as i64) + FIRST
}

/// Send a datagram to a specific address (UDP).
pub unsafe fn sys_sendto(
    sfd: i64, buf_ptr: *const u8, len: usize,
    _flags: u32, addr_ptr: *const u8, addr_len: usize,
) -> i64 {
    let slot = match slot_from_fd(sfd) { Some(s) => s, None => return -9 };

    let handle = unsafe {
        let table = &*core::ptr::addr_of!(SOCK_TABLE);
        match table[slot].as_ref() {
            Some(e) if e.sock_type == SOCK_DGRAM => e.handle,
            _ => return -38,
        }
    };

    let buf      = unsafe { core::slice::from_raw_parts(buf_ptr, len) };
    let addr_buf = unsafe { core::slice::from_raw_parts(addr_ptr, addr_len) };
    let endpoint = match parse_sockaddr(addr_buf) { Some(e) => e, None => return -22 };

    unsafe {
        let net_ptr = core::ptr::addr_of_mut!(stack::NET);
        let state   = match &mut *net_ptr { Some(s) => s, None => return -100 };
        let sock    = state.sockets.get_mut::<UdpSocket>(handle);
        if !sock.is_open() { let _ = sock.bind(next_ephemeral_port()); }
        match sock.send_slice(buf, endpoint) {
            Ok(_)  => len as i64,
            Err(_) => -11,
        }
    }
}

/// Receive a datagram from any source (UDP).
/// `addr_ptr` and `addr_len_ptr` are optional out-params for the source address.
pub unsafe fn sys_recvfrom(
    sfd: i64, buf_ptr: *mut u8, len: usize,
    _flags: u32, addr_ptr: *mut u8, addr_len_ptr: *mut u32,
) -> i64 {
    let slot = match slot_from_fd(sfd) { Some(s) => s, None => return -9 };
    count_call(slot);

    let handle = unsafe {
        let table = &*core::ptr::addr_of!(SOCK_TABLE);
        match table[slot].as_ref() {
            Some(e) if e.sock_type == SOCK_DGRAM => e.handle,
            _ => return -38,
        }
    };

    let buf = unsafe { core::slice::from_raw_parts_mut(buf_ptr, len) };

    unsafe {
        let net_ptr = core::ptr::addr_of_mut!(stack::NET);
        let state   = match &mut *net_ptr { Some(s) => s, None => return -100 };
        let sock    = state.sockets.get_mut::<UdpSocket>(handle);
        if !sock.can_recv() { return -11; } // EAGAIN
        match sock.recv_slice(buf) {
            Ok((n, meta)) => {
                // Write source address into addr_ptr if provided.
                if !addr_ptr.is_null() && !addr_len_ptr.is_null() {
                    let out = core::slice::from_raw_parts_mut(addr_ptr, 16);
                    out[0] = 2; out[1] = 0; // AF_INET little-endian
                    let port = meta.endpoint.port;
                    out[2] = (port >> 8) as u8;
                    out[3] = port as u8;
                    if let IpAddress::Ipv4(ip4) = meta.endpoint.addr {
                        out[4..8].copy_from_slice(&ip4.0);
                    }
                    *addr_len_ptr = 16;
                }
                n as i64
            }
            Err(_) => -5,
        }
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
    let slot = match slot_from_fd(sfd) { Some(s) => s, None => return -9 };

    let sock_type = unsafe {
        let table = &*core::ptr::addr_of!(SOCK_TABLE);
        table[slot].as_ref().map(|e| e.sock_type).unwrap_or(0)
    };
    let addr_buf = unsafe { core::slice::from_raw_parts(addr_ptr, addr_len) };
    let endpoint = match parse_sockaddr(addr_buf) { Some(e) => e, None => return -22 };
    if sock_type != SOCK_STREAM {
        unsafe {
            let entry = entry(sfd).unwrap();
            entry.peer = Some(endpoint);
            if let Some(net) = &mut *core::ptr::addr_of_mut!(stack::NET) {
                let sock = net.sockets.get_mut::<UdpSocket>(entry.handle);
                if !sock.is_open() { let _ = sock.bind(next_ephemeral_port()); }
            }
        }
        return 0;
    }

    let handle = unsafe {
        let table = &*core::ptr::addr_of!(SOCK_TABLE);
        table[slot].as_ref().unwrap().handle
    };

    unsafe {
        let net_ptr = core::ptr::addr_of_mut!(stack::NET);
        let state   = match &mut *net_ptr { Some(s) => s, None => return -100 };
        let sock    = state.sockets.get_mut::<TcpSocket>(handle);
        let ctx     = state.iface.context();
        match sock.connect(ctx, endpoint, next_ephemeral_port()) {
            Ok(_)  => { entry(sfd).unwrap().started = true; 0 }
            Err(_) => -111,
        }
    }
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
        match sock.send_slice(buf) {
            Ok(n)  => n as i64,
            Err(_) => -32,
        }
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
        match sock.recv_slice(buf) {
            Ok(n)  => n as i64,
            Err(_) => -5,
        }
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

    unsafe { stack::socket_close(handle); }

    unsafe {
        let table = &mut *core::ptr::addr_of_mut!(SOCK_TABLE);
        table[slot] = None;
    }
    crate::kernel::kobj::forget(crate::kernel::kobj::Source::Internet(sfd as i32));
    0
}
