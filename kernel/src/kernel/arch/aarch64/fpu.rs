//! Per-task vector registers. (x86: x86_64/fpu.rs)
//!
//! The kernel is compiled without them, so they always hold the state of the
//! last program that ran. The scheduler loads a program's state before it goes
//! on and saves it when it stops.

use core::arch::asm;

#[derive(Clone, Copy)]
#[repr(C, align(16))]
pub struct FpuState { v: [u128; 32], fpcr: u64, fpsr: u64 }

const _: () = assert!(size_of::<FpuState>() == 528);

/// `stp` or `ldp` for all of v0 to v31, two at a time.
macro_rules! all_vectors { ($what:literal) => { concat!(
    ".arch_extension fp\n.arch_extension simd\n",
    $what, " q0,  q1,  [{0}, #0]\n",   $what, " q2,  q3,  [{0}, #32]\n",
    $what, " q4,  q5,  [{0}, #64]\n",  $what, " q6,  q7,  [{0}, #96]\n",
    $what, " q8,  q9,  [{0}, #128]\n", $what, " q10, q11, [{0}, #160]\n",
    $what, " q12, q13, [{0}, #192]\n", $what, " q14, q15, [{0}, #224]\n",
    $what, " q16, q17, [{0}, #256]\n", $what, " q18, q19, [{0}, #288]\n",
    $what, " q20, q21, [{0}, #320]\n", $what, " q22, q23, [{0}, #352]\n",
    $what, " q24, q25, [{0}, #384]\n", $what, " q26, q27, [{0}, #416]\n",
    $what, " q28, q29, [{0}, #448]\n", $what, " q30, q31, [{0}, #480]\n",
    ".arch_extension nosimd\n.arch_extension nofp",
) } }

impl FpuState {
    /// What a new program starts with.
    pub const fn new() -> Self { Self { v: [0; 32], fpcr: 0, fpsr: 0 } }

    /// Copy the CPU's registers into this one.
    pub unsafe fn save(this: *mut Self) {
        unsafe {
            asm!(all_vectors!("stp"), in(reg) this, options(nostack, preserves_flags));
            let (fpcr, fpsr): (u64, u64);
            asm!(".arch_extension fp", "mrs {}, fpcr", "mrs {}, fpsr", ".arch_extension nofp", out(reg) fpcr, out(reg) fpsr, options(nomem, nostack, preserves_flags));
            (*this).fpcr = fpcr;
            (*this).fpsr = fpsr;
        }
    }

    /// Load the CPU's registers from this one.
    pub unsafe fn load(this: *const Self) {
        unsafe {
            asm!(all_vectors!("ldp"), in(reg) this, options(readonly, nostack, preserves_flags));
            asm!(".arch_extension fp", "msr fpcr, {}", "msr fpsr, {}", ".arch_extension nofp", in(reg) (*this).fpcr, in(reg) (*this).fpsr, options(nomem, nostack, preserves_flags));
        }
    }
}
