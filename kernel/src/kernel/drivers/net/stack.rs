//! smoltcp network stack integration with DHCP client.
//!
//! On init: attempts DHCP (up to 300 polls ≈ a few seconds).
//! Falls back to static 10.0.2.15/24 if DHCP times out.
//!
//! There is one interface, for the card and for traffic that stays on this
//! machine (127.0.0.1 and the card's own address). Frames for our own hardware
//! address are not given to the card but come back in through `RETURNING`.
//!
//! Call `init()` once after the RTL8139 driver is up, then call `poll()`
//! every GUI frame / timer tick.

extern crate alloc;

use alloc::{collections::VecDeque, vec::Vec};
use core::sync::atomic::Ordering;

use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::dhcpv4;
use smoltcp::socket::tcp::{self, Socket as TcpSocket};
use smoltcp::socket::udp::{self, Socket as UdpSocket};
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, IpAddress, IpCidr, Ipv4Address, Ipv4Cidr};

use super::rtl8139;
use super::e1000;
use super::pcnet;

// ── Resolved network configuration ────────────────────────────────────────

#[derive(Clone, Copy)]
pub struct NetConfig {
    pub ip:         [u8; 4],
    pub prefix_len: u8,
    pub gateway:    [u8; 4],
    /// DNS server (default: QEMU slirp DNS at 10.0.2.3)
    pub dns:        [u8; 4],
    pub dhcp_ok:    bool,
}

pub static mut NET_CONFIG: NetConfig = NetConfig {
    ip:         [10, 0, 2, 15],
    prefix_len: 24,
    gateway:    [10, 0, 2, 2],
    dns:        [10, 0, 2, 3],
    dhcp_ok:    false,
};

// ── Global network state ───────────────────────────────────────────────────

pub struct NetState {
    pub iface:       Interface,
    pub sockets:     SocketSet<'static>,
    pub dhcp_handle: Option<SocketHandle>,
}

pub static mut NET: Option<NetState> = None;

// ── smoltcp Device implementation ──────────────────────────────────────────

pub struct NicDevice;

impl Device for NicDevice {
    type RxToken<'a> = RtlRxToken;
    type TxToken<'a> = RtlTxToken;

    fn receive(&mut self, _ts: Instant) -> Option<(RtlRxToken, RtlTxToken)> {
        let mut buf = [0u8; 1514];
        if let Some(frame) = returning().pop_front() {
            buf[..frame.len()].copy_from_slice(&frame);
            return Some((RtlRxToken { data: buf, len: frame.len() }, RtlTxToken));
        }
        let n = loop { let n = unsafe {
            // Try RTL8139 first, then e1000.
            let n = {
                let ptr = core::ptr::addr_of_mut!(rtl8139::DRIVER);
                match &mut *ptr { Some(nic) => nic.recv(&mut buf), None => 0 }
            };
            if n > 0 { n } else {
                let n2 = {
                    let ptr = core::ptr::addr_of_mut!(e1000::DRIVER);
                    match &mut *ptr { Some(nic) => nic.recv(&mut buf), None => 0 }
                };
                if n2 > 0 { n2 } else {
                    let ptr = core::ptr::addr_of_mut!(pcnet::DRIVER);
                    match &mut *ptr { Some(nic) => nic.recv(&mut buf), None => 0 }
                }
            }
        };
        if !pretends_to_be_local(&buf[..n]) { break n; } };
        if n == 0 { return None; }
        Some((RtlRxToken { data: buf, len: n }, RtlTxToken))
    }

    fn transmit(&mut self, _ts: Instant) -> Option<RtlTxToken> {
        Some(RtlTxToken)
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = 1514;
        caps
    }
}

// ── Traffic that stays here ─────────────────────────────────────────────────

pub const LOCAL: Ipv4Address = Ipv4Address::new(127, 0, 0, 1);
/// The hardware address of the interface; this one if there is no card.
static mut MAC: [u8; 6] = [2, 0, 0, 0, 0, 1];
static mut RETURNING: VecDeque<Vec<u8>> = VecDeque::new();

fn returning() -> &'static mut VecDeque<Vec<u8>> { unsafe { &mut *(&raw mut RETURNING) } }
fn mac() -> [u8; 6] { unsafe { *(&raw const MAC) } }

/// Is this address one of this machine's?
pub fn is_here(ip: [u8; 4]) -> bool { ip[0] == 127 || (ip == get_ip() && ip != [0; 4]) }

fn ip_at(frame: &[u8], at: usize) -> [u8; 4] { frame.get(at..at + 4).map_or([0; 4], |b| b.try_into().unwrap()) }

fn stays_here(frame: &[u8]) -> bool {
    match frame.get(12..14) {
        Some([8, 0]) => frame[..6] == mac() || ip_at(frame, 26)[0] == 127 || ip_at(frame, 30)[0] == 127,
        Some([8, 6]) => frame[..6] == mac() || is_here(ip_at(frame, 38)), // who has one of our addresses?
        _ => false,
    }
}

/// Nobody outside may send as, or to, an address that only exists in here.
fn pretends_to_be_local(frame: &[u8]) -> bool {
    match frame.get(12..14) {
        Some([8, 0]) => is_here(ip_at(frame, 26)) || ip_at(frame, 30)[0] == 127,
        Some([8, 6]) => ip_at(frame, 28)[0] == 127 || ip_at(frame, 38)[0] == 127,
        _ => false,
    }
}

/// When to tell the interface again whose the local addresses are: it forgets
/// after a minute, and asking would hold up other traffic.
static mut INTRODUCE_AT: Instant = Instant::ZERO;

fn introduce(now: Instant) {
    unsafe {
        if now < INTRODUCE_AT { return; }
        INTRODUCE_AT = now + smoltcp::time::Duration::from_secs(20);
    }
    let mac = mac();
    for ip in [LOCAL.0, get_ip()] {
        if ip == [0; 4] { continue; }
        // An ARP reply from ourselves to ourselves
        returning().push_back([&mac[..], &mac, &[8, 6, 0, 1, 8, 0, 6, 4, 0, 2], &mac, &ip, &mac, &ip].concat());
    }
}

fn set_address(iface: &mut Interface, address: Option<IpCidr>) {
    // The card's comes first: it is the source of what goes out.
    iface.update_ip_addrs(|all| {
        all.clear();
        if let Some(a) = address { all.push(a).ok(); }
        all.push(IpCidr::new(IpAddress::Ipv4(LOCAL), 8)).ok();
    });
    unsafe { INTRODUCE_AT = Instant::ZERO; }
}

pub struct RtlRxToken { data: [u8; 1514], len: usize }
pub struct RtlTxToken;

impl RxToken for RtlRxToken {
    fn consume<R, F>(self, f: F) -> R where F: FnOnce(&mut [u8]) -> R {
        let mut buf = self.data;
        f(&mut buf[..self.len])
    }
}

impl TxToken for RtlTxToken {
    fn consume<R, F>(self, len: usize, f: F) -> R where F: FnOnce(&mut [u8]) -> R {
        let mut buf = [0u8; 1514];
        let result = f(&mut buf[..len]);
        if stays_here(&buf[..len]) {
            // One that is too many is lost, as on a wire, and sent again.
            if returning().len() < 512 { returning().push_back(buf[..len].into()); }
            return result;
        }
        unsafe {
            // Send via whichever driver is present.
            let ptr = core::ptr::addr_of_mut!(rtl8139::DRIVER);
            if let Some(nic) = &mut *ptr {
                nic.send(&buf[..len]);
            } else {
                let ptr = core::ptr::addr_of_mut!(e1000::DRIVER);
                if let Some(nic) = &mut *ptr {
                    nic.send(&buf[..len]);
                } else {
                    let ptr = core::ptr::addr_of_mut!(pcnet::DRIVER);
                    if let Some(nic) = &mut *ptr {
                        nic.send(&buf[..len]);
                    }
                }
            }
        }
        result
    }
}

// ── Initialisation ─────────────────────────────────────────────────────────

pub unsafe fn init() {
    // Get MAC from whichever driver initialised successfully.
    let mac = unsafe {
        if rtl8139::PRESENT.load(Ordering::Relaxed) {
            let ptr = core::ptr::addr_of!(rtl8139::DRIVER);
            match &*ptr { Some(d) => d.mac, None => return }
        } else if e1000::PRESENT.load(Ordering::Relaxed) {
            let ptr = core::ptr::addr_of!(e1000::DRIVER);
            match &*ptr { Some(d) => d.mac, None => return }
        } else if pcnet::PRESENT.load(Ordering::Relaxed) {
            let ptr = core::ptr::addr_of!(pcnet::DRIVER);
            match &*ptr { Some(d) => d.mac, None => return }
        } else {
            (*core::ptr::addr_of_mut!(NET_CONFIG)).ip = [0; 4];
            mac()
        }
    };
    unsafe { MAC = mac; }

    let hw_addr = EthernetAddress(mac);
    let config  = Config::new(hw_addr.into());
    let now     = timestamp();

    let mut nic   = NicDevice;
    let mut iface = Interface::new(config, &mut nic, now);

    let mut sockets = SocketSet::new(alloc::vec![]);

    if !super::is_present() {
        set_address(&mut iface, None);
        unsafe { *core::ptr::addr_of_mut!(NET) = Some(NetState { iface, sockets, dhcp_handle: None }); }
        return;
    }

    // Add DHCP socket — smoltcp will send DISCOVER automatically on first poll.
    let dhcp_socket  = dhcpv4::Socket::new();
    let dhcp_handle  = sockets.add(dhcp_socket);

    // Spin-poll until we get a DHCP lease or give up (≈300 poll cycles).
    let mut got_config = false;
    for _ in 0..300u32 {
        let now = timestamp();
        iface.poll(now, &mut nic, &mut sockets);

        let event = sockets.get_mut::<dhcpv4::Socket>(dhcp_handle).poll();
        if let Some(dhcpv4::Event::Configured(cfg)) = event {
            apply_dhcp_config(&mut iface, &cfg);
            got_config = true;
            break;
        }

        // ~1 ms busy wait so smoltcp sees time advancing between retransmits.
        for _ in 0..50_000u32 { core::hint::spin_loop(); }
    }

    if !got_config {
        // Static fallback — works fine for QEMU user-mode networking.
        let ip   = Ipv4Address::new(10, 0, 2, 15);
        let cidr = IpCidr::new(IpAddress::Ipv4(ip), 24);
        let gw   = Ipv4Address::new(10, 0, 2, 2);
        set_address(&mut iface, Some(cidr));
        iface.routes_mut().add_default_ipv4_route(gw).ok();
        unsafe { crate::kernel::serial::SERIAL_PORT
            .write_str("[net] DHCP timeout — static 10.0.2.15/24\n"); }
    }

    unsafe {
        let ptr = core::ptr::addr_of_mut!(NET);
        *ptr = Some(NetState { iface, sockets, dhcp_handle: Some(dhcp_handle) });
    }
}

/// Apply a DHCP lease to the interface and store it in NET_CONFIG.
fn apply_dhcp_config(iface: &mut Interface, cfg: &dhcpv4::Config<'_>) {
    // Update IP.
    let cidr: Ipv4Cidr = cfg.address;
    set_address(iface, Some(IpCidr::Ipv4(cidr)));

    // Update gateway.
    if let Some(gw) = cfg.router {
        iface.routes_mut().add_default_ipv4_route(gw).ok();
        unsafe { (*core::ptr::addr_of_mut!(NET_CONFIG)).gateway = gw.0; }
    }

    // Store in NET_CONFIG.
    unsafe {
        let nc = &mut *core::ptr::addr_of_mut!(NET_CONFIG);
        nc.ip         = cidr.address().0;
        nc.prefix_len = cidr.prefix_len();
        nc.dhcp_ok    = true;

        // Use first DNS server if provided, else keep QEMU default 10.0.2.3.
        if let Some(dns) = cfg.dns_servers.first() {
            nc.dns = dns.0;
        }
    }

    // Print lease info.
    let ip     = unsafe { (*core::ptr::addr_of!(NET_CONFIG)).ip };
    let pfxlen = unsafe { (*core::ptr::addr_of!(NET_CONFIG)).prefix_len };
    unsafe {
        let s = &crate::kernel::serial::SERIAL_PORT;
        s.write_str("[net] DHCP lease — ");
        s.write_decimal(ip[0] as u32); s.write_str(".");
        s.write_decimal(ip[1] as u32); s.write_str(".");
        s.write_decimal(ip[2] as u32); s.write_str(".");
        s.write_decimal(ip[3] as u32); s.write_str("/");
        s.write_decimal(pfxlen as u32);
        s.write_str("\n");
    }
}

// ── Polling ────────────────────────────────────────────────────────────────

pub unsafe fn poll() {
    let ptr = core::ptr::addr_of_mut!(NET);
    if let Some(state) = &mut *ptr {
        let now = timestamp();
        let mut nic = NicDevice;
        introduce(now);
        if state.iface.poll(now, &mut nic, &mut state.sockets) { crate::kernel::scheduler::wake_event_waiters(); }
        finish_closing(state);

        // Keep processing DHCP events (renewal, reconfiguration).
        if let Some(h) = state.dhcp_handle {
            let event = state.sockets.get_mut::<dhcpv4::Socket>(h).poll();
            match event {
                Some(dhcpv4::Event::Configured(cfg)) => {
                    apply_dhcp_config(&mut state.iface, &cfg);
                }
                Some(dhcpv4::Event::Deconfigured) => {
                    set_address(&mut state.iface, None);
                    (*core::ptr::addr_of_mut!(NET_CONFIG)).dhcp_ok = false;
                }
                None => {}
            }
        }
    }
}

pub fn timestamp() -> Instant {
    let ticks = unsafe { crate::kernel::timer::get_ticks() };
    Instant::from_millis((ticks * 10) as i64)
}

// ── Socket helpers (used by socket.rs and dns.rs) ─────────────────────────

pub unsafe fn tcp_socket_new() -> Option<SocketHandle> {
    unsafe {
        let ptr = core::ptr::addr_of_mut!(NET);
        let state = match &mut *ptr { Some(s) => s, None => return None };

        // The stack is only polled once per GUI frame / console tick, so the
        // receive window bounds throughput: with 4 KB a web page crawled in
        // one tiny window per poll. 64 KB (smoltcp negotiates window scaling)
        // lets a whole TLS record or HTML page arrive between polls.
        let rx = tcp::SocketBuffer::new(alloc::vec![0u8; 64 * 1024]);
        let tx = tcp::SocketBuffer::new(alloc::vec![0u8; 16 * 1024]);
        Some(state.sockets.add(TcpSocket::new(rx, tx)))
    }
}

pub unsafe fn udp_socket_new() -> Option<SocketHandle> {
    unsafe {
        let ptr = core::ptr::addr_of_mut!(NET);
        let state = match &mut *ptr { Some(s) => s, None => return None };

        let rx = udp::PacketBuffer::new(
            alloc::vec![udp::PacketMetadata::EMPTY; 64],
            alloc::vec![0u8; 64 * 1024],
        );
        let tx = udp::PacketBuffer::new(
            alloc::vec![udp::PacketMetadata::EMPTY; 16],
            alloc::vec![0u8; 4096],
        );
        Some(state.sockets.add(UdpSocket::new(rx, tx)))
    }
}

/// TCP sockets that nobody has any more, and until when they may still send
/// what is left and say goodbye.
static mut CLOSING: alloc::vec::Vec<(SocketHandle, Instant)> = alloc::vec::Vec::new();

pub unsafe fn socket_close(handle: SocketHandle) {
    unsafe {
        let ptr = core::ptr::addr_of_mut!(NET);
        let Some(state) = &mut *ptr else { return };
        let is_tcp = state.sockets.iter().any(|(h, s)| h == handle && matches!(s, smoltcp::socket::Socket::Tcp(_)));
        if !is_tcp { state.sockets.remove(handle); return; }
        state.sockets.get_mut::<TcpSocket>(handle).close();
        (*core::ptr::addr_of_mut!(CLOSING)).push((handle, timestamp() + smoltcp::time::Duration::from_secs(10)));
    }
}

fn finish_closing(state: &mut NetState) {
    let closing = unsafe { &mut *core::ptr::addr_of_mut!(CLOSING) };
    let now = timestamp();
    closing.retain(|&(handle, until)| {
        let sock = state.sockets.get_mut::<TcpSocket>(handle);
        // Nothing is late that never left the machine.
        let done = sock.state() == tcp::State::TimeWait && sock.remote_endpoint().is_some_and(|e| matches!(e.addr, IpAddress::Ipv4(ip) if is_here(ip.0)));
        let keep = now < until && sock.is_open() && !done;
        if !keep { state.sockets.remove(handle); }
        keep
    });
}

/// Returns the current IP address (from DHCP or static fallback).
pub fn get_ip() -> [u8; 4] {
    unsafe { (*core::ptr::addr_of!(NET_CONFIG)).ip }
}

/// Returns the DNS server IP.
pub fn get_dns() -> [u8; 4] {
    unsafe { (*core::ptr::addr_of!(NET_CONFIG)).dns }
}
