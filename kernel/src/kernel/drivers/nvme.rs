//! NVMe disks, polled, one command at a time. On EC2 every disk is one (EBS
//! volumes, one controller each).
//!
//! A controller takes commands from a **submission queue** in memory and writes the
//! outcome to a **completion queue**; a register per queue, its doorbell, says how
//! far we are. There are two pairs: one for administration, one for reading and
//! writing. Data goes through one buffer per disk, so callers can use memory the
//! controller couldn't reach directly.

use core::ptr::{read_volatile, write_volatile};

use super::net::pci::{self, PciDevice};
use crate::kernel::arch::cpu;
use crate::kernel::paging_allocator as pa;
use crate::kernel::serial::SERIAL_PORT;

// Controller registers.
const CAP: usize = 0x00; // 64-bit: what it can do
const INTMS: usize = 0x0C; // interrupts to hold back
const CC: usize = 0x14;
const CSTS: usize = 0x1C;
const AQA: usize = 0x24;
const ASQ: usize = 0x28; // 64-bit
const ACQ: usize = 0x30; // 64-bit
const DOORBELLS: usize = 0x1000;

const CC_ENABLE: u32 = 1;
/// Queue entries of 64 and 16 bytes, pages of 4096.
const CC_SIZES: u32 = 6 << 16 | 4 << 20;
const CSTS_READY: u32 = 1;
const CSTS_FATAL: u32 = 2;

// Commands for the administration queue, then for the other one.
const CREATE_SQ: u32 = 0x01;
const CREATE_CQ: u32 = 0x05;
const IDENTIFY: u32 = 0x06;
const FLUSH: u32 = 0x00;
const WRITE: u32 = 0x01;
const READ: u32 = 0x02;

/// Entries per queue. Only one is ever in use.
const DEPTH: usize = 16;
const PAGE: usize = 4096;
/// Largest transfer in one command, and the size of the buffer.
const MAX_BYTES: usize = 128 * 1024;

/// Cycles of the processor to wait for a command, over a minute at 4 GHz. EBS may
/// stop for long and then go on, and what was given up on could still be carried out.
const PATIENCE: u64 = 300_000_000_000;
/// The most that counts between two looks. When the whole machine is paused, the cycles
/// go on, but the disk had no time to answer.
const STEP: u64 = 100_000_000;

/// A pair of queues, one page each.
struct Queue { sq: *mut [u32; 16], cq: *mut [u32; 4], tail: usize, head: usize, phase: u32 }

pub struct Disk {
    regs: usize,
    /// Distance between doorbells.
    stride: usize,
    admin: Queue,
    io: Queue,
    /// The buffer, and the page that lists its pages.
    data: *mut u8,
    list: *mut u64,
    namespace: u32,
    pub sectors: u64,
    /// Most sectors in one command.
    most: usize,
    /// Something was written since the last flush.
    unflushed: bool,
    dead: bool,
}

fn phys(p: usize) -> u64 { p as u64 - pa::get_hhdm_offset() }

impl Queue {
    unsafe fn new() -> Option<Self> {
        let pages = unsafe { pa::alloc_dma(2 * PAGE) }?;
        Some(Self { sq: pages as _, cq: (pages + PAGE) as _, tail: 0, head: 0, phase: 1 })
    }
}

/// Every disk, in the order of the PCI bus. Needs the heap.
pub unsafe fn find(mut found: impl FnMut(Disk)) {
    const STORAGE: u8 = 0x01;
    const NVME: u8 = 0x08;
    for dev in pci::of_class(STORAGE, NVME) {
        match unsafe { Disk::open(&dev) } {
            Ok(disk) => found(disk),
            Err(why) => unsafe { SERIAL_PORT.write_fmt(format_args!("[nvme] {:02x}:{:02x}.{}: {why}\n", dev.bus, dev.dev, dev.func)) },
        }
    }
}

impl Disk {
    unsafe fn open(dev: &PciDevice) -> Result<Self, &'static str> {
        const NO_MEMORY: &str = "out of memory";
        let (base, size) = dev.mem_bar(0).ok_or("no registers")?;
        dev.enable_bus_mastering();
        unsafe {
            let regs = pa::map_mmio(base, size.min(0x4000))?;
            let cap = ((regs + CAP) as *const u64).read_volatile();
            if cap >> 48 & 0xF != 0 { return Err("needs larger pages than 4096 bytes"); }
            if (cap & 0xFFFF) + 1 < DEPTH as u64 { return Err("its queues are too short"); }
            let mut disk = Disk {
                regs, stride: 4 << (cap >> 32 & 0xF), admin: Queue::new().ok_or(NO_MEMORY)?, io: Queue::new().ok_or(NO_MEMORY)?,
                data: pa::alloc_dma(MAX_BYTES).ok_or(NO_MEMORY)? as _, list: pa::alloc_dma(PAGE).ok_or(NO_MEMORY)? as _,
                namespace: 1, sectors: 0, most: MAX_BYTES / 512, unflushed: false, dead: false,
            };

            // The firmware has used it; start afresh. The time for that is in half seconds.
            let patience = ((cap >> 24 & 0xFF) + 1) * 2_000_000_000;
            disk.set(CC, disk.get(CC) & !CC_ENABLE);
            if !disk.wait_ready(false, patience) { return Err("does not stop"); }
            disk.set(AQA, (DEPTH as u32 - 1) << 16 | (DEPTH as u32 - 1));
            for (reg, at) in [(ASQ, disk.admin.sq as usize), (ACQ, disk.admin.cq as usize)] {
                disk.set(reg, phys(at) as u32);
                disk.set(reg + 4, (phys(at) >> 32) as u32);
            }
            disk.set(CC, CC_SIZES | CC_ENABLE);
            if !disk.wait_ready(true, patience) { return Err("does not start"); }
            disk.set(INTMS, !0);

            // The controller: byte 77 limits transfers, to 4096 bytes times a power of two.
            let page = phys(disk.data as usize);
            if !disk.admin(IDENTIFY, 0, page, 1, 0) { return Err("does not identify itself"); }
            let limit = disk.data.add(77).read_volatile() as usize;
            if (1..16).contains(&limit) { disk.most = disk.most.min(PAGE << limit >> 9); }
            // The first disk behind it; nearly always number 1.
            if disk.admin(IDENTIFY, 0, page, 2, 0) {
                disk.namespace = match (disk.data as *const u32).read_volatile() { 0 => return Err("has no disk"), n => n };
            }
            if !disk.admin(IDENTIFY, disk.namespace, page, 0, 0) { return Err("does not describe its disk"); }
            let format = disk.data.add(26).read_volatile() as usize & 0xF;
            if disk.data.add(128 + 4 * format + 2).read_volatile() != 9 { return Err("sectors are not 512 bytes"); }
            disk.sectors = (disk.data as *const u64).read_volatile();

            let size = (DEPTH as u32 - 1) << 16 | 1;
            const CONTIGUOUS: u32 = 1;
            if !disk.admin(CREATE_CQ, 0, phys(disk.io.cq as usize), size, CONTIGUOUS)
                || !disk.admin(CREATE_SQ, 0, phys(disk.io.sq as usize), size, 1 << 16 | CONTIGUOUS) { return Err("makes no queues"); }
            for n in 0..MAX_BYTES / PAGE - 1 { disk.list.add(n).write_volatile(page + ((n + 1) * PAGE) as u64); }
            Ok(disk)
        }
    }

    fn get(&self, reg: usize) -> u32 { unsafe { read_volatile((self.regs + reg) as *const u32) } }
    fn set(&self, reg: usize, value: u32) { unsafe { write_volatile((self.regs + reg) as *mut u32, value) } }

    fn wait_ready(&self, ready: bool, patience: u64) -> bool {
        let begun = cpu::cycles();
        loop {
            let status = self.get(CSTS);
            if status & CSTS_READY != 0 && ready || status & CSTS_READY == 0 && !ready { return true; }
            if status & CSTS_FATAL != 0 && ready || cpu::cycles() - begun > patience { return false; }
            cpu::spin_hint();
        }
    }

    unsafe fn admin(&mut self, opcode: u32, namespace: u32, address: u64, word10: u32, word11: u32) -> bool {
        unsafe { self.command(true, opcode, namespace, [address, 0], [word10, word11, 0]) }
    }

    /// Give a command to one of the queues, and wait for its end.
    unsafe fn command(&mut self, admin: bool, opcode: u32, namespace: u32, data: [u64; 2], words: [u32; 3]) -> bool {
        if self.dead { return false; }
        let number = if admin { 0 } else { 1 };
        let bell = self.regs + DOORBELLS + 2 * number * self.stride;
        let queue = if admin { &mut self.admin } else { &mut self.io };
        let mut entry = [0u32; 16];
        entry[0] = opcode | (queue.tail as u32) << 16;
        entry[1] = namespace;
        for (n, address) in data.into_iter().enumerate() {
            entry[6 + 2 * n] = address as u32;
            entry[7 + 2 * n] = (address >> 32) as u32;
        }
        entry[10..13].copy_from_slice(&words);
        unsafe {
            queue.sq.add(queue.tail).write_volatile(entry);
            queue.tail = (queue.tail + 1) % DEPTH;
            cpu::device_fence();
            write_volatile(bell as *mut u32, queue.tail as u32);

            let done = queue.cq.add(queue.head) as *const u32;
            let (mut last, mut waited) = (cpu::cycles(), 0);
            let status = loop {
                let status = done.add(3).read_volatile();
                if status >> 16 & 1 == queue.phase { break status >> 17; }
                let now = cpu::cycles();
                waited += now.wrapping_sub(last).min(STEP);
                last = now;
                if waited > PATIENCE {
                    // It may still write to the buffer: nothing else can go through that.
                    self.dead = true;
                    SERIAL_PORT.write_str("[nvme] the disk does not answer any more\n");
                    return false;
                }
                cpu::spin_hint();
            };
            queue.head = (queue.head + 1) % DEPTH;
            if queue.head == 0 { queue.phase ^= 1; }
            write_volatile((bell + self.stride) as *mut u32, queue.head as u32);
            // Bits 14 and 13 of it only say what to do about an error.
            if status & 0x7FF != 0 {
                SERIAL_PORT.write_fmt(format_args!("[nvme] command {opcode:#x} failed: {:#x}\n", status & 0x7FF));
            }
            status & 0x7FF == 0
        }
    }

    /// Move `bytes`, whole sectors, between the buffer and the disk.
    unsafe fn transfer(&mut self, opcode: u32, lba: u64, bytes: usize) -> bool {
        let first = phys(self.data as usize);
        // One page, two pages, or a list of all but the first.
        let second = match bytes.div_ceil(PAGE) { 1 => 0, 2 => first + PAGE as u64, _ => phys(self.list as usize) };
        unsafe { self.command(false, opcode, self.namespace, [first, second], [lba as u32, (lba >> 32) as u32, (bytes / 512 - 1) as u32]) }
    }

    /// Read whole sectors.
    pub unsafe fn read(&mut self, lba: u64, buf: &mut [u8]) -> bool {
        let most = self.most;
        buf.chunks_mut(most * 512).zip((lba..).step_by(most)).all(|(part, lba)| unsafe {
            let ok = self.transfer(READ, lba, part.len());
            if ok { core::ptr::copy_nonoverlapping(self.data, part.as_mut_ptr(), part.len()); }
            ok
        })
    }

    /// Write whole sectors. They are safe from a power cut only after a `flush`.
    pub unsafe fn write(&mut self, lba: u64, buf: &[u8]) -> bool {
        self.unflushed = true;
        let most = self.most;
        buf.chunks(most * 512).zip((lba..).step_by(most)).all(|(part, lba)| unsafe {
            core::ptr::copy_nonoverlapping(part.as_ptr(), self.data, part.len());
            self.transfer(WRITE, lba, part.len())
        })
    }

    pub unsafe fn flush(&mut self) -> bool {
        if self.unflushed { self.unflushed = !unsafe { self.command(false, FLUSH, self.namespace, [0; 2], [0; 3]) }; }
        !self.unflushed
    }
}
