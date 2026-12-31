//! Switching the machine off, or starting it again. (ARM: psci.rs)
//!
//! As the ACPI tables say (acpi.rs); if there are none, with the ports that QEMU,
//! Bochs and VirtualBox have for it.

use core::arch::asm;
use crate::kernel::serial::SERIAL_PORT;

#[inline]
unsafe fn outw(port: u16, val: u16) {
    asm!("out dx, ax", in("dx") port, in("ax") val, options(nostack, nomem));
}

#[inline]
unsafe fn outb(port: u16, val: u8) {
    asm!("out dx, al", in("dx") port, in("al") val, options(nostack, nomem));
}

/// Switch off at once.
pub fn poweroff() -> ! {
    unsafe {
        SERIAL_PORT.write_str("OxideOS: shutting down...\n");
        crate::kernel::ext2::unmount();
        crate::kernel::ata::flush_all();

        super::acpi::off();
        // Still running: the ports of some hypervisors.
        outw(0x604, 0x2000);  // QEMU
        outw(0xB004, 0x2000); // Bochs
        outw(0x4004, 0x3400); // VirtualBox
        outw(0x0404, 0x2000); // Common default

        asm!("cli");
        loop { asm!("hlt"); }
    }
}

pub fn reboot() -> ! {
    unsafe {
        SERIAL_PORT.write_str("OxideOS: rebooting...\n");
        crate::kernel::ext2::unmount();
        crate::kernel::ata::flush_all();
        for _ in 0..0xFF_FFFFu32 {
            let status: u8;
            asm!("in al, 0x64", out("al") status, options(nostack, nomem));
            if (status & 0x02) == 0 { break; }
        }
        outb(0x64, 0xFE);
        asm!("lidt [{idtr}]", "int3", idtr = in(reg) &[0u8; 10], options(nostack));
        loop { asm!("hlt"); }
    }
}
