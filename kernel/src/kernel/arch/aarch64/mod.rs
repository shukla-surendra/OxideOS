//! AArch64 (ARMv8-A) architecture-specific code.
//!
//! Port status — implemented feature by feature, mirroring `arch/x86_64/`:
//!   [x] serial.rs       PL011 UART (QEMU virt)        (x86: drivers/serial)
//!   [x] cpu_setup.rs   entry, stack, control registers (x86: gdt + boot_init)
//!   [x] page_table.rs   entries, TTBR0/TTBR1, flushing (x86: page_table)
//!   [x] exceptions.rs   EL1 vector table + handlers   (x86: idt + interrupts)
//!   [x] user_mode.rs    entering and leaving programs (x86: proc/user_mode)
//!   [x] fpu.rs          vector registers of programs  (x86: fpu)
//!   [x] linux_calls.rs  numbers of Linux calls     (x86: sys/syscall_handler)
//!   [x] signal_frame.rs handlers for signals          (x86: signal_frame)
//!   [x] timer.rs        ARM generic timer, polled     (x86: PIT in drivers/timer)
//!   [x] rtc.rs          PL031 real-time clock         (x86: CMOS in drivers/rtc)
//!   [x] psci.rs         PSCI power off / reset        (x86: power)
//!   [x] virtio_input.rs virtio-mmio mouse+keyboard    (x86: 8042 in drivers/keyboard + gui/mouse)
//!   [x] xhci.rs, usb_hid.rs  USB keyboard + pointer  (x86: none)
//!   [x] ahci.rs         SATA disks
//!   [x] disks.rs        the ata.rs API over both kinds of disk
//!   [x] virtio_blk.rs   virtio-mmio block device      (x86: ATA PIO in drivers/ata)
//!   [x] gic.rs, gicv3.rs  interrupt controller        (x86: pic)
//!
//! See docs/arm/ for the full porting plan and design notes.

pub mod ahci;
pub mod cores;
pub mod cpu_setup;
pub mod disks;
pub mod exceptions;
pub mod fpu;
pub mod gic;
pub mod gicv3;
pub mod linux_calls;
pub mod page_table;
pub mod pci;
pub mod platform;
pub mod psci;
pub use psci as power;
pub mod rtc;
pub mod serial;
pub mod signal_frame;
pub mod timer;
#[cfg(feature = "program-tests")]
pub mod program_tests;
pub mod usb_hid;
pub mod user_mode;
pub mod virtio_blk;
pub mod virtio_input;
pub mod xhci;
