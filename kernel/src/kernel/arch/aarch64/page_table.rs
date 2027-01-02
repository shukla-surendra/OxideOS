//! Page tables as this processor wants them: the bits of an entry, the table in
//! use, and what must be done after a change. What to map is decided in
//! `mem/paging_allocator.rs`, which is the same for all processors.
//!
//! The kernel has a table of its own (`TTBR1_EL1`, which the bootloader made), and
//! each program another (`TTBR0_EL1`). While no program runs, that is an empty one.

use core::arch::asm;
use core::sync::atomic::{AtomicU64, Ordering};
use crate::kernel::serial::SERIAL_PORT;

/// All physical memory is mapped from here on.
pub const DIRECT_MAP: u64 = 0xFFFF_0000_0000_0000;
/// Frames that devices can reach: all, our drivers give them 64-bit addresses.
pub const DMA_FRAMES: usize = usize::MAX;

const VALID:       u64 = 1 << 0;
/// In upper levels: a table follows; clear, the entry maps memory itself. In the
/// last level it must be set.
const TABLE:       u64 = 1 << 1;
/// From here, which byte of `MAIR_EL1` says what kind of memory it is.
const KIND_SHIFT:  u32 = 2;
const USER:        u64 = 1 << 6;
const READ_ONLY:   u64 = 1 << 7;
/// Kept the same in the caches of all CPUs.
const COHERENT:    u64 = 0b11 << 8;
/// Without this, the first access is a fault.
const ACCESSED:    u64 = 1 << 10;
/// Belongs to one program: forgotten when another table is used.
const NOT_GLOBAL:  u64 = 1 << 11;
const KERNEL_NO_EXECUTE: u64 = 1 << 53;
const USER_NO_EXECUTE:   u64 = 1 << 54;
// The CPU ignores bits 55 to 58.
const COW:         u64 = 1 << 55;
const SHARED:      u64 = 1 << 56;
const LOCKED:      u64 = 1 << 57;

/// In upper levels: whatever the entries below say, programs can neither run code
/// there nor read or write.
const CLOSED: u64 = 1 << 60 | 1 << 61;

const FRAME: u64 = 0x0000_FFFF_FFFF_F000;

/// `KIND_SHIFT` bits for memory and for device registers.
static MEMORY: AtomicU64 = AtomicU64::new(0);
static DEVICE: AtomicU64 = AtomicU64::new(0);

/// An entry of a table of any level.
///
/// The CPU does not note that a page was written to. So a shared page is
/// `READ_ONLY` until the first write, which is a fault: see [`Entry::note_write`].
#[derive(Clone, Copy, PartialEq)]
#[repr(transparent)]
pub struct Entry(u64);

impl Entry {
    pub const EMPTY: Self = Self(0);

    /// Leads to a table of the next level. The pages decide who may use them.
    pub fn table(frame: u64, _user: bool) -> Self { Self(frame & FRAME | VALID | TABLE) }
    /// A page of the kernel's own memory.
    pub fn kernel(frame: u64) -> Self {
        Self(frame & FRAME | VALID | TABLE | ACCESSED | COHERENT | MEMORY.load(Ordering::Relaxed)
             | KERNEL_NO_EXECUTE | USER_NO_EXECUTE)
    }
    /// Registers of a device, for the kernel.
    pub fn device(frame: u64) -> Self {
        Self(frame & FRAME | VALID | TABLE | ACCESSED | DEVICE.load(Ordering::Relaxed)
             | KERNEL_NO_EXECUTE | USER_NO_EXECUTE)
    }
    /// A program's page.
    pub fn user(frame: u64, write: bool, execute: bool) -> Self {
        let mut e = Self::kernel(frame);
        e.set(NOT_GLOBAL, true);
        e.set_access(true, write, execute);
        e
    }

    pub fn is_present(self) -> bool { self.0 & VALID != 0 }
    /// In an upper level: maps memory itself, no table follows.
    pub fn is_huge(self) -> bool { self.0 & (VALID | TABLE) == VALID }
    pub fn is_user(self) -> bool { self.0 & USER != 0 }
    /// In an upper level: programs may pass. Here they always may.
    pub fn is_user_table(self) -> bool { true }
    pub fn is_writable(self) -> bool { self.0 & READ_ONLY == 0 || self.awaits_write() }
    /// The first write is to make a copy.
    pub fn is_cow(self) -> bool { self.0 & COW != 0 }
    /// Belongs to several programs for good: a fork shares it, too.
    pub fn is_shared(self) -> bool { self.0 & SHARED != 0 }
    pub fn frame(self) -> u64 { self.0 & FRAME }
    /// The program is not to write, whatever else is true of the page.
    pub fn is_locked(self) -> bool { self.0 & LOCKED != 0 }
    pub fn is_executable(self) -> bool { self.0 & USER_NO_EXECUTE == 0 }

    pub fn with_frame(self, frame: u64) -> Self { Self(self.0 & !FRAME | frame & FRAME) }
    /// Not to be written any more, but copied then.
    pub fn as_cow(self) -> Self { Self(self.0 | READ_ONLY | COW) }
    /// The program's own, to be written.
    pub fn as_private(self) -> Self { Self(self.0 & !(READ_ONLY | COW | SHARED)) }

    /// For an upper level: programs may pass. Here they always may.
    pub fn allow_user(&mut self) {}
    pub fn set_cow(&mut self) { self.0 |= COW | READ_ONLY; }
    pub fn set_shared(&mut self) { self.0 |= SHARED | READ_ONLY; }
    /// What the program may do. A page it may not read must be marked as not
    /// executable, too: else it could still run code there. Pages that are shared or to
    /// be copied first wait for the first write all the same.
    pub fn set_access(&mut self, access: bool, write: bool, execute: bool) {
        self.set(USER, access);
        self.set(LOCKED, !write);
        self.set(READ_ONLY, !write || self.0 & (COW | SHARED) != 0);
        self.set(USER_NO_EXECUTE, !(access && execute));
    }
    /// Was the page, a shared one, written to since the last call?
    pub fn take_dirty(&mut self) -> bool {
        let dirty = self.0 & READ_ONLY == 0;
        self.0 |= READ_ONLY;
        dirty
    }
    /// A write was refused. True if only to let us know, and it may go on now.
    pub fn note_write(&mut self) -> bool {
        let wait = self.awaits_write();
        if wait { self.0 &= !READ_ONLY; }
        wait
    }

    fn awaits_write(self) -> bool { self.0 & (SHARED | COW | READ_ONLY | LOCKED) == SHARED | READ_ONLY }

    fn set(&mut self, bits: u64, on: bool) {
        if on { self.0 |= bits } else { self.0 &= !bits }
    }
}

#[repr(align(4096))]
struct Table(#[allow(dead_code)] [Entry; 512]);
/// For the time when no program runs.
static NO_PROGRAM: Table = Table([Entry::EMPTY; 512]);

macro_rules! read { ($reg:literal) => {{
    let value: u64;
    unsafe { asm!(concat!("mrs {}, ", $reg), out(reg) value, options(nomem, nostack, preserves_flags)); }
    value
}} }

/// Prepare the CPU. The kernel's half stays as the bootloader set it.
pub unsafe fn init() {
    const TCR_CLEAR: u64 = 0xFFFF       // all about the programs' half, set below
        | 1 << 22                       // the number of a table (ASID) is in TTBR0
        | 1 << 37 | 1 << 39 | 1 << 40   // the CPU must not ignore or change bits by itself
        | 1 << 41 | 1 << 42;            // it must heed CLOSED, below
    const TCR_SET: u64 = 16             // 48-bit addresses, in pages of 4 KB
        | 0b01 << 8 | 0b01 << 10 | 0b11 << 12; // the tables are ordinary, cached memory

    let mair = read!("mair_el1");
    let kind = |fits: fn(u8) -> bool| (0..8).find(|i| fits((mair >> (i * 8)) as u8));
    let memory = kind(|k| k == 0xFF).expect("no cached memory in MAIR_EL1");
    let device = kind(|k| k == 0x00 || k == 0x04).expect("no device memory in MAIR_EL1");
    MEMORY.store(memory << KIND_SHIFT, Ordering::Relaxed);
    DEVICE.store(device << KIND_SHIFT, Ordering::Relaxed);

    let tcr = read!("tcr_el1");
    assert!((tcr >> 16) & 0x3F == 16 && (tcr >> 30) & 0b11 == 0b10,
            "the kernel's half is not in 4 KB pages with 48-bit addresses");
    // The bootloader maps the kernel's code so that programs can't read it, but
    // they could run it.
    let kernel = unsafe { &mut *((kernel_root() + DIRECT_MAP) as *mut [Entry; 512]) };
    for entry in kernel.iter_mut().filter(|e| e.is_present()) { entry.0 |= CLOSED; }

    TCR.store(tcr & !TCR_CLEAR | TCR_SET, Ordering::Relaxed);
    unsafe {
        init_core();
        SERIAL_PORT.write_fmt(format_args!(
            "[paging] MAIR {mair:#x}: memory {memory}, device {device}; TCR {:#x}\n", read!("tcr_el1")));
    }
}

/// How the first core uses page tables, which the others do in the same way.
static TCR: AtomicU64 = AtomicU64::new(0);

/// Each core does this for itself.
pub unsafe fn init_core() {
    unsafe {
        asm!(
            "dsb ishst",
            "msr ttbr0_el1, {none}",
            "isb",
            "msr tcr_el1, {tcr}",
            "isb",
            "tlbi vmalle1",
            "dsb nsh",
            "isb",
            none = in(reg) no_program(), tcr = in(reg) TCR.load(Ordering::Relaxed),
            options(nostack, preserves_flags),
        );
    }
}

/// The table in use for the kernel's addresses.
pub fn kernel_root() -> u64 { read!("ttbr1_el1") & FRAME }

/// The table in use for programs' addresses.
pub fn current() -> u64 { read!("ttbr0_el1") & FRAME }

/// The table for when no program runs.
pub fn no_program() -> u64 {
    translate(&raw const NO_PROGRAM as u64, Access::KernelRead).expect("the kernel is mapped")
}

/// Use another program's table.
pub unsafe fn switch(root: u64) {
    unsafe {
        asm!(
            "msr ttbr0_el1, {}",
            "isb",
            "tlbi aside1, xzr", // all tables have the number 0
            "dsb nsh",
            "isb",
            in(reg) root, options(nostack, preserves_flags),
        );
    }
}

/// Prepare the table of a new program: it holds nothing of the kernel.
pub unsafe fn init_user_root(_table: &mut [Entry; 512], _kernel: &[Entry; 512]) {}

/// Entries that were empty have been filled. The CPU does not remember empty
/// ones, but must have written the new ones before it uses them.
#[inline]
pub fn installed() {
    unsafe { asm!("dsb ishst", "isb", options(nostack, preserves_flags)); }
}

/// Forget what the CPU knows about a page. Harmless if it knows nothing.
#[inline]
pub fn flush(virt: u64) {
    unsafe {
        asm!("dsb ishst", "tlbi vaae1is, {}", "dsb ish", "isb",
             in(reg) (virt >> 12) & ((1 << 44) - 1), options(nostack, preserves_flags));
    }
}

/// Instructions were written to memory, here at any address that maps it. The CPU
/// reads them through another cache, which must not have older ones.
pub fn code_written(at: u64, len: u64) {
    let line = 4u64 << ((read!("ctr_el0") >> 16) & 0xF);
    let mut a = at & !(line - 1);
    unsafe {
        while a < at + len {
            asm!("dc cvau, {}", in(reg) a, options(nostack, preserves_flags));
            a += line;
        }
        asm!("dsb ish", "ic ialluis", "dsb ish", "isb", options(nostack, preserves_flags));
    }
}

/// Change an entry that is in use to another frame. The CPU must never know both,
/// so the page is gone for a moment.
pub unsafe fn replace(entry: &mut Entry, new: Entry, virt: u64) {
    if new.is_executable() { code_written(new.frame() + DIRECT_MAP, 4096); }
    unsafe {
        (entry as *mut Entry).write_volatile(Entry::EMPTY);
        flush(virt);
        (entry as *mut Entry).write_volatile(new);
    }
    installed();
}

/// Who wants to do what.
#[derive(Clone, Copy)]
pub enum Access { KernelRead, UserRead, UserWrite }

/// The physical address behind `virt`, if the CPU would allow this access now.
pub fn translate(virt: u64, access: Access) -> Option<u64> {
    unsafe {
        match access {
            Access::KernelRead => asm!("at s1e1r, {}", in(reg) virt, options(nostack, preserves_flags)),
            Access::UserRead   => asm!("at s1e0r, {}", in(reg) virt, options(nostack, preserves_flags)),
            Access::UserWrite  => asm!("at s1e0w, {}", in(reg) virt, options(nostack, preserves_flags)),
        }
        asm!("isb", options(nostack, preserves_flags));
    }
    let result = read!("par_el1");
    (result & 1 == 0).then_some(result & FRAME | virt & 0xFFF)
}

/// Check the allocator with a page table for a program that does not exist. What
/// a program could do is asked of the CPU. Says what went wrong.
pub unsafe fn self_test() -> Result<(), &'static str> {
    use crate::kernel::paging_allocator::{self as pa, PageKind};
    use Access::*;
    const DATA: u64 = 0x40_0000;
    const CODE: u64 = 0x7F_FFFF_F000; // the last page before another table is needed
    const FILE: u64 = 0x5000_0000_0000;

    fn check(ok: bool, what: &'static str) -> Result<(), &'static str> { ok.then_some(()).ok_or(what) }
    let may = |virt, access| translate(virt, access).is_some();
    let frame = |virt| translate(virt, KernelRead);

    // The kernel's heap: more than fits its first 16 MB, so pages of its own.
    let big = alloc::vec![0x5Au8; 17 << 20];
    let at = big.as_ptr() as u64;
    check(frame(at).is_some() && big.iter().step_by(4096).all(|&b| b == 0x5A), "heap: large block")?;
    check(!may(at, UserRead), "heap: open to programs")?;
    drop(big);
    check(frame(at).is_none(), "heap: still mapped when freed")?;

    let before = pa::frame_stats().0;
    unsafe {
        let program = pa::create_user_page_table().ok_or("no page table")?;
        pa::map_user_region_in(program, DATA, 2, true, false)?;
        pa::map_user_region_in(program, CODE, 1, false, true)?;
        let file = pa::alloc_frame().ok_or("no frame")?;
        check(pa::map_page(program, FILE, file, PageKind::Shared, true, false), "map: shared page")?;
        check(frame(DATA).is_none(), "map: seen without the program's table")?;

        let mut forked = 0;
        pa::with_page_table(program, || {
            let data = DATA as *mut u64;
            data.write_volatile(1234);
            let old = frame(DATA).ok_or("map: page missing")?;
            check(((old + DIRECT_MAP) as *const u64).read_volatile() == 1234, "map: wrong frame")?;
            check(may(DATA, UserRead) && may(DATA + 4096, UserWrite), "map: closed to the program")?;
            check(may(CODE, UserRead) && !may(CODE, UserWrite), "map: code can be written")?;
            check(!may(DATA + 8192, UserRead), "map: too much")?;

            forked = pa::cow_fork_user_page_table(program).ok_or("fork: no memory")?;
            check(!may(DATA, UserWrite) && pa::frame_holds(old) == 2, "fork: page not shared")?;
            check(pa::try_resolve_cow_fault(DATA, false), "fork: no copy made")?;
            check(may(DATA, UserWrite) && frame(DATA) != Some(old), "fork: not a copy")?;
            check(data.read_volatile() == 1234 && pa::frame_holds(old) == 1, "fork: bad copy")?;
            data.write_volatile(5678);
            check(!pa::try_resolve_cow_fault(CODE, false), "fork: code can be written")?;

            // A write to a shared page is noticed, once.
            let written = || { let mut n = 0; pa::take_dirty_pages(program, FILE, FILE + 4096, |_, _| n += 1); n };
            check(!may(FILE, UserWrite) && written() == 0, "shared: written from the start")?;
            check(pa::try_resolve_cow_fault(FILE, false) && may(FILE, UserWrite), "shared: can't be written")?;
            check(written() == 1 && written() == 0 && !may(FILE, UserWrite), "shared: write not noticed")?;
            check(frame(FILE) == Some(file), "shared: was copied")?;

            pa::set_access(program, DATA, DATA + 4096, true, false, false);
            check(may(DATA, UserRead) && !may(DATA, UserWrite) && !pa::try_resolve_cow_fault(DATA, false), "protect: can be written")?;
            check(!pa::user_can_write(DATA, 8) && pa::user_can_write(DATA + 4096, 8), "protect: the kernel would write")?;
            pa::set_access(program, DATA, DATA + 4096, false, false, false);
            check(!may(DATA, UserRead) && may(DATA + 4096, UserRead), "protect: wrong pages")?;
            pa::set_access(program, DATA, DATA + 4096, true, true, false);
            check(may(DATA, UserWrite), "protect: not taken back")?;
            pa::move_pages(program, DATA, DATA + 4096, DATA + 0x10_0000);
            check(frame(DATA).is_none() && frame(DATA + 0x10_0000).is_some(), "move: page not there")?;
            pa::unmap_range(program, 0, pa::USER_END);
            check(![DATA + 0x10_0000, DATA + 4096, CODE, FILE].iter().any(|&v| frame(v).is_some()), "unmap: page left")
        })?;
        pa::with_page_table(forked, || {
            check((DATA as *const u64).read_volatile() == 1234 && frame(FILE) == Some(file), "fork: child changed")
        })?;
        pa::free_user_page_table(program);
        pa::free_user_page_table(forked);
    }
    check(frame(DATA).is_none(), "free: page left")?;
    check(pa::frame_stats().0 == before, "free: frames lost")
}
