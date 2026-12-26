//! Read/write ext2 filesystem driver for OxideOS.
//!
//! `init()` is told which ATA disk and partition offset to use. Block and
//! inode allocation is bitmap-based (one bitmap block per group). Every write
//! goes straight to disk; the block cache only saves reads, so there is no
//! dirty state for `sync`/`fsync` to flush.
//!
//! # Limitations
//! - 1024 / 2048 / 4096 byte blocks supported
//! - Direct, single- and double-indirect blocks (64 MB per file with 1 KB
//!   blocks, 4 GB with 4 KB); no triple-indirect
//! - No symbolic links, hard links, or file locking
//! - Up to 32 block groups, each bitmap must fit in a single block
//! - Up to 32 simultaneously open files
//! - No journal: run `e2fsck` on the image if the machine lost power mid-write
//!
//! # Mount point
//! When a disk is present this is the root filesystem (see `fs::rootfs`); the
//! same tree is also visible at `/ext2/`.

use crate::kernel::ata;
use crate::kernel::serial::SERIAL_PORT;
use crate::kernel::fs::{ENOENT, EEXIST, ENOSPC, EACCES, ENOTEMPTY, ENOTDIR, EFBIG,
                         EBADF, EINVAL, EISDIR, EMFILE, EIO,
                         O_CREAT, O_TRUNC, O_APPEND, O_WRONLY, O_RDWR};

// ── Constant limits ─────────────────────────────────────────────────────────
pub const EXT2_FD_BASE:  i32   = 80;
const     EXT2_FD_COUNT: usize = 32;
pub const     MAX_GROUPS:    usize = 32; // one 1 KB block of descriptors
const     MAX_BLOCK:     usize = 4096; // max supported block size in bytes

// ── ext2 on-disk magic ──────────────────────────────────────────────────────
const EXT2_MAGIC: u16 = 0xEF53;

const ROOT_INO: u32 = 2;

// Superblock feature flags this driver understands
const INCOMPAT_FILETYPE:      u32 = 0x2;
const RO_COMPAT_SPARSE_SUPER: u32 = 0x1;
const RO_COMPAT_LARGE_FILE:   u32 = 0x2;

/// i_flags: directory has a hash index
const INDEX_FL: u32 = 0x1000;

// Inode type bits in i_mode
const S_IFREG: u16 = 0x8000;
const S_IFDIR: u16 = 0x4000;

// Directory entry file_type byte
const FT_REG:  u8 = 1;
const FT_DIR:  u8 = 2;

// ── Block group descriptor (32 bytes) ───────────────────────────────────────
#[derive(Clone, Copy)]
struct BlockGroupDesc {
    block_bitmap: u32,
    inode_bitmap: u32,
    inode_table:  u32,
    free_blocks_count: u16,
    free_inodes_count: u16,
    used_dirs_count:   u16,
}

impl BlockGroupDesc {
    const fn zero() -> Self {
        Self {
            block_bitmap: 0, inode_bitmap: 0, inode_table: 0,
            free_blocks_count: 0, free_inodes_count: 0, used_dirs_count: 0,
        }
    }
}

// ── On-disk inode (128 bytes, revision 0 / revision 1 with 128-byte size) ──
#[derive(Clone, Copy)]
struct Inode {
    mode:        u16,
    uid:         u16,
    size_lo:     u32,
    atime:       u32,
    ctime:       u32,
    mtime:       u32,
    dtime:       u32,
    gid:         u16,
    links_count: u16,
    blocks_512:  u32,  // number of 512-byte blocks allocated
    flags:       u32,
    osd1:        u32,
    block:       [u32; 15], // 12 direct + 1 indirect + 1 double + 1 triple
    generation:  u32,
    file_acl:    u32,
    size_hi:     u32,
    faddr:       u32,
    // osd2 (12 bytes) ignored
}

impl Inode {
    fn zero() -> Self {
        Self {
            mode: 0, uid: 0, size_lo: 0, atime: 0, ctime: 0, mtime: 0, dtime: 0,
            gid: 0, links_count: 0, blocks_512: 0, flags: 0, osd1: 0,
            block: [0u32; 15], generation: 0, file_acl: 0, size_hi: 0, faddr: 0,
        }
    }

    /// A new, empty inode owned by the default user.
    fn new(mode: u16, links_count: u16) -> Self {
        let t = now();
        Self { mode, links_count, uid: 1000, gid: 1000, atime: t, ctime: t, mtime: t, ..Self::zero() }
    }

    fn is_dir(&self)  -> bool { self.mode & 0xF000 == S_IFDIR }
    fn is_file(&self) -> bool { self.mode & 0xF000 == S_IFREG }
}

// ── Open file ───────────────────────────────────────────────────────────────
/// An open file. Size and block pointers are deliberately not cached here:
/// the inode is read on every operation, so two opens of one file agree.
#[derive(Clone, Copy)]
struct Ext2Fd {
    refs:     u32, // fd-table entries sharing this file; 0 = free slot
    inode_no: u32,
    offset:   u32,
    writable: bool,
    append:   bool,
}

impl Ext2Fd {
    const fn empty() -> Self {
        Self { refs: 0, inode_no: 0, offset: 0, writable: false, append: false }
    }
}

// ── Global driver state ─────────────────────────────────────────────────────
struct Ext2State {
    ready:             bool,
    disk:              usize, // ATA disk index
    lba_offset:        u32,   // partition start in 512-byte sectors
    block_size:        u32,   // bytes per block (1024, 2048, or 4096)
    sects_per_block:   u32,   // block_size / 512
    inodes_per_group:  u32,
    blocks_per_group:  u32,
    inode_size:        u32,   // bytes per inode (128 or larger in rev 1)
    first_data_block:  u32,   // 0 for block_size>1024, 1 for block_size==1024
    groups_count:      u32,
    bgdt:              [BlockGroupDesc; MAX_GROUPS],
    bgdt_block:        u32,   // block number of the BGDT (for write-back)
    sb_free_blocks:    u32,   // superblock free-block count (cached, write-through)
    sb_free_inodes:    u32,   // superblock free-inode count
    fds:               [Ext2Fd; EXT2_FD_COUNT],
}

impl Ext2State {
    const fn new() -> Self {
        Self {
            ready: false,
            disk: 0,
            lba_offset: 0,
            block_size: 1024,
            sects_per_block: 2,
            inodes_per_group: 0,
            blocks_per_group: 0,
            inode_size: 128,
            first_data_block: 1,
            groups_count: 0,
            bgdt: [const { BlockGroupDesc::zero() }; MAX_GROUPS],
            bgdt_block: 0,
            sb_free_blocks: 0,
            sb_free_inodes: 0,
            fds: [const { Ext2Fd::empty() }; EXT2_FD_COUNT],
        }
    }
}

static mut EXT2: Ext2State = Ext2State::new();

// ── Scratch buffer (avoids large stack allocations) ────────────────────────
static mut SCRATCH: [u8; MAX_BLOCK] = [0u8; MAX_BLOCK];

// ── Block cache ─────────────────────────────────────────────────────────────
//
// Direct-mapped and write-through. Resolving a path re-reads the same few
// inode-table and directory blocks over and over, and PIO reads are slow.

const CACHE_SLOTS: usize = 64;
const NO_BLOCK:    u32   = u32::MAX;

static mut CACHE_TAGS: [u32; CACHE_SLOTS] = [NO_BLOCK; CACHE_SLOTS];
static mut CACHE_DATA: [[u8; MAX_BLOCK]; CACHE_SLOTS] = [[0; MAX_BLOCK]; CACHE_SLOTS];

/// Copy SCRATCH into the cache as the contents of `block_no`.
unsafe fn cache_store(state: &Ext2State, block_no: u32) {
    let slot = block_no as usize % CACHE_SLOTS;
    let n = state.block_size as usize;
    unsafe {
        (&mut *(&raw mut CACHE_DATA))[slot][..n].copy_from_slice(&(&*(&raw const SCRATCH))[..n]);
        (*(&raw mut CACHE_TAGS))[slot] = block_no;
    }
}

// ── Low-level block I/O ─────────────────────────────────────────────────────

/// Read one block (block_size bytes) into the static SCRATCH buffer.
/// Returns false on I/O error.
unsafe fn read_block_into_scratch(state: &Ext2State, block_no: u32) -> bool {
    let n = state.block_size as usize;
    let slot = block_no as usize % CACHE_SLOTS;
    let scratch = unsafe { &mut *(&raw mut SCRATCH) };
    if unsafe { (*(&raw const CACHE_TAGS))[slot] } == block_no {
        scratch[..n].copy_from_slice(unsafe { &(&*(&raw const CACHE_DATA))[slot][..n] });
        return true;
    }
    let lba = state.lba_offset + block_no * state.sects_per_block;
    if !unsafe { ata::read_sectors(state.disk, lba, state.sects_per_block, &mut scratch[..n]) } {
        return false;
    }
    unsafe { cache_store(state, block_no); }
    true
}

/// Write `SCRATCH` back to block `block_no` (block_size bytes).
/// Returns false on I/O error.
unsafe fn write_block_from_scratch(state: &Ext2State, block_no: u32) -> bool {
    let n = state.block_size as usize;
    let lba = state.lba_offset + block_no * state.sects_per_block;
    let scratch = unsafe { &*(&raw const SCRATCH) };
    if !unsafe { ata::write_sectors(state.disk, lba, state.sects_per_block, &scratch[..n]) } {
        // The disk may hold part of the new data; don't trust the old copy.
        unsafe { (*(&raw mut CACHE_TAGS))[block_no as usize % CACHE_SLOTS] = NO_BLOCK; }
        return false;
    }
    unsafe { cache_store(state, block_no); }
    true
}

/// Read a u32 from `SCRATCH` at byte `offset` (little-endian).
unsafe fn scratch_u32(offset: usize) -> u32 {
    let s = &raw const SCRATCH;
    u32::from_le_bytes([(*s)[offset], (*s)[offset+1], (*s)[offset+2], (*s)[offset+3]])
}

unsafe fn scratch_u16(offset: usize) -> u16 {
    let s = &raw const SCRATCH;
    u16::from_le_bytes([(*s)[offset], (*s)[offset+1]])
}

unsafe fn scratch_u8(offset: usize) -> u8 {
    let s = &raw const SCRATCH;
    (*s)[offset]
}

// ── Block/inode bitmap allocator ────────────────────────────────────────────
//
// Each block group has its own block bitmap and inode bitmap (one bit per
// block/inode in that group; bit set = in use). Both bitmaps are assumed to
// fit in a single block (enforced in `init()`), so each alloc/free touches
// exactly one bitmap block plus the BGDT and superblock free-count fields.

/// Map a global block number to (group index, bit index within that group).
fn block_to_group_bit(state: &Ext2State, block_no: u32) -> (usize, u32) {
    let rel = block_no - state.first_data_block;
    ((rel / state.blocks_per_group) as usize, rel % state.blocks_per_group)
}

/// Inverse of `block_to_group_bit`.
fn group_bit_to_block(state: &Ext2State, group: usize, bit: u32) -> u32 {
    state.first_data_block + group as u32 * state.blocks_per_group + bit
}

/// Map a 1-based inode number to (group index, bit index within that group).
fn inode_to_group_bit(state: &Ext2State, ino: u32) -> (usize, u32) {
    let idx = ino - 1;
    ((idx / state.inodes_per_group) as usize, idx % state.inodes_per_group)
}

/// Patch the free_blocks_count/free_inodes_count fields (BGDT offsets +12/+14)
/// of group `group`'s 32-byte descriptor entry. Returns false on I/O error.
unsafe fn write_bgdt_entry(state: &Ext2State, group: usize) -> bool {
    if !unsafe { read_block_into_scratch(state, state.bgdt_block) } { return false; }
    let scratch = &raw mut SCRATCH;
    let base = group * 32;
    let desc = &state.bgdt[group];
    unsafe {
        (&mut *scratch)[base+12..base+14].copy_from_slice(&desc.free_blocks_count.to_le_bytes());
        (&mut *scratch)[base+14..base+16].copy_from_slice(&desc.free_inodes_count.to_le_bytes());
        (&mut *scratch)[base+16..base+18].copy_from_slice(&desc.used_dirs_count.to_le_bytes());
    }
    unsafe { write_block_from_scratch(state, state.bgdt_block) }
}

/// Patch the superblock's free-block/free-inode counts (offsets 12/16 of the
/// 1024-byte superblock). The superblock always lives at byte offset 1024
/// from the partition start (sectors `lba_offset+2`/`+3`) regardless of
/// block size — it is NOT necessarily block-aligned (e.g. for 4096-byte
/// blocks it's the second quarter of block 0), so this uses the same raw
/// sector addressing as `init()`'s superblock read, not `read_block_into_scratch`.
unsafe fn write_superblock_free_counts(state: &Ext2State) -> bool {
    let sb_lba = state.lba_offset + 2;
    let mut sb0 = [0u8; 512];
    if !unsafe { ata::read_sector(state.disk, sb_lba, &mut sb0) } { return false; }
    sb0[12..16].copy_from_slice(&state.sb_free_blocks.to_le_bytes());
    sb0[16..20].copy_from_slice(&state.sb_free_inodes.to_le_bytes());
    unsafe { ata::write_sector(state.disk, sb_lba, &sb0) }
}

/// Allocate one free block, preferring `pref_group` for locality and falling
/// back to any group with free space. The block still holds whatever was there
/// before, so the caller must write all of it. Returns 0 on ENOSPC.
unsafe fn ext2_alloc_block(state: &mut Ext2State, pref_group: usize) -> u32 {
    let groups = state.groups_count as usize;
    let order = core::iter::once(pref_group).chain(0..groups);
    for g in order {
        if g >= groups || state.bgdt[g].free_blocks_count == 0 { continue; }
        let bitmap_block = state.bgdt[g].block_bitmap;
        if !unsafe { read_block_into_scratch(state, bitmap_block) } { continue; }

        let mut found_bit: Option<u32> = None;
        {
            let scratch = &raw mut SCRATCH;
            for bit in 0..state.blocks_per_group {
                let byte_idx = (bit / 8) as usize;
                if byte_idx >= state.block_size as usize { break; }
                let mask = 1u8 << (bit % 8);
                if unsafe { (&*scratch)[byte_idx] } & mask == 0 {
                    unsafe { (&mut *scratch)[byte_idx] |= mask; }
                    found_bit = Some(bit);
                    break;
                }
            }
        }

        let Some(bit) = found_bit else { continue };
        if !unsafe { write_block_from_scratch(state, bitmap_block) } { return 0; }

        state.bgdt[g].free_blocks_count -= 1;
        state.sb_free_blocks = state.sb_free_blocks.saturating_sub(1);
        if !unsafe { write_bgdt_entry(state, g) } { return 0; }
        if !unsafe { write_superblock_free_counts(state) } { return 0; }

        return group_bit_to_block(state, g, bit);
    }
    0 // ENOSPC
}

/// Allocate a block and fill it with zeros on disk. Returns 0 on failure.
unsafe fn alloc_zeroed_block(state: &mut Ext2State, pref_group: usize) -> u32 {
    let block_no = unsafe { ext2_alloc_block(state, pref_group) };
    if block_no == 0 { return 0; }
    unsafe { (&mut *(&raw mut SCRATCH)).fill(0); }
    if !unsafe { write_block_from_scratch(state, block_no) } { return 0; }
    block_no
}

/// Free a previously allocated block (clear its bitmap bit, bump free counts).
unsafe fn ext2_free_block(state: &mut Ext2State, block_no: u32) -> bool {
    if block_no == 0 { return true; } // no-op
    let (g, bit) = block_to_group_bit(state, block_no);
    if g >= state.groups_count as usize { return false; }

    let bitmap_block = state.bgdt[g].block_bitmap;
    if !unsafe { read_block_into_scratch(state, bitmap_block) } { return false; }
    let byte_idx = (bit / 8) as usize;
    let scratch = &raw mut SCRATCH;
    unsafe { (&mut *scratch)[byte_idx] &= !(1u8 << (bit % 8)); }
    if !unsafe { write_block_from_scratch(state, bitmap_block) } { return false; }

    state.bgdt[g].free_blocks_count += 1;
    state.sb_free_blocks += 1;
    let bgdt_ok = unsafe { write_bgdt_entry(state, g) };
    let sb_ok   = unsafe { write_superblock_free_counts(state) };
    bgdt_ok && sb_ok
}

/// Allocate one free inode (1-based number), preferring `pref_group` for
/// locality. Bumps `used_dirs_count` when `is_dir` is set (ext2 tracks
/// directory counts per group; e2fsck flags a mismatch as corruption).
/// Returns 0 on ENOSPC. Does not write the inode's on-disk record — callers
/// must fill it in themselves.
unsafe fn ext2_alloc_inode(state: &mut Ext2State, pref_group: usize, is_dir: bool) -> u32 {
    let groups = state.groups_count as usize;
    let order = core::iter::once(pref_group).chain(0..groups);
    for g in order {
        if g >= groups || state.bgdt[g].free_inodes_count == 0 { continue; }
        let bitmap_block = state.bgdt[g].inode_bitmap;
        if !unsafe { read_block_into_scratch(state, bitmap_block) } { continue; }

        let mut found_bit: Option<u32> = None;
        {
            let scratch = &raw mut SCRATCH;
            for bit in 0..state.inodes_per_group {
                let byte_idx = (bit / 8) as usize;
                if byte_idx >= state.block_size as usize { break; }
                let mask = 1u8 << (bit % 8);
                if unsafe { (&*scratch)[byte_idx] } & mask == 0 {
                    unsafe { (&mut *scratch)[byte_idx] |= mask; }
                    found_bit = Some(bit);
                    break;
                }
            }
        }

        let Some(bit) = found_bit else { continue };
        if !unsafe { write_block_from_scratch(state, bitmap_block) } { return 0; }

        state.bgdt[g].free_inodes_count -= 1;
        state.sb_free_inodes = state.sb_free_inodes.saturating_sub(1);
        if is_dir { state.bgdt[g].used_dirs_count += 1; }
        if !unsafe { write_bgdt_entry(state, g) } { return 0; }
        if !unsafe { write_superblock_free_counts(state) } { return 0; }

        // 1-based global inode number: group*inodes_per_group + local_idx + 1.
        return g as u32 * state.inodes_per_group + bit + 1;
    }
    0 // ENOSPC
}

/// Free a previously allocated inode: clear its bitmap bit and bump the free
/// counts. The on-disk record is the caller's business.
unsafe fn ext2_free_inode(state: &mut Ext2State, ino: u32, is_dir: bool) -> bool {
    if ino == 0 { return true; }
    let (g, bit) = inode_to_group_bit(state, ino);
    if g >= state.groups_count as usize { return false; }

    let bitmap_block = state.bgdt[g].inode_bitmap;
    if !unsafe { read_block_into_scratch(state, bitmap_block) } { return false; }
    let byte_idx = (bit / 8) as usize;
    let scratch = &raw mut SCRATCH;
    unsafe { (&mut *scratch)[byte_idx] &= !(1u8 << (bit % 8)); }
    if !unsafe { write_block_from_scratch(state, bitmap_block) } { return false; }

    state.bgdt[g].free_inodes_count += 1;
    state.sb_free_inodes += 1;
    if is_dir { state.bgdt[g].used_dirs_count = state.bgdt[g].used_dirs_count.saturating_sub(1); }
    let bgdt_ok = unsafe { write_bgdt_entry(state, g) };
    let sb_ok   = unsafe { write_superblock_free_counts(state) };
    bgdt_ok && sb_ok
}

// ── Inodes ──────────────────────────────────────────────────────────────────

/// Compute (block_no, byte_in_block) for inode `ino`'s on-disk record.
fn inode_location(state: &Ext2State, ino: u32) -> Option<(u32, usize)> {
    if ino == 0 { return None; }
    let (group, local_idx) = inode_to_group_bit(state, ino);
    if group >= state.groups_count as usize { return None; }
    let byte_offset = local_idx * state.inode_size;
    Some((
        state.bgdt[group].inode_table + byte_offset / state.block_size,
        (byte_offset % state.block_size) as usize,
    ))
}

/// Read inode `ino` (1-based) into `out`.  Returns false on I/O error.
unsafe fn read_inode(state: &Ext2State, ino: u32, out: &mut Inode) -> bool {
    let Some((blk, base)) = inode_location(state, ino) else { return false };
    if !unsafe { read_block_into_scratch(state, blk) } { return false; }
    unsafe {
        out.mode        = scratch_u16(base);
        out.uid         = scratch_u16(base + 2);
        out.size_lo     = scratch_u32(base + 4);
        out.atime       = scratch_u32(base + 8);
        out.ctime       = scratch_u32(base + 12);
        out.mtime       = scratch_u32(base + 16);
        out.dtime       = scratch_u32(base + 20);
        out.gid         = scratch_u16(base + 24);
        out.links_count = scratch_u16(base + 26);
        out.blocks_512  = scratch_u32(base + 28);
        out.flags       = scratch_u32(base + 32);
        for i in 0..15 { out.block[i] = scratch_u32(base + 40 + i * 4); }
        out.size_hi     = scratch_u32(base + 108);
    }
    true
}

/// Write the fields `read_inode` loads back to disk, leaving the rest of the
/// record (generation, ACL, …) untouched.
unsafe fn write_inode(state: &Ext2State, ino: u32, inode: &Inode) -> bool {
    let Some((blk, base)) = inode_location(state, ino) else { return false };
    if !unsafe { read_block_into_scratch(state, blk) } { return false; }
    {
        let s = unsafe { &mut *(&raw mut SCRATCH) };
        let mut put = |off: usize, bytes: &[u8]| {
            s[base + off..base + off + bytes.len()].copy_from_slice(bytes);
        };
        put(0,   &inode.mode.to_le_bytes());
        put(2,   &inode.uid.to_le_bytes());
        put(4,   &inode.size_lo.to_le_bytes());
        put(8,   &inode.atime.to_le_bytes());
        put(12,  &inode.ctime.to_le_bytes());
        put(16,  &inode.mtime.to_le_bytes());
        put(20,  &inode.dtime.to_le_bytes());
        put(24,  &inode.gid.to_le_bytes());
        put(26,  &inode.links_count.to_le_bytes());
        put(28,  &inode.blocks_512.to_le_bytes());
        put(32,  &inode.flags.to_le_bytes());
        for i in 0..15 { put(40 + i * 4, &inode.block[i].to_le_bytes()); }
        put(108, &inode.size_hi.to_le_bytes());
    }
    unsafe { write_block_from_scratch(state, blk) }
}

/// Zero a freshly allocated inode's whole record, then store `inode` in it.
/// Stale bytes from a previous owner must not leak into the new file.
unsafe fn init_inode(state: &Ext2State, ino: u32, inode: &Inode) -> bool {
    let Some((blk, base)) = inode_location(state, ino) else { return false };
    if !unsafe { read_block_into_scratch(state, blk) } { return false; }
    unsafe { (&mut *(&raw mut SCRATCH))[base..base + state.inode_size as usize].fill(0); }
    if !unsafe { write_block_from_scratch(state, blk) } { return false; }
    unsafe { write_inode(state, ino, inode) }
}

/// Unix time in seconds. The RTC is read once; after that the timer advances
/// it, because CMOS reads are far too slow to do on every write.
fn now() -> u32 {
    static mut BOOT_TIME: u32 = 0;
    let up = (unsafe { crate::kernel::timer::get_ticks() } / 100) as u32;
    unsafe {
        if BOOT_TIME == 0 {
            BOOT_TIME = (crate::kernel::rtc::unix_time() as u32).saturating_sub(up).max(1);
        }
        BOOT_TIME + up
    }
}

// ── Block mapping ───────────────────────────────────────────────────────────
//
// inode.block[0..12] point at data; block[12] is a block of pointers, and
// block[13] a block of pointers to blocks of pointers. Triple-indirect
// (block[14]) is not supported: without it a file tops out at 64 MB with
// 1 KB blocks and 4 GB with 4 KB blocks.

/// Find the disk block holding file block `idx`.
///
/// Returns `(block, fresh)`; block 0 means a hole. With `alloc`, holes are
/// filled and `fresh` is true when the *data* block was just allocated — its
/// old contents are garbage and the caller must write all of it.
///
/// On success or failure `inode` may have new pointers in it, so a caller
/// passing `alloc` must always write the inode back.
unsafe fn bmap(
    state: &mut Ext2State, group: usize, inode: &mut Inode, idx: u32, alloc: bool,
) -> Result<(u32, bool), i64> {
    let ptrs = state.block_size / 4;
    let spb  = state.sects_per_block;

    if idx < 12 {
        let blk = inode.block[idx as usize];
        if blk != 0 || !alloc { return Ok((blk, false)); }
        let blk = unsafe { ext2_alloc_block(state, group) };
        if blk == 0 { return Err(ENOSPC); }
        inode.block[idx as usize] = blk;
        inode.blocks_512 += spb;
        return Ok((blk, true));
    }

    let rel = idx - 12;
    let (root, path, depth) = if rel < ptrs {
        (12, [rel, 0], 1)
    } else if ((rel - ptrs) as u64) < ptrs as u64 * ptrs as u64 {
        (13, [(rel - ptrs) / ptrs, (rel - ptrs) % ptrs], 2)
    } else {
        return Err(EFBIG);
    };

    let mut blk = inode.block[root];
    if blk == 0 {
        if !alloc { return Ok((0, false)); }
        blk = unsafe { alloc_zeroed_block(state, group) };
        if blk == 0 { return Err(ENOSPC); }
        inode.block[root] = blk;
        inode.blocks_512 += spb;
    }

    let mut fresh = false;
    for level in 0..depth {
        let off = path[level] as usize * 4;
        if !unsafe { read_block_into_scratch(state, blk) } { return Err(EIO); }
        let mut next = unsafe { scratch_u32(off) };
        if next == 0 {
            if !alloc { return Ok((0, false)); }
            let is_data = level + 1 == depth;
            next = unsafe {
                if is_data { ext2_alloc_block(state, group) } else { alloc_zeroed_block(state, group) }
            };
            if next == 0 { return Err(ENOSPC); }
            // The allocator used SCRATCH, so load the pointer block again.
            if !unsafe { read_block_into_scratch(state, blk) } { return Err(EIO); }
            unsafe { (&mut *(&raw mut SCRATCH))[off..off + 4].copy_from_slice(&next.to_le_bytes()); }
            if !unsafe { write_block_from_scratch(state, blk) } { return Err(EIO); }
            inode.blocks_512 += spb;
            fresh = is_data;
        }
        blk = next;
    }
    Ok((blk, fresh))
}

/// Free the part of a pointer tree that maps file blocks `>= keep`.
///
/// `blk` is a pointer block `depth` levels above the data, whose first entry
/// maps file block `base`. Returns true if `blk` itself was freed. `freed`
/// counts every block released.
unsafe fn free_tree(
    state: &mut Ext2State, blk: u32, depth: u32, base: u64, keep: u64, freed: &mut u32,
) -> bool {
    let ptrs = (state.block_size / 4) as u64;
    let span = if depth == 1 { 1 } else { ptrs };
    let whole = base >= keep;

    for i in 0..ptrs {
        let child_base = base + i * span;
        if child_base + span <= keep { continue; }
        // Freeing the previous child used SCRATCH; the block cache makes
        // reading this one back cheap.
        if !unsafe { read_block_into_scratch(state, blk) } { return false; }
        let child = unsafe { scratch_u32(i as usize * 4) };
        if child == 0 { continue; }

        let gone = if depth == 1 {
            unsafe { ext2_free_block(state, child); }
            *freed += 1;
            true
        } else {
            unsafe { free_tree(state, child, depth - 1, child_base, keep, freed) }
        };
        // Only a surviving pointer block needs its entries cleared.
        if gone && !whole && unsafe { read_block_into_scratch(state, blk) } {
            unsafe { (&mut *(&raw mut SCRATCH))[i as usize * 4..i as usize * 4 + 4].fill(0); }
            unsafe { write_block_from_scratch(state, blk); }
        }
    }

    if whole {
        unsafe { ext2_free_block(state, blk); }
        *freed += 1;
    }
    whole
}

/// Free all blocks of `inode` that map file blocks `>= keep`, updating its
/// pointers and block count in memory. The caller writes the inode back.
unsafe fn free_blocks_from(state: &mut Ext2State, inode: &mut Inode, keep: u32) {
    let ptrs = state.block_size / 4;
    let mut freed = 0u32;
    for bi in keep.min(12) as usize..12 {
        if inode.block[bi] != 0 {
            unsafe { ext2_free_block(state, inode.block[bi]); }
            inode.block[bi] = 0;
            freed += 1;
        }
    }
    for (slot, depth, base) in [(12usize, 1u32, 12u64), (13, 2, 12 + ptrs as u64)] {
        if inode.block[slot] != 0
            && unsafe { free_tree(state, inode.block[slot], depth, base, keep as u64, &mut freed) }
        {
            inode.block[slot] = 0;
        }
    }
    inode.blocks_512 = inode.blocks_512.saturating_sub(freed * state.sects_per_block);
}

/// Set a file's length. Shrinking frees blocks past the end; growing leaves a
/// hole, which reads back as zeros.
unsafe fn resize_inode(state: &mut Ext2State, ino: u32, inode: &mut Inode, new_len: u32) -> i64 {
    let block_size = state.block_size;
    let shrinking  = new_len < inode.size_lo;
    let mut old    = *inode;

    if shrinking && new_len % block_size != 0 {
        // Clear the tail of the last kept block, so growing the file again
        // cannot bring the cut-off data back.
        let group = inode_to_group_bit(state, ino).0;
        match unsafe { bmap(state, group, inode, new_len / block_size, false) } {
            Ok((blk, _)) if blk != 0 => {
                if !unsafe { read_block_into_scratch(state, blk) } { return EIO; }
                unsafe {
                    (&mut *(&raw mut SCRATCH))[(new_len % block_size) as usize..block_size as usize].fill(0);
                    if !write_block_from_scratch(state, blk) { return EIO; }
                }
            }
            Ok(_)  => {}
            Err(e) => return e,
        }
    }

    inode.size_lo = new_len;
    inode.mtime   = now();
    inode.ctime   = inode.mtime;

    if shrinking && new_len == 0 {
        // Detach the blocks on disk before freeing them: if power fails in
        // between, blocks leak instead of being shared by two files.
        inode.block      = [0; 15];
        inode.blocks_512 = 0;
        if !unsafe { write_inode(state, ino, inode) } { return EIO; }
        unsafe { free_blocks_from(state, &mut old, 0); }
        return 0;
    }
    if shrinking {
        unsafe { free_blocks_from(state, inode, new_len.div_ceil(block_size)); }
    }
    if unsafe { write_inode(state, ino, inode) } { 0 } else { EIO }
}

/// Release an inode with no links left: its blocks, then the inode itself.
unsafe fn destroy_inode(state: &mut Ext2State, ino: u32, inode: &mut Inode) {
    let is_dir = inode.is_dir();
    // A short symlink keeps its target text in block[], not block numbers.
    if inode.is_file() || is_dir || inode.blocks_512 != 0 {
        unsafe { free_blocks_from(state, inode, 0); }
    }
    let mut dead = Inode::zero();
    dead.dtime = now();
    unsafe { init_inode(state, ino, &dead); }
    unsafe { ext2_free_inode(state, ino, is_dir); }
}

fn is_open(state: &Ext2State, ino: u32) -> bool {
    state.fds.iter().any(|f| f.refs > 0 && f.inode_no == ino)
}

/// Drop one link to a file. The storage goes away with the last link, or when
/// the last fd closes if the file is still open.
unsafe fn drop_link(state: &mut Ext2State, ino: u32, inode: &mut Inode) {
    inode.links_count = inode.links_count.saturating_sub(1);
    inode.ctime = now();
    if inode.links_count == 0 && !is_open(state, ino) {
        unsafe { destroy_inode(state, ino, inode); }
    } else {
        unsafe { write_inode(state, ino, inode); }
    }
}

// ── Directories ─────────────────────────────────────────────────────────────

/// One directory entry as found in SCRATCH.
#[derive(Clone, Copy)]
struct DirEnt { pos: usize, ino: u32, reclen: usize, namlen: usize, ftype: u8 }

impl DirEnt {
    /// The entry's name, borrowed from SCRATCH: use it before the next block
    /// read or write.
    unsafe fn name(&self) -> &'static [u8] {
        unsafe { &(&*(&raw const SCRATCH))[self.pos + 8..self.pos + 8 + self.namlen] }
    }
}

/// Decode the entry at `pos` in SCRATCH, or `None` at the end of the block or
/// if the entry is corrupt.
unsafe fn dirent_at(state: &Ext2State, pos: usize) -> Option<DirEnt> {
    let block_size = state.block_size as usize;
    if pos + 8 > block_size { return None; }
    let e = unsafe {
        DirEnt {
            pos,
            ino:    scratch_u32(pos),
            reclen: scratch_u16(pos + 4) as usize,
            namlen: scratch_u8(pos + 6) as usize,
            ftype:  scratch_u8(pos + 7),
        }
    };
    if e.reclen < 8 || pos + e.reclen > block_size || 8 + e.namlen > e.reclen { return None; }
    Some(e)
}

/// Load block `bi` of a directory into SCRATCH and return its block number.
/// `Ok(0)` is a hole.
unsafe fn load_dir_block(state: &mut Ext2State, dir: &mut Inode, bi: u32) -> Result<u32, i64> {
    let (blk, _) = unsafe { bmap(state, 0, dir, bi, false) }?;
    if blk != 0 && !unsafe { read_block_into_scratch(state, blk) } { return Err(EIO); }
    Ok(blk)
}

/// Call `f` for every live entry of directory `dir_ino`, with the number of
/// the block it is in, until `f` returns `Some`.
unsafe fn dir_find<T>(
    state: &mut Ext2State, dir_ino: u32, mut f: impl FnMut(u32, DirEnt) -> Option<T>,
) -> Result<Option<T>, i64> {
    let mut dir = Inode::zero();
    if !unsafe { read_inode(state, dir_ino, &mut dir) } { return Err(EIO); }
    if !dir.is_dir() { return Err(ENOTDIR); }
    for bi in 0..dir.size_lo / state.block_size {
        let blk = unsafe { load_dir_block(state, &mut dir, bi) }?;
        if blk == 0 { continue; }
        let mut pos = 0;
        while let Some(e) = unsafe { dirent_at(state, pos) } {
            if e.ino != 0 {
                if let Some(r) = f(blk, e) { return Ok(Some(r)); }
            }
            pos += e.reclen;
        }
    }
    Ok(None)
}

/// Search directory `dir_ino` for `name`. Returns its inode number, 0 if absent.
unsafe fn dir_lookup(state: &mut Ext2State, dir_ino: u32, name: &[u8]) -> u32 {
    unsafe { dir_find(state, dir_ino, |_, e| (e.name() == name).then_some(e.ino)) }
        .ok().flatten().unwrap_or(0)
}

/// True if directory `dir_ino` has no entries besides `.` and `..`.
unsafe fn dir_is_empty(state: &mut Ext2State, dir_ino: u32) -> bool {
    matches!(
        unsafe {
            dir_find(state, dir_ino, |_, e| {
                (e.name() != b"." && e.name() != b"..").then_some(())
            })
        },
        Ok(None)
    )
}

/// Resolve a path to an inode number. Returns 0 if any component is missing.
unsafe fn lookup_path(state: &mut Ext2State, path: &[u8]) -> u32 {
    let mut cur = ROOT_INO;
    for component in path.split(|&b| b == b'/') {
        if component.is_empty() { continue; }
        cur = unsafe { dir_lookup(state, cur, component) };
        if cur == 0 { return 0; }
    }
    cur
}

/// Resolve the parent directory inode and final component of `path` (already
/// stripped of the `/ext2` prefix). `None` if the parent doesn't exist, or
/// the last component is not a name that can be created or removed.
unsafe fn resolve_parent<'a>(state: &mut Ext2State, path: &'a [u8]) -> Option<(u32, &'a [u8])> {
    let end  = path.iter().rposition(|&b| b != b'/')? + 1; // None: root
    let path = &path[..end];
    let (parent, name) = match path.iter().rposition(|&b| b == b'/') {
        Some(i) => (&path[..i], &path[i + 1..]),
        None    => (&path[..0], path),
    };
    if name.len() > 255 || name == b"." || name == b".." { return None; }
    let parent_ino = unsafe { lookup_path(state, parent) };
    if parent_ino == 0 { return None; }
    Some((parent_ino, name))
}

/// Round a directory-entry size up to the ext2-required 4-byte alignment.
fn dirent_align4(n: usize) -> usize { (n + 3) & !3 }

/// Write a directory entry header+name at byte `pos` of the (already
/// loaded) SCRATCH buffer.
unsafe fn write_dir_entry_at(pos: usize, ino: u32, rec_len: u16, name: &[u8], file_type: u8) {
    let s = unsafe { &mut *(&raw mut SCRATCH) };
    s[pos..pos+4].copy_from_slice(&ino.to_le_bytes());
    s[pos+4..pos+6].copy_from_slice(&rec_len.to_le_bytes());
    s[pos+6] = name.len() as u8;
    s[pos+7] = file_type;
    s[pos+8..pos+8+name.len()].copy_from_slice(name);
}

/// Insert `(name -> new_ino)` into directory `dir_ino`: reuse a deleted slot,
/// split an entry with slack, or grow the directory by a block.
unsafe fn dir_insert_entry(
    state: &mut Ext2State, dir_ino: u32, name: &[u8], new_ino: u32, file_type: u8,
) -> i64 {
    let needed = dirent_align4(8 + name.len());
    let block_size = state.block_size as usize;

    let mut dir = Inode::zero();
    if !unsafe { read_inode(state, dir_ino, &mut dir) } { return EIO; }
    if !dir.is_dir() { return ENOTDIR; }

    // Linux may have given a large directory a hash index. We don't maintain
    // it, so drop the flag: readers then fall back to a linear scan.
    if dir.flags & INDEX_FL != 0 {
        dir.flags &= !INDEX_FL;
        if !unsafe { write_inode(state, dir_ino, &dir) } { return EIO; }
    }

    let blocks = dir.size_lo / state.block_size;
    for bi in 0..blocks {
        let blk = match unsafe { load_dir_block(state, &mut dir, bi) } {
            Ok(0)  => continue,
            Ok(b)  => b,
            Err(e) => return e,
        };
        let mut pos = 0;
        while let Some(e) = unsafe { dirent_at(state, pos) } {
            let used = if e.ino == 0 { 0 } else { dirent_align4(8 + e.namlen) };
            if e.reclen >= used + needed {
                if used != 0 {
                    unsafe {
                        (&mut *(&raw mut SCRATCH))[pos + 4..pos + 6]
                            .copy_from_slice(&(used as u16).to_le_bytes());
                    }
                }
                unsafe {
                    write_dir_entry_at(pos + used, new_ino, (e.reclen - used) as u16, name, file_type);
                }
                return if unsafe { write_block_from_scratch(state, blk) } { 0 } else { EIO };
            }
            pos += e.reclen;
        }
    }

    let group = inode_to_group_bit(state, dir_ino).0;
    let mapped = unsafe { bmap(state, group, &mut dir, blocks, true) };
    let result = match mapped {
        Err(e) => e,
        Ok((blk, _)) => {
            unsafe { (&mut *(&raw mut SCRATCH)).fill(0); }
            unsafe { write_dir_entry_at(0, new_ino, block_size as u16, name, file_type); }
            if unsafe { write_block_from_scratch(state, blk) } {
                dir.size_lo += block_size as u32;
                0
            } else { EIO }
        }
    };
    if !unsafe { write_inode(state, dir_ino, &dir) } { return EIO; }
    result
}

/// Point the entry `name` in `dir_ino` at `ino`. With `ino == 0` this deletes
/// the entry, leaving a slot `dir_insert_entry` can reuse.
unsafe fn dir_set_entry(
    state: &mut Ext2State, dir_ino: u32, name: &[u8], ino: u32, file_type: u8,
) -> bool {
    // The matching block is still in SCRATCH when dir_find returns.
    let found = unsafe {
        dir_find(state, dir_ino, |blk, e| (e.name() == name).then_some((blk, e.pos)))
    };
    let Ok(Some((blk, pos))) = found else { return false };
    let s = unsafe { &mut *(&raw mut SCRATCH) };
    s[pos..pos + 4].copy_from_slice(&ino.to_le_bytes());
    if ino != 0 { s[pos + 7] = file_type; }
    unsafe { write_block_from_scratch(state, blk) }
}

/// Add `delta` to the link count of directory `ino`.
unsafe fn adjust_links(state: &Ext2State, ino: u32, delta: i32) {
    let mut inode = Inode::zero();
    if unsafe { read_inode(state, ino, &mut inode) } {
        inode.links_count = (inode.links_count as i32 + delta).max(0) as u16;
        unsafe { write_inode(state, ino, &inode); }
    }
}

// ── Mounting ────────────────────────────────────────────────────────────────

/// Try to mount the ext2 filesystem on ATA disk `disk`, starting at sector
/// `partition_lba` (0 = whole disk). Returns false, leaving the driver
/// unmounted, if there is no usable ext2 there.
pub unsafe fn init(disk: usize, partition_lba: u32) -> bool {
    let fail = |msg: &str| {
        unsafe { SERIAL_PORT.write_str("ext2: "); SERIAL_PORT.write_str(msg); SERIAL_PORT.write_str("\n"); }
        false
    };
    if !ata::is_present_at(disk) { return fail("no disk"); }

    // The superblock is 1024 bytes at byte offset 1024 from partition start.
    let mut sb = [0u8; 1024];
    for i in 0..2usize {
        let half: &mut [u8; 512] = (&mut sb[i * 512..(i + 1) * 512]).try_into().unwrap();
        if !unsafe { ata::read_sector(disk, partition_lba + 2 + i as u32, half) } {
            return fail("superblock read failed");
        }
    }
    let r16 = |o: usize| u16::from_le_bytes([sb[o], sb[o + 1]]);
    let r32 = |o: usize| u32::from_le_bytes([sb[o], sb[o + 1], sb[o + 2], sb[o + 3]]);

    if r16(56) != EXT2_MAGIC { return fail("no ext2 superblock"); }

    let blocks_count     = r32(4);
    let first_data_block = r32(20);
    let log_block_size   = r32(24);
    let blocks_per_group = r32(32);
    let inodes_per_group = r32(40);
    let rev_level        = r32(76);
    let (inode_size, incompat, ro_compat) =
        if rev_level >= 1 { (r16(88) as u32, r32(96), r32(100)) } else { (128, 0, 0) };

    // Refuse anything we would corrupt by writing to it, such as an ext4
    // filesystem's extents or a dirty ext3 journal.
    if incompat & !INCOMPAT_FILETYPE != 0
        || ro_compat & !(RO_COMPAT_SPARSE_SUPER | RO_COMPAT_LARGE_FILE) != 0
    {
        return fail("unsupported features (ext3/ext4?), not mounting");
    }
    if log_block_size > 2 { return fail("block size too large"); }
    let block_size = 1024u32 << log_block_size;

    // Each bitmap must fit in one block, and the group table in one block.
    if blocks_per_group == 0 || inodes_per_group == 0
        || blocks_per_group > block_size * 8 || inodes_per_group > block_size * 8
        || inode_size < 128 || inode_size > block_size
    {
        return fail("unsupported geometry");
    }
    let groups_count = (blocks_count - first_data_block).div_ceil(blocks_per_group);
    if groups_count as usize > MAX_GROUPS { return fail("filesystem too large"); }

    let state = unsafe { &mut *(&raw mut EXT2) };
    unsafe { *(&raw mut CACHE_TAGS) = [NO_BLOCK; CACHE_SLOTS]; }
    state.disk             = disk;
    state.lba_offset       = partition_lba;
    state.block_size       = block_size;
    state.sects_per_block  = block_size / 512;
    state.inodes_per_group = inodes_per_group;
    state.blocks_per_group = blocks_per_group;
    state.inode_size       = inode_size;
    state.first_data_block = first_data_block;
    state.groups_count     = groups_count;
    state.sb_free_blocks   = r32(12);
    state.sb_free_inodes   = r32(16);
    state.bgdt_block       = first_data_block + 1; // right after the superblock's block

    if !unsafe { read_block_into_scratch(state, state.bgdt_block) } {
        return fail("failed to read group table");
    }
    for g in 0..groups_count as usize {
        let base = g * 32;
        state.bgdt[g] = unsafe {
            BlockGroupDesc {
                block_bitmap:      scratch_u32(base),
                inode_bitmap:      scratch_u32(base + 4),
                inode_table:       scratch_u32(base + 8),
                free_blocks_count: scratch_u16(base + 12),
                free_inodes_count: scratch_u16(base + 14),
                used_dirs_count:   scratch_u16(base + 16),
            }
        };
    }
    state.ready = true;

    unsafe {
        SERIAL_PORT.write_str("ext2: mounted disk");
        SERIAL_PORT.write_decimal(disk as u32);
        SERIAL_PORT.write_str(" block_size=");
        SERIAL_PORT.write_decimal(block_size);
        SERIAL_PORT.write_str(" groups=");
        SERIAL_PORT.write_decimal(groups_count);
        SERIAL_PORT.write_str(" free_blocks=");
        SERIAL_PORT.write_decimal(state.sb_free_blocks);
        SERIAL_PORT.write_str(" free_inodes=");
        SERIAL_PORT.write_decimal(state.sb_free_inodes);
        SERIAL_PORT.write_str(" (rw)\n");
    }
    true
}

pub fn is_ready() -> bool { unsafe { EXT2.ready } }

/// The disk holding the mounted filesystem, if any.
pub fn mounted_disk() -> Option<usize> {
    unsafe { if EXT2.ready { Some(EXT2.disk) } else { None } }
}

/// The driver state, or `None` when nothing is mounted. Single core, and
/// neither syscalls nor the GUI loop are preempted by a task, so there is
/// never a second user.
unsafe fn mounted() -> Option<&'static mut Ext2State> {
    let state = unsafe { &mut *(&raw mut EXT2) };
    state.ready.then_some(state)
}

// ── Open files ──────────────────────────────────────────────────────────────

/// Index into `fds` for an open raw fd.
fn slot_of(state: &Ext2State, fd: i32) -> Option<usize> {
    let idx = fd.checked_sub(EXT2_FD_BASE).filter(|&i| i >= 0)? as usize;
    (idx < EXT2_FD_COUNT && state.fds[idx].refs > 0).then_some(idx)
}

/// Create a new regular file at `path`. Returns its inode number (> 0) or a
/// negative error.
unsafe fn create(state: &mut Ext2State, path: &[u8]) -> i64 {
    let Some((parent, name)) = (unsafe { resolve_parent(state, path) }) else { return ENOENT };
    let group = inode_to_group_bit(state, parent).0;
    let ino = unsafe { ext2_alloc_inode(state, group, false) };
    if ino == 0 { return ENOSPC; }

    let mut inode = Inode::new(S_IFREG | 0o644, 1);
    let mut r = if unsafe { init_inode(state, ino, &inode) } { 0 } else { EIO };
    if r == 0 { r = unsafe { dir_insert_entry(state, parent, name, ino, FT_REG) }; }
    if r < 0 {
        unsafe { destroy_inode(state, ino, &mut inode); }
        return r;
    }
    ino as i64
}

/// Open the file at `path`. Returns a raw ext2 FD (≥80), or a negative error.
/// Supports `O_CREAT`, `O_TRUNC` and `O_APPEND`.
pub unsafe fn open(path: &[u8], flags: u32) -> i64 {
    let Some(state) = (unsafe { mounted() }) else { return ENOENT };
    let path = strip_ext2_prefix(path);

    // Find a slot first, so a full table cannot create or truncate a file.
    let Some(slot) = state.fds.iter().position(|f| f.refs == 0) else { return EMFILE };

    let mut ino = unsafe { lookup_path(state, path) };
    if ino == 0 {
        if flags & O_CREAT == 0 { return ENOENT; }
        let created = unsafe { create(state, path) };
        if created < 0 { return created; }
        ino = created as u32;
    }

    let mut inode = Inode::zero();
    if !unsafe { read_inode(state, ino, &mut inode) } { return EIO; }
    if !inode.is_file() { return EISDIR; }

    if flags & O_TRUNC != 0 && inode.size_lo != 0 {
        let r = unsafe { resize_inode(state, ino, &mut inode, 0) };
        if r < 0 { return r; }
    }

    state.fds[slot] = Ext2Fd {
        refs:     1,
        inode_no: ino,
        offset:   0,
        writable: flags & (O_WRONLY | O_RDWR) != 0,
        append:   flags & O_APPEND != 0,
    };
    (EXT2_FD_BASE + slot as i32) as i64
}

/// Count another reference to an open fd, for `dup` and `fork`. The copies
/// share one file offset, as POSIX requires.
pub unsafe fn addref(fd: i32) {
    let state = unsafe { &mut *(&raw mut EXT2) };
    if let Some(idx) = slot_of(state, fd) { state.fds[idx].refs += 1; }
}

/// Drop a reference to an open fd, closing it when the last one goes.
pub unsafe fn close(fd: i32) -> i64 {
    let state = unsafe { &mut *(&raw mut EXT2) };
    let Some(idx) = slot_of(state, fd) else { return EBADF };
    state.fds[idx].refs -= 1;
    let ino = state.fds[idx].inode_no;
    if !is_open(state, ino) {
        // Deleted while open: this was the last user, so free it now.
        let mut inode = Inode::zero();
        if unsafe { read_inode(state, ino, &mut inode) } && inode.links_count == 0 {
            unsafe { destroy_inode(state, ino, &mut inode); }
        }
    }
    0
}

/// Read up to `buf.len()` bytes from an open ext2 FD.  Returns bytes read.
pub unsafe fn read_fd(fd: i32, buf: &mut [u8]) -> i64 {
    let state = unsafe { &mut *(&raw mut EXT2) };
    let Some(idx) = slot_of(state, fd) else { return EBADF };
    let Ext2Fd { inode_no, offset, .. } = state.fds[idx];
    let mut inode = Inode::zero();
    if !unsafe { read_inode(state, inode_no, &mut inode) } { return EIO; }

    let to_read    = buf.len().min(inode.size_lo.saturating_sub(offset) as usize);
    let block_size = state.block_size as usize;
    let mut done   = 0usize;
    while done < to_read {
        let pos = offset as usize + done;
        let at  = pos % block_size;
        let n   = (block_size - at).min(to_read - done);
        let blk = match unsafe { bmap(state, 0, &mut inode, (pos / block_size) as u32, false) } {
            Ok((b, _)) => b,
            Err(e)     => return if done > 0 { break } else { e },
        };
        if blk == 0 {
            buf[done..done + n].fill(0); // hole
        } else {
            if !unsafe { read_block_into_scratch(state, blk) } {
                if done == 0 { return EIO; }
                break;
            }
            buf[done..done + n].copy_from_slice(unsafe { &(&*(&raw const SCRATCH))[at..at + n] });
        }
        done += n;
    }
    state.fds[idx].offset += done as u32;
    done as i64
}

/// Write `buf` to an open ext2 FD at its offset (or at the end, with
/// `O_APPEND`). Returns bytes written; short only if the disk fills up.
pub unsafe fn write_fd(fd: i32, buf: &[u8]) -> i64 {
    let state = unsafe { &mut *(&raw mut EXT2) };
    let Some(idx) = slot_of(state, fd) else { return EBADF };
    let Ext2Fd { inode_no, mut offset, writable, append, .. } = state.fds[idx];
    if !writable { return EACCES; }
    if buf.is_empty() { return 0; }

    let mut inode = Inode::zero();
    if !unsafe { read_inode(state, inode_no, &mut inode) } { return EIO; }
    if append { offset = inode.size_lo; }
    if offset as u64 + buf.len() as u64 > u32::MAX as u64 { return EFBIG; }

    let group      = inode_to_group_bit(state, inode_no).0;
    let block_size = state.block_size as usize;
    let mut done   = 0usize;
    let mut err    = 0i64;
    while done < buf.len() {
        let pos = offset as usize + done;
        let at  = pos % block_size;
        let n   = (block_size - at).min(buf.len() - done);
        let (blk, fresh) = match unsafe { bmap(state, group, &mut inode, (pos / block_size) as u32, true) } {
            Ok(b)  => b,
            Err(e) => { err = e; break; }
        };
        if fresh {
            unsafe { (&mut *(&raw mut SCRATCH)).fill(0); }
        } else if n < block_size && !unsafe { read_block_into_scratch(state, blk) } {
            err = EIO;
            break;
        }
        unsafe { (&mut *(&raw mut SCRATCH))[at..at + n].copy_from_slice(&buf[done..done + n]); }
        if !unsafe { write_block_from_scratch(state, blk) } { err = EIO; break; }
        done += n;
    }

    let end = offset + done as u32;
    inode.size_lo = inode.size_lo.max(end);
    if done > 0 {
        inode.mtime = now();
        inode.ctime = inode.mtime;
    }
    // Even a failed write may have attached blocks, so always store the inode.
    if !unsafe { write_inode(state, inode_no, &inode) } { return EIO; }
    state.fds[idx].offset = end;
    if done == 0 { err } else { done as i64 }
}

/// Move an open fd's offset. `whence`: 0 = SET, 1 = CUR, 2 = END.
pub unsafe fn seek(fd: i32, delta: i64, whence: u32) -> i64 {
    let state = unsafe { &mut *(&raw mut EXT2) };
    let Some(idx) = slot_of(state, fd) else { return EBADF };
    let base = match whence {
        0 => 0,
        1 => state.fds[idx].offset as i64,
        2 => {
            let mut inode = Inode::zero();
            if !unsafe { read_inode(state, state.fds[idx].inode_no, &mut inode) } { return EIO; }
            inode.size_lo as i64
        }
        _ => return EINVAL,
    };
    match base.checked_add(delta) {
        Some(pos) if (0..=u32::MAX as i64).contains(&pos) => {
            state.fds[idx].offset = pos as u32;
            pos
        }
        _ => EINVAL,
    }
}

/// Set the length of an open ext2 file.
pub unsafe fn truncate(fd: i32, length: u64) -> i64 {
    let state = unsafe { &mut *(&raw mut EXT2) };
    let Some(idx) = slot_of(state, fd) else { return EBADF };
    if !state.fds[idx].writable { return EACCES; }
    if length > u32::MAX as u64 { return EFBIG; }
    let ino = state.fds[idx].inode_no;
    let mut inode = Inode::zero();
    if !unsafe { read_inode(state, ino, &mut inode) } { return EIO; }
    unsafe { resize_inode(state, ino, &mut inode, length as u32) }
}

// ── Metadata ────────────────────────────────────────────────────────────────

/// What `stat` needs to know about a file.
pub struct Stat {
    pub ino:    u32,
    pub mode:   u16,
    pub uid:    u16,
    pub gid:    u16,
    pub links:  u16,
    pub size:   u32,
    pub blocks: u32, // 512-byte units
    pub atime:  u32,
    pub mtime:  u32,
    pub ctime:  u32,
}

unsafe fn stat_inode(state: &Ext2State, ino: u32) -> Option<Stat> {
    let mut i = Inode::zero();
    if !unsafe { read_inode(state, ino, &mut i) } { return None; }
    Some(Stat {
        ino, mode: i.mode, uid: i.uid, gid: i.gid, links: i.links_count,
        size: i.size_lo, blocks: i.blocks_512, atime: i.atime, mtime: i.mtime, ctime: i.ctime,
    })
}

pub unsafe fn stat(path: &[u8]) -> Option<Stat> {
    let state = unsafe { mounted() }?;
    let ino = unsafe { lookup_path(state, strip_ext2_prefix(path)) };
    unsafe { stat_inode(state, ino) }
}

pub unsafe fn fstat(fd: i32) -> Option<Stat> {
    let state = unsafe { mounted() }?;
    let idx = slot_of(state, fd)?;
    unsafe { stat_inode(state, state.fds[idx].inode_no) }
}

/// Check whether `path` is a directory.
pub unsafe fn is_dir(path: &[u8]) -> bool {
    unsafe { stat(path) }.is_some_and(|s| s.mode & 0xF000 == S_IFDIR)
}

/// Apply `f` to the inode at `path` and write it back.
unsafe fn edit_inode(path: &[u8], f: impl FnOnce(&mut Inode)) -> i64 {
    let Some(state) = (unsafe { mounted() }) else { return ENOENT };
    let ino = unsafe { lookup_path(state, strip_ext2_prefix(path)) };
    if ino == 0 { return ENOENT; }
    let mut inode = Inode::zero();
    if !unsafe { read_inode(state, ino, &mut inode) } { return EIO; }
    f(&mut inode);
    inode.ctime = now();
    if unsafe { write_inode(state, ino, &inode) } { 0 } else { EIO }
}

/// Change permission bits, keeping the file type.
pub unsafe fn chmod(path: &[u8], mode: u16) -> i64 {
    unsafe { edit_inode(path, |i| i.mode = (i.mode & 0xF000) | (mode & 0o7777)) }
}

pub unsafe fn chown(path: &[u8], uid: u32, gid: u32) -> i64 {
    unsafe { edit_inode(path, |i| { i.uid = uid as u16; i.gid = gid as u16; }) }
}

// ── Directory operations ────────────────────────────────────────────────────

/// List directory entries at `path` into `out` as `<name>\n` lines.
/// Directories are suffixed with `/`. Entries that don't fit are left out.
/// Returns bytes written.
pub unsafe fn list_dir_raw(path: &[u8], out: &mut [u8]) -> i64 {
    let Some(state) = (unsafe { mounted() }) else { return ENOENT };
    let ino = unsafe { lookup_path(state, strip_ext2_prefix(path)) };
    if ino == 0 { return ENOENT; }

    let mut written = 0usize;
    let r = unsafe {
        dir_find(state, ino, |_, e| {
            let name = e.name();
            if name == b"." || name == b".." { return None; }
            let slash = (e.ftype == FT_DIR) as usize;
            let end = written + name.len() + slash + 1;
            if end > out.len() { return Some(()); }
            out[written..written + name.len()].copy_from_slice(name);
            if slash == 1 { out[end - 2] = b'/'; }
            out[end - 1] = b'\n';
            written = end;
            None
        })
    };
    match r { Ok(_) => written as i64, Err(e) => e }
}

/// Create a directory at `path`. Returns 0 on success, or a negative error.
pub unsafe fn mkdir(path: &[u8]) -> i64 {
    let Some(state) = (unsafe { mounted() }) else { return ENOENT };
    let path = strip_ext2_prefix(path);
    let Some((parent, name)) = (unsafe { resolve_parent(state, path) }) else { return ENOENT };
    if unsafe { dir_lookup(state, parent, name) } != 0 { return EEXIST; }

    let group = inode_to_group_bit(state, parent).0;
    let ino = unsafe { ext2_alloc_inode(state, group, true) };
    if ino == 0 { return ENOSPC; }
    let blk = unsafe { ext2_alloc_block(state, group) };
    if blk == 0 {
        unsafe { ext2_free_inode(state, ino, true); }
        return ENOSPC;
    }

    // `..` spans the rest of the block; the first insert splits it.
    unsafe {
        (&mut *(&raw mut SCRATCH)).fill(0);
        write_dir_entry_at(0, ino, 12, b".", FT_DIR);
        write_dir_entry_at(12, parent, (state.block_size - 12) as u16, b"..", FT_DIR);
    }
    let mut inode = Inode::new(S_IFDIR | 0o755, 2);
    inode.size_lo    = state.block_size;
    inode.blocks_512 = state.sects_per_block;
    inode.block[0]   = blk;
    let stored = unsafe { write_block_from_scratch(state, blk) && init_inode(state, ino, &inode) };
    let mut r = if stored { 0 } else { EIO };
    if r == 0 { r = unsafe { dir_insert_entry(state, parent, name, ino, FT_DIR) }; }
    if r < 0 {
        unsafe { destroy_inode(state, ino, &mut inode); }
        return r;
    }
    unsafe { adjust_links(state, parent, 1); } // the new directory's `..`
    0
}

/// Remove a file, or an empty directory, at `path`. Serves both `unlink`
/// and `rmdir` (mirrors `fat::unlink`'s dual role).
pub unsafe fn unlink(path: &[u8]) -> i64 {
    let Some(state) = (unsafe { mounted() }) else { return ENOENT };
    let path = strip_ext2_prefix(path);
    let Some((parent, name)) = (unsafe { resolve_parent(state, path) }) else { return ENOENT };
    let ino = unsafe { dir_lookup(state, parent, name) };
    if ino == 0 { return ENOENT; }
    let mut inode = Inode::zero();
    if !unsafe { read_inode(state, ino, &mut inode) } { return EIO; }
    if inode.is_dir() && !unsafe { dir_is_empty(state, ino) } { return ENOTEMPTY; }

    // Remove the name first: after a crash an unreachable inode is harmless,
    // a name pointing at a reused one is not.
    if !unsafe { dir_set_entry(state, parent, name, 0, 0) } { return EIO; }
    if inode.is_dir() {
        unsafe { destroy_inode(state, ino, &mut inode); }
        unsafe { adjust_links(state, parent, -1); }
    } else {
        unsafe { drop_link(state, ino, &mut inode); }
    }
    0
}

/// Move `old_path` to `new_path`, replacing an existing file there.
pub unsafe fn rename(old_path: &[u8], new_path: &[u8]) -> i64 {
    let Some(state) = (unsafe { mounted() }) else { return ENOENT };
    let old = strip_ext2_prefix(old_path);
    let new = strip_ext2_prefix(new_path);

    let Some((old_parent, old_name)) = (unsafe { resolve_parent(state, old) }) else { return ENOENT };
    let ino = unsafe { dir_lookup(state, old_parent, old_name) };
    if ino == 0 { return ENOENT; }
    let Some((new_parent, new_name)) = (unsafe { resolve_parent(state, new) }) else { return ENOENT };

    let mut inode = Inode::zero();
    if !unsafe { read_inode(state, ino, &mut inode) } { return EIO; }
    let file_type = if inode.is_dir() { FT_DIR } else { FT_REG };

    if inode.is_dir() {
        // Moving a directory below itself would cut it off from the tree.
        let mut up = new_parent;
        while up != ROOT_INO {
            if up == ino { return EINVAL; }
            up = unsafe { dir_lookup(state, up, b"..") };
            if up == 0 { return EIO; }
        }
    }

    let target = unsafe { dir_lookup(state, new_parent, new_name) };
    if target == ino { return 0; }
    if target != 0 {
        let mut victim = Inode::zero();
        if !unsafe { read_inode(state, target, &mut victim) } { return EIO; }
        if victim.is_dir() || inode.is_dir() { return EEXIST; }
        // Repoint the existing entry, so the name always exists.
        if !unsafe { dir_set_entry(state, new_parent, new_name, ino, file_type) } { return EIO; }
        if !unsafe { dir_set_entry(state, old_parent, old_name, 0, 0) } { return EIO; }
        unsafe { drop_link(state, target, &mut victim); }
        return 0;
    }

    let r = unsafe { dir_insert_entry(state, new_parent, new_name, ino, file_type) };
    if r < 0 { return r; }
    if !unsafe { dir_set_entry(state, old_parent, old_name, 0, 0) } { return EIO; }

    if inode.is_dir() && old_parent != new_parent {
        unsafe { dir_set_entry(state, ino, b"..", new_parent, FT_DIR); }
        unsafe { adjust_links(state, old_parent, -1); }
        unsafe { adjust_links(state, new_parent, 1); }
    }
    0
}

// ── Path helpers ─────────────────────────────────────────────────────────────

/// Strip the `/ext2` prefix so we get a root-relative path.
fn strip_ext2_prefix(path: &[u8]) -> &[u8] {
    if path.starts_with(b"/ext2/") {
        &path[5..] // keep leading '/'
    } else if path == b"/ext2" {
        b"/"
    } else {
        path
    }
}
