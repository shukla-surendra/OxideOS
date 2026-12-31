//! EC2's network card in this kernel: finding it, and what `ena_core` needs.

use core::sync::atomic::{AtomicBool, Ordering};

use super::ena_core::{Dma, Ena, Hw, Place};
use super::pci;
use crate::kernel::arch::cpu;
use crate::kernel::arch::x86_64::acpi;
use crate::kernel::paging_allocator as pa;
use crate::kernel::serial::SERIAL_PORT;
use crate::kernel::timer;

const VENDOR: u16 = 0x1D0F;
const DEVICES: [u16; 4] = [0xEC20, 0xEC21, 0x0EC2, 0x1EC2];

pub struct Card { regs: usize, reads_by_dma: bool, memory: usize, memory_len: usize }

pub static mut DRIVER: Option<Ena<Card>> = None;
pub static PRESENT: AtomicBool = AtomicBool::new(false);

impl Hw for Card {
    fn read(&mut self, reg: usize) -> u32 { unsafe { ((self.regs + reg) as *const u32).read_volatile() } }
    fn write(&mut self, reg: usize, v: u32) { unsafe { ((self.regs + reg) as *mut u32).write_volatile(v) } }
    fn reads_by_dma(&self) -> bool { self.reads_by_dma }
    fn card_memory(&self) -> usize { self.memory_len }
    fn write_card_memory(&mut self, off: usize, v: u64) { unsafe { ((self.memory + off) as *mut u64).write_volatile(v) } }
    fn alloc(&mut self, len: usize) -> Option<Dma> {
        let at = unsafe { pa::alloc_dma(len) }?;
        Some(Dma { at: at as *mut u8, bus: at as u64 - pa::get_hhdm_offset() })
    }
    fn fence(&self) { cpu::device_fence() }
    fn pause(&mut self) { unsafe { acpi::wait_100us() } }
    fn now(&self) -> u64 { timer::nanos() / 1_000_000 }
}

pub unsafe fn init() -> bool {
    let Some(dev) = DEVICES.iter().find_map(|&id| pci::find_device(VENDOR, id)) else { return false };
    // Up to 64 MB, of which the queue takes a small part.
    let map = |bar| dev.mem_bar(bar).and_then(|(at, len)| {
        let len = len.min(64 << 20);
        Some((unsafe { pa::map_mmio(at, len) }.ok()?, len))
    });
    let Some((regs, _)) = map(0) else { SERIAL_PORT.write_str("[net] ENA without registers\n"); return false };
    let (memory, memory_len) = map(2).unwrap_or((0, 0));
    dev.enable_bus_mastering();
    // Bit 0 of the revision: registers are read in the plain way.
    let reads_by_dma = pci::read32(dev.bus, dev.dev, dev.func, 0x08) & 1 == 0;
    match Ena::new(Card { regs, reads_by_dma, memory, memory_len }) {
        Ok(ena) => {
            let m = ena.mac;
            SERIAL_PORT.write_fmt(format_args!("[net] ENA {:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}, sending from {}\n",
                m[0], m[1], m[2], m[3], m[4], m[5], if ena.place == Place::Memory { "memory" } else { "the card" }));
            unsafe { DRIVER = Some(ena); }
            PRESENT.store(true, Ordering::SeqCst);
            true
        }
        Err(why) => { SERIAL_PORT.write_fmt(format_args!("[net] ENA: {why}\n")); false }
    }
}
