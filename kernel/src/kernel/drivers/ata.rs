//! ATA driver — primary and secondary buses, master and slave drives.
//!
//! Probes all four positions:
//!   DISKS[0] = Primary   Master  (0x1F0 / 0x3F6)
//!   DISKS[1] = Primary   Slave   (0x1F0 / 0x3F6, device-select bit 4)
//!   DISKS[2] = Secondary Master  (0x170 / 0x376)
//!   DISKS[3] = Secondary Slave   (0x170 / 0x376, device-select bit 4)
//!
//! Transfers use the controller's bus-master DMA when it has it, and programmed
//! I/O (PIO) otherwise, many sectors per command either way. Written data may
//! stay in the drive's own cache until `flush`.
//!
//! Each position is probed independently. Backward-compatible wrapper
//! functions keep the old callers (installer, terminal, main) unchanged.
//!
//! Works with: QEMU -device ide-hd, VirtualBox IDE controller,
//!             VMware IDE adapter (set controller to IDE in VM settings).

use core::arch::asm;
use super::{ahci, nvme};
use crate::kernel::serial::SERIAL_PORT;

// ── Status / command bits ─────────────────────────────────────────────────

const SR_ERR: u8 = 1 << 0;
const SR_DRQ: u8 = 1 << 3;
const SR_BSY: u8 = 1 << 7;

// ── ATA commands ──────────────────────────────────────────────────────────

const CMD_IDENTIFY: u8 = 0xEC;
const CMD_READ:     u8 = 0x20; // READ SECTORS (LBA28)
const CMD_WRITE:    u8 = 0x30; // WRITE SECTORS (LBA28)
const CMD_FLUSH:    u8 = 0xE7;
const CMD_READ48:   u8 = 0x24; // READ SECTORS EXT (LBA48)
const CMD_WRITE48:  u8 = 0x34; // WRITE SECTORS EXT (LBA48)
const CMD_FLUSH48:  u8 = 0xEA;
const CMD_READ_DMA:    u8 = 0xC8;
const CMD_WRITE_DMA:   u8 = 0xCA;
const CMD_READ_DMA48:  u8 = 0x25;
const CMD_WRITE_DMA48: u8 = 0x35;

/// Sectors per command: 128 KB, the size of the DMA buffer.
const MAX_SECTORS: usize = 256;

// ── Bus configurations ────────────────────────────────────────────────────

const PRIMARY_IO:   u16 = 0x1F0;
const PRIMARY_CTRL: u16 = 0x3F6;
const SECONDARY_IO:   u16 = 0x170;
const SECONDARY_CTRL: u16 = 0x376;

// ── Per-disk offsets from io_base ─────────────────────────────────────────

const OFF_DATA:    u16 = 0; // 0x1F0 / 0x170
const OFF_FEAT:    u16 = 1; // write: features
const OFF_SECNT0:  u16 = 2;
const OFF_LBA0:    u16 = 3;
const OFF_LBA1:    u16 = 4;
const OFF_LBA2:    u16 = 5;
const OFF_DRVHD:   u16 = 6;
const OFF_CMD:     u16 = 7; // read: status, write: command

// ── Disk descriptor ───────────────────────────────────────────────────────

pub struct AtaDisk {
    pub io_base:  u16,
    pub ctrl:     u16,
    pub slave:    bool,       // false = master (device 0), true = slave (device 1)
    pub sectors:  u64,        // total LBA sector count (LBA48 allows >2G)
    pub lba48:    bool,
    pub model:    [u8; 40],
    /// I/O base of this disk's bus-master registers, while DMA works.
    dma:          Option<u16>,
    /// Something was written since the last flush.
    unflushed:    bool,
}

// ── Global disk table ─────────────────────────────────────────────────────

pub static mut DISKS: [Option<AtaDisk>; 4] = [None, None, None, None];
/// Disks behind other controllers take the positions that no IDE disk has.
static mut OTHERS: [Option<Other>; 4] = [None, None, None, None];

enum Other { Nvme(nvme::Disk), Sata(ahci::Port) }

fn other_at(idx: usize) -> Option<&'static mut Other> { unsafe { (*(&raw mut OTHERS)).get_mut(idx)?.as_mut() } }

impl Other {
    fn sectors(&self) -> u64 { match self { Self::Nvme(d) => d.sectors, Self::Sata(d) => d.sectors } }
    fn has(&self, lba: u32, count: u32) -> bool { lba as u64 + count as u64 <= self.sectors() }
    unsafe fn read(&mut self, lba: u64, buf: &mut [u8]) -> bool { unsafe { match self { Self::Nvme(d) => d.read(lba, buf), Self::Sata(d) => d.read(lba, buf) } } }
    unsafe fn write(&mut self, lba: u64, buf: &[u8]) -> bool { unsafe { match self { Self::Nvme(d) => d.write(lba, buf), Self::Sata(d) => d.write(lba, buf) } } }
    unsafe fn flush(&mut self) -> bool { unsafe { match self { Self::Nvme(d) => d.flush(), Self::Sata(d) => d.flush() } } }

    /// Is it OxideOS's? Either `tools/write-mbr.py` signed it, or it or one of its partitions
    /// has our files.
    unsafe fn is_ours(&mut self) -> bool {
        let mut first = [0u8; 512];
        if !unsafe { self.read(0, &mut first) } { return false; }
        let mut third = [0u8; 512];
        if &first[440..444] == b"OXDE" || unsafe { self.read(2, &mut third) } && is_our_ext2(&third) { return true; }
        first[510..] == [0x55, 0xAA] && first[446..510].chunks(16).any(|entry| {
            let lba = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as u64;
            let mut block = [0u8; 512];
            entry[4] == 0x83 && unsafe { self.read(lba + 2, &mut block) } && is_our_ext2(&block)
        })
    }
}

/// The first half of an ext2 superblock: is it one that OxideOS or its Makefile made? They
/// give it a name.
fn is_our_ext2(superblock: &[u8; 512]) -> bool { superblock[56..58] == [0x53, 0xEF] && superblock[120..].starts_with(b"OXIDE") }

/// May the files at sector `lba` of disk `idx` become ours? Real computers have disks with
/// other systems on them, which are not to be touched.
pub unsafe fn may_be_root(idx: usize, lba: u32) -> bool {
    let mut block = [0u8; 512];
    if other_at(idx).is_none() { return true; }
    unsafe { lba > 0 && read_sector(idx, 0, &mut block) && &block[440..444] == b"OXDE" || read_sector(idx, lba + 2, &mut block) && is_our_ext2(&block) }
}

// ── Port helpers ──────────────────────────────────────────────────────────

#[inline] unsafe fn inb(port: u16) -> u8 {
    let v: u8;
    unsafe { asm!("in al, dx", in("dx") port, out("al") v, options(nomem, nostack)); }
    v
}
#[inline] unsafe fn inw(port: u16) -> u16 {
    let v: u16;
    unsafe { asm!("in ax, dx", in("dx") port, out("ax") v, options(nomem, nostack)); }
    v
}
#[inline] unsafe fn outb(port: u16, val: u8) {
    unsafe { asm!("out dx, al", in("dx") port, in("al") val, options(nomem, nostack)); }
}

// ── Per-disk helpers (use io_base + offset) ───────────────────────────────

unsafe fn disk_inb(io: u16, off: u16) -> u8    { unsafe { inb(io + off) } }
unsafe fn disk_inw(io: u16, off: u16) -> u16   { unsafe { inw(io + off) } }
unsafe fn disk_outb(io: u16, off: u16, v: u8)  { unsafe { outb(io + off, v) } }

/// 400 ns delay — 4 reads of the alt-status register.
unsafe fn delay400ns(ctrl: u16) {
    for _ in 0..4 { let _ = unsafe { inb(ctrl) }; }
}

unsafe fn wait_busy(io: u16, timeout: u32) -> bool {
    for _ in 0..timeout {
        if unsafe { disk_inb(io, OFF_CMD) } & SR_BSY == 0 { return true; }
    }
    false
}

unsafe fn wait_drq(io: u16, timeout: u32) -> bool {
    for _ in 0..timeout {
        let s = unsafe { disk_inb(io, OFF_CMD) };
        if s & SR_ERR != 0 { return false; }
        if s & SR_DRQ != 0 { return true;  }
    }
    false
}

// ── Probing ───────────────────────────────────────────────────────────────

unsafe fn probe_disk(slot: usize, io: u16, ctrl: u16, slave: bool) {
    let dev_sel: u8 = if slave { 0xB0 } else { 0xA0 };

    // Soft reset the bus (affects both master and slave).
    if !slave {
        unsafe {
            outb(ctrl, 0x02); // nIEN
            outb(ctrl, 0x06); // SRST | nIEN
            for _ in 0..20 { let _ = inb(ctrl); }
            outb(ctrl, 0x02); // clear SRST
        }
        // Wait for BSY to clear after reset.
        if !unsafe { wait_busy(io, 10_000_000) } {
            unsafe { SERIAL_PORT.write_str("[ata] bus reset timeout\n"); }
            return;
        }
    }

    // Select drive.
    unsafe { disk_outb(io, OFF_DRVHD, dev_sel); }
    unsafe { delay400ns(ctrl); }

    // Floating bus check.
    let status = unsafe { disk_inb(io, OFF_CMD) };
    if status == 0xFF {
        return; // no controller on this bus
    }

    // Clear IDENTIFY registers.
    unsafe {
        disk_outb(io, OFF_FEAT,  0);
        disk_outb(io, OFF_SECNT0, 0);
        disk_outb(io, OFF_LBA0,  0);
        disk_outb(io, OFF_LBA1,  0);
        disk_outb(io, OFF_LBA2,  0);
    }

    // Issue IDENTIFY.
    unsafe { disk_outb(io, OFF_CMD, CMD_IDENTIFY); }
    unsafe { delay400ns(ctrl); }

    let status = unsafe { disk_inb(io, OFF_CMD) };
    if status == 0x00 {
        return; // no drive
    }

    if !unsafe { wait_busy(io, 1_000_000) } {
        return; // stuck BSY — no drive or broken
    }

    // ATAPI devices have non-zero LBA1/LBA2 after IDENTIFY.
    let sig1 = unsafe { disk_inb(io, OFF_LBA1) };
    let sig2 = unsafe { disk_inb(io, OFF_LBA2) };
    if (sig1 != 0 || sig2 != 0) && !(sig1 == 0x3C && sig2 == 0xC3) {
        // ATAPI or SATA signature — skip for now.
        unsafe {
            SERIAL_PORT.write_str("[ata] slot ");
            SERIAL_PORT.write_decimal(slot as u32);
            SERIAL_PORT.write_str(": ATAPI/SATA sig=");
            SERIAL_PORT.write_hex(((sig2 as u32) << 8) | sig1 as u32);
            SERIAL_PORT.write_str("\n");
        }
        return;
    }

    if !unsafe { wait_drq(io, 1_000_000) } {
        return; // no data
    }

    // Read 256-word IDENTIFY response.
    let mut id = [0u16; 256];
    for w in id.iter_mut() { *w = unsafe { disk_inw(io, OFF_DATA) }; }

    // LBA28 sector count: words 60–61.
    let lba28 = (id[60] as u64) | ((id[61] as u64) << 16);

    // LBA48: word 83 bit 10 = LBA48 supported; sector count words 100–103.
    let lba48 = (id[83] & (1 << 10)) != 0;
    let sectors = if lba48 {
        (id[100] as u64)
        | ((id[101] as u64) << 16)
        | ((id[102] as u64) << 32)
        | ((id[103] as u64) << 48)
    } else {
        lba28
    };

    if sectors == 0 { return; }

    // Extract model string (words 27–46, big-endian byte pairs).
    let mut model = [b' '; 40];
    for i in 0..20usize {
        let w = id[27 + i];
        model[i * 2]     = (w >> 8) as u8;
        model[i * 2 + 1] = (w & 0xFF) as u8;
    }
    // Trim trailing spaces.
    let mut end = 40;
    while end > 0 && model[end - 1] == b' ' { end -= 1; }

    unsafe {
        SERIAL_PORT.write_str("[ata] disk");
        SERIAL_PORT.write_decimal(slot as u32);
        SERIAL_PORT.write_str(" (");
        SERIAL_PORT.write_str(if slave { "slave" } else { "master" });
        SERIAL_PORT.write_str(" on ");
        SERIAL_PORT.write_str(if io == PRIMARY_IO { "primary" } else { "secondary" });
        SERIAL_PORT.write_str("): ");
        SERIAL_PORT.write_decimal((sectors / 2048) as u32);
        SERIAL_PORT.write_str(" MB");
        if lba48 { SERIAL_PORT.write_str(" LBA48"); }
        SERIAL_PORT.write_str(" model=");
        if let Ok(s) = core::str::from_utf8(&model[..end]) {
            SERIAL_PORT.write_str(s);
        }
        SERIAL_PORT.write_str("\n");

        // Word 49 bit 8: DMA supported. Words 63 and 88: a mode is selected.
        let dma_ready = id[49] & (1 << 8) != 0 && (id[63] | id[88]) & 0x7F00 != 0;
        let dma = if dma_ready { dma_registers(io) } else { None };
        DISKS[slot] = Some(AtaDisk { io_base: io, ctrl, slave, sectors, lba48, model, dma, unflushed: false });
    }
}

// ── Public init ───────────────────────────────────────────────────────────

/// Probe all four ATA positions and populate `DISKS[0..4]`.
/// Call once during boot after memory is set up.
pub unsafe fn init_all() {
    unsafe {
        probe_disk(0, PRIMARY_IO,   PRIMARY_CTRL,   false); // primary master
        probe_disk(1, PRIMARY_IO,   PRIMARY_CTRL,   true);  // primary slave
        probe_disk(2, SECONDARY_IO, SECONDARY_CTRL, false); // secondary master
        probe_disk(3, SECONDARY_IO, SECONDARY_CTRL, true);  // secondary slave
        ahci::find(|disk| add(Other::Sata(disk)));
        nvme::find(|disk| add(Other::Nvme(disk)));
    }
}

/// The first is the one that OxideOS starts from, because `mbr` and `rootfs` look there:
/// with more than one, nobody promises an order.
unsafe fn add(mut disk: Other) {
    unsafe {
        let ours = disk.is_ours();
        let free = |&i: &usize| DISKS[i].is_none() && other_at(i).is_none();
        let Some(mut slot) = [0, 3, 1, 2].into_iter().find(free) else { return };
        if ours && slot != 0 && DISKS[0].is_none() && !other_at(0).is_some_and(|first| first.is_ours()) {
            (*(&raw mut OTHERS)).swap(0, slot);
            slot = 0;
        }
        SERIAL_PORT.write_fmt(format_args!("[{}] disk{slot}: {} MB{}\n", if let Other::Nvme(_) = disk { "nvme" } else { "sata" },
            disk.sectors() / 2048, if ours { ", OxideOS" } else { "" }));
        OTHERS[slot] = Some(disk);
    }
}

// ── Backward-compatible wrappers (callers: main.rs, installer, terminal) ──

/// Legacy: init primary master only.
pub unsafe fn init() {
    unsafe { probe_disk(0, PRIMARY_IO, PRIMARY_CTRL, false); }
}
/// Legacy: init secondary master only.
pub unsafe fn init_secondary() {
    unsafe { probe_disk(2, SECONDARY_IO, SECONDARY_CTRL, false); }
}

pub fn is_present()     -> bool { is_present_at(0) }
// Secondary SLAVE (DISKS[3]), not secondary master (DISKS[2]): when booting
// from `-cdrom` (the normal QEMU boot path), the CD-ROM auto-attaches at
// secondary master, so a real secondary-bus disk for ext2/installer use
// must live at the slave position instead.
pub fn is_present_sec() -> bool { is_present_at(3) }
pub fn sector_count()   -> u32  { disk_info(0).map_or(0, |d| d.0 as u32) }
pub fn sector_count_sec() -> u32 { disk_info(3).map_or(0, |d| d.0 as u32) }

// ── Unified read / write ──────────────────────────────────────────────────

/// Read one 512-byte sector from disk `idx` (0-3) at the given LBA.
pub unsafe fn read_sector(idx: usize, lba: u32, buf: &mut [u8; 512]) -> bool {
    unsafe { read_sectors(idx, lba, 1, buf) }
}

/// Write one 512-byte sector to disk `idx` (0-3) at the given LBA, and wait
/// until it is really stored.
pub unsafe fn write_sector(idx: usize, lba: u32, buf: &[u8; 512]) -> bool {
    unsafe { write_sectors(idx, lba, 1, buf) && flush(idx) }
}

/// Read `count` consecutive sectors from disk `idx` into `buf`.
/// `buf` must be at least `count * 512` bytes.
pub unsafe fn read_sectors(idx: usize, lba: u32, count: u32, buf: &mut [u8]) -> bool {
    crate::kernel::smp::FILES.need();
    if let Some(disk) = other_at(idx) {
        return disk.has(lba, count) && unsafe { disk.read(lba as u64, &mut buf[..count as usize * 512]) };
    }
    let Some(disk) = (unsafe { disk_for(idx, lba, count) }) else { return false };
    let buf = &mut buf[..count as usize * 512];
    buf.chunks_mut(MAX_SECTORS * 512).zip((lba as u64..).step_by(MAX_SECTORS))
        .all(|(part, lba)| unsafe { disk.transfer(lba, Transfer::Read(part)) })
}

/// Write `count` consecutive sectors to disk `idx` from `buf`. They are safe
/// from a power cut only after a `flush`.
pub unsafe fn write_sectors(idx: usize, lba: u32, count: u32, buf: &[u8]) -> bool {
    crate::kernel::smp::FILES.need();
    if let Some(disk) = other_at(idx) {
        return disk.has(lba, count) && unsafe { disk.write(lba as u64, &buf[..count as usize * 512]) };
    }
    let Some(disk) = (unsafe { disk_for(idx, lba, count) }) else { return false };
    disk.unflushed = true;
    let buf = &buf[..count as usize * 512];
    buf.chunks(MAX_SECTORS * 512).zip((lba as u64..).step_by(MAX_SECTORS))
        .all(|(part, lba)| unsafe { disk.transfer(lba, Transfer::Write(part)) })
}

/// Make the drive store what it has only in its cache so far.
pub unsafe fn flush(idx: usize) -> bool {
    crate::kernel::smp::FILES.need();
    if let Some(disk) = other_at(idx) { return unsafe { disk.flush() }; }
    let Some(disk) = (unsafe { (*(&raw mut DISKS)).get_mut(idx).and_then(|d| d.as_mut()) }) else { return false };
    if !disk.unflushed { return true; }
    let ok = unsafe {
        disk_outb(disk.io_base, OFF_DRVHD, if disk.slave { 0xF0 } else { 0xE0 });
        delay400ns(disk.ctrl);
        wait_busy(disk.io_base, 1_000_000) && {
            disk_outb(disk.io_base, OFF_CMD, if disk.lba48 { CMD_FLUSH48 } else { CMD_FLUSH });
            delay400ns(disk.ctrl);
            // Emptying a real drive's cache can take seconds.
            wait_busy(disk.io_base, 30_000_000)
        } && disk_inb(disk.io_base, OFF_CMD) & SR_ERR == 0
    };
    disk.unflushed = !ok;
    ok
}

/// Flush every disk, before the power goes.
pub unsafe fn flush_all() {
    for idx in 0..4 { unsafe { flush(idx); } }
}

/// The disk at `idx`, if `count` sectors from `lba` are within it.
unsafe fn disk_for(idx: usize, lba: u32, count: u32) -> Option<&'static mut AtaDisk> {
    let disk = unsafe { (*(&raw mut DISKS)).get_mut(idx)?.as_mut()? };
    (lba as u64 + count as u64 <= disk.sectors).then_some(disk)
}

// ── Legacy per-bus wrappers (installer.rs uses these) ─────────────────────

pub unsafe fn read_sector_sec(lba: u32, buf: &mut [u8; 512]) -> bool {
    unsafe { read_sector(3, lba, buf) }
}
pub unsafe fn write_sector_sec(lba: u32, buf: &[u8; 512]) -> bool {
    unsafe { write_sector(3, lba, buf) }
}

// ── One command ───────────────────────────────────────────────────────────

/// At most `MAX_SECTORS` whole sectors.
enum Transfer<'a> { Read(&'a mut [u8]), Write(&'a [u8]) }

impl AtaDisk {
    unsafe fn transfer(&mut self, lba: u64, data: Transfer) -> bool {
        let mut data = data;
        if let Some(regs) = self.dma {
            if unsafe { self.dma_transfer(regs, lba, &mut data) } { return true; }
            // Without it things are slower, but they work.
            unsafe { SERIAL_PORT.write_str("[ata] DMA failed, using PIO from now on\n"); }
            self.dma = None;
        }
        unsafe { self.pio_transfer(lba, data) }
    }

    /// Select the drive and give it a command for `count` sectors at `lba`.
    unsafe fn command(&self, lba: u64, count: usize, cmd28: u8, cmd48: u8) -> bool {
        let io = self.io_base;
        let slave = (self.slave as u8) << 4;
        let byte = |shift: u32| (lba >> shift) as u8;
        unsafe {
            if !wait_busy(io, 1_000_000) { return false; }
            if self.lba48 {
                disk_outb(io, OFF_DRVHD, 0x40 | slave);
                delay400ns(self.ctrl);
                // High bytes first
                disk_outb(io, OFF_FEAT, 0);
                disk_outb(io, OFF_SECNT0, (count >> 8) as u8);
                disk_outb(io, OFF_LBA0, byte(24));
                disk_outb(io, OFF_LBA1, byte(32));
                disk_outb(io, OFF_LBA2, byte(40));
            } else {
                disk_outb(io, OFF_DRVHD, 0xE0 | slave | (byte(24) & 0x0F));
                delay400ns(self.ctrl);
                disk_outb(io, OFF_FEAT, 0);
            }
            disk_outb(io, OFF_SECNT0, count as u8); // 256 is 0 for LBA28
            disk_outb(io, OFF_LBA0, byte(0));
            disk_outb(io, OFF_LBA1, byte(8));
            disk_outb(io, OFF_LBA2, byte(16));
            disk_outb(io, OFF_CMD, if self.lba48 { cmd48 } else { cmd28 });
            delay400ns(self.ctrl);
        }
        true
    }

    unsafe fn pio_transfer(&self, lba: u64, data: Transfer) -> bool {
        let io = self.io_base;
        let ready = || unsafe { wait_busy(io, 10_000_000) && wait_drq(io, 1_000_000) };
        unsafe {
            match data {
                Transfer::Read(buf) => {
                    if !self.command(lba, buf.len() / 512, CMD_READ, CMD_READ48) { return false; }
                    buf.chunks_exact_mut(512).all(|sector| {
                        let ok = ready();
                        if ok {
                            asm!("rep insw", in("dx") io + OFF_DATA, inout("rdi") sector.as_mut_ptr() => _,
                                 inout("rcx") 256usize => _, options(nostack, preserves_flags));
                        }
                        ok
                    })
                }
                Transfer::Write(buf) => {
                    if !self.command(lba, buf.len() / 512, CMD_WRITE, CMD_WRITE48) { return false; }
                    buf.chunks_exact(512).all(|sector| {
                        let ok = ready();
                        if ok {
                            asm!("rep outsw", in("dx") io + OFF_DATA, inout("rsi") sector.as_ptr() => _,
                                 inout("rcx") 256usize => _, options(nostack, preserves_flags, readonly));
                            delay400ns(self.ctrl);
                        }
                        ok
                    }) && wait_busy(io, 10_000_000) && disk_inb(io, OFF_CMD) & SR_ERR == 0
                }
            }
        }
    }
}

// ── Bus-master DMA ────────────────────────────────────────────────────────

// Registers, from the disk's bus-master base.
const BM_COMMAND: u16 = 0;
const BM_STATUS:  u16 = 2;
const BM_TABLE:   u16 = 4;
const BM_START:   u8  = 1 << 0;
const BM_TO_MEMORY: u8 = 1 << 3;
const BM_ERROR:   u8  = 1 << 1;

/// Memory both the drives and we can reach: the data first, then the table
/// that tells the controller where it is. 0 = none yet.
static mut DMA_BUFFER: usize = 0;
const DMA_BYTES: usize = MAX_SECTORS * 512;

/// The bus-master registers for the channel at `io`, if the machine has an IDE
/// controller with them at the legacy addresses.
unsafe fn dma_registers(io: u16) -> Option<u16> {
    use crate::kernel::net::pci;
    use crate::kernel::paging_allocator as pa;
    let (dev, prog_if) = pci::find_class(0x01, 0x01)?;
    // Bit 7: bus master. Bits 0 and 2: the channel is not at its legacy address.
    let native = if io == PRIMARY_IO { 1 << 0 } else { 1 << 2 };
    if prog_if & 0x80 == 0 || prog_if & native != 0 { return None; }
    let base = dev.io_bar(4).filter(|&b| b != 0)?;
    unsafe {
        if DMA_BUFFER == 0 { DMA_BUFFER = pa::alloc_dma(DMA_BYTES + 4096)?; }
        // The table holds 32-bit addresses.
        if DMA_BUFFER as u64 - pa::get_hhdm_offset() + DMA_BYTES as u64 + 4096 > 1 << 32 { return None; }
    }
    dev.enable_bus_mastering();
    Some(if io == PRIMARY_IO { base } else { base + 8 })
}

impl AtaDisk {
    unsafe fn dma_transfer(&self, regs: u16, lba: u64, data: &mut Transfer) -> bool {
        let (len, reading) = match data {
            Transfer::Read(b)  => (b.len(), true),
            Transfer::Write(b) => (b.len(), false),
        };
        unsafe {
            let buffer = DMA_BUFFER as *mut u8;
            let phys = DMA_BUFFER as u64 - crate::kernel::paging_allocator::get_hhdm_offset();
            // One entry per page, so none crosses a 64 KB boundary.
            let table = buffer.add(DMA_BYTES) as *mut u32;
            for (i, at) in (0..len).step_by(4096).enumerate() {
                let n = (len - at).min(4096);
                let last = if at + n == len { 1 << 31 } else { 0 };
                table.add(i * 2).write_volatile(phys as u32 + at as u32);
                table.add(i * 2 + 1).write_volatile(n as u32 | last);
            }
            if let Transfer::Write(b) = data { core::ptr::copy_nonoverlapping(b.as_ptr(), buffer, len); }

            let direction = if reading { BM_TO_MEMORY } else { 0 };
            outb(regs + BM_COMMAND, 0);
            outb(regs + BM_STATUS, inb(regs + BM_STATUS) | 0x06); // clear old results
            asm!("out dx, eax", in("dx") regs + BM_TABLE, in("eax") phys as u32 + DMA_BYTES as u32,
                 options(nostack, preserves_flags));
            outb(regs + BM_COMMAND, direction);
            let (cmd28, cmd48) = if reading { (CMD_READ_DMA, CMD_READ_DMA48) } else { (CMD_WRITE_DMA, CMD_WRITE_DMA48) };
            if !self.command(lba, len / 512, cmd28, cmd48) { return false; }
            outb(regs + BM_COMMAND, direction | BM_START);

            // Done when the drive neither works nor wants to move data. Some
            // drives take seconds to wake up.
            let mut ok = false;
            for _ in 0..30_000_000u32 {
                let status = disk_inb(self.io_base, OFF_CMD);
                if status & SR_BSY == 0 && status & (SR_DRQ | SR_ERR) != SR_DRQ {
                    ok = status & SR_ERR == 0;
                    break;
                }
                if inb(regs + BM_STATUS) & BM_ERROR != 0 { break; }
            }
            outb(regs + BM_COMMAND, direction);
            ok &= inb(regs + BM_STATUS) & BM_ERROR == 0;
            if ok { if let Transfer::Read(b) = data { core::ptr::copy_nonoverlapping(buffer, b.as_mut_ptr(), len); } }
            ok
        }
    }
}

/// Returns `true` if disk `idx` (0-3) was detected.
pub fn is_present_at(idx: usize) -> bool {
    if idx >= 4 { return false; }
    unsafe { DISKS[idx].is_some() || other_at(idx).is_some() }
}

/// Is it at one of the four old positions, as in QEMU? The others are on real computers
/// and servers.
pub fn is_ide(idx: usize) -> bool { unsafe { (*(&raw const DISKS))[idx].is_some() } }

/// Returns how many disks were detected across all four positions.
pub fn disk_count() -> usize {
    (0..4).filter(|&idx| is_present_at(idx)).count()
}

/// Returns a human-readable description of disk `idx`.
pub fn disk_info(idx: usize) -> Option<(u64, bool, bool)> {
    if let Some(disk) = other_at(idx) { return Some((disk.sectors(), false, true)); }
    unsafe { DISKS[idx].as_ref().map(|d| (d.sectors, d.slave, d.lba48)) }
}
