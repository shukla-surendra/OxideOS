// src/gui/graphics.rs
extern crate alloc;

use limine::framebuffer::Framebuffer;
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

pub struct Graphics {
    framebuffer_addr: *mut u8,
    /// Back buffer in plain RAM — all drawing targets this.
    /// Layout: row-major, stride = width (no padding), size = width * height u32s.
    back_buffer: *mut u32,
    width: u64,
    height: u64,
    /// Framebuffer pitch in bytes (may include row padding).
    pitch: u64,
    /// Drawing stops at these edges: left, top, right, bottom.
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

// Safety: single-threaded kernel; no concurrent access.
unsafe impl Send for Graphics {}
unsafe impl Sync for Graphics {}

impl Graphics {
    #[inline(always)]
    fn pitch_pixels(&self) -> usize {
        (self.pitch / 4) as usize
    }

    /// Offset into the **back buffer** for pixel (x, y).
    #[inline(always)]
    fn pixel_offset(&self, x: u64, y: u64) -> usize {
        y as usize * self.width as usize + x as usize
    }

    pub fn new(framebuffer: Framebuffer) -> Self {
        unsafe {
            SERIAL_PORT.write_str("GUI: Initializing graphics system\n");
            SERIAL_PORT.write_str("  Resolution: ");
            SERIAL_PORT.write_decimal(framebuffer.width() as u32);
            SERIAL_PORT.write_str("x");
            SERIAL_PORT.write_decimal(framebuffer.height() as u32);
            SERIAL_PORT.write_str(" BPP: ");
            SERIAL_PORT.write_decimal(framebuffer.bpp() as u32);
            SERIAL_PORT.write_str("\n");
        }

        let width  = framebuffer.width();
        let height = framebuffer.height();
        let buf_size = (width * height) as usize;

        // Allocate back buffer in heap RAM and leak it (kernel lives forever).
        let mut back_vec: alloc::vec::Vec<u32> = alloc::vec![0u32; buf_size];
        let back_ptr = back_vec.as_mut_ptr();
        core::mem::forget(back_vec);

        let fb_addr = framebuffer.addr();
        let fb_pitch = framebuffer.pitch();

        // Publish for the panic handler.
        unsafe {
            PANIC_FB = Some(PanicFb {
                addr:   fb_addr as *mut u32,
                width,
                height,
                pitch:  fb_pitch,
            });
        }

        Self {
            framebuffer_addr: fb_addr,
            back_buffer: back_ptr,
            width,
            height,
            pitch: fb_pitch,
            clip: core::cell::Cell::new([0, 0, width, height]),
        }
    }

    /// A drawing surface over an off-screen pixel buffer (row-major, stride =
    /// `width`), e.g. a userspace window's private canvas. Every drawing
    /// method works on it; `present`/`present_region` are no-ops.
    ///
    /// The caller keeps `buf` alive and unresized while the surface is used.
    pub fn offscreen(buf: &mut [u32], width: u64, height: u64) -> Self {
        let height = if width == 0 { 0 } else { height.min(buf.len() as u64 / width) };
        Self {
            framebuffer_addr: core::ptr::null_mut(),
            back_buffer: buf.as_mut_ptr(),
            width,
            height,
            pitch: width * 4,
            clip: core::cell::Cell::new([0, 0, width, height]),
        }
    }

    /// Draw only inside this rectangle until `unclip`.
    pub fn clip(&self, x: u64, y: u64, w: u64, h: u64) {
        let (x, y) = (x.min(self.width), y.min(self.height));
        self.clip.set([x, y, (x + w).min(self.width), (y + h).min(self.height)]);
    }

    pub fn unclip(&self) { self.clip.set([0, 0, self.width, self.height]); }

    #[inline(always)]
    fn hidden(&self, x: u64, y: u64) -> bool {
        let [x0, y0, x1, y1] = self.clip.get();
        x < x0 || y < y0 || x >= x1 || y >= y1
    }

    /// Copy a `w`×`h` block of `src` (row stride `stride` pixels) into the
    /// back buffer at (x, y), clipped to the screen.
    pub fn blit(&self, x: u64, y: u64, w: u64, h: u64, stride: u64, src: &[u32]) {
        let [x0, y0, x1, y1] = self.clip.get();
        let (left, top) = (x.max(x0), y.max(y0));
        let (right, bottom) = ((x + w).min(x1), (y + h).min(y1));
        if left >= right || top >= bottom || w > stride { return; }
        let cols = (right - left) as usize;
        for row in top..bottom {
            let s = ((row - y) * stride + (left - x)) as usize;
            let Some(src_row) = src.get(s..s + cols) else { break };
            let d = self.pixel_offset(left, row);
            unsafe {
                core::slice::from_raw_parts_mut(self.back_buffer.add(d), cols)
                    .copy_from_slice(src_row);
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
        let w            = self.width  as usize;
        let h            = self.height as usize;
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
        let bb_w      = self.width  as usize;
        let bb_h      = self.height as usize;
        let x         = x as usize;
        let y         = y as usize;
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

    /// Draw a single pixel.
    pub fn put_pixel(&self, x: u64, y: u64, color: u32) {
        if self.hidden(x, y) { return; }
        let offset = self.pixel_offset(x, y);
        unsafe {
            *self.back_buffer.add(offset) = color;
        }
    }

    /// Read a pixel from the back buffer.
    pub fn get_pixel(&self, x: u64, y: u64) -> u32 {
        if x >= self.width || y >= self.height { return 0; }
        unsafe { *self.back_buffer.add(self.pixel_offset(x, y)) }
    }

    /// Draw a filled rectangle.
    pub fn fill_rect(&self, x: u64, y: u64, width: u64, height: u64, color: u32) {
        let [x0, y0, x1, y1] = self.clip.get();
        let (left, top) = (x.max(x0), y.max(y0));
        let (right, bottom) = (x.saturating_add(width).min(x1), y.saturating_add(height).min(y1));
        if left >= right { return; }
        for row in top..bottom {
            unsafe {
                core::slice::from_raw_parts_mut(self.back_buffer.add(self.pixel_offset(left, row)), (right - left) as usize)
                    .fill(color);
            }
        }
    }

    /// Blend opaque `color` over the existing pixel with opacity `alpha`
    /// (0 = keep background, 255 = replace). The colour's own alpha byte is
    /// ignored, so plain `0x00RRGGBB` literals work as text colours.
    #[inline]
    pub fn blend_pixel(&self, x: u64, y: u64, color: u32, alpha: u8) {
        if alpha == 0 || self.hidden(x, y) { return; }
        let off = self.pixel_offset(x, y);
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
        let r = r.min(w / 2).min(h / 2);
        self.fill_rect(x + r, y, w - 2 * r, h, color);
        self.fill_rect(x, y + r, r, h - 2 * r, color);
        self.fill_rect(x + w - r, y + r, r, h - 2 * r, color);
        for j in 0..r {
            for i in 0..r {
                let a = corner_cover(r, i, j);
                if a == 0 { continue; }
                for (px, py) in [(x + i, y + j), (x + w - 1 - i, y + j),
                                 (x + i, y + h - 1 - j), (x + w - 1 - i, y + h - 1 - j)] {
                    self.blend_pixel(px, py, color, a);
                }
            }
        }
    }

    /// The same, letting what is below shine through.
    pub fn shade_smooth_rect(&self, x: u64, y: u64, w: u64, h: u64, r: u64, color: u32, alpha: u8) {
        if w == 0 || h == 0 { return; }
        let r = r.min(w / 2).min(h / 2);
        self.shade_rect(x + r, y, w - 2 * r, h, color, alpha);
        self.shade_rect(x, y + r, r, h - 2 * r, color, alpha);
        self.shade_rect(x + w - r, y + r, r, h - 2 * r, color, alpha);
        for j in 0..r {
            for i in 0..r {
                let a = (corner_cover(r, i, j) as u32 * alpha as u32 / 255) as u8;
                for (px, py) in [(x + i, y + j), (x + w - 1 - i, y + j),
                                 (x + i, y + h - 1 - j), (x + w - 1 - i, y + h - 1 - j)] {
                    self.blend_pixel(px, py, color, a);
                }
            }
        }
    }

    /// The outline of a rounded rectangle, one pixel wide, just inside it.
    pub fn stroke_smooth_rect(&self, x: u64, y: u64, w: u64, h: u64, r: u64, color: u32, alpha: u8) {
        if w < 2 || h < 2 { return; }
        let r = r.min(w / 2).min(h / 2);
        self.shade_rect(x + r, y, w - 2 * r, 1, color, alpha);
        self.shade_rect(x + r, y + h - 1, w - 2 * r, 1, color, alpha);
        self.shade_rect(x, y + r, 1, h - 2 * r, color, alpha);
        self.shade_rect(x + w - 1, y + r, 1, h - 2 * r, color, alpha);
        for j in 0..r {
            for i in 0..r {
                let inner = if i > 0 && j > 0 { corner_cover(r - 1, i - 1, j - 1) } else { 0 };
                let a = ((corner_cover(r, i, j) - inner) as u32 * alpha as u32 / 255) as u8;
                for (px, py) in [(x + i, y + j), (x + w - 1 - i, y + j),
                                 (x + i, y + h - 1 - j), (x + w - 1 - i, y + h - 1 - j)] {
                    self.blend_pixel(px, py, color, a);
                }
            }
        }
    }

    /// Make a rectangle darker: a quarter of its brightness is left.
    pub fn darken(&self, x: u64, y: u64, w: u64, h: u64) {
        let [x0, y0, x1, y1] = self.clip.get();
        let (left, right) = (x.max(x0), (x + w).min(x1));
        if left >= right { return; }
        for row in y.max(y0)..(y + h).min(y1) {
            let line = unsafe {
                core::slice::from_raw_parts_mut(self.back_buffer.add(self.pixel_offset(left, row)), (right - left) as usize)
            };
            for p in line { *p = 0xFF00_0000 | (*p >> 2 & 0x003F_3F3F); }
        }
    }

    /// Everything drawn so far, row by row.
    pub fn pixels(&self) -> &[u32] {
        unsafe { core::slice::from_raw_parts(self.back_buffer, (self.width * self.height) as usize) }
    }

    /// Blend `color` over a rectangle at the given opacity.
    pub fn shade_rect(&self, x: u64, y: u64, w: u64, h: u64, color: u32, alpha: u8) {
        let [x0, y0, x1, y1] = self.clip.get();
        for py in y.max(y0)..(y + h).min(y1) {
            for px in x.max(x0)..(x + w).min(x1) { self.blend_pixel(px, py, color, alpha); }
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
        let r = radius as i64;
        let corner: i64 = 10;
        let (x, y, w, h) = (x as i64, y as i64, w as i64, h as i64);
        let sy = y + r / 3; // shadow rect origin, nudged down
        // Inner box the corner distance is measured from.
        let (ix0, iy0) = (x + corner, sy + corner);
        let (ix1, iy1) = (x + w - corner, sy + h - corner);
        let rr = r * r;
        let x0 = (x - r).max(0);
        let y0 = (sy - r).max(0);
        let x1 = (x + w + r).min(self.width as i64);
        let y1 = (sy + h + r).min(self.height as i64);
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
                    if cx * cx + cy * cy < (corner - 2) * (corner - 2) { px += 1; continue; }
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
                    self.blend_pixel(px as u64, py as u64, 0, a as u8);
                } else {
                    self.blend_pixel(px as u64, py as u64, 0, strength);
                }
                px += 1;
            }
        }
    }

    /// Put a pixel with bounds checking (accepts signed coords).
    pub fn put_pixel_safe(&self, x: i64, y: i64, color: u32) {
        if x >= 0 && y >= 0 && x < self.width as i64 && y < self.height as i64 {
            self.put_pixel(x as u64, y as u64, color);
        }
    }

    // ── Dimensions ─────────────────────────────────────────────────────────────

    pub fn get_dimensions(&self) -> (u64, u64) {
        (self.width, self.height)
    }

    // ── Cursor helpers ─────────────────────────────────────────────────────────

    /// Draw a modern arrow cursor at (x, y) into the back buffer.
    pub fn draw_cursor(&self, x: i64, y: i64, color: u32) {
        let cursor_data = [
            ".          ",
            ".X.        ",
            ".XX.       ",
            ".XXX.      ",
            ".XXXX.     ",
            ".XXXXX.    ",
            ".XXXXXX.   ",
            ".XXXXXXX.  ",
            ".XXXXXXXX. ",
            ".XXXXXXXXX.",
            ".XXXXX.....",
            ".XX.XX.    ",
            ".X. .XX.   ",
            "..  .XX.   ",
            "     .XX.  ",
            "     .XX.  ",
            "      ..   ",
        ];

        for (row, line) in cursor_data.iter().enumerate() {
            for (col, ch) in line.chars().enumerate() {
                let px = x + col as i64;
                let py = y + row as i64;
                match ch {
                    'X' => self.put_pixel_safe(px, py, color),
                    '.' => self.put_pixel_safe(px, py, 0xFF000000),
                    _   => {}
                }
            }
        }
    }

    /// Save the 11×19 pixel area under the cursor from the back buffer.
    pub fn save_cursor_area(&self, x: i64, y: i64) -> [[u32; 11]; 19] {
        let mut saved = [[0u32; 11]; 19];
        for dy in 0..19i64 {
            for dx in 0..11i64 {
                let px = x + dx;
                let py = y + dy;
                if px >= 0 && py >= 0 && px < self.width as i64 && py < self.height as i64 {
                    let offset = self.pixel_offset(px as u64, py as u64);
                    unsafe {
                        saved[dy as usize][dx as usize] = *self.back_buffer.add(offset);
                    }
                }
            }
        }
        saved
    }

    /// Restore a previously saved 11×19 pixel area into the back buffer.
    pub fn restore_cursor_area(&self, x: i64, y: i64, saved: &[[u32; 11]; 19]) {
        for dy in 0..19i64 {
            for dx in 0..11i64 {
                let px = x + dx;
                let py = y + dy;
                if px >= 0 && py >= 0 && px < self.width as i64 && py < self.height as i64 {
                    self.put_pixel(px as u64, py as u64, saved[dy as usize][dx as usize]);
                }
            }
        }
    }

    // ── Gradient & background helpers ──────────────────────────────────────────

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
