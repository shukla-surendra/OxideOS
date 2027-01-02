//! The pictures behind the desktop. Most are worked out here: layers of hills
//! in front of an evening sky. The one in use is kept, so that drawing it
//! again is only a copy.

extern crate alloc;
use alloc::{string::String, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering::Relaxed};

use super::file_view::Rect;
use super::fileops;
use super::graphics::{corner_hole, Graphics};
use super::prefs::{self, Key};
use super::theme::mix;

pub struct Hills {
    sky:   [u32; 3], // top, middle, horizon
    sun:   u32,
    hills: [u32; 5], // far to near
    stars: bool,
}

pub enum Wallpaper { Hills(&'static Hills), Plain(u32, u32), Picture(usize), Own }
use Wallpaper::{Hills as H, Own, Picture, Plain};

pub const ALL: [(&str, Wallpaper); 12] = [
    ("Ember", H(&Hills { sky: [0xFF17142B, 0xFF5A2B50, 0xFFE27A45], sun: 0xFFFFDDA8, stars: false,
        hills: [0xFFA44E48, 0xFF713648, 0xFF492842, 0xFF2C1D36, 0xFF191427] })),
    ("Tide", H(&Hills { sky: [0xFF0A1A35, 0xFF1F5580, 0xFF93D0CF], sun: 0xFFF6FBE6, stars: false,
        hills: [0xFF4688A0, 0xFF2D6483, 0xFF1D4766, 0xFF14304B, 0xFF0D1E33] })),
    ("Moss", H(&Hills { sky: [0xFF0E2024, 0xFF336150, 0xFFD3D68E], sun: 0xFFFFF7CF, stars: false,
        hills: [0xFF638F64, 0xFF426F54, 0xFF2B504B, 0xFF1C3736, 0xFF112427] })),
    ("Violet", H(&Hills { sky: [0xFF120F2F, 0xFF493281, 0xFFEB97BB], sun: 0xFFFFE6EC, stars: false,
        hills: [0xFF8E5DA9, 0xFF674190, 0xFF462D70, 0xFF2D2050, 0xFF1A1434] })),
    ("Night", H(&Hills { sky: [0xFF05070F, 0xFF0D1530, 0xFF2C3D6B], sun: 0xFFC4D2F0, stars: true,
        hills: [0xFF23315A, 0xFF1A2547, 0xFF131B36, 0xFF0D1327, 0xFF080C1A] })),
    ("Graphite", Plain(0xFF30333D, 0xFF14151A)),
    ("Classic", Picture(0)),
    ("Dark", Picture(1)),
    ("Blue Pandas", Picture(2)),
    ("Dark Rabbit", Picture(3)),
    ("Light Pandas", Picture(4)),
    ("My picture", Own),
];

/// Where Photos puts the user's own: width and height, then red, green, blue and 255 for each pixel.
fn own_file() -> String { alloc::format!("{}/.config/wallpaper", fileops::own()) }

/// The last one is there only if the user chose a picture.
pub fn count() -> usize { ALL.len() - !fileops::stat(&own_file()).is_some_and(|f| !f.0) as usize }

/// There is a new picture of the user's: show it.
pub fn own_changed() {
    // The desktop may be copying the old one just now, on another core.
    OWN_CHANGED.store(true, Relaxed);
    super::settings::forget_thumbs();
    prefs::set(Key::Wallpaper, ALL.len() as i32 - 1);
}

static OWN_CHANGED: AtomicBool = AtomicBool::new(false);

/// The picture on the screen: which one, and its pixels. Only the desktop's loop changes it.
static mut SHOWN: Option<(usize, Vec<u32>)> = None;

/// The same, small and blurred: what shines through panels, as through frosted glass.
/// Not what is really behind them: that would have to be blurred again for every picture,
/// and a panel can be drawn in parts. Width, height, pixels.
static mut SOFT: (u64, u64, Vec<[i32; 3]>) = (0, 0, Vec::new());
/// Pixels of the screen for each of `SOFT`, both ways.
const COARSE: u64 = 32;

fn soften(pixels: &[u32], w: u64, h: u64) -> (u64, u64, Vec<[i32; 3]>) {
    let (sw, sh) = (w.div_ceil(COARSE) + 1, h.div_ceil(COARSE) + 1);
    let mut small: Vec<[i32; 3]> = (0..sw * sh).map(|i| {
        // The mean of 16 places in its square, or in the last ones at the edge.
        let (x, y) = ((i % sw * COARSE).min(w - COARSE.min(w)), (i / sw * COARSE).min(h - COARSE.min(h)));
        let mut sum = [0; 3];
        for n in 0..16 {
            let p = pixels[(((y + n / 4 * 8).min(h - 1)) * w + (x + n % 4 * 8).min(w - 1)) as usize];
            for (s, at) in sum.iter_mut().zip([16, 8, 0]) { *s += (p >> at & 0xFF) as i32; }
        }
        sum.map(|s| s / 16)
    }).collect();
    // Each becomes the mean of its neighbours, along and down, three times.
    for step in [1, sw as i64].repeat(3) {
        let before = small.clone();
        for (i, p) in small.iter_mut().enumerate() {
            let (at, len) = if step == 1 { (i as i64 % sw as i64, sw as i64) } else { (i as i64 / sw as i64, sh as i64) };
            let near = |d: i64| before[(i as i64 + ((at + d).clamp(0, len - 1) - at) * step) as usize];
            *p = core::array::from_fn(|c| (-2..=2).map(|d| near(d)[c]).sum::<i32>() / 5);
        }
    }
    (sw, sh, small)
}

/// Fill a rectangle with round corners with frosted glass: the blurred wallpaper, and
/// `tint` over it with `strength` of 255.
pub fn glass(g: &Graphics, r: Rect, radius: u64, tint: u32, strength: i32) {
    if r.w == 0 || r.h == 0 { return; }
    shown(g);
    let k = g.scale();
    let (sw, sh, soft) = unsafe { &*core::ptr::addr_of!(SOFT) };
    if soft.is_empty() { return g.fill_smooth_rect(r.x, r.y, r.w, r.h, radius, tint); }
    let (screen_w, screen_h) = g.get_dimensions();
    let (left, right, top, bottom) = (r.x * k, (r.x + r.w).min(screen_w) * k, r.y * k, (r.y + r.h).min(screen_h) * k);
    let (radius, tint) = (radius * k, [16, 8, 0].map(|at| (tint >> at & 0xFF) as i32));
    let mut line: Vec<u32> = alloc::vec![0; right.saturating_sub(left) as usize];
    if left >= right || top >= bottom { return; }
    super::graphics::copy((right - left) * (bottom - top), || for y in top..bottom {
        if g.row_hidden(y) { continue; }
        let (row, down) = ((y / COARSE).min(sh - 2), (y % COARSE) as i32);
        // The colour at a point of the coarse grid, between its two rows; in 1/256.
        let at = |x: u64| -> [i32; 3] {
            let i = (row * sw + x.min(sw - 1)) as usize;
            let (a, b) = (soft[i], soft[i + *sw as usize]);
            core::array::from_fn(|c| {
                let mid = a[c] * (COARSE as i32 - down) + b[c] * down;
                (mid * (255 - strength) + tint[c] * COARSE as i32 * strength) * 256 / (255 * COARSE as i32)
            })
        };
        let mut x = left;
        while x < right {
            let cell = x / COARSE;
            let (a, b) = (at(cell), at(cell + 1));
            let end = ((cell + 1) * COARSE).min(right);
            while x < end {
                let along = (x % COARSE) as i32;
                let extra = ORDER[(y as usize % 4) * 4 + x as usize % 4] as i32 * 16; // as in `blend`
                let [red, green, blue]: [u32; 3] = core::array::from_fn(|c| (a[c] + (b[c] - a[c]) * along / COARSE as i32 + extra >> 8).min(255) as u32);
                line[(x - left) as usize] = 0xFF00_0000 | red << 16 | green << 8 | blue;
                x += 1;
            }
        }
        // Rows with a part of the corners: smooth edges.
        let from_edge = (y - top).min((r.y + r.h) * k - 1 - y);
        let inset = if from_edge < radius { radius.min(line.len() as u64 / 2) } else { 0 };
        for i in 0..inset {
            let cover = 255 - corner_hole(radius, i, from_edge);
            let last = line.len() - 1 - i as usize;
            g.blend_px(left + i, y, line[i as usize], cover);
            g.blend_px(left + last as u64, y, line[last], cover);
        }
        let middle = line.len() as u64 - 2 * inset;
        g.blit_px(left + inset, y, middle, 1, middle, &line[inset as usize..]);
    });
}

fn shown(g: &Graphics) -> &'static [u32] {
    let ((w, h), k) = (g.get_dimensions(), g.scale());
    let (w, h) = (w * k, h * k);
    let want = prefs::get(Key::Wallpaper) as usize;
    // Only the GUI loop gets here.
    let shown = unsafe { &mut *core::ptr::addr_of_mut!(SHOWN) };
    if OWN_CHANGED.swap(false, Relaxed) { *shown = None; }
    match shown {
        Some((which, pixels)) if *which == want && pixels.len() as u64 == w * h => {}
        _ => {
            *shown = None; // make room first
            let pixels = render(want, w, h);
            unsafe { SOFT = soften(&pixels, w, h); }
            *shown = Some((want, pixels));
        }
    }
    shown.as_ref().map_or(&[], |s| &s.1)
}

/// Put the wallpaper back into this part of the screen.
pub fn restore(g: &Graphics, x: u64, y: u64, w: u64, h: u64) {
    let (sw, sh) = g.get_dimensions();
    if x >= sw || y >= sh { return; }
    let pixels = shown(g);
    let k = g.scale();
    let Some(from) = pixels.get(((y * sw * k + x) * k) as usize..) else { return };
    let (w, h) = (w.min(sw - x), h.min(sh - y));
    super::graphics::copy(w * h * k * k, || g.blit(x, y, w, h, sw * k, from));
}

pub fn draw(g: &Graphics) {
    let (w, h) = g.get_dimensions();
    restore(g, 0, 0, w, h);
}

/// A sine wave: `at` 65536 is one turn, the result is -4096 to 4096.
fn sine(at: u32) -> i64 {
    let half = (at & 0x7FFF) as i64;
    let p = half * (0x8000 - half) >> 14; // 0 to 16384
    // Bhaskara's approximation.
    let v = 4096 * 4 * p / (5 * 16384 - p);
    if at & 0x8000 == 0 { v } else { -v }
}

pub fn render(which: usize, w: u64, h: u64) -> Vec<u32> {
    let mut out = alloc::vec![0xFF14151A; (w * h) as usize];
    match &ALL[which.min(ALL.len() - 1)].1 {
        H(p) => hills(&mut out, w, h, p),
        &Plain(top, bottom) => for (i, px) in out.iter_mut().enumerate() {
            let (x, y) = (i as u64 % w, i as u64 / w);
            *px = blend(top, bottom, (y * 65536 / h) as u32, x, y);
        },
        &Picture(i) => if let (Some(&(pw, ph)), Some(&data)) = (crate::wallpaper::WALLPAPER_DIMS.get(i), crate::wallpaper::ALL_PIXELS.get(i)) {
            picture(&mut out, w, h, (pw as u64, ph as u64), data);
        },
        Own => match fileops::read(&own_file()).as_deref().and_then(|d| d.split_at_checked(8)) {
            Some((size, pixels)) => {
                let side = |at: usize| u32::from_le_bytes([size[at], size[at + 1], size[at + 2], size[at + 3]]) as u64;
                if side(0) <= 8192 && side(4) <= 8192 { picture(&mut out, w, h, (side(0), side(4)), pixels); }
            }
            None => return render(0, w, h),
        },
    }
    out
}

const ORDER: [u32; 16] = [0, 8, 2, 10, 12, 4, 14, 6, 3, 11, 1, 9, 15, 7, 13, 5];

/// `a` to `b` at `t` of 65536. A fine pattern hides the steps between shades.
fn blend(a: u32, b: u32, t: u32, x: u64, y: u64) -> u32 {
    let extra = ORDER[(y as usize % 4) * 4 + x as usize % 4] * 4096;
    let t = t.min(65536) as i64;
    let part = |at: u32| {
        let (a, b) = ((a >> at & 0xFF) as i64, (b >> at & 0xFF) as i64);
        ((((a << 16) + (b - a) * t + extra as i64) >> 16).clamp(0, 255) as u32) << at
    };
    0xFF00_0000 | part(16) | part(8) | part(0)
}

fn hills(out: &mut [u32], w: u64, h: u64, p: &Hills) {
    let horizon = h * 62 / 100;
    let (sun_x, sun_y, sun_r) = ((w * 70 / 100) as i64, (h * 40 / 100) as i64, (h * 5 / 100) as i64);
    let glow = (h * 45 / 100) as i64;
    for y in 0..h {
        let at = (y.min(horizon) * 65536 / horizon.max(1)) as u32;
        let (from, to, t) = if at < 36000 { (p.sky[0], p.sky[1], (at as u64 * 65536 / 36000) as u32) }
                            else { (p.sky[1], p.sky[2], ((at as u64 - 36000) * 65536 / 29536) as u32) };
        for x in 0..w {
            let mut c = blend(from, to, t, x, y);
            let (dx, dy) = (x as i64 - sun_x, y as i64 - sun_y);
            let d2 = dx * dx + dy * dy;
            if d2 < glow * glow {
                // Brighter towards the sun, which has a soft edge.
                let near = ((glow * glow - d2) * 256 / (glow * glow)) as u32; // 0 to 256
                c = blend(c, p.sun, near * near / 256 * near / 256 * 110, x, y);
                let edge = (sun_r * sun_r - d2) * 256 / (2 * sun_r).max(1) + 128;
                if edge > 0 { c = mix(c, p.sun, edge.min(235) as u32); }
            }
            out[(y * w + x) as usize] = c;
        }
    }
    if p.stars {
        let mut seed: u64 = 0xDEAD_BEEF_1234_ABCD;
        let mut next = || { seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407); seed >> 33 };
        for _ in 0..w * h / 6000 {
            let (x, y, light) = (next() % w, next() % (horizon * 9 / 10).max(1), next() % 200);
            let px = &mut out[(y * w + x) as usize];
            *px = mix(*px, 0xFFFFFFFF, 40 + light as u32);
        }
    }
    for (n, &color) in p.hills.iter().enumerate() {
        let k = n as u64;
        let base = (h * (56 + k * 9) / 100) as i64 * 16;
        let tall = (h * (9 - k) / 100) as i64;
        let near = p.hills.get(n + 1).copied().unwrap_or(mix(color, 0xFF000000, 60));
        for x in 0..w {
            let at = (x * 65536 / w) as u32;
            let start = 9973 * (k as u32 + 1) * 7;
            let wave = sine(at.wrapping_mul(1 + n as u32 / 2) / 1 + start) * 9
                     + sine(at * (2 + n as u32) + start * 3) * 5
                     + sine(at * (5 + 2 * n as u32) + start * 5) * 2;
            let top = (base + wave * tall / 4096).max(0); // in sixteenths of a pixel
            let first = top as u64 / 16;
            for y in first..h {
                let px = &mut out[(y * w + x) as usize];
                // Mist gathers at the foot of each range.
                let depth = ((y - first) * 65536 / (h * 34 / 100).max(1)).min(65536) as u32;
                let c = blend(mix(color, p.sky[2], 24), near, depth, x, y);
                *px = if y == first { mix(*px, c, 255 - (top as u32 % 16) * 15) } else { c };
            }
        }
    }
}

/// A picture, filling the screen and cut to its shape.
fn picture(out: &mut [u32], w: u64, h: u64, (pw, ph): (u64, u64), data: &[u8]) {
    if pw == 0 || ph == 0 || data.len() < (pw * ph * 4) as usize { return; }
    // How much of it is seen, in 1/256 of its pixels.
    let (vw, vh) = if pw * h > ph * w { (ph * w * 256 / h, ph * 256) } else { (pw * 256, pw * h * 256 / w) };
    let (left, top) = ((pw * 256 - vw) / 2, (ph * 256 - vh) / 2);
    let at = |x: u64, y: u64, c: usize| data[((y.min(ph - 1) * pw + x.min(pw - 1)) * 4) as usize + c] as u64;
    for y in 0..h {
        let sy = top + y * vh / h;
        for x in 0..w {
            let sx = left + x * vw / w;
            let (x0, y0, fx, fy) = (sx / 256, sy / 256, sx % 256, sy % 256);
            let part = |c: usize| {
                let above = at(x0, y0, c) * (256 - fx) + at(x0 + 1, y0, c) * fx;
                let below = at(x0, y0 + 1, c) * (256 - fx) + at(x0 + 1, y0 + 1, c) * fx;
                ((above * (256 - fy) + below * fy) >> 16) as u32
            };
            out[(y * w + x) as usize] = 0xFF00_0000 | part(0) << 16 | part(1) << 8 | part(2);
        }
    }
}
