//! Per-task vector registers. (x86: x86_64/fpu.rs)
//!
//! The kernel is compiled without them, so they always hold the state of the
//! last program that ran. The scheduler loads a program's state before it goes
//! on and saves it when it stops.

use core::arch::asm;

#[derive(Clone, Copy)]
#[repr(C, align(16))]
pub struct FpuState { pub v: [u128; 32], pub fpcr: u64, pub fpsr: u64 }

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

/// What a program is to see in the CPU's identification register `s3_0_c0_c{group}_{number}`,
/// which it may not read itself: only what `abilities` tells, too. `None`: it may not know.
pub fn id_register(group: u32, number: u32) -> Option<u64> {
    let fields = |at: &[u32]| at.iter().fold(0u64, |all, at| all | 0xF << at);
    let (all, shown): (u64, u64);
    unsafe {
        match (group, number) {
            (0, 0) => { asm!("mrs {}, midr_el1", out(reg) all, options(nomem, nostack, preserves_flags)); shown = u64::MAX; }
            (0, 5) => (all, shown) = (1 << 31, u64::MAX), // which core: as if there were one
            (0, 6) => (all, shown) = (0, 0),
            (4, 0) => {
                asm!("mrs {}, id_aa64pfr0_el1", out(reg) all, options(nomem, nostack, preserves_flags));
                return Some(all & fields(&[16, 20]) | 0x11);
            }
            (6, 0) => {
                asm!("mrs {}, id_aa64isar0_el1", out(reg) all, options(nomem, nostack, preserves_flags));
                shown = fields(&[4, 8, 12, 16, 20, 28, 32, 36, 40, 44, 48]);
            }
            (6, 1) => {
                asm!("mrs {}, id_aa64isar1_el1", out(reg) all, options(nomem, nostack, preserves_flags));
                shown = fields(&[0, 12, 16, 20]);
            }
            (1..=7, _) => (all, shown) = (0, 0),
            _ => return None,
        }
    }
    Some(all & shown)
}

/// What programs may use of this CPU, as bits with Linux's meanings (`AT_HWCAP`).
/// Not SVE and pointer signatures, which stay off.
pub fn abilities() -> u64 {
    let (features, more, kinds): (u64, u64, u64);
    unsafe {
        asm!("mrs {}, id_aa64isar0_el1", "mrs {}, id_aa64isar1_el1", "mrs {}, id_aa64pfr0_el1",
            out(reg) features, out(reg) more, out(reg) kinds, options(nomem, nostack, preserves_flags));
    }
    // (register, where its four bits are, the least value, the bit of Linux)
    let known = [
        (features,  4, 1,  3), (features,  4, 2,  4),                        // AES, PMULL
        (features,  8, 1,  5), (features, 12, 1,  6), (features, 12, 2, 21), // SHA1, SHA2, SHA512
        (features, 16, 1,  7), (features, 20, 2,  8), (features, 28, 1, 12), // CRC32, atomics, RDM
        (features, 32, 1, 17), (features, 36, 1, 18), (features, 40, 1, 19), // SHA3, SM3, SM4
        (features, 44, 1, 20), (features, 48, 1, 23),                        // dot product, FHM
        (more, 0, 1, 16), (more, 12, 1, 13), (more, 16, 1, 14), (more, 20, 1, 15), // DC CVAP, JSCVT, FCMA, LRCPC
    ];
    let field = |register: u64, at: u32| register >> at & 0xF;
    const CPUID: u64 = 1 << 11; // the registers above can be read
    let mut found = CPUID | known.iter().filter(|k| field(k.0, k.1) >= k.2).fold(0, |all, k| all | 1 << k.3);
    // These two have 0 for "yes" and 0xF for "no", and 1 for "half precision too".
    match field(kinds, 16) { 0 => found |= 1 << 0, 1 => found |= 1 << 0 | 1 << 9, _ => {} }
    match field(kinds, 20) { 0 => found |= 1 << 1, 1 => found |= 1 << 1 | 1 << 10, _ => {} }
    found
}
