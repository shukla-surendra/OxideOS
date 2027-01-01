//! What Photos does for the desktop, without a window.

use alloc::string::String;
use alloc::vec::Vec;
use oxide_archive::files::{self, File, CREATE};

use crate::decode::{decode, Image};

pub fn first(path: &str) -> Result<Image, String> {
    let data = files::read(path)?;
    Ok(decode(&data)?.swap_remove(0).0)
}

/// Width, height and pixels, as the desktop reads icons: multiplied by their opacity.
pub fn small(from: &str, to: &str, side: usize) -> Result<(), String> {
    let mut image = first(from)?;
    while image.w.max(image.h) >= side * 2 { image = image.half(); }
    let longest = image.w.max(image.h);
    if longest > side { image = image.sized((image.w * side / longest).max(1), (image.h * side / longest).max(1)); }
    let mut out = Vec::with_capacity(8 + image.pixels.len() * 4);
    for n in [image.w, image.h] { out.extend_from_slice(&(n as u32).to_le_bytes()); }
    for p in image.pixels {
        let a = p >> 24;
        let part = |at: u32| ((p >> at & 0xFF) * a + 127) / 255 << at;
        out.extend_from_slice(&(a << 24 | part(16) | part(8) | part(0)).to_le_bytes());
    }
    File::open(to, CREATE)?.write(&out)
}

/// What the desktop wrote down of the screen to a PNG file.
pub fn png(from: &str, to: &str) -> Result<(), String> {
    let raw = files::read(from)?;
    let _ = oxide_rt::unlink(from);
    let (size, pixels) = raw.split_at_checked(8).ok_or("nothing there")?;
    let side = |at: usize| u32::from_le_bytes([size[at], size[at + 1], size[at + 2], size[at + 3]]) as usize;
    let (w, h) = (side(0), side(4));
    if w == 0 || h == 0 || w > 16384 || h > 16384 || pixels.len() != w * h * 4 { return Err("nothing there".into()); }

    // Each row as the difference to the one above or to the left, whichever is smaller.
    let row = w * 3;
    let mut lines = Vec::with_capacity((row + 1) * h);
    let mut above = alloc::vec![0u8; row];
    for line in pixels.chunks_exact(w * 4) {
        let now: Vec<u8> = line.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0]]).collect();
        let size = |d: u8| (d as i8).unsigned_abs() as usize;
        let up = |i: usize| now[i].wrapping_sub(above[i]);
        let left = |i: usize| now[i].wrapping_sub(if i >= 3 { now[i - 3] } else { 0 });
        if (0..row).map(|i| size(up(i))).sum::<usize>() <= (0..row).map(|i| size(left(i))).sum() {
            lines.push(2);
            lines.extend((0..row).map(up));
        } else {
            lines.push(1);
            lines.extend((0..row).map(left));
        }
        above = now;
    }
    let packed = miniz_oxide::deflate::compress_to_vec_zlib(&lines, 3);

    let mut out = Vec::from(*b"\x89PNG\r\n\x1a\n");
    let mut block = |name: &[u8; 4], data: &[u8]| {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(name);
        out.extend_from_slice(data);
        let sum = crc(&out[start..]);
        out.extend_from_slice(&sum.to_be_bytes());
    };
    let mut head = Vec::new();
    for n in [w, h] { head.extend_from_slice(&(n as u32).to_be_bytes()); }
    head.extend_from_slice(&[8, 2, 0, 0, 0]);
    block(b"IHDR", &head);
    block(b"IDAT", &packed);
    block(b"IEND", b"");
    File::open(to, CREATE)?.write(&out)
}

fn crc(data: &[u8]) -> u32 {
    let table: [u32; 256] = core::array::from_fn(|i| (0..8).fold(i as u32, |c, _| if c & 1 != 0 { c >> 1 ^ 0xEDB8_8320 } else { c >> 1 }));
    !data.iter().fold(!0u32, |c, &b| c >> 8 ^ table[((c ^ b as u32) & 0xFF) as usize])
}

/// Cut to the shape of the screen and no larger, where the desktop looks for it.
pub fn wallpaper(image: &Image, (w, h): (usize, usize)) -> Result<(), String> {
    let (cw, ch) = if image.w * h > image.h * w { (image.h * w / h, image.h) } else { (image.w, image.w * h / w) };
    let (left, top, cw, ch) = ((image.w - cw) / 2, (image.h - ch) / 2, cw.max(1), ch.max(1));
    let mut part = Image { w: cw, h: ch, pixels: (0..ch).flat_map(|y| &image.pixels[(top + y) * image.w + left..][..cw]).copied().collect() };
    while part.w >= w * 2 { part = part.half(); }
    if part.w > w { part = part.sized(w, h); }
    let mut out = Vec::with_capacity(8 + part.pixels.len() * 4);
    for n in [part.w, part.h] { out.extend_from_slice(&(n as u32).to_le_bytes()); }
    for p in part.pixels { out.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, p as u8, 255]); }
    let mut home = [0u8; 256];
    let n = oxide_rt::getenv_bytes("HOME", &mut home).max(0) as usize;
    let dir = alloc::format!("{}/.config", core::str::from_utf8(&home[..n.min(256)]).unwrap_or("").trim_end_matches('/'));
    files::make_dirs(&dir)?;
    File::open(&alloc::format!("{dir}/wallpaper"), CREATE)?.write(&out)?;
    if oxide_rt::gui_control(0, oxide_rt::GuiControl::Wallpaper) < 0 { return Err("not allowed".into()); }
    Ok(())
}
