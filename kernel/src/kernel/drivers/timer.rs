// src/kernel/timer.rs - 64-bit timer implementation
use crate::kernel::serial::SERIAL_PORT;
use crate::kernel::interrupts::TIMER_TICKS;
use core::arch::asm;
use core::sync::atomic::{AtomicU64, Ordering::{Acquire, Relaxed, Release}, fence};

pub unsafe fn init(freq_hz: u32) {
    // PIT base frequency is ~1.193182 MHz (same in 64-bit)
    let pit_freq = 1_193_182;
    let divisor = pit_freq / freq_hz;
    
    // Validate divisor
    if divisor > 0xFFFF {
        SERIAL_PORT.write_str("64-bit Timer init - ERROR: Divisor too large: ");
        SERIAL_PORT.write_hex(divisor);
        SERIAL_PORT.write_str("\n");
        return;
    }
    
    // Program PIT (Channel 0, Mode 2, Rate Generator)
    let divisor_low = (divisor & 0xFF) as u8;
    let divisor_high = ((divisor >> 8) & 0xFF) as u8;
    
    SERIAL_PORT.write_str("64-bit Timer init - Frequency: ");
    SERIAL_PORT.write_decimal(freq_hz);
    SERIAL_PORT.write_str("Hz, Divisor: ");
    SERIAL_PORT.write_hex(divisor);
    SERIAL_PORT.write_str("\n");
    
    // Send command: Channel 0, Lo/Hi byte, Mode 2, Binary
    // Note: Port I/O instructions work the same in 64-bit mode
    asm!(
        "out dx, al", 
        in("dx") 0x43u16, 
        in("al") 0x34u8,
        options(nostack, nomem)
    );
    
    // Send divisor low byte
    asm!(
        "out dx, al", 
        in("dx") 0x40u16, 
        in("al") divisor_low,
        options(nostack, nomem)
    );
    
    // Send divisor high byte
    asm!(
        "out dx, al", 
        in("dx") 0x40u16, 
        in("al") divisor_high,
        options(nostack, nomem)
    );
    
    SERIAL_PORT.write_str("64-bit PIT programmed - Command: 0x34, Divisor Low: ");
    SERIAL_PORT.write_hex(divisor_low as u32);
    SERIAL_PORT.write_str(", High: ");
    SERIAL_PORT.write_hex(divisor_high as u32);
    SERIAL_PORT.write_str("\n");
}

pub unsafe fn get_ticks() -> u64 {
    // The interrupt changes it, also while a loop here waits for that.
    unsafe { (&raw const TIMER_TICKS).read_volatile() }
}

use crate::kernel::proc::due::TICK_NS;
pub use crate::kernel::arch::x86_64::apic::arm;

/// A moment: the time since the start, and what the processor's own counter was. From there
/// the counter tells how much later it is, at so many cycles per tick, but it is believed
/// only so far. `CHANGES` is odd while they change.
static AT_NS: AtomicU64 = AtomicU64::new(0);
static AT: AtomicU64 = AtomicU64::new(0);
static PER_TICK: AtomicU64 = AtomicU64::new(0);
static MOST: AtomicU64 = AtomicU64::new(0);
static CHANGES: AtomicU64 = AtomicU64::new(0);

/// It is `ns` nanoseconds since the start, and the next interrupt says so again at the
/// latest `most` from now. For the timer's interrupt on the first core.
pub fn mark(ns: u64, most: u64) {
    /// The moment to measure from how fast the counter is.
    static FROM: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
    const LONG: u64 = 100 * TICK_NS;
    let now = crate::kernel::arch::cpu::cycles();
    let [from, at] = [FROM[0].load(Relaxed), FROM[1].load(Relaxed)];
    let known = PER_TICK.load(Relaxed);
    let mut per = known;
    // The first, or the counter began anew, as after a pause of the machine.
    let anew = from == 0 || now <= at || ns < from;
    if !anew && (known == 0 && ns - from >= TICK_NS || ns - from >= LONG) {
        per = ((now - at) as u128 * TICK_NS as u128 / (ns - from) as u128) as u64;
    }
    if anew || ns - from >= LONG {
        FROM[0].store(ns, Relaxed);
        FROM[1].store(now, Relaxed);
    }
    let changes = CHANGES.load(Relaxed);
    CHANGES.store(changes + 1, Relaxed);
    fence(Release);
    for (what, value) in [(&AT_NS, ns), (&AT, now), (&PER_TICK, per), (&MOST, most)] { what.store(value, Relaxed); }
    CHANGES.store(changes + 2, Release);
}

/// Nanoseconds since the start. Never less than it said before, also to another core.
pub fn nanos() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = loop {
        let changes = CHANGES.load(Acquire);
        let [ns, at, per, most] = [&AT_NS, &AT, &PER_TICK, &MOST].map(|v| v.load(Relaxed));
        let cycles = crate::kernel::arch::cpu::cycles().saturating_sub(at);
        fence(Acquire);
        if changes % 2 != 0 || changes != CHANGES.load(Relaxed) { core::hint::spin_loop(); continue; }
        let later = if per == 0 { 0 } else { (cycles as u128 * TICK_NS as u128 / per as u128).min(most as u128) as u64 };
        break ns + later;
    };
    LAST.fetch_max(now, Relaxed).max(now)
}

// Additional 64-bit specific timer functions

/// Get uptime in milliseconds (assuming 100Hz timer)
pub unsafe fn get_uptime_ms() -> u64 {
    TIMER_TICKS * 10  // 100Hz = 10ms per tick
}

/// Get uptime in seconds
pub unsafe fn get_uptime_seconds() -> u64 {
    TIMER_TICKS / 100  // 100Hz = 100 ticks per second
}

/// Sleep for approximately the specified number of ticks
/// Note: This is a busy-wait sleep - not suitable for production
pub unsafe fn sleep_ticks(ticks: u64) {
    let start = TIMER_TICKS;
    while (TIMER_TICKS - start) < ticks {
        asm!("pause", options(nostack, nomem)); // CPU hint for spin-wait loops
    }
}

/// High precision timer using RDTSC (Read Time-Stamp Counter)
/// Returns CPU cycles since reset
pub unsafe fn rdtsc() -> u64 {
    let low: u32;
    let high: u32;
    asm!(
        "rdtsc",
        out("eax") low,
        out("edx") high,
        options(nostack, nomem)
    );
    ((high as u64) << 32) | (low as u64)
}