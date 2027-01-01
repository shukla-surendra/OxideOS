//! Picture files to pixels.

use alloc::vec;
use alloc::vec::Vec;
use zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions};

/// More than this many pixels would take too much memory.
const MOST: usize = 64 << 20;

/// Pixels are 0xAARRGGBB, not multiplied by their opacity.
pub struct Image { pub w: usize, pub h: usize, pub pixels: Vec<u32> }

/// What moves has several pictures, each with the time it stays, in milliseconds.
pub type Frames = Vec<(Image, u32)>;

pub fn rgb(r: u8, g: u8, b: u8, a: u8) -> u32 { (a as u32) << 24 | (r as u32) << 16 | (g as u32) << 8 | b as u32 }

/// By what is in the file: names are wrong at times.
pub fn decode(data: &[u8]) -> Result<Frames, &'static str> {
    let one = |i: Option<Image>| i.map(|i| vec![(i, 0)]).ok_or("The file is damaged");
    match data {
        [0x89, b'P', b'N', b'G', ..] => one(png(data)),
        [0xFF, 0xD8, ..] => one(jpeg(data)),
        [b'G', b'I', b'F', b'8', ..] => gif(data).filter(|f| !f.is_empty()).ok_or("The file is damaged"),
        [b'B', b'M', ..] => one(bmp(data)),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Err("WebP pictures need Firefox"),
        _ => Err("This is not a picture that Photos knows"),
    }
}

fn options() -> DecoderOptions { DecoderOptions::default().set_max_width(32768).set_max_height(32768) }

/// Samples of one to four parts to pixels.
fn pixels(raw: &[u8], parts: usize, w: usize, h: usize) -> Option<Image> {
    if raw.len() < w * h * parts { return None; }
    let pixels = raw.chunks_exact(parts).take(w * h).map(|p| match *p {
        [v] => rgb(v, v, v, 255),
        [v, a] => rgb(v, v, v, a),
        [r, g, b] => rgb(r, g, b, 255),
        [r, g, b, a, ..] => rgb(r, g, b, a),
        _ => 0,
    }).collect();
    Some(Image { w, h, pixels })
}

fn png(data: &[u8]) -> Option<Image> {
    let mut d = zune_png::PngDecoder::new_with_options(ZCursor::new(data), options().png_set_strip_to_8bit(true));
    d.decode_headers().ok()?;
    let (w, h) = d.dimensions()?;
    if w.checked_mul(h)? > MOST { return None; }
    let raw = d.decode_raw().ok()?;
    let parts = d.colorspace()?.num_components();
    pixels(&raw, parts, w, h)
}

fn jpeg(data: &[u8]) -> Option<Image> {
    let mut d = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(data), options().jpeg_set_out_colorspace(ColorSpace::RGB));
    d.decode_headers().ok()?;
    let (w, h) = d.dimensions()?;
    if w.checked_mul(h)? > MOST { return None; }
    let raw = d.decode().ok()?;
    let parts = d.output_colorspace()?.num_components();
    let turn = d.exif().and_then(|e| held(e)).unwrap_or(1);
    let image = pixels(&raw, parts, w, h)?;
    drop(raw);
    Some(match turn {
        2 => image.mirrored(),
        3 => image.turned().turned(),
        4 => image.turned().turned().mirrored(),
        5 => image.turned().mirrored(),
        6 => image.turned(),
        7 => image.turned().turned().turned().mirrored(),
        8 => image.turned().turned().turned(),
        _ => image,
    })
}

/// How the camera was held: a number from 1 to 8 in the first table of the Exif data.
fn held(exif: &[u8]) -> Option<u16> {
    let exif = exif.strip_prefix(b"Exif\0\0").unwrap_or(exif);
    let little = exif.starts_with(b"II");
    let two = |at: usize| { let b = exif.get(at..at + 2)?.try_into().ok()?; Some(if little { u16::from_le_bytes(b) } else { u16::from_be_bytes(b) }) };
    let four = |at: usize| { let b = exif.get(at..at + 4)?.try_into().ok()?; Some(if little { u32::from_le_bytes(b) } else { u32::from_be_bytes(b) }) };
    let table = four(4)? as usize;
    if table > exif.len() { return None; }
    (0..two(table)? as usize).map(|i| table + 2 + i * 12).find(|&at| two(at) == Some(0x0112)).and_then(|at| two(at + 8))
}

fn bmp(d: &[u8]) -> Option<Image> {
    let two = |at: usize| Some(u16::from_le_bytes(d.get(at..at + 2)?.try_into().ok()?));
    let four = |at: usize| Some(i32::from_le_bytes(d.get(at..at + 4)?.try_into().ok()?));
    let (start, head, w, h, bits, packed) = (four(10)? as usize, four(14)? as usize, four(18)?, four(22)?, two(28)? as usize, four(30)?);
    let (upright, w, h) = (h < 0, usize::try_from(w).ok()?, h.unsigned_abs() as usize);
    // 3: the usual order of the colours, said explicitly.
    if w == 0 || h == 0 || w > 32768 || h > 32768 || w * h > MOST || !(packed == 0 || packed == 3 && bits == 32) || !matches!(bits, 1 | 4 | 8 | 24 | 32) { return None; }
    let row = (w * bits).div_ceil(32) * 4;
    let colors = d.get(14usize.checked_add(head)?..)?;
    let mut pixels = vec![0; w * h];
    for (y, line) in pixels.chunks_exact_mut(w).enumerate() {
        let from = start.checked_add((if upright { y } else { h - 1 - y }) * row)?;
        let src = d.get(from..from.checked_add(row)?)?;
        for (x, p) in line.iter_mut().enumerate() {
            let c = match bits {
                24 | 32 => &src[x * bits / 8..],
                _ => colors.get((src[x * bits / 8] as usize >> (8 - bits - x * bits % 8) & ((1 << bits) - 1)) * 4..)?,
            };
            *p = rgb(*c.get(2)?, *c.get(1)?, *c.first()?, 255);
        }
    }
    Some(Image { w, h, pixels })
}

/// All the pictures of a GIF file, each complete. What is there of a damaged one.
fn gif(d: &[u8]) -> Option<Frames> {
    let two = |at: usize| Some(u16::from_le_bytes(d.get(at..at + 2)?.try_into().ok()?) as usize);
    let (w, h) = (two(6)?, two(8)?);
    if w == 0 || h == 0 || w * h > MOST { return None; }
    let table = |flags: u8| if flags & 0x80 != 0 { 3 << ((flags & 7) + 1) } else { 0usize };
    let common = d.get(13..13 + table(*d.get(10)?))?;
    let mut at = 13 + common.len();
    let mut canvas = vec![0u32; w * h];
    let (mut frames, mut total) = (Frames::new(), 0);
    let (mut delay, mut clear, mut after) = (0, None, 0);
    // The parts of a block, each with its length in front.
    let parts = |mut at: usize| {
        let mut all = Vec::new();
        loop {
            let len = *d.get(at)? as usize;
            at += 1;
            if len == 0 { return Some((all, at)); }
            all.extend_from_slice(d.get(at..at + len)?);
            at += len;
        }
    };
    while let Some(&kind) = d.get(at) {
        match kind {
            0x21 => {
                let Some((data, next)) = parts(at + 2) else { break };
                if let (Some(0xF9), [flags, lo, hi, index, ..]) = (d.get(at + 1), &data[..]) {
                    delay = u16::from_le_bytes([*lo, *hi]) as u32 * 10;
                    clear = (flags & 1 != 0).then_some(*index);
                    after = flags >> 2 & 7;
                }
                at = next;
            }
            0x2C => {
                let (Some(x0), Some(y0), Some(fw), Some(fh), Some(&flags)) = (two(at + 1), two(at + 3), two(at + 5), two(at + 7), d.get(at + 9)) else { break };
                let Some(own) = d.get(at + 10..at + 10 + table(flags)) else { break };
                let colors = if own.is_empty() { common } else { own };
                at += 10 + own.len();
                let Some(&bits) = d.get(at) else { break };
                if !(1..=11).contains(&bits) { break; }
                let Some((data, next)) = parts(at + 1) else { break };
                at = next;
                let mut out = vec![0u8; fw * fh];
                let mut decoder = weezl::decode::Decoder::new(weezl::BitOrder::Lsb, bits);
                let (mut read, mut done) = (0, 0);
                // It stops in between, for one at each start of a new table.
                while done < out.len() {
                    let r = decoder.decode_bytes(&data[read..], &mut out[done..]);
                    (read, done) = (read + r.consumed_in, done + r.consumed_out);
                    if r.status.is_err() || r.consumed_in + r.consumed_out == 0 { break; }
                }
                let before = if after == 3 { Some(canvas.clone()) } else { None };
                for (i, &c) in out[..done].iter().enumerate() {
                    let (x, mut y) = (i % fw, i / fw);
                    if flags & 0x40 != 0 { y = woven(y, fh); }
                    if Some(c) == clear || x0 + x >= w || y0 + y >= h { continue; }
                    if let Some(&[r, g, b]) = colors.get(c as usize * 3..c as usize * 3 + 3) { canvas[(y0 + y) * w + x0 + x] = rgb(r, g, b, 255); }
                }
                total += w * h;
                frames.push((Image { w, h, pixels: canvas.clone() }, if delay < 20 { 100 } else { delay }));
                if total > MOST / 2 { break; }
                match (after, before) {
                    (2, _) => for y in y0..(y0 + fh).min(h) { for x in x0..(x0 + fw).min(w) { canvas[y * w + x] = 0; } },
                    (3, Some(b)) => canvas = b,
                    _ => {}
                }
                (clear, after) = (None, 0);
            }
            _ => break,
        }
    }
    Some(frames)
}

/// Where the `n`th row goes that came, if first every eighth came, and then those between.
fn woven(mut n: usize, h: usize) -> usize {
    for (first, step) in [(0, 8), (4, 8), (2, 4), (1, 2)] {
        let rows = h.saturating_sub(first).div_ceil(step);
        if n < rows { return first + n * step; }
        n -= rows;
    }
    0
}

impl Image {
    /// A quarter to the right.
    pub fn turned(&self) -> Image {
        let (w, h) = (self.h, self.w);
        let pixels = (0..w * h).map(|i| self.pixels[(self.h - 1 - i % w) * self.w + i / w]).collect();
        Image { w, h, pixels }
    }

    fn mirrored(mut self) -> Image {
        for row in self.pixels.chunks_exact_mut(self.w) { row.reverse(); }
        self
    }

    /// Half as large, each pixel the mean of four.
    pub fn half(&self) -> Image {
        let (w, h) = (self.w.div_ceil(2), self.h.div_ceil(2));
        let mut pixels = Vec::with_capacity(w * h);
        for y in 0..h {
            let (a, b) = (y * 2 * self.w, (y * 2 + 1).min(self.h - 1) * self.w);
            for x in 0..w {
                let (l, r) = (x * 2, (x * 2 + 1).min(self.w - 1));
                pixels.push(mean([self.pixels[a + l], self.pixels[a + r], self.pixels[b + l], self.pixels[b + r]]));
            }
        }
        Image { w, h, pixels }
    }

    /// At another size, smoothly. Halve it first if it gets less than half as large.
    pub fn sized(&self, w: usize, h: usize) -> Image {
        let mut pixels = Vec::with_capacity(w * h);
        for y in 0..h {
            let fy = place(y, self.h, h);
            for x in 0..w { pixels.push(self.between(place(x, self.w, w), fy)); }
        }
        Image { w, h, pixels }
    }

    /// The colour at a point, in 1/256 of a pixel, from the four pixels around it.
    pub fn between(&self, x: usize, y: usize) -> u32 {
        let (x0, y0, fx, fy) = (x >> 8, y >> 8, (x & 255) as u32, (y & 255) as u32);
        let (x1, row0, row1) = ((x0 + 1).min(self.w - 1), y0 * self.w, (y0 + 1).min(self.h - 1) * self.w);
        let p = &self.pixels;
        mix(mix(p[row0 + x0], p[row0 + x1], fx), mix(p[row1 + x0], p[row1 + x1], fx), fy)
    }
}

/// Where the middle of pixel `i` of `to` is among `from`, in 1/256.
pub fn place(i: usize, from: usize, to: usize) -> usize { (((2 * i + 1) * from * 128 / to).saturating_sub(128)).min((from - 1) << 8) }

/// `b` over `a`, `t` of 256 parts.
pub fn mix(a: u32, b: u32, t: u32) -> u32 {
    let low = ((a & 0xFF_00FF) * (256 - t) + (b & 0xFF_00FF) * t) >> 8 & 0xFF_00FF;
    let high = ((a >> 8 & 0xFF_00FF) * (256 - t) + (b >> 8 & 0xFF_00FF) * t) & 0xFF00_FF00;
    low | high
}

fn mean(p: [u32; 4]) -> u32 {
    let sum = |shift: u32| p.iter().map(|p| p >> shift & 0xFF_00FF).sum::<u32>();
    (sum(0) + 0x2_0002) >> 2 & 0xFF_00FF | ((sum(8) + 0x2_0002) >> 2 & 0xFF_00FF) << 8
}
