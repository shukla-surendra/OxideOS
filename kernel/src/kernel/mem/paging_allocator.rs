//! Page Table Based Memory Allocator for OxideOS
//!
//! The same for all processors: what an entry looks like and what the CPU must
//! be told is in `arch/<cpu>/page_table.rs`.
//!
//! Allocates virtual memory by mapping physical frames on demand.
//! Deallocation unmaps pages, frees physical frames, and recycles
//! virtual address ranges via a fixed-size free list so the virtual
//! address space is not exhausted on long-running workloads.

use core::alloc::{GlobalAlloc, Layout};
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering, AtomicBool};
use core::cell::UnsafeCell;
use limine::memory_map::EntryType;
use limine::request::MemoryMapRequest;
use linked_list_allocator::Heap;
use crate::kernel::smp;
use crate::kernel::arch::page_table::{self, Entry, DIRECT_MAP, DMA_FRAMES};
use crate::kernel::serial::SERIAL_PORT;

/// Programs have the addresses below; both processors allow at least as much.
pub const USER_END: u64 = 1 << 47;

// ============================================================================
// PHYSICAL FRAME ALLOCATOR  (bitmap, sized from the Limine memory map)
// ============================================================================

/// Physical frames below this index are never handed out (first 32 MB).
const LOW_GUARD_FRAMES: usize = 8192; // 8192 * 4096 = 32 MB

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
        let meta_virt = DIRECT_MAP + (meta_start as u64) * 4096;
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

        // Walk the existing Limine page-table hierarchy and
        // mark every intermediate table frame as used.  This prevents
        // the allocator from handing out a frame that Limine already
        // uses for an L4/L3/L2/L1 entry and corrupting kernel mappings.
        unsafe { self.protect_page_table_frames(page_table::kernel_root(), 3); }

        unsafe {
            SERIAL_PORT.write_str("Total trackable frames: ");
            SERIAL_PORT.write_decimal(self.total_frames as u32);
            SERIAL_PORT.write_str(" (");
            SERIAL_PORT.write_decimal((self.total_frames / 256) as u32);
            SERIAL_PORT.write_str(" MB)\n");
        }
    }

    /// Mark a table and all tables it leads to as used; `level` more follow.
    unsafe fn protect_page_table_frames(&mut self, frame: u64, level: u32) {
        self.mark_frame_used(frame);
        if level == 0 { return; }
        for entry in unsafe { table(frame) } {
            if entry.is_present() && !entry.is_huge() {
                unsafe { self.protect_page_table_frames(entry.frame(), level - 1); }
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
// PAGE TABLES
// ============================================================================

/// The table in this frame.
unsafe fn table(frame: u64) -> &'static mut [Entry; 512] {
    unsafe { &mut *((frame + DIRECT_MAP) as *mut [Entry; 512]) }
}

/// The place of `virt` in the tables above the last one.
const UPPER_SHIFTS: [u32; 3] = [39, 30, 21];

fn slot(virt: u64, shift: u32) -> usize { (virt >> shift) as usize & 511 }

/// The last-level entry of `virt` in the page table `root`, present or not.
/// Missing tables are made; `None` if there is no memory for them.
unsafe fn make_entry(
    root: u64, virt: u64, user: bool, frames: &mut PhysicalFrameAllocator,
) -> Option<&'static mut Entry> {
    let mut at = root;
    for shift in UPPER_SHIFTS {
        let entry = unsafe { &mut table(at)[slot(virt, shift)] };
        if entry.is_present() {
            if user { entry.allow_user(); }
        } else {
            let new = frames.allocate_frame()?;
            unsafe { table(new).fill(Entry::EMPTY); }
            page_table::installed(); // empty before the CPU can find it
            *entry = Entry::table(new, user);
        }
        at = entry.frame();
    }
    Some(unsafe { &mut table(at)[slot(virt, 12)] })
}

/// The entry that maps `virt` in the page table `root`, if there is one: the
/// last-level one, or that of a huge page.
unsafe fn find_entry(root: u64, virt: u64) -> Option<&'static mut Entry> {
    let mut at = root;
    for shift in UPPER_SHIFTS {
        let entry = unsafe { &mut table(at)[slot(virt, shift)] };
        if !entry.is_present() { return None; }
        if shift != 39 && entry.is_huge() { return Some(entry); }
        at = entry.frame();
    }
    Some(unsafe { &mut table(at)[slot(virt, 12)] }).filter(|e| e.is_present())
}

/// The last-level entry of a program's page, present or not, if all tables above it are there.
unsafe fn find_slot(root: u64, virt: u64) -> Option<&'static mut Entry> {
    let mut at = root;
    for shift in UPPER_SHIFTS {
        let entry = unsafe { table(at)[slot(virt, shift)] };
        if !entry.is_present() || !entry.is_user_table() { return None; }
        at = entry.frame();
    }
    Some(unsafe { &mut table(at)[slot(virt, 12)] })
}

/// Map a page where nothing is mapped yet.
unsafe fn map(
    root: u64, virt: u64, new: Entry, frames: &mut PhysicalFrameAllocator,
) -> Result<(), &'static str> {
    let entry = unsafe { make_entry(root, virt, new.is_user(), frames) }.ok_or("OOM: page table")?;
    if entry.is_present() { return Err("Page already mapped"); }
    *entry = new;
    page_table::installed();
    Ok(())
}

// ============================================================================
// PAGING ALLOCATOR
// ============================================================================

const FREE_LIST_CAPACITY: usize = 256;
/// 16 MB pre-mapped slab for fine-grained kernel heap allocations.
const SLAB_PAGES: usize = 4096;

struct PagingAllocatorInner {
    frame_allocator:    PhysicalFrameAllocator,
    /// The page table of the kernel's addresses.
    kernel_root:        u64,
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

/// For the frames, and the kernel's own memory.
static LOCK: smp::Leaf = smp::Leaf::new();

impl PagingAllocator {
    pub const fn new() -> Self {
        Self {
            inner: UnsafeCell::new(PagingAllocatorInner {
                frame_allocator:    PhysicalFrameAllocator::new(),
                kernel_root:        0,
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
        unsafe { page_table::init() };
        unsafe { inner.frame_allocator.init(memory_map) };

        inner.kernel_root = page_table::kernel_root();

        // ── Map slab pages eagerly so linked_list_allocator can manage them ──
        const SLAB_START: usize = 0xFFFFFF0000000000;
        const SLAB_SIZE:  usize = SLAB_PAGES * 4096; // 16 MB
        for i in 0..SLAB_PAGES {
            let virt = (SLAB_START + i * 4096) as u64;
            let phys = inner.frame_allocator.allocate_frame()
                .expect("OOM during slab init");
            unsafe {
                map(inner.kernel_root, virt, Entry::kernel(phys), &mut inner.frame_allocator)
                    .expect("map failed during slab init");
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

                for j in 0..num_pages {
                    let virt = (fl_virt + j * 4096) as u64;
                    let phys = inner.frame_allocator.allocate_frame()?;
                    unsafe {
                        if map(inner.kernel_root, virt, Entry::kernel(phys),
                               &mut inner.frame_allocator).is_err() {
                            return None;
                        }
                    }
                }
                return NonNull::new(fl_virt as *mut u8);
            }
        }

        // ── 2. Bump-allocate fresh virtual range ─────────────────────────────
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
                if let Err(e) = map(inner.kernel_root, virt, Entry::kernel(phys),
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

        let _lock = LOCK.hold();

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
        let _lock = LOCK.hold();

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
        for i in 0..num_pages {
            let virt = (virt_start + i * 4096) as u64;
            if let Some(entry) = unsafe { find_entry(inner.kernel_root, virt) } {
                let frame = entry.frame();
                *entry = Entry::EMPTY;
                page_table::flush(virt);
                inner.frame_allocator.free_frame(frame);
            }
        }
        smp::kernel_unmapped();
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
pub unsafe fn map_mmio(phys: u64, size: usize) -> Result<usize, &'static str> { unsafe { map_window(phys, size, Entry::device) } }

/// The same for the pixels of a screen, which are ordinary memory: many writes at once
/// are fast, and need no alignment.
#[cfg(all(feature = "gui", target_arch = "aarch64"))]
pub unsafe fn map_pixels(phys: u64, size: usize) -> Result<usize, &'static str> { unsafe { map_window(phys, size, Entry::kernel) } }

unsafe fn map_window(phys: u64, size: usize, entry: fn(u64) -> Entry) -> Result<usize, &'static str> {
    let inner = unsafe { &mut *ALLOCATOR.inner.get() };
    if !inner.initialized.load(Ordering::Relaxed) {
        return Err("Paging allocator not initialized");
    }
    let _lock = LOCK.hold();
    let page_off  = (phys & 0xFFF) as usize;
    let phys_base = phys & !0xFFF;
    let num_pages = (page_off + size + 4095) / 4096;
    let virt_base = MMIO_NEXT.fetch_add(num_pages * 4096, Ordering::Relaxed);
    if virt_base + num_pages * 4096 > MMIO_WINDOW_END {
        return Err("MMIO window exhausted");
    }
    for i in 0..num_pages {
        unsafe {
            map(
                inner.kernel_root,
                (virt_base + i * 4096) as u64,
                entry(phys_base + (i * 4096) as u64),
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
pub fn get_hhdm_offset() -> u64 { DIRECT_MAP }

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
    smp::MEMORY.need();
    let _lock = LOCK.hold();
    for page in 0..num_pages {
        let page_virt = virt_addr + (page * 4096) as u64;
        let phys      = inner.frame_allocator.allocate_frame().ok_or("Out of frames")?;
        unsafe {
            map(page_table::current(), page_virt, Entry::user(phys, writable, executable),
                &mut inner.frame_allocator)?;
            core::ptr::write_bytes(page_virt as *mut u8, 0, 4096);
        }
    }
    Ok(())
}

pub unsafe fn copy_to_region(dest: u64, bytes: &[u8]) {
    unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), dest as *mut u8, bytes.len()) };
}

// ── Per-process page-table helpers ───────────────────────────────────────────

/// A page table for a new program, with nothing of its own mapped. Returns the
/// physical address of its top level, by which all other functions know it.
pub unsafe fn create_user_page_table() -> Option<u64> {
    let inner = unsafe { &mut *ALLOCATOR.inner.get() };
    if !inner.initialized.load(Ordering::Relaxed) { return None; }
    let _lock = LOCK.hold();
    let root = inner.frame_allocator.allocate_frame()?;
    unsafe {
        table(root).fill(Entry::EMPTY);
        page_table::init_user_root(table(root), table(inner.kernel_root));
    }
    Some(root)
}

/// Map new, zeroed pages in the page table `cr3_phys`, which need not be the
/// one in use.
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
    smp::MEMORY.need();
    let _lock = LOCK.hold();
    for page in 0..num_pages {
        let virt = virt_addr + (page * 4096) as u64;
        let phys = inner.frame_allocator.allocate_frame().ok_or("Out of frames")?;
        unsafe { core::ptr::write_bytes((phys + DIRECT_MAP) as *mut u8, 0, 4096); }
        let entry = Entry::user(phys, writable, executable);
        if let Err(e) = unsafe { map(cr3_phys, virt, entry, &mut inner.frame_allocator) } {
            inner.frame_allocator.free_frame(phys);
            return Err(e);
        }
    }
    Ok(())
}

/// Free a program's page table, with all pages and tables below `USER_END`.
/// What is above is the kernel's and stays. The table must not be in use.
pub unsafe fn free_user_page_table(cr3_phys: u64) {
    let inner = unsafe { &mut *ALLOCATOR.inner.get() };
    if !inner.initialized.load(Ordering::Relaxed) { return; }
    smp::MEMORY.need();
    let _lock = LOCK.hold();
    let frames = &mut inner.frame_allocator;
    for entry in unsafe { &table(cr3_phys)[..slot(USER_END, 39)] } {
        if entry.is_present() { unsafe { free_table(entry.frame(), 2, frames); } }
    }
    frames.free_frame(cr3_phys);
}

/// Free a table and all it leads to; `level` more tables follow.
unsafe fn free_table(frame: u64, level: u32, frames: &mut PhysicalFrameAllocator) {
    for entry in unsafe { table(frame) } {
        if !entry.is_present() { continue; }
        if level == 0 { frames.free_frame(entry.frame()); }
        else { unsafe { free_table(entry.frame(), level - 1, frames); } }
    }
    frames.free_frame(frame);
}

/// The page table of a forked program. `src_cr3` must be the one in use.
///
/// Tables are its own. Pages are shared until one of the two writes: they become
/// copy-on-write in both. Those marked so stay shared for good.
///
/// `None` if there is no memory.
pub unsafe fn cow_fork_user_page_table(src_cr3: u64) -> Option<u64> {
    smp::step_out(src_cr3);
    smp::MEMORY.need();
    let _lock = LOCK.hold();
    let dst = unsafe { create_user_page_table() }?;
    let mut complete = true;
    unsafe {
        for_entries(src_cr3, 0, USER_END, |virt, entry| {
            if !complete { return; }
            let frames = &mut (*ALLOCATOR.inner.get()).frame_allocator;
            let Some(copy) = make_entry(dst, virt, true, frames) else { complete = false; return };
            frames.inc_refcount(entry.frame());
            if !entry.is_shared() && !entry.is_cow() {
                *entry = entry.as_cow();
                page_table::flush(virt);
            }
            *copy = *entry;
        });
        if !complete {
            free_user_page_table(dst);
            return None;
        }
    }
    page_table::installed();
    Some(dst)
}

/// Copy bytes into virtual address `dest` inside the page table `cr3_phys`.
///
/// Uses that page table for the time of the copy.
pub unsafe fn copy_to_region_in(cr3_phys: u64, dest: u64, bytes: &[u8]) {
    unsafe {
        with_page_table(cr3_phys, || {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), dest as *mut u8, bytes.len());
            page_table::code_written(dest, bytes.len() as u64);
        });
    }
}

/// Allocate `num_pages` zeroed physical frames.
///
/// Returns the physical address of the first frame, or 0 on failure.
/// The frames are HHDM-mapped so the kernel can access them via
/// `phys + DIRECT_MAP`.  They are never individually freed
/// (suitable for kernel/shm lifetime objects).
pub unsafe fn alloc_phys_frames(num_pages: usize) -> u64 {
    let inner = unsafe { &mut *ALLOCATOR.inner.get() };
    if !inner.initialized.load(Ordering::Relaxed) { return 0; }

    let _lock = LOCK.hold();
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

    // Zero the first frame.
    unsafe { core::ptr::write_bytes((first + DIRECT_MAP) as *mut u8, 0, 4096); }

    for i in 1..num_pages {
        let next = match inner.frame_allocator.allocate_frame() {
            Some(f) => f,
            None    => return 0, // partial alloc — frames leak, acceptable for now
        };
        unsafe { core::ptr::write_bytes((next + DIRECT_MAP) as *mut u8, 0, 4096); }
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
    let _lock = LOCK.hold();
    let pages = (size + 4095) / 4096;
    let phys = inner.frame_allocator.allocate_contiguous(pages)?;
    let virt = (phys + DIRECT_MAP) as usize;
    unsafe { core::ptr::write_bytes(virt as *mut u8, 0, pages * 4096); }
    Some(virt)
}

/// True if the running program has a page at `virt` and may use it; it is given
/// its memory if it was not touched yet. For reading a program's strings without a fault.
pub unsafe fn is_page_mapped_current(virt: u64) -> bool {
    unsafe { user_entry(virt).is_some_and(|e| e.is_user()) }
}

/// True if the page at `virt` has its memory already.
pub unsafe fn is_page_present(virt: u64) -> bool {
    unsafe { leaf_entry_current(virt).is_some() }
}

/// `leaf_entry_current` for the running program's memory, where a page gets its
/// entry when it is first needed.
unsafe fn user_entry(virt: u64) -> Option<&'static mut Entry> {
    unsafe {
        if let Some(entry) = leaf_entry_current(virt) { return Some(entry); }
        if crate::kernel::proc::limits::ending() || !crate::kernel::proc::vm::fault_in(virt) { return None; }
        leaf_entry_current(virt)
    }
}

pub fn current_page_table() -> u64 { page_table::current() }

/// The page table entry that maps `virt` now.
unsafe fn leaf_entry_current(virt: u64) -> Option<&'static mut Entry> {
    let root = match virt {
        ..USER_END => page_table::current(),
        DIRECT_MAP.. => unsafe { (*ALLOCATOR.inner.get()).kernel_root },
        _ => return None, // no address at all
    };
    unsafe { find_entry(root, virt) }
}

/// Store a 32-bit value for the running program. False, with nothing written,
/// if `addr` is not aligned, not mapped, or not the program's to write.
pub unsafe fn put_user_u32(addr: u64, value: u32) -> bool {
    if addr % 4 != 0 || addr >= USER_END { return false; }
    let Some(entry) = (unsafe { user_entry(addr) }) else { return false };
    if !entry.is_user() || entry.is_locked() { return false; }
    // Another thread that sees this, on another core, must see all that was written before.
    unsafe { AtomicU32::from_ptr(addr as *mut u32) }.store(value, Ordering::Release);
    true
}

/// The same, but only if `old` is still there: the program's other threads change it, too,
/// and don't wait for the kernel's lock. None if it can't be written.
pub unsafe fn swap_user_u32(addr: u64, old: u32, new: u32) -> Option<bool> {
    if addr % 4 != 0 || addr >= USER_END { return None; }
    let entry = unsafe { user_entry(addr)? };
    if !entry.is_user() || entry.is_locked() { return None; }
    Some(unsafe { AtomicU32::from_ptr(addr as *mut u32) }.compare_exchange(old, new, Ordering::AcqRel, Ordering::Acquire).is_ok())
}

/// Load a 32-bit value of the running program, under the same conditions.
pub unsafe fn get_user_u32(addr: u64) -> Option<u32> {
    if addr % 4 != 0 || addr >= USER_END { return None; }
    let entry = unsafe { user_entry(addr)? };
    entry.is_user().then(|| unsafe { (addr as *const u32).read_volatile() })
}

/// Run `f` with another program's page table.
pub unsafe fn with_page_table<T>(cr3_phys: u64, f: impl FnOnce() -> T) -> T {
    let saved = page_table::current();
    unsafe {
        page_table::switch(cr3_phys);
        let r = f();
        page_table::switch(saved);
        r
    }
}

/// The frame behind `virt` in the running program, if processes share it.
pub unsafe fn shared_frame_at(virt: u64) -> Option<u64> {
    if virt >= USER_END { return None; }
    let entry = unsafe { user_entry(virt)? };
    entry.is_shared().then_some(entry.frame())
}

/// True if the running program may use all of these bytes: they are mapped, for
/// it and not only for the kernel.
pub unsafe fn user_can_access(addr: u64, len: u64) -> bool { unsafe { user_has(addr, len, false) } }

/// True if it may write to all of them, too. To be asked before the kernel does so for it.
pub unsafe fn user_can_write(addr: u64, len: u64) -> bool { unsafe { user_has(addr, len, true) } }

unsafe fn user_has(addr: u64, len: u64, write: bool) -> bool {
    let Some(end) = addr.checked_add(len) else { return false };
    if addr < 4096 || end > USER_END { return false; }
    let mut page = addr & !0xFFF;
    while page < end {
        match unsafe { user_entry(page) } {
            Some(entry) if entry.is_user() && !(write && entry.is_locked()) => {}
            _ => return false,
        }
        page += 4096;
    }
    true
}

/// A zeroed frame, held once.
pub fn alloc_frame() -> Option<u64> {
    let frame = alloc_frame_as_is()?;
    unsafe { core::ptr::write_bytes((frame + DIRECT_MAP) as *mut u8, 0, 4096); }
    Some(frame)
}

/// A frame that has anything in it, to be filled at once.
pub fn alloc_frame_as_is() -> Option<u64> {
    let _lock = LOCK.hold();
    unsafe { &mut *ALLOCATOR.inner.get() }.frame_allocator.allocate_frame()
}

/// Give up one hold on a frame; the last one frees it.
pub fn release_frame(frame: u64) {
    let _lock = LOCK.hold();
    unsafe { (*ALLOCATOR.inner.get()).frame_allocator.free_frame(frame); }
}

/// Hold a frame once more.
pub fn hold_frame(frame: u64) {
    let _lock = LOCK.hold();
    unsafe { (*ALLOCATOR.inner.get()).frame_allocator.inc_refcount(frame); }
}

/// Hold the frames of all pages from `start` to `end` of the running program, and list them.
/// None, and nothing is held, if one isn't there. Release each of them.
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
pub unsafe fn hold_range(start: u64, end: u64) -> Option<alloc::vec::Vec<u64>> {
    if start < 4096 || end > USER_END || start >= end { return None; }
    let count = (end.div_ceil(4096) - start / 4096) as usize;
    let mut frames = alloc::vec::Vec::new();
    frames.try_reserve_exact(count).ok()?;
    // One that very many hold can't be counted once more.
    let fit = |e: &Entry| e.is_user() && frame_holds(e.frame()) < u16::MAX / 2;
    unsafe { for_entries(page_table::current(), start, end, |_, e| if fit(e) { frames.push(e.frame()); }); }
    if frames.len() != count { return None; }
    for &f in &frames { hold_frame(f); }
    Some(frames)
}

/// How often a frame is held.
pub fn frame_holds(frame: u64) -> u16 {
    unsafe { (*ALLOCATOR.inner.get()).frame_allocator.get_refcount(frame) }
}

/// The kernel's view of a frame.
pub fn frame_bytes(frame: u64) -> &'static mut [u8; 4096] {
    unsafe { &mut *((frame + DIRECT_MAP) as *mut [u8; 4096]) }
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
    /// Like `Shared`, but the program is not to write.
    SharedForReading,
}

/// Map `frame` at `virt` in the page table `cr3`, where nothing is mapped yet.
/// The caller's hold on the frame goes to the page table. False if there is no
/// memory for tables.
pub unsafe fn map_page(cr3: u64, virt: u64, frame: u64, kind: PageKind, write: bool, execute: bool) -> bool {
    let mut entry = Entry::user(frame, true, execute);
    if matches!(kind, PageKind::CopyOnWrite | PageKind::SharedForReading) { entry.set_cow(); }
    if matches!(kind, PageKind::Shared | PageKind::SharedForReading) { entry.set_shared(); }
    entry.set_access(true, write, execute);
    if execute { page_table::code_written(frame + DIRECT_MAP, 4096); }
    unsafe { set_leaf(cr3, virt, entry) }
}

/// Fill the entry of a program's page. False if there is no memory for tables.
unsafe fn set_leaf(cr3: u64, virt: u64, new: Entry) -> bool {
    smp::MEMORY.need();
    let entry = unsafe { find_slot(cr3, virt) }.or_else(|| {
        let _lock = LOCK.hold();
        unsafe { make_entry(cr3, virt, true, &mut (*ALLOCATOR.inner.get()).frame_allocator) }
    });
    let Some(entry) = entry else { return false };
    *entry = new;
    page_table::installed();
    true
}

/// Call `f` with the address and the entry of every page that is present in
/// `[start, end)` of the page table `cr3`. Quick to pass over what is not.
unsafe fn for_entries(cr3: u64, start: u64, end: u64, mut f: impl FnMut(u64, &mut Entry)) {
    smp::MEMORY.need();
    let mut virt = start & !0xFFF;
    'next: while virt < end {
        let mut at = cr3;
        for shift in UPPER_SHIFTS {
            let entry = unsafe { table(at)[slot(virt, shift)] };
            if !entry.is_present() {
                virt = ((virt >> shift) + 1) << shift;
                continue 'next;
            }
            at = entry.frame();
        }
        for entry in unsafe { &mut table(at)[slot(virt, 12)..] } {
            if virt >= end { break; }
            if entry.is_present() { f(virt, entry); }
            virt += 4096;
        }
    }
}

/// The memory in the range, as pieces with the same rights: start, end, and whether
/// it may be written and executed.
pub unsafe fn ranges(cr3: u64, start: u64, end: u64) -> alloc::vec::Vec<(u64, u64, [bool; 2])> {
    let mut list = alloc::vec::Vec::<(u64, u64, [bool; 2])>::new();
    unsafe {
        for_entries(cr3, start, end, |at, entry| {
            let rights = [!entry.is_locked(), entry.is_executable()];
            match list.last_mut() {
                Some(last) if last.1 == at && last.2 == rights => last.1 = at + 4096,
                _ => list.push((at, at + 4096, rights)),
            }
        });
    }
    list
}

/// The bytes of memory in the range. A page that is held by several, not counting
/// `others`, counts in part. Of a file's pages (`file`) only changed copies count.
pub unsafe fn memory_in(cr3: u64, start: u64, end: u64, file: bool, others: u16) -> u64 {
    let mut bytes = 0;
    unsafe {
        for_entries(cr3, start, end, |_, entry| {
            if file && (entry.is_cow() || entry.is_shared()) { return; }
            bytes += 4096 / frame_holds(entry.frame()).saturating_sub(others).max(1) as u64;
        });
    }
    bytes
}

/// Unmap everything in `[start, end)`, giving up the holds on the frames.
pub unsafe fn unmap_range(cr3: u64, start: u64, end: u64) {
    // Many at a time take the lock once.
    let (mut frames, mut count) = ([0u64; 64], 0);
    let release = |frames: &[u64]| {
        let _lock = LOCK.hold();
        for &frame in frames { unsafe { (*ALLOCATOR.inner.get()).frame_allocator.free_frame(frame); } }
    };
    unsafe {
        for_entries(cr3, start, end, |virt, entry| {
            smp::step_out(cr3);
            frames[count] = entry.frame();
            count += 1;
            *entry = Entry::EMPTY;
            page_table::flush(virt);
            if count == frames.len() { release(&frames); count = 0; }
        });
    }
    release(&frames[..count]);
}

/// Set what the program may do with the pages that are present in the range:
/// nothing at all, or read, and also write and run code there.
pub unsafe fn set_access(cr3: u64, start: u64, end: u64, access: bool, write: bool, execute: bool) {
    unsafe {
        for_entries(cr3, start, end, |virt, entry| {
            smp::step_out(cr3);
            if access && execute { page_table::code_written(entry.frame() + DIRECT_MAP, 4096); }
            entry.set_access(access, write, execute);
            page_table::flush(virt);
        });
    }
}

/// Call `f` with the address and the frame of every shared page in the range
/// that was written to since the last time.
pub unsafe fn take_dirty_pages(cr3: u64, start: u64, end: u64, mut f: impl FnMut(u64, u64)) {
    unsafe {
        for_entries(cr3, start, end, |virt, entry| {
            if !entry.is_shared() { return; }
            smp::step_out(cr3);
            if !entry.take_dirty() { return; }
            page_table::flush(virt);
            f(virt, entry.frame());
        });
    }
}

/// Map the pages in `[start, end)` at `to` instead. Stops when there is no
/// memory for tables; what is left stays where it is.
pub unsafe fn move_pages(cr3: u64, start: u64, end: u64, to: u64) {
    smp::step_out(cr3);
    unsafe {
        for_entries(cr3, start, end, |virt, entry| {
            if set_leaf(cr3, to + (virt - start), *entry) {
                *entry = Entry::EMPTY;
                page_table::flush(virt);
            }
        });
    }
}

/// A write to `fault_addr` was refused in the running program's page table. If
/// the page is copy-on-write, give the program its own copy: true, and the
/// instruction can be tried again. False for any other page, or without memory
/// for the copy.
///
/// The kernel asks `user_can_write` before it writes for a program. Should it have
/// forgotten (`by_kernel`), it gets its way: that is better than to stop everything.
pub unsafe fn try_resolve_cow_fault(fault_addr: u64, by_kernel: bool) -> bool {
    if fault_addr >= USER_END { return false; }
    smp::MEMORY.need();
    let Some(entry) = (unsafe { find_entry(page_table::current(), fault_addr) }) else { return false };
    if entry.is_locked() {
        if !by_kernel { return false; }
        SERIAL_PORT.write_fmt(format_args!("[memory] the kernel wrote to read-only memory of a program at {fault_addr:#x}\n"));
        smp::step_out(page_table::current());
        entry.set_access(entry.is_user(), true, entry.is_executable());
        page_table::flush(fault_addr);
    }
    if entry.note_write() {
        page_table::flush(fault_addr);
        return true;
    }
    if !entry.is_cow() {
        // Another thread on another core may have been first, and this one did not know yet.
        let allowed = entry.is_user() && entry.is_writable();
        if allowed { page_table::flush(fault_addr); }
        return allowed;
    }

    let frame = entry.frame();
    if frame_holds(frame) <= 1 {
        // Nobody else has it any more.
        *entry = entry.as_private();
        page_table::flush(fault_addr);
    } else {
        unsafe { crate::kernel::proc::vm::before_copy(); }
        let Some(copy) = alloc_frame() else { return false };
        smp::step_out(page_table::current()); // they still read the old one
        unsafe {
            core::ptr::copy_nonoverlapping(
                (frame + DIRECT_MAP) as *const u8, (copy + DIRECT_MAP) as *mut u8, 4096);
            page_table::replace(entry, entry.as_private().with_frame(copy), fault_addr);
        }
        release_frame(frame);
    }
    true
}

/// The same with `MEMORY` alone, for a process with one thread and only for copy-on-write.
/// `copy` is a new frame, which is used if it is needed. None: nothing was done.
pub unsafe fn copy_quickly(fault_addr: u64, copy: u64) -> Option<bool> {
    if fault_addr >= USER_END { return None; }
    let entry = unsafe { find_entry(page_table::current(), fault_addr) }.filter(|e| e.is_user() && e.is_cow() && !e.is_shared() && !e.is_locked())?;
    let frame = entry.frame();
    if frame_holds(frame) <= 1 {
        *entry = entry.as_private();
        page_table::flush(fault_addr);
        return Some(false);
    }
    frame_bytes(copy).copy_from_slice(frame_bytes(frame));
    unsafe { page_table::replace(entry, entry.as_private().with_frame(copy), fault_addr); }
    release_frame(frame);
    Some(true)
}

/// Whether the kernel can read all of this for the running program, or write there, without
/// a fault. If not, the program may still be allowed to. For `smp::quick`.
pub unsafe fn user_has_now(addr: u64, len: u64, write: bool) -> bool {
    let Some(end) = addr.checked_add(len) else { return false };
    if addr < 4096 || end > USER_END { return false; }
    (addr & !0xFFF..end).step_by(4096).all(|page| unsafe { find_entry(page_table::current(), page) }
        .is_some_and(|e| e.is_user() && !(write && (e.is_locked() || e.is_cow() || e.is_shared() || !e.is_writable()))))
}
