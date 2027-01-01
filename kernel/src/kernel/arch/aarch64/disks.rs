//! The disks of an aarch64 machine, behind the same API as the x86
//! `drivers/ata.rs`, so the partition and filesystem code runs unchanged.
//!
//! Disks are numbered like the four legacy ATA positions that code expects:
//! the first one found is 0, the second is 3 (where x86 keeps a whole-disk
//! ext2 root), then 1 and 2.

use super::virtio_blk;
use crate::kernel::drivers::ahci;
use crate::kernel::serial::SERIAL_PORT;

pub enum Disk {
    Virtio(virtio_blk::BlkDev),
    Sata(ahci::Port),
}

static mut DISKS: [Option<Disk>; 4] = [None, None, None, None];
const ORDER: [usize; 4] = [0, 3, 1, 2];

fn disks() -> &'static mut [Option<Disk>; 4] {
    unsafe { &mut *(&raw mut DISKS) }
}

/// Find every disk. Requires the heap. Call once during boot.
pub unsafe fn init() {
    unsafe {
        virtio_blk::init();
        ahci::find(|disk| add(Disk::Sata(disk)));
    }
    if disk_count() == 0 { unsafe { SERIAL_PORT.write_str("disks: none found\n") }; }
}

/// Register a disk a driver found; extra ones beyond four are ignored.
pub fn add(disk: Disk) {
    let Some(&slot) = ORDER.iter().find(|&&i| disks()[i].is_none()) else { return };
    unsafe {
        SERIAL_PORT.write_fmt(format_args!("disks: disk{slot} ({}), {} MB\n",
            match disk { Disk::Virtio(_) => "virtio", Disk::Sata(_) => "SATA" }, disk.sectors() / 2048));
    }
    disks()[slot] = Some(disk);
}

impl Disk {
    fn sectors(&self) -> u64 {
        match self { Disk::Virtio(d) => d.capacity, Disk::Sata(d) => d.sectors }
    }
}

/// The disk at `idx`, if `count` sectors from `lba` are within it.
fn disk_for(idx: usize, lba: u32, count: u32) -> Option<&'static mut Disk> {
    let disk = disks().get_mut(idx)?.as_mut()?;
    (lba as u64 + count as u64 <= disk.sectors()).then_some(disk)
}

pub fn is_present() -> bool { is_present_at(0) }
pub fn is_present_sec() -> bool { is_present_at(3) }
pub fn is_present_at(idx: usize) -> bool { disks().get(idx).is_some_and(|d| d.is_some()) }
pub fn disk_count() -> usize { disks().iter().flatten().count() }

/// (sectors, slave, lba48); the last two only mean something for legacy ATA.
pub fn disk_info(idx: usize) -> Option<(u64, bool, bool)> {
    disks().get(idx)?.as_ref().map(|d| (d.sectors(), false, true))
}

pub unsafe fn read_sector(idx: usize, lba: u32, buf: &mut [u8; 512]) -> bool {
    unsafe { read_sectors(idx, lba, 1, buf) }
}

pub unsafe fn write_sector(idx: usize, lba: u32, buf: &[u8; 512]) -> bool {
    unsafe { write_sectors(idx, lba, 1, buf) && flush(idx) }
}

/// Read `count` consecutive sectors into `buf` (at least count * 512 bytes).
pub unsafe fn read_sectors(idx: usize, lba: u32, count: u32, buf: &mut [u8]) -> bool {
    let Some(disk) = disk_for(idx, lba, count) else { return false };
    let buf = &mut buf[..count as usize * 512];
    match disk {
        Disk::Virtio(d) => buf.chunks_exact_mut(512).zip(lba as u64..)
            .all(|(b, lba)| unsafe { d.read(lba, b) }),
        Disk::Sata(d) => unsafe { d.read(lba as u64, buf) },
    }
}

/// Make the disk store what it has only in its cache so far. virtio's driver does not
/// let it have a cache.
pub unsafe fn flush(idx: usize) -> bool {
    match disks().get_mut(idx).and_then(|d| d.as_mut()) {
        Some(Disk::Sata(d)) => unsafe { d.flush() },
        _ => true,
    }
}

/// Write `count` consecutive sectors from `buf` (at least count * 512 bytes).
pub unsafe fn write_sectors(idx: usize, lba: u32, count: u32, buf: &[u8]) -> bool {
    let Some(disk) = disk_for(idx, lba, count) else { return false };
    let buf = &buf[..count as usize * 512];
    match disk {
        Disk::Virtio(d) => buf.chunks_exact(512).zip(lba as u64..)
            .all(|(b, lba)| unsafe { d.write(lba, b) }),
        Disk::Sata(d) => unsafe { d.write(lba as u64, buf) },
    }
}
