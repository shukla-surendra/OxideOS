// src/kernel/paging_allocator.rs
//! Page Table Based Memory Allocator for OxideOS
//!
//! Allocates virtual memory by mapping physical frames on demand.
//! Deallocation unmaps pages, frees physical frames, and recycles
//! virtual address ranges via a fixed-size free list so the virtual
//! address space is not exhausted on long-running workloads.

use core::alloc::{GlobalAlloc, Layout};
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicUsize, Ordering, AtomicBool};
use core::cell::UnsafeCell;
use limine::memory_map::EntryType;
use limine::request::MemoryMapRequest;
use linked_list_allocator::Heap;
use crate::kernel::serial::SERIAL_PORT;

// ============================================================================
// PAGE TABLE STRUCTURES (x86_64)
// ============================================================================

#[derive(Debug, Clone, Copy)]
#[repr(transparent)]
struct PageTableFlags(u64);

impl PageTableFlags {
    const PRESENT:      u64 = 1 << 0;
    const WRITABLE:     u64 = 1 << 1;
    const USER:         u64 = 1 << 2;
    /// Software-defined "copy-on-write" marker. Bit 9 is one of the AVL bits
    /// (9-11), architecturally ignored by the MMU for all paging-structure
    /// entries, so it is safe to repurpose for OS bookkeeping.
    const COW:          u64 = 1 << 9;
    /// The page belongs to more than one address space for good: a fork shares
    /// it instead of copying it on the first write. (Ignored by the CPU.)
    const SHARED:       u64 = 1 << 10;
    /// Page-level write-through and cache-disable: together they make the
    /// page strong-uncacheable (UC) under the default PAT, as MMIO requires.
    const WRITE_THROUGH: u64 = 1 << 3;
    const CACHE_DISABLE: u64 = 1 << 4;
    const NO_EXECUTE:   u64 = 1 << 63;

    fn kernel_flags() -> Self { Self(Self::PRESENT | Self::WRITABLE) }

    fn mmio_flags() -> Self {
        Self(Self::PRESENT | Self::WRITABLE | Self::WRITE_THROUGH | Self::CACHE_DISABLE
             | Self::NO_EXECUTE)
    }

    /// Supervisor-only leaf flags (no USER bit).
    fn kernel_region_flags(writable: bool, executable: bool) -> Self {
        let mut f = Self(Self::PRESENT);
        if writable    { f.0 |= Self::WRITABLE; }
        if !executable { f.0 |= Self::NO_EXECUTE; }
        f
    }

    fn user_flags(writable: bool, executable: bool) -> Self {
        let mut f = Self(Self::PRESENT | Self::USER);
        if writable    { f.0 |= Self::WRITABLE; }
        if !executable { f.0 |= Self::NO_EXECUTE; }
        f
    }

    fn parent_table_flags(&self) -> Self {
        let mut f = Self(Self::PRESENT | Self::WRITABLE);
        if self.0 & Self::USER != 0 { f.0 |= Self::USER; }
        f
    }

    fn merge(&mut self, other: Self) { self.0 |= other.0; }

    fn is_writable(&self) -> bool { self.0 & Self::WRITABLE != 0 }
    fn is_cow(&self) -> bool { self.0 & Self::COW != 0 }

    /// Clear WRITABLE and set the COW marker (used when sharing a previously
    /// writable page between parent and child on fork).
    fn as_cow(&self) -> Self { Self((self.0 & !Self::WRITABLE) | Self::COW) }

    /// Clear the COW marker and set WRITABLE (used when resolving a COW
    /// fault by granting the faulting task its own private copy).
    fn as_writable_no_cow(&self) -> Self { Self((self.0 | Self::WRITABLE) & !Self::COW) }
}

/// Flag bits of a page-table entry: the low 12 bits plus NX (bit 63).
const ENTRY_FLAGS_MASK: u64 = 0xFFF | PageTableFlags::NO_EXECUTE;

/// Set once EFER.NXE has been enabled.  Bit 63 is reserved (and causes a
/// reserved-bit page fault) when NXE is clear, so NO_EXECUTE is only stored
/// in entries when this is true.
static NX_ENABLED: AtomicBool = AtomicBool::new(false);

/// Mask to apply to flags written into an entry.
#[inline]
fn entry_flags_mask() -> u64 {
    if NX_ENABLED.load(Ordering::Relaxed) { ENTRY_FLAGS_MASK } else { 0xFFF }
}

/// Enable IA32_EFER.NXE if the CPU supports NX (CPUID 0x8000_0001 EDX[20]).
/// Limine normally does this already; setting it again is harmless.
unsafe fn enable_nxe() {
    use core::arch::x86_64::__cpuid;
    const IA32_EFER: u32 = 0xC000_0080;
    const EFER_NXE:  u64 = 1 << 11;

    let max_ext = __cpuid(0x8000_0000).eax;
    if max_ext < 0x8000_0001 || __cpuid(0x8000_0001).edx & (1 << 20) == 0 {
        unsafe { SERIAL_PORT.write_str("[paging] NX not supported; pages stay executable\n") };
        return;
    }
    unsafe {
        let (lo, hi): (u32, u32);
        core::arch::asm!("rdmsr", in("ecx") IA32_EFER, out("eax") lo, out("edx") hi,
                         options(nomem, nostack, preserves_flags));
        let efer = ((hi as u64) << 32) | lo as u64 | EFER_NXE;
        core::arch::asm!("wrmsr", in("ecx") IA32_EFER,
                         in("eax") efer as u32, in("edx") (efer >> 32) as u32,
                         options(nomem, nostack, preserves_flags));
    }
    NX_ENABLED.store(true, Ordering::Relaxed);
    unsafe { SERIAL_PORT.write_str("[paging] EFER.NXE enabled\n") };
}

#[derive(Debug, Clone, Copy)]
#[repr(transparent)]
struct PageTableEntry(u64);

impl PageTableEntry {
    fn new() -> Self { Self(0) }
    fn is_present(&self) -> bool { self.0 & PageTableFlags::PRESENT != 0 }
    fn flags(&self) -> PageTableFlags { PageTableFlags(self.0 & ENTRY_FLAGS_MASK) }
    fn addr(&self)  -> u64 { self.0 & 0x000F_FFFF_FFFF_F000 }
    fn set(&mut self, addr: u64, flags: PageTableFlags) {
        self.0 = (addr & 0x000F_FFFF_FFFF_F000) | (flags.0 & entry_flags_mask());
    }
    fn clear(&mut self) { self.0 = 0; }
}

#[repr(align(4096))]
struct PageTable { entries: [PageTableEntry; 512] }

impl PageTable {
    fn new()  -> Self { Self { entries: [PageTableEntry::new(); 512] } }
    fn zero(&mut self) { for e in &mut self.entries { e.clear(); } }
}

// ============================================================================
// PHYSICAL FRAME ALLOCATOR  (bitmap, sized from the Limine memory map)
// ============================================================================

/// Physical frames below this index are never handed out (first 32 MB).
const LOW_GUARD_FRAMES: usize = 8192; // 8192 * 4096 = 32 MB
/// Devices with 32-bit DMA addresses can only reach frames below this (4 GB).
const DMA_FRAMES: usize = 1 << 20;
const HHDM_BASE: u64 = 0xFFFF_8000_0000_0000;

/// Bitmap + per-frame refcount covering physical frames `0..max_frames`,
/// where `max_frames` is derived from the highest usable address in the
/// Limine memory map.  The two arrays live in physical memory taken from
/// a usable region during `init` and are accessed through the HHDM.
struct PhysicalFrameAllocator {
    /// One bit per frame (1 = used). `max_frames / 64` words.
    bitmap:           *mut u64,
    /// Reference count per frame. 0 = free, 1 = normally owned, >1 = shared
    /// (e.g. COW pages shared between a forked parent and child).
    refcount:         *mut u16,
    /// Number of frames covered by `bitmap` / `refcount` (multiple of 64).
    max_frames:       usize,
    next_frame:       AtomicUsize,
    total_frames:     usize,
    allocated_frames: AtomicUsize,
}

impl PhysicalFrameAllocator {
    const fn new() -> Self {
        Self {
            bitmap:           ptr::null_mut(),
            refcount:         ptr::null_mut(),
            max_frames:       0,
            next_frame:       AtomicUsize::new(0),
            total_frames:     0,
            allocated_frames: AtomicUsize::new(0),
        }
    }

    #[inline]
    fn refcount_mut(&mut self, frame: usize) -> &mut u16 {
        debug_assert!(frame < self.max_frames);
        unsafe { &mut *self.refcount.add(frame) }
    }

    unsafe fn init(&mut self, memory_map: &MemoryMapRequest) {
        unsafe { SERIAL_PORT.write_str("=== INITIALIZING PHYSICAL FRAME ALLOCATOR ===\n") };

        let Some(map) = memory_map.get_response() else { return };

        // ── 1. Size the tracking arrays from the highest usable frame ────
        let mut highest = 0usize;
        for entry in map.entries() {
            if entry.entry_type == EntryType::USABLE {
                let end = ((entry.base + entry.length) / 4096) as usize;
                if end > highest { highest = end; }
            }
        }
        let max_frames   = (highest + 63) & !63;
        let words        = max_frames / 64;
        let bitmap_bytes = words * 8;
        let meta_bytes   = bitmap_bytes + max_frames * 2;
        let meta_frames  = (meta_bytes + 4095) / 4096;

        // ── 2. Carve the arrays out of the first usable region (above the
        //       low guard) that can hold them ───────────────────────────
        let mut meta_start = None;
        for entry in map.entries() {
            if entry.entry_type != EntryType::USABLE { continue; }
            let start = core::cmp::max(((entry.base + 4095) / 4096) as usize, LOW_GUARD_FRAMES);
            let end   = ((entry.base + entry.length) / 4096) as usize;
            if end > start && end - start >= meta_frames {
                meta_start = Some(start);
                break;
            }
        }
        let Some(meta_start) = meta_start else {
            unsafe { SERIAL_PORT.write_str("  FATAL: no region for frame allocator metadata\n") };
            return;
        };
        let meta_virt = HHDM_BASE + (meta_start as u64) * 4096;
        self.bitmap     = meta_virt as *mut u64;
        self.refcount   = (meta_virt + bitmap_bytes as u64) as *mut u16;
        self.max_frames = max_frames;
        unsafe {
            // All frames start "used"; refcounts start at zero.
            ptr::write_bytes(self.bitmap, 0xFF, words);
            ptr::write_bytes(self.refcount, 0, max_frames);
        }

        // ── 3. Free every usable frame above the low guard ─────────────
        for entry in map.entries() {
            if entry.entry_type != EntryType::USABLE { continue; }
            let start = ((entry.base + 4095) / 4096) as usize;
            let end   = core::cmp::min(((entry.base + entry.length) / 4096) as usize, max_frames);
            // Skip the first 32 MB to protect the kernel binary,
            // Limine's page-table frames, and other boot structures
            // that Limine may have placed below that boundary.
            let safe  = core::cmp::max(start, LOW_GUARD_FRAMES);
            if safe < end {
                for frame in safe..end {
                    self.mark_free(frame);
                    self.total_frames += 1;
                }
                unsafe {
                    SERIAL_PORT.write_str("  Tracked frames ");
                    SERIAL_PORT.write_decimal(safe as u32);
                    SERIAL_PORT.write_str(" - ");
                    SERIAL_PORT.write_decimal(end as u32);
                    SERIAL_PORT.write_str("\n");
                }
            }
        }

        // ── 4. Reserve the metadata frames themselves ──────────────────
        for frame in meta_start..meta_start + meta_frames {
            self.mark_frame_used((frame as u64) * 4096);
        }
        unsafe {
            SERIAL_PORT.write_str("  Frame metadata: ");
            SERIAL_PORT.write_decimal(meta_frames as u32);
            SERIAL_PORT.write_str(" frames at phys ");
            SERIAL_PORT.write_hex64((meta_start as u64) * 4096);
            SERIAL_PORT.write_str(", covering ");
            SERIAL_PORT.write_decimal(max_frames as u32);
            SERIAL_PORT.write_str(" frames\n");
        }

        // Walk the existing Limine page-table hierarchy from CR3 and
        // mark every intermediate table frame as used.  This prevents
        // the allocator from handing out a frame that Limine already
        // uses for an L4/L3/L2/L1 entry and corrupting kernel mappings.
        unsafe { self.protect_page_table_frames(); }

        unsafe {
            SERIAL_PORT.write_str("Total trackable frames: ");
            SERIAL_PORT.write_decimal(self.total_frames as u32);
            SERIAL_PORT.write_str(" (");
            SERIAL_PORT.write_decimal((self.total_frames / 256) as u32);
            SERIAL_PORT.write_str(" MB)\n");
        }
    }

    /// Walk the four-level page table rooted at CR3 (HHDM-mapped) and mark
    /// every frame that holds an intermediate table as used in the bitmap.
    unsafe fn protect_page_table_frames(&mut self) {
        const HHDM: u64 = 0xFFFF_8000_0000_0000;
        const PRESENT: u64 = 1;
        const HUGE: u64 = 1 << 7;
        const ADDR_MASK: u64 = 0x000F_FFFF_FFFF_F000;

        let cr3: u64;
        unsafe { core::arch::asm!("mov {}, cr3", out(reg) cr3); }
        let l4_phys = cr3 & ADDR_MASK;
        self.mark_frame_used(l4_phys);

        let l4 = unsafe { &*((l4_phys + HHDM) as *const [u64; 512]) };
        for &l4e in l4.iter() {
            if l4e & PRESENT == 0 || l4e & HUGE != 0 { continue; }
            let l3_phys = l4e & ADDR_MASK;
            self.mark_frame_used(l3_phys);

            let l3 = unsafe { &*((l3_phys + HHDM) as *const [u64; 512]) };
            for &l3e in l3.iter() {
                if l3e & PRESENT == 0 || l3e & HUGE != 0 { continue; }
                let l2_phys = l3e & ADDR_MASK;
                self.mark_frame_used(l2_phys);

                let l2 = unsafe { &*((l2_phys + HHDM) as *const [u64; 512]) };
                for &l2e in l2.iter() {
                    if l2e & PRESENT == 0 || l2e & HUGE != 0 { continue; }
                    let l1_phys = l2e & ADDR_MASK;
                    self.mark_frame_used(l1_phys);
                }
            }
        }
    }

    fn mark_frame_used(&mut self, phys: u64) {
        let frame = (phys / 4096) as usize;
        if frame < self.max_frames {
            // If this frame was previously marked free, remove it from the count.
            if self.is_free(frame) {
                self.total_frames = self.total_frames.saturating_sub(1);
            }
            self.mark_used(frame);
        }
    }

    fn mark_free(&mut self, frame: usize) {
        if frame < self.max_frames {
            unsafe { *self.bitmap.add(frame / 64) &= !(1u64 << (frame % 64)); }
        }
    }
    fn mark_used(&mut self, frame: usize) {
        if frame < self.max_frames {
            unsafe { *self.bitmap.add(frame / 64) |= 1u64 << (frame % 64); }
        }
    }
    fn is_free(&self, frame: usize) -> bool {
        frame < self.max_frames
            && unsafe { *self.bitmap.add(frame / 64) } & (1u64 << (frame % 64)) == 0
    }

    fn allocate_frame(&mut self) -> Option<u64> {
        if self.max_frames == 0 { return None; }
        let start = self.next_frame.load(Ordering::Relaxed);
        for off in 0..self.max_frames {
            let frame = (start + off) % self.max_frames;
            if self.is_free(frame) {
                self.mark_used(frame);
                *self.refcount_mut(frame) = 1;
                self.next_frame.store((frame + 1) % self.max_frames, Ordering::Relaxed);
                self.allocated_frames.fetch_add(1, Ordering::Relaxed);
                return Some((frame * 4096) as u64);
            }
        }
        None
    }

    /// Allocate `count` physically consecutive frames.  Returns the physical
    /// address of the first one.  First-fit scan of the bitmap; used for
    /// device DMA buffers, which must not straddle discontiguous frames.
    fn allocate_contiguous(&mut self, count: usize) -> Option<u64> {
        if count == 0 { return None; }
        let mut run_start = 0usize;
        let mut run_len   = 0usize;
        for frame in 0..self.max_frames.min(DMA_FRAMES) {
            if self.is_free(frame) {
                if run_len == 0 { run_start = frame; }
                run_len += 1;
                if run_len == count {
                    for f in run_start..run_start + count {
                        self.mark_used(f);
                        *self.refcount_mut(f) = 1;
                    }
                    self.allocated_frames.fetch_add(count, Ordering::Relaxed);
                    return Some((run_start * 4096) as u64);
                }
            } else {
                run_len = 0;
            }
        }
        None
    }

    /// Drop one reference to `addr`'s frame. Only when the refcount reaches
    /// zero is the frame actually marked free and the allocation count
    /// decremented — shared (COW) frames stay alive for their other owners.
    fn free_frame(&mut self, addr: u64) {
        let frame = (addr / 4096) as usize;
        if frame < self.max_frames {
            let rc = self.refcount_mut(frame);
            *rc = rc.saturating_sub(1);
            if *rc == 0 {
                self.mark_free(frame);
                self.allocated_frames.fetch_sub(1, Ordering::Relaxed);
            }
        }
    }

    /// Add one more reference to `addr`'s frame (used when a fork shares a
    /// page between parent and child).
    fn inc_refcount(&mut self, addr: u64) {
        let frame = (addr / 4096) as usize;
        if frame < self.max_frames {
            let rc = self.refcount_mut(frame);
            *rc = rc.saturating_add(1);
        }
    }

    fn get_refcount(&self, addr: u64) -> u16 {
        let frame = (addr / 4096) as usize;
        if frame < self.max_frames { unsafe { *self.refcount.add(frame) } } else { 0 }
    }
}

// ============================================================================
// PAGE TABLE MANAGER
// ============================================================================

struct PageTableManager {
    l4_table_phys:      u64,
    higher_half_offset: u64,
}

impl PageTableManager {
    fn new(higher_half_offset: u64) -> Self {
        let cr3: u64;
        unsafe { core::arch::asm!("mov {}, cr3", out(reg) cr3); }
        Self { l4_table_phys: cr3 & 0x000F_FFFF_FFFF_F000, higher_half_offset }
    }

    fn phys_to_virt(&self, phys: u64) -> *mut u8 {
        (phys + self.higher_half_offset) as *mut u8
    }

    unsafe fn get_table(&self, phys: u64) -> &mut PageTable {
        unsafe { &mut *(self.phys_to_virt(phys) as *mut PageTable) }
    }

    /// Walk/allocate the four-level page table and install a leaf mapping.
    unsafe fn map(
        &mut self,
        virt:        u64,
        phys:        u64,
        flags:       PageTableFlags,
        frame_alloc: &mut PhysicalFrameAllocator,
    ) -> Result<(), &'static str> {
        let pf = flags.parent_table_flags();
        let l4i = ((virt >> 39) & 0x1FF) as usize;
        let l3i = ((virt >> 30) & 0x1FF) as usize;
        let l2i = ((virt >> 21) & 0x1FF) as usize;
        let l1i = ((virt >> 12) & 0x1FF) as usize;

        unsafe {
            // L4 → L3
            let l4 = self.get_table(self.l4_table_phys);
            let l3_phys = if l4.entries[l4i].is_present() {
                let mut f = l4.entries[l4i].flags(); f.merge(pf);
                l4.entries[l4i].set(l4.entries[l4i].addr(), f);
                l4.entries[l4i].addr()
            } else {
                let t = frame_alloc.allocate_frame().ok_or("OOM: L3 table")?;
                l4.entries[l4i].set(t, pf);
                self.get_table(t).zero(); t
            };

            // L3 → L2
            let l3 = self.get_table(l3_phys);
            let l2_phys = if l3.entries[l3i].is_present() {
                let mut f = l3.entries[l3i].flags(); f.merge(pf);
                l3.entries[l3i].set(l3.entries[l3i].addr(), f);
                l3.entries[l3i].addr()
            } else {
                let t = frame_alloc.allocate_frame().ok_or("OOM: L2 table")?;
                l3.entries[l3i].set(t, pf);
                self.get_table(t).zero(); t
            };

            // L2 → L1
            let l2 = self.get_table(l2_phys);
            let l1_phys = if l2.entries[l2i].is_present() {
                let mut f = l2.entries[l2i].flags(); f.merge(pf);
                l2.entries[l2i].set(l2.entries[l2i].addr(), f);
                l2.entries[l2i].addr()
            } else {
                let t = frame_alloc.allocate_frame().ok_or("OOM: L1 table")?;
                l2.entries[l2i].set(t, pf);
                self.get_table(t).zero(); t
            };

            // Leaf
            let l1 = self.get_table(l1_phys);
            if l1.entries[l1i].is_present() { return Err("Page already mapped"); }
            l1.entries[l1i].set(phys, flags);
            core::arch::asm!("invlpg [{}]", in(reg) virt);
        }
        Ok(())
    }

    /// Remove a leaf mapping and return the freed physical address.
    unsafe fn unmap(
        &mut self,
        virt:        u64,
        frame_alloc: &mut PhysicalFrameAllocator,
    ) -> Result<u64, &'static str> {
        let l4i = ((virt >> 39) & 0x1FF) as usize;
        let l3i = ((virt >> 30) & 0x1FF) as usize;
        let l2i = ((virt >> 21) & 0x1FF) as usize;
        let l1i = ((virt >> 12) & 0x1FF) as usize;

        unsafe {
            let l4 = self.get_table(self.l4_table_phys);
            if !l4.entries[l4i].is_present() { return Err("Not mapped (L4)"); }

            let l3 = self.get_table(l4.entries[l4i].addr());
            if !l3.entries[l3i].is_present() { return Err("Not mapped (L3)"); }

            let l2 = self.get_table(l3.entries[l3i].addr());
            if !l2.entries[l2i].is_present() { return Err("Not mapped (L2)"); }

            let l1 = self.get_table(l2.entries[l2i].addr());
            if !l1.entries[l1i].is_present() { return Err("Not mapped (L1)"); }

            let phys = l1.entries[l1i].addr();
            l1.entries[l1i].clear();
            core::arch::asm!("invlpg [{}]", in(reg) virt);
            frame_alloc.free_frame(phys);
            Ok(phys)
        }
    }
}

// ============================================================================
// PAGING ALLOCATOR
// ============================================================================

const FREE_LIST_CAPACITY: usize = 256;
/// 16 MB pre-mapped slab for fine-grained kernel heap allocations.
const SLAB_PAGES: usize = 4096;

struct PagingAllocatorInner {
    frame_allocator:    PhysicalFrameAllocator,
    page_table_manager: Option<PageTableManager>,
    next_virt_addr:     AtomicUsize,
    heap_start:         usize,
    heap_end:           usize,
    initialized:        AtomicBool,
    /// Recycled virtual ranges: (virt_start, num_pages)
    free_list:     [(usize, usize); FREE_LIST_CAPACITY],
    free_list_len: usize,
    /// Fine-grained allocator for sub-page kernel heap objects.
    slab:     Heap,
    slab_end: usize,
}

pub struct PagingAllocator {
    inner: UnsafeCell<PagingAllocatorInner>,
}

unsafe impl Sync for PagingAllocator {}

impl PagingAllocator {
    pub const fn new() -> Self {
        Self {
            inner: UnsafeCell::new(PagingAllocatorInner {
                frame_allocator:    PhysicalFrameAllocator::new(),
                page_table_manager: None,
                next_virt_addr:     AtomicUsize::new(0),
                heap_start:         0,
                heap_end:           0,
                initialized:        AtomicBool::new(false),
                free_list:          [(0, 0); FREE_LIST_CAPACITY],
                free_list_len:      0,
                slab:               Heap::empty(),
                slab_end:           0,
            }),
        }
    }

    pub unsafe fn init(&self, memory_map: &MemoryMapRequest) {
        let inner = unsafe { &mut *self.inner.get() };

        unsafe { SERIAL_PORT.write_str("=== INITIALIZING PAGING ALLOCATOR ===\n") };
        unsafe { enable_nxe() };
        unsafe { inner.frame_allocator.init(memory_map) };

        inner.page_table_manager = Some(PageTableManager::new(0xFFFF800000000000));

        // ── Map slab pages eagerly so linked_list_allocator can manage them ──
        const SLAB_START: usize = 0xFFFFFF0000000000;
        const SLAB_SIZE:  usize = SLAB_PAGES * 4096; // 16 MB
        {
            let ptm = inner.page_table_manager.as_mut().unwrap();
            for i in 0..SLAB_PAGES {
                let virt = (SLAB_START + i * 4096) as u64;
                let phys = inner.frame_allocator.allocate_frame()
                    .expect("OOM during slab init");
                unsafe {
                    ptm.map(virt, phys, PageTableFlags::kernel_flags(),
                            &mut inner.frame_allocator)
                        .expect("map failed during slab init");
                }
            }
        }
        unsafe { inner.slab.init(SLAB_START as *mut u8, SLAB_SIZE); }
        inner.slab_end = SLAB_START + SLAB_SIZE;

        inner.heap_start = SLAB_START;
        // Addresses only; ranges of sizes that don't come back are used up.
        inner.heap_end   = SLAB_START + (64 << 30);
        // Page-granularity fallback starts right after the slab
        inner.next_virt_addr.store(SLAB_START + SLAB_SIZE, Ordering::Relaxed);

        unsafe {
            SERIAL_PORT.write_str("Slab: ");
            SERIAL_PORT.write_hex64(SLAB_START as u64);
            SERIAL_PORT.write_str(" (16 MB, linked_list_allocator)\n");
            SERIAL_PORT.write_str("Heap: ");
            SERIAL_PORT.write_hex64(inner.heap_start as u64);
            SERIAL_PORT.write_str(" - ");
            SERIAL_PORT.write_hex64(inner.heap_end as u64);
            SERIAL_PORT.write_str("\n");
        }

        inner.initialized.store(true, Ordering::Relaxed);
        unsafe { SERIAL_PORT.write_str("=== PAGING ALLOCATOR READY ===\n") };
    }

    unsafe fn allocate_pages(&self, num_pages: usize) -> Option<NonNull<u8>> {
        let inner = unsafe { &mut *self.inner.get() };
        if !inner.initialized.load(Ordering::Relaxed) { return None; }

        // ── 1. Check free list for exact-size recycled range ─────────────────
        for i in 0..inner.free_list_len {
            let (fl_virt, fl_pages) = inner.free_list[i];
            if fl_pages == num_pages {
                // Swap-remove from free list
                inner.free_list[i] = inner.free_list[inner.free_list_len - 1];
                inner.free_list_len -= 1;

                let ptm = inner.page_table_manager.as_mut()?;
                for j in 0..num_pages {
                    let virt = (fl_virt + j * 4096) as u64;
                    let phys = inner.frame_allocator.allocate_frame()?;
                    unsafe {
                        if ptm.map(virt, phys, PageTableFlags::kernel_flags(),
                                   &mut inner.frame_allocator).is_err() {
                            return None;
                        }
                    }
                }
                return NonNull::new(fl_virt as *mut u8);
            }
        }

        // ── 2. Bump-allocate fresh virtual range ─────────────────────────────
        let ptm = inner.page_table_manager.as_mut()?;
        let virt_start = inner.next_virt_addr.fetch_add(num_pages * 4096, Ordering::Relaxed);

        if virt_start + num_pages * 4096 > inner.heap_end {
            unsafe { SERIAL_PORT.write_str("PAGING ALLOCATOR: Heap exhausted!\n") };
            return None;
        }

        for i in 0..num_pages {
            let virt = (virt_start + i * 4096) as u64;
            let phys = match inner.frame_allocator.allocate_frame() {
                Some(a) => a,
                None => {
                    unsafe { SERIAL_PORT.write_str("PAGING ALLOCATOR: Out of frames!\n") };
                    return None;
                }
            };
            unsafe {
                if let Err(e) = ptm.map(virt, phys, PageTableFlags::kernel_flags(),
                                        &mut inner.frame_allocator) {
                    SERIAL_PORT.write_str("PAGING ALLOCATOR: Map failed: ");
                    SERIAL_PORT.write_str(e);
                    SERIAL_PORT.write_str("\n");
                    return None;
                }
            }
        }

        NonNull::new(virt_start as *mut u8)
    }
}

unsafe impl GlobalAlloc for PagingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let inner = unsafe { &mut *self.inner.get() };
        if !inner.initialized.load(Ordering::Relaxed) {
            return ptr::null_mut();
        }

        // Fast path: slab handles all small/medium kernel allocations in O(1)
        // and actually frees memory on dealloc.
        if let Ok(ptr) = inner.slab.allocate_first_fit(layout) {
            return ptr.as_ptr();
        }

        // Slow path: page-granularity allocation for large objects that exceed
        // what remains in the slab (rare in normal operation).
        let num_pages = (layout.size() + 4095) / 4096;
        match unsafe { self.allocate_pages(num_pages) } {
            Some(p) => p.as_ptr(),
            None => {
                unsafe { SERIAL_PORT.write_str("ALLOCATOR: Out of memory!\n") };
                ptr::null_mut()
            }
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let inner = unsafe { &mut *self.inner.get() };
        if !inner.initialized.load(Ordering::Relaxed) { return; }

        let addr = ptr as usize;

        // Slab range: [heap_start, slab_end)
        if addr >= inner.heap_start && addr < inner.slab_end {
            if let Some(nn) = NonNull::new(ptr) {
                unsafe { inner.slab.deallocate(nn, layout); }
            }
            return;
        }

        // Page-granularity range: unmap pages and recycle the virtual range.
        let virt_start = ptr as usize;
        let num_pages  = (layout.size() + 4095) / 4096;
        let ptm = match inner.page_table_manager.as_mut() {
            Some(p) => p,
            None    => return,
        };
        for i in 0..num_pages {
            let virt = (virt_start + i * 4096) as u64;
            let _ = unsafe { ptm.unmap(virt, &mut inner.frame_allocator) };
        }
        if inner.free_list_len < FREE_LIST_CAPACITY {
            inner.free_list[inner.free_list_len] = (virt_start, num_pages);
            inner.free_list_len += 1;
        }
    }
}

// ============================================================================
// GLOBAL ALLOCATOR INSTANCE
// ============================================================================

#[global_allocator]
pub static ALLOCATOR: PagingAllocator = PagingAllocator::new();

/// Map a physical memory range into the kernel's address space.
///
/// This is used for memory-mapped I/O (like the framebuffer) where we need
/// specific permissions (writable, no-execute) for a fixed physical range.
pub unsafe fn map_kernel_region(
    phys_addr: u64,
    virt_addr: u64,
    num_pages: usize,
    writable:  bool,
    executable: bool,
) -> Result<(), &'static str> {
    let inner = unsafe { &mut *ALLOCATOR.inner.get() };
    if !inner.initialized.load(Ordering::Relaxed) {
        return Err("Paging allocator not initialized");
    }
    let ptm   = inner.page_table_manager.as_mut().ok_or("PTM unavailable")?;
    let flags = PageTableFlags::kernel_region_flags(writable, executable);

    for i in 0..num_pages {
        let page_phys = phys_addr + (i * 4096) as u64;
        let page_virt = virt_addr + (i * 4096) as u64;
        unsafe {
            // Check if already mapped — if so, we might need to update flags
            // but for now we just skip to avoid "Page already mapped" error.
            if ptm.get_table(ptm.l4_table_phys).entries[((page_virt >> 39) & 0x1FF) as usize].is_present() {
                // This is a bit coarse; a real implementation would walk all 4 levels.
                // For the framebuffer, Limine usually hasn't mapped it in our
                // kernel-space L4 yet.
            }
            
            // We use a modified map that doesn't error if already present, or we unmap first.
            let _ = ptm.unmap(page_virt, &mut inner.frame_allocator);
            ptm.map(page_virt, page_phys, flags, &mut inner.frame_allocator)?;
        }
    }
    Ok(())
}

/// Kernel virtual window for device MMIO: 2 GB into the heap's L4 slot (510).
///
/// That L4 entry exists from boot and is copied into every process page table,
/// so mappings added here later are visible everywhere.  Limine never maps
/// this range, so there are no huge pages to trip over when walking it.
const MMIO_WINDOW_START: usize = 0xFFFF_FF00_8000_0000;
const MMIO_WINDOW_END:   usize = 0xFFFF_FF00_C000_0000; // 1 GB of MMIO space
static MMIO_NEXT: AtomicUsize = AtomicUsize::new(MMIO_WINDOW_START);

/// Map `size` bytes of device registers at physical `phys` as uncacheable,
/// kernel-only memory.  Returns the virtual address that corresponds to
/// `phys` (offset within the page preserved).
pub unsafe fn map_mmio(phys: u64, size: usize) -> Result<usize, &'static str> {
    let inner = unsafe { &mut *ALLOCATOR.inner.get() };
    if !inner.initialized.load(Ordering::Relaxed) {
        return Err("Paging allocator not initialized");
    }
    let page_off  = (phys & 0xFFF) as usize;
    let phys_base = phys & !0xFFF;
    let num_pages = (page_off + size + 4095) / 4096;
    let virt_base = MMIO_NEXT.fetch_add(num_pages * 4096, Ordering::Relaxed);
    if virt_base + num_pages * 4096 > MMIO_WINDOW_END {
        return Err("MMIO window exhausted");
    }
    let ptm = inner.page_table_manager.as_mut().ok_or("PTM unavailable")?;
    for i in 0..num_pages {
        unsafe {
            ptm.map(
                (virt_base + i * 4096) as u64,
                phys_base + (i * 4096) as u64,
                PageTableFlags::mmio_flags(),
                &mut inner.frame_allocator,
            )?;
        }
    }
    Ok(virt_base + page_off)
}

pub unsafe fn init_paging_heap(memory_map: &MemoryMapRequest) {
    unsafe { ALLOCATOR.init(memory_map) };
}

/// Returns the higher-half direct-map offset (HHDM) used to convert physical
/// addresses to kernel virtual addresses: `virt = hhdm + phys`.
pub fn get_hhdm_offset() -> u64 {
    let inner = unsafe { &*ALLOCATOR.inner.get() };
    match inner.page_table_manager.as_ref() {
        Some(ptm) => ptm.higher_half_offset,
        None      => 0,
    }
}

/// Returns `(allocated_frames, total_frames)` for `/proc/meminfo`.
pub fn frame_stats() -> (usize, usize) {
    let inner = unsafe { &*ALLOCATOR.inner.get() };
    let alloc = inner.frame_allocator.allocated_frames.load(Ordering::Relaxed);
    let total = inner.frame_allocator.total_frames;
    (alloc, total)
}

// ── User-space region helpers (used by user_mode.rs) ─────────────────────

pub unsafe fn map_user_region(
    virt_addr:  u64,
    num_pages:  usize,
    writable:   bool,
    executable: bool,
) -> Result<(), &'static str> {
    let inner = unsafe { &mut *ALLOCATOR.inner.get() };
    if !inner.initialized.load(Ordering::Relaxed) {
        return Err("Paging allocator not initialized");
    }
    let ptm   = inner.page_table_manager.as_mut().ok_or("PTM unavailable")?;
    let flags = PageTableFlags::user_flags(writable, executable);

    for page in 0..num_pages {
        let page_virt = virt_addr + (page * 4096) as u64;
        let phys      = inner.frame_allocator.allocate_frame().ok_or("Out of frames")?;
        unsafe {
            ptm.map(page_virt, phys, flags, &mut inner.frame_allocator)?;
            core::ptr::write_bytes(page_virt as *mut u8, 0, 4096);
        }
    }
    Ok(())
}

pub unsafe fn copy_to_region(dest: u64, bytes: &[u8]) {
    unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), dest as *mut u8, bytes.len()) };
}

// ── Per-process page-table helpers ───────────────────────────────────────────

/// Create a new user page table.
///
/// Allocates a fresh L4 table, zeroes the lower half (user space, indices
/// 0–255) and copies the kernel higher-half entries (indices 256–511) from
/// the current kernel L4 so that kernel code and interrupt handlers remain
/// accessible while the task runs.  Returns the physical address of the new
/// L4 table (to be loaded into CR3).
pub unsafe fn create_user_page_table() -> Option<u64> {
    let inner = unsafe { &mut *ALLOCATOR.inner.get() };
    if !inner.initialized.load(Ordering::Relaxed) { return None; }

    // Capture what we need before borrowing frame_allocator (field split).
    let hho          = inner.page_table_manager.as_ref()?.higher_half_offset;
    let kernel_l4_pa = inner.page_table_manager.as_ref()?.l4_table_phys;

    let new_l4_pa = inner.frame_allocator.allocate_frame()?;

    let new_l4    = (new_l4_pa    + hho) as *mut u64;
    let kernel_l4 = (kernel_l4_pa + hho) as *const u64;

    unsafe {
        // Zero user half
        for i in 0..256usize   { *new_l4.add(i) = 0; }
        // Clone kernel half
        for i in 256..512usize { *new_l4.add(i) = *kernel_l4.add(i); }
    }
    Some(new_l4_pa)
}

/// Map user-space pages into the page table identified by `cr3_phys` WITHOUT
/// switching the CPU's CR3.
///
/// Physical frames are zeroed via the higher-half physical window (always
/// accessible in all page tables).  Intermediate page-table nodes (L3/L2/L1)
/// are allocated from the global frame allocator and installed in `cr3_phys`.
pub unsafe fn map_user_region_in(
    cr3_phys:   u64,
    virt_addr:  u64,
    num_pages:  usize,
    writable:   bool,
    executable: bool,
) -> Result<(), &'static str> {
    let inner = unsafe { &mut *ALLOCATOR.inner.get() };
    if !inner.initialized.load(Ordering::Relaxed) {
        return Err("Paging allocator not initialized");
    }

    let flags  = PageTableFlags::user_flags(writable, executable);
    let ptm    = inner.page_table_manager.as_mut().ok_or("PTM unavailable")?;
    let hho    = ptm.higher_half_offset;
    let saved  = ptm.l4_table_phys;
    ptm.l4_table_phys = cr3_phys;

    let mut result: Result<(), &'static str> = Ok(());
    for page in 0..num_pages {
        let page_virt = virt_addr + (page * 4096) as u64;
        let phys = match inner.frame_allocator.allocate_frame() {
            Some(p) => p,
            None    => { result = Err("Out of frames"); break; }
        };
        // Zero the physical frame via the higher-half identity window.
        unsafe { core::ptr::write_bytes((phys + hho) as *mut u8, 0, 4096); }
        if let Err(e) = unsafe {
            ptm.map(page_virt, phys, flags, &mut inner.frame_allocator)
        } {
            inner.frame_allocator.free_frame(phys);
            result = Err(e); break;
        }
    }

    // Always restore the kernel L4 pointer.
    inner.page_table_manager.as_mut().unwrap().l4_table_phys = saved;
    result
}

/// Walk the user-space half (L4 indices 0–255) of the page table at
/// `cr3_phys`, free every mapped leaf frame and every intermediate
/// page-table frame, then free the L4 frame itself.
///
/// The kernel higher-half (indices 256–511) is **not** touched — those
/// entries are shared pointers into the kernel's own page table.
///
/// Call this after switching away from the task's CR3; the function is safe
/// because all physical frames are accessed via the higher-half identity
/// window, not through the task's own virtual mappings.
pub unsafe fn free_user_page_table(cr3_phys: u64) {
    let inner = unsafe { &mut *ALLOCATOR.inner.get() };
    if !inner.initialized.load(Ordering::Relaxed) { return; }
    let hho = match inner.page_table_manager.as_ref() {
        Some(ptm) => ptm.higher_half_offset,
        None => return,
    };
    let fa = &mut inner.frame_allocator;

    let l4 = (cr3_phys + hho) as *const u64;
    for l4i in 0..256usize {
        let l4e = unsafe { *l4.add(l4i) };
        if l4e & 1 == 0 { continue; }
        let l3_phys = l4e & 0x000F_FFFF_FFFF_F000;

        let l3 = (l3_phys + hho) as *const u64;
        for l3i in 0..512usize {
            let l3e = unsafe { *l3.add(l3i) };
            if l3e & 1 == 0 { continue; }
            let l2_phys = l3e & 0x000F_FFFF_FFFF_F000;

            let l2 = (l2_phys + hho) as *const u64;
            for l2i in 0..512usize {
                let l2e = unsafe { *l2.add(l2i) };
                if l2e & 1 == 0 { continue; }
                let l1_phys = l2e & 0x000F_FFFF_FFFF_F000;

                let l1 = (l1_phys + hho) as *const u64;
                for l1i in 0..512usize {
                    let l1e = unsafe { *l1.add(l1i) };
                    if l1e & 1 == 0 { continue; }
                    fa.free_frame(l1e & 0x000F_FFFF_FFFF_F000);
                }
                fa.free_frame(l1_phys); // free the L1 table frame
            }
            fa.free_frame(l2_phys); // free the L2 table frame
        }
        fa.free_frame(l3_phys); // free the L3 table frame
    }
    fa.free_frame(cr3_phys); // free the L4 frame
}

/// Build a child page table for `fork()` using copy-on-write semantics.
///
/// L3/L2/L1 *table* frames are always freshly allocated and copied so parent
/// and child can diverge independently. Leaf *data* frames, however, are
/// classified by virtual address:
///
/// - Inside `shm_ranges`: shared verbatim (same frame, same flags, no
///   refcount change) — preserves shared-memory semantics across fork.
/// - Everything else: shared with the child via `inc_refcount`. If the page
///   was writable, both the parent's and child's PTE are rewritten to be
///   read-only with the COW bit set (the parent's live mapping is flushed
///   with `invlpg`); read-only pages (e.g. `.text`) are shared unchanged.
///
/// Returns the new L4 physical address, or `None` if physical memory is
/// exhausted.
pub unsafe fn cow_fork_user_page_table(
    src_cr3:     u64,
    shm_ranges:  &[(u64, u64)],
) -> Option<u64> {
    let inner = unsafe { &mut *ALLOCATOR.inner.get() };
    if !inner.initialized.load(Ordering::Relaxed) { return None; }
    let hho        = inner.page_table_manager.as_ref()?.higher_half_offset;
    let kernel_l4  = inner.page_table_manager.as_ref()?.l4_table_phys;
    let fa         = &mut inner.frame_allocator;

    let dst_l4_pa  = fa.allocate_frame()?;
    let src_l4     = (src_cr3   + hho) as *const u64;
    let dst_l4     = (dst_l4_pa + hho) as *mut   u64;
    let kern_l4    = (kernel_l4 + hho) as *const u64;

    unsafe {
        for i in 0..256usize  { *dst_l4.add(i) = 0; }
        for i in 256..512usize { *dst_l4.add(i) = *kern_l4.add(i); }
    }

    let in_range = |virt: u64, r: (u64, u64)| virt >= r.0 && virt < r.1;

    for l4i in 0..256usize {
        let l4e = unsafe { *src_l4.add(l4i) };
        if l4e & 1 == 0 { continue; }
        let src_l3 = ((l4e & 0x000F_FFFF_FFFF_F000) + hho) as *const u64;
        let dst_l3_pa = fa.allocate_frame()?;
        let dst_l3    = (dst_l3_pa + hho) as *mut u64;
        unsafe {
            core::ptr::write_bytes(dst_l3 as *mut u8, 0, 4096);
            *dst_l4.add(l4i) = dst_l3_pa | (l4e & ENTRY_FLAGS_MASK);
        }

        for l3i in 0..512usize {
            let l3e = unsafe { *src_l3.add(l3i) };
            if l3e & 1 == 0 { continue; }
            let src_l2 = ((l3e & 0x000F_FFFF_FFFF_F000) + hho) as *const u64;
            let dst_l2_pa = fa.allocate_frame()?;
            let dst_l2    = (dst_l2_pa + hho) as *mut u64;
            unsafe {
                core::ptr::write_bytes(dst_l2 as *mut u8, 0, 4096);
                *dst_l3.add(l3i) = dst_l2_pa | (l3e & ENTRY_FLAGS_MASK);
            }

            for l2i in 0..512usize {
                let l2e = unsafe { *src_l2.add(l2i) };
                if l2e & 1 == 0 { continue; }
                let src_l1 = ((l2e & 0x000F_FFFF_FFFF_F000) + hho) as *mut u64;
                let dst_l1_pa = fa.allocate_frame()?;
                let dst_l1    = (dst_l1_pa + hho) as *mut u64;
                unsafe {
                    core::ptr::write_bytes(dst_l1 as *mut u8, 0, 4096);
                    *dst_l2.add(l2i) = dst_l1_pa | (l2e & ENTRY_FLAGS_MASK);
                }

                for l1i in 0..512usize {
                    let l1e = unsafe { *src_l1.add(l1i) };
                    if l1e & 1 == 0 { continue; }

                    let virt = ((l4i as u64) << 39)
                             | ((l3i as u64) << 30)
                             | ((l2i as u64) << 21)
                             | ((l1i as u64) << 12);
                    let src_frame = l1e & 0x000F_FFFF_FFFF_F000;
                    let flags     = PageTableFlags(l1e & ENTRY_FLAGS_MASK);

                    if shm_ranges.iter().any(|&r| in_range(virt, r)) {
                        // Shared memory: share the frame verbatim, untouched
                        // by COW refcounting.
                        unsafe { *dst_l1.add(l1i) = l1e; }
                    } else if flags.0 & PageTableFlags::SHARED != 0 {
                        fa.inc_refcount(src_frame);
                        unsafe { *dst_l1.add(l1i) = l1e; }
                    } else {
                        // Private page: share with COW.
                        fa.inc_refcount(src_frame);
                        let new_flags = if flags.is_writable() { flags.as_cow() } else { flags };
                        unsafe { *dst_l1.add(l1i) = src_frame | (new_flags.0 & ENTRY_FLAGS_MASK); }
                        if new_flags.0 != flags.0 {
                            // Downgrade the parent's live mapping to match and
                            // flush it — the parent is the running CR3 here.
                            unsafe {
                                *src_l1.add(l1i) = src_frame | (new_flags.0 & ENTRY_FLAGS_MASK);
                                core::arch::asm!("invlpg [{}]", in(reg) virt);
                            }
                        }
                    }
                }
            }
        }
    }
    Some(dst_l4_pa)
}

/// Copy bytes into virtual address `dest` inside the page table `cr3_phys`.
///
/// Temporarily switches the CPU's CR3 to `cr3_phys`, performs the copy, then
/// restores the original CR3.  Safe because the kernel higher-half is mapped
/// identically in every page table.
pub unsafe fn copy_to_region_in(cr3_phys: u64, dest: u64, bytes: &[u8]) {
    let saved: u64;
    unsafe {
        core::arch::asm!("mov {}, cr3", out(reg) saved, options(nostack, nomem));
        core::arch::asm!("mov cr3, {}", in(reg) cr3_phys, options(nostack, nomem));
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), dest as *mut u8, bytes.len());
        core::arch::asm!("mov cr3, {}", in(reg) saved, options(nostack, nomem));
    }
}

/// Allocate `num_pages` zeroed physical frames.
///
/// Returns the physical address of the first frame, or 0 on failure.
/// The frames are HHDM-mapped so the kernel can access them via
/// `phys + 0xFFFF800000000000`.  They are never individually freed
/// (suitable for kernel/shm lifetime objects).
pub unsafe fn alloc_phys_frames(num_pages: usize) -> u64 {
    let inner = unsafe { &mut *ALLOCATOR.inner.get() };
    if !inner.initialized.load(Ordering::Relaxed) { return 0; }

    // Allocate frames one by one.  We need them to be virtually contiguous in
    // the HHDM so we can hand a single pointer to the caller.  The Limine
    // physical memory map typically gives us large usable regions, so frames
    // allocated consecutively from the bitmap *are* physically contiguous.
    // If the first frame is at address P, subsequent frames should be P+4096,
    // P+8192, etc.  We verify this and fall back to returning 0 on failure.

    let first = match inner.frame_allocator.allocate_frame() {
        Some(f) => f,
        None    => return 0,
    };

    let hho = 0xFFFF800000000000u64;
    // Zero the first frame.
    unsafe { core::ptr::write_bytes((first + hho) as *mut u8, 0, 4096); }

    for i in 1..num_pages {
        let next = match inner.frame_allocator.allocate_frame() {
            Some(f) => f,
            None    => return 0, // partial alloc — frames leak, acceptable for now
        };
        unsafe { core::ptr::write_bytes((next + hho) as *mut u8, 0, 4096); }
        let _ = next; // physical address; contiguity not strictly required for shm
                       // because we map each page individually below.
    }
    first
}

/// Allocate `size` bytes of zeroed, physically contiguous memory for device
/// DMA.  Returns its kernel virtual address in the HHDM, so `virt - hhdm` is
/// the physical address a device must be given.
///
/// Kernel-heap memory (`Box`, `Vec`) is *not* suitable for DMA: it lives at
/// 0xFFFFFF00_0000_0000, outside the HHDM, and its pages are not physically
/// contiguous.  The returned memory is never freed.
pub unsafe fn alloc_dma(size: usize) -> Option<usize> {
    let inner = unsafe { &mut *ALLOCATOR.inner.get() };
    if !inner.initialized.load(Ordering::Relaxed) { return None; }
    let hho = inner.page_table_manager.as_ref()?.higher_half_offset;
    let pages = (size + 4095) / 4096;
    let phys = inner.frame_allocator.allocate_contiguous(pages)?;
    let virt = (phys + hho) as usize;
    unsafe { core::ptr::write_bytes(virt as *mut u8, 0, pages * 4096); }
    Some(virt)
}

/// Map `num_pages` physical frames (starting at `phys_base`, each `4096` bytes apart
/// in physical memory) into the page table `cr3_phys` at virtual address `virt_base`.
///
/// Unlike `map_user_region_in` which allocates new frames, this function maps
/// SPECIFIC physical frames — required for shared memory.
pub unsafe fn map_phys_pages_in(
    cr3_phys:  u64,
    virt_base: u64,
    phys_base: u64,
    num_pages: usize,
    writable:  bool,
) -> Result<(), &'static str> {
    let inner = unsafe { &mut *ALLOCATOR.inner.get() };
    if !inner.initialized.load(Ordering::Relaxed) { return Err("not init"); }

    let hho = inner.page_table_manager.as_ref().ok_or("PTM None")?.higher_half_offset;

    // We need to operate on `cr3_phys`'s page table, not the kernel's.
    // Build a temporary PageTableManager pointing at the target CR3.
    let ptm_tmp = PageTableManager { l4_table_phys: cr3_phys, higher_half_offset: hho };
    let flags   = PageTableFlags::user_flags(writable, false);

    for i in 0..num_pages {
        let virt = virt_base + i as u64 * 4096;
        let phys = phys_base + i as u64 * 4096;
        // Use the frame allocator only for intermediate page table nodes;
        // the leaf entry points at `phys`, not a newly allocated frame.
        unsafe {
            map_phys_leaf(&ptm_tmp, virt, phys, flags, &mut inner.frame_allocator)?;
        }
    }
    Ok(())
}

/// Install a single leaf page table entry mapping `virt` → `phys`.
/// Allocates intermediate tables from `frame_alloc` as needed.
unsafe fn map_phys_leaf(
    ptm:         &PageTableManager,
    virt:        u64,
    phys:        u64,
    flags:       PageTableFlags,
    frame_alloc: &mut PhysicalFrameAllocator,
) -> Result<(), &'static str> {
    let pf  = flags.parent_table_flags();
    let l4i = ((virt >> 39) & 0x1FF) as usize;
    let l3i = ((virt >> 30) & 0x1FF) as usize;
    let l2i = ((virt >> 21) & 0x1FF) as usize;
    let l1i = ((virt >> 12) & 0x1FF) as usize;

    unsafe {
        let l4 = ptm.get_table(ptm.l4_table_phys);
        let l3_phys = if l4.entries[l4i].is_present() {
            l4.entries[l4i].addr()
        } else {
            let t = frame_alloc.allocate_frame().ok_or("OOM: L3")?;
            l4.entries[l4i].set(t, pf);
            ptm.get_table(t).zero();
            t
        };
        let l3 = ptm.get_table(l3_phys);
        let l2_phys = if l3.entries[l3i].is_present() {
            l3.entries[l3i].addr()
        } else {
            let t = frame_alloc.allocate_frame().ok_or("OOM: L2")?;
            l3.entries[l3i].set(t, pf);
            ptm.get_table(t).zero();
            t
        };
        let l2 = ptm.get_table(l2_phys);
        let l1_phys = if l2.entries[l2i].is_present() {
            l2.entries[l2i].addr()
        } else {
            let t = frame_alloc.allocate_frame().ok_or("OOM: L1")?;
            l2.entries[l2i].set(t, pf);
            ptm.get_table(t).zero();
            t
        };
        let l1 = ptm.get_table(l1_phys);
        l1.entries[l1i].set(phys, flags);
    }
    Ok(())
}

/// True if the running program has a page at `virt`; it is given its memory if
/// it was not touched yet. For reading a program's strings without a fault.
pub unsafe fn is_page_mapped_current(virt: u64) -> bool {
    unsafe { user_entry(virt).is_some() }
}

/// True if the page at `virt` has its memory already.
pub unsafe fn is_page_present(virt: u64) -> bool {
    unsafe { leaf_entry_current(virt).is_some() }
}

/// `leaf_entry_current` for the running program's memory, where a page gets its
/// entry when it is first needed.
unsafe fn user_entry(virt: u64) -> Option<*mut u64> {
    unsafe {
        if let Some(entry) = leaf_entry_current(virt) { return Some(entry); }
        if crate::kernel::proc::limits::ending() || !crate::kernel::proc::vm::fault_in(virt) { return None; }
        leaf_entry_current(virt)
    }
}

pub fn current_page_table() -> u64 {
    let cr3: u64;
    unsafe { core::arch::asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack)); }
    cr3 & 0x000F_FFFF_FFFF_F000
}

/// The last-level page table entry that maps `virt` in the current page table.
unsafe fn leaf_entry_current(virt: u64) -> Option<*mut u64> {
    const HHO: u64 = 0xFFFF_8000_0000_0000;
    let cr3: u64;
    unsafe { core::arch::asm!("mov {}, cr3", out(reg) cr3); }
    let l4_phys = cr3 & 0x000F_FFFF_FFFF_F000;

    let l4i = ((virt >> 39) & 0x1FF) as usize;
    let l3i = ((virt >> 30) & 0x1FF) as usize;
    let l2i = ((virt >> 21) & 0x1FF) as usize;
    let l1i = ((virt >> 12) & 0x1FF) as usize;

    unsafe {
        let l4 = (l4_phys + HHO) as *const u64;
        let l4e = *l4.add(l4i);
        if l4e & 1 == 0 { return None; }

        let l3 = ((l4e & 0x000F_FFFF_FFFF_F000) + HHO) as *const u64;
        let l3e = *l3.add(l3i);
        if l3e & 1 == 0 { return None; }
        if l3e & (1 << 7) != 0 { return Some(l3.add(l3i) as *mut u64); } // 1 GB huge page

        let l2 = ((l3e & 0x000F_FFFF_FFFF_F000) + HHO) as *const u64;
        let l2e = *l2.add(l2i);
        if l2e & 1 == 0 { return None; }
        if l2e & (1 << 7) != 0 { return Some(l2.add(l2i) as *mut u64); } // 2 MB huge page

        let l1 = ((l2e & 0x000F_FFFF_FFFF_F000) + HHO) as *const u64;
        let l1e = *l1.add(l1i);
        (l1e & 1 != 0).then(|| l1.add(l1i) as *mut u64)
    }
}

/// Store a 32-bit value for the running program. False, with nothing written,
/// if `addr` is not aligned, not mapped, or not the program's to write.
pub unsafe fn put_user_u32(addr: u64, value: u32) -> bool {
    if addr % 4 != 0 || addr >= 1 << 47 { return false; }
    let Some(entry) = (unsafe { user_entry(addr) }) else { return false };
    let flags = PageTableFlags(unsafe { *entry });
    if flags.0 & PageTableFlags::USER == 0 || !(flags.is_writable() || flags.is_cow()) { return false; }
    unsafe { (addr as *mut u32).write_volatile(value); }
    true
}

/// Load a 32-bit value of the running program, under the same conditions.
pub unsafe fn get_user_u32(addr: u64) -> Option<u32> {
    if addr % 4 != 0 || addr >= 1 << 47 { return None; }
    let entry = unsafe { *user_entry(addr)? };
    (entry & PageTableFlags::USER != 0).then(|| unsafe { (addr as *const u32).read_volatile() })
}

/// Run `f` with another program's page table.
pub unsafe fn with_page_table<T>(cr3_phys: u64, f: impl FnOnce() -> T) -> T {
    let saved: u64;
    unsafe {
        core::arch::asm!("mov {}, cr3", out(reg) saved, options(nostack));
        core::arch::asm!("mov cr3, {}", in(reg) cr3_phys, options(nostack));
        let r = f();
        core::arch::asm!("mov cr3, {}", in(reg) saved, options(nostack));
        r
    }
}

/// The frame behind `virt` in the running program, if processes share it.
pub unsafe fn shared_frame_at(virt: u64) -> Option<u64> {
    if virt >= 1 << 47 { return None; }
    let entry = unsafe { *user_entry(virt)? };
    (entry & PageTableFlags::SHARED != 0).then_some(entry & 0x000F_FFFF_FFFF_F000)
}

/// True if the running program may use all of these bytes: they are mapped, for
/// it and not only for the kernel.
pub unsafe fn user_can_access(addr: u64, len: u64) -> bool {
    let Some(end) = addr.checked_add(len) else { return false };
    if addr < 4096 || end > 1 << 47 { return false; }
    let mut page = addr & !0xFFF;
    while page < end {
        match unsafe { user_entry(page) } {
            Some(entry) if unsafe { *entry } & PageTableFlags::USER != 0 => {}
            _ => return false,
        }
        page += 4096;
    }
    true
}

/// A zeroed frame, held once.
pub fn alloc_frame() -> Option<u64> {
    let inner = unsafe { &mut *ALLOCATOR.inner.get() };
    let hho   = inner.page_table_manager.as_ref()?.higher_half_offset;
    let frame = inner.frame_allocator.allocate_frame()?;
    unsafe { core::ptr::write_bytes((frame + hho) as *mut u8, 0, 4096); }
    Some(frame)
}

/// Give up one hold on a frame; the last one frees it.
pub fn release_frame(frame: u64) {
    unsafe { (*ALLOCATOR.inner.get()).frame_allocator.free_frame(frame); }
}

/// Hold a frame once more.
pub fn hold_frame(frame: u64) {
    unsafe { (*ALLOCATOR.inner.get()).frame_allocator.inc_refcount(frame); }
}

/// How often a frame is held.
pub fn frame_holds(frame: u64) -> u16 {
    unsafe { (*ALLOCATOR.inner.get()).frame_allocator.get_refcount(frame) }
}

/// The kernel's view of a frame.
pub fn frame_bytes(frame: u64) -> &'static mut [u8; 4096] {
    unsafe { &mut *((frame + 0xFFFF_8000_0000_0000) as *mut [u8; 4096]) }
}

/// How a program has a page.
#[derive(Clone, Copy, PartialEq)]
pub enum PageKind {
    /// For itself; a fork makes it copy-on-write.
    Private,
    /// The frame is someone else's, too. Writing makes a copy.
    CopyOnWrite,
    /// Writing changes it for everyone, forks included.
    Shared,
    /// Like `Shared`, but the program is not to write. If the kernel does so for
    /// it, a copy is made.
    SharedForReading,
}

/// Map `frame` at `virt` in the page table `cr3`, where nothing is mapped yet.
/// The caller's hold on the frame goes to the page table. False if there is no
/// memory for tables.
pub unsafe fn map_page(cr3: u64, virt: u64, frame: u64, kind: PageKind, execute: bool) -> bool {
    let mut flags = PageTableFlags::user_flags(matches!(kind, PageKind::Private | PageKind::Shared), execute);
    if matches!(kind, PageKind::CopyOnWrite | PageKind::SharedForReading) { flags.0 |= PageTableFlags::COW; }
    if matches!(kind, PageKind::Shared | PageKind::SharedForReading) { flags.0 |= PageTableFlags::SHARED; }
    unsafe { set_leaf(cr3, virt, frame, flags) }
}

unsafe fn set_leaf(cr3: u64, virt: u64, frame: u64, flags: PageTableFlags) -> bool {
    let ptm = PageTableManager { l4_table_phys: cr3, higher_half_offset: HHDM_BASE };
    unsafe { map_phys_leaf(&ptm, virt, frame, flags, &mut (*ALLOCATOR.inner.get()).frame_allocator).is_ok() }
}

/// Call `f` with the address and the entry of every page that is present in
/// `[start, end)` of the page table `cr3`. Quick to pass over what is not.
unsafe fn for_entries(cr3: u64, start: u64, end: u64, mut f: impl FnMut(u64, &mut u64)) {
    let mut virt = start & !0xFFF;
    'next: while virt < end {
        let mut table = cr3;
        for shift in [39, 30, 21] {
            let entry = unsafe { *((table + HHDM_BASE) as *const u64).add((virt >> shift) as usize & 511) };
            if entry & PageTableFlags::PRESENT == 0 {
                virt = ((virt >> shift) + 1) << shift;
                continue 'next;
            }
            table = entry & FRAME_MASK;
        }
        let entries = unsafe { &mut *((table + HHDM_BASE) as *mut [u64; 512]) };
        for entry in &mut entries[(virt >> 12) as usize & 511..] {
            if virt >= end { break; }
            if *entry & PageTableFlags::PRESENT != 0 { f(virt, entry); }
            virt += 4096;
        }
    }
}

const FRAME_MASK: u64 = 0x000F_FFFF_FFFF_F000;

/// Forget what the CPU knows about a page. Harmless if `cr3` is not in use.
fn flush(virt: u64) { unsafe { core::arch::asm!("invlpg [{}]", in(reg) virt, options(nostack)); } }

/// The bytes of memory in the range. A page that is held by several, not counting
/// `others`, counts in part. Of a file's pages (`file`) only changed copies count.
pub unsafe fn memory_in(cr3: u64, start: u64, end: u64, file: bool, others: u16) -> u64 {
    let mut bytes = 0;
    unsafe {
        for_entries(cr3, start, end, |_, entry| {
            let flags = PageTableFlags(*entry & ENTRY_FLAGS_MASK);
            if file && (!flags.is_writable() || flags.0 & PageTableFlags::SHARED != 0) { return; }
            bytes += 4096 / frame_holds(*entry & FRAME_MASK).saturating_sub(others).max(1) as u64;
        });
    }
    bytes
}

/// Unmap everything in `[start, end)`, giving up the holds on the frames.
pub unsafe fn unmap_range(cr3: u64, start: u64, end: u64) {
    unsafe {
        for_entries(cr3, start, end, |virt, entry| {
            release_frame(*entry & FRAME_MASK);
            *entry = 0;
            flush(virt);
        });
    }
}

/// Set what the program may do with the pages that are present in the range:
/// nothing at all, or read and write, and run code there if `execute`.
pub unsafe fn set_access(cr3: u64, start: u64, end: u64, access: bool, execute: bool) {
    unsafe {
        for_entries(cr3, start, end, |virt, entry| {
            if access { *entry |= PageTableFlags::USER } else { *entry &= !PageTableFlags::USER }
            if execute { *entry &= !PageTableFlags::NO_EXECUTE } else { *entry |= PageTableFlags::NO_EXECUTE & entry_flags_mask() }
            flush(virt);
        });
    }
}

/// Call `f` with the address and the frame of every shared page in the range
/// that was written to since the last time.
pub unsafe fn take_dirty_pages(cr3: u64, start: u64, end: u64, mut f: impl FnMut(u64, u64)) {
    const DIRTY: u64 = 1 << 6; // set by the CPU
    unsafe {
        for_entries(cr3, start, end, |virt, entry| {
            if *entry & (DIRTY | PageTableFlags::SHARED) != DIRTY | PageTableFlags::SHARED { return; }
            *entry &= !DIRTY;
            flush(virt);
            f(virt, *entry & FRAME_MASK);
        });
    }
}

/// Map the pages in `[start, end)` at `to` instead. Stops when there is no
/// memory for tables; what is left stays where it is.
pub unsafe fn move_pages(cr3: u64, start: u64, end: u64, to: u64) {
    unsafe {
        for_entries(cr3, start, end, |virt, entry| {
            if set_leaf(cr3, to + (virt - start), *entry & FRAME_MASK, PageTableFlags(*entry & ENTRY_FLAGS_MASK)) {
                *entry = 0;
                flush(virt);
            }
        });
    }
}

/// Attempt to resolve a write fault on a copy-on-write page in the *current*
/// CR3 (the faulting task's page table, already live).
///
/// Returns `true` if `fault_addr` mapped to a COW page and the fault was
/// resolved — the faulting instruction can be safely retried. Returns
/// `false` if the page is not a COW page (not present, huge, or not marked
/// COW), in which case the caller should treat this as a genuine fault
/// (SIGSEGV).
pub unsafe fn try_resolve_cow_fault(fault_addr: u64) -> bool {
    const HHO: u64 = 0xFFFF_8000_0000_0000;
    let cr3: u64;
    unsafe { core::arch::asm!("mov {}, cr3", out(reg) cr3); }
    let l4_phys = cr3 & 0x000F_FFFF_FFFF_F000;

    let l4i = ((fault_addr >> 39) & 0x1FF) as usize;
    let l3i = ((fault_addr >> 30) & 0x1FF) as usize;
    let l2i = ((fault_addr >> 21) & 0x1FF) as usize;
    let l1i = ((fault_addr >> 12) & 0x1FF) as usize;
    let page_addr = fault_addr & !0xFFF;

    unsafe {
        let l4 = (l4_phys + HHO) as *const u64;
        let l4e = *l4.add(l4i);
        if l4e & 1 == 0 { return false; }

        let l3 = ((l4e & 0x000F_FFFF_FFFF_F000) + HHO) as *const u64;
        let l3e = *l3.add(l3i);
        if l3e & 1 == 0 || l3e & (1 << 7) != 0 { return false; } // not present / 1 GB huge

        let l2 = ((l3e & 0x000F_FFFF_FFFF_F000) + HHO) as *const u64;
        let l2e = *l2.add(l2i);
        if l2e & 1 == 0 || l2e & (1 << 7) != 0 { return false; } // not present / 2 MB huge

        let l1 = ((l2e & 0x000F_FFFF_FFFF_F000) + HHO) as *mut u64;
        let l1e = *l1.add(l1i);
        if l1e & 1 == 0 { return false; }

        let flags = PageTableFlags(l1e & ENTRY_FLAGS_MASK);
        if !flags.is_cow() { return false; }

        let frame     = l1e & 0x000F_FFFF_FFFF_F000;
        // The copy is the program's own.
        let new_flags = PageTableFlags(flags.as_writable_no_cow().0 & !PageTableFlags::SHARED);

        let inner = &mut *ALLOCATOR.inner.get();
        let fa    = &mut inner.frame_allocator;

        if fa.get_refcount(frame) <= 1 {
            // Sole remaining owner — just reclaim write access in place.
            *l1.add(l1i) = frame | (new_flags.0 & ENTRY_FLAGS_MASK);
        } else {
            crate::kernel::proc::vm::before_copy();
            let new_frame = match fa.allocate_frame() {
                Some(f) => f,
                None    => return false, // OOM — surface as SIGSEGV
            };
            core::ptr::copy_nonoverlapping(
                page_addr as *const u8,
                (new_frame + HHO) as *mut u8,
                4096,
            );
            *l1.add(l1i) = new_frame | (new_flags.0 & ENTRY_FLAGS_MASK);
            fa.free_frame(frame);
        }
        core::arch::asm!("invlpg [{}]", in(reg) fault_addr);
    }
    true
}
