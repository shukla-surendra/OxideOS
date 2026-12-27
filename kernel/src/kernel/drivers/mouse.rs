// src/kernel/drivers/mouse.rs — PS/2 mouse packet decoder + cursor state

use crate::kernel::serial::SERIAL_PORT;
use crate::kernel::interrupts::MOUSE_CURSOR;
use crate::kernel::interrupts::MOUSE_CONTROLLER;

const MOUSE_PACKET_DEBUG_LOGGING: bool = false;


#[derive(Copy, Clone)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}


pub struct MouseCursor {
    pub x: i64,
    pub y: i64,
    pub visible: bool,
    pub color: u32,
}

/// Percent of the usual speed, and whether the wheel turns the other way.
static SPEED: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(100);
static WHEEL_REVERSED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

#[allow(dead_code)] // the headless build has no settings
pub fn set_speed(percent: u32, wheel_reversed: bool) {
    SPEED.store(percent, core::sync::atomic::Ordering::Relaxed);
    WHEEL_REVERSED.store(wheel_reversed, core::sync::atomic::Ordering::Relaxed);
}

/// Get cursor position from interrupt system
pub fn get_mouse_position() -> Option<(i64, i64)> {
    unsafe {
        // Use addr_of! for safe static access
        let cursor_ptr = core::ptr::addr_of!(MOUSE_CURSOR);
        (*cursor_ptr).as_ref().map(|cursor| cursor.get_position())
    }
}

/// True once for each left-button press since the last call, even if the
/// button was already released again. The GUI loop samples button state once
/// per frame; a quick click during a slow frame would otherwise be lost.
pub fn take_left_press() -> bool {
    let was_enabled = crate::kernel::cpu::irq_save();
    let pressed = unsafe {
        match (*core::ptr::addr_of_mut!(MOUSE_CONTROLLER)).as_mut() {
            Some(mouse) => core::mem::replace(&mut mouse.left_press_latch, false),
            None => false,
        }
    };
    crate::kernel::cpu::irq_restore(was_enabled);
    pressed
}

/// Wheel movement since the last call, in notches; positive = scroll down.
pub fn take_wheel() -> i32 {
    let was_enabled = crate::kernel::cpu::irq_save();
    let notches = unsafe {
        (*core::ptr::addr_of_mut!(MOUSE_CONTROLLER)).as_mut()
            .map_or(0, |mouse| core::mem::take(&mut mouse.wheel))
    };
    crate::kernel::cpu::irq_restore(was_enabled);
    if WHEEL_REVERSED.load(core::sync::atomic::Ordering::Relaxed) { -notches } else { notches }
}

/// Check if mouse button is pressed - FIXED VERSION
pub fn is_mouse_button_pressed(button: MouseButton) -> bool {
    unsafe {
        // Use addr_of! for safe static access
        let controller_ptr = core::ptr::addr_of!(MOUSE_CONTROLLER);
        if let Some(ref mouse) = (*controller_ptr).as_ref() {
            match button {
                MouseButton::Left => mouse.is_left_clicked(),
                MouseButton::Right => mouse.is_right_clicked(),
                MouseButton::Middle => mouse.middle_button,
            }
        } else {
            false
        }
    }
}

impl MouseCursor {
    pub fn new() -> Self {
        Self {
            x: 400,
            y: 300,
            visible: true,
            color: 0xFFFFFFFF, // White
        }
    }

    pub fn update(&mut self, dx: i16, dy: i16, screen_width: u64, screen_height: u64) {
        // Smooth acceleration tuned for QEMU PS/2 emulation.
        // Raw deltas in QEMU are already ~1:1 with pixel distance, so heavy
        // multiplication makes the cursor fly.  Use a gentle linear curve:
        // 1× below 4, 1.5× below 10, 2× above — no hard jumps.
        let speed = SPEED.load(core::sync::atomic::Ordering::Relaxed) as i64;
        let scale = |d: i16| -> i64 {
            let a = d.abs() as i64;
            let sign = if d < 0 { -1i64 } else { 1 };
            let scaled = if a > 10 { a * 2 } else if a > 4 { (a * 3) / 2 } else { a };
            // Slow, but never stuck.
            sign * (scaled * speed / 100).max(a.min(1))
        };

        self.x += scale(dx);
        self.y -= scale(dy); // PS/2 Y-axis is inverted relative to screen

        // Clamp to screen bounds
        self.x = self.x.max(0).min((screen_width  - 1) as i64);
        self.y = self.y.max(0).min((screen_height - 1) as i64);
    }

    /// Jump to a position; the caller keeps it on the screen.
    pub fn move_to(&mut self, x: i64, y: i64) {
        self.x = x;
        self.y = y;
    }

    pub fn get_position(&self) -> (i64, i64) {
        (self.x, self.y)
    }
}

pub struct PS2Mouse {
    packet_buffer: [u8; 4],
    packet_index: usize,
    /// 4 when the mouse has a wheel (it then adds a byte), else 3.
    packet_len: usize,
    /// Tick at which the last byte came.
    last_byte: u64,
    /// Notches turned since `take_wheel`.
    pub wheel: i32,
    pub left_button: bool,
    pub right_button: bool,
    pub middle_button: bool,
    /// Set on every left-button press; cleared by `take_left_press`.
    pub left_press_latch: bool,
}

impl PS2Mouse {
    /// The wheel turned by this many notches; positive = scroll down.
    pub fn turn_wheel(&mut self, notches: i32) {
        self.wheel = self.wheel.saturating_add(notches).clamp(-20, 20);
    }

    pub fn new() -> Self {
        Self {
            packet_buffer: [0; 4],
            packet_index: 0,
            packet_len: 3,
            last_byte: 0,
            wheel: 0,
            left_button: false,
            right_button: false,
            middle_button: false,
            left_press_latch: false,
        }
    }

    /// Record the left button's state, latching presses for `take_left_press`.
    pub fn set_left(&mut self, pressed: bool) {
        if pressed && !self.left_button { self.left_press_latch = true; }
        self.left_button = pressed;
    }

    pub fn is_left_clicked(&self) -> bool {
        self.left_button
    }

    pub fn is_right_clicked(&self) -> bool {
        self.right_button
    }
}

// PS/2 controller I/O — port-mapped, x86 only.  On other architectures the
// struct above is pure button/packet state driven by a future input driver.
#[cfg(target_arch = "x86_64")]
impl PS2Mouse {
    // Add this new function to clear any leftover data
    unsafe fn clear_buffer(&self) {
        unsafe{
            SERIAL_PORT.write_str("  Clearing mouse buffer...\n");

        // Read any pending data to clear the buffer
        for i in 0..10 {
            let status: u8;
            core::arch::asm!("in al, 0x64", out("al") status);

            if (status & 0x01) != 0 && (status & 0x20) != 0 { // Mouse data available
                let data: u8;
                core::arch::asm!("in al, 0x60", out("al") data);
                SERIAL_PORT.write_str("    Cleared: ");
                SERIAL_PORT.write_hex(data as u32);
                SERIAL_PORT.write_str("\n");
            } else {
                break; // No more data
            }
        }
        SERIAL_PORT.write_str("  Buffer cleared\n");

        }

    }

    pub unsafe fn init(&mut self) {
        unsafe{

        
        SERIAL_PORT.write_str("Initializing PS/2 mouse...\n");

        // Step 1: Enable mouse port on PS/2 controller
        SERIAL_PORT.write_str("  Enabling mouse port...\n");
        self.wait_controller_ready();
        core::arch::asm!("out 0x64, al", in("al") 0xA8u8);

        // Step 2: Configure controller for mouse interrupts
        // Step 2: Configure controller for mouse interrupts
        SERIAL_PORT.write_str("  Reading controller config...\n");
        self.wait_controller_ready();
        core::arch::asm!("out 0x64, al", in("al") 0x20u8);

        self.wait_data_ready();
        let mut config: u8;
        core::arch::asm!("in al, 0x60", out("al") config);

        SERIAL_PORT.write_str("    Current config: ");
        SERIAL_PORT.write_hex(config as u32);
        SERIAL_PORT.write_str("\n");

        // FIXED: Properly set mouse interrupt bits
        config |= 0x02;  // Enable mouse interrupts (bit 1)
        config &= !0x20; // Enable mouse clock (clear bit 5)
        config |= 0x01;  // Enable keyboard interrupts (keep bit 0 set)

        SERIAL_PORT.write_str("    New config: ");
        SERIAL_PORT.write_hex(config as u32);
        SERIAL_PORT.write_str("\n");

        self.wait_controller_ready();
        core::arch::asm!("out 0x64, al", in("al") 0x60u8);
        self.wait_controller_ready();
        core::arch::asm!("out 0x60, al", in("al") config);

        // CRITICAL: Verify the configuration was actually set
        SERIAL_PORT.write_str("  Verifying configuration...\n");
        self.wait_controller_ready();
        core::arch::asm!("out 0x64, al", in("al") 0x20u8);
        self.wait_data_ready();
        let verify_config: u8;
        core::arch::asm!("in al, 0x60", out("al") verify_config);
        SERIAL_PORT.write_str("    Verified config: ");
        SERIAL_PORT.write_hex(verify_config as u32);
        if (verify_config & 0x02) != 0 {
            SERIAL_PORT.write_str(" (mouse IRQ enabled)");
        } else {
            SERIAL_PORT.write_str(" (ERROR: mouse IRQ not enabled!)");
        }
        SERIAL_PORT.write_str("\n");

        // Step 3: Clear buffer BEFORE sending commands
        self.clear_buffer();

        // Step 4: Initialize mouse device with proper reset handling
        SERIAL_PORT.write_str("  Initializing mouse device...\n");

        // Reset mouse and handle all responses
        self.send_reset_command();

        // Now send other commands
        self.send_mouse_command(0xF6); // Set defaults
        // A mouse with a wheel says so (ID 3) after this series of sample
        // rates, and sends the wheel's movement from then on.
        for rate in [200, 100, 80] {
            self.send_mouse_command(0xF3);
            self.send_mouse_command(rate);
        }
        self.send_mouse_command(0xF2); // Get device ID
        self.wait_data_ready();
        let id: u8;
        core::arch::asm!("in al, 0x60", out("al") id);
        self.packet_len = if id == 3 { 4 } else { 3 };
        self.send_mouse_command(0xF3); // Set sample rate
        self.send_mouse_command(200);  // 200 samples/second (doubles default 100 Hz)
        self.send_mouse_command(0xF4); // Enable reporting

        SERIAL_PORT.write_str("PS/2 mouse initialized\n");
        }
    }
    // Wait for controller to be ready for commands
    // Keep existing wait functions...
    unsafe fn wait_controller_ready(&self) {
        let mut timeout = 10000;
        while timeout > 0 {
            let status: u8;
            core::arch::asm!("in al, 0x64", out("al") status);
            if (status & 0x02) == 0 {
                return;
            }
            timeout -= 1;
        }
    }

    unsafe fn wait_data_ready(&self) {
        let mut timeout = 10000;
        while timeout > 0 {
            let status: u8;
            core::arch::asm!("in al, 0x64", out("al") status);
            if (status & 0x01) != 0 {
                return;
            }
            timeout -= 1;
        }
    }

    unsafe fn send_mouse_command(&self, command: u8) {
        // Send command prefix
        self.wait_controller_ready();
        core::arch::asm!("out 0x64, al", in("al") 0xD4u8);

        // Send actual command
        self.wait_controller_ready();
        core::arch::asm!("out 0x60, al", in("al") command);

        // Wait for acknowledgment
        self.wait_data_ready();
        let response: u8;
        core::arch::asm!("in al, 0x60", out("al") response);

        if response == 0xFA {
            SERIAL_PORT.write_str("    Command ");
            SERIAL_PORT.write_hex(command as u32);
            SERIAL_PORT.write_str(" acknowledged\n");
        } else {
            SERIAL_PORT.write_str("    Command ");
            SERIAL_PORT.write_hex(command as u32);
            SERIAL_PORT.write_str(" failed, response: ");
            SERIAL_PORT.write_hex(response as u32);
            SERIAL_PORT.write_str("\n");
        }
    }
    pub unsafe fn handle_interrupt(&mut self, cursor: &mut MouseCursor, screen_width: u64, screen_height: u64) {
        // Read data from mouse port
        let data: u8;
        core::arch::asm!("in al, 0x60", out("al") data);

        // The bytes of a packet come together. After a pause this one starts a
        // new packet, whatever was lost of the last.
        let now = crate::kernel::timer::get_ticks();
        if now.saturating_sub(self.last_byte) > 5 { self.packet_index = 0; }
        self.last_byte = now;

        // Validate first byte of packet (should have bit 3 set)
        if self.packet_index == 0 && (data & 0x08) == 0 {
            if MOUSE_PACKET_DEBUG_LOGGING {
                SERIAL_PORT.write_str("Invalid packet start, discarding: ");
                SERIAL_PORT.write_hex(data as u32);
                SERIAL_PORT.write_str("\n");
            }
            return; // Discard invalid packet start
        }

        self.packet_buffer[self.packet_index] = data;
        self.packet_index += 1;

        if self.packet_index >= self.packet_len {
            self.process_packet(cursor, screen_width, screen_height);
            self.packet_index = 0;
        }
    }

    fn process_packet(&mut self, cursor: &mut MouseCursor, screen_width: u64, screen_height: u64) {
        let flags  = self.packet_buffer[0];
        let dx_raw = self.packet_buffer[1];
        let dy_raw = self.packet_buffer[2];

        if self.packet_len == 4 {
            // A wheel moves a few notches at most between packets. Anything
            // else is movement read as wheel, after a byte got lost.
            if !(-8..8).contains(&(self.packet_buffer[3] as i8)) { return; }
            self.turn_wheel(self.packet_buffer[3] as i8 as i32);
        }

        // Bits 6-7 are overflow flags — the delta wrapped around and is meaningless.
        if (flags & 0xC0) != 0 { return; }

        // PS/2 mouse sends 9-bit signed deltas.  The MSB (sign bit) lives in the
        // flags byte: bit 4 for X, bit 5 for Y.  Reconstruct full i16 values so
        // large movements (>127 px) are handled with the correct sign.
        let dx: i16 = if (flags & 0x10) != 0 { dx_raw as i16 - 256 } else { dx_raw as i16 };
        let dy: i16 = if (flags & 0x20) != 0 { dy_raw as i16 - 256 } else { dy_raw as i16 };

        // Update button states
        self.set_left((flags & 0x01) != 0);
        self.right_button  = (flags & 0x02) != 0;
        self.middle_button = (flags & 0x04) != 0;

        // Update cursor position
        cursor.update(dx, dy, screen_width, screen_height);

        unsafe {
            if MOUSE_PACKET_DEBUG_LOGGING && (dx != 0 || dy != 0) {
                SERIAL_PORT.write_str("Mouse: dx=");
                SERIAL_PORT.write_decimal(dx.unsigned_abs() as u32);
                if dx < 0 { SERIAL_PORT.write_str("(-)"); }
                SERIAL_PORT.write_str(" dy=");
                SERIAL_PORT.write_decimal(dy.unsigned_abs() as u32);
                if dy < 0 { SERIAL_PORT.write_str("(-)"); }
                SERIAL_PORT.write_str(" pos=(");
                SERIAL_PORT.write_decimal(cursor.x as u32);
                SERIAL_PORT.write_str(",");
                SERIAL_PORT.write_decimal(cursor.y as u32);
                SERIAL_PORT.write_str(") buttons=");
                if self.left_button  { SERIAL_PORT.write_str("L"); }
                if self.right_button { SERIAL_PORT.write_str("R"); }
                if self.middle_button { SERIAL_PORT.write_str("M"); }
                SERIAL_PORT.write_str("\n");
            }
        }
    }

    unsafe fn send_reset_command(&self) {
        SERIAL_PORT.write_str("    Sending reset command...\n");

        // Send reset command
        self.wait_controller_ready();
        core::arch::asm!("out 0x64, al", in("al") 0xD4u8);
        self.wait_controller_ready();
        core::arch::asm!("out 0x60, al", in("al") 0xFFu8);

        // Read ACK
        self.wait_data_ready();
        let ack: u8;
        core::arch::asm!("in al, 0x60", out("al") ack);
        SERIAL_PORT.write_str("    Reset ACK: ");
        SERIAL_PORT.write_hex(ack as u32);
        SERIAL_PORT.write_str("\n");

        // Read self-test result
        self.wait_data_ready();
        let self_test: u8;
        core::arch::asm!("in al, 0x60", out("al") self_test);
        SERIAL_PORT.write_str("    Self-test result: ");
        SERIAL_PORT.write_hex(self_test as u32);
        if self_test == 0xAA {
            SERIAL_PORT.write_str(" (PASSED)\n");
        } else {
            SERIAL_PORT.write_str(" (FAILED)\n");
        }

        // Read mouse ID
        self.wait_data_ready();
        let mouse_id: u8;
        core::arch::asm!("in al, 0x60", out("al") mouse_id);
        SERIAL_PORT.write_str("    Mouse ID: ");
        SERIAL_PORT.write_hex(mouse_id as u32);
        SERIAL_PORT.write_str("\n");
    }

    // Add this new function for testing
    pub unsafe fn test_mouse_data(&self) {
        SERIAL_PORT.write_str("=== TESTING MOUSE DATA POLLING ===\n");

        for i in 0..10 {
            SERIAL_PORT.write_str("Test ");
            SERIAL_PORT.write_decimal(i + 1);
            SERIAL_PORT.write_str(": ");

            // Check if any data is available from mouse
            let status: u8;
            core::arch::asm!("in al, 0x64", out("al") status);

            if (status & 0x01) != 0 { // Data available
                let data: u8;
                core::arch::asm!("in al, 0x60", out("al") data);
                SERIAL_PORT.write_str("Got data: ");
                SERIAL_PORT.write_hex(data as u32);

                // Check if it's from mouse (bit 5 of status)
                if (status & 0x20) != 0 {
                    SERIAL_PORT.write_str(" (from mouse)");
                } else {
                    SERIAL_PORT.write_str(" (from keyboard)");
                }
                SERIAL_PORT.write_str("\n");
            } else {
                SERIAL_PORT.write_str("No data available\n");
            }

            // Small delay
            for _ in 0..100000 { core::arch::asm!("nop"); }
        }

        SERIAL_PORT.write_str("=== END TEST ===\n");
    }

    // Add this new method for manual polling test
    pub unsafe fn poll_for_data(&self) -> bool {
        let status: u8;
        core::arch::asm!("in al, 0x64", out("al") status);

        // Check if data is available (bit 0) and if it's from mouse (bit 5)
        if (status & 0x01) != 0 && (status & 0x20) != 0 {
            let data: u8;
            core::arch::asm!("in al, 0x60", out("al") data);
            SERIAL_PORT.write_str("POLL: Found mouse data: ");
            SERIAL_PORT.write_hex(data as u32);
            SERIAL_PORT.write_str("\n");
            return true;
        }
        false
    }
}
