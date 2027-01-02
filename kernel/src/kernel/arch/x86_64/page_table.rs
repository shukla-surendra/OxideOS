//! Page tables as this processor wants them: the bits of an entry, the table in
//! use, and what must be done after a change. What to map is decided in
//! `mem/paging_allocator.rs`, which is the same for all processors.

use core::arch::asm;
use core::sync::atomic::{AtomicBool, Ordering};
use crate::kernel::serial::SERIAL_PORT;

/// All physical memory is mapped from here on.
pub const DIRECT_MAP: u64 = 0xFFFF_8000_0000_0000;
/// Frames that devices with 32-bit addresses can reach (4 GB).
pub const DMA_FRAMES: usize = 1 << 20;

const PRESENT:       u64 = 1 << 0;
const WRITABLE:      u64 = 1 << 1;
const USER:          u64 = 1 << 2;
/// Together they make a page uncacheable, which device registers need.
const WRITE_THROUGH: u64 = 1 << 3;
const CACHE_DISABLE: u64 = 1 << 4;
/// Set by the CPU at the first write.
const DIRTY:         u64 = 1 << 6;
/// In upper levels: the entry maps 2 MB or 1 GB itself.
const HUGE:          u64 = 1 << 7;
// The CPU ignores bits 9 to 11.
const COW:           u64 = 1 << 9;
const SHARED:        u64 = 1 << 10;
const LOCKED:        u64 = 1 << 11;
const NO_EXECUTE:    u64 = 1 << 63;

const FRAME: u64 = 0x000F_FFFF_FFFF_F000;

/// Bit 63 may only be set once EFER.NXE is; before, it causes a fault.
static NX_ENABLED: AtomicBool = AtomicBool::new(false);

/// An entry of a table of any level.
#[derive(Clone, Copy, PartialEq)]
#[repr(transparent)]
pub struct Entry(u64);

impl Entry {
    pub const EMPTY: Self = Self(0);

    /// Leads to a table of the next level.
    pub fn table(frame: u64, user: bool) -> Self {
        Self(frame & FRAME | PRESENT | WRITABLE | if user { USER } else { 0 })
    }
    /// A page of the kernel's own memory.
    pub fn kernel(frame: u64) -> Self { Self(frame & FRAME | PRESENT | WRITABLE) }
    /// Registers of a device, for the kernel.
    pub fn device(frame: u64) -> Self {
        let mut e = Self(frame & FRAME | PRESENT | WRITABLE | WRITE_THROUGH | CACHE_DISABLE);
        e.set(NO_EXECUTE, NX_ENABLED.load(Ordering::Relaxed));
        e
    }
    /// A program's page.
    pub fn user(frame: u64, write: bool, execute: bool) -> Self {
        let mut e = Self(frame & FRAME | PRESENT);
        e.set_access(true, write, execute);
        e
    }

    pub fn is_present(self) -> bool { self.0 & PRESENT != 0 }
    /// In an upper level: maps memory itself, no table follows.
    pub fn is_huge(self) -> bool { self.0 & HUGE != 0 }
    pub fn is_user(self) -> bool { self.0 & USER != 0 }
    /// In an upper level: programs may pass.
    pub fn is_user_table(self) -> bool { self.is_user() }
    pub fn is_writable(self) -> bool { self.0 & WRITABLE != 0 }
    /// The first write is to make a copy.
    pub fn is_cow(self) -> bool { self.0 & COW != 0 }
    /// Belongs to several programs for good: a fork shares it, too.
    pub fn is_shared(self) -> bool { self.0 & SHARED != 0 }
    /// The program is not to write, whatever else is true of the page.
    pub fn is_locked(self) -> bool { self.0 & LOCKED != 0 }
    pub fn is_executable(self) -> bool { self.0 & NO_EXECUTE == 0 }
    pub fn frame(self) -> u64 { self.0 & FRAME }

    pub fn with_frame(self, frame: u64) -> Self { Self(self.0 & !FRAME | frame & FRAME) }
    /// Not to be written any more, but copied then.
    pub fn as_cow(self) -> Self { Self(self.0 & !WRITABLE | COW) }
    /// The program's own, to be written.
    pub fn as_private(self) -> Self { Self((self.0 | WRITABLE) & !(COW | SHARED)) }

    /// For an upper level: programs may pass. The page itself still decides.
    pub fn allow_user(&mut self) { self.0 |= USER; }
    pub fn set_cow(&mut self) { self.0 |= COW; }
    pub fn set_shared(&mut self) { self.0 |= SHARED; }
    /// What the program may do. A page to be copied first waits for that all the same.
    pub fn set_access(&mut self, access: bool, write: bool, execute: bool) {
        self.set(USER, access);
        self.set(LOCKED, !write);
        self.set(WRITABLE, write && !self.is_cow());
        self.set(NO_EXECUTE, !execute && NX_ENABLED.load(Ordering::Relaxed));
    }
    /// Was the page written to since the last call?
    pub fn take_dirty(&mut self) -> bool {
        let dirty = self.0 & DIRTY != 0;
        self.0 &= !DIRTY;
        dirty
    }
    /// A write was refused. True if only to let us know; here the CPU notes writes.
    pub fn note_write(&mut self) -> bool { false }

    fn set(&mut self, bits: u64, on: bool) {
        if on { self.0 |= bits } else { self.0 &= !bits }
    }
}

static KERNEL: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// The table that was in use at boot.
pub fn kernel_table() -> u64 { KERNEL.load(Ordering::Relaxed) }

/// Prepare the CPU. Limine normally switched NXE on already.
pub unsafe fn init() {
    use core::arch::x86_64::__cpuid;
    KERNEL.store(current(), Ordering::Relaxed);
    if __cpuid(0x8000_0000).eax < 0x8000_0001 || __cpuid(0x8000_0001).edx & (1 << 20) == 0 {
        unsafe { SERIAL_PORT.write_str("[paging] NX not supported; pages stay executable\n") };
        return;
    }
    NX_ENABLED.store(true, Ordering::Relaxed);
    unsafe {
        allow_no_execute();
        SERIAL_PORT.write_str("[paging] EFER.NXE enabled\n");
    }
}

/// Let this core know the bit that forbids to execute a page.
pub unsafe fn allow_no_execute() {
    const IA32_EFER: u32 = 0xC000_0080;
    const EFER_NXE:  u64 = 1 << 11;
    if !NX_ENABLED.load(Ordering::Relaxed) { return; }
    unsafe {
        let (lo, hi): (u32, u32);
        asm!("rdmsr", in("ecx") IA32_EFER, out("eax") lo, out("edx") hi,
             options(nomem, nostack, preserves_flags));
        let efer = ((hi as u64) << 32) | lo as u64 | EFER_NXE;
        asm!("wrmsr", in("ecx") IA32_EFER, in("eax") efer as u32, in("edx") (efer >> 32) as u32,
             options(nomem, nostack, preserves_flags));
    }
}

/// The table in use for the kernel's addresses. Call it at boot, when the only
/// table is the kernel's.
pub fn kernel_root() -> u64 { current() }

/// The table in use for programs' addresses.
pub fn current() -> u64 {
    let cr3: u64;
    unsafe { asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack, preserves_flags)); }
    cr3 & FRAME
}

/// Use another program's table.
pub unsafe fn switch(root: u64) {
    unsafe { asm!("mov cr3, {}", in(reg) root, options(nostack, preserves_flags)); }
}

/// Prepare the table of a new program: it holds the kernel's half, too.
pub unsafe fn init_user_root(table: &mut [Entry; 512], kernel: &[Entry; 512]) {
    table[256..].copy_from_slice(&kernel[256..]);
}

/// Entries that were empty have been filled. The CPU does not remember empty
/// ones, so only the compiler must be kept from writing them later.
#[inline]
pub fn installed() { core::sync::atomic::compiler_fence(Ordering::SeqCst); }

/// Instructions were written to memory. The CPU notices by itself; ARM does not.
pub fn code_written(_at: u64, _len: u64) {}

/// Forget what the CPU knows about a page. Harmless if it knows nothing.
#[inline]
pub fn flush(virt: u64) {
    unsafe { asm!("invlpg [{}]", in(reg) virt, options(nostack, preserves_flags)); }
}

/// Change an entry that is in use to another frame.
pub unsafe fn replace(entry: &mut Entry, new: Entry, virt: u64) {
    unsafe { (entry as *mut Entry).write_volatile(new); }
    flush(virt);
}
