//! GICv3/v4 interrupt controller, as found in VMware Fusion and in QEMU with
//! `gic-version=3`. `gic.rs` picks between this and the GICv2 code.
//!
//! Compared with a GICv2, the CPU interface is reached through system registers
//! instead of MMIO, and a CPU's private interrupts (INTIDs 0-31, including the
//! timer) are configured in that CPU's own **redistributor**. The ACPI `MADT`
//! table says where the distributor and redistributors are.
//!
//! Only private interrupts are supported; no driver uses a shared one yet.

use core::arch::asm;
use core::sync::atomic::{AtomicU64, Ordering};

use super::pci::{find_table, mmio};
use super::timer;
use crate::kernel::smp::{self, MAX_CORES};

// Distributor.
const GICD_CTLR: u64 = 0x000;
const GICD_TYPER: u64 = 0x004;
const GICD_ICENABLER: u64 = 0x180;
/// Affinity routing and both interrupt groups on.
const GICD_CTLR_ON: u32 = 1 << 4 | 0b11;
const GICD_CTLR_BUSY: u32 = 1 << 31;

// Redistributor: a control frame, then a 64 KB frame for INTIDs 0-31.
const GICR_TYPER: u64 = 0x008;
const GICR_WAKER: u64 = 0x014;
const WAKER_SLEEP: u32 = 1 << 1;
const WAKER_ASLEEP: u32 = 1 << 2;
const GICR_PRIVATE: u64 = 0x1_0000;
const GICR_IGROUPR0: u64 = GICR_PRIVATE + 0x080;
const GICR_ISENABLER0: u64 = GICR_PRIVATE + 0x100;
const GICR_ICENABLER0: u64 = GICR_PRIVATE + 0x180;
const GICR_ICPENDR0: u64 = GICR_PRIVATE + 0x280;
const GICR_IPRIORITYR: u64 = GICR_PRIVATE + 0x400;
const GICR_STRIDE_V3: u64 = 0x2_0000;
const GICR_STRIDE_V4: u64 = 0x4_0000;

const DEFAULT_PRIORITY: u32 = 0xA0A0_A0A0;

/// Each core's redistributor; 0 until [`init`] or [`init_core`] succeeds there.
static REDIST: [AtomicU64; MAX_CORES] = [const { AtomicU64::new(0) }; MAX_CORES];

unsafe fn read(addr: u64) -> u32 { unsafe { (addr as *const u32).read_volatile() } }
unsafe fn write(addr: u64, v: u32) { unsafe { (addr as *mut u32).write_volatile(v) } }

/// Wait up to 100 ms for the hardware to catch up.
unsafe fn settle(done: impl Fn() -> bool) -> bool {
    let start = unsafe { timer::get_ticks() };
    while !done() {
        if unsafe { timer::get_ticks() }.wrapping_sub(start) > 10 { return false; }
        core::hint::spin_loop();
    }
    true
}

/// Distributor address and this CPU's redistributor, from the MADT. None if
/// the machine has no GICv3, or its registers aren't mapped.
unsafe fn locate() -> Option<(u64, u64)> {
    unsafe {
        let madt = find_table(b"APIC")?;
        let end = madt + ((madt + 4) as *const u32).read_unaligned() as u64;
        let u64_at = |at: u64| (at as *const u64).read_unaligned();
        let mpidr: u64;
        asm!("mrs {}, mpidr_el1", out(reg) mpidr, options(nomem, nostack, preserves_flags));
        // Aff3 sits apart from Aff2-0 in MPIDR, but next to them in GICR_TYPER.
        let affinity = (mpidr >> 32 & 0xFF) << 24 | mpidr & 0xFF_FFFF;

        let (mut dist, mut redist) = (None, None);
        let mut at = madt + 44;
        while at + 2 <= end {
            let (kind, len) = (*(at as *const u8), *((at + 1) as *const u8) as u64);
            if len < 2 || at + len > end { break; }
            match kind {
                // Distributor, with the GIC version (0 = unstated).
                0x0C if len >= 24 && *((at + 20) as *const u8) >= 3 => dist = mmio(u64_at(at + 8), 0x1_0000),
                // A CPU, which may give its own redistributor.
                0x0B if len >= 76 && u64_at(at + 68) == mpidr & 0xFF_00FF_FFFF => {
                    redist = redist.or(mmio(u64_at(at + 60), GICR_STRIDE_V3));
                }
                // A range of redistributors, one per CPU.
                0x0E if len >= 16 => {
                    let size = ((at + 12) as *const u32).read_unaligned() as u64;
                    if let Some(base) = mmio(u64_at(at + 4), size) {
                        let mut r = base;
                        while r + GICR_STRIDE_V3 <= base + size {
                            // In one piece: the controller of a Mac's virtual machines says 0 to half of it.
                            let typer = ((r + GICR_TYPER) as *const u64).read_volatile();
                            if typer >> 32 == affinity { redist = Some(r); break; }
                            if typer & 1 << 4 != 0 { break; } // last one
                            r += if typer & 1 << 1 != 0 { GICR_STRIDE_V4 } else { GICR_STRIDE_V3 };
                        }
                    }
                }
                _ => {}
            }
            at += len;
        }
        Some((dist?, redist?))
    }
}

/// Bring the controller up with every interrupt disabled. Returns the number
/// of INTIDs, or None if there is no GICv3 we can use.
pub unsafe fn init() -> Option<u32> {
    unsafe {
        let (dist, redist) = locate()?;
        if !use_registers() { return None; }

        // Distributor: disable whatever the firmware left enabled.
        let blocks = (read(dist + GICD_TYPER) & 0x1F) + 1;
        write(dist + GICD_CTLR, 0);
        settle(|| read(dist + GICD_CTLR) & GICD_CTLR_BUSY == 0);
        for block in 1..blocks as u64 { write(dist + GICD_ICENABLER + block * 4, !0); }
        write(dist + GICD_CTLR, GICD_CTLR_ON);
        settle(|| read(dist + GICD_CTLR) & GICD_CTLR_BUSY == 0);

        init_private(redist).then_some((32 * blocks).min(1020))
    }
}

/// The same for another core, once the first has done its part.
pub unsafe fn init_core() -> bool {
    unsafe { locate().is_some_and(|(_, redist)| use_registers() && init_private(redist)) }
}

/// System-register access must be on before touching the CPU interface.
unsafe fn use_registers() -> bool {
    unsafe {
        let sre: u64;
        asm!(
            "msr S3_0_C12_C12_5, {on}", // ICC_SRE_EL1
            "isb",
            "mrs {sre}, S3_0_C12_C12_5",
            on = in(reg) 0b111u64, sre = out(reg) sre,
            options(nostack, preserves_flags),
        );
        sre & 1 != 0
    }
}

/// What a core has for itself: its redistributor, and its interface.
unsafe fn init_private(redist: u64) -> bool {
    unsafe {
        // Redistributor: wake it, then the private interrupts, all in group 1.
        write(redist + GICR_WAKER, read(redist + GICR_WAKER) & !WAKER_SLEEP);
        if !settle(|| read(redist + GICR_WAKER) & WAKER_ASLEEP == 0) { return false; }
        write(redist + GICR_ICENABLER0, !0);
        write(redist + GICR_ICPENDR0, !0);
        write(redist + GICR_IGROUPR0, !0);
        for i in 0..8 { write(redist + GICR_IPRIORITYR + i * 4, DEFAULT_PRIORITY); }

        // CPU interface: admit every priority, no preemption, group 1 on.
        asm!(
            "dsb sy",
            "msr S3_0_C4_C6_0, {pmr}",    // ICC_PMR_EL1
            "msr S3_0_C12_C12_3, {bpr}",  // ICC_BPR1_EL1
            "msr S3_0_C12_C12_4, xzr",    // ICC_CTLR_EL1: EOI also deactivates
            "msr S3_0_C12_C12_7, {on}",   // ICC_IGRPEN1_EL1
            "isb",
            pmr = in(reg) 0xFFu64, bpr = in(reg) 7u64, on = in(reg) 1u64,
            options(nostack, preserves_flags),
        );
        REDIST[smp::this().id].store(redist, Ordering::Relaxed);
        true
    }
}

/// Send interrupt `intid` (below 16) to the core with this affinity.
pub unsafe fn interrupt(affinity: u64, intid: u32) {
    let [a0, a1, a2, a3] = [0, 8, 16, 32].map(|at| affinity >> at & 0xFF);
    let to = a3 << 48 | a0 >> 4 << 44 | a2 << 32 | (intid as u64) << 24 | a1 << 16 | 1 << (a0 & 0xF);
    unsafe { asm!("msr S3_0_C12_C11_5, {}", "isb", in(reg) to, options(nostack, preserves_flags)); } // ICC_SGI1R_EL1
}

/// True once [`init`] has succeeded.
pub fn is_active() -> bool {
    REDIST[0].load(Ordering::Relaxed) != 0
}

/// Let private interrupt `intid` (below 32) reach this CPU.
pub unsafe fn enable(intid: u32) {
    assert!(intid < 32, "GICv3: shared interrupts are not supported");
    unsafe {
        write(REDIST[smp::this().id].load(Ordering::Relaxed) + GICR_ISENABLER0, 1 << intid);
        asm!("dsb sy", options(nostack, preserves_flags));
    }
}

/// Claim the pending interrupt; the value is its INTID (ICC_IAR1_EL1).
pub unsafe fn acknowledge() -> u32 {
    let iar: u64;
    unsafe { asm!("mrs {}, S3_0_C12_C12_0", "dsb sy", out(reg) iar, options(nostack, preserves_flags)) };
    iar as u32
}

/// Report an interrupt as handled (ICC_EOIR1_EL1).
pub unsafe fn end_of_interrupt(iar: u32) {
    unsafe { asm!("dsb sy", "msr S3_0_C12_C12_1, {}", "isb", in(reg) iar as u64, options(nostack, preserves_flags)) };
}
