// src/gui/graphics.rs
extern crate alloc;

use alloc::vec::Vec;
use crate::kernel::drivers::screen::Screen;
use crate::kernel::serial::SERIAL_PORT;

// ── Panic framebuffer ─────────────────────────────────────────────────────────
//
// Stored once at Graphics::new() time so the panic handler can draw a BSoD
// without needing access to the Graphics object.
#[derive(Clone, Copy)]
pub struct PanicFb {
    pub addr:   *mut u32,
    pub width:  u64,
    pub height: u64,
    pub pitch:  u64, // in bytes
}
unsafe impl Send for PanicFb {}
unsafe impl Sync for PanicFb {}

pub static mut PANIC_FB: Option<PanicFb> = None;

/// Sizes and places are in units of which `scale` device pixels make one: 1, or 2 on
/// screens with very small pixels. Names with `px` are about device pixels.
pub struct Graphics {
    framebuffer_addr: *mut u8,
    /// Back buffer in plain RAM — all drawing targets this.
    /// Layout: row-major, no padding, one u32 for each device pixel.
    back_buffer: *mut u32,
    width: u64,
    height: u64,
    scale: u64,
    /// Framebuffer pitch in bytes (may include row padding).
    pitch: u64,
    /// Drawing stops at these edges: left, top, right, bottom, in device pixels.
    clip: core::cell::Cell<[u64; 4]>,
}

/// How bright the screen is shown, 256 being full. There is no backlight to
/// turn down, so the picture is darkened on its way to the screen.
static BRIGHTNESS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(256);

pub fn set_brightness(percent: u32) {
    BRIGHTNESS.store(percent.clamp(20, 100) * 256 / 100, core::sync::atomic::Ordering::Relaxed);
}

#[inline]
unsafe fn copy_row(src: *const u32, dst: *mut u32, n: usize, brightness: u32) {
    unsafe {
        if brightness >= 256 { core::ptr::copy_nonoverlapping(src, dst, n); return; }
        for i in 0..n {
            let p = *src.add(i);
            let rb = ((p & 0x00FF_00FF) * brightness >> 8) & 0x00FF_00FF;
            let g  = ((p & 0x0000_FF00) * brightness >> 8) & 0x0000_FF00;
            *dst.add(i) = 0xFF00_0000 | rb | g;
        }
    }
}

/// So many pixels are worth giving the kernel's lock away for the time it takes to copy them.
pub const MANY: u64 = 16_384;

/// The desktop copies a picture of this many pixels: see `smp::aside` for what `f` may do.
pub fn copy(pixels: u64, f: impl FnOnce()) {
    if pixels < MANY { f() } else { let _ = crate::kernel::smp::aside(f); }
}

// Safety: only the desktop's loop draws on the screen's; a program's window is drawn on with
// the kernel's lock, or by `gui_proc::blit`.
unsafe impl Send for Graphics {}
unsafe impl Sync for Graphics {}

impl Graphics {
    #[inline(always)]
    fn pitch_pixels(&self) -> usize {
        (self.pitch / 4) as usize
    }

    /// Offset into the **back buffer** for device pixel (x, y).
    #[inline(always)]
    fn px_offset(&self, x: u64, y: u64) -> usize {
        (y * self.width * self.scale + x) as usize
    }

    pub fn new(screen: Screen) -> Self {
        unsafe {
            SERIAL_PORT.write_str("GUI: Initializing graphics system\n");
            SERIAL_PORT.write_str("  Resolution: ");
            SERIAL_PORT.write_decimal(screen.width as u32);
            SERIAL_PORT.write_str("x");
            SERIAL_PORT.write_decimal(screen.height as u32);
            SERIAL_PORT.write_str("\n");
        }

        let scale = if screen.width >= 2560 && screen.height >= 1520 { 2 } else { 1 };
        let (width, height) = (screen.width / scale, screen.height / scale);
        let buf_size = (width * height * scale * scale) as usize;

        // Allocate back buffer in heap RAM and leak it (kernel lives forever).
        let mut back_vec: alloc::vec::Vec<u32> = alloc::vec![0u32; buf_size];
        let back_ptr = back_vec.as_mut_ptr();
        core::mem::forget(back_vec);

        let fb_addr = screen.addr;
        let fb_pitch = screen.pitch;

        // Publish for the panic handler.
        unsafe {
            PANIC_FB = Some(PanicFb {
                addr:   fb_addr as *mut u32,
                width:  screen.width,
                height: screen.height,
                pitch:  fb_pitch,
            });
        }

        Self {
            framebuffer_addr: fb_addr,
            back_buffer: back_ptr,
            width,
            height,
            scale,
            pitch: fb_pitch,
            clip: core::cell::Cell::new([0, 0, width * scale, height * scale]),
        }
    }

    /// A drawing surface over an off-screen pixel buffer (row-major, without
    /// padding), e.g. a userspace window's private canvas. Every drawing
    /// method works on it; `present`/`present_region` are no-ops.
    ///
    /// The caller keeps `buf` alive and unresized while the surface is used.
    pub fn offscreen(buf: *mut [u32], width: u64, height: u64, scale: u64) -> Self {
        let height = if width == 0 { 0 } else { height.min(buf.len() as u64 / (width * scale * scale)) };
        Self {
            framebuffer_addr: core::ptr::null_mut(),
            back_buffer: buf as *mut u32,
            width,
            height,
            scale,
            pitch: width * scale * 4,
            clip: core::cell::Cell::new([0, 0, width * scale, height * scale]),
        }
    }

    pub fn scale(&self) -> u64 { self.scale }

    /// Draw only inside this rectangle until `unclip`.
    pub fn clip(&self, x: u64, y: u64, w: u64, h: u64) {
        let (x, y, k) = (x.min(self.width), y.min(self.height), self.scale);
        self.clip.set([x * k, y * k, (x + w).min(self.width) * k, (y + h).min(self.height) * k]);
    }

    pub fn unclip(&self) { self.clip.set([0, 0, self.width * self.scale, self.height * self.scale]); }

    #[inline(always)]
    fn hidden(&self, px: u64, py: u64) -> bool {
        let [x0, y0, x1, y1] = self.clip.get();
        px < x0 || py < y0 || px >= x1 || py >= y1
    }

    /// Nothing can be drawn in this row of device pixels now.
    pub fn row_hidden(&self, py: u64) -> bool { let c = self.clip.get(); py < c[1] || py >= c[3] }

    /// Copy a picture to (x, y). `w`×`h` is its size there; `src` has its device
    /// pixels, in rows of `stride`.
    pub fn blit(&self, x: u64, y: u64, w: u64, h: u64, stride: u64, src: &[u32]) {
        let k = self.scale;
        self.blit_px(x * k, y * k, w * k, h * k, stride, src);
    }

    /// The same, with everything in device pixels.
    pub fn blit_px(&self, x: u64, y: u64, w: u64, h: u64, stride: u64, src: &[u32]) {
        unsafe { self.blit_from(x, y, w, h, stride, src); }
    }

    /// The same for a picture that another core may be drawing in.
    ///
    /// # Safety
    /// `src` must be there until this returns.
    pub unsafe fn blit_from(&self, x: u64, y: u64, w: u64, h: u64, stride: u64, src: *const [u32]) {
        let [x0, y0, x1, y1] = self.clip.get();
        let (left, top) = (x.max(x0), y.max(y0));
        let (right, bottom) = ((x + w).min(x1), (y + h).min(y1));
        if left >= right || top >= bottom || w > stride { return; }
        let cols = (right - left) as usize;
        for row in top..bottom {
            let s = ((row - y) * stride + (left - x)) as usize;
            if s + cols > src.len() { break; }
            unsafe { core::ptr::copy_nonoverlapping((src as *const u32).add(s), self.back_buffer.add(self.px_offset(left, row)), cols); }
        }
    }

    /// Copy a picture that has one pixel for each unit, however many that are on the device.
    pub fn blit_coarse(&self, x: u64, y: u64, w: u64, h: u64, stride: u64, src: &[u32]) {
        if self.scale == 1 { return self.blit_px(x, y, w, h, stride, src); }
        if w > stride { return; }
        for row in 0..h.min(self.height.saturating_sub(y)) {
            for col in 0..w.min(self.width.saturating_sub(x)) {
                let Some(&p) = src.get((row * stride + col) as usize) else { return };
                self.put_pixel(x + col, y + row, p);
            }
        }
    }

    // ── Present ────────────────────────────────────────────────────────────────

    /// Blit the back buffer to the real framebuffer.
    /// Called once per frame after all drawing is done.
    pub fn present(&self) {
        if self.framebuffer_addr.is_null() { return; } // off-screen surface
        let fb_ptr       = self.framebuffer_addr as *mut u32;
        let pitch_pixels = self.pitch_pixels();
        let w            = (self.width  * self.scale) as usize;
        let h            = (self.height * self.scale) as usize;
        let brightness   = BRIGHTNESS.load(core::sync::atomic::Ordering::Relaxed);

        unsafe {
            for y in 0..h {
                let src = self.back_buffer.add(y * w);
                let dst = fb_ptr.add(y * pitch_pixels);
                copy_row(src, dst, w, brightness);
            }
        }
    }

    /// Blit a small rectangular region of the back buffer to the framebuffer.
    /// Used for cursor-only updates to avoid the ~3 MB full blit cost in QEMU.
    pub fn present_region(&self, x: i64, y: i64, w: usize, h: usize) {
        if x < 0 || y < 0 || self.framebuffer_addr.is_null() { return; }
        let fb_ptr    = self.framebuffer_addr as *mut u32;
        let pitch_px  = self.pitch_pixels();
        let k         = self.scale as usize;
        let bb_w      = self.width  as usize * k;
        let bb_h      = self.height as usize * k;
        let (x, y, w, h) = (x as usize * k, y as usize * k, w * k, h * k);
        let cols      = w.min(bb_w.saturating_sub(x));
        if cols == 0 { return; }
        let brightness = BRIGHTNESS.load(core::sync::atomic::Ordering::Relaxed);
        unsafe {
            for row in 0..h {
                let sy = y + row;
                if sy >= bb_h { break; }
                let src = self.back_buffer.add(sy * bb_w + x);
                let dst = fb_ptr.add(sy * pitch_px + x);
                copy_row(src, dst, cols, brightness);
            }
        }
    }

    // ── Primitives (all write to back buffer) ──────────────────────────────────

    /// Draw a single unit.
    pub fn put_pixel(&self, x: u64, y: u64, color: u32) {
        if self.scale != 1 { return self.fill_rect(x, y, 1, 1, color); }
        if self.hidden(x, y) { return; }
        unsafe { *self.back_buffer.add(self.px_offset(x, y)) = color; }
    }

    /// Read a device pixel from the back buffer.
    pub fn get_px(&self, x: u64, y: u64) -> u32 {
        if x >= self.width * self.scale || y >= self.height * self.scale { return 0; }
        unsafe { *self.back_buffer.add(self.px_offset(x, y)) }
    }

    /// Draw a filled rectangle.
    pub fn fill_rect(&self, x: u64, y: u64, width: u64, height: u64, color: u32) {
        let k = self.scale;
        self.fill_px(x.saturating_mul(k), y.saturating_mul(k), width.saturating_mul(k), height.saturating_mul(k), color);
    }

    fn fill_px(&self, x: u64, y: u64, width: u64, height: u64, color: u32) {
        let [x0, y0, x1, y1] = self.clip.get();
        let (left, top) = (x.max(x0), y.max(y0));
        let (right, bottom) = (x.saturating_add(width).min(x1), y.saturating_add(height).min(y1));
        if left >= right { return; }
        for row in top..bottom {
            unsafe {
                core::slice::from_raw_parts_mut(self.back_buffer.add(self.px_offset(left, row)), (right - left) as usize)
                    .fill(color);
            }
        }
    }

    /// Blend opaque `color` over what is there with opacity `alpha`
    /// (0 = keep background, 255 = replace). The colour's own alpha byte is
    /// ignored, so plain `0x00RRGGBB` literals work as text colours.
    #[inline]
    pub fn blend_px(&self, x: u64, y: u64, color: u32, alpha: u8) {
        if alpha == 0 || self.hidden(x, y) { return; }
        let off = self.px_offset(x, y);
        unsafe {
            let p = self.back_buffer.add(off);
            if alpha == 255 { *p = color | 0xFF00_0000; return; }
            let bg = *p;
            let a = alpha as u32;
            let ia = 255 - a;
            // Blend R|B and G in parallel lanes (8-bit channels, 16-bit room).
            let rb = ((color & 0x00FF_00FF) * a + (bg & 0x00FF_00FF) * ia + 0x0080_0080) >> 8;
            let g  = ((color & 0x0000_FF00) * a + (bg & 0x0000_FF00) * ia + 0x0000_8000) >> 8;
            *p = 0xFF00_0000 | (rb & 0x00FF_00FF) | (g & 0x0000_FF00);
        }
    }

    /// A filled rectangle with rounded, smooth corners.
    pub fn fill_smooth_rect(&self, x: u64, y: u64, w: u64, h: u64, r: u64, color: u32) {
        if w == 0 || h == 0 { return; }
        let k = self.scale;
        let (x, y, w, h) = (x * k, y * k, w * k, h * k);
        let r = (r * k).min(w / 2).min(h / 2);
        self.fill_px(x + r, y, w - 2 * r, h, color);
        self.fill_px(x, y + r, r, h - 2 * r, color);
        self.fill_px(x + w - r, y + r, r, h - 2 * r, color);
        for j in 0..r {
            for i in 0..r {
                let a = corner_cover(r, i, j);
                if a == 0 { continue; }
                for (px, py) in [(x + i, y + j), (x + w - 1 - i, y + j),
                                 (x + i, y + h - 1 - j), (x + w - 1 - i, y + h - 1 - j)] {
                    self.blend_px(px, py, color, a);
                }
            }
        }
    }

    /// The same, letting what is below shine through.
    pub fn shade_smooth_rect(&self, x: u64, y: u64, w: u64, h: u64, r: u64, color: u32, alpha: u8) {
        if w == 0 || h == 0 { return; }
        let k = self.scale;
        let (x, y, w, h) = (x * k, y * k, w * k, h * k);
        let r = (r * k).min(w / 2).min(h / 2);
        self.shade_px(x + r, y, w - 2 * r, h, color, alpha);
        self.shade_px(x, y + r, r, h - 2 * r, color, alpha);
        self.shade_px(x + w - r, y + r, r, h - 2 * r, color, alpha);
        for j in 0..r {
            for i in 0..r {
                let a = (corner_cover(r, i, j) as u32 * alpha as u32 / 255) as u8;
                for (px, py) in [(x + i, y + j), (x + w - 1 - i, y + j),
                                 (x + i, y + h - 1 - j), (x + w - 1 - i, y + h - 1 - j)] {
                    self.blend_px(px, py, color, a);
                }
            }
        }
    }

    /// The outline of a rounded rectangle, one unit wide, just inside it.
    pub fn stroke_smooth_rect(&self, x: u64, y: u64, w: u64, h: u64, r: u64, color: u32, alpha: u8) {
        if w < 2 || h < 2 { return; }
        let k = self.scale;
        let (x, y, w, h) = (x * k, y * k, w * k, h * k);
        let r = (r * k).min(w / 2).min(h / 2);
        self.shade_px(x + r, y, w - 2 * r, k, color, alpha);
        self.shade_px(x + r, y + h - k, w - 2 * r, k, color, alpha);
        self.shade_px(x, y + r, k, h - 2 * r, color, alpha);
        self.shade_px(x + w - k, y + r, k, h - 2 * r, color, alpha);
        for j in 0..r {
            for i in 0..r {
                let inner = if i >= k && j >= k { corner_cover(r - k, i - k, j - k) } else { 0 };
                let a = ((corner_cover(r, i, j) - inner) as u32 * alpha as u32 / 255) as u8;
                for (px, py) in [(x + i, y + j), (x + w - 1 - i, y + j),
                                 (x + i, y + h - 1 - j), (x + w - 1 - i, y + h - 1 - j)] {
                    self.blend_px(px, py, color, a);
                }
            }
        }
    }

    /// Make a rectangle darker: a quarter of its brightness is left.
    pub fn darken(&self, x: u64, y: u64, w: u64, h: u64) {
        let [x0, y0, x1, y1] = self.clip.get();
        let k = self.scale;
        let (x, y, w, h) = (x * k, y * k, w * k, h * k);
        let (left, right) = (x.max(x0), (x + w).min(x1));
        if left >= right { return; }
        for row in y.max(y0)..(y + h).min(y1) {
            let line = unsafe {
                core::slice::from_raw_parts_mut(self.back_buffer.add(self.px_offset(left, row)), (right - left) as usize)
            };
            for p in line { *p = 0xFF00_0000 | (*p >> 2 & 0x003F_3F3F); }
        }
    }

    /// Everything drawn so far: the device's pixels, row by row.
    pub fn pixels(&self) -> &[u32] {
        unsafe { core::slice::from_raw_parts(self.back_buffer, (self.width * self.height * self.scale * self.scale) as usize) }
    }

    /// Blend `color` over a rectangle at the given opacity.
    pub fn shade_rect(&self, x: u64, y: u64, w: u64, h: u64, color: u32, alpha: u8) {
        let k = self.scale;
        self.shade_px(x * k, y * k, w * k, h * k, color, alpha);
    }

    fn shade_px(&self, x: u64, y: u64, w: u64, h: u64, color: u32, alpha: u8) {
        let [x0, y0, x1, y1] = self.clip.get();
        for py in y.max(y0)..(y + h).min(y1) {
            for px in x.max(x0)..(x + w).min(x1) { self.blend_px(px, py, color, alpha); }
        }
    }

    /// Draw a soft, blurred drop shadow under a rounded rectangle.
    ///
    /// `radius` is the blur extent in pixels and `strength` the peak opacity.
    /// The shadow is offset downward by a third of the radius (light from
    /// above) and falls off quadratically with distance from a rounded-rect
    /// outline, which reads as a real Gaussian-ish blur. Pixels under the
    /// rectangle itself are skipped: the caller paints over them anyway.
    pub fn draw_soft_shadow(&self, x: u64, y: u64, w: u64, h: u64, radius: u64, strength: u8) {
        if w == 0 || h == 0 || radius == 0 || strength == 0 { return; }
        let k = self.scale as i64;
        let r = radius as i64 * k;
        let corner = super::theme::WINDOW_R as i64 * k;
        let (x, y, w, h) = (x as i64 * k, y as i64 * k, w as i64 * k, h as i64 * k);
        let sy = y + r / 3; // shadow rect origin, nudged down
        // Inner box the corner distance is measured from.
        let (ix0, iy0) = (x + corner, sy + corner);
        let (ix1, iy1) = (x + w - corner, sy + h - corner);
        let rr = r * r;
        let x0 = (x - r).max(0);
        let y0 = (sy - r).max(0);
        let x1 = (x + w + r).min(self.width as i64 * k);
        let y1 = (sy + h + r).min(self.height as i64 * k);
        for py in y0..y1 {
            let inside_y = py >= y && py < y + h;
            let dy = if py < iy0 { iy0 - py } else if py >= iy1 { py - iy1 + 1 } else { 0 };
            let mut px = x0;
            while px < x1 {
                // Skip the span covered by the rectangle itself, apart from
                // what its round corners leave open.
                if inside_y && px >= x && px < x + w {
                    let cy = (y + corner - 1 - py).max(py - (y + h - corner));
                    let cx = (x + corner - 1 - px).max(px - (x + w - corner));
                    if cy < 0 { px = x + w; continue; }
                    if cx < 0 { px = (x + w - corner).max(px + 1); continue; }
                    if cx * cx + cy * cy < (corner - 2 * k) * (corner - 2 * k) { px += 1; continue; }
                }
                let dx = if px < ix0 { ix0 - px } else if px >= ix1 { px - ix1 + 1 } else { 0 };
                // Distance outside the rounded outline, squared, in px.
                let d2 = dx * dx + dy * dy;
                let c2 = corner * corner;
                if d2 > c2 {
                    // Quadratic falloff over `r` px past the rounded outline.
                    let dist = if dx == 0 { dy } else if dy == 0 { dx } else { isqrt(d2 as u64) as i64 } - corner;
                    if dist >= r { px += 1; continue; }
                    let t = (r - dist) as u32; // 1..=r
                    let a = strength as u32 * t * t / (rr as u32);
                    self.blend_px(px as u64, py as u64, 0, a as u8);
                } else {
                    self.blend_px(px as u64, py as u64, 0, strength);
                }
                px += 1;
            }
        }
    }

    // ── Dimensions ─────────────────────────────────────────────────────────────

    pub fn get_dimensions(&self) -> (u64, u64) {
        (self.width, self.height)
    }

    // ── Cursor helpers ─────────────────────────────────────────────────────────

    /// Draw the arrow at (x, y) into the back buffer.
    pub fn draw_cursor(&self, x: i64, y: i64, color: u32) {
        static mut DRAWN: (i64, Vec<(u8, u8)>) = (0, Vec::new());
        let k = self.scale as i64;
        let (w, h) = (CURSOR.0 as i64 * k, CURSOR.1 as i64 * k);
        // Only the GUI loop draws the pointer.
        let drawn = unsafe { &mut *core::ptr::addr_of_mut!(DRAWN) };
        if drawn.0 != k { *drawn = (k, (0..w * h).map(|i| arrow_at(i % w, i / w, k)).collect()); }
        for (i, &(light, cover)) in drawn.1.iter().enumerate() {
            let (px, py) = (x * k + i as i64 % w, y * k + i as i64 / w);
            if cover == 0 || px < 0 || py < 0 { continue; }
            self.blend_px(px as u64, py as u64, super::theme::mix(0xFF000000, color, light as u32), cover);
        }
    }

    /// Two arrows for moving the edge of a window; the middle is at (9, 9) of the area.
    /// `way` is the direction, one of (1, 0), (0, 1), (1, 1) and (1, -1).
    pub fn draw_resize_cursor(&self, x: i64, y: i64, way: (i64, i64)) {
        let k = self.scale as i64;
        // In 1/8 of a unit, from the middle: along the arrows and across.
        let (mid, slant) = (CURSOR.1 as i64 * 4, way.0 != 0 && way.1 != 0);
        let inside = |along: i64, across: i64, more: i64| {
            let (along, across) = (along.abs(), across.abs());
            across <= 7 + more && along <= 44 || along >= 28 - more && along + across <= 62 + more * 3 / 2 && across <= 34 + more
        };
        for (py, px) in (0..CURSOR.1 as i64 * k).flat_map(|py| (0..CURSOR.0 as i64 * k).map(move |px| (py, px))) {
            let (mut black, mut white) = (0, 0);
            for n in 0..16 {
                let (dx, dy) = ((px * 8 + n % 4 * 2 + 1) / k - mid, (py * 8 + n / 4 * 2 + 1) / k - mid);
                let (mut along, mut across) = (dx * way.0 + dy * way.1, dy * way.0 - dx * way.1);
                if slant { (along, across) = (along * 181 / 256, across * 181 / 256); }
                if inside(along, across, 0) { white += 1; } else if inside(along, across, 8) { black += 1; }
            }
            let (px, py) = (x * k + px, y * k + py);
            if black + white == 0 || px < 0 || py < 0 { continue; }
            let grey = 255 * white / (black + white);
            self.blend_px(px as u64, py as u64, 0xFF00_0000 | grey << 16 | grey << 8 | grey, ((black + white) * 255 / 16) as u8);
        }
    }

    /// Save what is under the cursor from the back buffer.
    pub fn save_cursor_area(&self, x: i64, y: i64) -> Vec<u32> {
        let (k, x, y) = (self.scale, x.max(0) as u64, y.max(0) as u64);
        let (w, h) = (CURSOR.0 as u64 * k, CURSOR.1 as u64 * k);
        (0..w * h).map(|i| self.get_px(x * k + i % w, y * k + i / w)).collect()
    }

    /// Restore it.
    pub fn restore_cursor_area(&self, x: i64, y: i64, saved: &[u32]) {
        self.blit(x.max(0) as u64, y.max(0) as u64, CURSOR.0 as u64, CURSOR.1 as u64, CURSOR.0 as u64 * self.scale, saved);
    }
}

/// Room for the cursor: width, height.
pub const CURSOR: (usize, usize) = (19, 19);

/// A pixel of the arrow, `k` for each unit: how much of what is drawn there is its inside
/// rather than its outline, and how much is drawn at all.
fn arrow_at(px: i64, py: i64, k: i64) -> (u8, u8) {
    // In 1/16 of a unit.
    const ARROW: [(i64, i64); 7] = [(16, 18), (16, 236), (66, 190), (98, 264), (134, 248), (102, 176), (170, 176)];
    const EDGE: i64 = 17;
    let (mut inside, mut outline) = (0, 0);
    for n in 0..64 {
        let (x, y) = ((px * 16 + 2 * (n % 8) + 1) / k, (py * 16 + 2 * (n / 8) + 1) / k);
        let (mut within, mut near) = (false, false);
        for i in 0..ARROW.len() {
            let ((x0, y0), (x1, y1)) = (ARROW[i], ARROW[(i + 1) % ARROW.len()]);
            if (y0 > y) != (y1 > y) && x < (x1 - x0) * (y - y0) / (y1 - y0) + x0 { within = !within; }
            let (vx, vy) = (x1 - x0, y1 - y0);
            let len = vx * vx + vy * vy;
            let along = ((x - x0) * vx + (y - y0) * vy).clamp(0, len);
            let (dx, dy) = (x - x0 - vx * along / len, y - y0 - vy * along / len);
            near |= dx * dx + dy * dy <= EDGE * EDGE;
        }
        if within { inside += 1; } else if near { outline += 1; }
    }
    let all = inside + outline;
    if all == 0 { (0, 0) } else { ((inside * 255 / all) as u8, (all * 255 / 64) as u8) }
}

/// How much of the pixel `i`, `j` from the corner a rounded corner covers.
#[inline]
fn corner_cover(r: u64, i: u64, j: u64) -> u8 {
    if i >= r || j >= r { return 255; }
    // Distance of the pixel's centre from the arc's, in 1/16 px.
    let (dx, dy) = (16 * (r - i) - 8, 16 * (r - j) - 8);
    ((16 * r + 8).saturating_sub(isqrt(dx * dx + dy * dy)).min(16) * 255 / 16) as u8
}

/// The part of a window's corner that shows what is behind it.
pub fn corner_hole(r: u64, i: u64, j: u64) -> u8 { 255 - corner_cover(r, i, j) }

/// Integer square root (floor), for shadow falloff.
#[inline]
fn isqrt(n: u64) -> u64 {
    if n < 2 { return n; }
    // Newton's method; converges in a handful of steps for screen distances.
    let mut x = 1u64 << ((64 - n.leading_zeros()).div_ceil(2)); // never below the root
    let mut y = (x + n / x) / 2;
    while y < x { x = y; y = (x + n / x) / 2; }
    x
}
