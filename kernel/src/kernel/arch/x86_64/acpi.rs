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

unsafe fn find(signature: &[u8]) -> Option<&'static [u8]> {
    // Depending on the boot loader's version this is an address in the direct map.
    let at = crate::RSDP_REQUEST.get_response()?.address() as u64;
    let root = unsafe { firmware(if at >= DIRECT_MAP { at - DIRECT_MAP } else { at }, 36) }?;
    if !root.starts_with(b"RSD PTR ") { return None; }
    let (list, size) = match number(root, 24, 8) {
        wide if root[15] >= 2 && wide != 0 => (wide, 8),
        _ => (number(root, 16, 4), 4),
    };
    let list = unsafe { table(list) }?;
    list[36..].chunks_exact(size).filter_map(|entry| unsafe { table(number(entry, 0, size)) }).find(|t| t.starts_with(signature))
}

/// The two values that mean "off", from `Name (_S5, Package () {a, b, ...})`.
fn off_values(code: &[u8]) -> Option<[u16; 2]> {
    const PACKAGE: u8 = 0x12;
    let at = code.windows(5).position(|w| w == [b'_', b'S', b'5', b'_', PACKAGE])? + 5;
    // The length of the package takes one byte, and more if its top bits say so; then
    // comes the number of its elements.
    let mut rest = code.get(at + (code.get(at)? >> 6) as usize + 2..)?;
    let mut value = || {
        let (v, len) = match *rest.first()? { n @ 0..=1 => (n, 1), 0x0A => (*rest.get(1)?, 2), _ => return None };
        rest = &rest[len..];
        Some((v as u16 & 7) << 10 | 1 << 13)
    };
    Some([value()?, value()?])
}

/// Read the tables, and take over the power button. Needs the heap.
pub unsafe fn init() {
    unsafe {
        let Some(facts) = find(b"FACP") else { SERIAL_PORT.write_str("[acpi] no tables\n"); return };
        let port = |at| number(facts, at, 4) as u16;
        let code = match number(facts, 140, 8) { 0 => number(facts, 40, 4), wide => wide };
        let power = Power {
            events: [port(56), port(60)], enabled: number(facts, 88, 1) as u16 / 2, control: [port(64), port(68)],
            off: table(code).and_then(off_values), clock: port(76),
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

/// Switch off, if the tables said how.
pub unsafe fn off() {
    let Some(Power { control, off: Some(values), .. }) = (unsafe { POWER }) else { return };
    for (port, value) in control.into_iter().zip(values).filter(|c| c.0 != 0) { unsafe { outw(port, value) } }
    for _ in 0..1_000_000 { cpu::spin_hint(); }
}

/// Whether `ticks_passed` has a clock that runs.
static mut COUNTING: Option<(u32, u64)> = None;

/// From now on, `ticks_passed` knows. Not before `wait_ms` was seen to work.
pub unsafe fn count_ticks() {
    if let Some(p) = unsafe { POWER } { unsafe { COUNTING = Some((inl(p.clock), 0)); } }
}

/// How many ticks of 10 ms went by since the last call, for the timer's interrupt: one is
/// lost if it can't be handled in time, and a server's clock would soon be wrong.
pub fn ticks_passed() -> u64 {
    // The clock counts 393750 / 11 times per tick.
    const TICK: u64 = 393_750;
    unsafe {
        let (Some(p), Some((last, rest))) = (POWER, COUNTING) else { return 1 };
        let now = inl(p.clock);
        let rest = rest + (now.wrapping_sub(last) & 0xFF_FFFF) as u64 * 11;
        COUNTING = Some((now, rest % TICK));
        rest / TICK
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
