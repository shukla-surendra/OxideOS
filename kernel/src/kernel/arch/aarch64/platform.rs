//! Which machine is this?
//!
//! The serial, GICv2, RTC and virtio-mmio drivers use QEMU `virt`'s fixed
//! addresses. Other machines have something else there, or nothing: VMware
//! Fusion has no PL011 and no virtio-mmio, and waiting for its missing UART to
//! become ready never ends. Off QEMU those drivers stay unused.

use core::sync::atomic::{AtomicBool, Ordering};

static QEMU_VIRT: AtomicBool = AtomicBool::new(false);

/// True on QEMU's `virt` board. False until [`detect`] has run.
pub fn is_qemu_virt() -> bool {
    QEMU_VIRT.load(Ordering::Relaxed)
}

/// Identify the machine by the vendor in the ACPI root pointer: QEMU's tables
/// say "BOCHS ". With no ACPI at all (`-no-acpi`), assume QEMU.
pub unsafe fn detect() {
    let qemu = match crate::RSDP_REQUEST.get_response() {
        // Base revision 2 gives an address that is already mapped.
        Some(r) => unsafe { *((r.address() as *const u8).add(9) as *const [u8; 6]) == *b"BOCHS " },
        None => true,
    };
    QEMU_VIRT.store(qemu, Ordering::Relaxed);
}
