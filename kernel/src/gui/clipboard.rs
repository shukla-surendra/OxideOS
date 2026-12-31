//! System-wide clipboard (plan item M3 / P16.4).
//!
//! One text buffer shared by every window: the kernel Terminal, Notepad and
//! — through the `GuiClipboardSet`/`GuiClipboardGet` syscalls — userspace GUI
//! apps. Copy in one window, paste in any other.
//!
//! The buffer is touched from the GUI loop and from syscall context, so every
//! access runs with interrupts disabled (the kernel is single-core).

extern crate alloc;
use alloc::vec::Vec;

/// Largest clipboard payload kept; longer copies are truncated.
pub const CLIPBOARD_MAX: usize = 64 * 1024;

static mut BUFFER: Vec<u8> = Vec::new();
/// Length of the most recent copy, until the GUI loop shows a toast for it.
static mut COPY_NOTICE: Option<usize> = None;

fn locked<T>(f: impl FnOnce() -> T) -> T {
    let was_enabled = crate::kernel::cpu::irq_save();
    let r = f();
    crate::kernel::cpu::irq_restore(was_enabled);
    r
}

/// Replace the clipboard contents. Empty input leaves the clipboard unchanged
/// (a copy with nothing selected should not wipe what the user copied before).
pub fn set(data: &[u8]) {
    if data.is_empty() { return; }
    let data = &data[..data.len().min(CLIPBOARD_MAX)];
    locked(|| unsafe {
        let buf = &mut *core::ptr::addr_of_mut!(BUFFER);
        buf.clear();
        buf.extend_from_slice(data);
        COPY_NOTICE = Some(data.len());
    });
}

/// Forget it: somebody else will be here.
pub fn clear() { locked(|| unsafe { (*core::ptr::addr_of_mut!(BUFFER)).clear(); COPY_NOTICE = None; }); }

pub fn is_empty() -> bool { locked(|| unsafe { (*core::ptr::addr_of!(BUFFER)).is_empty() }) }

/// A copy of the clipboard contents.
pub fn get() -> Vec<u8> {
    locked(|| unsafe { (*core::ptr::addr_of!(BUFFER)).clone() })
}

/// Copy up to `out.len()` bytes into `out`; returns the clipboard's full length
/// (callers compare it with `out.len()` to detect truncation).
pub fn read_into(out: &mut [u8]) -> usize {
    locked(|| unsafe {
        let buf = &*core::ptr::addr_of!(BUFFER);
        let n = buf.len().min(out.len());
        out[..n].copy_from_slice(&buf[..n]);
        buf.len()
    })
}

/// If something was copied since the last call, its length — so the desktop
/// can confirm the copy with a notification.
pub fn take_copy_notice() -> Option<usize> {
    locked(|| unsafe { core::ptr::replace(core::ptr::addr_of_mut!(COPY_NOTICE), None) })
}
