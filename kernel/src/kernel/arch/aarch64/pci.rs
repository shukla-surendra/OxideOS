//! PCI Express config space on aarch64, found through the ACPI `MCFG` table.
//!
//! There is no port I/O here: every function's 4 KB of config space sits in
//! one memory window (ECAM), at `base + (bus << 20 | dev << 15 | func << 12)`.

use alloc::vec::Vec;

use super::page_table::{Access, translate};
use crate::kernel::serial::SERIAL_PORT;

/// Below this the direct map has devices, too (Limine's base revision 2).
const DIRECT_LIMIT: u64 = 1 << 32;

pub fn hhdm() -> u64 {
    crate::HHDM_REQUEST.get_response().map_or(0, |r| r.offset())
}

/// Kernel address of the registers of a device.
pub fn mmio(phys: u64, len: u64) -> Option<u64> {
    if phys == 0 || phys.checked_add(len)? > 1 << 48 { return None; }
    if phys + len <= DIRECT_LIMIT { return Some(phys + hhdm()); }
    unsafe { crate::kernel::paging_allocator::map_mmio(phys, len as usize) }.ok().map(|at| at as u64)
}

/// The parts of config space: where one is mapped, its first bus and its last.
static mut WINDOWS: Option<Vec<(u64, u8, u8)>> = None;

unsafe fn windows() -> &'static [(u64, u8, u8)] {
    unsafe { (*(&raw mut WINDOWS)).get_or_insert_with(|| find_windows()) }
}

unsafe fn find_windows() -> Vec<(u64, u8, u8)> {
    let mut all = Vec::new();
    unsafe {
        let Some(mcfg) = find_table(b"MCFG") else {
            SERIAL_PORT.write_str("pci: no MCFG table\n");
            return all;
        };
        let len = ((mcfg + 4) as *const u32).read_unaligned() as u64;
        for entry in (mcfg + 44..(mcfg + len).saturating_sub(15)).step_by(16) {
            let base = (entry as *const u64).read_unaligned();
            let (first, last) = (*((entry + 10) as *const u8), *((entry + 11) as *const u8));
            SERIAL_PORT.write_fmt(format_args!("pci: ECAM {base:#x}, buses {first}-{last}\n"));
            match mmio(base, (last as u64 + 1) << 20) {
                Some(at) => all.push((at, first, last)),
                None => SERIAL_PORT.write_str("pci: ECAM can't be mapped, skipping\n"),
            }
        }
    }
    all
}

/// Where a register in config space is.
pub fn config(bus: u8, dev: u8, func: u8, offset: u8) -> Option<*mut u32> {
    let window = unsafe { windows() }.iter().find(|w| (w.1..=w.2).contains(&bus))?;
    Some((window.0 + ((bus as u64) << 20 | (dev as u64) << 15 | (func as u64) << 12 | (offset & 0xFC) as u64)) as *mut u32)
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
    for &(ecam, first, last) in unsafe { windows() } {
        for bus in first as u64..=last as u64 {
            for dev in 0..32u64 {
                for func in 0..8u64 {
                    let f = Function { cfg: ecam + (bus << 20 | dev << 15 | func << 12) };
                    unsafe {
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

/// Kernel address of an ACPI table, which is in ordinary memory.
fn acpi(phys: u64) -> Option<u64> {
    let at = phys.checked_add(hhdm())?;
    (phys != 0 && translate(at, Access::KernelRead).is_some()).then_some(at)
}

/// Kernel address of the ACPI table with this signature.
pub unsafe fn find_table(sig: &[u8; 4]) -> Option<u64> {
    // Base revision 2 gives an address that is already mapped.
    let rsdp = crate::RSDP_REQUEST.get_response()?.address() as u64;
    unsafe {
        if *((rsdp + 15) as *const u8) < 2 { return None; }
        let xsdt = acpi(((rsdp + 24) as *const u64).read_unaligned())?;
        let len = ((xsdt + 4) as *const u32).read_unaligned() as u64;
        (36..len.saturating_sub(7)).step_by(8)
            .filter_map(|off| acpi(((xsdt + off) as *const u64).read_unaligned()))
            .find(|&t| *(t as *const [u8; 4]) == *sig)
    }
}
