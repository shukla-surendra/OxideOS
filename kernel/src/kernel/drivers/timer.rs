// src/kernel/timer.rs - 64-bit timer implementation
use crate::kernel::serial::SERIAL_PORT;
use crate::kernel::interrupts::TIMER_TICKS;
use core::arch::asm;
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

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

const TICK_NS: u64 = 10_000_000;

/// The processor's own counter at the last tick, and how far it gets in one.
static TICK_AT: AtomicU64 = AtomicU64::new(0);
static PER_TICK: AtomicU64 = AtomicU64::new(0);

/// The interrupt for a tick has come, and is about to be counted as number `tick`.
pub fn mark(tick: u64) {
    /// A tick and its counter to measure from.
    static FROM: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
    let now = crate::kernel::arch::cpu::cycles();
    let [from, at] = [FROM[0].load(Relaxed), FROM[1].load(Relaxed)];
    if from == 0 || now <= at || tick <= from {
        // The first, or the counter began anew, as after a pause of the machine.
        FROM[0].store(tick, Relaxed);
        FROM[1].store(now, Relaxed);
    } else {
        PER_TICK.store((now - at) / (tick - from), Relaxed);
    }
    TICK_AT.store(now, Relaxed);
}

/// Nanoseconds since the start: the ticks, and how much of the next is over by the
/// processor's counter. Never less than it said before, also to another core.
pub fn nanos() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let (ticks, at, per) = (unsafe { get_ticks() }, TICK_AT.load(Relaxed), PER_TICK.load(Relaxed));
    let over = crate::kernel::arch::cpu::cycles().saturating_sub(at);
    let part = if per == 0 { 0 } else { (over.min(per) * TICK_NS / per).min(TICK_NS - 1) };
    let now = ticks * TICK_NS + part;
    LAST.fetch_max(now, Relaxed).max(now)
}

/// The first tick at which `ns` nanoseconds from now are over.
pub fn tick_after(ns: u64) -> u64 { nanos().saturating_add(ns).div_ceil(TICK_NS) }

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