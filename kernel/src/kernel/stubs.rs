//! aarch64 stand-ins for what the ARM port hasn't reached yet: windows of
//! programs. And the mouse, which on x86 is part of the interrupt handling.
//!
//! Each inner module mirrors the public API its x86 counterpart exposes, so the
//! desktop compiles and runs on aarch64.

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
        use crate::kernel::arch::aarch64::{virtio_input, xhci};
        unsafe { virtio_input::poll() | xhci::poll() }
    }
}

// ── compositor + gui_proc (x86: kernel/gui — need IPC + processes) ───────────
#[cfg(feature = "gui")]
pub mod compositor {
    use crate::gui::graphics::Graphics;

    pub unsafe fn init(
        _graphics: &Graphics,
        _content_x: u64, _content_y: u64,
        _content_w: u64, _content_h: u64,
        _bg_color: u32,
    ) {}
    pub unsafe fn update_geometry(_x: u64, _y: u64, _w: u64, _h: u64) {}
    pub unsafe fn disable() {}
    pub unsafe fn process_messages() -> bool { false }
}

#[cfg(feature = "gui")]
pub mod gui_proc {
    use crate::gui::graphics::Graphics;
    use crate::gui::window_manager::WindowManager;

    pub unsafe fn init(_wm: *mut WindowManager, _gfx: *const Graphics) {}
    pub unsafe fn pop_pending_key() -> Option<u8> { None }
    pub fn is_proc_window(_window_id: u32) -> bool { false }
    pub unsafe fn push_key_event(_window_id: u32, _ch: u8) {}
    pub unsafe fn push_mouse_move(_window_id: u32, _rel_x: u16, _rel_y: u16) {}
    pub unsafe fn push_mouse_btn(_window_id: u32, _rel_x: u16, _rel_y: u16, _button: u8, _pressed: bool) {}
    pub unsafe fn push_wheel(_window_id: u32, _notches: i8) {}
    pub unsafe fn push_focus_event(_window_id: u32, _gained: bool) {}
    pub unsafe fn on_window_closed(_window_id: u32) {}
    pub unsafe fn on_process_exit(_pid: u32) {}
    pub unsafe fn overdue_close() -> Option<u32> { None }
    pub unsafe fn has_active_windows() -> bool { false }
    pub unsafe fn take_present_flag() -> bool { false }
    pub unsafe fn take_layout_changed() -> bool { false }
    pub unsafe fn composite_dirty(_graphics: &Graphics) -> Option<alloc::vec::Vec<(u64, u64, u64, u64)>> { None }
    pub unsafe fn composite_window(_graphics: &Graphics, _window_id: u32) -> bool { false }
    pub unsafe fn composite_all(_graphics: &Graphics) {}
    pub fn is_raw(_window_id: usize) -> bool { false }
    pub unsafe fn route_raw_keys(_window_id: Option<usize>) {}
    pub unsafe fn ask_to_close(_window_id: u32) {}
    pub unsafe fn tell_sizes() {}
    pub struct Pointer;
    impl Pointer {
        pub const fn new() -> Self { Self }
        pub unsafe fn update(&mut self, _under: Option<usize>, _at: (i64, i64), _buttons: [bool; 3]) {}
    }
}
