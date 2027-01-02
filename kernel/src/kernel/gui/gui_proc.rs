//! Per-process GUI window management and event routing.
//!
//! # How it works
//!
//! A userspace program calls `GuiCreate` syscall → `create_window()` allocates a
//! slot, creates a real WM window, and returns a `window_id`.
//!
//! Drawing syscalls (`GuiFillRect`, `GuiDrawText`, …) paint into the window's
//! own off-screen buffer (`backing`), never the screen. `GuiPresent` marks the
//! window dirty; the main loop then composites it — straight into the
//! back-buffer when nothing covers it, otherwise through a full z-ordered
//! redraw — so a busy app can never paint over a window stacked above it.
//!
//! Events (key presses, mouse moves/clicks, focus/close) are pushed from the
//! main GUI loop via `push_*` helpers.  The process reads them one at a time
//! with `GuiPollEvent` → `poll_event()`.
//!
//! # Statics
//!
//! All state lives in fixed-size static arrays so no heap allocation is needed
//! inside the kernel.  `MAX_ENTRIES` windows are supported simultaneously.

extern crate alloc;
use alloc::{boxed::Box, sync::Arc, vec::Vec};

use crate::gui::widgets::Window;
use crate::gui::graphics::{self, Graphics, MANY};
use crate::gui::fonts;
use crate::kernel::arch::page_table::DIRECT_MAP;
use crate::kernel::{paging_allocator, shm, smp};

const MAX_ENTRIES:      usize = 12;
const EVENT_RING_SIZE:  usize = 256; // a key takes up to four, and a busy program must not lose any
const TITLE_BUF_LEN:    usize = 64;
const TITLE_BAR_H:      u64   = 34; // pixels — matches TITLEBAR_H in window_manager

// ── Event type tags ───────────────────────────────────────────────────────────

pub const GUI_EVENT_KEY:        u32 = 0;
pub const GUI_EVENT_MOUSE_MOVE: u32 = 1;
pub const GUI_EVENT_MOUSE_BTN:  u32 = 2;
pub const GUI_EVENT_FOCUS:      u32 = 3;
pub const GUI_EVENT_CLOSE:      u32 = 4;
/// data[0]: signed notches, positive = towards the user (scroll down)
pub const GUI_EVENT_WHEEL:      u32 = 5;

// Only for windows that asked for them with `control(EVENTS)`; those get no
// GUI_EVENT_KEY, and mouse positions are signed.

/// data: key in Linux's numbers, pressed, modifiers
pub const GUI_EVENT_RAW_KEY:    u32 = 6;
pub const GUI_EVENT_LEAVE:      u32 = 7;
/// data: width, height (u16 each), `STATE_*`, whether the user is still at it
pub const GUI_EVENT_RESIZE:     u32 = 8;

pub const STATE_NORMAL:    u8 = 0;
pub const STATE_MAXIMIZED: u8 = 1;
pub const STATE_MINIMIZED: u8 = 2;
pub const STATE_SNAPPED:   u8 = 3;

// ── Raw event struct (matches oxide-rt's GuiEvent for zero-copy) ──────────────

#[repr(C)]
#[derive(Copy, Clone)]
pub struct GuiEventRaw {
    pub kind: u32,
    pub data: [u8; 12],
}

impl GuiEventRaw {
    const fn zero() -> Self { Self { kind: 0, data: [0; 12] } }

    pub fn key(ch: u8) -> Self {
        let mut d = [0u8; 12];
        d[0] = ch;
        Self { kind: GUI_EVENT_KEY, data: d }
    }

    pub fn mouse_move(x: u16, y: u16) -> Self {
        let mut d = [0u8; 12];
        d[0] = x as u8;  d[1] = (x >> 8) as u8;
        d[2] = y as u8;  d[3] = (y >> 8) as u8;
        Self { kind: GUI_EVENT_MOUSE_MOVE, data: d }
    }

    pub fn mouse_btn(x: u16, y: u16, button: u8, pressed: bool) -> Self {
        let mut d = [0u8; 12];
        d[0] = x as u8;  d[1] = (x >> 8) as u8;
        d[2] = y as u8;  d[3] = (y >> 8) as u8;
        d[4] = button;
        d[5] = pressed as u8;
        Self { kind: GUI_EVENT_MOUSE_BTN, data: d }
    }

    pub fn focus(gained: bool) -> Self {
        let mut d = [0u8; 12];
        d[0] = gained as u8;
        Self { kind: GUI_EVENT_FOCUS, data: d }
    }

    pub fn close() -> Self { Self { kind: GUI_EVENT_CLOSE, data: [0; 12] } }
}

// ── The picture of a window ───────────────────────────────────────────────────

/// Pixels that cores copy to and from without the kernel's lock, whoever holds them. If two
/// do so at once, the worst is a picture that is half the old one; then the next one follows,
/// as the program says `present` after it drew.
struct Canvas(*mut [u32]);

impl Canvas {
    fn new(pixels: usize) -> Arc<Self> { Arc::new(Self(Box::into_raw(alloc::vec![0u32; pixels].into_boxed_slice()))) }
    fn len(&self) -> usize { self.0.len() }
    /// From this pixel on.
    fn from(&self, at: usize) -> *const [u32] {
        let at = at.min(self.len());
        core::ptr::slice_from_raw_parts(unsafe { (self.0 as *const u32).add(at) }, self.len() - at)
    }
}

// The kernel's lock is needed for the last one to let go of it, as for all memory.
impl Drop for Canvas { fn drop(&mut self) { drop(unsafe { Box::from_raw(self.0) }); } }

// ── Per-window entry ──────────────────────────────────────────────────────────

struct GprocEntry {
    active:    bool,
    window_id: u32,   // WM window id
    pid:       u32,
    events:    [GuiEventRaw; EVENT_RING_SIZE],
    head:      usize,
    tail:      usize,
    /// The window's private canvas in device pixels, `scale()` of them for each
    /// unit of its size `back_w`, `back_h`. Drawing
    /// syscalls render here; the compositor copies it to the screen, so the
    /// content survives redraws without the task being awake.
    backing:   Arc<Canvas>,
    back_w:    u32,
    back_h:    u32,
    /// Presented since the compositor last copied `backing` to the screen.
    dirty:     bool,
    /// What was drawn since then: left, top, right, bottom in the content area.
    damage:    [u64; 4],
    /// The user closed the window: it is gone from the screen, and its id may
    /// already name another one. The process has until this tick to end.
    /// 0: open.
    close_by:  u64,
    /// The program wants full events, and this eventfd counted up for each.
    /// It is asked to close its windows, and not ended if it doesn't.
    raw:       Option<Id>,
    /// Size and state as last told: a RESIZE event's data.
    told:      [u8; 6],
    /// Its pictures come in device pixels.
    fine:      bool,
}

use crate::kernel::kobj::{self, Id};

/// Ticks a process has to end after its window was closed.
const CLOSE_TICKS: u64 = 300;

const NO_DAMAGE: [u64; 4] = [u64::MAX, u64::MAX, 0, 0];

impl GprocEntry {
    fn empty() -> Self {
        const Z: GuiEventRaw = GuiEventRaw::zero();
        Self {
            active:    false,
            window_id: 0,
            pid:       0,
            events:    [Z; EVENT_RING_SIZE],
            head:      0,
            tail:      0,
            backing:   Canvas::new(0),
            back_w:    0,
            back_h:    0,
            dirty:     false,
            damage:    NO_DAMAGE,
            close_by:  0,
            raw:       None,
            told:      [0; 6],
            fine:      false,
        }
    }

    fn forget(&mut self) {
        self.active  = false;
        self.backing = Canvas::new(0);
        if let Some(id) = self.raw.take() { kobj::release(id); }
    }

    fn add_damage(&mut self, x: u64, y: u64, w: u64, h: u64) {
        let d = &mut self.damage;
        *d = [d[0].min(x), d[1].min(y), d[2].max(x.saturating_add(w)), d[3].max(y.saturating_add(h))];
    }

    fn push(&mut self, ev: GuiEventRaw) {
        if let Some(id) = self.raw { unsafe { kobj::write(id, &1u64.to_ne_bytes()); } }
        let next = (self.tail + 1) % EVENT_RING_SIZE;
        // Only the latest of several positions matters.
        let last = (self.tail + EVENT_RING_SIZE - 1) % EVENT_RING_SIZE;
        if ev.kind == GUI_EVENT_MOUSE_MOVE && self.tail != self.head && self.events[last].kind == ev.kind {
            self.events[last] = ev;
            return;
        }
        if next == self.head { return; } // drop if full
        self.events[self.tail] = ev;
        self.tail = next;
    }

    fn pop(&mut self) -> Option<GuiEventRaw> {
        if self.head == self.tail { return None; }
        let ev = self.events[self.head];
        self.head = (self.head + 1) % EVENT_RING_SIZE;
        Some(ev)
    }
}

// ── Static globals ────────────────────────────────────────────────────────────

// SAFETY: single-threaded kernel; initialized once, accessed only from the
// main GUI loop and scheduler (never concurrently).
static mut ENTRIES_INIT: bool = false;
static mut ENTRIES: core::mem::MaybeUninit<[GprocEntry; MAX_ENTRIES]>
    = core::mem::MaybeUninit::uninit();

/// Must be called before any other gui_proc function (done by `init`).
unsafe fn ensure_entries() {
    if unsafe { !ENTRIES_INIT } {
        // Initialize all entries in place via raw pointer — avoids creating a
        // mutable reference to a mutable static (denied in Rust 2024).
        let ptr = unsafe { core::ptr::addr_of_mut!(ENTRIES) } as *mut GprocEntry;
        for i in 0..MAX_ENTRIES {
            unsafe { ptr.add(i).write(GprocEntry::empty()); }
        }
        unsafe { ENTRIES_INIT = true; }
    }
}

unsafe fn entries() -> &'static mut [GprocEntry; MAX_ENTRIES] {
    unsafe { &mut *(core::ptr::addr_of_mut!(ENTRIES) as *mut [GprocEntry; MAX_ENTRIES]) }
}

// Static title storage — avoids changing Window::title from &'static str
static mut TITLE_BUFS: [[u8; TITLE_BUF_LEN]; MAX_ENTRIES] = [[0; TITLE_BUF_LEN]; MAX_ENTRIES];
static mut TITLE_LENS: [usize; MAX_ENTRIES]                = [0; MAX_ENTRIES];

// Pointers set by `init()`.
static mut WM_PTR:  *mut crate::gui::window_manager::WindowManager = core::ptr::null_mut();
static mut GFX_PTR: *const Graphics                                 = core::ptr::null();
static mut GFX_VALID: bool                                           = false;

// Pending keyboard chars forwarded from the ISR into the main-loop buffer
// so the loop can route them to the focused window's event queue.
const KEY_RING_SIZE: usize = 128;
static mut KEY_RING: [u8; KEY_RING_SIZE] = [0; KEY_RING_SIZE];
static mut KEY_HEAD:  usize = 0;
static mut KEY_TAIL:  usize = 0;

/// Presses and releases, for windows that want them.
static mut RAW_KEYS: [[u8; 3]; KEY_RING_SIZE] = [[0; 3]; KEY_RING_SIZE];
static mut RAW_HEAD: usize = 0;
static mut RAW_TAIL: usize = 0;

// ── Initialization ────────────────────────────────────────────────────────────

/// Called once from the main GUI loop after WM and Graphics are set up.
pub unsafe fn init(
    wm:  *mut crate::gui::window_manager::WindowManager,
    gfx: *const Graphics,
) {
    unsafe { ensure_entries(); }
    WM_PTR    = wm;
    GFX_PTR   = gfx;
    GFX_VALID = true;
    // Register the GUI key callback with the keyboard driver.
    crate::kernel::keyboard::register_gui_key_callback(gui_key_isr_callback);
    crate::kernel::keyboard::register_raw_key_callback(raw_key_isr_callback);
}

unsafe fn raw_key_isr_callback(key: u8, down: bool, modifiers: u8) {
    unsafe {
        let next = (RAW_TAIL + 1) % KEY_RING_SIZE;
        if next != RAW_HEAD {
            RAW_KEYS[RAW_TAIL] = [key, down as u8, modifiers];
            RAW_TAIL = next;
        }
    }
}

/// Hand the presses and releases so far to `window_id`, if it wants them.
pub unsafe fn route_raw_keys(window_id: Option<usize>) {
    unsafe {
        let slot = window_id.and_then(|w| slot_by_win(w as u32)).filter(|&s| entries()[s].raw.is_some());
        while RAW_HEAD != RAW_TAIL {
            let [key, down, modifiers] = RAW_KEYS[RAW_HEAD];
            RAW_HEAD = (RAW_HEAD + 1) % KEY_RING_SIZE;
            if let Some(slot) = slot {
                let mut data = [0u8; 12];
                data[..3].copy_from_slice(&[key, down, modifiers]);
                entries()[slot].push(GuiEventRaw { kind: GUI_EVENT_RAW_KEY, data });
            }
        }
    }
}

/// Called from the keyboard ISR to buffer a char for GUI routing.
unsafe fn gui_key_isr_callback(ch: u8) {
    unsafe {
        let next = (KEY_TAIL + 1) % KEY_RING_SIZE;
        if next != KEY_HEAD {
            KEY_RING[KEY_TAIL] = ch;
            KEY_TAIL = next;
        }
    }
}

/// Drain one pending key from the ISR ring.  Returns None if empty.
pub unsafe fn pop_pending_key() -> Option<u8> {
    unsafe {
        if KEY_HEAD == KEY_TAIL { return None; }
        let ch = KEY_RING[KEY_HEAD];
        KEY_HEAD = (KEY_HEAD + 1) % KEY_RING_SIZE;
        Some(ch)
    }
}

// ── Helper: find slot by window_id ────────────────────────────────────────────

fn slot_by_win(window_id: u32) -> Option<usize> {
    unsafe {
        for i in 0..MAX_ENTRIES {
            if entries()[i].active && entries()[i].window_id == window_id && entries()[i].close_by == 0 {
                return Some(i);
            }
        }
    }
    None
}

fn slot_by_pid_and_win(pid: u32, window_id: u32) -> Option<usize> {
    slot_by_win(window_id).filter(|&i| unsafe { entries()[i].pid } == pid)
}

/// As `slot_by_pid_and_win`, or else the process's window of that id which the
/// user closed: there are still events to read, but nothing to draw on.
fn slot_even_closed(pid: u32, window_id: u32) -> Option<usize> {
    slot_by_pid_and_win(pid, window_id).or_else(|| (0..MAX_ENTRIES).find(|&i| {
        let e = unsafe { &entries()[i] };
        e.active && e.pid == pid && e.window_id == window_id
    }))
}

// ── Public query ──────────────────────────────────────────────────────────────

/// True if `window_id` is owned by a GUI-proc (not a kernel terminal window).
pub fn is_proc_window(window_id: u32) -> bool {
    slot_by_win(window_id).is_some()
}

// ── Static title helper ───────────────────────────────────────────────────────

/// Return a `&'static str` backed by the entry's static title buffer.
///
/// # Safety
/// The returned reference is valid for the lifetime of the static `TITLE_BUFS`.
unsafe fn static_title(slot: usize) -> &'static str {
    unsafe {
        let len = TITLE_LENS[slot];
        let ptr = TITLE_BUFS[slot].as_ptr();
        let bytes = core::slice::from_raw_parts(ptr, len);
        core::str::from_utf8(bytes).unwrap_or("App")
    }
}

// ── Syscall handlers ──────────────────────────────────────────────────────────

/// Create a window for `pid`.  Returns the WM window id on success.
pub unsafe fn create_window(pid: u32, title_bytes: &[u8], width: u32, height: u32) -> i64 {
    if WM_PTR.is_null() { return -1; }

    // Find a free entry slot.
    let slot = 'find: {
        for i in 0..MAX_ENTRIES {
            if !unsafe { entries()[i].active } {
                break 'find Some(i);
            }
        }
        None
    };
    let slot = match slot { Some(s) => s, None => return -12 }; // ENOMEM

    // Copy title into static buffer.
    unsafe {
        let tlen = title_bytes.len().min(TITLE_BUF_LEN - 1);
        TITLE_BUFS[slot][..tlen].copy_from_slice(&title_bytes[..tlen]);
        TITLE_LENS[slot] = tlen;
    }

    // Cascade position based on slot.
    let (screen_w, screen_h) = if GFX_VALID {
        unsafe { (*GFX_PTR).get_dimensions() }
    } else {
        (1280, 800)
    };

    // In the middle, unless it is too large to miss the dock and the bar.
    let (win_x, win_y) = crate::gui::window_manager::place(screen_w, screen_h, width as u64, height as u64, slot as u64);
    let win_w   = (width  as u64).min(screen_w.saturating_sub(win_x + 4));
    let win_h   = (height as u64).min(screen_h.saturating_sub(win_y + 4));

    let title_str: &'static str = unsafe { static_title(slot) };
    // The program's name says which of the desktop's programs it is.
    let app = crate::kernel::scheduler::task_infos().iter().find(|t| t.pid as u32 == pid)
        .and_then(|t| crate::gui::apps::index(core::str::from_utf8(&t.name[..t.name_len]).ok()?))
        .map_or("", |i| crate::gui::apps::APPS[i].id);
    let new_win = Window::new(win_x, win_y, win_w, win_h, title_str, app);

    let wm_id = unsafe {
        match (*WM_PTR).add_window(new_win) {
            Some(id) => id,
            None     => return -12,
        }
    };

    // Allocate backing buffer for the content area.
    let (_, _, back_cw, back_ch) =
        content_area(wm_id).unwrap_or((win_x, win_y + TITLE_BAR_H, win_w, win_h.saturating_sub(TITLE_BAR_H)));
    let cap = (back_cw * back_ch * scale() * scale()) as usize;

    unsafe {
        entries()[slot].active    = true;
        entries()[slot].window_id = wm_id as u32;
        entries()[slot].pid       = pid;
        entries()[slot].head      = 0;
        entries()[slot].tail      = 0;
        entries()[slot].back_w    = back_cw as u32;
        entries()[slot].back_h    = back_ch as u32;
        entries()[slot].dirty     = false;
        entries()[slot].damage    = NO_DAMAGE;
        entries()[slot].close_by  = 0;
        entries()[slot].raw       = None;
        entries()[slot].fine      = false;
        entries()[slot].backing   = Canvas::new(cap);
        LAYOUT_CHANGED = true;
    }

    wm_id as i64
}

/// Destroy the window owned by `pid` with `window_id`.
pub unsafe fn destroy_window(pid: u32, window_id: u32) -> i64 {
    let slot = match slot_even_closed(pid, window_id) {
        Some(s) => s,
        None    => return -9, // EBADF
    };
    unsafe {
        if !WM_PTR.is_null() && entries()[slot].close_by == 0 {
            (*WM_PTR).remove_window(window_id as usize);
        }
        entries()[slot].forget();
        LAYOUT_CHANGED = true;
    }
    0
}

/// The off-screen surface for `pid`'s window, resized first if the window's
/// content area changed (maximize/restore/resize). Coordinates are
/// window-relative; the surface clips everything to the content area.
unsafe fn surface(pid: u32, window_id: u32) -> Option<Graphics> {
    let slot = slot_by_pid_and_win(pid, window_id)?;
    let (_, _, cw, ch) = content_area(window_id as usize)?;
    let (e, k) = (unsafe { &mut entries()[slot] }, scale());
    if cw as u32 != e.back_w || ch as u32 != e.back_h || e.backing.len() != (cw * ch * k * k) as usize {
        e.back_w = cw as u32;
        e.back_h = ch as u32;
        e.backing = Canvas::new(0); // make room first
        e.backing = Canvas::new((cw * ch * k * k) as usize);
        e.add_damage(0, 0, cw, ch);
    }
    Some(Graphics::offscreen(e.backing.0, cw, ch, k))
}

/// Device pixels for each unit, across and down.
fn scale() -> u64 { if unsafe { GFX_VALID } { unsafe { (*GFX_PTR).scale() } } else { 1 } }

unsafe fn damage(pid: u32, window_id: u32, x: u32, y: u32, w: u32, h: u32) {
    if let Some(slot) = slot_by_pid_and_win(pid, window_id) {
        unsafe { entries()[slot].add_damage(x as u64, y as u64, w as u64, h as u64); }
    }
}

/// Fill a rectangle in `window_id`'s content area (window-relative coords).
pub unsafe fn fill_rect(
    pid: u32, window_id: u32,
    x: u32, y: u32, w: u32, h: u32, color: u32,
) -> i64 {
    let Some(surf) = (unsafe { surface(pid, window_id) }) else { return -9 };
    surf.fill_rect(x as u64, y as u64, w as u64, h as u64, color);
    unsafe { damage(pid, window_id, x, y, w, h); }
    0
}

/// Draw a string in `window_id`'s content area (window-relative coords).
pub unsafe fn draw_text(
    pid: u32, window_id: u32,
    x: u32, y: u32, color: u32,
    text_bytes: &[u8],
) -> i64 {
    let Some(surf) = (unsafe { surface(pid, window_id) }) else { return -9 };
    if let Ok(s) = core::str::from_utf8(text_bytes) {
        fonts::mono(&surf, x as u64, y as u64, s, color);
        unsafe { damage(pid, window_id, 0, 0, u32::MAX, u32::MAX); }
    }
    0
}

/// Present the window: the frame drawn so far is complete. The main loop
/// composites it on its next pass.
pub unsafe fn present(pid: u32, window_id: u32) -> i64 {
    let Some(slot) = slot_by_pid_and_win(pid, window_id) else { return -9 };
    unsafe {
        entries()[slot].dirty = true;
        NEEDS_PRESENT = true;
    }
    0
}

static mut NEEDS_PRESENT: bool = false;
/// A window was created or destroyed; the desktop needs a full redraw to
/// paint (or erase) its frame.
static mut LAYOUT_CHANGED: bool = false;

/// True once after a GUI-proc window was created or destroyed.
pub unsafe fn take_layout_changed() -> bool {
    unsafe { core::mem::replace(&mut *core::ptr::addr_of_mut!(LAYOUT_CHANGED), false) }
}

/// True if any gui-proc window called `present` since last call.
pub unsafe fn take_present_flag() -> bool {
    unsafe {
        let v = NEEDS_PRESENT;
        NEEDS_PRESENT = false;
        v
    }
}

/// Blit a shared memory framebuffer into `window_id`'s content area.
pub unsafe fn blit_shm(
    pid: u32, window_id: u32,
    shm_id: u32,
    src_x: u32, src_y: u32, src_w: u32, src_h: u32,
    dst_x: u32, dst_y: u32,
) -> i64 {
    if shm::segment_pages(shm_id) == 0 { return -9; }
    let Some(surf) = (unsafe { surface(pid, window_id) }) else { return -9 };
    let (cw, ch) = surf.get_dimensions();

    let blit_w = (src_w as u64).min(cw.saturating_sub(dst_x as u64));
    let blit_h = (src_h as u64).min(ch.saturating_sub(dst_y as u64));
    if blit_w == 0 || blit_h == 0 { return 0; }

    let stride_px = src_w as u64; // stride = source image width in pixels
    let Some(picture) = shm::picture(shm_id, src_x as u64, src_y as u64, blit_w, blit_h, stride_px) else { return -22 };
    unsafe { damage(pid, window_id, dst_x, dst_y, src_w, src_h); }
    for row in 0..blit_h {
        let dy = dst_y as u64 + row;
        let src_row = unsafe { picture.add((row * stride_px) as usize) };
        for col in 0..blit_w {
            let pixel = unsafe { src_row.add(col as usize).read_volatile() };
            surf.put_pixel(dst_x as u64 + col, dy, pixel);
        }
    }
    0
}

/// Copy `pixels` (first one at the rectangle's top left, rows `stride` apart)
/// into `window_id`'s content area, clipped to it. If the program asked for that
/// (`CONTROL_FINE`), all of these are device pixels.
pub unsafe fn blit(
    pid: u32, window_id: u32, pixels: &[u32], stride: u32,
    x: u32, y: u32, w: u32, h: u32,
) -> i64 {
    let Some(surf) = (unsafe { surface(pid, window_id) }) else { return -9 };
    let Some(slot) = slot_by_pid_and_win(pid, window_id) else { return -9 };
    let fine = unsafe { entries()[slot].fine };
    if fine || scale() == 1 {
        unsafe { copy_in(slot, &surf, pixels, stride as u64, [x, y, w, h].map(u64::from)); }
    }
    if fine {
        let k = scale() as u32;
        let (right, bottom) = (x.saturating_add(w).div_ceil(k), y.saturating_add(h).div_ceil(k));
        unsafe { damage(pid, window_id, x / k, y / k, right - x / k, bottom - y / k); }
    } else {
        if scale() != 1 { surf.blit_coarse(x as u64, y as u64, w as u64, h as u64, stride as u64, pixels); }
        unsafe { damage(pid, window_id, x, y, w, h); }
    }
    0
}

/// Copy a program's picture into its window in `slot`, in device pixels. A large one without
/// the kernel's lock: then the picture's memory is held and read where it is, as the
/// program may be giving it back meanwhile. Doesn't return if the program was ended.
unsafe fn copy_in(slot: usize, surf: &Graphics, pixels: &[u32], stride: u64, [x, y, w, h]: [u64; 4]) {
    const PAGE: u64 = 4096;
    let (wide, high) = (surf.get_dimensions().0 * scale(), surf.get_dimensions().1 * scale());
    let (w, h) = (w.min(wide.saturating_sub(x)), h.min(high.saturating_sub(y)));
    let start = pixels.as_ptr() as u64;
    // Not if most of what would be held is beside the picture.
    let frames = if w * h < MANY || stride > w.saturating_mul(4) { None } else {
        unsafe { paging_allocator::hold_range(start, start + ((h - 1) * stride + w) * 4) }
    };
    let Some(frames) = frames else { return surf.blit_px(x, y, w, h, stride, pixels) };
    let canvas = unsafe { entries()[slot].backing.clone() };
    let stays = smp::aside(|| for row in 0..h {
        let mut from = start % PAGE + row * stride * 4;
        let mut to = unsafe { (canvas.0 as *mut u32).add(((y + row) * wide + x) as usize) };
        let end = from + w * 4;
        while from < end {
            let part = (PAGE - from % PAGE).min(end - from);
            let at = (frames[(from / PAGE) as usize] + from % PAGE + DIRECT_MAP) as *const u32;
            unsafe {
                core::ptr::copy_nonoverlapping(at, to, part as usize / 4);
                to = to.add(part as usize / 4);
            }
            from += part;
        }
    });
    for &f in &frames { paging_allocator::release_frame(f); }
    drop((frames, canvas));
    if !stays { unsafe { smp::give_up(); } }
}

/// Poll for the next event for `window_id`.  Writes to `event_ptr` and returns 0,
/// or returns -6 (EAGAIN) if the queue is empty.
pub unsafe fn poll_event(pid: u32, window_id: u32, event_ptr: u64) -> i64 {
    let slot = match slot_even_closed(pid, window_id) {
        Some(s) => s,
        None    => return -9,
    };
    let ev = unsafe { entries()[slot].pop() };
    match ev {
        None     => -6, // EAGAIN
        Some(ev) => {
            // Validate user pointer
            if event_ptr < 0x1000 || event_ptr >= DIRECT_MAP { return -14; }
            unsafe {
                core::ptr::write_unaligned(event_ptr as *mut GuiEventRaw, ev);
            }
            0
        }
    }
}

/// Write the content area dimensions (w, h) to `w_ptr` and `h_ptr`.
pub unsafe fn get_size(pid: u32, window_id: u32, w_ptr: u64, h_ptr: u64) -> i64 {
    if slot_by_pid_and_win(pid, window_id).is_none() { return -9; }
    let (_, _, cw, ch) = match content_area(window_id as usize) {
        Some(r) => r,
        None    => return -9,
    };
    if w_ptr >= 0x1000 {
        unsafe { core::ptr::write_unaligned(w_ptr as *mut u32, cw as u32); }
    }
    if h_ptr >= 0x1000 {
        unsafe { core::ptr::write_unaligned(h_ptr as *mut u32, ch as u32); }
    }
    0
}

// ── Control: what a display server needs beyond drawing ──────────────────────

pub const CONTROL_TITLE:  u32 = 0; // a: address, b: length
pub const CONTROL_RESIZE: u32 = 1; // a, b: size of the content
pub const CONTROL_STATE:  u32 = 2; // a: STATE_NORMAL, _MAXIMIZED or _MINIMIZED
pub const CONTROL_EVENTS: u32 = 3; // a: an eventfd of the caller
pub const CONTROL_SCREEN: u32 = 4; // of any window: width | height << 32 of the screen
pub const CONTROL_SCALE:  u32 = 5; // of any window: device pixels for each unit, across and down
pub const CONTROL_FINE:   u32 = 6; // pictures come in device pixels from now on
pub const CONTROL_APP:    u32 = 7; // a: address, b: length: the name of the program it belongs to
pub const CONTROL_DRAW:   u32 = 8; // a: address, b: length: see `draw`
pub const CONTROL_ACCENT: u32 = 9; // of any window: the colour chosen in Settings
pub const CONTROL_ABOVE:  u32 = 11; // a: another window of the caller, that it stays above, or -1
pub const CONTROL_WALLPAPER: u32 = 10; // of any window: the user's own wallpaper is in its file

pub unsafe fn set_title(pid: u32, window_id: u32, title: &[u8]) -> i64 {
    let Some(slot) = slot_by_pid_and_win(pid, window_id) else { return -9 };
    unsafe {
        // Cut between characters.
        let mut len = title.len().min(TITLE_BUF_LEN - 1);
        while len > 0 && len < title.len() && title[len] & 0xC0 == 0x80 { len -= 1; }
        TITLE_BUFS[slot][..len].copy_from_slice(&title[..len]);
        TITLE_LENS[slot] = len;
        if let Some(w) = (*WM_PTR).get_window_mut(window_id as usize) { w.title = static_title(slot); }
        LAYOUT_CHANGED = true;
    }
    0
}

pub unsafe fn set_app(pid: u32, window_id: u32, name: &[u8]) -> i64 {
    if slot_by_pid_and_win(pid, window_id).is_none() { return -9; }
    let app = core::str::from_utf8(name).ok().and_then(crate::gui::apps::of_window);
    if let (Some(app), Some(w)) = (app, unsafe { (*WM_PTR).get_window_mut(window_id as usize) }) {
        w.app = app;
        unsafe { LAYOUT_CHANGED = true; }
    }
    0
}

/// What the desktop's own windows are made of, for programs. Seven numbers (which, x, y, width,
/// height, radius, colour) and then a text. Gives back how wide that is.
pub unsafe fn draw(pid: u32, window_id: u32, what: &[u8]) -> i64 {
    use crate::gui::icons;
    let (words, text) = what.split_at(what.len().min(28));
    let mut n = [0u32; 7];
    if words.len() < 28 { return -22; }
    for (n, w) in n.iter_mut().zip(words.as_chunks::<4>().0) { *n = u32::from_le_bytes(*w); }
    let Ok(text) = core::str::from_utf8(text) else { return -22 };
    let [which, x, y, w, h, radius, color] = n;
    if [x, y, w, h].iter().any(|&v| v > 16384) { return -22; }
    let Some(g) = (unsafe { surface(pid, window_id) }) else { return -9 };
    unsafe { damage(pid, window_id, 0, 0, u32::MAX, u32::MAX); }
    let ([x, y, w, h, radius], g) = ([x, y, w, h, radius].map(u64::from), &g);
    let at_center = |wide: u64| x + w.saturating_sub(wide) / 2;
    match which {
        0 => g.fill_smooth_rect(x, y, w, h, radius, color),
        1 => { let wide = fonts::get_text_width(text); fonts::draw_string(g, at_center(wide), y, text, color); return wide as i64; }
        2 => { let wide = fonts::bold_width(text); fonts::draw_string_bold(g, at_center(wide), y, text, color); return wide as i64; }
        3 => { let wide = fonts::large_width(text); fonts::draw_string_large(g, at_center(wide), y, text, color, 32, true); return wide as i64; }
        4 => return fonts::get_text_width(text) as i64,
        5 => return fonts::large_width(text) as i64,
        6 => { let Some(&s) = icons::FOR_PROGRAMS.get(radius as usize) else { return -22 }; icons::sign(g, x, y, w.min(64), s, color); }
        _ => return -22,
    }
    0
}

/// `events` is the kernel object for `CONTROL_EVENTS`.
pub unsafe fn control(pid: u32, window_id: u32, what: u32, a: u64, b: u64, events: Option<Id>) -> i64 {
    if unsafe { WM_PTR.is_null() } { return -1; }
    let wm = unsafe { &mut *WM_PTR };
    if what == CONTROL_SCREEN {
        let (w, h) = wm.get_screen_dimensions();
        return (w | h << 32) as i64;
    }
    if what == CONTROL_SCALE { return scale() as i64; }
    if what == CONTROL_ACCENT { return crate::gui::theme::accent() as i64; }
    if what == CONTROL_WALLPAPER {
        if !crate::kernel::accounts::at_desktop() { return -1; } // EPERM
        crate::gui::wallpapers::own_changed();
        unsafe { LAYOUT_CHANGED = true; }
        return 0;
    }
    let Some(slot) = slot_by_pid_and_win(pid, window_id) else { return -9 };
    let id = window_id as usize;
    match what {
        CONTROL_RESIZE => {
            let state = wm.state_code(id);
            if wm.is_resizing(id) || state == STATE_MAXIMIZED || state == STATE_SNAPPED { return -16; } // EBUSY
            let (screen_w, screen_h) = wm.get_screen_dimensions();
            let Some(w) = wm.get_window_mut(id) else { return -9 };
            let size = (a.clamp(1, screen_w), b.saturating_add(TITLE_BAR_H).clamp(TITLE_BAR_H + 1, screen_h));
            if size == (w.width, w.height) { return 0; }
            (w.width, w.height) = size;
            unsafe { LAYOUT_CHANGED = true; }
        }
        CONTROL_STATE => {
            let state = wm.state_code(id);
            match a as u8 {
                STATE_MAXIMIZED if state != STATE_MAXIMIZED => {
                    if state != STATE_NORMAL { wm.restore_window(id); }
                    wm.maximize_window(id);
                }
                STATE_MINIMIZED if state != STATE_MINIMIZED => wm.minimize_window(id),
                STATE_NORMAL if state != STATE_NORMAL => wm.restore_window(id),
                STATE_NORMAL..=STATE_MINIMIZED => {}
                _ => return -22,
            }
            unsafe { LAYOUT_CHANGED = true; }
        }
        CONTROL_EVENTS => {
            let Some(events) = events else { return -9 };
            kobj::addref(events);
            let e = unsafe { &mut entries()[slot] };
            if let Some(old) = e.raw.replace(events) { kobj::release(old); }
            wm.set_ask_before_close(id, true);
        }
        CONTROL_ABOVE => {
            let other = (a as i32 >= 0).then_some(a as u32);
            if other.is_some_and(|o| slot_by_pid_and_win(pid, o).is_none()) { return -9; }
            wm.keep_above(id, other.map(|o| o as usize));
            unsafe { LAYOUT_CHANGED = true; }
        }
        CONTROL_FINE => unsafe { entries()[slot].fine = true },
        _ => return -22,
    }
    0
}

pub fn is_raw(window_id: usize) -> bool {
    slot_by_win(window_id as u32).is_some_and(|s| unsafe { entries()[s].raw.is_some() })
}

/// Tell programs that want to know about windows whose size or state changed.
pub unsafe fn tell_sizes() {
    for slot in 0..MAX_ENTRIES {
        let e = unsafe { &mut entries()[slot] };
        if !e.active || e.raw.is_none() || e.close_by != 0 { continue; }
        let id = e.window_id as usize;
        let Some((_, _, w, h)) = content_area(id) else { continue };
        let wm = unsafe { &*WM_PTR };
        let ([w0, w1], [h0, h1]) = ((w as u16).to_le_bytes(), (h as u16).to_le_bytes());
        let now = [w0, w1, h0, h1, wm.state_code(id), wm.is_resizing(id) as u8];
        if now != e.told {
            e.told = now;
            let mut data = [0u8; 12];
            data[..6].copy_from_slice(&now);
            e.push(GuiEventRaw { kind: GUI_EVENT_RESIZE, data });
        }
    }
}

/// The user wants a window closed whose program decides about that.
pub unsafe fn ask_to_close(window_id: u32) {
    if let Some(slot) = slot_by_win(window_id) { unsafe { entries()[slot].push(GuiEventRaw::close()); } }
}

/// The pointer on windows that want full events. A button pressed on one keeps
/// the pointer there until all buttons are up again.
pub struct Pointer { over: Option<usize>, held: bool, buttons: [bool; 3], at: (i64, i64) }

impl Pointer {
    pub const fn new() -> Self { Self { over: None, held: false, buttons: [false; 3], at: (-1, -1) } }

    /// `under`: the window whose content is under the pointer, if any.
    pub unsafe fn update(&mut self, under: Option<usize>, at: (i64, i64), buttons: [bool; 3]) {
        let pressed = self.buttons;
        self.buttons = buttons;
        self.held &= self.over.is_some_and(is_raw);
        let over = if self.held { self.over } else { under.filter(|&w| is_raw(w)) };
        let entered = over != self.over;
        if entered && let Some(slot) = self.over.and_then(|w| slot_by_win(w as u32)) {
            unsafe { entries()[slot].push(GuiEventRaw { kind: GUI_EVENT_LEAVE, data: [0; 12] }); }
        }
        self.over = over;
        let moved = core::mem::replace(&mut self.at, at) != at;
        let Some(window) = over else { return };
        let (Some(slot), Some((cx, cy, _, _))) = (slot_by_win(window as u32), content_area(window)) else { return };
        let clamp = |v: i64| v.clamp(i16::MIN as i64, i16::MAX as i64) as i16 as u16;
        let (x, y) = (clamp(at.0 - cx as i64), clamp(at.1 - cy as i64));
        let e = unsafe { &mut entries()[slot] };
        if entered || moved { e.push(GuiEventRaw::mouse_move(x, y)); }
        for button in 0..3 {
            // A press that began elsewhere is not this window's.
            if buttons[button] != pressed[button] && (buttons[button] || self.held) {
                e.push(GuiEventRaw::mouse_btn(x, y, button as u8, buttons[button]));
                self.held |= buttons[button];
            }
        }
        self.held &= buttons.contains(&true);
    }
}

// ── Main-loop event injection ─────────────────────────────────────────────────

/// Push a keyboard char to the event queue of the window with `window_id`.
pub unsafe fn push_key_event(window_id: u32, ch: u8) {
    if let Some(slot) = slot_by_win(window_id) {
        unsafe { if entries()[slot].raw.is_none() { entries()[slot].push(GuiEventRaw::key(ch)); } }
    }
}

/// Push a mouse-move event (window-relative coords) to `window_id`.
pub unsafe fn push_mouse_move(window_id: u32, rel_x: u16, rel_y: u16) {
    if let Some(slot) = slot_by_win(window_id) {
        unsafe { entries()[slot].push(GuiEventRaw::mouse_move(rel_x, rel_y)); }
    }
}

/// Push a mouse button event to `window_id`.
pub unsafe fn push_mouse_btn(window_id: u32, rel_x: u16, rel_y: u16, button: u8, pressed: bool) {
    if let Some(slot) = slot_by_win(window_id) {
        unsafe { entries()[slot].push(GuiEventRaw::mouse_btn(rel_x, rel_y, button, pressed)); }
    }
}

/// Push a mouse-wheel event to `window_id`.
pub unsafe fn push_wheel(window_id: u32, notches: i8) {
    if let Some(slot) = slot_by_win(window_id) {
        let mut data = [0u8; 12];
        data[0] = notches as u8;
        unsafe { entries()[slot].push(GuiEventRaw { kind: GUI_EVENT_WHEEL, data }); }
    }
}

/// Push a focus-change event to `window_id`.
pub unsafe fn push_focus_event(window_id: u32, gained: bool) {
    if let Some(slot) = slot_by_win(window_id) {
        let mut event = GuiEventRaw::focus(gained);
        event.data[1] = crate::kernel::keyboard::modifiers();
        unsafe { entries()[slot].push(event); }
    }
}

/// Push a close event and clean up the entry for `window_id`.
/// Called when the WM removes a process-owned window (e.g. user clicked ✕).
pub unsafe fn on_window_closed(window_id: u32) {
    if let Some(slot) = slot_by_win(window_id) {
        let e = unsafe { &mut entries()[slot] };
        e.head = e.tail; // nothing else matters now, and there must be room
        e.push(GuiEventRaw::close());
        // A display server has other programs' windows to look after.
        e.close_by = if e.raw.is_some() { u64::MAX } else { crate::kernel::timer::get_ticks() + CLOSE_TICKS };
        e.backing = Canvas::new(0);
    }
}

/// A process that should have ended by now after its window was closed.
pub unsafe fn overdue_close() -> Option<u32> {
    let now = unsafe { crate::kernel::timer::get_ticks() };
    unsafe { entries() }.iter().find(|e| e.active && e.close_by != 0 && now >= e.close_by).map(|e| e.pid)
}

/// Clean up all entries owned by `pid` (called when a process exits).
pub unsafe fn on_process_exit(pid: u32) {
    unsafe {
        for i in 0..MAX_ENTRIES {
            if entries()[i].active && entries()[i].pid == pid {
                let wid = entries()[i].window_id;
                if !WM_PTR.is_null() && entries()[i].close_by == 0 {
                    (*WM_PTR).remove_window(wid as usize);
                }
                entries()[i].forget();
                LAYOUT_CHANGED = true;
            }
        }
    }
}

// ── Compositor ───────────────────────────────────────────────────────────────

/// Returns `true` if any GUI-proc window is currently active.
pub unsafe fn has_active_windows() -> bool {
    for i in 0..MAX_ENTRIES {
        if unsafe { entries()[i].active && entries()[i].close_by == 0 } { return true; }
    }
    false
}

/// Composite the single GUI-proc window identified by WM window id `window_id`
/// into the back-buffer, if it is active and visible.  Returns `true` if it
/// blitted anything.
///
/// The main loop calls this *inside* its z-order draw pass — right after
/// drawing window `window_id`'s chrome — so GUI-proc content stacks correctly
/// relative to native windows (terminals, notepads) instead of always landing
/// on top.
pub unsafe fn composite_window(graphics: &Graphics, window_id: u32) -> bool {
    if !GFX_VALID { return false; }
    let Some(slot) = slot_by_win(window_id) else { return false };
    let e = unsafe { &mut entries()[slot] };
    e.dirty = false;
    e.damage = NO_DAMAGE;
    // Don't blit if the WM window has been removed (e.g. user clicked ×).
    if !WM_PTR.is_null() && !unsafe { (*WM_PTR).is_window_visible(e.window_id as usize) } {
        return false;
    }
    // Position comes from the live window, so content follows a drag
    // immediately instead of waiting for the app's next present.
    let Some((cx, cy, cw, ch)) = content_area(window_id as usize) else { return false };
    let (bw, bh) = (e.back_w as u64, e.back_h as u64);
    if bw == 0 || bh == 0 || e.backing.len() != (bw * bh * scale() * scale()) as usize { return false; }
    let (canvas, k) = (e.backing.clone(), scale());
    let (w, h) = (bw.min(cw) * k, bh.min(ch) * k);
    graphics::copy(w * h, || unsafe { graphics.blit_from(cx * k, cy * k, w, h, bw * k, canvas.from(0)) });
    true
}

/// Copy what changed in every presented (dirty) window to the back-buffer
/// without a full redraw, and return those places (x, y, width, height).
/// Returns None — and copies nothing — if one is covered by a window stacked
/// above it; the caller must then do a full z-ordered redraw.
pub unsafe fn composite_dirty(graphics: &Graphics) -> Option<Vec<(u64, u64, u64, u64)>> {
    if !GFX_VALID || WM_PTR.is_null() { return None; }
    let wm = unsafe { &*WM_PTR };
    let z = wm.z_order_slice();
    let mut changed = Vec::new();
    for (i, &wid) in z.iter().enumerate() {
        let Some(slot) = slot_by_win(wid as u32) else { continue };
        let e = unsafe { &entries()[slot] };
        if !e.dirty || !wm.is_window_visible(wid) { continue; }
        let Some((cx, cy, cw, ch)) = content_area(wid) else { continue };
        // Resized, and not drawn at the new size yet.
        if e.back_w as u64 != cw || e.back_h as u64 != ch || e.backing.len() != (cw * ch * scale() * scale()) as usize { return None; }
        let [x0, y0, x1, y1] = [e.damage[0], e.damage[1], e.damage[2].min(cw), e.damage[3].min(ch)];
        if x0 >= x1 || y0 >= y1 { continue; }
        let covered = z[i + 1..].iter().filter(|&&a| wm.is_window_visible(a)).filter_map(|&a| wm.get_window(a))
            .any(|a| a.x < cx + x1 && cx + x0 < a.x + a.width && a.y < cy + y1 && cy + y0 < a.y + a.height);
        if covered { return None; }
        changed.push((e.backing.clone(), cw * scale(), (x0, y0), (cx + x0, cy + y0, x1 - x0, y1 - y0)));
    }
    // Before the copy: what programs draw during it is for the next time.
    for &wid in z {
        if let Some(slot) = slot_by_win(wid as u32) {
            let e = unsafe { &mut entries()[slot] };
            if e.dirty { e.dirty = false; e.damage = NO_DAMAGE; }
        }
    }
    let k = scale();
    graphics::copy(changed.iter().map(|(.., p)| p.2 * p.3 * k * k).sum(), || for (canvas, stride, (x0, y0), (x, y, w, h)) in &changed {
        let from = canvas.from(((y0 * stride + x0) * k) as usize);
        unsafe { graphics.blit_from(x * k, y * k, w * k, h * k, *stride, from); }
    });
    Some(changed.into_iter().map(|(.., place)| place).collect())
}

/// Composite every active GUI-proc window's backing buffer into the
/// back-buffer, in WM z-order (bottom-to-top) so proc windows stack
/// correctly relative to *each other*.  The full-redraw path prefers
/// `composite_window` interleaved into its z-loop (which also orders proc
/// windows relative to native windows); this batch form is kept for partial
/// redraws that have no native windows interleaved.
pub unsafe fn composite_all(graphics: &Graphics) {
    if !GFX_VALID { return; }
    // Prefer WM z-order so overlapping proc windows paint back-to-front.
    if !WM_PTR.is_null() {
        let z = unsafe { (*WM_PTR).z_order_slice() };
        for &wid in z.iter() {
            unsafe { composite_window(graphics, wid as u32); }
        }
        return;
    }
}

// ── Geometry helper ───────────────────────────────────────────────────────────

/// Returns `(content_x, content_y, content_w, content_h)` for `window_id`.
fn content_area(window_id: usize) -> Option<(u64, u64, u64, u64)> {
    unsafe {
        if WM_PTR.is_null() { return None; }
        let win = (*WM_PTR).get_window(window_id)?;
        let cx = win.x;
        let cy = win.y + TITLE_BAR_H;
        let cw = win.width;
        let ch = win.height.saturating_sub(TITLE_BAR_H);
        Some((cx, cy, cw, ch))
    }
}
