fn main() {
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap();
    println!("cargo:rustc-link-arg=-Tlinker-{arch}.ld");
    println!("cargo:rerun-if-changed=linker-{arch}.ld");

    emit_version_info();
    encode_wallpaper();
    #[cfg(feature = "gui")]
    draw_letters();
    probe_optional_binaries();
    if arch == "x86_64" { extract_limine_bios_stages(); }
    if std::env::var_os("CARGO_FEATURE_PROGRAM_TESTS").is_some() { embed_arm_tests(); }
}

/// Draw the letters of the desktop's fonts in all sizes it uses, for `gui/fonts.rs`: how much
/// of each pixel a letter covers. In the smallest size there are four of each, a quarter of
/// a pixel further to the right every time, so that letters stand evenly. Letters are made a
/// little taller or lower, so that small ones end at a whole pixel and look sharp.
#[cfg(feature = "gui")]
fn draw_letters() {
    use std::fmt::Write;
    const FINE: i32 = 4; // steps in a pixel, both ways
    println!("cargo:rerun-if-changed=fonts");
    let (mut pixels, mut faces) = (Vec::<u8>::new(), String::new());
    let mut letters: Vec<char> = ('!'..='~').chain('\u{A1}'..='\u{17F}')
        .chain("\u{2013}\u{2014}\u{2018}\u{2019}\u{201C}\u{201D}\u{2022}\u{2026}\u{20AC}\u{2190}\u{2191}\u{2192}\u{2193}\u{2212}\u{2713}\u{2717}\u{25CF}\u{25CB}\u{25B6}\u{25B2}\u{25BC}\u{25BD}\u{25B3}\u{25C0}\u{25C6}\u{276F}\u{2605}\u{2264}\u{2265}\u{FFFD}".chars()).collect();
    letters.sort_unstable(); // they are searched for by halves
    // The size, and how many pixels a unit of the screen has.
    let text = [(14, 1), (14, 2), (17, 1), (17, 2), (23, 1), (23, 2)];
    for (font, file, sizes) in [("Regular", "Inter-Regular.otf", &text[..]), ("Bold", "Inter-SemiBold.otf", &text[..]), ("Mono", "JetBrainsMonoNL-Regular.ttf", &[(16, 1), (16, 2)])] {
        let data = std::fs::read(format!("fonts/{file}")).expect("a font");
        let outlines = fontdue::Font::from_bytes(data, Default::default()).expect("a font");
        for &(size, scale) in sizes {
            let mono = font == "Mono";
            // In a line of 16, letters of this font are 8 wide.
            let px = if mono { 40.0 / 3.0 } else { size as f32 } * scale as f32;
            let small = outlines.metrics('x', px).bounds.height;
            let fit = if mono { small.ceil() } else { small.round() } / small;
            let shifts = if size == 14 && scale == 1 { FINE } else { 1 };
            let space = outlines.metrics(' ', px).advance_width;
            write!(faces, "Face {{ font: Font::{font}, size: {size}, scale: {scale}, shifts: {shifts}, space: {}, letters: &[", (space * 64.0).round()).unwrap();
            for &c in &letters {
                if outlines.lookup_glyph_index(c) == 0 { continue; }
                let (m, big) = outlines.rasterize(c, px * FINE as f32);
                // From here on, heights are in pixels.
                let high = |step: i32| step as f32 * fit / FINE as f32;
                let (left, bottom) = (m.xmin.div_euclid(FINE), high(m.ymin).floor() as i32);
                let w = (m.xmin + m.width as i32 + shifts - 1 - left * FINE + FINE - 1) / FINE;
                let h = high(m.ymin + m.height as i32).ceil() as i32 - bottom;
                let at = pixels.len();
                for shift in 0..shifts {
                    let mut sums = vec![0f32; (w * h) as usize];
                    for (i, &cover) in big.iter().enumerate() {
                        let x = (m.xmin + (i % m.width) as i32 + shift - left * FINE) / FINE;
                        let step = m.ymin + (m.height - 1 - i / m.width) as i32;
                        let (low, top) = (high(step) - bottom as f32, high(step + 1) - bottom as f32);
                        for row in low as i32..(top.ceil() as i32).min(h) {
                            let part = top.min(row as f32 + 1.0) - low.max(row as f32);
                            if part > 0.0 { sums[((h - 1 - row) * w + x) as usize] += cover as f32 * part / FINE as f32; }
                        }
                    }
                    pixels.extend(sums.iter().map(|s| s.round().min(255.0) as u8));
                }
                let advance = (outlines.metrics(c, px).advance_width * 64.0).round();
                write!(faces, "Letter {{ code: {}, left: {left}, top: {}, w: {w}, h: {h}, advance: {advance}, at: {at} }},", c as u32, bottom + h).unwrap();
            }
            faces.push_str("] },");
        }
    }
    let out = std::env::var("OUT_DIR").unwrap();
    std::fs::write(format!("{out}/letters.bin"), pixels).expect("cannot write letters.bin");
    std::fs::write(format!("{out}/letters.rs"), format!("&[{faces}]")).expect("cannot write letters.rs");
}

/// List the C test programs that `make -C userspace arm-tests` has built, as
/// `(name, bytes, whether it uses musl)`. Without them the kernel tests only what it has itself;
/// tools/test-arm.py notices.
fn embed_arm_tests() {
    let dir = "../userspace/bin/aarch64/tests";
    let musl = format!("{dir}/musl");
    println!("cargo:rerun-if-changed={dir}\ncargo:rerun-if-changed={musl}");
    let mut files: Vec<_> = [dir, &musl].iter().flat_map(std::fs::read_dir).flatten().flatten().map(|f| f.path())
        .filter(|f| f.extension().is_some_and(|e| e == "elf")).collect();
    files.sort();
    if files.is_empty() { println!("cargo:warning=no C test programs: run `make -C userspace arm-tests`"); }
    let list: String = files.iter().map(|f| {
        let path = f.canonicalize().expect("a test program");
        println!("cargo:rerun-if-changed={}", path.display());
        format!("({:?}, include_bytes!({path:?}), {}),", f.file_stem().unwrap().to_str().unwrap(), f.starts_with(&musl))
    }).collect();
    std::fs::write(format!("{}/arm_tests.rs", std::env::var("OUT_DIR").unwrap()), format!("&[{list}]")).expect("cannot write arm_tests.rs");
}

/// Limine ships its hard-disk BIOS boot code only as a C array. Turn it back
/// into a binary the installer can embed.
fn extract_limine_bios_stages() {
    let header = "../limine/limine-bios-hdd.h";
    println!("cargo:rerun-if-changed={header}");
    let text = std::fs::read_to_string(header)
        .unwrap_or_else(|e| panic!("cannot read {header}: {e} (run `make limine/limine`)"));
    let array = text.split_once('{').and_then(|(_, rest)| rest.split_once('}')).expect("no array in limine-bios-hdd.h").0;
    let bytes: Vec<u8> = array
        .split(',')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(|t| u8::from_str_radix(t.trim_start_matches("0x"), 16).expect("bad byte in limine-bios-hdd.h"))
        .collect();
    let out = std::env::var("OUT_DIR").unwrap();
    std::fs::write(format!("{out}/limine-bios-hdd.bin"), bytes).expect("failed to write limine-bios-hdd.bin");
}

// ── OxideOS version information ───────────────────────────────────────────────
//
// THIS IS THE ONE PLACE TO EDIT FOR A NEW RELEASE:
//   1. Bump `version` in Cargo.toml  (semver, e.g. "0.2.0")
//   2. Update `PRE` below            ("" = stable, "-dev", "-alpha", "-rc.1" …)
//   3. Update `CODENAME` below       (one word, capitalised)
//
// Everything else (composed strings, /proc/version, /etc/version, GUI panels)
// is derived automatically at compile time.
// ─────────────────────────────────────────────────────────────────────────────
fn emit_version_info() {
    // ┌── EDIT ONLY THESE TWO LINES FOR A NEW RELEASE ────────────────────────┐
    let pre      = "-dev";    // "" | "-alpha" | "-beta" | "-rc.1" | "-dev"
    let codename = "Iron";    // Release codename (capitalised single word)
    // └────────────────────────────────────────────────────────────────────────┘

    let semver = std::env::var("CARGO_PKG_VERSION").unwrap();
    let build_date = current_date();

    // Full version string, e.g. "0.1.0-dev"
    let version_full = format!("{semver}{pre}");
    // /proc/version style string
    let proc_version = format!("OxideOS version {version_full} (rust-nightly) #1 {build_date}\n");
    // /etc/version style string
    let etc_version  = format!("OxideOS {version_full} \"{codename}\"\n");

    println!("cargo:rustc-env=OXIDE_PRE={pre}");
    println!("cargo:rustc-env=OXIDE_CODENAME={codename}");
    println!("cargo:rustc-env=OXIDE_BUILD_DATE={build_date}");
    println!("cargo:rustc-env=OXIDE_VERSION={version_full}");
    println!("cargo:rustc-env=OXIDE_PROC_VERSION={proc_version}");
    println!("cargo:rustc-env=OXIDE_ETC_VERSION={etc_version}");

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=Cargo.toml");
}

/// Returns today's date as "YYYY-MM-DD" using simple arithmetic on the Unix epoch.
fn current_date() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    // Days since epoch
    let mut days = (secs / 86400) as u32;
    let mut year = 1970u32;
    loop {
        let dy = if is_leap(year) { 366 } else { 365 };
        if days < dy { break; }
        days -= dy;
        year += 1;
    }
    let months = if is_leap(year) {
        [31,29,31,30,31,30,31,31,30,31,30,31]
    } else {
        [31,28,31,30,31,30,31,31,30,31,30,31]
    };
    let mut month = 1u32;
    for &dm in &months {
        if days < dm { break; }
        days -= dm;
        month += 1;
    }
    format!("{year:04}-{month:02}-{:02}", days + 1)
}

fn is_leap(y: u32) -> bool { y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) }

fn probe_optional_binaries() {
    for name in &["lua", "busybox", "bash", "netsurf"] {
        let path = format!("../userspace/bin/{}.elf", name);
        println!("cargo:rerun-if-changed={path}");
        if std::path::Path::new(&path).exists() {
            println!("cargo:rustc-cfg=has_{name}");
        }
    }
}

/// Decode all PNG wallpapers from `assets/` into raw RGBA blobs at build time.
/// Each image lands in `$OUT_DIR` as `wallpaper_<slug>.rgba`.
/// A generated `wallpaper_dims.rs` holds a `WALLPAPER_DIMS` array with (w, h)
/// per image so the kernel can index them without a runtime PNG library.
fn encode_wallpaper() {
    let out_dir = std::env::var("OUT_DIR").unwrap();

    // (source path, slug used for the .rgba file and wallpaper index)
    let wallpapers: &[(&str, &str)] = &[
        ("assets/wallpaper.png",                "default"),
        ("assets/oxide_os_dark.png",            "dark"),
        ("assets/oxide_os_dark_blue_pandas.png","blue_pandas"),
        ("assets/oxide_os_dark_rabbit.png",     "dark_rabbit"),
        ("assets/oxide_os_pandas_light.png",    "pandas_light"),
    ];

    let mut dims_entries = String::new();

    for (src_path, slug) in wallpapers {
        println!("cargo:rerun-if-changed={src_path}");
        let (w, h, pixels) = load_png(src_path).unwrap_or((0, 0, vec![]));

        std::fs::write(format!("{out_dir}/wallpaper_{slug}.rgba"), &pixels)
            .expect("failed to write wallpaper rgba");

        if w > 0 {
            println!("cargo:warning=wallpaper [{slug}]: embedded {w}x{h} ({} KiB raw RGBA)",
                     pixels.len() / 1024);
        } else {
            println!("cargo:warning=wallpaper [{slug}]: not found — will fall back to gradient");
        }

        dims_entries.push_str(&format!("    ({w}, {h}),\n"));
    }

    std::fs::write(
        format!("{out_dir}/wallpaper_dims.rs"),
        format!(
            "/// (width, height) for each embedded wallpaper in order:\n\
             /// default, dark, blue_pandas, dark_rabbit, pandas_light\n\
             pub const WALLPAPER_DIMS: [(u32, u32); {}] = [\n{}];\n",
            wallpapers.len(),
            dims_entries,
        ),
    )
    .expect("failed to write wallpaper_dims.rs");
}

/// Returns `(width, height, rgba_bytes)` or an error string.
fn load_png(path: &str) -> Result<(u32, u32, Vec<u8>), String> {
    use std::fs::File;
    use std::io::BufReader;

    if !std::path::Path::new(path).exists() {
        return Err(format!("{path} not found"));
    }

    let file    = File::open(path).map_err(|e| e.to_string())?;
    let decoder = png::Decoder::new(BufReader::new(file));
    let mut reader = decoder.read_info().map_err(|e| e.to_string())?;

    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info    = reader.next_frame(&mut buf).map_err(|e| e.to_string())?;

    let w = info.width;
    let h = info.height;
    let raw = &buf[..info.buffer_size()];

    let rgba: Vec<u8> = match info.color_type {
        png::ColorType::Rgba => raw.to_vec(),
        png::ColorType::Rgb  => raw.chunks(3).flat_map(|c| [c[0], c[1], c[2], 255]).collect(),
        png::ColorType::GrayscaleAlpha => raw.chunks(2).flat_map(|c| [c[0], c[0], c[0], c[1]]).collect(),
        png::ColorType::Grayscale      => raw.iter().flat_map(|&v| [v, v, v, 255]).collect(),
        _ => return Err(format!("unsupported PNG colour type {:?}", info.color_type)),
    };

    Ok((w, h, rgba))
}
