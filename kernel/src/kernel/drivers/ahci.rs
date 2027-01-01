//! SATA disks through an AHCI controller, polled, one command at a time.
//!
//! Most PCs of the last fifteen years have one, and VMware's virtual disks are SATA. Each port has a **command list** in
//! memory; a command points at a table holding the ATA command (a "FIS") and
//! the memory to transfer. Data goes through one buffer per port, so callers
//! can use memory the controller couldn't reach directly.
//!
//! CD-ROM drives sit on the same controller and are skipped.

use super::net::pci;
use super::wait;
use crate::kernel::arch::cpu;
use crate::kernel::paging_allocator as pa;
use crate::kernel::serial::SERIAL_PORT;

/// PCI class and subclass.
const STORAGE: u8 = 0x01;
const SATA: u8 = 0x06;

/// Largest transfer in one command.
const MAX_BYTES: usize = 64 * 1024;

// Controller registers.
const GHC: u64 = 0x04;
const GHC_AHCI_ENABLE: u32 = 1 << 31;
const GHC_INTERRUPTS: u32 = 1 << 1;
const PORTS_IMPLEMENTED: u64 = 0x0C;

// Port registers, at 0x100 + 0x80 * port.
const CLB: u64 = 0x00; // command list address, 64-bit
const FB: u64 = 0x08; // received-FIS address, 64-bit
const IS: u64 = 0x10;
const IE: u64 = 0x14;
const CMD: u64 = 0x18;
const TFD: u64 = 0x20;
const SIG: u64 = 0x24;
const SSTS: u64 = 0x28;
const SERR: u64 = 0x30;
const CI: u64 = 0x38;

const CMD_START: u32 = 1 << 0;
const CMD_SPIN_UP: u32 = 1 << 1;
const CMD_POWER_ON: u32 = 1 << 2;
const CMD_FIS_ENABLE: u32 = 1 << 4;
const CMD_FIS_RUNNING: u32 = 1 << 14;
const CMD_RUNNING: u32 = 1 << 15;
const TFD_ERROR: u32 = 1 << 0;
const TFD_BUSY: u32 = 1 << 7 | 1 << 3; // BSY, DRQ
const IS_FATAL: u32 = 0x7800_0000; // task file, bus and interface errors
const SIG_DISK: u32 = 0x0000_0101;

// ATA commands.
const IDENTIFY: u8 = 0xEC;
const READ_DMA_EXT: u8 = 0x25;
const WRITE_DMA_EXT: u8 = 0x35;
const FLUSH_CACHE_EXT: u8 = 0xEA;

// Offsets in a port's page of structures.
const LIST: usize = 0;
const RECEIVED_FIS: usize = 0x400;
const TABLE: usize = 0x500;
const REGIONS: usize = TABLE + 0x80;

/// One disk.
pub struct Port {
    regs: u64,
    page: *mut u8,
    data: *mut u8,
    pub sectors: u64,
    /// Something was written since the last flush.
    unflushed: bool,
}

/// Find the disks on every controller. Needs the heap.
pub unsafe fn find(mut found: impl FnMut(Port)) {
    unsafe {
        for dev in pci::of_class(STORAGE, SATA) {
            let Some((base, size)) = dev.mem_bar(5) else { continue };
            dev.enable_bus_mastering();
            let regs = match pa::map_mmio(base, size.min(0x1100)) {
                Ok(regs) => regs as u64,
                Err(why) => { SERIAL_PORT.write_fmt(format_args!("ahci: registers at {base:#x}: {why}\n")); continue; }
            };
            let ghc = (regs + GHC) as *mut u32;
            ghc.write_volatile((ghc.read_volatile() | GHC_AHCI_ENABLE) & !GHC_INTERRUPTS);
            let ports = ((regs + PORTS_IMPLEMENTED) as *const u32).read_volatile();
            let ports = || (0..32u64).filter(|n| ports >> n & 1 == 1).map(|n| regs + 0x100 + n * 0x80);
            // Power every port up, then give the links a moment to come up.
            for port in ports() {
                let cmd = (port + CMD) as *mut u32;
                cmd.write_volatile(cmd.read_volatile() | CMD_SPIN_UP | CMD_POWER_ON);
            }
            wait(50, || false);
            for port in ports() {
                if let Some(p) = Port::open(port) { found(p); }
            }
        }
    }
}

unsafe fn dma(bytes: usize) -> *mut u8 {
    unsafe { pa::alloc_dma(bytes) }.expect("ahci: out of memory") as *mut u8
}

fn phys(p: *mut u8) -> u64 {
    p as u64 - pa::get_hhdm_offset()
}

impl Port {
    unsafe fn read_reg(&self, off: u64) -> u32 {
        unsafe { ((self.regs + off) as *const u32).read_volatile() }
    }

    unsafe fn write_reg(&self, off: u64, v: u32) {
        unsafe { ((self.regs + off) as *mut u32).write_volatile(v) }
    }

    /// Set up a port, if there is a disk on it.
    unsafe fn open(regs: u64) -> Option<Self> {
        unsafe {
            // Nothing connected, or no link.
            if ((regs + SSTS) as *const u32).read_volatile() & 0xF != 3 { return None; }

            let mut port = Port { regs, page: dma(4096), data: dma(MAX_BYTES), sectors: 0, unflushed: false };
            port.stop();
            for (reg, off) in [(CLB, LIST), (FB, RECEIVED_FIS)] {
                let at = phys(port.page.add(off));
                port.write_reg(reg, at as u32);
                port.write_reg(reg + 4, (at >> 32) as u32);
            }
            port.write_reg(IE, 0);
            let ready = port.start();
            // The device's signature arrives as a FIS, so it is only there now.
            if port.read_reg(SIG) != SIG_DISK {
                port.stop();
                return None;
            }
            if !ready || !port.command(IDENTIFY, 0, 512, false) {
                SERIAL_PORT.write_str("ahci: disk did not identify itself\n");
                return None;
            }
            let word = |i: usize| (port.data as *const u16).add(i).read_volatile() as u64;
            // Word 106 says when sectors aren't 512 bytes; word 83, bit 10 is
            // support for the 48-bit commands used here.
            if word(106) & 0xD000 == 0x5000 || word(83) & 1 << 10 == 0 {
                SERIAL_PORT.write_str("ahci: unsupported disk, skipping\n");
                return None;
            }
            port.sectors = word(100) | word(101) << 16 | word(102) << 32 | word(103) << 48;
            Some(port)
        }
    }

    unsafe fn stop(&self) {
        unsafe {
            self.write_reg(CMD, self.read_reg(CMD) & !CMD_START);
            wait(500, || self.read_reg(CMD) & CMD_RUNNING == 0);
            self.write_reg(CMD, self.read_reg(CMD) & !CMD_FIS_ENABLE);
            wait(500, || self.read_reg(CMD) & CMD_FIS_RUNNING == 0);
        }
    }

    unsafe fn start(&self) -> bool {
        unsafe {
            self.write_reg(SERR, !0);
            self.write_reg(IS, !0);
            self.write_reg(CMD, self.read_reg(CMD) | CMD_FIS_ENABLE);
            let ready = wait(1000, || self.read_reg(TFD) & TFD_BUSY == 0);
            self.write_reg(CMD, self.read_reg(CMD) | CMD_START);
            ready
        }
    }

    /// Run one command, transferring `bytes` to or from `self.data`.
    unsafe fn command(&mut self, command: u8, lba: u64, bytes: usize, write: bool) -> bool {
        unsafe {
            let l = lba.to_le_bytes();
            let n = if command == IDENTIFY { [0, 0] } else { ((bytes / 512) as u16).to_le_bytes() };
            // Register FIS, host to device: command, LBA (split in two), count.
            let fis: [u8; 20] = [
                0x27, 0x80, command, 0, l[0], l[1], l[2], 0x40, l[3], l[4], l[5], 0, n[0], n[1],
                0, 0, 0, 0, 0, 0,
            ];
            core::ptr::copy_nonoverlapping(fis.as_ptr(), self.page.add(TABLE), fis.len());
            let region = self.page.add(REGIONS) as *mut u32;
            let data = phys(self.data);
            region.write_volatile(data as u32);
            region.add(1).write_volatile((data >> 32) as u32);
            region.add(3).write_volatile((bytes as u32).saturating_sub(1));

            // Command header: FIS length in dwords, direction, region count.
            let header = self.page.add(LIST) as *mut u32;
            let table = phys(self.page.add(TABLE));
            header.write_volatile(5 | (write as u32) << 6 | ((bytes > 0) as u32) << 16);
            header.add(1).write_volatile(0);
            header.add(2).write_volatile(table as u32);
            header.add(3).write_volatile((table >> 32) as u32);
            cpu::device_fence();

            self.write_reg(IS, !0);
            self.write_reg(CI, 1);
            let failed = || self.read_reg(IS) & IS_FATAL != 0;
            let finished = wait(10_000, || self.read_reg(CI) & 1 == 0 || failed());
            cpu::device_fence();
            if finished && !failed() && self.read_reg(TFD) & TFD_ERROR == 0 { return true; }

            SERIAL_PORT.write_fmt(format_args!("ahci: command {command:#x} at sector {lba} failed, status {:#x}\n",
                                               self.read_reg(TFD)));
            self.stop(); // an error halts the port until it is restarted
            self.start();
            false
        }
    }

    /// Read whole sectors.
    pub unsafe fn read(&mut self, lba: u64, buf: &mut [u8]) -> bool {
        buf.chunks_mut(MAX_BYTES).zip((lba..).step_by(MAX_BYTES / 512)).all(|(part, lba)| unsafe {
            let ok = self.command(READ_DMA_EXT, lba, part.len(), false);
            if ok { core::ptr::copy_nonoverlapping(self.data, part.as_mut_ptr(), part.len()); }
            ok
        })
    }

    /// Write whole sectors. They are safe from a power cut only after a `flush`.
    pub unsafe fn write(&mut self, lba: u64, buf: &[u8]) -> bool {
        self.unflushed = true;
        buf.chunks(MAX_BYTES).zip((lba..).step_by(MAX_BYTES / 512)).all(|(part, lba)| unsafe {
            core::ptr::copy_nonoverlapping(part.as_ptr(), self.data, part.len());
            self.command(WRITE_DMA_EXT, lba, part.len(), true)
        })
    }

    /// Make the disk store what it has only in its cache so far.
    pub unsafe fn flush(&mut self) -> bool {
        if self.unflushed { self.unflushed = !unsafe { self.command(FLUSH_CACHE_EXT, 0, 0, false) }; }
        !self.unflushed
    }
}
