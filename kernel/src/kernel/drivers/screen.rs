//! The screen that the bootloader set up, or a larger one.
//!
//! The firmware of VMware Fusion on ARM offers few sizes, none that fills a Retina
//! display. Its display adapter ("SVGA 3") can do any: the size asked for on the kernel's
//! command line, `screen=2560x1600`, is set here. The registers are those of Linux's
//! `vmwgfx` (`svga_reg.h`).
//!
//! QEMU's `ramfb` shows any piece of memory; its firmware offers 1024x768 at most.

use limine::framebuffer::Framebuffer;

/// Pixels in memory, 32 bits each.
#[derive(Clone, Copy)]
pub struct Screen {
    pub addr:   *mut u8,
    pub width:  u64,
    pub height: u64,
    /// Bytes from one row to the next.
    pub pitch:  u64,
}

/// `wanted` is the kernel's command line.
pub fn set_up(given: &Framebuffer, wanted: &str) -> Screen {
    let screen = Screen { addr: given.addr(), width: given.width(), height: given.height(), pitch: given.pitch() };
    #[cfg(target_arch = "aarch64")]
    if let Some(size) = size(wanted).filter(|&s| s != (screen.width, screen.height)) {
        if let Some(larger) = unsafe { vmware::set(size).or_else(|| ramfb::set(size)) } { return larger; }
    }
    let _ = wanted;
    screen
}

/// From "... screen=2560x1600 ..."
#[cfg(target_arch = "aarch64")]
fn size(command_line: &str) -> Option<(u64, u64)> {
    let (w, h) = command_line.split_ascii_whitespace().find_map(|w| w.strip_prefix("screen="))?.split_once('x')?;
    Some((w.parse().ok()?, h.parse().ok()?)).filter(|&(w, h)| (640..=8192).contains(&w) && (480..=8192).contains(&h))
}

#[cfg(target_arch = "aarch64")]
mod ramfb {
    use super::Screen;
    use crate::kernel::arch::aarch64::{pci, platform};
    use crate::kernel::{paging_allocator as pa, serial::SERIAL_PORT};

    /// Where QEMU has the registers of `fw_cfg`, which is a list of files.
    const FW_CFG: u64 = 0x0902_0000;
    const FILES: u16 = 0x19;
    const WRITE_TO: u32 = 1 << 4 | 1 << 3; // and choose the file

    pub unsafe fn set((width, height): (u64, u64)) -> Option<Screen> {
        if !platform::is_qemu_virt() { return None; }
        let base = pci::mmio(FW_CFG, 24)?;
        let pitch = width * 4;
        unsafe {
            ((base + 8) as *mut u16).write_volatile(FILES.to_be());
            let next = || (base as *const u8).read_volatile();
            let count = u32::from_be_bytes(core::array::from_fn(|_| next()));
            // Size, number and name of each
            let file = (0..count.min(256)).find_map(|_| {
                let entry: [u8; 64] = core::array::from_fn(|_| next());
                entry[8..].starts_with(b"etc/ramfb\0").then(|| u16::from_be_bytes([entry[4], entry[5]]))
            })?;
            let pixels = pa::alloc_dma((pitch * height) as usize)?;
            // What to show, and behind it the order to copy this to the file
            let order = pa::alloc_dma(4096)?;
            let physical = |at: u64| at - pci::hhdm();
            let (show, copy) = (order as *mut u8, (order + 64) as *mut u8);
            let put = |to: *mut u8, bytes: &[u8]| core::ptr::copy_nonoverlapping(bytes.as_ptr(), to, bytes.len());
            put(show, &physical(pixels as u64).to_be_bytes());
            for (i, v) in [u32::from_le_bytes(*b"XR24"), 0, width as u32, height as u32, pitch as u32].into_iter().enumerate() { put(show.add(8 + 4 * i), &v.to_be_bytes()); }
            put(copy, &((file as u32) << 16 | WRITE_TO).to_be_bytes());
            put(copy.add(4), &28u32.to_be_bytes());
            put(copy.add(8), &physical(order as u64).to_be_bytes());
            core::arch::asm!("dsb sy");
            ((base + 16) as *mut u64).write_volatile(physical(order as u64 + 64).to_be());
            core::arch::asm!("dsb sy");
            let fine = (copy as *const u32).read_volatile() == 0;
            SERIAL_PORT.write_fmt(format_args!("[screen] QEMU: {width}x{height}: {}\n", if fine { "set" } else { "refused" }));
            fine.then_some(Screen { addr: pixels as *mut u8, width, height, pitch })
        }
    }
}

#[cfg(target_arch = "aarch64")]
mod vmware {
    use super::Screen;
    use crate::kernel::{net::pci, paging_allocator as pa};
    use crate::kernel::serial::SERIAL_PORT;

    const ENABLE: usize = 1;
    const WIDTH: usize = 2;
    const HEIGHT: usize = 3;
    const MAX_WIDTH: usize = 4;
    const MAX_HEIGHT: usize = 5;
    const BITS: usize = 7;
    const BYTES_PER_LINE: usize = 12;
    const OFFSET: usize = 14;

    pub unsafe fn set((width, height): (u64, u64)) -> Option<Screen> {
        let card = pci::find_device(0x15AD, 0x0406)?;
        let (phys, size) = card.mem_bar(0)?;
        let (memory, memory_size) = card.mem_bar(2)?;
        let regs = unsafe { pa::map_mmio(phys, size.min(4096)) }.ok()? as *mut u32;
        let read = |r: usize| unsafe { regs.add(r).read_volatile() } as u64;
        let write = |r: usize, v: u64| unsafe { regs.add(r).write_volatile(v as u32) };
        if width > read(MAX_WIDTH) || height > read(MAX_HEIGHT) || width * height * 4 > memory_size as u64 { return None; }

        let before = (read(WIDTH), read(HEIGHT));
        let set = |(w, h): (u64, u64)| { write(WIDTH, w); write(HEIGHT, h); write(BITS, 32); write(ENABLE, 1); };
        set((width, height));
        let (pitch, start) = (read(BYTES_PER_LINE), read(OFFSET));
        let fits = (read(WIDTH), read(HEIGHT)) == (width, height) && pitch >= width * 4 && start + pitch * height <= memory_size as u64;
        let addr = if fits { unsafe { pa::map_pixels(memory + start, (pitch * height) as usize) }.ok() } else { None };
        SERIAL_PORT.write_fmt(format_args!("[screen] VMware: {width}x{height}, {pitch} bytes a row: {}\n", if addr.is_some() { "set" } else { "refused" }));
        if addr.is_none() { set(before); }
        Some(Screen { addr: addr? as *mut u8, width, height, pitch })
    }
}
