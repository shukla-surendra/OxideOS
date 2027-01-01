//! OxideOS disk installer.
//!
//! Writes a bootable OxideOS layout to the secondary ATA disk:
//!   LBA 0          : MBR (partition table + Limine BIOS stage 1)
//!   LBA 1..2047    : Limine BIOS stage 2
//!   Partition 1 (EFI, 64 MB, FAT32): Limine + kernel binary
//!   Partition 2 (data, 64 MB, FAT16): empty, mounted at /disk
//!   Partition 3 (root, rest of the disk up to 4 GB, ext2): mounted at /
//!
//! All writes go to the secondary ATA bus via `ata::write_sector_sec`.
//! The kernel binary is accessed through the pointer captured from Limine at boot.
//! Limine boot files (BOOTX64.EFI, limine-bios.sys) are embedded at compile time.

use crate::kernel::{ata, disk_store, ext2};
use crate::kernel::fs::mkfs_ext2;
use crate::kernel::serial::SERIAL_PORT;

// ── Embedded Limine boot files ─────────────────────────────────────────────

static BOOTX64_EFI:     &[u8] = include_bytes!("../../../limine/BOOTX64.EFI");
static LIMINE_BIOS_SYS: &[u8] = include_bytes!("../../../limine/limine-bios.sys");
/// What `limine bios-install` writes: stage 1 (one sector), then stage 2.
/// `build.rs` extracts it from `limine-bios-hdd.h`.
static LIMINE_BIOS_HDD: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/limine-bios-hdd.bin"));
static LIMINE_CONF:     &[u8] = b"\
timeout: 3\n\
\n\
/OxideOS\n\
    protocol: limine\n\
    kernel_path: boot():/boot/kernel\n\
    resolution: 1920x1080\n\
";

// ── Disk layout ────────────────────────────────────────────────────────────

const EFI_PART_START:    u32 = 2048;    // LBA, 1 MB aligned
const EFI_PART_SECTORS:  u32 = 131072;  // 64 MB
const DATA_PART_START:   u32 = 133120;  // immediately after EFI
const DATA_PART_SECTORS: u32 = 131072;  // 64 MB
const ROOT_PART_START:   u32 = 264192;  // immediately after data
const ROOT_MIN_SECTORS:  u32 = 32768;   // 16 MB
const ROOT_MAX_SECTORS:  u32 = 8 * 1024 * 1024; // 4 GB, the most ext2.rs supports
const MIN_SECTORS:       u32 = ROOT_PART_START + ROOT_MIN_SECTORS; // minimum disk size

/// ATA slot the installer writes to (the one behind the `_sec` functions).
const TARGET_DISK: usize = 3;
const PARTITION_ALIGN: u32 = 2048; // 1 MB

fn root_partition_sectors(disk_sectors: u32) -> u32 {
    let n = (disk_sectors - ROOT_PART_START).min(ROOT_MAX_SECTORS);
    n - n % PARTITION_ALIGN
}

// ── FAT32 layout (EFI partition) ───────────────────────────────────────────
// One sector per cluster. FAT32 is defined as having at least 65525 clusters,
// and UEFI firmware won't boot from a volume with fewer.
// Reserved: 32 sectors; 2 FATs × 1009 sectors each = 2018

const FAT32_RESERVED:    u32 = 32;
const FAT32_FAT_SIZE:    u32 = 1009;  // sectors per FAT copy
const FAT32_FAT_COUNT:   u32 = 2;
const FAT32_SPC:         u32 = 1;     // sectors per cluster
const FAT32_ROOT_CLUSTER: u32 = 2;
// Absolute LBAs
const FAT32_FAT1_LBA:    u32 = EFI_PART_START + FAT32_RESERVED;
const FAT32_FAT2_LBA:    u32 = FAT32_FAT1_LBA + FAT32_FAT_SIZE;
const FAT32_DATA_LBA:    u32 = FAT32_FAT2_LBA + FAT32_FAT_SIZE;
// cluster_to_lba32(c) = FAT32_DATA_LBA + (c - 2) * FAT32_SPC
const FAT32_CLUSTERS:    u32 = (EFI_PART_START + EFI_PART_SECTORS - FAT32_DATA_LBA) / FAT32_SPC;
const _: () = assert!(FAT32_CLUSTERS >= 65525 && (FAT32_CLUSTERS + 2) * 4 <= FAT32_FAT_SIZE * 512);

// ── FAT16 layout (data partition) ─────────────────────────────────────────
// 131072 sectors, 4 sectors/cluster (2 KB), 4 reserved, 2×128 FAT, 32 root-dir
// sectors. FAT16 is defined as having 4085 to 65524 clusters.

const FAT16_RESERVED:    u32 = 4;
const FAT16_FAT_SIZE:    u32 = 128;   // sectors per FAT copy
const FAT16_FAT_COUNT:   u32 = 2;
const FAT16_SPC:         u32 = 4;     // sectors per cluster
const FAT16_ROOT_ENTRIES: u32 = 512;  // 32 bytes each → 16/sector → 32 sectors
const FAT16_ROOT_SECTORS: u32 = FAT16_ROOT_ENTRIES / 16;
// Absolute LBAs
const FAT16_FAT1_LBA:    u32 = DATA_PART_START + FAT16_RESERVED;
const FAT16_FAT2_LBA:    u32 = FAT16_FAT1_LBA + FAT16_FAT_SIZE;
const FAT16_ROOT_LBA:    u32 = FAT16_FAT2_LBA + FAT16_FAT_SIZE;
const FAT16_DATA_LBA:    u32 = FAT16_ROOT_LBA + FAT16_ROOT_SECTORS;

// ── Progress tracking ──────────────────────────────────────────────────────

pub static mut INSTALL_STEP: u32 = 0;

// ── Helper: write a zero sector ───────────────────────────────────────────

unsafe fn zero_sector(lba: u32) -> bool {
    let buf = [0u8; 512];
    unsafe { ata::write_sector_sec(lba, &buf) }
}

// ── Step 1: MBR ───────────────────────────────────────────────────────────

/// Write Limine's stage 2 to the gap before the first partition, and return
/// stage 1 patched with its location. Mirrors `limine bios-install` for MBR.
unsafe fn write_bios_stage2() -> Option<[u8; 512]> {
    const LOCATION: usize = 0x1A4; // of the stage 2 location in stage 1
    let (stage1, stage2) = LIMINE_BIOS_HDD.split_at_checked(512)?;
    let sectors = stage2.len().div_ceil(512);
    if stage2.is_empty() || 1 + sectors > EFI_PART_START as usize { return None; }

    for (i, chunk) in stage2.chunks(512).enumerate() {
        let mut buf = [0u8; 512];
        buf[..chunk.len()].copy_from_slice(chunk);
        if !unsafe { ata::write_sector_sec(1 + i as u32, &buf) } { return None; }
    }

    // Stage 1 loads stage 2 as two halves, each given by size and byte offset.
    let size_a = sectors.div_ceil(2) * 512;
    let size_b = sectors / 2 * 512;
    let mut mbr = [0u8; 512];
    mbr.copy_from_slice(stage1);
    mbr[LOCATION..LOCATION + 2].copy_from_slice(&(size_a as u16).to_le_bytes());
    mbr[LOCATION + 2..LOCATION + 4].copy_from_slice(&(size_b as u16).to_le_bytes());
    mbr[LOCATION + 4..LOCATION + 12].copy_from_slice(&512u64.to_le_bytes());
    mbr[LOCATION + 12..LOCATION + 20].copy_from_slice(&(512 + size_a as u64).to_le_bytes());
    mbr[218..224].fill(0); // disk timestamp
    mbr[440..].fill(0);    // disk signature and partition table
    Some(mbr)
}

unsafe fn write_mbr(root_sectors: u32) -> bool {
    let Some(mut mbr) = (unsafe { write_bios_stage2() }) else { return false };

    // Disk signature (arbitrary)
    mbr[440] = 0xDE; mbr[441] = 0xAD; mbr[442] = 0xBE; mbr[443] = 0xEF;
    // Reserved
    mbr[444] = 0; mbr[445] = 0;

    // Partition entry 1: EFI System (type 0xEF), bootable
    write_part_entry(&mut mbr[446..462], 0x80, 0xEF, EFI_PART_START, EFI_PART_SECTORS);
    // Partition entry 2: FAT16 data (type 0x06)
    write_part_entry(&mut mbr[462..478], 0x00, 0x06, DATA_PART_START, DATA_PART_SECTORS);
    // Partition entry 3: ext2 root (type 0x83)
    write_part_entry(&mut mbr[478..494], 0x00, crate::kernel::mbr::PTYPE_LINUX, ROOT_PART_START, root_sectors);
    // Entry 4: empty (already zero)

    // Boot signature
    mbr[510] = 0x55; mbr[511] = 0xAA;

    unsafe { ata::write_sector_sec(0, &mbr) }
}

fn write_part_entry(entry: &mut [u8], status: u8, ptype: u8, lba_start: u32, sectors: u32) {
    entry[0] = status;
    // CHS first/last — beyond CHS range, use 0xFE FF FF
    entry[1] = 0xFE; entry[2] = 0xFF; entry[3] = 0xFF;
    entry[4] = ptype;
    entry[5] = 0xFE; entry[6] = 0xFF; entry[7] = 0xFF;
    entry[8..12].copy_from_slice(&lba_start.to_le_bytes());
    entry[12..16].copy_from_slice(&sectors.to_le_bytes());
}

// ── Step 2: Format EFI partition (FAT32) ──────────────────────────────────

unsafe fn format_efi_partition() -> bool {
    // Zero reserved sectors
    for s in 0..FAT32_RESERVED {
        if !unsafe { zero_sector(EFI_PART_START + s) } { return false; }
    }

    // Boot sector at EFI_PART_START + 0
    let mut bpb = [0u8; 512];
    bpb[0] = 0xEB; bpb[1] = 0x58; bpb[2] = 0x90; // JMP SHORT + NOP
    bpb[3..11].copy_from_slice(b"OXIDEOS ");
    // BPB fields
    bpb[0x0B] = 0x00; bpb[0x0C] = 0x02;   // BytesPerSector = 512
    bpb[0x0D] = FAT32_SPC as u8;           // SectorsPerCluster
    bpb[0x0E] = (FAT32_RESERVED & 0xFF) as u8;
    bpb[0x0F] = (FAT32_RESERVED >> 8)   as u8; // ReservedSectors
    bpb[0x10] = FAT32_FAT_COUNT as u8;    // NumFATs
    bpb[0x11] = 0x00; bpb[0x12] = 0x00;  // RootEntryCount = 0 (FAT32)
    bpb[0x13] = 0x00; bpb[0x14] = 0x00;  // TotalSectors16 = 0
    bpb[0x15] = 0xF8;                     // MediaType = fixed disk
    bpb[0x16] = 0x00; bpb[0x17] = 0x00;  // FATSize16 = 0 (FAT32)
    bpb[0x18] = 0x3F; bpb[0x19] = 0x00;  // SectorsPerTrack = 63
    bpb[0x1A] = 0xFF; bpb[0x1B] = 0x00;  // NumHeads = 255
    // HiddenSectors = EFI_PART_START
    bpb[0x1C..0x20].copy_from_slice(&EFI_PART_START.to_le_bytes());
    // TotalSectors32
    bpb[0x20..0x24].copy_from_slice(&EFI_PART_SECTORS.to_le_bytes());
    // FAT32-specific BPB extension:
    // FATSize32
    bpb[0x24..0x28].copy_from_slice(&FAT32_FAT_SIZE.to_le_bytes());
    bpb[0x28] = 0x00; bpb[0x29] = 0x00;  // ExtFlags
    bpb[0x2A] = 0x00; bpb[0x2B] = 0x00;  // FSVersion = 0.0
    // RootCluster = 2
    bpb[0x2C] = 0x02; bpb[0x2D] = 0x00; bpb[0x2E] = 0x00; bpb[0x2F] = 0x00;
    bpb[0x30] = 0x01; bpb[0x31] = 0x00;  // FSInfo sector = 1
    bpb[0x32] = 0x06; bpb[0x33] = 0x00;  // BackupBootSector = 6
    // bpb[0x34..0x40] reserved, already zero
    bpb[0x40] = 0x80;  // DriveNumber = 0x80 (hard disk)
    bpb[0x41] = 0x00;  // Reserved1
    bpb[0x42] = 0x29;  // BootSignature (extended)
    bpb[0x43..0x47].copy_from_slice(b"OXIE"); // VolumeID
    bpb[0x47..0x52].copy_from_slice(b"OXIDEEFI   "); // VolumeLabel (11 bytes)
    bpb[0x52..0x5A].copy_from_slice(b"FAT32   "); // FSType
    bpb[0x1FE] = 0x55; bpb[0x1FF] = 0xAA;

    if !unsafe { ata::write_sector_sec(EFI_PART_START, &bpb) } { return false; }

    // FSInfo sector at EFI_PART_START + 1
    let mut fsi = [0u8; 512];
    fsi[0..4].copy_from_slice(&0x41615252u32.to_le_bytes());   // LeadSig
    fsi[484..488].copy_from_slice(&0x61417272u32.to_le_bytes()); // StrucSig
    fsi[488..492].copy_from_slice(&0xFFFFFFFFu32.to_le_bytes()); // FreeCount = unknown
    fsi[492..496].copy_from_slice(&0xFFFFFFFFu32.to_le_bytes()); // NextFree = unknown
    fsi[508] = 0x00; fsi[509] = 0x00; fsi[510] = 0x55; fsi[511] = 0xAA;
    if !unsafe { ata::write_sector_sec(EFI_PART_START + 1, &fsi) } { return false; }

    // Backup boot sector at EFI_PART_START + 6
    if !unsafe { ata::write_sector_sec(EFI_PART_START + 6, &bpb) } { return false; }

    // Zero FAT1
    for s in 0..FAT32_FAT_SIZE {
        if !unsafe { zero_sector(FAT32_FAT1_LBA + s) } { return false; }
    }
    // Zero FAT2
    for s in 0..FAT32_FAT_SIZE {
        if !unsafe { zero_sector(FAT32_FAT2_LBA + s) } { return false; }
    }

    // Initialise FAT entries 0, 1, 2 (media byte, reserved, root dir EOC)
    let mut fat_sec = [0u8; 512];
    // Entry 0: 0x0FFFFFF8 (media)
    fat_sec[0] = 0xF8; fat_sec[1] = 0xFF; fat_sec[2] = 0xFF; fat_sec[3] = 0x0F;
    // Entry 1: 0x0FFFFFFF (reserved)
    fat_sec[4] = 0xFF; fat_sec[5] = 0xFF; fat_sec[6] = 0xFF; fat_sec[7] = 0x0F;
    // Entry 2: 0x0FFFFFFF (root dir EOC)
    fat_sec[8] = 0xFF; fat_sec[9] = 0xFF; fat_sec[10] = 0xFF; fat_sec[11] = 0x0F;

    if !unsafe { ata::write_sector_sec(FAT32_FAT1_LBA, &fat_sec) } { return false; }
    if !unsafe { ata::write_sector_sec(FAT32_FAT2_LBA, &fat_sec) } { return false; }

    // Zero root directory cluster (cluster 2, FAT32_SPC sectors)
    let root_lba = fat32_cluster_lba(FAT32_ROOT_CLUSTER);
    for s in 0..FAT32_SPC {
        if !unsafe { zero_sector(root_lba + s) } { return false; }
    }

    true
}

fn fat32_cluster_lba(cluster: u32) -> u32 {
    FAT32_DATA_LBA + (cluster - 2) * FAT32_SPC
}

// ── Step 3: Format data partition (FAT16) ─────────────────────────────────

unsafe fn format_data_partition() -> bool {
    // Zero reserved sectors
    for s in 0..FAT16_RESERVED {
        if !unsafe { zero_sector(DATA_PART_START + s) } { return false; }
    }

    // FAT16 BPB at DATA_PART_START
    let mut bpb = [0u8; 512];
    bpb[0] = 0xEB; bpb[1] = 0x3C; bpb[2] = 0x90; // JMP SHORT + NOP
    bpb[3..11].copy_from_slice(b"OXIDEOS ");
    bpb[0x0B] = 0x00; bpb[0x0C] = 0x02;   // BytesPerSector = 512
    bpb[0x0D] = FAT16_SPC as u8;           // SectorsPerCluster
    bpb[0x0E] = (FAT16_RESERVED & 0xFF) as u8;
    bpb[0x0F] = (FAT16_RESERVED >> 8)   as u8;
    bpb[0x10] = FAT16_FAT_COUNT as u8;
    bpb[0x11] = (FAT16_ROOT_ENTRIES & 0xFF) as u8;
    bpb[0x12] = (FAT16_ROOT_ENTRIES >> 8)   as u8; // RootEntryCount
    bpb[0x13] = 0x00; bpb[0x14] = 0x00;   // TotalSectors16 = 0 (use 32-bit)
    bpb[0x15] = 0xF8;                      // MediaType
    bpb[0x16] = (FAT16_FAT_SIZE & 0xFF) as u8;
    bpb[0x17] = (FAT16_FAT_SIZE >> 8)   as u8;    // FATSize16
    bpb[0x18] = 0x3F; bpb[0x19] = 0x00;  // SectorsPerTrack
    bpb[0x1A] = 0xFF; bpb[0x1B] = 0x00;  // NumHeads
    bpb[0x1C..0x20].copy_from_slice(&DATA_PART_START.to_le_bytes()); // HiddenSectors
    bpb[0x20..0x24].copy_from_slice(&DATA_PART_SECTORS.to_le_bytes()); // TotalSectors32
    // FAT16 extended BPB
    bpb[0x24] = 0x80;  // DriveNumber
    bpb[0x25] = 0x00;  // Reserved
    bpb[0x26] = 0x29;  // BootSignature
    bpb[0x27..0x2B].copy_from_slice(b"DATA");  // VolumeID
    bpb[0x2B..0x36].copy_from_slice(b"OXIDEDATA  "); // VolumeLabel (11 bytes)
    bpb[0x36..0x3E].copy_from_slice(b"FAT16   "); // FSType
    bpb[0x1FE] = 0x55; bpb[0x1FF] = 0xAA;

    if !unsafe { ata::write_sector_sec(DATA_PART_START, &bpb) } { return false; }

    // Zero FATs
    for s in 0..FAT16_FAT_SIZE {
        if !unsafe { zero_sector(FAT16_FAT1_LBA + s) } { return false; }
        if !unsafe { zero_sector(FAT16_FAT2_LBA + s) } { return false; }
    }

    // Initialise FAT16 entries 0 and 1
    let mut fat_sec = [0u8; 512];
    fat_sec[0] = 0xF8; fat_sec[1] = 0xFF; // Entry 0: media byte
    fat_sec[2] = 0xFF; fat_sec[3] = 0xFF; // Entry 1: reserved EOC
    if !unsafe { ata::write_sector_sec(FAT16_FAT1_LBA, &fat_sec) } { return false; }
    if !unsafe { ata::write_sector_sec(FAT16_FAT2_LBA, &fat_sec) } { return false; }

    // Zero root directory
    for s in 0..FAT16_ROOT_SECTORS {
        if !unsafe { zero_sector(FAT16_ROOT_LBA + s) } { return false; }
    }

    true
}

// ── FAT32 file writing ─────────────────────────────────────────────────────

/// State for walking/writing the FAT32 EFI partition.
struct Fat32Writer {
    next_free_cluster: u32,
}

impl Fat32Writer {
    fn new() -> Self {
        // Clusters 0, 1, 2 (root dir) are reserved/used.
        Self { next_free_cluster: 3 }
    }

    /// Allocate `count` consecutive clusters, chained together in both FAT
    /// copies, and return the first.
    unsafe fn alloc_chain(&mut self, count: u32) -> Option<u32> {
        const PER_SECTOR: u32 = 512 / 4;
        let first = self.next_free_cluster;
        let end = first.checked_add(count)?;
        if count == 0 || end > FAT32_CLUSTERS + 2 { return None; }

        let mut c = first;
        while c < end {
            let sector = c / PER_SECTOR;
            let mut buf = [0u8; 512];
            if !unsafe { ata::read_sector_sec(FAT32_FAT1_LBA + sector, &mut buf) } { return None; }
            while c < end && c / PER_SECTOR == sector {
                let next = if c + 1 == end { 0x0FFF_FFFF } else { c + 1 };
                let off = (c % PER_SECTOR) as usize * 4;
                buf[off..off + 4].copy_from_slice(&next.to_le_bytes());
                c += 1;
            }
            for fat in [FAT32_FAT1_LBA, FAT32_FAT2_LBA] {
                if !unsafe { ata::write_sector_sec(fat + sector, &buf) } { return None; }
            }
        }
        self.next_free_cluster = end;
        Some(first)
    }

    /// Write data into a freshly-allocated cluster chain. Returns the first cluster.
    unsafe fn write_data(&mut self, data: &[u8]) -> Option<u32> {
        let clusters = data.len().div_ceil(FAT32_SPC as usize * 512).max(1);
        let first = unsafe { self.alloc_chain(clusters as u32) }?;
        for (i, chunk) in data.chunks(512).enumerate() {
            let mut buf = [0u8; 512];
            buf[..chunk.len()].copy_from_slice(chunk);
            if !unsafe { ata::write_sector_sec(fat32_cluster_lba(first) + i as u32, &buf) } { return None; }
        }
        Some(first)
    }

    /// Add a directory entry in the given directory cluster. `long` is the
    /// name if it doesn't fit 8.3, in which case `name83` is its short alias.
    unsafe fn add_dir_entry(
        &self,
        dir_cluster: u32,
        name83: [u8; 11],
        long: Option<&str>,
        attr: u8,
        first_cluster: u32,
        file_size: u32,
    ) -> bool {
        let mut entry = [0u8; 32];
        entry[..11].copy_from_slice(&name83);
        entry[11] = attr;
        entry[20..22].copy_from_slice(&((first_cluster >> 16) as u16).to_le_bytes());
        entry[26..28].copy_from_slice(&(first_cluster as u16).to_le_bytes());
        entry[28..32].copy_from_slice(&file_size.to_le_bytes());

        let long = long.unwrap_or("").as_bytes();
        let pieces = long.len().div_ceil(LFN_CHARS);
        let mut remaining = pieces; // long-name entries come first, last piece first

        for s in 0..FAT32_SPC {
            let lba = fat32_cluster_lba(dir_cluster) + s;
            let mut buf = [0u8; 512];
            if !unsafe { ata::read_sector_sec(lba, &mut buf) } { return false; }
            for slot in buf.chunks_exact_mut(32) {
                // Nothing is ever deleted here, so free entries are all at the end.
                if slot[0] != 0 { continue; }
                if remaining == 0 {
                    slot.copy_from_slice(&entry);
                    return unsafe { ata::write_sector_sec(lba, &buf) };
                }
                slot.copy_from_slice(&lfn_entry(long, remaining, remaining == pieces, &name83));
                remaining -= 1;
            }
            if !unsafe { ata::write_sector_sec(lba, &buf) } { return false; }
        }
        false // directory full (shouldn't happen for our small set of files)
    }

    /// Find an existing subdirectory by 8.3 name in `dir_cluster`, or create one.
    /// Returns the first cluster of the subdirectory.
    unsafe fn find_or_create_dir(&mut self, dir_cluster: u32, name83: [u8; 11]) -> Option<u32> {
        let dir_lba = fat32_cluster_lba(dir_cluster);
        // Search for existing entry
        for s in 0..FAT32_SPC {
            let lba = dir_lba + s;
            let mut buf = [0u8; 512];
            if !unsafe { ata::read_sector_sec(lba, &mut buf) } { return None; }
            for slot in 0..16usize {
                let off = slot * 32;
                if buf[off] == 0x00 { break; } // end of directory
                if buf[off] == 0xE5 { continue; } // deleted
                let attr = buf[off+11];
                if attr & 0x10 == 0 { continue; } // not a directory
                if &buf[off..off+11] == &name83 {
                    let lo = u16::from_le_bytes([buf[off+26], buf[off+27]]) as u32;
                    let hi = u16::from_le_bytes([buf[off+20], buf[off+21]]) as u32;
                    return Some(lo | (hi << 16));
                }
            }
        }

        // Create new subdirectory
        let new_cluster = unsafe { self.alloc_chain(1) }?;
        // Zero the new cluster
        let new_lba = fat32_cluster_lba(new_cluster);
        for s in 0..FAT32_SPC {
            if !unsafe { zero_sector(new_lba + s) } { return None; }
        }
        // Write dot / dotdot entries in new dir
        let mut dotbuf = [0u8; 512];
        // '.' entry
        let dot_name: [u8; 11] = *b".          ";
        dotbuf[0..11].copy_from_slice(&dot_name);
        dotbuf[11] = 0x10; // ATTR_DIRECTORY
        dotbuf[26] = (new_cluster        & 0xFF) as u8;
        dotbuf[27] = ((new_cluster >>  8) & 0xFF) as u8;
        dotbuf[20] = ((new_cluster >> 16) & 0xFF) as u8;
        dotbuf[21] = ((new_cluster >> 24) & 0xFF) as u8;
        // '..' entry
        let dotdot_name: [u8; 11] = *b"..         ";
        dotbuf[32..43].copy_from_slice(&dotdot_name);
        dotbuf[43] = 0x10;
        // By definition, the root directory is written as cluster 0 here.
        let parent = if dir_cluster == FAT32_ROOT_CLUSTER { 0 } else { dir_cluster };
        dotbuf[58] = (parent        & 0xFF) as u8;
        dotbuf[59] = ((parent >>  8) & 0xFF) as u8;
        dotbuf[52] = ((parent >> 16) & 0xFF) as u8;
        dotbuf[53] = ((parent >> 24) & 0xFF) as u8;
        if !unsafe { ata::write_sector_sec(new_lba, &dotbuf) } { return None; }

        // Add entry in parent directory
        if !unsafe { self.add_dir_entry(dir_cluster, name83, None, 0x10, new_cluster, 0) } {
            return None;
        }
        Some(new_cluster)
    }

    /// Write a file at the given path (relative to root, components as 8.3 names).
    /// `dirs` = list of directory name83 components; `file_name83` = final file name.
    unsafe fn write_file(
        &mut self,
        dirs: &[[u8; 11]],
        file_name83: [u8; 11],
        long_name: Option<&str>,
        data: &[u8],
    ) -> bool {
        // Walk/create directory chain from root (cluster 2)
        let mut dir_cluster = FAT32_ROOT_CLUSTER;
        for &dir_name in dirs {
            match unsafe { self.find_or_create_dir(dir_cluster, dir_name) } {
                Some(c) => dir_cluster = c,
                None    => return false,
            }
        }

        // Write file data
        let first_cluster = match unsafe { self.write_data(data) } {
            Some(c) => c,
            None    => return false,
        };

        // Add directory entry
        unsafe { self.add_dir_entry(dir_cluster, file_name83, long_name, 0x20, first_cluster, data.len() as u32) }
    }
}

// ── Name helpers ───────────────────────────────────────────────────────────

/// Characters of a long file name held by one directory entry.
const LFN_CHARS: usize = 13;

/// Directory entry for piece `n` (from 1) of the ASCII long name `name`.
fn lfn_entry(name: &[u8], n: usize, last: bool, short: &[u8; 11]) -> [u8; 32] {
    const OFFSETS: [usize; LFN_CHARS] = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
    let mut e = [0u8; 32];
    e[0] = n as u8 | if last { 0x40 } else { 0 };
    e[11] = 0x0F;
    e[13] = short.iter().fold(0u8, |sum, &b| sum.rotate_right(1).wrapping_add(b));
    for (i, &off) in OFFSETS.iter().enumerate() {
        // The name ends with one 0, then 0xFFFF padding.
        let pos = (n - 1) * LFN_CHARS + i;
        let unit = match name.get(pos) {
            Some(&c) => c as u16,
            None if pos == name.len() => 0,
            None => 0xFFFF,
        };
        e[off..off + 2].copy_from_slice(&unit.to_le_bytes());
    }
    e
}

fn name83(base: &[u8; 8], ext: &[u8; 3]) -> [u8; 11] {
    let mut n = [b' '; 11];
    n[..8].copy_from_slice(base);
    n[8..11].copy_from_slice(ext);
    n
}

fn name83_no_ext(base: &[u8; 11]) -> [u8; 11] {
    *base
}

// ── Step 4: Write boot files into EFI partition ────────────────────────────

unsafe fn write_boot_files(writer: &mut Fat32Writer) -> bool {
    // EFI/BOOT/BOOTX64.EFI
    let efi_dir  = name83(b"EFI     ", b"   ");
    let boot_dir = name83(b"BOOT    ", b"   ");
    let bootx64  = name83(b"BOOTX64 ", b"EFI");
    if !unsafe { writer.write_file(&[efi_dir, boot_dir], bootx64, None, BOOTX64_EFI) } {
        return false;
    }

    // boot/limine/limine-bios.sys
    let boot_dir2   = name83(b"BOOT    ", b"   ");
    let limine_dir  = name83(b"LIMINE  ", b"   ");
    let bios_sys    = name83(b"LIMINE~1", b"SYS");
    if !unsafe { writer.write_file(&[boot_dir2, limine_dir], bios_sys, Some("limine-bios.sys"), LIMINE_BIOS_SYS) } {
        return false;
    }

    // boot/limine/limine.conf
    let boot_dir3   = name83(b"BOOT    ", b"   ");
    let limine_dir2 = name83(b"LIMINE  ", b"   ");
    let conf_name   = name83(b"LIMINE~1", b"CON");
    if !unsafe { writer.write_file(&[boot_dir3, limine_dir2], conf_name, Some("limine.conf"), LIMINE_CONF) } {
        return false;
    }

    // boot/kernel (no extension)
    let boot_dir4   = name83(b"BOOT    ", b"   ");
    let kernel_name = name83_no_ext(b"KERNEL     ");
    let kernel_data = unsafe {
        if crate::KERNEL_BINARY_PTR.is_null() || crate::KERNEL_BINARY_LEN == 0 {
            return false;
        }
        core::slice::from_raw_parts(crate::KERNEL_BINARY_PTR, crate::KERNEL_BINARY_LEN)
    };
    if !unsafe { writer.write_file(&[boot_dir4], kernel_name, None, kernel_data) } {
        return false;
    }

    true
}

// ── Top-level install entry point ──────────────────────────────────────────

/// Error for a target disk that holds the running system's files.
pub const ERR_IN_USE: i64 = -16;

/// Size of the target disk in sectors, or a negative error code.
pub fn target_sectors() -> i64 {
    if !ata::is_present_sec() { return -1; }
    if ext2::mounted_disk() == Some(TARGET_DISK) { return ERR_IN_USE; }
    ata::sector_count_sec() as i64
}

/// If the target disk already holds an OxideOS install with a root partition,
/// the size of that partition in sectors.
pub unsafe fn existing_install() -> Option<u32> {
    if target_sectors() < MIN_SECTORS as i64 { return None; }
    let mut mbr = [0u8; 512];
    let mut sb = [0u8; 512];
    if !unsafe { ata::read_sector_sec(0, &mut mbr) && ata::read_sector_sec(ROOT_PART_START + 2, &mut sb) } {
        return None;
    }
    let u32_at = |off: usize| u32::from_le_bytes([mbr[off], mbr[off + 1], mbr[off + 2], mbr[off + 3]]);
    let expected = [
        (0xEF, EFI_PART_START, Some(EFI_PART_SECTORS)),
        (0x06, DATA_PART_START, Some(DATA_PART_SECTORS)),
        (crate::kernel::mbr::PTYPE_LINUX, ROOT_PART_START, None),
    ];
    let matches = expected.iter().enumerate().all(|(i, &(ptype, start, size))| {
        let off = 446 + i * 16;
        mbr[off + 4] == ptype && u32_at(off + 8) == start && size.is_none_or(|s| s == u32_at(off + 12))
    });
    let is_ext2 = sb[56..58] == [0x53, 0xEF];
    (mbr[510..] == [0x55, 0xAA] && matches && is_ext2).then(|| u32_at(446 + 2 * 16 + 12))
}

/// Run the full installation to the secondary ATA disk. With `keep_files`,
/// replace only the boot partition and boot code of an existing install.
/// Returns 0 on success, negative error code on failure.
pub unsafe fn do_install(keep_files: bool) -> i64 {
    unsafe { INSTALL_STEP = 0; }

    let secs = target_sectors();
    if secs < 0 {
        unsafe { SERIAL_PORT.write_str("INSTALL: no secondary disk, or it is the running system's root\n"); }
        return secs;
    }
    let secs = secs as u32;
    if secs < MIN_SECTORS {
        unsafe { SERIAL_PORT.write_str("INSTALL: secondary disk too small\n"); }
        return -2;
    }
    let root_sectors = if keep_files {
        match unsafe { existing_install() } { Some(n) => n, None => return -8 }
    } else {
        root_partition_sectors(secs)
    };

    // A blank target was claimed by /store at boot.
    disk_store::unmount(TARGET_DISK);

    let step = |n: u32, what: &str| unsafe {
        INSTALL_STEP = n;
        SERIAL_PORT.write_str("INSTALL: ");
        SERIAL_PORT.write_str(what);
        SERIAL_PORT.write_str("\n");
    };
    let failed = |code: i64| {
        unsafe { SERIAL_PORT.write_str("INSTALL: failed (disk write error?)\n"); }
        code
    };

    // A fresh install erases the MBR first and writes it last, so the disk
    // can't boot into a half-finished one. An update leaves the partition table
    // in place throughout: without it, a retry couldn't find the files to keep.
    if !keep_files && !unsafe { zero_sector(0) } { return failed(-3); }

    step(1, "step 1 — format EFI partition");
    if !unsafe { format_efi_partition() } { return failed(-3); }

    if !keep_files {
        step(2, "step 2 — format data partition");
        if !unsafe { format_data_partition() } { return failed(-4); }

        step(3, "step 3 — create ext2 root filesystem");
        let now = crate::kernel::rtc::unix_time() as u32;
        let setup = crate::kernel::accounts::planned();
        if !unsafe { mkfs_ext2::format(TARGET_DISK, ROOT_PART_START, root_sectors, now, setup.as_bytes()) } { return failed(-7); }
    }

    step(4, "step 4 — writing boot files");
    let mut writer = Fat32Writer::new();
    if !unsafe { write_boot_files(&mut writer) } { return failed(-5); }

    step(5, "step 5 — writing MBR and BIOS boot code");
    if !unsafe { write_mbr(root_sectors) } { return failed(-6); }

    step(6, "complete!");
    0
}
