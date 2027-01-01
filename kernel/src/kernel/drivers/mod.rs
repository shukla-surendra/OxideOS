//! Hardware drivers for OxideOS.
//!
//! Each submodule owns a single hardware interface:
//!   serial   — UART serial port (COM1)
//!   pic      — 8259A Programmable Interrupt Controller
//!   timer    — 8253/8254 Programmable Interval Timer
//!   keyboard — keyboard decode pipeline (cross-arch) + 8042 PS/2 front end (x86)
//!   mouse    — PS/2 mouse packet decoder + cursor state (cross-arch)
//!   ata      — ATA/IDE disk controller, and the one place for all disks
//!   nvme     — NVMe disks, as on EC2
//!   ahci     — SATA disks (cross-arch)
//!   xhci     — USB controllers, and usb_hid: keyboards and mice on them (cross-arch)
//!   shutdown — ending programs before the machine is switched off
//!   net/     — network subsystem (PCI, NIC drivers, IP stack)
//!   sound/   — the sound card, and mixing what programs play
//!   screen   — the framebuffer, and larger ones in VMware on ARM
//!
//! serial, pic, timer, rtc, ata and the network cards are built on x86_64 only; the
//! aarch64 port has its own in `arch/aarch64/` (none for the network yet) and feeds
//! the shared keyboard decoder from virtio-input.

#[cfg(target_arch = "x86_64")]
pub mod serial;
#[cfg(target_arch = "x86_64")]
pub mod pic;
#[cfg(target_arch = "x86_64")]
pub mod timer;
#[cfg(target_arch = "x86_64")]
pub mod rtc;
pub mod keyboard;
pub mod mouse;
#[cfg(target_arch = "x86_64")]
pub mod ata;
#[cfg(target_arch = "x86_64")]
pub mod nvme;
pub mod ahci;
pub mod disk_store;
pub mod usb_hid;
pub mod xhci;
pub mod shutdown;
pub mod net;
pub mod sound;
#[cfg(feature = "gui")]
pub mod screen;

/// Look for up to `ms` milliseconds whether `done` says yes. Also works while no
/// interrupts arrive that count the time, but may then take longer to give up.
fn wait(ms: u64, mut done: impl FnMut() -> bool) -> bool {
    use crate::kernel::{arch::cpu, timer::get_ticks};
    let (end, begun) = (unsafe { get_ticks() } + ms / 10 + 1, cpu::cycles());
    loop {
        if done() { return true; }
        if unsafe { get_ticks() } > end || cpu::cycles().wrapping_sub(begun) > ms * 5_000_000 { return false; }
        core::hint::spin_loop();
    }
}
