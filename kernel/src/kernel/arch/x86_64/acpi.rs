//! What the firmware says about the machine in its ACPI tables: how to switch it off,
//! a clock with a known speed, and the power button, which is also how a virtual
//! machine is asked to end (EC2's "Stop instance", `system_powerdown` in QEMU).
//!
//! There is no interpreter for ACPI's own language; the one value needed from there
//! is looked for.

use core::arch::asm;

use super::page_table::DIRECT_MAP;
use crate::kernel::arch::cpu;
use crate::kernel::paging_allocator::map_mmio;
use crate::kernel::serial::SERIAL_PORT;

const POWER_BUTTON: u16 = 1 << 8;

#[derive(Clone, Copy)]
struct Power {
    /// Ports: events (state, then what is enabled) and control, of the two blocks.
    events: [u16; 2],
    enabled: u16,
    control: [u16; 2],
    /// What to write there for "off".
    off: Option<[u16; 2]>,
    /// A port that counts at 3.579545 MHz.
    clock: u16,
}
static mut POWER: Option<Power> = None;

unsafe fn inw(port: u16) -> u16 { let v; unsafe { asm!("in ax, dx", in("dx") port, out("ax") v, options(nomem, nostack)); } v }
unsafe fn inl(port: u16) -> u32 { let v; unsafe { asm!("in eax, dx", in("dx") port, out("eax") v, options(nomem, nostack)); } v }
unsafe fn outw(port: u16, v: u16) { unsafe { asm!("out dx, ax", in("dx") port, in("ax") v, options(nomem, nostack)); } }
unsafe fn outb(port: u16, v: u8) { unsafe { asm!("out dx, al", in("dx") port, in("al") v, options(nomem, nostack)); } }

/// Memory of the firmware, which is not in the direct map.
unsafe fn firmware(at: u64, len: usize) -> Option<&'static [u8]> {
    if at == 0 || len > 4 << 20 { return None; }
    let virt = unsafe { map_mmio(at, len) }.ok()?;
    Some(unsafe { core::slice::from_raw_parts(virt as *const u8, len) })
}

fn number(bytes: &[u8], at: usize, len: usize) -> u64 {
    bytes.get(at..at + len).map_or(0, |b| b.iter().rev().fold(0, |n, &b| n << 8 | b as u64))
}

/// A table with its header, which says how long it is.
unsafe fn table(at: u64) -> Option<&'static [u8]> {
    let len = number(unsafe { firmware(at, 36) }?, 4, 4) as usize;
    if len < 36 { return None; }
    unsafe { firmware(at, len) }
}

/// All tables that the root lists. The DSDT is not one of them.
unsafe fn tables() -> Option<impl Iterator<Item = &'static [u8]>> {
    // Depending on the boot loader's version this is an address in the direct map.
    let at = crate::RSDP_REQUEST.get_response()?.address() as u64;
    let root = unsafe { firmware(if at >= DIRECT_MAP { at - DIRECT_MAP } else { at }, 36) }?;
    if !root.starts_with(b"RSD PTR ") { return None; }
    let (list, size) = match number(root, 24, 8) {
        wide if root[15] >= 2 && wide != 0 => (wide, 8),
        _ => (number(root, 16, 4), 4),
    };
    let list = unsafe { table(list) }?;
    Some(list[36..].chunks_exact(size).filter_map(move |entry| unsafe { table(number(entry, 0, size)) }))
}

/// The two values that mean "off", from `Name (_S5, Package () {a, b, ...})`.
fn off_values(code: &[u8]) -> Option<[u16; 2]> {
    // The last byte begins a package.
    code.windows(5).enumerate().filter(|(_, w)| w == b"_S5_\x12").find_map(|(at, w)| {
        let at = at + w.len();
        // The length of the package takes one byte, and more if its top bits say so; then
        // comes the number of its elements.
        let mut rest = code.get(at + (code.get(at)? >> 6) as usize + 2..)?;
        let mut value = || {
            // Zero, One, or a number of 1, 2, 4 or 8 bytes; only the lowest matters.
            let (v, len) = match *rest.first()? { n @ 0..=1 => (n, 1), 0x0A => (*rest.get(1)?, 2), 0x0B => (*rest.get(1)?, 3), 0x0C => (*rest.get(1)?, 5), 0x0E => (*rest.get(1)?, 9), _ => return None };
            rest = rest.get(len..)?;
            Some(sleep(v))
        };
        Some([value()?, value()?])
    })
}

/// What makes the machine sleep in one of its eight ways.
fn sleep(way: u8) -> u16 { (way as u16 & 7) << 10 | 1 << 13 }

/// Read the tables, and take over the power button. Needs the heap.
pub unsafe fn init() {
    unsafe {
        let Some(facts) = tables().and_then(|mut all| all.find(|t| t.starts_with(b"FACP"))) else { SERIAL_PORT.write_str("[acpi] no tables\n"); return };
        let port = |at| number(facts, at, 4) as u16;
        let code = match number(facts, 140, 8) { 0 => number(facts, 40, 4), wide => wide };
        // Usually there, but any of the further tables with code may have it.
        let code = || table(code).into_iter().chain(tables().into_iter().flatten().filter(|t| t.starts_with(b"SSDT")));
        let power = Power {
            events: [port(56), port(60)], enabled: number(facts, 88, 1) as u16 / 2, control: [port(64), port(68)],
            off: code().find_map(off_values), clock: port(76),
        };
        if power.events[0] == 0 || power.control[0] == 0 { SERIAL_PORT.write_str("[acpi] no power button\n"); return; }

        // Until told that somebody listens, the firmware handles the button itself.
        const LISTENING: u16 = 1;
        let (command, listen) = (port(48), number(facts, 52, 1) as u8);
        if inw(power.control[0]) & LISTENING == 0 && command != 0 && listen != 0 {
            outb(command, listen);
            for _ in 0..1_000_000 { if inw(power.control[0]) & LISTENING != 0 { break; } cpu::spin_hint(); }
        }
        for block in power.events.into_iter().filter(|&p| p != 0) {
            outw(block, POWER_BUTTON); // forget an earlier press
            outw(block + power.enabled, POWER_BUTTON);
        }
        SERIAL_PORT.write_fmt(format_args!("[acpi] power button at {:#x}, off {}\n", power.events[0], if power.off.is_some() { "known" } else { "unknown" }));
        if power.off.is_none() {
            // For whoever has to find out why.
            for t in code() {
                SERIAL_PORT.write_fmt(format_args!("[acpi] {} of {} bytes", core::str::from_utf8(&t[..4]).unwrap_or("?"), t.len()));
                for at in (0..t.len() - 4).filter(|&at| t[at..].starts_with(b"_S5")) { SERIAL_PORT.write_fmt(format_args!(", {:02x?}", &t[at.saturating_sub(4)..(at + 20).min(t.len())])); }
                SERIAL_PORT.write_str("\n");
            }
        }
        POWER = Some(power);
    }
}

/// Was the power button pressed since the last time?
pub fn power_button() -> bool {
    let Some(power) = (unsafe { POWER }) else { return false };
    power.events.into_iter().filter(|&p| p != 0).any(|block| unsafe {
        let pressed = inw(block) & POWER_BUTTON != 0;
        if pressed { outw(block, POWER_BUTTON); }
        pressed
    })
}

/// Switch off as the tables say, or else in the ways that are common.
pub unsafe fn off() {
    let Some(Power { control, off, .. }) = (unsafe { POWER }) else { return };
    let ways = match off { Some(values) => [Some(values), None, None], None => [0, 5, 7].map(|way| Some([sleep(way); 2])) };
    for values in ways.into_iter().flatten() {
        for (port, value) in control.into_iter().zip(values).filter(|c| c.0 != 0) { unsafe { outw(port, value) } }
        unsafe { wait_ms(100); }
    }
}

/// Whether `ticks_passed` has a clock that runs.
static mut COUNTING: Option<(u32, u64)> = None;

/// From now on, `ticks_passed` knows. Not before `wait_ms` was seen to work.
pub unsafe fn count_ticks() {
    if let Some(p) = unsafe { POWER } { unsafe { COUNTING = Some((inl(p.clock), 0)); } }
}

/// Whether `ticks_passed` counts by a clock.
pub fn counts_ticks() -> bool { unsafe { (*(&raw const POWER)).is_some() && (*(&raw const COUNTING)).is_some() } }

/// How many ticks of 10 ms went by since the last call, for the timer's interrupt: one is
/// lost if it can't be handled in time, and a server's clock would soon be wrong. And how
/// many nanoseconds of the next are over.
pub fn ticks_passed() -> (u64, u64) {
    // The clock counts 393750 / 11 times per tick.
    const TICK: u64 = 393_750;
    unsafe {
        let (Some(p), Some((last, rest))) = (POWER, COUNTING) else { return (1, 0) };
        let now = inl(p.clock);
        let rest = rest + (now.wrapping_sub(last) & 0xFF_FFFF) as u64 * 11;
        COUNTING = Some((now, rest % TICK));
        (rest / TICK, rest % TICK * 10_000_000 / TICK)
    }
}

/// Wait for some milliseconds, at most 1000, without a timer interrupt. False if
/// there is no clock for that.
pub unsafe fn wait_ms(ms: u32) -> bool { unsafe { wait(ms * 3580) } }

/// About a tenth of a millisecond, or somewhat like it without a clock.
pub unsafe fn wait_100us() {
    if !unsafe { wait(358) } { for _ in 0..50_000 { cpu::spin_hint(); } }
}

unsafe fn wait(counts: u32) -> bool {
    let port = match unsafe { POWER } { Some(p) if p.clock != 0 => p.clock, _ => return false };
    let begun = unsafe { inl(port) };
    // It has 24 bits, or more. One that stands still must not hold us up.
    for _ in 0..200_000_000u32 {
        if unsafe { inl(port) }.wrapping_sub(begun) & 0xFF_FFFF >= counts { return true; }
        cpu::spin_hint();
    }
    false
}
