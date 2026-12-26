//! Per-task x87/SSE register state.
//!
//! The kernel is compiled without SSE, so these registers always hold the
//! state of the last user task that ran. The scheduler loads a task's state
//! before entering ring 3 and saves it when the task gives up the CPU.

/// An FXSAVE image.
#[derive(Clone, Copy)]
#[repr(C, align(16))]
pub struct FpuState([u8; 512]);

impl FpuState {
    /// What a new program starts with: all exceptions masked, registers zero.
    pub const fn new() -> Self {
        let mut s = [0u8; 512];
        s[0] = 0x7F; s[1] = 0x03;   // FCW   = 0x037F
        s[24] = 0x80; s[25] = 0x1F; // MXCSR = 0x1F80
        Self(s)
    }

    /// Make an image that a program wrote loadable: the CPU refuses unknown MXCSR bits.
    pub fn sanitize(&mut self) { self.0[26..28].fill(0); }

    /// Copy the CPU's registers into this image.
    #[inline]
    pub unsafe fn save(this: *mut Self) {
        #[cfg(target_arch = "x86_64")]
        unsafe { core::arch::asm!("fxsave64 [{}]", in(reg) this, options(nostack)); }
        #[cfg(not(target_arch = "x86_64"))]
        let _ = this;
    }

    /// Load the CPU's registers from this image.
    #[inline]
    pub unsafe fn load(this: *const Self) {
        #[cfg(target_arch = "x86_64")]
        unsafe { core::arch::asm!("fxrstor64 [{}]", in(reg) this, options(nostack)); }
        #[cfg(not(target_arch = "x86_64"))]
        let _ = this;
    }
}
