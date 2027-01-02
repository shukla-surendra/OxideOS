//! Read/write ext2 filesystem driver for OxideOS.
//!
//! `init()` is told which ATA disk and partition offset to use. Block and
//! inode allocation is bitmap-based (one bitmap block per group). Changes are
//! gathered in the block cache and go to the disk at the end of every
//! operation (`commit`). The drive may still hold them in its own cache;
//! `sync` makes it store them.
//!
//! With a journal (ext3) that is so for the contents of files only. What the
//! filesystem itself needs is gathered in `TXN` for up to two seconds, and then
//! stored as a whole (`store`), so that a power cut does no harm.
//!
//! # Limitations
//! - 1024 / 2048 / 4096 byte blocks supported
//! - Direct, single- and double-indirect blocks (64 MB per file with 1 KB
//!   blocks, 4 GB with 4 KB); no triple-indirect
//! - No file locking
//! - Up to 1024 block groups (128 GB), each bitmap must fit in a single block
//! - Up to 256 simultaneously open files
//!
//! Functions here do not follow symbolic links: `rootfs::follow` turns a path
//! into one without any first.
//!
//! # Mount point
//! When a disk is present this is the root filesystem (see `fs::rootfs`); the
//! same tree is also visible at `/ext2/`.

extern crate alloc;
use alloc::{collections::BTreeMap, vec, vec::Vec};

use crate::kernel::ata;
use super::{journal::Journal, watch};
use crate::kernel::{page_cache, smp};
use crate::kernel::serial::SERIAL_PORT;
use crate::kernel::fs::{ENOENT, EEXIST, ENOSPC, EACCES, ENOTEMPTY, ENOTDIR, EFBIG, ETXTBSY,
                         EBADF, EINVAL, EISDIR, EMFILE, EIO,
                         O_CREAT, O_TRUNC, O_APPEND, O_WRONLY, O_RDWR};

// ── Constant limits ─────────────────────────────────────────────────────────
pub const EXT2_FD_BASE:  i32   = 80;
const     EXT2_FD_COUNT: usize = 2048;
pub const     MAX_GROUPS:    usize = 1024;
const     MAX_BLOCK:     usize = 4096; // max supported block size in bytes

// ── ext2 on-disk magic ──────────────────────────────────────────────────────
const EXT2_MAGIC: u16 = 0xEF53;

const EPERM:        i64 = -1;
const ENAMETOOLONG: i64 = -36;

const ROOT_INO: u32 = 2;

// Superblock feature flags this driver understands
const COMPAT_HAS_JOURNAL:     u32 = 0x4;
const INCOMPAT_FILETYPE:      u32 = 0x2;
/// The journal is in use: whoever mounts this next must look into it.
const INCOMPAT_RECOVER:       u32 = 0x4;
/// The group table is not in one piece, but in the groups that it describes. So there
/// is always room for more of it.
const INCOMPAT_META_BG:       u32 = 0x10;
const RO_COMPAT_SPARSE_SUPER: u32 = 0x1;
const RO_COMPAT_LARGE_FILE:   u32 = 0x2;

/// i_flags: directory has a hash index
const INDEX_FL: u32 = 0x1000;
/// i_flags: several places share the file, and whoever wants to change it gets
/// a copy (see `files::own`). Linux gives this flag no meaning.
const SHARED_FL: u32 = 0x2;

// Inode type bits in i_mode
const S_IFREG: u16 = 0x8000;
const S_IFDIR: u16 = 0x4000;
const S_IFLNK: u16 = 0xA000;
const S_IFIFO: u16 = 0x1000;

// Directory entry file_type byte
const FT_REG:  u8 = 1;
const FT_DIR:  u8 = 2;
const FT_FIFO: u8 = 5;
const FT_LNK:  u8 = 7;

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

// ── On-disk inode (128 bytes, revision 0 / revision 1 with 128-byte size) ──
#[derive(Clone, Copy)]
struct Inode {
    mode:        u16,
    uid:         u32,
    size_lo:     u32,
    atime:       u32,
    ctime:       u32,
    mtime:       u32,
    dtime:       u32,
    gid:         u32,
    links_count: u16,
    blocks_512:  u32,  // number of 512-byte blocks allocated
    flags:       u32,
    osd1:        u32,
    block:       [u32; 15], // 12 direct + 1 indirect + 1 double + 1 triple
    generation:  u32,
    file_acl:    u32,
    size_hi:     u32,
    faddr:       u32,
    // osd2 (12 bytes) has the upper halves of uid and gid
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
    fn is_link(&self) -> bool { self.mode & 0xF000 == S_IFLNK }
    /// A short link keeps its target in `block`, where others have block numbers.
    fn is_short_link(&self) -> bool { self.is_link() && self.blocks_512 == 0 }
    /// -1 leaves one as it is.
    fn set_owner(&mut self, uid: u32, gid: u32) {
        if uid != u32::MAX { self.uid = uid; }
        if gid != u32::MAX { self.gid = gid; }
    }
    fn set_times(&mut self, atime: Option<u32>, mtime: Option<u32>) {
        if let Some(t) = atime { self.atime = t; }
        if let Some(t) = mtime { self.mtime = t; }
    }
    fn file_type(&self) -> u8 {
        match self.mode & 0xF000 { S_IFDIR => FT_DIR, S_IFLNK => FT_LNK, S_IFREG => FT_REG, S_IFIFO => FT_FIFO, _ => 0 }
    }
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
    /// Where the last read ended: one that starts there is part of reading the
    /// file from front to back, and what follows is read ahead.
    next:     u32,
    /// Opened to run it.
    program:  bool,
}

impl Ext2Fd {
    const fn empty() -> Self {
        Self { refs: 0, inode_no: 0, offset: 0, writable: false, append: false, next: 0, program: false }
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
    blocks_count:      u32,
    bgdt:              Vec<BlockGroupDesc>,
    meta_bg:           bool,  // see INCOMPAT_META_BG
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
            blocks_count: 0,
            bgdt: Vec::new(),
            meta_bg: false,
            sb_free_blocks: 0,
            sb_free_inodes: 0,
            fds: [const { Ext2Fd::empty() }; EXT2_FD_COUNT],
        }
    }
}

static mut EXT2: Ext2State = Ext2State::new();

/// All that is here belongs to `smp::FILES`.
fn ext2() -> &'static mut Ext2State { smp::FILES.need(); unsafe { &mut *(&raw mut EXT2) } }

// ── Scratch buffer (avoids large stack allocations) ────────────────────────
static mut SCRATCH: [u8; MAX_BLOCK] = [0u8; MAX_BLOCK];

// ── The transaction ─────────────────────────────────────────────────────────

/// What changed in the filesystem's own structures since `store`, if there is a
/// journal. These blocks are here and not in the cache, which could need the room.
struct Txn {
    journal: Option<Journal>,
    blocks:  BTreeMap<u32, *mut u8>,
    /// Blocks that files gave up: first and count. Nobody gets them before all this is
    /// stored: until then the files still have them, should the power fail.
    freed:   Vec<(u32, u32)>,
    since:   u64,
    /// There is more to it than a file's times.
    urgent:  bool,
}

static mut TXN: Txn = Txn { journal: None, blocks: BTreeMap::new(), freed: Vec::new(), since: 0, urgent: false };

fn txn() -> &'static mut Txn { smp::FILES.need(); unsafe { &mut *(&raw mut TXN) } }

/// Store a transaction after this many ticks.
const TXN_TICKS: u64 = 200;

// ── Block cache ─────────────────────────────────────────────────────────────
//
// Sets of eight blocks each; a block can be in one set only, where it replaces
// the one that was not used for longest. The memory is claimed as it fills up.

const WAYS: usize = 8;
const NO_BLOCK: u32 = u32::MAX;
/// Blocks read or written with one command, at most.
const RUN_BYTES: usize = 128 * 1024;

struct Slot { block: u32, used: u32, dirty: bool, page: *mut u8 }

struct Cache {
    slots: Vec<Slot>, // a power of two of sets
    clock: u32,
    /// The blocks to write at the next `commit`.
    dirty: Vec<u32>,
    /// A write failed that nobody waited for.
    failed: bool,
    /// When the drive was last told to empty its own cache.
    flushed: u64,
    /// Room for a run on its way to or from the disk.
    run: Vec<u8>,
}

static mut CACHE: Cache = Cache { slots: Vec::new(), clock: 0, dirty: Vec::new(), failed: false, flushed: 0, run: Vec::new() };

fn cache() -> &'static mut Cache { smp::FILES.need(); unsafe { &mut *(&raw mut CACHE) } }

/// How many blocks to keep: an eighth of the memory, but no more than 64 MB.
fn cache_size() -> usize { (crate::kernel::paging_allocator::frame_stats().1 / 8).clamp(64, 16384) }

fn new_page() -> Option<*mut u8> {
    use crate::kernel::paging_allocator as pa;
    pa::alloc_frame().map(|f| pa::frame_bytes(f).as_mut_ptr())
}

/// Start with an empty cache.
fn reset_cache() {
    let c = cache();
    if c.slots.is_empty() {
        let sets = (cache_size() / WAYS).next_power_of_two();
        c.slots = (0..sets * WAYS).map(|_| Slot { block: NO_BLOCK, used: 0, dirty: false, page: core::ptr::null_mut() }).collect();
        c.run = vec![0; RUN_BYTES];
    }
    for s in &mut c.slots { s.block = NO_BLOCK; s.dirty = false; }
    page_cache::clear();
    c.dirty.clear();
    c.failed = false;
}

fn find_slot(block_no: u32) -> Option<&'static mut Slot> {
    let c = cache();
    let set = block_no as usize & (c.slots.len() / WAYS - 1);
    let slot = c.slots[set * WAYS..][..WAYS].iter_mut().find(|s| s.block == block_no)?;
    c.clock = c.clock.wrapping_add(1);
    slot.used = c.clock;
    Some(slot)
}

/// Make room for `block_no`. What is in the slot is not the block's yet.
unsafe fn claim_slot(state: &Ext2State, block_no: u32) -> Option<&'static mut Slot> {
    if let Some(slot) = find_slot(block_no) { return Some(slot); }
    let c = cache();
    let set = block_no as usize & (c.slots.len() / WAYS - 1);
    let clock = c.clock;
    let ways = &mut c.slots[set * WAYS..][..WAYS];
    if let Some(slot) = ways.iter_mut().find(|s| s.page.is_null()) {
        slot.page = new_page().unwrap_or(core::ptr::null_mut());
    }
    let age = |s: &Slot| if s.block == NO_BLOCK { u32::MAX } else { clock.wrapping_sub(s.used) };
    let slot = ways.iter_mut().filter(|s| !s.page.is_null()).max_by_key(|s| age(s))?;
    if slot.dirty {
        let bytes = unsafe { core::slice::from_raw_parts(slot.page, state.block_size as usize) };
        if !unsafe { ata::write_sectors(state.disk, lba_of(state, slot.block), state.sects_per_block, bytes) } {
            c.failed = true;
        }
        slot.dirty = false; // `commit` skips it
    }
    if !let_readers(slot) { return None; }
    slot.block = block_no;
    slot.used = clock;
    Some(slot)
}

/// The memory of this slot is about to get something else in it. Who reads it without the
/// lock, see `gather`, keeps the old page.
fn let_readers(slot: &mut Slot) -> bool {
    use crate::kernel::paging_allocator as pa;
    if pa::frame_holds(frame_of(slot.page)) == 1 { return true; }
    let Some(page) = new_page() else { return false };
    drop_page(core::mem::replace(&mut slot.page, page));
    true
}

fn lba_of(state: &Ext2State, block_no: u32) -> u32 { state.lba_offset + block_no * state.sects_per_block }

fn block_of(state: &Ext2State, slot: &Slot) -> &'static mut [u8] {
    unsafe { core::slice::from_raw_parts_mut(slot.page, state.block_size as usize) }
}

/// A block's bytes. Use them before touching other blocks: the cache may reuse
/// the memory.
unsafe fn block(state: &Ext2State, block_no: u32) -> Option<&'static mut [u8]> {
    if let Some(&page) = txn().blocks.get(&block_no) {
        return Some(unsafe { core::slice::from_raw_parts_mut(page, state.block_size as usize) });
    }
    if let Some(slot) = find_slot(block_no) { return Some(block_of(state, slot)); }
    let slot = unsafe { claim_slot(state, block_no) }?;
    let bytes = block_of(state, slot);
    if !unsafe { ata::read_sectors(state.disk, lba_of(state, block_no), state.sects_per_block, bytes) } {
        slot.block = NO_BLOCK;
        return None;
    }
    Some(bytes)
}

/// Like `block`, for changing the contents of a file: it is written at the next `commit`.
unsafe fn data_mut(state: &Ext2State, block_no: u32) -> Option<&'static mut [u8]> {
    let bytes = unsafe { block(state, block_no) }?;
    mark_dirty(find_slot(block_no)?);
    Some(bytes)
}

/// Like `data_mut`, for a block whose old contents don't matter: zeros.
unsafe fn data_new(state: &Ext2State, block_no: u32) -> Option<&'static mut [u8]> {
    let slot = unsafe { claim_slot(state, block_no) }?;
    if !let_readers(slot) { return None; }
    let bytes = block_of(state, slot);
    bytes.fill(0);
    mark_dirty(slot);
    Some(bytes)
}

/// Like `block`, for changing something of the filesystem itself. It is written at the
/// next `store`, or if there is no journal, at the next `commit`.
unsafe fn block_mut(state: &Ext2State, block_no: u32) -> Option<&'static mut [u8]> {
    if txn().journal.is_none() { return unsafe { data_mut(state, block_no) }; }
    if !txn().blocks.contains_key(&block_no) {
        let old = unsafe { block(state, block_no) }?;
        unsafe { txn_page(state, block_no) }?.copy_from_slice(old);
    }
    txn().urgent = true;
    unsafe { block(state, block_no) }
}

/// Like `block_mut`, for a block whose old contents don't matter: zeros.
unsafe fn block_new(state: &Ext2State, block_no: u32) -> Option<&'static mut [u8]> {
    if txn().journal.is_none() { return unsafe { data_new(state, block_no) }; }
    if !txn().blocks.contains_key(&block_no) { unsafe { txn_page(state, block_no) }?; }
    txn().urgent = true;
    let bytes = unsafe { block(state, block_no) }?;
    bytes.fill(0);
    Some(bytes)
}

/// Make a block part of the transaction.
unsafe fn txn_page(state: &Ext2State, block_no: u32) -> Option<&'static mut [u8]> {
    let page = new_page()?;
    let t = txn();
    if t.blocks.is_empty() && t.freed.is_empty() { t.since = unsafe { crate::kernel::timer::get_ticks() }; }
    t.blocks.insert(block_no, page);
    Some(unsafe { core::slice::from_raw_parts_mut(page, state.block_size as usize) })
}

/// The frame with this address in it.
fn frame_of(page: *const u8) -> u64 { (page as u64 & !4095) - crate::kernel::arch::page_table::DIRECT_MAP }

fn drop_page(page: *mut u8) { crate::kernel::paging_allocator::release_frame(frame_of(page)); }

fn mark_dirty(slot: &mut Slot) {
    if !slot.dirty {
        slot.dirty = true;
        cache().dirty.push(slot.block);
    }
}

/// Load `count` consecutive blocks into the cache with one command.
unsafe fn load_run(state: &Ext2State, first: u32, count: u32) -> bool {
    let size = state.block_size as usize;
    let run = &mut cache().run[..count as usize * size];
    if !unsafe { ata::read_sectors(state.disk, lba_of(state, first), count * state.sects_per_block, run) } { return false; }
    for (block_no, bytes) in (first..).zip(run.chunks_exact(size)) {
        // One that is there already may be newer than the disk.
        if find_slot(block_no).is_some() { continue; }
        let Some(slot) = (unsafe { claim_slot(state, block_no) }) else { return false };
        block_of(state, slot).copy_from_slice(bytes);
    }
    true
}

/// Write everything that changed, neighbours together. Returns false if that,
/// or an earlier write, failed.
unsafe fn commit(state: &Ext2State) -> bool {
    let c = cache();
    if c.dirty.is_empty() { return !core::mem::take(&mut c.failed); }
    let size = state.block_size as usize;
    let mut dirty = core::mem::take(&mut c.dirty);
    dirty.sort_unstable();
    dirty.dedup();
    dirty.retain(|&b| find_slot(b).is_some_and(|s| s.dirty));
    let mut rest = &dirty[..];
    while !rest.is_empty() {
        let n = (1..rest.len().min(RUN_BYTES / size)).find(|&i| rest[i] != rest[0] + i as u32)
            .unwrap_or(rest.len().min(RUN_BYTES / size));
        for (&b, to) in rest[..n].iter().zip(cache().run.chunks_exact_mut(size)) {
            let Some(slot) = find_slot(b) else { continue };
            to.copy_from_slice(block_of(state, slot));
            slot.dirty = false;
        }
        let ok = unsafe { ata::write_sectors(state.disk, lba_of(state, rest[0]), n as u32 * state.sects_per_block, &cache().run[..n * size]) };
        if !ok {
            // The disk may hold part of the new data; don't trust our copy.
            for &b in &rest[..n] { if let Some(slot) = find_slot(b) { slot.block = NO_BLOCK; } }
            cache().failed = true;
        }
        rest = &rest[n..];
    }
    dirty.clear();
    let c = cache();
    c.dirty = dirty; // keep its memory
    // Don't leave it to the drive for long when to store all this.
    let now = unsafe { crate::kernel::timer::get_ticks() };
    if txn().journal.is_none() && now.wrapping_sub(c.flushed) > 200 {
        c.flushed = now;
        unsafe { ata::flush(state.disk); }
    }
    !core::mem::take(&mut c.failed)
}

/// End an operation: `result`, unless its changes could not be stored.
unsafe fn finish(state: &Ext2State, result: i64) -> i64 {
    if unsafe { commit(state) } { result } else { EIO }
}

/// Store the transaction, and with it all that was written before. Only between two
/// operations: what belongs together must be in one transaction.
unsafe fn store(state: &mut Ext2State) -> bool {
    unsafe {
        if !commit(state) { return false; }
        if txn().journal.is_none() { return ata::flush(state.disk); }
        for (first, count) in core::mem::take(&mut txn().freed) {
            if !release_blocks(state, first, count) { return false; }
        }
        let t = txn();
        let Some(journal) = &mut t.journal else { return false };
        if t.blocks.is_empty() { return ata::flush(state.disk); }
        let mut ok = if t.blocks.len() <= journal.room() { journal.store(&t.blocks) } else { journal.empty() };
        if !ok {
            SERIAL_PORT.write_str("ext2: the journal can't be written; going on without it\n");
            journal.empty(); // or the next boot copies what is old by then
            t.journal = None;
        }
        // Now to their places.
        let blocks = core::mem::take(&mut t.blocks);
        t.urgent = false;
        for (&block_no, &page) in &blocks {
            let from = core::slice::from_raw_parts(page, state.block_size as usize);
            match data_new(state, block_no) {
                Some(to) => to.copy_from_slice(from),
                None     => ok &= ata::write_sectors(state.disk, lba_of(state, block_no), state.sects_per_block, from),
            }
            drop_page(page);
        }
        ok &= commit(state);
        ok
    }
}

/// Before an operation: store the transaction if it is old or large, or if blocks are
/// needed that files gave up.
unsafe fn settle(state: &mut Ext2State) {
    let t = txn();
    let Some(journal) = &t.journal else { return };
    if t.blocks.is_empty() && t.freed.is_empty() { return; }
    let old = unsafe { crate::kernel::timer::get_ticks() }.wrapping_sub(t.since) > TXN_TICKS;
    if old || t.blocks.len() > journal.room() / 4 || t.freed.len() > 4096 || !t.freed.is_empty() && state.sb_free_blocks < 4096 {
        if !unsafe { store(state) } { cache().failed = true; }
    }
}

/// Called again and again, so that nothing waits for long.
pub fn tick() { if let Some(state) = unsafe { mounted() } { unsafe { settle(state) } } }

/// Wait until the drive has stored everything.
pub unsafe fn sync() -> bool {
    match unsafe { mounted() } {
        Some(state) => unsafe { store(state) },
        None        => true,
    }
}

/// The same, but the times of files may wait: databases do this for every change.
pub unsafe fn sync_data() -> bool {
    match unsafe { mounted() } {
        Some(state) if !txn().urgent && txn().freed.is_empty() => unsafe { commit(state) && ata::flush(state.disk) },
        _ => unsafe { sync() },
    }
}

/// Before the power goes: store everything, and note that the journal is empty.
pub unsafe fn unmount() {
    unsafe {
        let Some(state) = mounted() else { return };
        let ok = store(state);
        if let Some(mut journal) = txn().journal.take() && ok && journal.empty() { mark_in_use(state, false); }
    }
}

/// Note in the superblock whether the journal must be looked at.
unsafe fn mark_in_use(state: &Ext2State, yes: bool) -> bool {
    let Some(b) = (unsafe { data_mut(state, 1024 / state.block_size) }) else { return false };
    let at = 1024 % state.block_size as usize + 96;
    let flags = get_u32(b, at) & !INCOMPAT_RECOVER | if yes { INCOMPAT_RECOVER } else { 0 };
    b[at..at + 4].copy_from_slice(&flags.to_le_bytes());
    unsafe { commit(state) && ata::flush(state.disk) }
}

/// The journal in the file `ino`.
unsafe fn open_journal(state: &mut Ext2State, ino: u32) -> Option<Journal> {
    let mut inode = Inode::zero();
    if !unsafe { read_inode(state, ino, &mut inode) } || !inode.is_file() { return None; }
    let blocks = (inode.size_lo / state.block_size).min(65536);
    let mut map = Vec::with_capacity(blocks as usize);
    for i in 0..blocks { map.push(unsafe { bmap(state, 0, &mut inode, i, false) }.ok()?.0); }
    Journal::open(state.disk, state.lba_offset, state.blocks_count, state.block_size as usize, map)
}

// ── Low-level block I/O ─────────────────────────────────────────────────────

/// Copy a block into the static SCRATCH buffer. Returns false on I/O error.
unsafe fn read_block_into_scratch(state: &Ext2State, block_no: u32) -> bool {
    let Some(bytes) = (unsafe { block(state, block_no) }) else { return false };
    unsafe { (&mut *(&raw mut SCRATCH))[..bytes.len()].copy_from_slice(bytes); }
    true
}

/// Make `SCRATCH` the new contents of block `block_no`.
unsafe fn write_block_from_scratch(state: &Ext2State, block_no: u32) -> bool {
    let Some(bytes) = (unsafe { block_new(state, block_no) }) else { return false };
    bytes.copy_from_slice(unsafe { &(&*(&raw const SCRATCH))[..state.block_size as usize] });
    true
}

fn get_u32(b: &[u8], at: usize) -> u32 { u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) }
fn get_u16(b: &[u8], at: usize) -> u16 { u16::from_le_bytes(b[at..at + 2].try_into().unwrap()) }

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

/// Whether `group` begins with a copy of the superblock (RO_COMPAT_SPARSE_SUPER).
fn has_super(group: u32) -> bool {
    group <= 1 || [3, 5, 7].iter().any(|&p| {
        let mut n = p;
        while n < group { n *= p; }
        n == group
    })
}

/// The block with the descriptor of `group`.
fn table_block(state: &Ext2State, group: u32) -> u32 {
    let per_block = state.block_size / 32;
    if !state.meta_bg { return state.first_data_block + 1 + group / per_block; }
    let first = group / per_block * per_block;
    group_bit_to_block(state, first as usize, 0) + has_super(first) as u32
}

/// Store group `group`'s free counts in its 32-byte descriptor.
unsafe fn write_bgdt_entry(state: &Ext2State, group: usize) -> bool {
    let at = group as u32 * 32;
    let Some(b) = (unsafe { block_mut(state, table_block(state, group as u32)) }) else { return false };
    let at = (at % state.block_size) as usize;
    let desc = &state.bgdt[group];
    b[at + 12..at + 14].copy_from_slice(&desc.free_blocks_count.to_le_bytes());
    b[at + 14..at + 16].copy_from_slice(&desc.free_inodes_count.to_le_bytes());
    b[at + 16..at + 18].copy_from_slice(&desc.used_dirs_count.to_le_bytes());
    true
}

/// Store the free counts in the superblock, which is always at byte 1024: a
/// block of its own if blocks are that small, else part of block 0.
unsafe fn write_superblock_free_counts(state: &Ext2State) -> bool {
    let Some(b) = (unsafe { block_mut(state, 1024 / state.block_size) }) else { return false };
    let at = 1024 % state.block_size as usize;
    b[at + 12..at + 16].copy_from_slice(&state.sb_free_blocks.to_le_bytes());
    b[at + 16..at + 20].copy_from_slice(&state.sb_free_inodes.to_le_bytes());
    true
}

/// Take the first free bit in a bitmap block at or after `from`, below `count`.
unsafe fn take_bit(state: &Ext2State, bitmap: u32, from: u32, count: u32) -> Option<u32> {
    let b = unsafe { block(state, bitmap) }?;
    let mut bit = from;
    while bit < count {
        let byte = b[bit as usize / 8];
        if byte == 0xFF { bit = (bit / 8 + 1) * 8; continue; }
        if byte & 1 << (bit % 8) == 0 {
            unsafe { block_mut(state, bitmap) }?[bit as usize / 8] |= 1 << (bit % 8);
            return Some(bit);
        }
        bit += 1;
    }
    None
}

/// Blocks in `group`: the last one may be cut short by the end of the disk.
fn blocks_in(state: &Ext2State, group: usize) -> u32 {
    (state.blocks_count - group_bit_to_block(state, group, 0)).min(state.blocks_per_group)
}

/// Allocate one free block: `goal` itself, the next free one after it, or any.
/// The block still holds whatever was there before, so the caller must write
/// all of it. Returns 0 on ENOSPC.
unsafe fn ext2_alloc_block(state: &mut Ext2State, goal: u32) -> u32 {
    let groups = state.groups_count as usize;
    let goal = goal.clamp(state.first_data_block, state.blocks_count - 1);
    let (first, from) = block_to_group_bit(state, goal);
    // The group of the goal comes twice: from the goal on, then from its start.
    for i in 0..=groups {
        let g = (first + i) % groups;
        if state.bgdt[g].free_blocks_count == 0 { continue; }
        let from = if i == 0 { from } else { 0 };
        let Some(bit) = (unsafe { take_bit(state, state.bgdt[g].block_bitmap, from, blocks_in(state, g)) }) else { continue };
        state.bgdt[g].free_blocks_count -= 1;
        state.sb_free_blocks = state.sb_free_blocks.saturating_sub(1);
        if !unsafe { write_bgdt_entry(state, g) && write_superblock_free_counts(state) } { return 0; }
        return group_bit_to_block(state, g, bit);
    }
    0 // ENOSPC
}

/// Allocate a block and fill it with zeros. Returns 0 on failure.
unsafe fn alloc_zeroed_block(state: &mut Ext2State, goal: u32) -> u32 {
    let block_no = unsafe { ext2_alloc_block(state, goal) };
    if block_no == 0 || unsafe { block_new(state, block_no) }.is_none() { return 0; }
    block_no
}

/// Free a block. With a journal nobody gets it before the next `store`.
unsafe fn ext2_free_block(state: &mut Ext2State, block_no: u32) -> bool {
    if block_no == 0 { return true; }
    if block_no < state.first_data_block || block_no >= state.blocks_count { return false; }
    let t = txn();
    if t.journal.is_none() { return unsafe { release_blocks(state, block_no, 1) }; }
    if t.blocks.is_empty() && t.freed.is_empty() { t.since = unsafe { crate::kernel::timer::get_ticks() }; }
    if let Some(page) = t.blocks.remove(&block_no) { drop_page(page); }
    match t.freed.last_mut() {
        Some((first, count)) if *first + *count == block_no => *count += 1,
        _ => t.freed.push((block_no, 1)),
    }
    true
}

/// Clear the bits of blocks in the bitmaps, and count them as free.
unsafe fn release_blocks(state: &mut Ext2State, mut first: u32, mut count: u32) -> bool {
    while count > 0 {
        let (g, bit) = block_to_group_bit(state, first);
        let n = count.min(state.blocks_per_group - bit);
        let Some(bitmap) = (unsafe { block_mut(state, state.bgdt[g].block_bitmap) }) else { return false };
        for i in bit..bit + n { bitmap[i as usize / 8] &= !(1u8 << (i % 8)); }
        state.bgdt[g].free_blocks_count += n as u16;
        state.sb_free_blocks += n;
        if !unsafe { write_bgdt_entry(state, g) } { return false; }
        (first, count) = (first + n, count - n);
    }
    unsafe { write_superblock_free_counts(state) }
}

/// Allocate one free inode (1-based number), preferring `pref_group` for
/// locality. Bumps `used_dirs_count` when `is_dir` is set (ext2 tracks
/// directory counts per group; e2fsck flags a mismatch as corruption).
/// Returns 0 on ENOSPC. Does not write the inode's on-disk record — callers
/// must fill it in themselves.
unsafe fn ext2_alloc_inode(state: &mut Ext2State, pref_group: usize, is_dir: bool) -> u32 {
    let groups = state.groups_count as usize;
    for i in 0..groups {
        let g = (pref_group + i) % groups;
        if state.bgdt[g].free_inodes_count == 0 { continue; }
        let Some(bit) = (unsafe { take_bit(state, state.bgdt[g].inode_bitmap, 0, state.inodes_per_group) }) else { continue };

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

    let Some(bitmap) = (unsafe { block_mut(state, state.bgdt[g].inode_bitmap) }) else { return false };
    bitmap[(bit / 8) as usize] &= !(1u8 << (bit % 8));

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
    let Some(b) = (unsafe { block(state, blk) }) else { return false };
    {
        out.mode        = get_u16(b, base);
        out.uid         = get_u16(b, base + 2) as u32 | (get_u16(b, base + 120) as u32) << 16;
        out.size_lo     = get_u32(b, base + 4);
        out.atime       = get_u32(b, base + 8);
        out.ctime       = get_u32(b, base + 12);
        out.mtime       = get_u32(b, base + 16);
        out.dtime       = get_u32(b, base + 20);
        out.gid         = get_u16(b, base + 24) as u32 | (get_u16(b, base + 122) as u32) << 16;
        out.links_count = get_u16(b, base + 26);
        out.blocks_512  = get_u32(b, base + 28);
        out.flags       = get_u32(b, base + 32);
        for i in 0..15 { out.block[i] = get_u32(b, base + 40 + i * 4); }
        out.size_hi     = get_u32(b, base + 108);
    }
    true
}

/// Write the fields `read_inode` loads back to disk, leaving the rest of the
/// record (generation, ACL, …) untouched.
unsafe fn write_inode(state: &Ext2State, ino: u32, inode: &Inode) -> bool {
    let Some((blk, base)) = inode_location(state, ino) else { return false };
    let Some(s) = (unsafe { block_mut(state, blk) }) else { return false };
    {
        let mut put = |off: usize, bytes: &[u8]| {
            s[base + off..base + off + bytes.len()].copy_from_slice(bytes);
        };
        put(0,   &inode.mode.to_le_bytes());
        put(2,   &(inode.uid as u16).to_le_bytes());
        put(120, &((inode.uid >> 16) as u16).to_le_bytes());
        put(4,   &inode.size_lo.to_le_bytes());
        put(8,   &inode.atime.to_le_bytes());
        put(12,  &inode.ctime.to_le_bytes());
        put(16,  &inode.mtime.to_le_bytes());
        put(20,  &inode.dtime.to_le_bytes());
        put(24,  &(inode.gid as u16).to_le_bytes());
        put(122, &((inode.gid >> 16) as u16).to_le_bytes());
        put(26,  &inode.links_count.to_le_bytes());
        put(28,  &inode.blocks_512.to_le_bytes());
        put(32,  &inode.flags.to_le_bytes());
        for i in 0..15 { put(40 + i * 4, &inode.block[i].to_le_bytes()); }
        put(108, &inode.size_hi.to_le_bytes());
    }
    true
}

/// Zero a freshly allocated inode's whole record, then store `inode` in it.
/// Stale bytes from a previous owner must not leak into the new file.
unsafe fn init_inode(state: &Ext2State, ino: u32, inode: &Inode) -> bool {
    let Some((blk, base)) = inode_location(state, ino) else { return false };
    let Some(b) = (unsafe { block_mut(state, blk) }) else { return false };
    b[base..base + state.inode_size as usize].fill(0);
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

/// Where a block should go that follows the block `before` in a file (0 = none).
fn goal_after(state: &Ext2State, before: u32, group: usize) -> u32 {
    if before != 0 { before + 1 } else { group_bit_to_block(state, group, 0) }
}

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
        let before = if idx > 0 { inode.block[idx as usize - 1] } else { 0 };
        let blk = unsafe { ext2_alloc_block(state, goal_after(state, before, group)) };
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
        blk = unsafe { alloc_zeroed_block(state, goal_after(state, inode.block[11], group)) };
        if blk == 0 { return Err(ENOSPC); }
        inode.block[root] = blk;
        inode.blocks_512 += spb;
    }

    let mut fresh = false;
    for level in 0..depth {
        let off = path[level] as usize * 4;
        let Some(b) = (unsafe { block(state, blk) }) else { return Err(EIO) };
        let mut next = get_u32(b, off);
        if next == 0 {
            if !alloc { return Ok((0, false)); }
            let is_data = level + 1 == depth;
            // Behind the block before it, or behind the pointers.
            let before = if off >= 4 { get_u32(b, off - 4) } else { blk };
            let goal = goal_after(state, before, group);
            next = unsafe { if is_data { ext2_alloc_block(state, goal) } else { alloc_zeroed_block(state, goal) } };
            if next == 0 { return Err(ENOSPC); }
            let Some(b) = (unsafe { block_mut(state, blk) }) else { return Err(EIO) };
            b[off..off + 4].copy_from_slice(&next.to_le_bytes());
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
        let Some(b) = (unsafe { block(state, blk) }) else { return false };
        let child = get_u32(b, i as usize * 4);
        if child == 0 { continue; }

        let gone = if depth == 1 {
            unsafe { ext2_free_block(state, child); }
            *freed += 1;
            true
        } else {
            unsafe { free_tree(state, child, depth - 1, child_base, keep, freed) }
        };
        // Only a surviving pointer block needs its entries cleared.
        if gone && !whole && let Some(b) = unsafe { block_mut(state, blk) } {
            b[i as usize * 4..i as usize * 4 + 4].fill(0);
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
    if shrinking { page_cache::truncate(ino, new_len as u64); }
    let mut old    = *inode;

    if shrinking && new_len % block_size != 0 {
        // Clear the tail of the last kept block, so growing the file again
        // cannot bring the cut-off data back.
        let group = inode_to_group_bit(state, ino).0;
        match unsafe { bmap(state, group, inode, new_len / block_size, false) } {
            Ok((blk, _)) if blk != 0 => {
                let Some(b) = (unsafe { data_mut(state, blk) }) else { return EIO };
                b[(new_len % block_size) as usize..].fill(0);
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
        if !unsafe { write_inode(state, ino, inode) && commit(state) } { return EIO; }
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
    page_cache::forget(ino);
    if !inode.is_short_link() {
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
        return;
    }
    if inode.links_count == 0 {
        inode.dtime = unsafe { first_orphan(state) };
        unsafe { set_first_orphan(state, ino); }
    }
    unsafe { write_inode(state, ino, inode); }
}

// Files without a name that are still open. The superblock has the first one, and each has
// the next one in `dtime`. If the power fails, the next boot frees them.

unsafe fn first_orphan(state: &Ext2State) -> u32 {
    unsafe { block(state, 1024 / state.block_size) }.map_or(0, |b| get_u32(b, 1024 % state.block_size as usize + 232))
}

unsafe fn set_first_orphan(state: &Ext2State, ino: u32) {
    let Some(b) = (unsafe { block_mut(state, 1024 / state.block_size) }) else { return };
    let at = 1024 % state.block_size as usize + 232;
    b[at..at + 4].copy_from_slice(&ino.to_le_bytes());
}

/// Take a file out of that list.
unsafe fn forget_orphan(state: &Ext2State, ino: u32, next: u32) {
    let mut at = unsafe { first_orphan(state) };
    if at == ino { return unsafe { set_first_orphan(state, next) }; }
    let mut inode = Inode::zero();
    for _ in 0..EXT2_FD_COUNT {
        if at == 0 || !unsafe { read_inode(state, at, &mut inode) } { return; }
        if inode.dtime == ino {
            inode.dtime = next;
            unsafe { write_inode(state, at, &inode); }
            return;
        }
        at = inode.dtime;
    }
}

unsafe fn free_orphans(state: &mut Ext2State) {
    let mut inode = Inode::zero();
    for _ in 0..EXT2_FD_COUNT {
        let ino = unsafe { first_orphan(state) };
        if ino == 0 || ino > state.inodes_per_group * state.groups_count { break; }
        if !unsafe { read_inode(state, ino, &mut inode) } || inode.links_count != 0 { break; }
        unsafe { set_first_orphan(state, inode.dtime); destroy_inode(state, ino, &mut inode); }
    }
    unsafe { store(state); }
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
                return if unsafe { write_block_from_scratch(state, blk) && dir_changed(state, dir_ino) } { 0 } else { EIO };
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
                dir.mtime = now();
                dir.ctime = dir.mtime;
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
    unsafe { write_block_from_scratch(state, blk) && dir_changed(state, dir_ino) }
}

/// Names came or went. Programs that keep lists of a directory, such as those of fonts,
/// tell by its time that they must look again.
unsafe fn dir_changed(state: &Ext2State, ino: u32) -> bool {
    let mut dir = Inode::zero();
    if !unsafe { read_inode(state, ino, &mut dir) } { return false; }
    dir.mtime = now();
    dir.ctime = dir.mtime;
    unsafe { write_inode(state, ino, &dir) }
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
    let (inode_size, compat, incompat, ro_compat) =
        if rev_level >= 1 { (r16(88) as u32, r32(92), r32(96), r32(100)) } else { (128, 0, 0, 0) };
    let has_journal = compat & COMPAT_HAS_JOURNAL != 0;

    // Refuse anything we would corrupt by writing to it, such as an ext4
    // filesystem's extents.
    let meta_bg = incompat & INCOMPAT_META_BG != 0;
    if incompat & !(INCOMPAT_FILETYPE | INCOMPAT_META_BG | if has_journal { INCOMPAT_RECOVER } else { 0 }) != 0
        || meta_bg && (ro_compat & RO_COMPAT_SPARSE_SUPER == 0 || r32(260) != 0)
        || ro_compat & !(RO_COMPAT_SPARSE_SUPER | RO_COMPAT_LARGE_FILE) != 0
    {
        return fail("unsupported features (ext4?), not mounting");
    }
    if log_block_size > 2 { return fail("block size too large"); }
    let block_size = 1024u32 << log_block_size;

    // Each bitmap must fit in one block.
    if blocks_per_group == 0 || inodes_per_group == 0
        || blocks_per_group > block_size * 8 || inodes_per_group > block_size * 8
        || inode_size < 128 || inode_size > block_size
    {
        return fail("unsupported geometry");
    }
    let groups_count = (blocks_count - first_data_block).div_ceil(blocks_per_group);
    if groups_count as usize > MAX_GROUPS { return fail("filesystem too large"); }

    let state = ext2();
    reset_cache();
    state.disk             = disk;
    state.lba_offset       = partition_lba;
    state.block_size       = block_size;
    state.sects_per_block  = block_size / 512;
    state.inodes_per_group = inodes_per_group;
    state.blocks_per_group = blocks_per_group;
    state.inode_size       = inode_size;
    state.first_data_block = first_data_block;
    state.groups_count     = groups_count;
    state.blocks_count     = blocks_count;
    state.sb_free_blocks   = r32(12);
    state.sb_free_inodes   = r32(16);
    state.meta_bg          = meta_bg;

    state.bgdt = Vec::with_capacity(groups_count as usize);
    for g in 0..groups_count {
        let Some(b) = (unsafe { block(state, table_block(state, g)) }) else {
            return fail("failed to read group table");
        };
        let base = (g * 32 % block_size) as usize;
        state.bgdt.push(BlockGroupDesc {
            block_bitmap:      get_u32(b, base),
            inode_bitmap:      get_u32(b, base + 4),
            inode_table:       get_u32(b, base + 8),
            free_blocks_count: get_u16(b, base + 12),
            free_inodes_count: get_u16(b, base + 14),
            used_dirs_count:   get_u16(b, base + 16),
        });
    }
    if has_journal {
        txn().journal = None;
        let Some(mut journal) = (unsafe { open_journal(state, r32(224)) }) else { return fail("can't use the journal, not mounting") };
        if incompat & INCOMPAT_RECOVER != 0 {
            match journal.replay() {
                Some(0) => {}
                Some(n) => {
                    unsafe { SERIAL_PORT.write_fmt(format_args!("ext2: the power was cut; {} blocks from the journal\n", n)); }
                    return unsafe { init(disk, partition_lba) }; // now with the right contents
                }
                None => return fail("can't read the journal, not mounting"),
            }
        }
        if !journal.empty() || !unsafe { mark_in_use(state, true) } { return fail("can't write the journal, not mounting"); }
        txn().journal = Some(journal);
    }
    state.ready = true;
    if unsafe { first_orphan(state) } != 0 { unsafe { free_orphans(state); } }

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
        SERIAL_PORT.write_str(if has_journal { " (rw, journal)\n" } else { " (rw)\n" });
    }
    true
}

/// Whether `grow` can do its work.
pub fn can_grow() -> bool { ext2().ready && ext2().meta_bg }

/// Make the filesystem as large as its partition with `sectors` now is.
pub unsafe fn grow(sectors: u32) {
    unsafe {
        let Some(state) = mounted() else { return };
        let old = (state.blocks_count, state.bgdt.len(), state.bgdt[state.bgdt.len() - 1]);
        let mut total = (sectors / state.sects_per_block).min(group_bit_to_block(state, MAX_GROUPS, 0));
        // A new group at the end must have some room besides its own administration.
        let rest = (total - state.first_data_block) % state.blocks_per_group;
        if total - rest >= old.0 && rest < 54 + inode_blocks(state) { total -= rest; }
        if total <= old.0 { return; }
        SERIAL_PORT.write_fmt(format_args!("ext2: the disk is larger now; growing to {} MB\n", total as u64 * state.block_size as u64 >> 20));
        if grow_to(state, total).is_none() {
            state.bgdt.truncate(old.1);
            state.bgdt[old.1 - 1] = old.2;
            SERIAL_PORT.write_str("ext2: that failed; it stays as it was\n");
        }
    }
}

fn inode_blocks(state: &Ext2State) -> u32 { (state.inodes_per_group * state.inode_size).div_ceil(state.block_size) }

/// The superblock is written last: until then the disk has a whole filesystem of the
/// old size, and the next boot can do all this again.
unsafe fn grow_to(state: &mut Ext2State, total: u32) -> Option<()> {
    unsafe {
        let (bits, per_block) = (state.block_size * 8, state.block_size / 32);
        let set = |b: &mut [u8], range: core::ops::Range<u32>| for i in range { b[i as usize / 8] |= 1 << (i % 8); };
        let size = |state: &Ext2State, g: u32| (total - group_bit_to_block(state, g as usize, 0)).min(state.blocks_per_group);
        let groups = (total - state.first_data_block).div_ceil(state.blocks_per_group);

        // The last group may have been cut short.
        let last = state.groups_count - 1;
        let b = block_mut(state, state.bgdt[last as usize].block_bitmap)?;
        for i in blocks_in(state, last as usize)..size(state, last) { b[i as usize / 8] &= !(1 << (i % 8)); }
        let free = (0..size(state, last)).filter(|&i| b[i as usize / 8] >> (i % 8) & 1 == 0).count();
        state.bgdt[last as usize].free_blocks_count = free as u16;
        if !write_bgdt_entry(state, last as usize) { return None; }

        // The new ones: superblock and table for some, bitmaps, inodes.
        let inodes = inode_blocks(state);
        let zeros = vec![0u8; RUN_BYTES];
        for g in state.groups_count..groups {
            let start = group_bit_to_block(state, g as usize, 0);
            let has_table = matches!(g % per_block, 0 | 1) || g % per_block == per_block - 1;
            let bitmap = start + has_super(g) as u32 + has_table as u32;
            let used = bitmap + 2 + inodes - start;
            let desc = BlockGroupDesc {
                block_bitmap: bitmap, inode_bitmap: bitmap + 1, inode_table: bitmap + 2,
                free_blocks_count: (size(state, g) - used) as u16, free_inodes_count: state.inodes_per_group as u16, used_dirs_count: 0,
            };
            let run = RUN_BYTES as u32 / state.block_size;
            for i in (0..inodes).step_by(run as usize) {
                let n = run.min(inodes - i) * state.sects_per_block;
                if !ata::write_sectors(state.disk, lba_of(state, desc.inode_table + i), n, &zeros[..n as usize * 512]) { return None; }
            }
            let b = block_new(state, desc.block_bitmap)?;
            set(b, 0..used);
            set(b, size(state, g)..bits);
            set(block_new(state, desc.inode_bitmap)?, state.inodes_per_group..bits);
            let at = (g % per_block * 32) as usize;
            let table = table_block(state, g);
            let b = if at == 0 { block_new(state, table)? } else { block_mut(state, table)? };
            for (i, v) in [desc.block_bitmap, desc.inode_bitmap, desc.inode_table].into_iter().enumerate() {
                b[at + 4 * i..][..4].copy_from_slice(&v.to_le_bytes());
            }
            state.bgdt.push(desc);
            if !write_bgdt_entry(state, g as usize) || !commit(state) { return None; }
            settle(state);
        }
        // Each part of the table has two copies.
        for first in (last / per_block * per_block..groups).step_by(per_block as usize) {
            if !read_block_into_scratch(state, table_block(state, first)) { return None; }
            for g in [first + 1, first + per_block - 1].into_iter().filter(|&g| g < groups) {
                if !write_block_from_scratch(state, group_bit_to_block(state, g as usize, 0) + has_super(g) as u32) { return None; }
            }
        }
        if !store(state) { return None; }

        let free_blocks: u32 = state.bgdt.iter().map(|d| d.free_blocks_count as u32).sum();
        let free_inodes: u32 = state.bgdt.iter().map(|d| d.free_inodes_count as u32).sum();
        let (home, at) = (1024 / state.block_size, 1024 % state.block_size as usize);
        let mut sb = [0u8; 1024];
        let b = block_mut(state, home)?;
        for (field, v) in [(0, groups * state.inodes_per_group), (4, total), (12, free_blocks), (16, free_inodes)] {
            b[at + field..][..4].copy_from_slice(&v.to_le_bytes());
        }
        sb.copy_from_slice(&b[at..at + 1024]);
        sb[96] &= !(INCOMPAT_RECOVER as u8); // the copies are not for that
        if !store(state) { return None; }
        (state.groups_count, state.blocks_count) = (groups, total);
        (state.sb_free_blocks, state.sb_free_inodes) = (free_blocks, free_inodes);
        for g in (1..groups).filter(|&g| has_super(g)) {
            sb[90..92].copy_from_slice(&(g as u16).to_le_bytes());
            block_new(state, group_bit_to_block(state, g as usize, 0))?[..1024].copy_from_slice(&sb);
        }
        store(state);
        Some(())
    }
}

pub fn is_ready() -> bool { ext2().ready }

/// The disk holding the mounted filesystem, if any.
pub fn mounted_disk() -> Option<usize> {
    let state = ext2();
    state.ready.then_some(state.disk)
}

/// The driver state, or `None` when nothing is mounted.
unsafe fn mounted() -> Option<&'static mut Ext2State> {
    let state = ext2();
    state.ready.then_some(state)
}

/// Like `mounted`, for an operation that changes something.
unsafe fn changing() -> Option<&'static mut Ext2State> {
    let state = unsafe { mounted() }?;
    unsafe { settle(state); }
    Some(state)
}

// ── Open files ──────────────────────────────────────────────────────────────

/// Index into `fds` for an open raw fd.
fn slot_of(state: &Ext2State, fd: i32) -> Option<usize> {
    let idx = fd.checked_sub(EXT2_FD_BASE).filter(|&i| i >= 0)? as usize;
    (idx < EXT2_FD_COUNT && state.fds[idx].refs > 0).then_some(idx)
}

/// Where the open files are, for those who watch files. By slot, like `fds`.
static mut PATHS: Vec<Vec<u8>> = Vec::new();

fn path_of(idx: usize) -> &'static [u8] { unsafe { (&*(&raw const PATHS)).get(idx) }.map_or(&[], |p| p) }

fn note_path(idx: usize, path: &[u8]) {
    let paths = unsafe { &mut *(&raw mut PATHS) };
    if paths.len() <= idx { paths.resize(idx + 1, Vec::new()); }
    paths[idx].clear();
    paths[idx].extend_from_slice(path);
}

/// Tell who watches `path` what was done, if it worked.
fn told(path: &[u8], what: u32, result: i64) -> i64 {
    if result >= 0 { watch::tell(strip_ext2_prefix(path), what); }
    result
}

/// Make a named pipe: a file without contents that only stands for it.
pub unsafe fn make_fifo(path: &[u8]) -> i64 {
    let Some(state) = (unsafe { changing() }) else { return ENOENT };
    let Some((parent, name)) = (unsafe { resolve_parent(state, strip_ext2_prefix(path)) }) else { return ENOENT };
    let r = unsafe { create_in(state, parent, name, Inode::new(S_IFIFO | 0o644, 1)) };
    told(path, watch::CREATE, unsafe { finish(state, r.min(0)) })
}

/// Create a new regular file at `path`. Returns its inode number (> 0) or a
/// negative error.
unsafe fn create(state: &mut Ext2State, path: &[u8]) -> i64 {
    let Some((parent, name)) = (unsafe { resolve_parent(state, path) }) else { return ENOENT };
    unsafe { create_in(state, parent, name, Inode::new(S_IFREG | 0o644, 1)) }
}

/// Store `inode` as a new file called `name` in the directory `parent`.
unsafe fn create_in(state: &mut Ext2State, parent: u32, name: &[u8], mut inode: Inode) -> i64 {
    let group = inode_to_group_bit(state, parent).0;
    let ino = unsafe { ext2_alloc_inode(state, group, false) };
    if ino == 0 { return ENOSPC; }

    let mut r = if unsafe { init_inode(state, ino, &inode) } { 0 } else { EIO };
    if r == 0 { r = unsafe { dir_insert_entry(state, parent, name, ino, inode.file_type()) }; }
    if r < 0 {
        unsafe { destroy_inode(state, ino, &mut inode); }
        return r;
    }
    ino as i64
}

/// Open the file at `path`. Returns a raw ext2 FD (≥80), or a negative error.
/// Supports `O_CREAT`, `O_TRUNC` and `O_APPEND`.
pub unsafe fn open(path: &[u8], flags: u32) -> i64 {
    let Some(state) = (unsafe { changing() }) else { return ENOENT };
    let path = strip_ext2_prefix(path);

    // Find a slot first, so a full table cannot create or truncate a file.
    let Some(slot) = state.fds.iter().position(|f| f.refs == 0) else { return EMFILE };

    let mut ino = unsafe { lookup_path(state, path) };
    if ino == 0 {
        if flags & O_CREAT == 0 { return ENOENT; }
        let created = unsafe { create(state, path) };
        let created = unsafe { finish(state, created) };
        if created < 0 { return created; }
        ino = created as u32;
        watch::tell(path, watch::CREATE);
    }

    let mut inode = Inode::zero();
    if !unsafe { read_inode(state, ino, &mut inode) } { return EIO; }
    if !inode.is_file() { return EISDIR; }

    // What runs is mapped from the file, and would change under the program.
    if flags & (O_WRONLY | O_RDWR | O_TRUNC) != 0 && state.fds.iter().any(|f| f.refs > 0 && f.program && f.inode_no == ino) { return ETXTBSY; }

    if flags & O_TRUNC != 0 && inode.size_lo != 0 {
        let r = unsafe { resize_inode(state, ino, &mut inode, 0) };
        let r = unsafe { finish(state, r) };
        if r < 0 { return r; }
        watch::tell(path, watch::MODIFY);
    }
    note_path(slot, path);
    watch::tell(path, watch::OPEN);

    state.fds[slot] = Ext2Fd {
        refs:     1,
        inode_no: ino,
        offset:   0,
        writable: flags & (O_WRONLY | O_RDWR) != 0,
        append:   flags & O_APPEND != 0,
        next:     0,
        program:  false,
    };
    (EXT2_FD_BASE + slot as i32) as i64
}

/// Open the file of a program to run it. Nobody can open it for writing until it is closed.
pub unsafe fn open_program(path: &[u8]) -> i64 {
    let fd = unsafe { open(path, 0) };
    let state = ext2();
    if fd >= 0 && let Some(idx) = slot_of(state, fd as i32) { state.fds[idx].program = true; }
    fd
}

/// Count another reference to an open fd, for `dup` and `fork`. The copies
/// share one file offset, as POSIX requires.
pub unsafe fn addref(fd: i32) {
    let state = ext2();
    if let Some(idx) = slot_of(state, fd) { state.fds[idx].refs += 1; }
}

/// Drop a reference to an open fd, closing it when the last one goes.
pub unsafe fn close(fd: i32) -> i64 {
    let state = ext2();
    let Some(idx) = slot_of(state, fd) else { return EBADF };
    state.fds[idx].refs -= 1;
    let ino = state.fds[idx].inode_no;
    if state.fds[idx].refs == 0 {
        super::locks::on_last_close(super::ramfs::FdBackend::Ext2, fd);
        watch::tell(path_of(idx), if state.fds[idx].writable { watch::CLOSE_WRITE } else { watch::CLOSE_READ });
    }
    if !is_open(state, ino) {
        // Deleted while open: this was the last user, so free it now.
        let mut inode = Inode::zero();
        if unsafe { read_inode(state, ino, &mut inode) } && inode.links_count == 0 {
            unsafe { forget_orphan(state, ino, inode.dtime); destroy_inode(state, ino, &mut inode); }
            return unsafe { finish(state, 0) };
        }
    }
    0
}

/// Read up to `buf.len()` bytes from an open ext2 FD.  Returns bytes read.
pub unsafe fn read_fd(fd: i32, buf: &mut [u8]) -> i64 {
    let state = ext2();
    let Some(idx) = slot_of(state, fd) else { return EBADF };
    let Ext2Fd { inode_no, offset, next, .. } = state.fds[idx];
    let done = unsafe { read_inode_at(state, inode_no, offset, offset == next, buf) };
    if done > 0 {
        state.fds[idx].offset += done as u32;
        state.fds[idx].next    = state.fds[idx].offset;
    }
    done
}

/// Read from a file. With `more`, what follows is read ahead.
unsafe fn read_inode_at(state: &mut Ext2State, inode_no: u32, offset: u32, more: bool, buf: &mut [u8]) -> i64 {
    let mut at = 0;
    let done = unsafe { each_piece(state, inode_no, offset, more, buf.len(), |n, piece| {
        let to = &mut buf[at..at + n];
        match piece { Some(bytes) => to.copy_from_slice(bytes), None => to.fill(0) }
        at += n;
    }) };
    page_cache::overlay(inode_no, offset as u64, &mut buf[..done.max(0) as usize]);
    done
}

/// Bytes of a file, in the cache or a hole. Its page is held.
struct Piece { from: Option<*const u8>, len: usize }

/// What was read, and is still to be copied.
pub struct Pieces(Vec<Piece>);

impl Pieces {
    pub fn len(&self) -> usize { self.0.iter().map(|p| p.len).sum() }

    /// Without any lock.
    pub unsafe fn copy_to(&self, mut to: *mut u8) {
        for p in &self.0 {
            unsafe {
                match p.from { Some(from) => to.copy_from_nonoverlapping(from, p.len), None => to.write_bytes(0, p.len) }
                to = to.add(p.len);
            }
        }
    }
}

impl Drop for Pieces {
    fn drop(&mut self) {
        for from in self.0.iter().filter_map(|p| p.from) { crate::kernel::paging_allocator::release_frame(frame_of(from)); }
    }
}

/// Like `read_fd`, or if there is an `offset` like `read_at`, for `smp::quick` with `FILES`:
/// what is to be copied. None: nothing was done.
pub unsafe fn gather(fd: i32, offset: Option<u64>, len: usize) -> Option<Pieces> {
    let state = unsafe { mounted() }?;
    let idx = slot_of(state, fd)?;
    let file = state.fds[idx];
    let (from, more) = match offset { Some(o) => (u32::try_from(o).ok()?, true), None => (file.offset, file.offset == file.next) };
    if page_cache::is_newer(file.inode_no) { return None; }
    let mut pieces = Pieces(Vec::with_capacity(len / state.block_size as usize + 2));
    let done = unsafe { each_piece(state, file.inode_no, from, more, len, |n, piece| {
        if let Some(bytes) = piece { crate::kernel::paging_allocator::hold_frame(frame_of(bytes.as_ptr())); }
        pieces.0.push(Piece { from: piece.map(|b| b.as_ptr()), len: n });
    }) };
    if done != pieces.len() as i64 { return None; }
    if offset.is_none() && done > 0 {
        state.fds[idx].offset += done as u32;
        state.fds[idx].next    = state.fds[idx].offset;
    }
    Some(pieces)
}

/// Go through `len` bytes of a file from `offset` on: how many, and the bytes unless they are
/// a hole. Returns how many there were, or an error.
unsafe fn each_piece(state: &mut Ext2State, inode_no: u32, offset: u32, more: bool, len: usize, mut f: impl FnMut(usize, Option<&[u8]>)) -> i64 {
    let mut inode = Inode::zero();
    if !unsafe { read_inode(state, inode_no, &mut inode) } { return EIO; }

    let to_read = len.min(inode.size_lo.saturating_sub(offset) as usize);
    if to_read == 0 { return 0; }
    let size  = state.block_size as usize;
    let first = offset as usize / size;
    let last  = (offset as usize + to_read - 1) / size;
    // Loading goes this far at most.
    let ahead = if more { RUN_BYTES / size } else { 0 };
    let limit = (last + 1 + ahead).min((inode.size_lo as usize).div_ceil(size));

    let mut done = 0;
    for index in first..=last {
        let blk = match unsafe { bmap(state, 0, &mut inode, index as u32, false) } {
            Ok((b, _)) => b,
            Err(e)     => return if done > 0 { done as i64 } else { e },
        };
        let at = (offset as usize + done) % size;
        let n  = (size - at).min(to_read - done);
        if blk == 0 {
            f(n, None);
        } else {
            if find_slot(blk).is_none() {
                // Take the blocks along that come next in the file and on the disk.
                let mut run = 1;
                while index + run < limit && run < RUN_BYTES / size
                    && matches!(unsafe { bmap(state, 0, &mut inode, (index + run) as u32, false) },
                                Ok((b, _)) if b == blk + run as u32)
                { run += 1; }
                if run > 1 { unsafe { load_run(state, blk, run as u32); } }
            }
            let Some(b) = (unsafe { block(state, blk) }) else {
                if done == 0 { return EIO; }
                break;
            };
            f(n, Some(&b[at..at + n]));
        }
        done += n;
    }
    done as i64
}

// What `mmap` needs of an open file.

pub unsafe fn inode_of(fd: i32) -> Option<u32> {
    let state = unsafe { mounted() }?;
    slot_of(state, fd).map(|idx| state.fds[idx].inode_no)
}

pub unsafe fn size_of(fd: i32) -> u64 { unsafe { fstat(fd) }.map_or(0, |s| s.size as u64) }

/// Read at `offset`, which stays apart from where `read_fd` goes on.
pub unsafe fn read_at(fd: i32, offset: u64, buf: &mut [u8]) -> i64 {
    let state = ext2();
    let Some(idx) = slot_of(state, fd) else { return EBADF };
    let Ok(offset) = u32::try_from(offset) else { return 0 };
    unsafe { read_inode_at(state, state.fds[idx].inode_no, offset, true, buf) }
}

/// Write at `offset`, whether or not the file was opened for writing.
pub unsafe fn write_at(fd: i32, offset: u64, buf: &[u8]) -> i64 {
    let state = ext2();
    let Some(idx) = slot_of(state, fd) else { return EBADF };
    let Ok(offset) = u32::try_from(offset) else { return EFBIG };
    told(path_of(idx), watch::MODIFY, unsafe { write_inode_at(state, state.fds[idx].inode_no, Some(offset), buf) }.0)
}

/// Write `buf` to an open ext2 FD at its offset (or at the end, with
/// `O_APPEND`). Returns bytes written; short only if the disk fills up.
pub unsafe fn write_fd(fd: i32, buf: &[u8]) -> i64 {
    let state = ext2();
    let Some(idx) = slot_of(state, fd) else { return EBADF };
    let Ext2Fd { inode_no, offset, writable, append, .. } = state.fds[idx];
    if !writable { return EACCES; }
    if buf.is_empty() { return 0; }
    let (result, end) = unsafe { write_inode_at(state, inode_no, (!append).then_some(offset), buf) };
    if let Some(end) = end { state.fds[idx].offset = end; }
    told(path_of(idx), watch::MODIFY, result)
}

/// Write to a file, at its end if there is no offset. Returns the bytes
/// written or an error, and where the next write goes.
unsafe fn write_inode_at(state: &mut Ext2State, inode_no: u32, offset: Option<u32>, buf: &[u8]) -> (i64, Option<u32>) {
    unsafe { settle(state); }
    let mut inode = Inode::zero();
    if !unsafe { read_inode(state, inode_no, &mut inode) } { return (EIO, None); }
    let offset = offset.unwrap_or(inode.size_lo);
    if offset as u64 + buf.len() as u64 > u32::MAX as u64 { return (EFBIG, None); }

    let group      = inode_to_group_bit(state, inode_no).0;
    let block_size = state.block_size as usize;
    let mut done   = 0usize;
    let mut err    = 0i64;
    // Writing over what is there changes no more than the file's times.
    let (urgent, before) = (txn().urgent, (inode.size_lo, inode.blocks_512));
    while done < buf.len() {
        let pos = offset as usize + done;
        let at  = pos % block_size;
        let n   = (block_size - at).min(buf.len() - done);
        let (blk, fresh) = match unsafe { bmap(state, group, &mut inode, (pos / block_size) as u32, true) } {
            Ok(b)  => b,
            Err(e) => { err = e; break; }
        };
        let bytes = unsafe { if fresh || n == block_size { data_new(state, blk) } else { data_mut(state, blk) } };
        let Some(bytes) = bytes else { err = EIO; break };
        bytes[at..at + n].copy_from_slice(&buf[done..done + n]);
        done += n;
    }

    let end = offset + done as u32;
    inode.size_lo = inode.size_lo.max(end);
    if done > 0 {
        inode.mtime = now();
        inode.ctime = inode.mtime;
    }
    // Even a failed write may have attached blocks, so always store the inode.
    if !unsafe { write_inode(state, inode_no, &inode) && commit(state) } { return (EIO, None); }
    if before == (inode.size_lo, inode.blocks_512) { txn().urgent = urgent; }
    page_cache::update(inode_no, offset as u64, &buf[..done]);
    (if done == 0 { err } else { done as i64 }, Some(end))
}

/// Move an open fd's offset. `whence`: 0 = SET, 1 = CUR, 2 = END.
pub unsafe fn seek(fd: i32, delta: i64, whence: u32) -> i64 {
    let state = ext2();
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
    let state = ext2();
    let Some(idx) = slot_of(state, fd) else { return EBADF };
    if !state.fds[idx].writable { return EACCES; }
    if length > u32::MAX as u64 { return EFBIG; }
    unsafe { settle(state); }
    let ino = state.fds[idx].inode_no;
    let mut inode = Inode::zero();
    if !unsafe { read_inode(state, ino, &mut inode) } { return EIO; }
    let r = unsafe { resize_inode(state, ino, &mut inode, length as u32) };
    told(path_of(idx), watch::MODIFY, unsafe { finish(state, r) })
}

// ── Metadata ────────────────────────────────────────────────────────────────

/// What `stat` needs to know about a file.
pub struct Stat {
    pub ino:    u32,
    pub mode:   u16,
    pub uid:    u32,
    pub gid:    u32,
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
    let Some(state) = (unsafe { changing() }) else { return ENOENT };
    let ino = unsafe { lookup_path(state, strip_ext2_prefix(path)) };
    if ino == 0 { return ENOENT; }
    let mut inode = Inode::zero();
    if !unsafe { read_inode(state, ino, &mut inode) } { return EIO; }
    f(&mut inode);
    inode.ctime = now();
    told(path, watch::ATTRIB, if unsafe { write_inode(state, ino, &inode) && commit(state) } { 0 } else { EIO })
}

/// Change permission bits, keeping the file type.
pub unsafe fn chmod(path: &[u8], mode: u16) -> i64 {
    unsafe { edit_inode(path, |i| i.mode = (i.mode & 0xF000) | (mode & 0o7777)) }
}

pub unsafe fn chown(path: &[u8], uid: u32, gid: u32) -> i64 {
    unsafe { edit_inode(path, |i| i.set_owner(uid, gid)) }
}

/// Like `edit_inode`, for an open file.
unsafe fn edit_open(fd: i32, f: impl FnOnce(&mut Inode)) -> i64 {
    let Some(state) = (unsafe { changing() }) else { return EBADF };
    let Some(idx) = slot_of(state, fd) else { return EBADF };
    let ino = state.fds[idx].inode_no;
    let mut inode = Inode::zero();
    if !unsafe { read_inode(state, ino, &mut inode) } { return EIO; }
    f(&mut inode);
    inode.ctime = now();
    told(path_of(idx), watch::ATTRIB, if unsafe { write_inode(state, ino, &inode) && commit(state) } { 0 } else { EIO })
}

pub unsafe fn fchmod(fd: i32, mode: u16) -> i64 {
    unsafe { edit_open(fd, |i| i.mode = (i.mode & 0xF000) | (mode & 0o7777)) }
}

pub unsafe fn fchown(fd: i32, uid: u32, gid: u32) -> i64 {
    unsafe { edit_open(fd, |i| i.set_owner(uid, gid)) }
}

/// Mark an open file as shared.
pub unsafe fn share(fd: i32) -> i64 {
    unsafe { edit_open(fd, |i| i.flags |= SHARED_FL) }
}

pub unsafe fn is_shared(path: &[u8]) -> bool {
    let Some(state) = (unsafe { mounted() }) else { return false };
    let ino = unsafe { lookup_path(state, strip_ext2_prefix(path)) };
    let mut inode = Inode::zero();
    ino != 0 && unsafe { read_inode(state, ino, &mut inode) } && inode.is_file() && inode.flags & SHARED_FL != 0
}

pub unsafe fn fset_times(fd: i32, atime: Option<u32>, mtime: Option<u32>) -> i64 {
    unsafe { edit_open(fd, |i| i.set_times(atime, mtime)) }
}

/// Set the times of last access and change; `None` leaves one as it is.
pub unsafe fn set_times(path: &[u8], atime: Option<u32>, mtime: Option<u32>) -> i64 {
    unsafe { edit_inode(path, |i| i.set_times(atime, mtime)) }
}

/// Seconds since 1970.
pub fn current_time() -> u32 { now() }

/// `(block size, blocks, free blocks, inodes, free inodes)`
pub fn usage() -> Option<(u32, u32, u32, u32, u32)> {
    let s = unsafe { mounted() }?;
    let freed: u32 = txn().freed.iter().map(|f| f.1).sum();
    Some((s.block_size, s.blocks_count, s.sb_free_blocks + freed, s.inodes_per_group * s.groups_count, s.sb_free_inodes))
}

// ── Links ───────────────────────────────────────────────────────────────────

/// Create the symbolic link `path`, which leads to `target`.
pub unsafe fn symlink(target: &[u8], path: &[u8]) -> i64 {
    let Some(state) = (unsafe { changing() }) else { return ENOENT };
    if target.is_empty() { return ENOENT; }
    if target.len() >= state.block_size as usize { return ENAMETOOLONG; }
    let Some((parent, name)) = (unsafe { resolve_parent(state, strip_ext2_prefix(path)) }) else { return ENOENT };
    if unsafe { dir_lookup(state, parent, name) } != 0 { return EEXIST; }

    let mut inode = Inode::new(S_IFLNK | 0o777, 1);
    inode.size_lo = target.len() as u32;
    if target.len() < 60 {
        for (word, part) in inode.block.iter_mut().zip(target.chunks(4)) {
            let mut bytes = [0; 4];
            bytes[..part.len()].copy_from_slice(part);
            *word = u32::from_le_bytes(bytes);
        }
    } else {
        let group = inode_to_group_bit(state, parent).0;
        let blk = unsafe { alloc_zeroed_block(state, goal_after(state, 0, group)) };
        let Some(b) = (if blk == 0 { None } else { unsafe { block_mut(state, blk) } }) else {
            return unsafe { finish(state, ENOSPC) };
        };
        b[..target.len()].copy_from_slice(target);
        inode.block[0]   = blk;
        inode.blocks_512 = state.sects_per_block;
    }
    let r = unsafe { create_in(state, parent, name, inode) };
    told(path, watch::CREATE, unsafe { finish(state, r.min(0)) })
}

/// Where the symbolic link `path` leads; `None` if it isn't one.
pub unsafe fn readlink(path: &[u8]) -> Option<Vec<u8>> {
    let state = unsafe { mounted() }?;
    let ino = unsafe { lookup_path(state, strip_ext2_prefix(path)) };
    let mut inode = Inode::zero();
    if ino == 0 || !unsafe { read_inode(state, ino, &mut inode) } || !inode.is_link() { return None; }
    let len = inode.size_lo as usize;
    if inode.is_short_link() {
        let bytes: Vec<u8> = inode.block.iter().flat_map(|w| w.to_le_bytes()).collect();
        return Some(bytes[..len.min(60)].to_vec());
    }
    let b = unsafe { block(state, inode.block[0]) }?;
    Some(b[..len.min(b.len())].to_vec())
}

/// True if a part of `path` is a symbolic link; the last one counts only if
/// `last` is set.
pub unsafe fn has_link(path: &[u8], last: bool) -> bool {
    let Some(state) = (unsafe { mounted() }) else { return false };
    let mut parts = strip_ext2_prefix(path).split(|&b| b == b'/').filter(|p| !p.is_empty()).peekable();
    let mut dir = ROOT_INO;
    while let Some(part) = parts.next() {
        if parts.peek().is_none() && !last { return false; }
        // The entry says what it leads to, which saves reading the inode.
        let found = unsafe { dir_find(state, dir, |_, e| (e.name() == part).then_some((e.ino, e.ftype))) };
        match found {
            Ok(Some((_, FT_LNK))) => return true,
            Ok(Some((ino, _)))    => dir = ino,
            _                     => return false,
        }
    }
    false
}

/// Give the file `old` the additional name `new`.
pub unsafe fn link(old: &[u8], new: &[u8]) -> i64 {
    let Some(state) = (unsafe { changing() }) else { return ENOENT };
    let ino = unsafe { lookup_path(state, strip_ext2_prefix(old)) };
    if ino == 0 { return ENOENT; }
    let mut inode = Inode::zero();
    if !unsafe { read_inode(state, ino, &mut inode) } { return EIO; }
    if inode.is_dir() { return EPERM; }
    let Some((parent, name)) = (unsafe { resolve_parent(state, strip_ext2_prefix(new)) }) else { return ENOENT };
    if unsafe { dir_lookup(state, parent, name) } != 0 { return EEXIST; }
    // Count first: a count that is too high only wastes space.
    inode.links_count += 1;
    inode.ctime = now();
    if !unsafe { write_inode(state, ino, &inode) } { return EIO; }
    let r = unsafe { dir_insert_entry(state, parent, name, ino, inode.file_type()) };
    if r < 0 {
        inode.links_count -= 1;
        unsafe { write_inode(state, ino, &inode); }
    }
    told(new, watch::CREATE, unsafe { finish(state, r) })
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

/// Call `f` with the name, inode number and type (as in `d_type`) of
/// everything in the directory `path`.
pub unsafe fn list_dir(path: &[u8], mut f: impl FnMut(&[u8], u32, u8)) -> i64 {
    let Some(state) = (unsafe { mounted() }) else { return ENOENT };
    let ino = unsafe { lookup_path(state, strip_ext2_prefix(path)) };
    if ino == 0 { return ENOENT; }
    let r = unsafe {
        dir_find(state, ino, |_, e| {
            let kind = match e.ftype { FT_REG => 8, FT_DIR => 4, FT_LNK => 10, _ => 0 };
            if e.name() != b"." && e.name() != b".." { f(e.name(), e.ino, kind); }
            None::<()>
        })
    };
    match r { Ok(_) => 0, Err(e) => e }
}

/// Create a directory at `path`. Returns 0 on success, or a negative error.
pub unsafe fn mkdir(path: &[u8]) -> i64 {
    let Some(state) = (unsafe { changing() }) else { return ENOENT };
    let path = strip_ext2_prefix(path);
    let Some((parent, name)) = (unsafe { resolve_parent(state, path) }) else { return ENOENT };
    if unsafe { dir_lookup(state, parent, name) } != 0 { return EEXIST; }

    let group = inode_to_group_bit(state, parent).0;
    let ino = unsafe { ext2_alloc_inode(state, group, true) };
    if ino == 0 { return ENOSPC; }
    let blk = unsafe { ext2_alloc_block(state, goal_after(state, 0, group)) };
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
        return unsafe { finish(state, r) };
    }
    unsafe { adjust_links(state, parent, 1); } // the new directory's `..`
    told(path, watch::CREATE | watch::IS_DIR, unsafe { finish(state, 0) })
}

/// Remove a file, or an empty directory, at `path`. Serves both `unlink`
/// and `rmdir` (mirrors `fat::unlink`'s dual role).
pub unsafe fn unlink(path: &[u8]) -> i64 {
    let Some(state) = (unsafe { changing() }) else { return ENOENT };
    let path = strip_ext2_prefix(path);
    let Some((parent, name)) = (unsafe { resolve_parent(state, path) }) else { return ENOENT };
    let ino = unsafe { dir_lookup(state, parent, name) };
    if ino == 0 { return ENOENT; }
    let mut inode = Inode::zero();
    if !unsafe { read_inode(state, ino, &mut inode) } { return EIO; }
    if inode.is_dir() && !unsafe { dir_is_empty(state, ino) } { return ENOTEMPTY; }

    // Remove the name first: after a crash an unreachable inode is harmless,
    // a name pointing at a reused one is not.
    if !unsafe { dir_set_entry(state, parent, name, 0, 0) && commit(state) } { return EIO; }
    if inode.is_dir() {
        unsafe { destroy_inode(state, ino, &mut inode); }
        unsafe { adjust_links(state, parent, -1); }
    } else {
        unsafe { drop_link(state, ino, &mut inode); }
    }
    told(path, watch::DELETE | if inode.is_dir() { watch::IS_DIR } else { 0 }, unsafe { finish(state, 0) })
}

/// Move `old_path` to `new_path`, replacing an existing file there.
pub unsafe fn rename(old_path: &[u8], new_path: &[u8]) -> i64 {
    let r = unsafe { move_entry(old_path, new_path) };
    if r == 0 && watch::any() { watch::moved(strip_ext2_prefix(old_path), strip_ext2_prefix(new_path), unsafe { is_dir(new_path) }); }
    r
}

unsafe fn move_entry(old_path: &[u8], new_path: &[u8]) -> i64 {
    let Some(state) = (unsafe { changing() }) else { return ENOENT };
    let old = strip_ext2_prefix(old_path);
    let new = strip_ext2_prefix(new_path);

    let Some((old_parent, old_name)) = (unsafe { resolve_parent(state, old) }) else { return ENOENT };
    let ino = unsafe { dir_lookup(state, old_parent, old_name) };
    if ino == 0 { return ENOENT; }
    let Some((new_parent, new_name)) = (unsafe { resolve_parent(state, new) }) else { return ENOENT };

    let mut inode = Inode::zero();
    if !unsafe { read_inode(state, ino, &mut inode) } { return EIO; }
    let file_type = inode.file_type();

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
        match (inode.is_dir(), victim.is_dir()) {
            (false, true) => return EISDIR,
            (true, false) => return ENOTDIR,
            (true, true) if !unsafe { dir_is_empty(state, target) } => return ENOTEMPTY,
            _ => {}
        }
        // Repoint the existing entry, so the name always exists.
        if !unsafe { dir_set_entry(state, new_parent, new_name, ino, file_type) } { return EIO; }
        if !unsafe { dir_set_entry(state, old_parent, old_name, 0, 0) } { return EIO; }
        if victim.is_dir() {
            // Its `..` is replaced by that of the directory that moved here.
            unsafe { commit(state); destroy_inode(state, target, &mut victim); }
            if old_parent != new_parent { unsafe { dir_set_entry(state, ino, b"..", new_parent, FT_DIR); } }
            unsafe { adjust_links(state, old_parent, -1); }
            return unsafe { finish(state, 0) };
        }
        unsafe { commit(state); drop_link(state, target, &mut victim); }
        return unsafe { finish(state, 0) };
    }

    let r = unsafe { dir_insert_entry(state, new_parent, new_name, ino, file_type) };
    if r < 0 { return unsafe { finish(state, r) }; }
    if !unsafe { dir_set_entry(state, old_parent, old_name, 0, 0) } { return EIO; }

    if inode.is_dir() && old_parent != new_parent {
        unsafe { dir_set_entry(state, ino, b"..", new_parent, FT_DIR); }
        unsafe { adjust_links(state, old_parent, -1); }
        unsafe { adjust_links(state, new_parent, 1); }
    }
    unsafe { finish(state, 0) }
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
