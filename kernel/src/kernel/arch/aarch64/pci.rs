//! PCI Express config space on aarch64, found through the ACPI `MCFG` table.
//!
//! There is no port I/O here: every function's 4 KB of config space sits in
//! one memory window (ECAM), at `base + (bus << 20 | dev << 15 | func << 12)`.

use crate::kernel::serial::SERIAL_PORT;

/// Limine (base revision 2) maps the first 4 GB of physical memory; we have no
/// page-table code on aarch64 yet to reach anything above it.
const MAPPED_LIMIT: u64 = 1 << 32;

pub fn hhdm() -> u64 {
    crate::HHDM_REQUEST.get_response().map_or(0, |r| r.offset())
}

/// Kernel address of a physical MMIO range, if it is mapped.
pub fn mmio(phys: u64, len: u64) -> Option<u64> {
    (phys != 0 && phys.checked_add(len)? <= MAPPED_LIMIT).then(|| phys + hhdm())
}

pub struct Function {
    cfg: u64,
}

impl Function {
    pub unsafe fn read(&self, off: u64) -> u32 {
        unsafe { ((self.cfg + off) as *const u32).read_volatile() }
    }

    unsafe fn write(&self, off: u64, v: u32) {
        unsafe { ((self.cfg + off) as *mut u32).write_volatile(v) }
    }

    /// Physical address in memory BAR `n` (32- or 64-bit).
    pub unsafe fn bar(&self, n: u64) -> u64 {
        unsafe {
            let lo = self.read(0x10 + n * 4);
            let hi = if lo & 0b110 == 0b100 { self.read(0x14 + n * 4) as u64 } else { 0 };
            hi << 32 | (lo & !0xF) as u64
        }
    }

    /// Let the device answer MMIO accesses and use DMA.
    pub unsafe fn enable(&self) {
        // The status half is write-1-to-clear, so write zeros there.
        unsafe { self.write(0x04, self.read(0x04) & 0xFFFF | 0x6) }
    }
}

/// Call `found` for every function with this class code (class, subclass,
/// programming interface). Relies on the firmware having numbered the buses.
pub unsafe fn for_each(class: u32, mut found: impl FnMut(Function)) {
    unsafe {
        let Some(mcfg) = find_table(b"MCFG") else {
            SERIAL_PORT.write_str("pci: no MCFG table\n");
            return;
        };
        let len = ((mcfg + 4) as *const u32).read_unaligned() as u64;
        let mut entry = mcfg + 44;
        while entry + 16 <= mcfg + len {
            let base = (entry as *const u64).read_unaligned();
            let first = *((entry + 10) as *const u8) as u64;
            let last = *((entry + 11) as *const u8) as u64;
            entry += 16;
            SERIAL_PORT.write_fmt(format_args!("pci: ECAM {base:#x}, buses {first}-{last}\n"));
            let Some(ecam) = mmio(base, (last + 1) << 20) else {
                SERIAL_PORT.write_str("pci: ECAM is above 4 GB, skipping\n");
                continue;
            };
            for bus in first..=last {
                for dev in 0..32u64 {
                    for func in 0..8u64 {
                        let f = Function { cfg: ecam + (bus << 20 | dev << 15 | func << 12) };
                        if f.read(0) as u16 == 0xFFFF {
                            if func == 0 { break; }
                            continue;
                        }
                        if f.read(0x08) >> 8 == class { found(f); }
                        else if func == 0 && f.read(0x0C) & 0x80_0000 == 0 { break; }
                    }
                }
            }
        }
    }
}

/// Kernel address of the ACPI table with this signature.
pub unsafe fn find_table(sig: &[u8; 4]) -> Option<u64> {
    // Base revision 2 gives an address that is already mapped.
    let rsdp = crate::RSDP_REQUEST.get_response()?.address() as u64;
    unsafe {
        if *((rsdp + 15) as *const u8) < 2 { return None; }
        let xsdt = mmio(((rsdp + 24) as *const u64).read_unaligned(), 36)?;
        let len = ((xsdt + 4) as *const u32).read_unaligned() as u64;
        (36..len.saturating_sub(7)).step_by(8)
            .filter_map(|off| mmio(((xsdt + off) as *const u64).read_unaligned(), 36))
            .find(|&t| *(t as *const [u8; 4]) == *sig)
    }
}
