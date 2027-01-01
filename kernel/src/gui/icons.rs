//! Icons, drawn from simple shapes at whatever size is asked for. Each one is
//! worked out once and kept.

extern crate alloc;
use alloc::vec::Vec;

use super::fonts;
use super::graphics::Graphics;
use super::theme::mix;

/// Icons with a coloured tile, for apps.
#[derive(Clone, Copy, PartialEq)]
pub enum Icon { Files, Browser, Terminal, Notepad, Settings, Monitor, Calculator, Shell, Edit, Program, Launcher, Photos,
    /// Of an installed program: its number in `set_pictures`, or none but the name.
    Picture(usize), Letter(&'static str) }

/// An icon that came with a program: pixels multiplied by their opacity.
pub struct Picture { w: usize, h: usize, pixels: Vec<u32> }

impl Picture {
    /// From width, height and pixels, as `pkg` writes them.
    pub fn new(data: &[u8]) -> Option<Self> {
        let mut words = data.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes(*c));
        let (w, h) = (words.next()? as usize, words.next()? as usize);
        let pixels: Vec<u32> = words.collect();
        (w > 0 && h > 0 && w <= 512 && h <= 512 && pixels.len() == w * h).then_some(Self { w, h, pixels })
    }

    /// At another size: each pixel the mean of those it stands for.
    fn sized(&self, size: usize) -> Vec<u32> {
        let range = |i: usize, len: usize| { let from = i * len / size; from..((i + 1) * len / size).clamp(from + 1, len.max(from + 1)) };
        let mut out = Vec::with_capacity(size * size);
        for y in 0..size {
            for x in 0..size {
                let (mut sum, mut n) = ([0u32; 4], 0);
                for sy in range(y, self.h) {
                    for sx in range(x, self.w) {
                        let p = self.pixels.get(sy * self.w + sx).copied().unwrap_or(0);
                        for (i, s) in sum.iter_mut().enumerate() { *s += p >> (8 * i) & 0xFF; }
                        n += 1;
                    }
                }
                out.push((0..4).fold(0, |c, i| c | (sum[i] / n) << (8 * i)));
            }
        }
        out
    }
}

impl Picture {
    /// As large as it fits into the middle of `area`, but not larger than it is.
    pub fn draw_in(&self, g: &Graphics, area: super::file_view::Rect) {
        let k = g.scale() as usize;
        let (aw, ah) = (area.w as usize * k, area.h as usize * k);
        let (mut w, mut h) = if self.w * ah > self.h * aw { (aw, self.h * aw / self.w) } else { (self.w * ah / self.h, ah) };
        if w > self.w * k { (w, h) = (self.w * k, self.h * k); }
        let (w, h) = (w.max(1), h.max(1));
        let (left, top) = (area.x as usize * k + (aw - w) / 2, area.y as usize * k + (ah - h) / 2);
        let range = |i: usize, len: usize, size: usize| { let from = i * len / size; from..((i + 1) * len / size).clamp(from + 1, len.max(from + 1)) };
        for y in 0..h {
            for x in 0..w {
                let (mut sum, mut n) = ([0u32; 4], 0);
                for sy in range(y, self.h, h) {
                    for p in &self.pixels[sy * self.w..][range(x, self.w, w)] {
                        for (i, s) in sum.iter_mut().enumerate() { *s += p >> (8 * i) & 0xFF; }
                        n += 1;
                    }
                }
                let [b, gr, r, a] = sum.map(|s| s / n);
                if a == 0 { continue; }
                let part = |v: u32| (v * 255 / a).min(255); // `blend_px` multiplies by the opacity again
                g.blend_px((left + x) as u64, (top + y) as u64, part(r) << 16 | part(gr) << 8 | part(b), a as u8);
            }
        }
    }
}

static mut PICTURES: Vec<Picture> = Vec::new();

pub fn set_pictures(pictures: Vec<Picture>) {
    // Only the GUI loop gets here.
    unsafe { PICTURES = pictures; DRAWN = Vec::new(); }
}

/// Signs in one colour.
#[derive(Clone, Copy, PartialEq)]
pub enum Sign {
    Logo, Globe, Sun, Power, Windows, Drop, Dock, Clock, Apps, Disk, Chip, Info,
    Right, Left, Check, Close, Minimize, Maximize, Restore, Keyboard, Picture, Pulse, Speaker, Silent, Search, Lock, Leave, People,
    Plus, Turn, Whole, Camera,
}

/// By number, for programs: see `GuiDraw::Sign` in oxide-rt.
pub const FOR_PROGRAMS: [Sign; 10] = [Sign::Left, Sign::Right, Sign::Plus, Sign::Minimize, Sign::Turn, Sign::Whole, Sign::Picture, Sign::Close, Sign::Chip, Sign::Pulse];

/// For a volume in percent.
pub fn speaker(volume: i32) -> Sign { if volume == 0 || !crate::kernel::drivers::sound::is_present() { Sign::Silent } else { Sign::Speaker } }

/// Shapes on a grid of 96 by 96.
enum Shape {
    /// x, y, width, height, corner radius
    Box(i32, i32, i32, i32, i32),
    /// Centre, radii
    Oval(i32, i32, i32, i32),
    /// Centre, radii, how thick the line is
    Ring(i32, i32, i32, i32, i32),
    /// A ring's part above (-1) or below (1) its centre, or without a gap at the top (0)
    Arc(i32, i32, i32, i32, i32),
    /// From, to, how thick
    Line(i32, i32, i32, i32, i32),
    Poly(&'static [(i32, i32)]),
}
use Shape::*;

const SUB: i64 = 4;  // samples across a pixel
const UNIT: i64 = 64; // steps in a grid unit

impl Shape {
    fn bounds(&self) -> (i32, i32, i32, i32) {
        match *self {
            Box(x, y, w, h, _) => (x, y, x + w, y + h),
            Oval(x, y, a, b) | Ring(x, y, a, b, _) => (x - a, y - b, x + a, y + b),
            Arc(x, y, r, _, _) => (x - r, y - r, x + r, y + r),
            Line(x0, y0, x1, y1, t) => (x0.min(x1) - t, y0.min(y1) - t, x0.max(x1) + t, y0.max(y1) + t),
            Poly(p) => p.iter().fold((96, 96, 0, 0), |b, &(x, y)| (b.0.min(x), b.1.min(y), b.2.max(x), b.3.max(y))),
        }
    }

    /// Whether a point, in steps, is inside.
    fn has(&self, px: i64, py: i64) -> bool {
        let u = |v: i32| v as i64 * UNIT;
        let oval = |x: i32, y: i32, a: i32, b: i32| {
            let (dx, dy, a, b) = (px - u(x), py - u(y), u(a).max(1), u(b).max(1));
            dx * dx * b * b + dy * dy * a * a <= a * a * b * b
        };
        match *self {
            Box(x, y, w, h, r) => {
                let (x, y, w, h, r) = (u(x), u(y), u(w), u(h), u(r));
                if px < x || py < y || px >= x + w || py >= y + h { return false; }
                let dx = (x + r - px).max(px - (x + w - r)).max(0);
                let dy = (y + r - py).max(py - (y + h - r)).max(0);
                dx * dx + dy * dy <= r * r
            }
            Oval(x, y, a, b) => oval(x, y, a, b),
            Ring(x, y, a, b, t) => oval(x, y, a, b) && !oval(x, y, a - t, b - t),
            Arc(x, y, r, t, side) => oval(x, y, r, r) && !oval(x, y, r - t, r - t) && {
                let (dx, dy) = (px - u(x), py - u(y));
                if side == 0 { !(dy < 0 && dx.abs() * 10 < -dy * 7) } else { dy * side as i64 >= 0 }
            },
            Line(x0, y0, x1, y1, t) => {
                let (x0, y0, x1, y1, t) = (u(x0), u(y0), u(x1), u(y1), u(t) / 2);
                let (vx, vy, wx, wy) = (x1 - x0, y1 - y0, px - x0, py - y0);
                let len = (vx * vx + vy * vy).max(1);
                let along = (wx * vx + wy * vy).clamp(0, len);
                let (dx, dy) = (wx - vx * along / len, wy - vy * along / len);
                dx * dx + dy * dy <= t * t
            }
            Poly(p) => {
                let mut inside = false;
                for i in 0..p.len() {
                    let ((x0, y0), (x1, y1)) = (p[i], p[(i + 1) % p.len()]);
                    let (x0, y0, x1, y1) = (u(x0), u(y0), u(x1), u(y1));
                    if (y0 > py) != (y1 > py) && px < (x1 - x0) * (py - y0) / (y1 - y0) + x0 { inside = !inside; }
                }
                inside
            }
        }
    }
}

const W: u32 = 0xFFFFFFFF;
/// Drawn in the colour asked for.
const T: u32 = 0;
/// Takes away what is there.
const HOLE: u32 = 1;

type Part = (Shape, u32);

/// The colours of the tile (top, bottom) and what is on it.
fn icon_parts(icon: Icon) -> ((u32, u32), &'static [Part]) {
    match icon {
        Icon::Files => ((0xFF57A8F7, 0xFF2467CE), &[
            (Box(20, 25, 28, 20, 5), 0xFFBFDCFF), (Box(20, 32, 56, 38, 6), 0xFFDCEBFF),
            (Box(20, 40, 56, 32, 6), W)]),
        Icon::Browser => ((0xFF34C3C9, 0xFF14708F), &[
            (Ring(48, 48, 27, 27, 5), W), (Ring(48, 48, 13, 27, 5), W), (Box(23, 45, 50, 5, 0), W)]),
        Icon::Terminal => ((0xFF3E4250, 0xFF181A21), &[
            (Line(27, 34, 42, 48, 8), 0xFFFF9A62), (Line(42, 48, 27, 62, 8), 0xFFFF9A62), (Line(50, 63, 68, 63, 8), W)]),
        Icon::Notepad => ((0xFFFFC94D, 0xFFE58E1A), &[
            (Box(25, 19, 46, 58, 6), W), (Box(33, 31, 30, 5, 2), 0xFFE0A030), (Box(33, 42, 30, 5, 2), 0xFFD5D8E0),
            (Box(33, 53, 30, 5, 2), 0xFFD5D8E0), (Box(33, 64, 18, 5, 2), 0xFFD5D8E0)]),
        Icon::Settings => ((0xFF9AA0B0, 0xFF565B6B), GEAR),
        Icon::Monitor => ((0xFF55CF8F, 0xFF1C8A58), &[
            (Line(17, 50, 32, 50, 6), W), (Line(32, 50, 40, 29, 6), W), (Line(40, 29, 53, 69, 6), W),
            (Line(53, 69, 61, 50, 6), W), (Line(61, 50, 79, 50, 6), W)]),
        Icon::Calculator => ((0xFFFF9862, 0xFFD5532A), &[
            (Box(25, 20, 46, 16, 4), W), (Box(25, 43, 12, 12, 4), W), (Box(42, 43, 12, 12, 4), W), (Box(59, 43, 12, 12, 4), 0xFFFFDCC8),
            (Box(25, 62, 12, 12, 4), W), (Box(42, 62, 12, 12, 4), W), (Box(59, 62, 12, 12, 4), 0xFFFFDCC8)]),
        Icon::Shell => ((0xFF4C8F6D, 0xFF1C4635), &[
            (Line(24, 34, 38, 48, 7), W), (Line(38, 48, 24, 62, 7), W), (Line(44, 34, 58, 48, 7), 0xFF9FE0BF),
            (Line(58, 48, 44, 62, 7), 0xFF9FE0BF)]),
        Icon::Edit => ((0xFFA98BEE, 0xFF6440B8), &[
            (Line(33, 63, 62, 34, 13), W), (Poly(&[(24, 72), (28, 57), (39, 68)]), 0xFFE3D8FF), (Line(68, 28, 69, 27, 12), 0xFFE3D8FF)]),
        Icon::Program => ((0xFF6D7488, 0xFF3C4152), &[
            (Line(35, 34, 21, 48, 7), W), (Line(21, 48, 35, 62, 7), W), (Line(61, 34, 75, 48, 7), W),
            (Line(75, 48, 61, 62, 7), W), (Line(53, 30, 43, 66, 6), 0xFFBFC5D6)]),
        Icon::Photos => ((0xFFF27BA8, 0xFF8A4BC9), &[
            (Box(19, 24, 58, 48, 8), W), (Box(25, 30, 46, 36, 3), 0xFF6FB7F2), (Oval(61, 40, 5, 5), 0xFFFFD75E),
            (Poly(&[(25, 66), (25, 58), (38, 43), (50, 57), (57, 50), (71, 63), (71, 66)]), 0xFF3E8E6B)]),
        // Not drawn from shapes.
        Icon::Picture(_) | Icon::Letter(_) => ((0, 0), &[]),
        Icon::Launcher => ((0xFF4A4E5E, 0xFF2D303B), &[
            (Box(24, 24, 12, 12, 4), W), (Box(42, 24, 12, 12, 4), W), (Box(60, 24, 12, 12, 4), W),
            (Box(24, 42, 12, 12, 4), W), (Box(42, 42, 12, 12, 4), W), (Box(60, 42, 12, 12, 4), W),
            (Box(24, 60, 12, 12, 4), W), (Box(42, 60, 12, 12, 4), W), (Box(60, 60, 12, 12, 4), W)]),
    }
}

const GEAR: &[Part] = &[
    (Line(48, 21, 48, 75, 12), W), (Line(21, 48, 75, 48, 12), W), (Line(29, 29, 67, 67, 12), W), (Line(67, 29, 29, 67, 12), W),
    (Oval(48, 48, 22, 22), W), (Oval(48, 48, 10, 10), 0xFF6A7080),
];

fn sign_parts(sign: Sign) -> &'static [Part] {
    match sign {
        Sign::Logo => &[(Poly(&[(48, 4), (87, 26), (87, 70), (48, 92), (9, 70), (9, 26)]), T), (Oval(48, 48, 22, 22), HOLE), (Oval(48, 48, 10, 10), T)],
        Sign::Globe => &[(Ring(48, 48, 40, 40, 8), T), (Ring(48, 48, 19, 40, 7), T), (Box(10, 44, 76, 8, 0), T)],
        Sign::Sun => &[(Oval(48, 48, 19, 19), T), (Line(48, 8, 48, 17, 8), T), (Line(48, 79, 48, 88, 8), T), (Line(8, 48, 17, 48, 8), T),
            (Line(79, 48, 88, 48, 8), T), (Line(20, 20, 26, 26, 8), T), (Line(70, 70, 76, 76, 8), T), (Line(76, 20, 70, 26, 8), T), (Line(26, 70, 20, 76, 8), T)],
        Sign::Lock => &[(Ring(48, 38, 22, 26, 9), T), (Box(18, 42, 60, 44, 9), T), (Oval(48, 62, 7, 7), HOLE)],
        // A door, and an arrow out of it.
        Sign::Leave => &[(Box(10, 12, 44, 72, 9), T), (Box(19, 21, 35, 54, 2), HOLE), (Box(46, 30, 14, 36, 0), HOLE), (Line(36, 48, 84, 48, 9), T),
            (Line(66, 30, 84, 48, 9), T), (Line(84, 48, 66, 66, 9), T)],
        Sign::People => &[(Oval(36, 30, 16, 17), T), (Oval(36, 78, 28, 26), T), (Oval(68, 36, 12, 13), T), (Oval(72, 78, 20, 21), T), (Box(0, 82, 96, 14, 0), HOLE)],
        Sign::Power => &[(Arc(48, 52, 36, 9, 0), T), (Line(48, 12, 48, 46, 9), T)],
        Sign::Windows => &[(Box(8, 14, 50, 42, 8), T), (Box(16, 26, 34, 22, 2), HOLE), (Box(32, 36, 60, 50, 11), HOLE), (Box(38, 42, 50, 42, 8), T), (Box(46, 54, 34, 22, 2), HOLE)],
        Sign::Drop => &[(Oval(48, 60, 28, 28), T), (Poly(&[(48, 8), (73, 49), (23, 49)]), T), (Oval(40, 64, 8, 10), HOLE)],
        Sign::Dock => &[(Box(8, 14, 80, 68, 9), T), (Box(16, 22, 64, 52, 2), HOLE), (Box(26, 56, 11, 11, 3), T), (Box(42, 56, 11, 11, 3), T), (Box(58, 56, 11, 11, 3), T)],
        Sign::Clock => &[(Ring(48, 48, 40, 40, 8), T), (Line(48, 24, 48, 49, 8), T), (Line(48, 49, 64, 58, 8), T)],
        Sign::Apps => &[(Box(12, 12, 32, 32, 8), T), (Box(52, 12, 32, 32, 8), T), (Box(12, 52, 32, 32, 8), T), (Box(52, 52, 32, 32, 8), T)],
        Sign::Disk => &[(Box(8, 20, 80, 56, 10), T), (Box(18, 54, 60, 5, 0), HOLE), (Oval(70, 67, 4, 4), HOLE)],
        Sign::Chip => &[(Line(34, 10, 34, 86, 7), T), (Line(48, 10, 48, 86, 7), T), (Line(62, 10, 62, 86, 7), T), (Line(10, 34, 86, 34, 7), T),
            (Line(10, 48, 86, 48, 7), T), (Line(10, 62, 86, 62, 7), T), (Box(20, 20, 56, 56, 8), T), (Box(34, 34, 28, 28, 3), HOLE)],
        Sign::Search => &[(Ring(40, 40, 30, 30, 9), T), (Line(62, 62, 82, 82, 10), T)],
        Sign::Info => &[(Ring(48, 48, 40, 40, 8), T), (Oval(48, 29, 6, 6), T), (Line(48, 46, 48, 68, 9), T)],
        Sign::Plus => &[(Line(22, 48, 74, 48, 10), T), (Line(48, 22, 48, 74, 10), T)],
        // An open ring with the point of an arrow at its end.
        Sign::Turn => &[(Ring(48, 50, 33, 33, 9), T), (Box(50, 10, 40, 38, 0), HOLE), (Poly(&[(46, 4), (70, 22), (46, 40)]), T)],
        // Four corners.
        Sign::Whole => &[(Line(17, 17, 36, 17, 9), T), (Line(17, 17, 17, 36, 9), T), (Line(60, 17, 79, 17, 9), T), (Line(79, 17, 79, 36, 9), T),
            (Line(17, 60, 17, 79, 9), T), (Line(17, 79, 36, 79, 9), T), (Line(79, 60, 79, 79, 9), T), (Line(60, 79, 79, 79, 9), T)],
        Sign::Camera => &[(Box(8, 24, 80, 56, 10), T), (Box(32, 14, 32, 18, 6), T), (Oval(48, 52, 20, 20), HOLE), (Oval(48, 52, 11, 11), T)],
        Sign::Right => &[(Line(36, 22, 62, 48, 11), T), (Line(62, 48, 36, 74, 11), T)],
        Sign::Left => &[(Line(60, 22, 34, 48, 11), T), (Line(34, 48, 60, 74, 11), T)],
        Sign::Check => &[(Line(18, 50, 39, 71, 12), T), (Line(39, 71, 78, 27, 12), T)],
        Sign::Close => &[(Line(24, 24, 72, 72, 10), T), (Line(72, 24, 24, 72, 10), T)],
        Sign::Minimize => &[(Line(22, 50, 74, 50, 10), T)],
        Sign::Maximize => &[(Box(20, 20, 56, 56, 10), T), (Box(30, 30, 36, 36, 3), HOLE)],
        Sign::Restore => &[(Box(32, 16, 48, 48, 9), T), (Box(41, 25, 30, 30, 2), HOLE), (Box(12, 28, 56, 56, 11), HOLE), (Box(16, 32, 48, 48, 9), T), (Box(25, 41, 30, 30, 2), HOLE)],
        Sign::Keyboard => &[(Box(6, 20, 84, 56, 10), T), (Box(18, 32, 9, 9, 2), HOLE), (Box(34, 32, 9, 9, 2), HOLE), (Box(50, 32, 9, 9, 2), HOLE),
            (Box(66, 32, 12, 9, 2), HOLE), (Box(18, 54, 9, 9, 2), HOLE), (Box(34, 54, 28, 9, 2), HOLE), (Box(69, 54, 9, 9, 2), HOLE)],
        Sign::Picture => &[(Box(8, 14, 80, 68, 9), T), (Box(16, 22, 64, 52, 2), HOLE), (Oval(34, 38, 7, 7), T), (Poly(&[(18, 74), (42, 46), (56, 62), (66, 52), (78, 66), (78, 74)]), T)],
        // The rings are cut away except for what is right of the horn.
        Sign::Speaker => &[(Ring(46, 48, 42, 42, 8), T), (Ring(46, 48, 25, 25, 8), T), (Poly(&[(0, 0), (76, 0), (46, 48), (76, 96), (0, 96)]), HOLE),
            (Box(8, 34, 20, 28, 4), T), (Poly(&[(22, 36), (48, 14), (48, 82), (22, 60)]), T)],
        Sign::Silent => &[(Box(8, 34, 20, 28, 4), T), (Poly(&[(22, 36), (48, 14), (48, 82), (22, 60)]), T),
            (Line(62, 36, 86, 60, 8), T), (Line(86, 36, 62, 60, 8), T)],
        Sign::Pulse => &[(Line(6, 50, 28, 50, 8), T), (Line(28, 50, 39, 20, 8), T), (Line(39, 20, 55, 78, 8), T), (Line(55, 78, 66, 50, 8), T), (Line(66, 50, 90, 50, 8), T)],
    }
}

struct Drawn { icon: Result<Icon, (Sign, u32)>, size: u64, pixels: Vec<u32> }

/// What was worked out already.
static mut DRAWN: Vec<Drawn> = Vec::new();

/// Every pixel's colour, already multiplied by its opacity in the top byte.
fn work_out(tile: Option<(u32, u32)>, parts: &[Part], tint: u32, size: u64) -> Vec<u32> {
    let mut out = alloc::vec![0u32; (size * size) as usize];
    let s = size as i64;
    let mut lay = |shape: &Shape, color: &dyn Fn(i64) -> u32, hole: bool| {
        let b = shape.bounds();
        let edge = |v: i32, extra: i64| (v as i64 * s / 96 + extra).clamp(0, s);
        for y in edge(b.1, -1)..edge(b.3, 2) {
            for x in edge(b.0, -1)..edge(b.2, 2) {
                let at = |p: i64, k: i64| (p * SUB * 2 + 2 * k + 1) * 96 * UNIT / (s * SUB * 2);
                let mut hits = 0u32;
                for j in 0..SUB { for i in 0..SUB { hits += shape.has(at(x, i), at(y, j)) as u32; } }
                if hits == 0 { continue; }
                let a = hits * 255 / 16;
                let px = &mut out[(y * s + x) as usize];
                let c = if hole { 0 } else { color(y) | 0xFF00_0000 };
                let part = |at: u32| (((c >> at & 0xFF) * a + (*px >> at & 0xFF) * (255 - a) + 127) / 255) << at;
                *px = part(24) | part(16) | part(8) | part(0);
            }
        }
    };
    if let Some((top, bottom)) = tile {
        lay(&Box(4, 4, 88, 88, 22), &|y| mix(top, bottom, (y * 255 / s) as u32), false);
    }
    for (shape, color) in parts { lay(shape, &|_| if *color == T { tint } else { *color }, *color == HOLE); }
    out
}

fn put(g: &Graphics, x: u64, y: u64, size: u64, icon: Result<Icon, (Sign, u32)>, alpha: u32) {
    if size == 0 { return; }
    let k = g.scale();
    let (x, y, size) = (x * k, y * k, size * k);
    // Only the GUI loop draws icons.
    let drawn = unsafe { &mut *core::ptr::addr_of_mut!(DRAWN) };
    let i = drawn.iter().position(|d| d.icon == icon && d.size == size).unwrap_or_else(|| {
        if drawn.len() >= 160 { drawn.clear(); }
        let pixels = match icon {
            Ok(Icon::Picture(i)) => unsafe { &*core::ptr::addr_of!(PICTURES) }.get(i).map_or(Vec::new(), |p| p.sized(size as usize)),
            Ok(i) => { let (tile, parts) = icon_parts(i); work_out(Some(tile), parts, W, size) }
            Err((s, tint)) => work_out(None, sign_parts(s), tint, size),
        };
        drawn.push(Drawn { icon, size, pixels });
        drawn.len() - 1
    });
    for (n, &p) in drawn[i].pixels.iter().enumerate() {
        let a = p >> 24;
        if a == 0 { continue; }
        // Undo the multiplication: `blend_px` does it again.
        let part = |at: u32| ((p >> at & 0xFF) * 255 / a).min(255) << at;
        let color = if a == 255 { p } else { part(16) | part(8) | part(0) };
        g.blend_px(x + n as u64 % size, y + n as u64 / size, color, (a * alpha / 255) as u8);
    }
}

pub fn draw(g: &Graphics, x: u64, y: u64, size: u64, icon: Icon) {
    if let Icon::Letter(name) = icon { return letter(g, x, y, size, name); }
    put(g, x, y, size, Ok(icon), 255);
}

pub fn sign(g: &Graphics, x: u64, y: u64, size: u64, sign: Sign, color: u32) { put(g, x, y, size, Err((sign, color)), 255); }

/// For programs without an icon: the first letter of their name on a tile.
/// Titles are often "what is open - the program".
pub fn letter(g: &Graphics, x: u64, y: u64, size: u64, title: &str) {
    const COLORS: [u32; 6] = [0xFFD9622F, 0xFF3F7FD6, 0xFF2F9A78, 0xFF8A5CCB, 0xFFC94F7C, 0xFFB88A1E];
    let title = title.rsplit(" - ").next().unwrap_or(title);
    let title = title.rsplit(" \u{2014} ").next().unwrap_or(title);
    let c = title.chars().find(|c| c.is_ascii_alphanumeric()).unwrap_or('?').to_ascii_uppercase();
    let color = COLORS[title.bytes().map(|b| b as usize).sum::<usize>() % COLORS.len()];
    let pad = size / 24;
    g.fill_smooth_rect(x + pad, y + pad, size - 2 * pad, size - 2 * pad, size * 22 / 96, color);
    let mut buf = [0u8; 4];
    let s = c.encode_utf8(&mut buf);
    if size >= 32 { fonts::draw_string_large(g, x + size.saturating_sub(fonts::large_width(s)) / 2, y + (size - 32) / 2, s, W, 32, true); }
    else { fonts::draw_string_bold(g, x + size.saturating_sub(fonts::bold_width(s)) / 2, y + size.saturating_sub(16) / 2, s, W); }
}
