//! Shared memory (shmget / shmat / shmdt) for OxideOS.
//!
//! # Design
//!
//! Up to `MAX_SEGMENTS` named segments live in a global table, each backed by
//! physically-allocated frames.  When a process calls `shmat`, those SAME
//! physical frames are mapped into the caller's address space, giving true
//! zero-copy sharing between processes.
//!
//! # Address layout (per process, per segment)
//!
//! ```
//! SHM_VIRT_BASE + shmid * SHM_SLOT_SIZE
//! ```
//! Default: `0x2000_0000 + id × 1 MB`.  The region is above `USER_MMAP_BASE`
//! (0x0800_0000) and the user heap, so it does not collide with brk or mmap.

use crate::kernel::paging_allocator as pa;

// ── Limits ────────────────────────────────────────────────────────────────────

/// Maximum number of shared memory segments.
pub const MAX_SEGMENTS: usize = 16;
/// Maximum size of a single segment (1 MB = 256 pages).
pub const MAX_SEG_SIZE: u64 = 0x0010_0000;
/// Maximum simultaneous attachments per process.
pub const MAX_ATTACH:   usize = 8;

const PAGE_SIZE: u64 = 4096;

/// Virtual base in each process where shm segments are mapped.
const SHM_VIRT_BASE: u64 = 0x2000_0000;
/// Each slot occupies 1 MB of virtual address space.
const SHM_SLOT_SIZE: u64 = 0x0010_0000;

// ── Segment table ─────────────────────────────────────────────────────────────

struct ShmSegment {
    key:       u32,
    size:      u64,   // actual size in bytes (multiple of PAGE_SIZE)
    phys_base: u64,   // physical address of frame 0
    pages:     usize,
    refcount:  u32,
    active:    bool,
    /// Who made it, and may use it: others too if the lowest bits of `mode` say so.
    user:      u32,
    mode:      u32,
}

impl ShmSegment {
    const fn empty() -> Self {
        Self { key: 0, size: 0, phys_base: 0, pages: 0, refcount: 0, active: false, user: 0, mode: 0 }
    }
}

fn may_use(s: &ShmSegment) -> bool {
    use crate::kernel::proc::ids;
    ids::is_owner() || s.user == ids::effective().0 || s.mode & 0o6 == 0o6
}

static mut SEGTAB: [ShmSegment; MAX_SEGMENTS] = [const { ShmSegment::empty() }; MAX_SEGMENTS];

// ── Per-process attachment record ─────────────────────────────────────────────

/// One entry in a task's `shm_attaches` array.
#[derive(Clone, Copy)]
pub struct ShmAttach {
    pub shmid:  u32,
    pub vaddr:  u64,
    pub active: bool,
}

impl ShmAttach {
    pub const fn empty() -> Self {
        Self { shmid: 0, vaddr: 0, active: false }
    }
}

// ── Public API ────────────────────────────────────────────────────────────────

/// Create or open a shared memory segment.
///
/// Returns the segment id (≥ 0) or a negative error code.
pub unsafe fn shmget(key: u32, size: u64, flags: u32) -> i64 {
    if size == 0 || size > MAX_SEG_SIZE { return -22; } // EINVAL

    let segtab = &raw mut SEGTAB;

    // Return existing segment if the key matches.
    for i in 0..MAX_SEGMENTS {
        if (*segtab)[i].active && (*segtab)[i].key == key {
            return if may_use(&(*segtab)[i]) { i as i64 } else { -13 }; // EACCES
        }
    }

    // Allocate a new slot.
    let slot = match (0..MAX_SEGMENTS).find(|&i| !(*segtab)[i].active) {
        Some(s) => s,
        None    => return -28, // ENOSPC
    };

    let pages  = ((size + PAGE_SIZE - 1) / PAGE_SIZE) as usize;
    let actual = pages as u64 * PAGE_SIZE;

    // Allocate physical frames (zeroed).
    let phys = unsafe { pa::alloc_phys_frames(pages) };
    if phys == 0 { return -12; } // ENOMEM

    (*segtab)[slot] = ShmSegment {
        key, size: actual, phys_base: phys, pages, refcount: 0, active: true,
        user: crate::kernel::proc::ids::effective().0, mode: flags & 0o777,
    };
    slot as i64
}

/// Map segment `shmid` into the calling process.
///
/// `attaches` is the calling task's attachment table; `cr3` is its page table.
/// Returns the virtual address (as a positive i64) or a negative error.
pub unsafe fn shmat(
    shmid:   u32,
    attaches: &mut [ShmAttach; MAX_ATTACH],
    cr3:     u64,
) -> i64 {
    let segtab = &raw mut SEGTAB;
    let id     = shmid as usize;

    if id >= MAX_SEGMENTS || !(*segtab)[id].active { return -22; } // EINVAL
    if !may_use(&(*segtab)[id]) { return -13; } // EACCES

    // Already attached?
    for a in attaches.iter() {
        if a.active && a.shmid == shmid { return a.vaddr as i64; }
    }

    // Find a free attachment slot.
    let slot = match attaches.iter().position(|a| !a.active) {
        Some(s) => s,
        None    => return -24, // EMFILE
    };

    let vaddr = SHM_VIRT_BASE + id as u64 * SHM_SLOT_SIZE;
    let pages = (*segtab)[id].pages;
    let phys  = (*segtab)[id].phys_base;

    // The page table holds each frame, too, as it lets go of them when the process
    // ends. A forked child may have them mapped already without being attached.
    let end = vaddr + pages as u64 * PAGE_SIZE;
    unsafe { pa::unmap_range(cr3, vaddr, end); }
    for i in 0..pages as u64 {
        let frame = phys + i * PAGE_SIZE;
        pa::hold_frame(frame);
        if !unsafe { pa::map_page(cr3, vaddr + i * PAGE_SIZE, frame, pa::PageKind::Shared, true, false) } {
            pa::release_frame(frame);
            unsafe { pa::unmap_range(cr3, vaddr, end); }
            return -12; // ENOMEM
        }
    }

    (*segtab)[id].refcount += 1;
    attaches[slot] = ShmAttach { shmid, vaddr, active: true };
    vaddr as i64
}

/// Where the kernel can read a picture of `w` by `h` pixels that starts at pixel
/// (`x`, `y`) of the segment, whose rows are `stride` pixels apart. None unless all
/// of it is in the segment: programs choose these numbers.
pub fn picture(shmid: u32, x: u64, y: u64, w: u64, h: u64, stride: u64) -> Option<*const u32> {
    let first = y.checked_mul(stride)?.checked_add(x)?;
    let end = h.checked_sub(1)?.checked_mul(stride)?.checked_add(first)?.checked_add(w)?;
    if end > segment_pages(shmid) as u64 * PAGE_SIZE / 4 { return None; }
    let base = unsafe { (*(&raw const SEGTAB))[shmid as usize].phys_base } + crate::kernel::arch::page_table::DIRECT_MAP;
    Some((base + first * 4) as *const u32)
}

/// Return the number of pages mapped for segment `shmid`, or 0 if not valid.
/// Tells whether a futex is in the segment.
pub fn segment_pages(shmid: u32) -> usize {
    let id = shmid as usize;
    if id >= MAX_SEGMENTS { return 0; }
    unsafe {
        let segtab = &raw const SEGTAB;
        if (*segtab)[id].active { (*segtab)[id].pages } else { 0 }
    }
}

/// Detach the shared segment previously attached at `addr`.
pub unsafe fn shmdt(addr: u64, attaches: &mut [ShmAttach; MAX_ATTACH], cr3: u64) -> i64 {
    let segtab = &raw mut SEGTAB;

    let slot = match attaches.iter().position(|a| a.active && a.vaddr == addr) {
        Some(s) => s,
        None    => return -22,
    };

    let shmid = attaches[slot].shmid as usize;
    attaches[slot] = ShmAttach::empty();

    if shmid < MAX_SEGMENTS && (*segtab)[shmid].active {
        unsafe { pa::unmap_range(cr3, addr, addr + (*segtab)[shmid].pages as u64 * PAGE_SIZE); }
        (*segtab)[shmid].refcount = (*segtab)[shmid].refcount.saturating_sub(1);
        // Segments live for the OS lifetime; we don't free on last detach.
    }
    0
}
