//! Creates an ext2 filesystem, empty or with one file. The installer uses it for the
//! root partition of an installed disk.
//!
//! Fixed choices: 4 KB blocks, 128-byte inodes, one inode per 16 KB, and only
//! the features `ext2.rs` supports. At most `MAX_GROUPS` block groups (4 GB);
//! space beyond that is left unused.

extern crate alloc;
use alloc::{vec, vec::Vec};

use crate::kernel::ata;

const BLOCK: usize = 4096;
const SECTORS_PER_BLOCK: u32 = (BLOCK / 512) as u32;
const BLOCKS_PER_GROUP: u32 = (BLOCK * 8) as u32; // one bitmap block's worth
const INODE_SIZE: u32 = 128;
const INODES_PER_BLOCK: u32 = BLOCK as u32 / INODE_SIZE;
const BLOCKS_PER_INODE: u32 = 4;
const FIRST_FREE_INODE: u32 = 11; // 1-10 are reserved by ext2
const ROOT_INODE: u32 = 2;
const LOST_FOUND_INODE: u32 = FIRST_FREE_INODE;
/// Only if there is something to put into `/etc/oxide-setup`.
const ETC_INODE: u32 = LOST_FOUND_INODE + 1;
const SETUP_INODE: u32 = LOST_FOUND_INODE + 2;
/// A final group with less room than this is not worth creating.
const MIN_GROUP_DATA: u32 = 64;

/// Where everything in the new filesystem goes.
struct Layout {
    blocks: u32,
    groups: u32,
    inodes_per_group: u32,
    inode_table_blocks: u32,
    /// With `/etc/oxide-setup`.
    setup: bool,
}

impl Layout {
    fn new(sectors: u32, setup: bool) -> Option<Self> {
        let max = (BLOCK / 32) as u32 * BLOCKS_PER_GROUP; // one block of group descriptors
        let mut blocks = (sectors / SECTORS_PER_BLOCK).min(max);

        // Every group has the same number of inodes, so size them for the
        // first group. Round up to whole inode-table blocks.
        let inodes = blocks.min(BLOCKS_PER_GROUP) / BLOCKS_PER_INODE;
        let inode_table_blocks = inodes.div_ceil(INODES_PER_BLOCK).max(1);
        let inodes_per_group = inode_table_blocks * INODES_PER_BLOCK;

        let overhead = 4 + inode_table_blocks; // superblock, group table, two bitmaps
        let tail = blocks % BLOCKS_PER_GROUP;
        if tail != 0 && tail < overhead + MIN_GROUP_DATA { blocks -= tail; }
        if blocks == 0 { return None; }
        Some(Self { blocks, groups: blocks.div_ceil(BLOCKS_PER_GROUP), inodes_per_group, inode_table_blocks, setup })
    }

    fn group_start(&self, g: u32) -> u32 { g * BLOCKS_PER_GROUP }

    fn group_blocks(&self, g: u32) -> u32 {
        (self.blocks - self.group_start(g)).min(BLOCKS_PER_GROUP)
    }

    /// Superblock copies live in groups 0, 1 and powers of 3, 5 and 7.
    fn has_super(g: u32) -> bool {
        g <= 1 || [3u32, 5, 7].iter().any(|&base| {
            let mut n = base;
            while n < g { n *= base; }
            n == g
        })
    }

    fn block_bitmap(&self, g: u32) -> u32 {
        self.group_start(g) + if Self::has_super(g) { 2 } else { 0 }
    }
    fn inode_bitmap(&self, g: u32) -> u32 { self.block_bitmap(g) + 1 }
    fn inode_table(&self, g: u32) -> u32 { self.block_bitmap(g) + 2 }

    /// First block after the group's metadata.
    fn data_start(&self, g: u32) -> u32 { self.inode_table(g) + self.inode_table_blocks }

    /// Blocks in use at creation, from the start of the group: the metadata,
    /// plus in group 0 one block each for `/`, `/lost+found`, `/etc` and `/etc/oxide-setup`.
    fn used_blocks(&self, g: u32) -> u32 {
        self.data_start(g) - self.group_start(g) + if g == 0 { self.directories() + self.setup as u32 } else { 0 }
    }
    fn directories(&self) -> u32 { 2 + self.setup as u32 }
    fn used_inodes(&self, g: u32) -> u32 { if g != 0 { 0 } else if self.setup { SETUP_INODE } else { LOST_FOUND_INODE } }
}

fn put16(b: &mut [u8], off: usize, v: u16) { b[off..off + 2].copy_from_slice(&v.to_le_bytes()); }
fn put32(b: &mut [u8], off: usize, v: u32) { b[off..off + 4].copy_from_slice(&v.to_le_bytes()); }

fn set_bits(bitmap: &mut [u8], from: u32, to: u32) {
    for bit in from..to { bitmap[bit as usize / 8] |= 1 << (bit % 8); }
}

const FILE: u8 = 1;
const DIRECTORY: u8 = 2;

fn write_dirent(b: &mut [u8], off: usize, inode: u32, rec_len: usize, name: &[u8], kind: u8) {
    put32(b, off, inode);
    put16(b, off + 4, rec_len as u16);
    b[off + 6] = name.len() as u8;
    b[off + 7] = kind;
    b[off + 8..off + 8 + name.len()].copy_from_slice(name);
}

/// Of a directory or file with one block.
fn write_inode(b: &mut [u8], inode: u32, mode: u16, links: u16, size: usize, block: u32, now: u32) {
    let off = ((inode - 1) * INODE_SIZE) as usize;
    put16(b, off, mode);
    put32(b, off + 4, size as u32);
    for time in [8, 12, 16] { put32(b, off + time, now); } // atime, ctime, mtime
    put16(b, off + 26, links);
    put32(b, off + 28, SECTORS_PER_BLOCK);        // i_blocks counts sectors
    put32(b, off + 40, block);
}

fn superblock(l: &Layout, group: u32, now: u32, uuid: &[u8; 16]) -> [u8; 1024] {
    let mut sb = [0u8; 1024];
    let free_blocks: u32 = (0..l.groups).map(|g| l.group_blocks(g) - l.used_blocks(g)).sum();
    put32(&mut sb, 0, l.groups * l.inodes_per_group);
    put32(&mut sb, 4, l.blocks);
    put32(&mut sb, 12, free_blocks);
    put32(&mut sb, 16, l.groups * l.inodes_per_group - l.used_inodes(0));
    put32(&mut sb, 24, 2);                        // log2(block size) - 10
    put32(&mut sb, 28, 2);                        // same for fragments
    put32(&mut sb, 32, BLOCKS_PER_GROUP);
    put32(&mut sb, 36, BLOCKS_PER_GROUP);
    put32(&mut sb, 40, l.inodes_per_group);
    put32(&mut sb, 48, now);                      // last written
    put16(&mut sb, 54, 0xFFFF);                   // no forced check by mount count
    put16(&mut sb, 56, 0xEF53);
    put16(&mut sb, 58, 1);                        // clean
    put16(&mut sb, 60, 1);                        // on errors: continue
    put32(&mut sb, 64, now);                      // last checked
    put32(&mut sb, 76, 1);                        // revision with feature flags
    put32(&mut sb, 84, FIRST_FREE_INODE);
    put16(&mut sb, 88, INODE_SIZE as u16);
    put16(&mut sb, 90, group as u16);
    put32(&mut sb, 96, 0x2);                      // incompat: file type in dirents
    put32(&mut sb, 100, 0x1 | 0x2);               // ro_compat: sparse super, large files
    sb[104..120].copy_from_slice(uuid);
    sb[120..129].copy_from_slice(b"OXIDEROOT");
    sb
}

/// Create an ext2 filesystem on `sectors` sectors of `disk` from `lba`,
/// destroying what was there. The main superblock is written last, so an
/// interrupted run doesn't leave something that looks mountable. `setup`, if it is not
/// empty, becomes the file `/etc/oxide-setup`, which only the system reads.
pub unsafe fn format(disk: usize, lba: u32, sectors: u32, now: u32, setup: &[u8]) -> bool {
    if setup.len() > BLOCK { return false; }
    let Some(l) = Layout::new(sectors, !setup.is_empty()) else { return false };
    let write = |block: u32, data: &[u8]| unsafe {
        ata::write_sectors(disk, lba + block * SECTORS_PER_BLOCK, data.len() as u32 / 512, data)
    };
    let zero = vec![0u8; BLOCK];
    if !write(0, &zero) { return false; }

    // Unique enough to tell two installs apart; nothing relies on more.
    let mut uuid = [0u8; 16];
    let seed = crate::kernel::arch::cpu::cycles();
    uuid[..8].copy_from_slice(&seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).to_le_bytes());
    uuid[8..12].copy_from_slice(&now.to_le_bytes());
    uuid[12..].copy_from_slice(&sectors.to_le_bytes());
    uuid[6] = uuid[6] & 0x0F | 0x40; // version 4
    uuid[8] = uuid[8] & 0x3F | 0x80;

    let mut group_table: Vec<u8> = vec![0u8; BLOCK];
    for g in 0..l.groups {
        let off = g as usize * 32;
        put32(&mut group_table, off, l.block_bitmap(g));
        put32(&mut group_table, off + 4, l.inode_bitmap(g));
        put32(&mut group_table, off + 8, l.inode_table(g));
        put16(&mut group_table, off + 12, (l.group_blocks(g) - l.used_blocks(g)) as u16);
        put16(&mut group_table, off + 14, (l.inodes_per_group - l.used_inodes(g)) as u16);
        put16(&mut group_table, off + 16, if g == 0 { l.directories() as u16 } else { 0 });
    }

    let root_block = l.data_start(0);
    let lost_found_block = root_block + 1;
    let etc_block = root_block + 2;
    let setup_block = root_block + 3;

    for g in 0..l.groups {
        // Bits past the end of the group or table are marked used.
        let mut bitmap = vec![0u8; BLOCK];
        set_bits(&mut bitmap, 0, l.used_blocks(g));
        set_bits(&mut bitmap, l.group_blocks(g), BLOCKS_PER_GROUP);
        if !write(l.block_bitmap(g), &bitmap) { return false; }

        bitmap.fill(0);
        set_bits(&mut bitmap, 0, l.used_inodes(g));
        set_bits(&mut bitmap, l.inodes_per_group, BLOCKS_PER_GROUP);
        if !write(l.inode_bitmap(g), &bitmap) { return false; }

        for i in 0..l.inode_table_blocks {
            if !write(l.inode_table(g) + i, &zero) { return false; }
        }
        if Layout::has_super(g) {
            if g != 0 {
                let mut block = vec![0u8; BLOCK];
                block[..1024].copy_from_slice(&superblock(&l, g, now, &uuid));
                if !write(l.group_start(g), &block) { return false; }
            }
            if !write(l.group_start(g) + 1, &group_table) { return false; }
        }
    }

    let mut inodes = vec![0u8; BLOCK];
    write_inode(&mut inodes, ROOT_INODE, 0o40755, 1 + l.directories() as u16, BLOCK, root_block, now);
    write_inode(&mut inodes, LOST_FOUND_INODE, 0o40700, 2, BLOCK, lost_found_block, now);
    if l.setup {
        write_inode(&mut inodes, ETC_INODE, 0o40755, 2, BLOCK, etc_block, now);
        write_inode(&mut inodes, SETUP_INODE, 0o100600, 1, setup.len(), setup_block, now);
    }
    if !write(l.inode_table(0), &inodes) { return false; }

    let mut dir = vec![0u8; BLOCK];
    write_dirent(&mut dir, 0, ROOT_INODE, 12, b".", DIRECTORY);
    write_dirent(&mut dir, 12, ROOT_INODE, 12, b"..", DIRECTORY);
    write_dirent(&mut dir, 24, LOST_FOUND_INODE, if l.setup { 20 } else { BLOCK - 24 }, b"lost+found", DIRECTORY);
    if l.setup { write_dirent(&mut dir, 44, ETC_INODE, BLOCK - 44, b"etc", DIRECTORY); }
    if !write(root_block, &dir) { return false; }

    dir.fill(0);
    write_dirent(&mut dir, 0, LOST_FOUND_INODE, 12, b".", DIRECTORY);
    write_dirent(&mut dir, 12, ROOT_INODE, BLOCK - 12, b"..", DIRECTORY);
    if !write(lost_found_block, &dir) { return false; }

    if l.setup {
        dir.fill(0);
        write_dirent(&mut dir, 0, ETC_INODE, 12, b".", DIRECTORY);
        write_dirent(&mut dir, 12, ROOT_INODE, 12, b"..", DIRECTORY);
        write_dirent(&mut dir, 24, SETUP_INODE, BLOCK - 24, b"oxide-setup", FILE);
        if !write(etc_block, &dir) { return false; }
        dir.fill(0);
        dir[..setup.len()].copy_from_slice(setup);
        if !write(setup_block, &dir) { return false; }
    }

    let mut first = vec![0u8; BLOCK];
    first[1024..2048].copy_from_slice(&superblock(&l, 0, now, &uuid));
    write(0, &first) && unsafe { ata::flush(disk) }
}
