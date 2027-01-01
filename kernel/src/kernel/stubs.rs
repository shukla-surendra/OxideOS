//! The mouse, which on x86 is part of the interrupt handling, with the same
//! functions for the desktop.

#![cfg(target_arch = "aarch64")]

// ── interrupts (x86: arch/x86_64/interrupts — mouse plumbing only) ───────────
pub mod interrupts {
    use crate::kernel::drivers::mouse::{MouseCursor, PS2Mouse};

    pub static mut MOUSE_CONTROLLER: Option<PS2Mouse> = None;
    pub static mut MOUSE_CURSOR: Option<MouseCursor> = None;
    pub static mut SCREEN_DIMENSIONS: (u64, u64) = (0, 0);

    /// Place the cursor at screen centre; virtio-input moves it from there.
    /// (`PS2Mouse` here is only the arch-neutral button/packet state.)
    pub unsafe fn init_mouse_system(screen_width: u64, screen_height: u64) {
        unsafe {
            SCREEN_DIMENSIONS = (screen_width, screen_height);
            let mut cursor = MouseCursor::new();
            cursor.update(0, 0, screen_width, screen_height);
            *core::ptr::addr_of_mut!(MOUSE_CURSOR) = Some(cursor);
            *core::ptr::addr_of_mut!(MOUSE_CONTROLLER) = Some(PS2Mouse::new());
        }
    }

    /// Drain pending virtio-input events (mouse *and* keyboard — one queue
    /// drain services every device).  Returns true if anything arrived.
    pub unsafe fn poll_mouse_data() -> bool {
        use crate::kernel::{arch::aarch64::virtio_input, drivers::xhci};
        unsafe { virtio_input::poll() | xhci::poll() }
    }
}
