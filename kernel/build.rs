fn main() {
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap();
    println!("cargo:rustc-link-arg=-Tlinker-{arch}.ld");
    println!("cargo:rerun-if-changed=linker-{arch}.ld");

    emit_version_info();
    encode_wallpaper();
    probe_optional_binaries();
    if arch == "x86_64" { extract_limine_bios_stages(); }
    if std::env::var_os("CARGO_FEATURE_PROGRAM_TESTS").is_some() { embed_arm_tests(); }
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
