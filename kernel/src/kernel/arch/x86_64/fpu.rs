//! Per-task x87/SSE/AVX register state.
//!
//! The kernel is compiled without SSE, so these registers always hold the
//! state of the last user task that ran. The scheduler loads a task's state
//! before entering ring 3 and saves it when the task gives up the CPU.
//!
//! AVX is on if the processor has it. AVX-512 stays off: programs look for that, and
//! its registers would take 2 KB more for each task.

use core::arch::asm;
use core::sync::atomic::{AtomicBool, Ordering};

/// An FXSAVE image, and behind it what XSAVE adds: a header and the upper halves
/// of the AVX registers.
#[derive(Clone, Copy)]
#[repr(C, align(64))]
pub struct FpuState([u8; 512 + 64 + 256]);

/// The parts that are saved: x87, SSE, AVX.
const PARTS: u32 = 0b111;
static AVX: AtomicBool = AtomicBool::new(false);

/// The kernel must not execute what belongs to a program (SMEP).
pub unsafe fn keep_kernel_out() {
    unsafe { asm!("mov {r}, cr4", "or {r}, {smep}", "mov cr4, {r}", r = out(reg) _, smep = const 1 << 20, options(nomem, nostack)); }
}

/// Let programs use SSE, and AVX if there is any.
pub unsafe fn init() {
    const OSFXSR: u64 = 1 << 9;
    const OSXMMEXCPT: u64 = 1 << 10; // #XF for unmasked SSE FP exceptions
    const OSXSAVE: u64 = 1 << 18;
    unsafe {
        let has = core::arch::x86_64::__cpuid(1).ecx;
        let avx = has >> 26 & 1 != 0 && has >> 28 & 1 != 0;
        let mut cr4: u64;
        asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack, preserves_flags));
        // The firmware may have left it on. Without us saving AVX, no program may use it.
        cr4 = cr4 & !OSXSAVE | OSFXSR | OSXMMEXCPT | if avx { OSXSAVE } else { 0 };
        asm!("mov cr4, {}", in(reg) cr4, options(nomem, nostack, preserves_flags));
        if avx { asm!("xsetbv", in("ecx") 0, in("eax") PARTS, in("edx") 0, options(nomem, nostack, preserves_flags)); }
        AVX.store(avx, Ordering::Relaxed);
    }
}

pub fn has_avx() -> bool { AVX.load(Ordering::Relaxed) }

impl FpuState {
    /// What a new program starts with: all exceptions masked, registers zero.
    /// The header says that nothing was saved, which is the same.
    pub const fn new() -> Self {
        let mut s = [0u8; 832];
        s[0] = 0x7F; s[1] = 0x03;   // FCW   = 0x037F
        s[24] = 0x80; s[25] = 0x1F; // MXCSR = 0x1F80
        Self(s)
    }

    /// Make an image that a program wrote loadable: the CPU refuses unknown MXCSR bits,
    /// and a header with anything but the parts that we use.
    pub fn sanitize(&mut self) {
        self.0[26..28].fill(0);
        self.0[512] &= PARTS as u8;
        self.0[513..576].fill(0);
    }

    /// Copy the CPU's registers into this image.
    #[inline]
    pub unsafe fn save(this: *mut Self) {
        unsafe {
            if has_avx() { asm!("xsave64 [{}]", in(reg) this, in("eax") PARTS, in("edx") 0, options(nostack)); }
            else { asm!("fxsave64 [{}]", in(reg) this, options(nostack)); }
        }
    }

    /// Load the CPU's registers from this image.
    #[inline]
    pub unsafe fn load(this: *const Self) {
        unsafe {
            if has_avx() { asm!("xrstor64 [{}]", in(reg) this, in("eax") PARTS, in("edx") 0, options(nostack)); }
            else { asm!("fxrstor64 [{}]", in(reg) this, options(nostack)); }
        }
    }
}
