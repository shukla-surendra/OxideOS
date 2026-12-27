//! Networking subsystem for OxideOS.
//!
//! Layer stack:
//!   pci.rs     — PCI bus enumeration (config-space port I/O)
//!   rtl8139.rs — RTL8139 Ethernet driver (QEMU)
//!   e1000.rs   — Intel e1000 driver (VirtualBox/VMware, I/O port)
//!   pcnet.rs   — AMD PCnet driver (VirtualBox PCnet-FAST III)
//!   card.rs    — whichever of them there is (ARM: no_card.rs)
//!   stack.rs   — smoltcp integration (Interface + SocketSet)
//!   socket.rs  — per-process socket table + syscall implementations

#[cfg(target_arch = "x86_64")]
pub mod pci;
#[cfg(target_arch = "x86_64")]
pub mod rtl8139;
#[cfg(target_arch = "x86_64")]
pub mod e1000;
#[cfg(target_arch = "x86_64")]
pub mod pcnet;
#[cfg(target_arch = "x86_64")]
pub mod card;
#[cfg(not(target_arch = "x86_64"))]
#[path = "no_card.rs"]
pub mod card;
pub mod stack;
pub mod socket;
pub mod dns;

/// Initialise the full networking subsystem.
pub unsafe fn init() {
    let found = unsafe { card::init() };

    if !found {
        crate::kernel::serial::SERIAL_PORT.write_str("[net] No supported NIC found\n");
    }

    // Also without a card: programs on this machine talk to each other.
    unsafe { stack::init() };
}

/// Drive the network stack (call every timer tick or GUI frame).
pub unsafe fn poll() {
    unsafe { stack::poll() };
}

/// Is there a card?
pub fn is_present() -> bool { card::address().is_some() }

/// Name of the active NIC for display purposes.
pub fn nic_name() -> &'static str { card::name() }

/// Poll DNS resolution once.  Returns packed IPv4 (i64 > 0), -6 (EAGAIN), or -105 (failed).
pub fn dns_resolve(hostname: &[u8]) -> i64 {
    dns::resolve(hostname)
}

/// Returns the current IP address (DHCP or static fallback).
pub fn get_ip() -> [u8; 4] {
    stack::get_ip()
}

/// The addresses in use, if there is a card.
#[allow(dead_code)] // the headless build has no settings
pub fn config() -> Option<stack::NetConfig> {
    is_present().then(|| unsafe { *core::ptr::addr_of!(stack::NET_CONFIG) })
}

/// Returns the NIC MAC address.
pub fn get_mac() -> Option<[u8; 6]> { card::address() }
