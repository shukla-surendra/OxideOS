//! The network card of this machine, whichever of the three kinds it is.

use core::sync::atomic::Ordering;
use super::{e1000, pci, pcnet, rtl8139};

/// `$then` with the driver that found its card as `$nic`, or `$none`.
macro_rules! with_card { ($nic:ident => $then:expr, $none:expr) => { unsafe {
    if let Some($nic) = &mut *(&raw mut rtl8139::DRIVER) { $then }
    else if let Some($nic) = &mut *(&raw mut e1000::DRIVER) { $then }
    else if let Some($nic) = &mut *(&raw mut pcnet::DRIVER) { $then }
    else { $none }
} } }

/// Look for a card. False if there is none that has a driver.
pub unsafe fn init() -> bool {
    pci::enumerate_to_serial();
    unsafe { rtl8139::init() || e1000::init() || pcnet::init() }
}

/// Its hardware address, if there is a card.
pub fn address() -> Option<[u8; 6]> {
    let present = [&rtl8139::PRESENT, &e1000::PRESENT, &pcnet::PRESENT].iter().any(|p| p.load(Ordering::Relaxed));
    if !present { return None; }
    with_card!(nic => Some(nic.mac), None)
}

pub fn name() -> &'static str {
    if rtl8139::PRESENT.load(Ordering::Relaxed) { return "RTL8139"; }
    if e1000::PRESENT.load(Ordering::Relaxed)   { return "e1000";   }
    if pcnet::PRESENT.load(Ordering::Relaxed)   { return "PCnet";   }
    "None"
}

/// Take one frame that arrived. 0 if there is none.
pub unsafe fn receive(buf: &mut [u8]) -> usize { with_card!(nic => nic.recv(buf), 0) }

pub unsafe fn send(frame: &[u8]) { with_card!(nic => { nic.send(frame); }, ()) }

/// Allocate a zero-filled `T` in physically contiguous, HHDM-mapped memory,
/// suitable for handing to a NIC as a DMA target.
///
/// NIC drivers turn buffer pointers into bus addresses with `virt - hhdm`,
/// which is only correct for HHDM memory.  `Box` memory comes from the kernel
/// heap at 0xFFFFFF00_0000_0000, outside the HHDM and not physically
/// contiguous, so DMA rings and buffers must come from here instead.
///
/// Only for types whose all-zero bit pattern is a valid value (byte arrays,
/// plain-old-data descriptor rings).  The memory lives for the rest of the
/// kernel's life.  Panics if no contiguous run of frames is free.
pub(crate) fn dma_zeroed<T>() -> &'static mut T {
    let layout = core::alloc::Layout::new::<T>();
    assert!(layout.align() <= 4096, "DMA type alignment above a page");
    let virt = unsafe { crate::kernel::paging_allocator::alloc_dma(layout.size()) }
        .expect("net: out of contiguous memory for DMA buffers");
    unsafe { &mut *(virt as *mut T) }
}
