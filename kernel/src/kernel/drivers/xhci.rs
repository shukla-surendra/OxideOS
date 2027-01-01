//! xHCI (USB 3) host controller driver, polled.
//!
//! Just enough of USB for input devices plugged into a root port: enumerate,
//! hand each HID interface to `usb_hid.rs`, and keep its interrupt endpoint
//! supplied with buffers. No hubs, no bulk or isochronous transfers.
//!
//! The driver and the controller talk through rings of 16-byte TRBs. Each TRB
//! has a cycle bit; its owner changes when the bit is written with the
//! producer's current cycle value, which flips on every lap of the ring.
//!
//! See docs/study/hardware/usb_xhci.md for background.

use alloc::vec::Vec;
use core::sync::atomic::{fence, Ordering};

use super::net::pci::{self, PciDevice};
use super::usb_hid::{self, Hid};
use super::wait;
use crate::kernel::arch::cpu;
use crate::kernel::paging_allocator as pa;
use crate::kernel::serial::SERIAL_PORT;

macro_rules! log {
    ($($arg:tt)*) => { print(format_args!($($arg)*)) };
}

fn print(args: core::fmt::Arguments) {
    unsafe { SERIAL_PORT.write_fmt(args) }
}

/// PCI class and subclass of USB controllers, and the programming interfaces of two kinds.
const SERIAL_BUS: u8 = 0x0C;
const USB: u8 = 0x03;
const XHCI: u32 = 0x30;
const EHCI: u32 = 0x20;
const INTEL: u16 = 0x8086;

// Operational registers.
const USBCMD: u64 = 0x00;
const USBSTS: u64 = 0x04;
const CRCR: u64 = 0x18;
const DCBAAP: u64 = 0x30;
const CONFIG: u64 = 0x38;
const PORTSC: u64 = 0x400; // + 0x10 per port

const CMD_RUN: u32 = 1 << 0;
const CMD_RESET: u32 = 1 << 1;
const STS_HALTED: u32 = 1 << 0;
const STS_NOT_READY: u32 = 1 << 11;

const PORT_CONNECTED: u32 = 1 << 0;
const PORT_ENABLED: u32 = 1 << 1;
const PORT_RESET: u32 = 1 << 4;
const PORT_POWER: u32 = 1 << 9;
/// Write-1-to-clear change bits.
const PORT_CHANGES: u32 = 0x7F << 17;
/// Bits that keep their value when written back; the rest act on a 1.
const PORT_KEEP: u32 = PORT_POWER | 0x0E00_C000;

// TRB types, in bits 10-15 of the control word.
const TRB_NORMAL: u32 = 1 << 10;
const TRB_SETUP: u32 = 2 << 10;
const TRB_DATA: u32 = 3 << 10;
const TRB_STATUS: u32 = 4 << 10;
const TRB_LINK: u32 = 6 << 10;
const TRB_ENABLE_SLOT: u32 = 9 << 10;
const TRB_DISABLE_SLOT: u32 = 10 << 10;
const TRB_ADDRESS_DEVICE: u32 = 11 << 10;
const TRB_CONFIGURE_EP: u32 = 12 << 10;
const TRB_EVALUATE_CTX: u32 = 13 << 10;
const TRB_RESET_EP: u32 = 14 << 10;
const TRB_SET_DEQUEUE: u32 = 16 << 10;
const EV_TRANSFER: u32 = 32;
const EV_COMMAND: u32 = 33;
const EV_PORT: u32 = 34;

const TRB_CYCLE: u32 = 1 << 0;
const TRB_TOGGLE: u32 = 1 << 1;
const TRB_IOC: u32 = 1 << 5;
const TRB_IMMEDIATE: u32 = 1 << 6;
const TRB_DIR_IN: u32 = 1 << 16;

const CC_SUCCESS: u32 = 1;
const CC_SHORT_PACKET: u32 = 13;

const EVENT_TRBS: usize = 256;
/// Reports a device can deliver between two polls.
const REPORT_BUFFERS: usize = 16;
const REPORT_MAX: usize = 64;

#[derive(Clone, Copy)]
#[repr(C)]
struct Trb {
    param: u64,
    status: u32,
    control: u32,
}

impl Trb {
    fn slot(&self) -> u8 { (self.control >> 24) as u8 }
    fn code(&self) -> u32 { self.status >> 24 }
}

/// Zeroed memory the controller can reach by physical address.
unsafe fn dma(bytes: usize) -> *mut u8 {
    // Page alignment satisfies every structure's alignment and boundary rule.
    unsafe { pa::alloc_dma(bytes) }.expect("xhci: out of memory") as *mut u8
}

fn phys<T>(p: *mut T) -> u64 {
    p as u64 - pa::get_hhdm_offset()
}

/// A ring we produce into; its last TRB links back to the first.
struct Ring {
    base: *mut Trb,
    len: usize,
    next: usize,
    cycle: u32,
}

impl Ring {
    unsafe fn new(len: usize) -> Self {
        unsafe {
            let base = dma((len + 1) * 16) as *mut Trb;
            base.add(len).write_volatile(Trb { param: phys(base), status: 0, control: TRB_LINK | TRB_TOGGLE });
            Self { base, len, next: 0, cycle: TRB_CYCLE }
        }
    }

    unsafe fn push(&mut self, param: u64, status: u32, control: u32) {
        unsafe {
            let p = self.base.add(self.next);
            p.write_volatile(Trb { param, status, control: control & !TRB_CYCLE | self.cycle ^ TRB_CYCLE });
            fence(Ordering::SeqCst);
            // The cycle bit hands the TRB over, so it must be written last.
            (&raw mut (*p).control).write_volatile(control & !TRB_CYCLE | self.cycle);
            self.next += 1;
            if self.next == self.len {
                fence(Ordering::SeqCst);
                let link = self.base.add(self.len);
                (&raw mut (*link).control).write_volatile(TRB_LINK | TRB_TOGGLE | self.cycle);
                self.cycle ^= TRB_CYCLE;
                self.next = 0;
            }
            fence(Ordering::SeqCst);
        }
    }

    /// Where the controller should continue, with the cycle bit it expects.
    fn dequeue_pointer(&self) -> u64 {
        phys(unsafe { self.base.add(self.next) }) | self.cycle as u64
    }
}

/// An interrupt-IN endpoint feeding a HID decoder.
struct Endpoint {
    dci: u8,
    ring: Ring,
    /// Buffer `i` always belongs to ring entry `i`.
    buffers: *mut u8,
    report_len: usize,
    hid: Hid,
}

impl Endpoint {
    unsafe fn queue(&mut self) {
        let buf = phys(unsafe { self.buffers.add(self.ring.next * REPORT_MAX) });
        unsafe { self.ring.push(buf, self.report_len as u32, TRB_NORMAL | TRB_IOC) };
    }
}

struct Device {
    port: u8,
    slot: u8,
    speed: u32,
    control: Ring,
    input_ctx: *mut u8,
    endpoints: Vec<Endpoint>,
}

struct Controller {
    op: u64,
    runtime: u64,
    doorbells: u64,
    ctx_size: usize,
    ports: u8,
    dcbaa: *mut u64,
    commands: Ring,
    events: *mut Trb,
    event_next: usize,
    event_cycle: u32,
    scratch: *mut u8,
    ports_changed: bool,
    devices: Vec<Device>,
}

static mut CONTROLLERS: Vec<Controller> = Vec::new();

unsafe fn r32(addr: u64) -> u32 { unsafe { (addr as *const u32).read_volatile() } }
unsafe fn w32(addr: u64, v: u32) { unsafe { (addr as *mut u32).write_volatile(v) } }
unsafe fn w64(addr: u64, v: u64) {
    unsafe { w32(addr, v as u32); w32(addr + 4, (v >> 32) as u32); }
}

fn delay(ms: u64) { wait(ms, || false); }

fn interface(dev: &PciDevice) -> u32 { pci::read32(dev.bus, dev.dev, dev.func, 0x08) >> 8 & 0xFF }

/// Intel's chipsets of about 2012 to 2015 have an older USB 2 controller, too, which has
/// the ports until they are switched over. The second register of each pair says which can be.
fn take_ports_over(dev: &PciDevice) {
    if dev.vendor != INTEL || !pci::of_class(SERIAL_BUS, USB).any(|d| d.vendor == INTEL && interface(&d) == EHCI) { return; }
    for (switch, possible) in [(0xD8, 0xDC), (0xD0, 0xD4)] {
        pci::write32(dev.bus, dev.dev, dev.func, switch, pci::read32(dev.bus, dev.dev, dev.func, possible));
    }
}

/// Programs, and on x86 the interrupts of older keyboards and mice, use the same state.
fn undisturbed<T>(f: impl FnOnce() -> T) -> T {
    let irq = cpu::irq_save();
    let result = f();
    cpu::irq_restore(irq);
    result
}

/// Start every xHCI controller and the input devices attached to it.
pub unsafe fn init() {
    unsafe {
        for dev in pci::of_class(SERIAL_BUS, USB).filter(|dev| interface(dev) == XHCI) {
            let Some((base, size)) = dev.mem_bar(0) else { continue };
            dev.enable_bus_mastering();
            log!("xhci: controller {:04x}:{:04x} at {base:#x}\n", dev.vendor, dev.device);
            let regs = match pa::map_mmio(base, size.min(0x1_0000)) {
                Ok(regs) => regs as u64,
                Err(why) => { log!("xhci: {why}\n"); continue; }
            };
            take_ports_over(&dev);
            if let Some(mut c) = Controller::start(regs) {
                c.scan_ports();
                (*(&raw mut CONTROLLERS)).push(c);
            }
        }
    }
}

/// Deliver pending input. Called from the GUI loop every frame.
pub unsafe fn poll() -> bool {
    let mut any = false;
    unsafe {
        for c in (*(&raw mut CONTROLLERS)).iter_mut() {
            while let Some(ev) = c.next_event() { any |= c.handle_event(ev); }
            if core::mem::take(&mut c.ports_changed) { c.scan_ports(); }
            for d in &mut c.devices {
                for e in &mut d.endpoints { any |= undisturbed(|| e.hid.repeat_keys()); }
            }
        }
    }
    any
}

impl Controller {
    unsafe fn start(regs: u64) -> Option<Self> {
        unsafe {
            let op = regs + (r32(regs) & 0xFF) as u64;
            let params1 = r32(regs + 0x04);
            let params2 = r32(regs + 0x08);
            let caps = r32(regs + 0x10);
            let slots = params1 & 0xFF;

            // Take the controller over from the firmware's USB driver.
            let mut ext = regs + ((caps >> 16) << 2) as u64;
            while ext != regs {
                let cap = r32(ext);
                if cap & 0xFF == 1 {
                    w32(ext, cap | 1 << 24);
                    wait(1000, || r32(ext) & 1 << 16 == 0);
                    // And it is not to be called for what happens there any more.
                    w32(ext + 4, r32(ext + 4) & 0x000E_1FEE | 0xE000_0000);
                }
                let step = (cap >> 8 & 0xFF) << 2;
                if step == 0 { break; }
                ext += step as u64;
            }

            w32(op + USBCMD, r32(op + USBCMD) & !CMD_RUN);
            wait(100, || r32(op + USBSTS) & STS_HALTED != 0);
            w32(op + USBCMD, CMD_RESET);
            if !wait(1000, || r32(op + USBCMD) & CMD_RESET == 0 && r32(op + USBSTS) & STS_NOT_READY == 0) {
                log!("xhci: reset timed out\n");
                return None;
            }

            // Device contexts; entry 0 lists the controller's own scratch pages.
            let dcbaa = dma(256 * 8) as *mut u64;
            let pages = (params2 >> 21 & 0x1F) << 5 | params2 >> 27;
            if pages > 0 {
                let list = dma(pages as usize * 8) as *mut u64;
                for i in 0..pages as usize { list.add(i).write_volatile(phys(dma(4096))); }
                dcbaa.write_volatile(phys(list));
            }
            w32(op + CONFIG, slots);
            w64(op + DCBAAP, phys(dcbaa));

            let commands = Ring::new(255);
            w64(op + CRCR, commands.dequeue_pointer());

            let events = dma(EVENT_TRBS * 16) as *mut Trb;
            let segments = dma(16) as *mut u64;
            segments.write_volatile(phys(events));
            segments.add(1).write_volatile(EVENT_TRBS as u64);
            let runtime = regs + (r32(regs + 0x18) & !0x1F) as u64;
            w32(runtime + 0x28, 1); // one event ring segment
            w64(runtime + 0x38, phys(events)); // dequeue pointer
            w64(runtime + 0x30, phys(segments)); // enables the ring, so last

            fence(Ordering::SeqCst);
            w32(op + USBCMD, CMD_RUN);
            if !wait(100, || r32(op + USBSTS) & STS_HALTED == 0) {
                log!("xhci: did not start\n");
                return None;
            }

            let c = Self {
                op,
                runtime,
                doorbells: regs + (r32(regs + 0x14) & !0x3) as u64,
                ctx_size: if caps & 1 << 2 != 0 { 64 } else { 32 },
                ports: (params1 >> 24) as u8,
                dcbaa,
                commands,
                events,
                event_next: 0,
                event_cycle: TRB_CYCLE,
                scratch: dma(4096),
                ports_changed: false,
                devices: Vec::new(),
            };
            log!("xhci: running, {} ports, {slots} slots\n", c.ports);
            for port in 1..=c.ports { c.write_port(port, PORT_POWER); }
            delay(100); // devices need time to show up after power-on
            Some(c)
        }
    }

    // ── Ports ────────────────────────────────────────────────────────────────

    unsafe fn port(&self, port: u8) -> u32 {
        unsafe { r32(self.op + PORTSC + (port as u64 - 1) * 0x10) }
    }

    /// Set `bits` in a port register without triggering anything else.
    unsafe fn write_port(&self, port: u8, bits: u32) {
        unsafe { w32(self.op + PORTSC + (port as u64 - 1) * 0x10, self.port(port) & PORT_KEEP | bits) }
    }

    /// Set up newly connected devices and forget the ones that left.
    unsafe fn scan_ports(&mut self) {
        unsafe {
            for port in 1..=self.ports {
                let status = self.port(port);
                self.write_port(port, status & PORT_CHANGES);
                let known = self.devices.iter().position(|d| d.port == port);
                match (status & PORT_CONNECTED != 0, known) {
                    (true, None) => self.attach(port),
                    // Reconnected since the last scan: it lost its address.
                    (true, Some(i)) if status & PORT_ENABLED == 0 => {
                        self.detach(i);
                        self.attach(port);
                    }
                    (false, Some(i)) => self.detach(i),
                    _ => {}
                }
            }
        }
    }

    unsafe fn detach(&mut self, index: usize) {
        let mut d = self.devices.remove(index);
        log!("xhci: port {} disconnected\n", d.port);
        for e in &mut d.endpoints { undisturbed(|| unsafe { e.hid.release_all() }); }
        // The rings are leaked: the controller may still be reading them.
        unsafe { self.command(0, TRB_DISABLE_SLOT | (d.slot as u32) << 24) };
    }

    unsafe fn attach(&mut self, port: u8) {
        unsafe {
            // USB 2 ports need a reset to become enabled; USB 3 ones do it alone.
            if self.port(port) & PORT_ENABLED == 0 {
                self.write_port(port, PORT_RESET);
                if !wait(500, || self.port(port) & (PORT_ENABLED | PORT_RESET) == PORT_ENABLED) {
                    log!("xhci: port {port} did not enable ({:#x})\n", self.port(port));
                    return;
                }
                delay(10);
            }
            self.write_port(port, PORT_CHANGES);
            let speed = self.port(port) >> 10 & 0xF;

            let Some(slot) = self.command(0, TRB_ENABLE_SLOT) else { return };
            let mut dev = Device {
                port, slot, speed,
                control: Ring::new(255),
                input_ctx: dma(self.ctx_size * 33),
                endpoints: Vec::new(),
            };
            // Devices we can't use (hubs, for one) are kept too, without endpoints,
            // so that later scans don't set them up again.
            if self.set_up(&mut dev).is_none() {
                self.command(0, TRB_DISABLE_SLOT | (slot as u32) << 24);
                return;
            }
            for e in &mut dev.endpoints {
                for _ in 0..REPORT_BUFFERS { e.queue(); }
                self.ring_doorbell(slot, e.dci);
            }
            self.devices.push(dev);
        }
    }

    // ── Enumeration ──────────────────────────────────────────────────────────

    /// Dword `dword` of entry `entry` in the device's input context. Entry 0
    /// says what to change, 1 is the slot, and 1 + n is endpoint context n.
    unsafe fn ctx(&self, dev: &Device, entry: usize, dword: usize) -> *mut u32 {
        unsafe { (dev.input_ctx.add(entry * self.ctx_size) as *mut u32).add(dword) }
    }

    unsafe fn write_endpoint(&self, dev: &Device, dci: usize, kind: u32, packet: u32, interval: u32, ring: &Ring) {
        unsafe {
            let e = dci + 1;
            let dequeue = ring.dequeue_pointer();
            self.ctx(dev, e, 0).write_volatile(interval << 16);
            self.ctx(dev, e, 1).write_volatile(packet << 16 | kind << 3 | 3 << 1); // 3 retries
            self.ctx(dev, e, 2).write_volatile(dequeue as u32);
            self.ctx(dev, e, 3).write_volatile((dequeue >> 32) as u32);
            self.ctx(dev, e, 4).write_volatile(packet << 16 | 8.max(packet));
        }
    }

    unsafe fn set_up(&mut self, dev: &mut Device) -> Option<()> {
        unsafe {
            let slot_bits = (dev.slot as u32) << 24;
            let input = phys(dev.input_ctx);
            self.dcbaa.add(dev.slot as usize).write_volatile(phys(dma(self.ctx_size * 32)));

            // Give the device an address, with a safe packet size for its speed.
            let packet = match dev.speed { 1 | 2 => 8, 3 => 64, _ => 512 };
            self.ctx(dev, 0, 1).write_volatile(0b11); // add slot + endpoint 0
            self.ctx(dev, 1, 0).write_volatile(1 << 27 | dev.speed << 20);
            self.ctx(dev, 1, 1).write_volatile((dev.port as u32) << 16);
            self.write_endpoint(dev, 1, 4, packet, 0, &dev.control);
            self.command(input, TRB_ADDRESS_DEVICE | slot_bits)?;
            delay(10);

            // The first 8 bytes give the real packet size of endpoint 0.
            let d = self.descriptor(dev, 0x80, 0x0100, 0, 8)?;
            let real = d[7] as u32;
            if dev.speed <= 3 && real != packet && real >= 8 {
                self.ctx(dev, 0, 1).write_volatile(0b10);
                self.write_endpoint(dev, 1, 4, real, 0, &dev.control);
                self.command(input, TRB_EVALUATE_CTX | slot_bits)?;
            }
            let d = self.descriptor(dev, 0x80, 0x0100, 0, 18)?;
            log!("usb: port {} device {:02x}{:02x}:{:02x}{:02x} class {} speed {}\n",
                 dev.port, d[9], d[8], d[11], d[10], d[4], dev.speed);

            let head = self.descriptor(dev, 0x80, 0x0200, 0, 9)?;
            let config = self.descriptor(dev, 0x80, 0x0200, 0, u16::from_le_bytes([head[2], head[3]]))?;
            self.request(dev, 0x00, 9, config[5] as u16, 0, 0)?; // SET_CONFIGURATION

            // Walk the interfaces. A HID interface is followed by its HID
            // descriptor (report descriptor length) and its endpoints.
            let mut interface: Option<[u8; 9]> = None;
            let mut hid_len = 0u16;
            let (mut added, mut last) = (1u32, 1usize);
            let mut rest = &config[..];
            while rest.len() >= 2 && rest[0] >= 2 && rest.len() >= rest[0] as usize {
                let (d, tail) = rest.split_at(rest[0] as usize);
                rest = tail;
                match (d[1], d.len()) {
                    (4, 9..) => interface = (d[5] == 3 && d[3] == 0).then(|| d[..9].try_into().unwrap()),
                    (0x21, 9..) => hid_len = u16::from_le_bytes([d[7], d[8]]),
                    (5, 7..) if d[2] & 0x80 != 0 && d[3] & 3 == 3 => {
                        let Some(i) = interface.take() else { continue };
                        let Some(hid) = self.hid_for(dev, &i, hid_len) else { continue };
                        let dci = (d[2] & 0xF) as usize * 2 + 1;
                        let packet = u16::from_le_bytes([d[4], d[5]]) as u32 & 0x7FF;
                        // Low and full speed count in ms, the others in powers
                        // of two of 125 us; the context wants the latter.
                        let interval = match dev.speed {
                            1 | 2 => 3 + d[6].max(1).ilog2(),
                            _ => d[6].clamp(1, 16) as u32 - 1,
                        };
                        let ring = Ring::new(REPORT_BUFFERS);
                        self.write_endpoint(dev, dci, 7, packet, interval, &ring);
                        added |= 1 << dci;
                        last = last.max(dci);
                        dev.endpoints.push(Endpoint {
                            dci: dci as u8, ring, hid,
                            buffers: dma(REPORT_BUFFERS * REPORT_MAX),
                            report_len: (packet as usize).min(REPORT_MAX),
                        });
                    }
                    _ => {}
                }
            }
            if dev.endpoints.is_empty() { return Some(()); }
            self.ctx(dev, 0, 1).write_volatile(added);
            self.ctx(dev, 1, 0).write_volatile((last as u32) << 27 | dev.speed << 20);
            self.command(input, TRB_CONFIGURE_EP | slot_bits)?;
            Some(())
        }
    }

    /// Pick the decoder for a HID interface, or None if it isn't one we use.
    unsafe fn hid_for(&mut self, dev: &mut Device, interface: &[u8; 9], report_len: u16) -> Option<Hid> {
        let number = interface[2] as u16;
        if interface[6] == 1 && interface[7] == 1 {
            // A keyboard with the fixed "boot" report format: ask for that,
            // and for reports only when something changes.
            unsafe {
                self.request(dev, 0x21, 0x0B, 0, number, 0)?;
                let _ = self.request(dev, 0x21, 0x0A, 0, number, 0); // optional
            }
            log!("usb: keyboard on port {}\n", dev.port);
            return Some(Hid::keyboard());
        }
        let desc = unsafe { self.descriptor(dev, 0x81, 0x2200, number, report_len)? };
        let hid = usb_hid::parse_pointer(&desc)?;
        log!("usb: pointer on port {} ({})\n", dev.port, hid.describe());
        Some(hid)
    }

    unsafe fn descriptor(&mut self, dev: &mut Device, kind: u8, value: u16, index: u16, len: u16) -> Option<Vec<u8>> {
        let len = len.min(4096);
        unsafe {
            self.request(dev, kind, 6, value, index, len)?;
            Some(core::slice::from_raw_parts(self.scratch, len as usize).to_vec())
        }
    }

    /// One control transfer; any data arrives in `self.scratch`.
    unsafe fn request(&mut self, dev: &mut Device, kind: u8, req: u8, value: u16, index: u16, len: u16) -> Option<()> {
        unsafe {
            let setup = kind as u64 | (req as u64) << 8 | (value as u64) << 16
                | (index as u64) << 32 | (len as u64) << 48;
            let has_data = len > 0;
            core::ptr::write_bytes(self.scratch, 0, len as usize);
            dev.control.push(setup, 8, TRB_SETUP | TRB_IMMEDIATE | if has_data { 3 << 16 } else { 0 });
            if has_data {
                dev.control.push(phys(self.scratch), len as u32, TRB_DATA | TRB_DIR_IN);
            }
            dev.control.push(0, 0, TRB_STATUS | TRB_IOC | if has_data { 0 } else { TRB_DIR_IN });
            self.ring_doorbell(dev.slot, 1);

            let slot = dev.slot;
            let ev = self.wait_event(|e| {
                e.control >> 10 & 0x3F == EV_TRANSFER && e.slot() == slot && e.control >> 16 & 0x1F == 1
            });
            match ev.map(|e| e.code()) {
                Some(CC_SUCCESS | CC_SHORT_PACKET) => return Some(()),
                Some(code) => log!("usb: port {} request {req:#x} failed, code {code}\n", dev.port),
                None => log!("usb: port {} request {req:#x} timed out\n", dev.port),
            }
            // A refused request halts the endpoint; restart it past the failure.
            let target = (slot as u32) << 24 | 1 << 16;
            self.command(0, TRB_RESET_EP | target);
            self.command(dev.control.dequeue_pointer(), TRB_SET_DEQUEUE | target);
            None
        }
    }

    // ── Commands and events ──────────────────────────────────────────────────

    unsafe fn ring_doorbell(&self, slot: u8, target: u8) {
        fence(Ordering::SeqCst);
        unsafe {
            cpu::device_fence();
            w32(self.doorbells + slot as u64 * 4, target as u32);
        }
    }

    /// Run a command; returns the slot it concerned if it succeeded.
    unsafe fn command(&mut self, param: u64, control: u32) -> Option<u8> {
        unsafe {
            self.commands.push(param, 0, control);
            self.ring_doorbell(0, 0);
            let ev = self.wait_event(|e| e.control >> 10 & 0x3F == EV_COMMAND);
            match ev {
                Some(e) if e.code() == CC_SUCCESS => Some(e.slot()),
                other => {
                    log!("xhci: command {} failed, code {}\n", control >> 10 & 0x3F, other.map_or(0, |e| e.code()));
                    None
                }
            }
        }
    }

    /// Wait for a matching event, handling any others that come first.
    unsafe fn wait_event(&mut self, wanted: impl Fn(&Trb) -> bool) -> Option<Trb> {
        let mut result = None;
        wait(1000, || unsafe {
            while let Some(ev) = self.next_event() {
                if wanted(&ev) {
                    result = Some(ev);
                    return true;
                }
                self.handle_event(ev);
            }
            false
        });
        result
    }

    unsafe fn next_event(&mut self) -> Option<Trb> {
        unsafe {
            let p = self.events.add(self.event_next);
            if (&raw const (*p).control).read_volatile() & TRB_CYCLE != self.event_cycle { return None; }
            fence(Ordering::SeqCst); // read the rest only after the cycle bit
            let ev = p.read_volatile();
            self.event_next += 1;
            if self.event_next == EVENT_TRBS {
                self.event_next = 0;
                self.event_cycle ^= TRB_CYCLE;
            }
            // Tell the controller how far we got; bit 3 clears "handler busy".
            w64(self.runtime + 0x38, phys(self.events.add(self.event_next)) | 1 << 3);
            Some(ev)
        }
    }

    /// Returns true if the event carried input.
    unsafe fn handle_event(&mut self, ev: Trb) -> bool {
        match ev.control >> 10 & 0x3F {
            EV_PORT => { self.ports_changed = true; false }
            EV_TRANSFER => {
                let dci = (ev.control >> 16 & 0x1F) as u8;
                let Some(d) = self.devices.iter_mut().find(|d| d.slot == ev.slot()) else { return false };
                let Some(e) = d.endpoints.iter_mut().find(|e| e.dci == dci) else { return false };
                if !matches!(ev.code(), CC_SUCCESS | CC_SHORT_PACKET) {
                    log!("usb: port {} input stopped, code {}\n", d.port, ev.code());
                    return false;
                }
                let index = (ev.param.wrapping_sub(phys(e.ring.base)) / 16) as usize;
                if index >= REPORT_BUFFERS { return false; }
                let len = e.report_len.saturating_sub((ev.status & 0xFF_FFFF) as usize);
                unsafe {
                    let report = core::slice::from_raw_parts(e.buffers.add(index * REPORT_MAX), len);
                    undisturbed(|| e.hid.report(report));
                    e.queue();
                }
                let slot = d.slot;
                unsafe { self.ring_doorbell(slot, dci) };
                true
            }
            _ => false,
        }
    }
}
