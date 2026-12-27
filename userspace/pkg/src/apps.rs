//! Tells the desktop which graphical programs there are. Packages describe theirs in
//! .desktop files; the desktop reads one list and pictures that need no decoding. See
//! the kernel's gui/apps.rs.

use alloc::{format, string::{String, ToString}, vec::Vec};
use oxide_archive::files::{self, CREATE, File};

const LIST: &str = "/var/lib/oxideos/apps";
const ICONS: &str = "/var/lib/oxideos/icons";
const DESCRIPTIONS: &str = "/usr/share/applications/";
/// Where a program's icon may be, best first.
const PLACES: [&str; 7] = [
    "/usr/share/icons/hicolor/128x128/apps/", "/usr/share/icons/hicolor/256x256/apps/", "/usr/share/icons/hicolor/192x192/apps/",
    "/usr/share/icons/hicolor/96x96/apps/", "/usr/share/icons/hicolor/64x64/apps/", "/usr/share/icons/hicolor/48x48/apps/", "/usr/share/pixmaps/",
];
const MAX_SIDE: usize = 512;

/// Write the list anew. `paths` are all files of the installed packages.
pub fn refresh(paths: &[String]) -> Result<(), String> {
    let mut found: Vec<(String, String)> = Vec::new();
    for path in paths.iter().filter(|p| p.starts_with(DESCRIPTIONS) && p.ends_with(".desktop")) {
        let id = &path[DESCRIPTIONS.len()..path.len() - ".desktop".len()];
        let Ok(text) = files::read_text(path) else { continue };
        if id.contains('/') { continue; }
        if let Some(line) = describe(id, &text, paths) { found.push((id.to_string(), line)); }
    }
    let old = files::read_text(LIST)?;
    if found.is_empty() && old.is_empty() { return Ok(()); }
    // The desktop remembers programs by their line: those that stay keep theirs.
    let mut lines: Vec<String> = old.lines().map(|line| {
        let id = line.split('\t').next().unwrap_or_default();
        found.iter().position(|f| f.0 == id).map_or("-".to_string(), |i| found.remove(i).1)
    }).collect();
    for (_, line) in found {
        match lines.iter_mut().find(|l| *l == "-") { Some(free) => *free = line, None => lines.push(line) }
    }
    files::make_dirs(ICONS)?;
    files::replace(LIST, &lines.iter().map(|l| format!("{l}\n")).collect::<String>())
}

/// A line of the list: file name, name, what it is, command, name of its windows.
fn describe(id: &str, text: &str, paths: &[String]) -> Option<String> {
    let main = text.split_once("[Desktop Entry]")?.1;
    let main = main.split("\n[").next()?;
    let get = |key: &str| main.lines().filter_map(|l| l.split_once('=')).find(|(k, _)| k.trim() == key).map(|(_, v)| v.trim().replace('\t', " "));
    let yes = |key: &str| get(key).is_some_and(|v| v == "true");
    if get("Type")? != "Application" || yes("NoDisplay") || yes("Hidden") || yes("Terminal") { return None; }
    // `%u` and the like stand for files to open.
    let command: Vec<String> = get("Exec")?.split(' ').filter(|w| !(w.len() == 2 && w.starts_with('%'))).map(Into::into).collect();
    if let Some(icon) = get("Icon") {
        let file = if icon.starts_with('/') { Some(icon) } else { PLACES.iter().map(|p| format!("{p}{icon}.png")).find(|f| paths.contains(f)) };
        if let Some(picture) = file.and_then(|f| files::read(&f).ok()).and_then(|data| decode(&data)) {
            let _ = files::make_dirs(ICONS).and_then(|()| File::open(&format!("{ICONS}/{id}"), CREATE)).and_then(|mut f| f.write(&picture));
        }
    }
    let class = get("StartupWMClass").unwrap_or_default();
    Some([id, &get("Name")?, &get("Comment").or_else(|| get("GenericName")).unwrap_or_default(), &command.join(" "), &class].join("\t"))
}

/// A PNG file to width, height and pixels, each multiplied by its opacity. Only the kinds
/// icons come in: 8 bits, not interlaced.
fn decode(png: &[u8]) -> Option<Vec<u8>> {
    let word = |at: usize| Some(u32::from_be_bytes(png.get(at..at + 4)?.try_into().ok()?) as usize);
    if png.get(..8)? != b"\x89PNG\r\n\x1a\n" || png.get(12..16)? != b"IHDR" { return None; }
    let (w, h) = (word(16)?, word(20)?);
    let &[depth, kind, _, _, interlaced] = png.get(24..29)? else { return None };
    if depth != 8 || interlaced != 0 || w == 0 || h == 0 || w > MAX_SIDE || h > MAX_SIDE { return None; }
    let bytes = match kind { 0 | 3 => 1, 4 => 2, 2 => 3, 6 => 4, _ => return None };

    let (mut packed, mut colors, mut clear): (Vec<u8>, &[u8], &[u8]) = (Vec::new(), &[], &[]);
    let mut at = 8;
    while let (Some(len), Some(name)) = (word(at), png.get(at + 4..at + 8)) {
        let data = png.get(at + 8..(at + 8).checked_add(len)?)?;
        match name { b"IDAT" => packed.extend_from_slice(data), b"PLTE" => colors = data, b"tRNS" => clear = data, _ => {} }
        at += len + 12;
    }
    let row = w * bytes;
    let mut raw = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&packed, (row + 1) * h).ok()?;
    if raw.len() != (row + 1) * h { return None; }

    let mut out = Vec::with_capacity(8 + w * h * 4);
    out.extend_from_slice(&(w as u32).to_le_bytes());
    out.extend_from_slice(&(h as u32).to_le_bytes());
    for y in 0..h {
        let start = y * (row + 1) + 1;
        let filter = raw[start - 1];
        for x in 0..row {
            let left = if x >= bytes { raw[start + x - bytes] as i32 } else { 0 };
            let above = if y > 0 { raw[start + x - row - 1] as i32 } else { 0 };
            let corner = if y > 0 && x >= bytes { raw[start + x - row - 1 - bytes] as i32 } else { 0 };
            let guess = match filter {
                0 => 0, 1 => left, 2 => above, 3 => (left + above) / 2,
                4 => {
                    let p = left + above - corner;
                    let (a, b, c) = ((p - left).abs(), (p - above).abs(), (p - corner).abs());
                    if a <= b && a <= c { left } else if b <= c { above } else { corner }
                }
                _ => return None,
            };
            raw[start + x] = raw[start + x].wrapping_add(guess as u8);
        }
        for p in raw[start..start + row].chunks_exact(bytes) {
            let [r, g, b, a] = match (kind, p) {
                (0, &[v]) => [v, v, v, 255],
                (4, &[v, a]) => [v, v, v, a],
                (3, &[i]) => {
                    let c = colors.get(i as usize * 3..i as usize * 3 + 3)?;
                    [c[0], c[1], c[2], clear.get(i as usize).copied().unwrap_or(255)]
                }
                (2, &[r, g, b]) => [r, g, b, 255],
                (_, &[r, g, b, a]) => [r, g, b, a],
                _ => return None,
            };
            let part = |v: u8| ((v as u32 * a as u32 + 127) / 255) as u8;
            out.extend_from_slice(&[part(b), part(g), part(r), a]); // 0xAARRGGBB, the low byte first
        }
    }
    Some(out)
}
