//! Rectangles, and laying pictures over each other.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect { pub x: i32, pub y: i32, pub w: i32, pub h: i32 }

impl Rect {
    pub const EMPTY: Self = Self { x: 0, y: 0, w: 0, h: 0 };
    /// Larger than any window, and small enough to move about.
    pub const ALL: Self = Self { x: -(1 << 28), y: -(1 << 28), w: 1 << 29, h: 1 << 29 };

    pub fn new(x: i32, y: i32, w: i32, h: i32) -> Self { Self { x, y, w, h } }
    pub fn is_empty(self) -> bool { self.w <= 0 || self.h <= 0 }
    pub fn right(self) -> i32 { self.x.saturating_add(self.w) }
    pub fn bottom(self) -> i32 { self.y.saturating_add(self.h) }
    pub fn contains(self, x: i32, y: i32) -> bool { x >= self.x && x < self.right() && y >= self.y && y < self.bottom() }

    pub fn moved(self, x: i32, y: i32) -> Self {
        Self { x: self.x.saturating_add(x), y: self.y.saturating_add(y), ..self }
    }

    pub fn times(self, k: i32) -> Self {
        Self { x: self.x.saturating_mul(k), y: self.y.saturating_mul(k), w: self.w.saturating_mul(k), h: self.h.saturating_mul(k) }
    }

    pub fn intersect(self, o: Self) -> Self {
        let (x, y) = (self.x.max(o.x), self.y.max(o.y));
        let r = Self { x, y, w: self.right().min(o.right()).saturating_sub(x), h: self.bottom().min(o.bottom()).saturating_sub(y) };
        if self.is_empty() || o.is_empty() || r.is_empty() { Self::EMPTY } else { r }
    }

    /// The smallest one around both.
    pub fn union(self, o: Self) -> Self {
        if self.is_empty() { return o; }
        if o.is_empty() { return self; }
        let (x, y) = (self.x.min(o.x), self.y.min(o.y));
        Self { x, y, w: self.right().max(o.right()).saturating_sub(x), h: self.bottom().max(o.bottom()).saturating_sub(y) }
    }
}

/// `w` pixels in each of `h` rows; colours are multiplied by their alpha.
#[derive(Clone, Copy)]
pub struct Image<'a> { pub pixels: &'a [u32], pub w: i32, pub h: i32, pub opaque: bool }

/// `top` over `below`.
fn over(top: u32, below: u32) -> u32 {
    let rest = 255 - (top >> 24);
    // Two channels at a time; +128 and the second shift divide by 255, rounded.
    let scale = |pair: u32| {
        let p = pair * rest + 0x0080_0080;
        ((p + ((p >> 8) & 0x00FF_00FF)) >> 8) & 0x00FF_00FF
    };
    let (low, high) = (scale(below & 0x00FF_00FF), scale(below >> 8 & 0x00FF_00FF) << 8);
    // Badly multiplied colours must not run over into the next channel.
    let add = |a: u32, b: u32, shift: u32| ((a >> shift & 255) + (b >> shift & 255)).min(255) << shift;
    let below = low | high;
    add(top, below, 0) | add(top, below, 8) | add(top, below, 16) | add(top, below, 24)
}

/// Lay `image` over `canvas` (rows of `stride`), stretched to `place`, but only
/// inside `clip`. `source` is the part of the image to show, in 1/256 pixel.
pub fn draw(canvas: &mut [u32], stride: i32, clip: Rect, image: Image, place: Rect, source: Option<[i32; 4]>) {
    if stride <= 0 || image.w <= 0 || image.h <= 0 { return; }
    let area = clip.intersect(place).intersect(Rect::new(0, 0, stride, canvas.len() as i32 / stride));
    if area.is_empty() { return; }
    let [sx, sy, sw, sh] = source.unwrap_or([0, 0, image.w.saturating_mul(256), image.h.saturating_mul(256)]).map(i64::from);
    let plain = [sx, sy, sw, sh] == [0, 0, place.w as i64 * 256, place.h as i64 * 256]
        && place.w == image.w && place.h == image.h;
    // The image's pixel nearest to the middle of a pixel of the canvas.
    let pick = |at: i32, from: i64, len: i64, places: i32, max: i32| {
        ((from + (2 * at as i64 + 1) * len / (2 * places as i64)) >> 8).clamp(0, max as i64 - 1) as usize
    };
    for y in area.y..area.bottom() {
        let row = if plain { (y - place.y) as usize } else { pick(y - place.y, sy, sh, place.h, image.h) } * image.w as usize;
        let start = y as usize * stride as usize;
        let to = &mut canvas[start + area.x as usize..start + area.right() as usize];
        if plain {
            let from = &image.pixels[row + (area.x - place.x) as usize..][..to.len()];
            if image.opaque { to.copy_from_slice(from); continue; }
            for (t, &f) in to.iter_mut().zip(from) {
                match f >> 24 { 255 => *t = f, 0 if f == 0 => {} _ => *t = over(f, *t) }
            }
        } else {
            for (i, t) in to.iter_mut().enumerate() {
                let f = image.pixels[row + pick(area.x + i as i32 - place.x, sx, sw, place.w, image.w)];
                *t = if image.opaque { f } else { over(f, *t) };
            }
        }
    }
}
