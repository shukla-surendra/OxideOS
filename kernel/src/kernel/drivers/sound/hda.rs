//! Intel High Definition Audio: the controller and, behind it, the codec that has the
//! converters and the sockets. VMware and QEMU have one, and so do most computers.
//!
//! The controller plays a ring of memory over and over (`Hda::ring`); `sound::tick`
//! writes ahead of the place where it is. Interrupts are not used.
//!
//! A codec is a tree of numbered widgets. To play something, a way must be found from
//! a socket (a "pin") back to a converter, and everything on that way switched on.

extern crate alloc;
use alloc::{vec, vec::Vec};

use crate::kernel::arch::cpu;
use crate::kernel::net::pci::{self, PciDevice};
use crate::kernel::paging_allocator as pa;
use crate::kernel::serial::SERIAL_PORT;
use crate::kernel::timer::get_ticks;

/// Size of the ring: a third of a second.
pub const RING_FRAMES: usize = 16384;
const RING_BYTES: usize = RING_FRAMES * 4;
/// Pieces that the ring is given to the controller in; it wants at least two.
const PIECES: usize = 4;

/// Multimedia, "HD audio".
const PCI_CLASS: (u8, u8) = (0x04, 0x03);

// Registers of the controller: offset
const GCAP:     usize = 0x00; // 16 bits
const GCTL:     usize = 0x08;
const STATESTS: usize = 0x0E; // 16
const INTCTL:   usize = 0x20;
/// The two rings that commands go to the codecs in, and answers come back.
const CORB:     usize = 0x40; // address, 64 bits
const CORBWP:   usize = 0x48; // 16
const CORBRP:   usize = 0x4A; // 16
const CORBCTL:  usize = 0x4C; // 8
const CORBSIZE: usize = 0x4E; // 8
const RIRB:     usize = 0x50; // address, 64 bits
const RIRBWP:   usize = 0x58; // 16
const RINTCNT:  usize = 0x5A; // 16
const RIRBCTL:  usize = 0x5C; // 8
const RIRBSTS:  usize = 0x5D; // 8
const RIRBSIZE: usize = 0x5E; // 8
const STREAMS:  usize = 0x80; // 0x20 bytes for each: first those for recording

// Registers of a stream
const SD_CTL:  usize = 0x00; // 24, then 8 of status
const SD_LPIB: usize = 0x04; // where it is in the ring, in bytes
const SD_CBL:  usize = 0x08; // length of the ring
const SD_LVI:  usize = 0x0C; // 16: number of the last piece
const SD_FMT:  usize = 0x12; // 16
const SD_BDPL: usize = 0x18; // address of the list of pieces, 64 bits

const SD_RESET: u32 = 1 << 0;
const SD_RUN:   u32 = 1 << 1;
/// The number by which converters know the stream. 0 is for "none".
const STREAM: u32 = 1;

/// 48 kHz, 16 bits, two channels.
const FORMAT: u32 = 0x0011;

// What can be asked about a widget (GET_PARAMETER)
const CHILDREN: u32 = 0x04;
const GROUP_KIND: u32 = 0x05;
const WIDGET: u32 = 0x09;
const PIN: u32 = 0x0C;
const IN_AMP: u32 = 0x0D;
const OUT_AMP: u32 = 0x12;
const INPUTS: u32 = 0x0E;

// Kinds of widgets, and bits of `WIDGET`
const CONVERTER: u32 = 0;
const MIXER: u32 = 2;
const SELECTOR: u32 = 3;
const SOCKET: u32 = 4;
const HAS_IN_AMP: u32 = 1 << 1;
const HAS_OUT_AMP: u32 = 1 << 2;
const OWN_AMP_DATA: u32 = 1 << 3;
const DIGITAL: u32 = 1 << 9;
const HAS_POWER: u32 = 1 << 10;

/// A step on the way from a socket to a converter: a widget, and which of its inputs.
type Step = (u32, u32);

pub struct Hda {
    regs:    usize,
    /// Registers of the stream that plays.
    stream:  usize,
    ring:    *mut i16,
    /// One page: the ring of commands, that of answers at `ANSWERS`, the list of
    /// pieces at `LIST`.
    shared:  usize,
    corb_len: usize,
    rirb_len: usize,
    answer:  usize,
}

const ANSWERS: usize = 1024;
const LIST:    usize = 3072;

/// Wait until `done`, at most about `ms`. Before interrupts are on no time passes for
/// `get_ticks`, so the attempts are counted, too; each reads a register, which is slow.
fn wait(ms: u64, mut done: impl FnMut() -> bool) -> bool {
    let end = unsafe { get_ticks() } + ms.div_ceil(10) + 1;
    for _ in 0..200_000 {
        if done() { return true; }
        if unsafe { get_ticks() } > end { break; }
        cpu::spin_hint();
    }
    done()
}

impl Hda {
    fn r8(&self, at: usize) -> u8 { unsafe { ((self.regs + at) as *const u8).read_volatile() } }
    fn r16(&self, at: usize) -> u16 { unsafe { ((self.regs + at) as *const u16).read_volatile() } }
    fn r32(&self, at: usize) -> u32 { unsafe { ((self.regs + at) as *const u32).read_volatile() } }
    fn w8(&self, at: usize, v: u8) { unsafe { ((self.regs + at) as *mut u8).write_volatile(v) } }
    fn w16(&self, at: usize, v: u16) { unsafe { ((self.regs + at) as *mut u16).write_volatile(v) } }
    fn w32(&self, at: usize, v: u32) { unsafe { ((self.regs + at) as *mut u32).write_volatile(v) } }
    fn w64(&self, at: usize, v: u64) { self.w32(at, v as u32); self.w32(at + 4, (v >> 32) as u32); }

    /// The first controller with a socket to listen at. Graphics cards have some, too,
    /// for screens with loudspeakers; those are left out.
    pub unsafe fn find() -> Option<Self> {
        pci::of_class(PCI_CLASS.0, PCI_CLASS.1).find_map(|dev| {
            let found = unsafe { Self::open(&dev) };
            let what = if found.is_ok() { "ready" } else { found.as_ref().err().unwrap() };
            unsafe { SERIAL_PORT.write_fmt(format_args!("[sound] HD audio {:04x}:{:04x}: {what}\n", dev.vendor, dev.device)); }
            found.ok()
        })
    }

    unsafe fn open(dev: &PciDevice) -> Result<Self, &'static str> {
        let (phys, size) = dev.mem_bar(0).ok_or("no registers")?;
        let regs = unsafe { pa::map_mmio(phys, size.min(0x4000)) }?;
        dev.enable_bus_mastering();
        let dma = |bytes| unsafe { pa::alloc_dma(bytes) }.ok_or("out of memory");
        let mut hda = Self { regs, stream: 0, ring: core::ptr::null_mut(), shared: dma(4096)?, corb_len: 0, rirb_len: 0, answer: 0 };

        // Reset. Codecs report themselves in the first half millisecond after it.
        hda.w32(GCTL, 0);
        wait(20, || hda.r32(GCTL) & 1 == 0);
        hda.w32(GCTL, 1);
        if !wait(100, || hda.r32(GCTL) & 1 == 1) { return Err("does not start"); }
        if !wait(50, || hda.r16(STATESTS) != 0) { return Err("no codec"); }
        wait(10, || false);
        hda.w32(INTCTL, 0);
        hda.start_commands();

        let codecs = hda.r16(STATESTS);
        let ways = (0..15).filter(|c| codecs >> c & 1 == 1).map(|c| hda.set_up_codec(c)).sum::<usize>();
        if ways == 0 { return Err("nothing to listen with"); }

        hda.ring = dma(RING_BYTES)? as *mut i16;
        hda.stream = STREAMS + 0x20 * (hda.r16(GCAP) >> 8 & 0xF) as usize;
        if hda.r16(GCAP) >> 12 == 0 { return Err("cannot play"); }
        hda.set_up_stream();
        Ok(hda)
    }

    // ── Commands to codecs ──────────────────────────────────────────────────

    fn start_commands(&mut self) {
        self.w8(CORBCTL, 0);
        self.w8(RIRBCTL, 0);
        // The largest size the controller can do: bits 4 to 6 say 2, 16 or 256.
        let size = |s: &Self, at| match s.r8(at) >> 4 { c if c & 4 != 0 => (2, 256), c if c & 2 != 0 => (1, 16), _ => (0, 2) };
        let (code, len) = size(self, CORBSIZE);
        self.w8(CORBSIZE, code);
        self.corb_len = len;
        let (code, len) = size(self, RIRBSIZE);
        self.w8(RIRBSIZE, code);
        self.rirb_len = len;
        let phys = self.shared as u64 - pa::get_hhdm_offset();
        self.w64(CORB, phys);
        self.w64(RIRB, phys + ANSWERS as u64);
        self.w16(CORBWP, 0);
        // To the start: said and taken back, where the controller shows it.
        self.w16(CORBRP, 1 << 15);
        wait(5, || self.r16(CORBRP) >> 15 == 1);
        self.w16(CORBRP, 0);
        wait(5, || self.r16(CORBRP) >> 15 == 0);
        self.w16(RIRBWP, 1 << 15);
        self.w16(RINTCNT, 1);
        self.answer = 0;
        // With the flag for each answer: QEMU goes on only when that was taken back. No
        // interrupt comes of it, as INTCTL has none.
        self.w8(RIRBCTL, 0b11);
        self.w8(CORBCTL, 0b10);
    }

    /// Send a command and wait for the answer; 0 if there is none.
    fn send(&mut self, command: u32) -> u32 {
        let at = (self.r16(CORBWP) as usize + 1) % self.corb_len;
        unsafe { ((self.shared + at * 4) as *mut u32).write_volatile(command); }
        cpu::device_fence();
        self.w16(CORBWP, at as u16);
        let next = (self.answer + 1) % self.rirb_len;
        if !wait(20, || self.r16(RIRBWP) as usize % self.rirb_len == next) { return 0; }
        cpu::device_fence();
        self.answer = next;
        let answer = unsafe { ((self.shared + ANSWERS + next * 8) as *const u32).read_volatile() };
        self.w8(RIRBSTS, 0b101);
        answer
    }

    /// `widget` includes the codec's number. `verb` has 12 bits, `data` 8.
    fn ask(&mut self, widget: u32, verb: u32, data: u32) -> u32 { self.send(widget << 20 | verb << 8 | data) }
    fn parameter(&mut self, widget: u32, what: u32) -> u32 { self.ask(widget, 0xF00, what) }

    /// First number and how many.
    fn children(&mut self, widget: u32) -> core::ops::Range<u32> {
        let r = self.parameter(widget, CHILDREN);
        let first = widget & !0xFF | r >> 16 & 0xFF;
        first..first + (r & 0xFF)
    }

    /// Switch on every way from a socket to a converter, and return how many there are.
    fn set_up_codec(&mut self, codec: u32) -> usize {
        let mut ways = 0;
        for group in self.children(codec << 8) {
            if self.parameter(group, GROUP_KIND) & 0xFF != 1 { continue; }
            self.ask(group, 0x705, 0); // full power
            for pin in self.children(group) {
                let about = self.parameter(pin, WIDGET);
                if about >> 20 & 0xF != SOCKET || about & DIGITAL != 0 { continue; }
                let can = self.parameter(pin, PIN);
                let used = self.ask(pin, 0xF1C, 0);
                // It plays; something is connected; a line out, loudspeaker or headphones.
                if can & 1 << 4 == 0 || used >> 30 == 1 || used >> 20 & 0xF > 2 { continue; }
                let Some(way) = self.way(pin, 0) else { continue };
                for &(widget, input) in &way { self.switch_on(group, widget, input); }
                self.ask(pin, 0x707, if can & 1 << 3 != 0 { 0xC0 } else { 0x40 }); // out, headphones
                if can & 1 << 16 != 0 { self.ask(pin, 0x70C, 2); } // an amplifier outside
                ways += 1;
            }
        }
        ways
    }

    /// The inputs of a widget, by number.
    fn inputs(&mut self, widget: u32) -> Vec<u32> {
        let r = self.parameter(widget, INPUTS);
        let (count, long) = (r & 0x7F, r & 0x80 != 0);
        let (each, bits) = if long { (2, 16) } else { (4, 8) };
        let mut list: Vec<u32> = Vec::new();
        for i in 0..count {
            let v = self.ask(widget, 0xF02, i / each * each) >> (i % each * bits) & ((1 << bits) - 1);
            let (range, n) = (v >> (bits - 1) == 1, v & ((1 << (bits - 1)) - 1));
            match list.last() {
                Some(&last) if range => list.extend((last & 0xFF) + 1..=n),
                _ => list.push(n),
            }
        }
        list.iter().map(|n| widget & !0xFF | n & 0xFF).collect()
    }

    /// From `widget` to a converter, whichever comes first.
    fn way(&mut self, widget: u32, depth: usize) -> Option<Vec<Step>> {
        for (i, from) in self.inputs(widget).into_iter().enumerate() {
            let about = self.parameter(from, WIDGET);
            let rest = match about >> 20 & 0xF {
                CONVERTER if about & DIGITAL == 0 => vec![(from, 0)],
                MIXER | SELECTOR if depth < 5 => match self.way(from, depth + 1) { Some(w) => w, None => continue },
                _ => continue,
            };
            let mut way = vec![(widget, i as u32)];
            way.extend(rest);
            return Some(way);
        }
        None
    }

    fn switch_on(&mut self, group: u32, widget: u32, input: u32) {
        let about = self.parameter(widget, WIDGET);
        let kind = about >> 20 & 0xF;
        if about & HAS_POWER != 0 { self.ask(widget, 0x705, 0); }
        // Amplifiers: neither louder nor quieter, and not silent.
        let from = if about & OWN_AMP_DATA != 0 { widget } else { group };
        if about & HAS_OUT_AMP != 0 {
            let gain = self.parameter(from, OUT_AMP) & 0x7F;
            self.send(widget << 20 | 0x3 << 16 | 0xB000 | gain);
        }
        if about & HAS_IN_AMP != 0 && kind != CONVERTER {
            let gain = self.parameter(from, IN_AMP) & 0x7F;
            self.send(widget << 20 | 0x3 << 16 | 0x7000 | input << 8 | gain);
        }
        match kind {
            CONVERTER => {
                self.send(widget << 20 | 0x2 << 16 | FORMAT);
                self.ask(widget, 0x706, STREAM << 4);
            }
            MIXER => {}
            _ => { self.ask(widget, 0x701, input); }
        }
    }

    // ── The stream ──────────────────────────────────────────────────────────

    fn control(&self, set: u32, clear: u32) {
        let at = self.stream + SD_CTL;
        // The status above is taken back by writing ones, so leave zeros there.
        self.w32(at, (self.r32(at) & 0xFF_FFFF | set) & !clear);
    }

    fn set_up_stream(&self) {
        let is_reset = || self.r32(self.stream + SD_CTL) & SD_RESET != 0;
        self.control(0, SD_RUN);
        self.control(SD_RESET, 0);
        wait(5, is_reset);
        self.control(0, SD_RESET);
        wait(5, || !is_reset());

        let ring = self.ring as u64 - pa::get_hhdm_offset();
        let piece = RING_BYTES / PIECES;
        for i in 0..PIECES {
            let entry = (self.shared + LIST + i * 16) as *mut [u32; 4];
            let at = ring + (i * piece) as u64;
            unsafe { entry.write_volatile([at as u32, (at >> 32) as u32, piece as u32, 0]); }
        }
        cpu::device_fence();
        self.w64(self.stream + SD_BDPL, self.shared as u64 + LIST as u64 - pa::get_hhdm_offset());
        self.w32(self.stream + SD_CBL, RING_BYTES as u32);
        self.w16(self.stream + SD_LVI, PIECES as u16 - 1);
        self.w16(self.stream + SD_FMT, FORMAT as u16);
        self.control(STREAM << 20, 0xF << 20 & !(STREAM << 20));
    }

    pub fn run(&self, on: bool) {
        cpu::device_fence();
        if on { self.control(SD_RUN, 0) } else { self.control(0, SD_RUN) }
    }

    /// The frame of the ring that is played now.
    pub fn position(&self) -> usize { self.r32(self.stream + SD_LPIB) as usize / 4 % RING_FRAMES }

    /// Put one frame at a place in the ring.
    pub fn put(&self, frame: usize, left: i16, right: i16) {
        let at = frame % RING_FRAMES * 2;
        unsafe {
            self.ring.add(at).write_volatile(left);
            self.ring.add(at + 1).write_volatile(right);
        }
    }
}
