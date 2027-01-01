//! pkg — installs ready-made Linux programs from Alpine package repositories.
//!
//! It keeps its files where Alpine's own tool has them and in the same formats:
//! `/etc/apk/repositories`, `/etc/apk/keys`, `/etc/apk/world` (what the user
//! asked for) and `/lib/apk/db/installed`. Setup scripts in packages are not run.
#![no_std]
#![no_main]

extern crate alloc;

mod apps;
mod disk;
mod index;
mod trust;
mod version;

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use oxide_rt::{self as rt, print, println};

use oxide_archive::archive::{self, Tar, Unpack};
use oxide_archive::files::{self, CREATE, File};
use index::{Need, Package, Solver};

const USAGE: &str = "\
pkg - install Linux programs from Alpine's repositories

  pkg update             get the current lists of packages
  pkg search <words>     find packages
  pkg install <name>...  install packages and what they need
  pkg upgrade            replace installed packages with newer versions
  pkg remove <name>...   remove packages, and what only they needed
  pkg list               show what is installed
  pkg info <name>        describe a package
  pkg files <name>       list the files of an installed package

  pkg install firefox    the Firefox browser, with fonts and icons
  pkg install chromium   the Chromium browser
  pkg install netsurf    the NetSurf browser, small and quick
  pkg install vlc        the VLC media player, for videos and music
  pkg install libreoffice  documents, spreadsheets, presentations (300 MB)

The repositories are in /etc/apk/repositories.";

/// Programs that need more than their package says. The short name stands for
/// all of it; `firefox=161.0.1-r0` still means the package of that name.
struct Bundle {
    name: &'static str,
    /// The program's own package first.
    packages: &'static [&'static str],
    /// A short name for the command: where the link is, and what it leads to.
    link: Option<(&'static str, &'static str)>,
    /// Settings to begin with: a file in the home directory, and lines `name=value` for it.
    settings: Option<(&'static str, &'static str)>,
    /// What to do then.
    then: &'static str,
}

const BUNDLES: &[Bundle] = &[
    // The long-term release is the one that was tested here.
    Bundle { name: "firefox", link: Some(("/usr/bin/firefox", "firefox-esr")), settings: None, then: "Start it from the dock, or from a window of the desktop: firefox",
        // Cantarell is for its own menus. Pages ask for Arial, Times and Courier, which
        // Liberation stands in for; Noto has Greek, Cyrillic, symbols and what follows.
        packages: &["firefox-esr", "adwaita-icon-theme", "font-cantarell", "font-liberation", "font-noto", "font-noto-emoji", "font-noto-devanagari"] },
    Bundle { name: "chromium", link: None, then: "Start it from the dock, or from a window of the desktop: chromium",
        packages: &["chromium", "adwaita-icon-theme", "font-cantarell", "font-liberation", "font-noto", "font-noto-emoji", "font-noto-devanagari"],
        // Its start script reads this. OxideOS has not got what its sandbox is made of, and it
        // does not start without one unless told. And it needs symbolic links among its
        // temporary files, which /tmp, in memory, does not have.
        settings: Some(("etc/chromium/oxideos.conf", "TMPDIR=\"$HOME/.cache/chromium-tmp\"; mkdir -p \"$TMPDIR\"; export TMPDIR\nCHROMIUM_FLAGS=\"$CHROMIUM_FLAGS --no-sandbox --disable-gpu --no-first-run\"\n")) },
    // `netsurf` is the one built into the kernel, where there is one.
    Bundle { name: "netsurf", packages: &["netsurf", "adwaita-icon-theme", "font-cantarell", "font-liberation"], link: None, settings: None,
        then: "Start it from the dock, or from a window of the desktop: netsurf-gtk3" },
    // Its windows are Qt's, which needs the plugin for Wayland.
    Bundle { name: "vlc", packages: &["vlc-qt", "qt5-qtwayland", "adwaita-icon-theme", "font-cantarell", "font-liberation"], link: None,
        // It asks at its first start whether to look up covers and titles on the internet,
        // in a window behind its main one, which does nothing until then. And when it makes
        // its window as large as the video, Qt gives the picture a new Wayland surface, but
        // VLC goes on with the old one and crashes.
        settings: Some((".config/vlc/vlcrc", "[qt]\nqt-privacy-ask=0\nqt-video-autoresize=0\n[core]\nmetadata-network-access=0\n")),
        then: "Start it from the dock, or from a window of the desktop: vlc" },
    // Carlito stands in for Calibri, which documents of Word ask for. Without glycin-image-rs
    // GTK reads only SVG pictures, and some buttons are empty.
    Bundle { name: "libreoffice", link: None, then: "Start it from the dock, or from a window of the desktop: libreoffice",
        packages: &["libreoffice", "libreoffice-gtk", "adwaita-icon-theme", "font-cantarell", "font-liberation", "font-carlito", "hunspell-en-us", "glycin-image-rs"],
        // Where it opens and saves. It cannot show the home directory at first: that is `/`
        // here, and it leaves out the last `/` of a directory.
        settings: Some((".config/user-dirs.dirs", "XDG_DOCUMENTS_DIR=\"/Documents\"\n")) },
    // It does not start without a font whose letters are all as wide.
    Bundle { name: "foot", packages: &["foot", "font-dejavu"], link: None, settings: None,
        then: "Start it from the dock, or from a window of the desktop: foot" },
    // The scripts most people read that are not in the fonts above.
    Bundle { name: "fonts", link: None, settings: None, then: "Programs that are open see them when they are started again.",
        packages: &["font-noto-cjk", "font-noto-arabic", "font-noto-bengali", "font-noto-gujarati", "font-noto-gurmukhi", "font-noto-hebrew",
            "font-noto-kannada", "font-noto-malayalam", "font-noto-oriya", "font-noto-tamil", "font-noto-telugu", "font-noto-thai"] },
];

fn bundle(name: &str) -> Option<&'static Bundle> { BUNDLES.iter().find(|b| b.name == name) }

const REPOSITORIES: &str = "/etc/apk/repositories";
const MIRROR: &str = "dl-cdn.alpinelinux.org/alpine";
const CACHE: &str = "/var/cache/apk";
const ARCH: &str = if cfg!(target_arch = "aarch64") { "aarch64" } else { "x86_64" };

#[unsafe(no_mangle)]
pub extern "C" fn oxide_main() {
    let args: Vec<&str> = (1..rt::argc()).filter_map(rt::arg).collect();
    let result = match args.split_first() {
        Some((&"update", [])) => update(),
        Some((&"search", words)) if !words.is_empty() => search(words),
        Some((&("install" | "add"), names)) if !names.is_empty() => install(names, false),
        Some((&"upgrade", [])) => install(&[], true),
        Some((&("remove" | "del"), names)) if !names.is_empty() => remove(names),
        Some((&"list", [])) => list(),
        Some((&"info", [name])) => info(name),
        Some((&"files", [name])) => list_files(name),
        _ => { println!("{USAGE}"); rt::exit(if args.is_empty() || args[0] == "help" { 0 } else { 2 }) }
    };
    if let Err(e) = result {
        println!("pkg: {e}");
        rt::exit(1);
    }
}

fn size(bytes: u64) -> String {
    match bytes {
        0..1_000_000 => format!("{} KB", bytes.div_ceil(1000)),
        _ => format!("{}.{} MB", bytes / 1_000_000, bytes / 100_000 % 10),
    }
}

/// Get a file to the disk, and return its size.
fn download(url: &str, path: &str) -> Result<u64, String> {
    let mut file = File::open(path, CREATE)?;
    let (mut done, mut shown) = (0u64, 0u64);
    // The network gives small pieces; the disk is fastest with large ones.
    let mut waiting: Vec<u8> = Vec::with_capacity(512 * 1024);
    oxide_net::download(url, &mut |part, total| {
        waiting.extend_from_slice(part);
        done += part.len() as u64;
        if waiting.len() >= 384 * 1024 || done == total as u64 {
            file.write(&waiting)?;
            waiting.clear();
        }
        let tenths = done * 10 / total.max(1) as u64;
        if total > 3_000_000 && tenths > shown {
            print!(" {}%", tenths * 10);
            shown = tenths;
        }
        Ok(())
    })?;
    if shown > 0 { println!(); }
    Ok(done)
}

fn repositories() -> Result<Vec<String>, String> {
    let text = files::read_text(REPOSITORIES)?;
    // `@name` marks repositories that packages must be asked for from; not supported.
    let list: Vec<String> = text.lines().map(|l| l.trim().trim_end_matches('/'))
        .filter(|l| !l.is_empty() && !l.starts_with(['#', '@'])).map(Into::into).collect();
    if list.is_empty() { Err("there are no repositories yet; run: pkg update".to_string()) } else { Ok(list) }
}

/// Use the current release of Alpine. It is written down, because packages of
/// different releases do not go together.
fn choose_release() -> Result<(), String> {
    let mut text = Vec::new();
    oxide_net::download(&format!("https://{MIRROR}/latest-stable/releases/{ARCH}/latest-releases.yaml"), &mut |part, _| {
        text.extend_from_slice(part);
        Ok(())
    })?;
    let text = String::from_utf8_lossy(&text).into_owned();
    let branch = text.lines().find_map(|l| l.trim().strip_prefix("branch:")).map(|b| b.trim())
        .filter(|b| b.strip_prefix('v').is_some_and(|v| v.bytes().all(|c| c.is_ascii_digit() || c == b'.')))
        .ok_or("cannot find out which Alpine release is current")?;
    println!("Using the packages of Alpine Linux {branch}");
    files::make_dirs("/etc/apk")?;
    files::replace(REPOSITORIES, &format!("http://{MIRROR}/{branch}/main\nhttp://{MIRROR}/{branch}/community\n"))
}

fn list_path(number: usize) -> String { format!("{CACHE}/packages.{number}") }

fn update() -> Result<(), String> {
    if repositories().is_err() { choose_release()?; }
    files::make_dirs(CACHE)?;
    let packed = format!("{CACHE}/index.tar.gz");
    for (i, repository) in repositories()?.iter().enumerate() {
        println!("Getting the list of {repository}");
        let bytes = download(&format!("{repository}/{ARCH}/APKINDEX.tar.gz"), &packed)?;
        let start = trust::check_index(&packed, bytes).map_err(|e| format!("the list of {repository} cannot be trusted: {e}"))?;
        let mut tar = Tar::new(Unpack::new(&packed, start, true)?);
        let text = loop {
            match tar.next()? {
                Some(e) if e.path == "APKINDEX" => break String::from_utf8(tar.contents()?).map_err(|_| "the list is not text")?,
                Some(_) => {}
                None => return Err(format!("{repository} has no list of packages")),
            }
        };
        let mut packages = Vec::new();
        index::parse(&text, repository, &mut packages);
        println!("  {} packages, signature verified", packages.len());
        // The first line says whose list it is.
        files::replace(&list_path(i), &format!("{repository}\n\n{text}"))?;
    }
    rt::unlink(&packed);
    Ok(())
}

/// The lists that `update` saved.
fn load_lists() -> Result<Vec<String>, String> {
    repositories()?.iter().enumerate().map(|(i, repository)| {
        let text = files::read_text(&list_path(i))?;
        if text.lines().next() == Some(repository) { Ok(text) } else { Err("the lists of packages are missing; run: pkg update".to_string()) }
    }).collect()
}

fn parse_lists<'a>(lists: &'a [String], installed: &'a str) -> Vec<Package<'a>> {
    let mut all = Vec::new();
    for text in lists {
        let (repository, text) = text.split_once("\n\n").unwrap_or_default();
        index::parse(text, repository, &mut all);
    }
    index::parse(installed, "", &mut all);
    all
}

fn world() -> Result<Vec<String>, String> {
    Ok(files::read_text(disk::WORLD)?.split_ascii_whitespace().map(Into::into).collect())
}

fn save_world(mut names: Vec<String>) -> Result<(), String> {
    names.sort();
    names.dedup();
    files::make_dirs("/etc/apk")?;
    files::replace(disk::WORLD, &names.iter().map(|n| format!("{n}\n")).collect::<String>())
}

fn records(installed: &[Package]) -> BTreeMap<String, String> {
    installed.iter().map(|p| (p.name.to_string(), p.record.to_string())).collect()
}

fn install(names: &[&str], upgrade: bool) -> Result<(), String> {
    // The first time there are no lists yet.
    if load_lists().is_err() { update()?; }
    let bundles: Vec<&Bundle> = names.iter().filter_map(|n| bundle(n)).collect();
    for b in &bundles { println!("{} is these packages: {}", b.name, b.packages.join(" ")); }
    let all: Vec<&str> = names.iter().flat_map(|n| match bundle(n) { Some(b) => b.packages.to_vec(), None => alloc::vec![*n] }).collect();
    install_packages(&all, upgrade)?;
    link_commands();
    tell_desktop();
    for (link, target) in bundles.iter().filter_map(|b| b.link) {
        if !files::exists(link) { files::symlink(target, link)?; }
    }
    let home = &home();
    for (name, text) in bundles.iter().filter_map(|b| b.settings) {
        // What begins with a dot is the owner's own, and belongs in their home.
        let path = if name.starts_with('.') { format!("{home}/{name}") } else { format!("/{name}") };
        let text = &text.replace("\"/Documents\"", &format!("\"{home}/Documents\""));
        if let Some((dir, _)) = path.rsplit_once('/') { files::make_dirs(dir)?; }
        // What is set already stays as it is.
        let before = files::read_text(&path)?;
        let missing: String = text.split_inclusive('\n')
            .filter(|new| new.split_once('=').is_none_or(|(key, _)| !before.lines().any(|l| l.split_once('=').is_some_and(|(k, _)| k == key))))
            .collect();
        if missing.contains('=') { files::replace(&path, &format!("{missing}{before}"))?; }
    }
    if bundles.iter().any(|b| b.name == "libreoffice") { files::make_dirs(&format!("{home}/Documents"))?; }
    for b in bundles { println!("{}", b.then); }
    Ok(())
}

/// The home of whoever installs, without a `/` at the end: empty for `/`.
fn home() -> String {
    let mut buf = [0u8; 256];
    let n = rt::getenv_bytes("HOME", &mut buf).max(0) as usize;
    String::from_utf8_lossy(&buf[..n.min(256)]).trim_end_matches('/').into()
}

/// What GTK does not ask for, but its programs stop or show boxes without: pictures, icons, letters.
const FOR_GTK: [&str; 4] = ["glycin-image-rs", "adwaita-icon-theme", "font-cantarell", "font-liberation"];

fn install_packages(names: &[&str], upgrade: bool) -> Result<(), String> {
    let (lists, installed) = (load_lists()?, files::read_text(disk::INSTALLED)?);
    let all = parse_lists(&lists, &installed);
    let mut names = names.to_vec();
    let mut needs: Vec<Need> = names.iter().map(|n| Need::parse(n)).collect();
    if let Some(n) = needs.iter().find(|n| n.not || n.name.is_empty()) { return Err(format!("{} is not a package name", n.text)); }

    let mut solver = Solver::new(&all);
    if upgrade { solver.upgrade(); }
    solver.solve(&needs)?;
    let mut changes = solver.changes();
    // Those with a short name bring what they need themselves.
    if !names.contains(&"font-cantarell") && changes.iter().any(|(p, _)| ["gtk+3.0", "gtk4.0"].contains(&&p.name[..])) {
        names.extend(FOR_GTK);
        needs = names.iter().map(|n| Need::parse(n)).collect();
        solver = Solver::new(&all);
        if upgrade { solver.upgrade(); }
        solver.solve(&needs)?;
        changes = solver.changes();
    }
    let mut wanted = world()?;
    wanted.extend(names.iter().map(|n| n.to_string()));
    if changes.is_empty() {
        println!("{}", if upgrade { "Everything is up to date." } else { "Already installed." });
        return if upgrade { Ok(()) } else { save_world(wanted) };
    }
    let total = |f: fn(&Package) -> u64| size(changes.iter().map(|(p, _)| f(p)).sum());
    println!("{} package{} to install: {} to download, {} on the disk", changes.len(), if changes.len() == 1 { "" } else { "s" },
             total(|p| p.download_size), total(|p| p.installed_size));

    files::make_dirs(CACHE)?;
    // Everything is there and checked before the first file changes.
    let mut ready = Vec::new();
    let mut downloaded = Vec::new();
    let result = changes.iter().enumerate().try_for_each(|(i, (p, _))| {
        println!("[{}/{}] {} {} ({})", i + 1, changes.len(), p.name, p.version, size(p.download_size));
        let path = format!("{CACHE}/{}-{}.apk", p.name, p.version);
        downloaded.push(path.clone());
        let bytes = download(&format!("{}/{ARCH}/{}-{}.apk", p.repository, p.name, p.version), &path)?;
        let (_, scripts, data) = trust::check_package(&path, bytes, p.checksum)
            .map_err(|e| format!("{} {} cannot be trusted: {e}", p.name, p.version))?;
        ready.push((path, scripts, data));
        Ok(())
    }).and_then(|()| put_on_disk(&changes, &ready, &all));
    for path in downloaded { rt::unlink(&path); }
    result?;
    if !upgrade { save_world(wanted)?; }
    make_caches(&changes);
    rt::sync();
    println!("Done.");
    Ok(())
}

/// Setup scripts are not run, but graphical programs need these files, which are
/// made of what several packages have: kinds of files, picture formats, settings.
const CACHES: [(&str, &str, &[&str]); 4] = [
    ("/usr/share/mime/packages", "/usr/bin/update-mime-database", &["/usr/share/mime"]),
    ("/usr/lib/gdk-pixbuf-2.0", "/usr/bin/gdk-pixbuf-query-loaders", &["--update-cache"]),
    ("/usr/share/glib-2.0/schemas", "/usr/bin/glib-compile-schemas", &["/usr/share/glib-2.0/schemas"]),
    // Without it every program reads all fonts when it starts. `-f`: also those lists that
    // look up to date, because OxideOS once did not change the time of a directory.
    ("/usr/share/fonts", "/usr/bin/fc-cache", &["-s", "-f"]),
];

const CERTIFICATES: &str = "/usr/share/ca-certificates/mozilla/";

/// Programs look for the certificates of all authorities in one file, by two names.
fn join_certificates(new: &[disk::Listed]) -> Result<(), String> {
    let mut all = String::new();
    for f in new.iter().filter(|f| !f.dir && f.path.starts_with(CERTIFICATES)) { all += &files::read_text(&f.path)?; }
    files::make_dirs("/etc/ssl/certs")?;
    files::replace("/etc/ssl/certs/ca-certificates.crt", &all)?;
    if !files::exists("/etc/ssl/cert.pem") { files::symlink("certs/ca-certificates.crt", "/etc/ssl/cert.pem")?; }
    Ok(())
}

/// Make those anew that a changed package has something for.
fn make_caches(changes: &[Change]) {
    let Ok(text) = files::read_text(disk::INSTALLED) else { return };
    let installed = parse_lists(&[], &text);
    let new: Vec<_> = installed.iter().filter(|p| changes.iter().any(|(c, _)| c.name == p.name)).flat_map(|p| disk::listing(p.record)).collect();
    if new.iter().any(|f| f.path.starts_with(CERTIFICATES)) && let Err(e) = join_certificates(&new) { println!("  the list of certificates was not made: {e}"); }
    for (dir, program, args) in CACHES {
        if !files::exists(program) || !new.iter().any(|f| f.path.starts_with(dir) || f.path == program) { continue; }
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let status = match rt::fork() {
            0 => { rt::exec_argv(program, &args); rt::exit(127) }
            pid if pid > 0 => rt::waitpid(pid as u32),
            _ => -1,
        };
        if status != 0 { println!("  {program} failed; some programs may lack pictures or settings"); }
    }
}

/// BusyBox is `ls`, `sed`, `grep` and many more in one file. Its setup script makes links
/// with these names, which the scripts that start other programs need. It leaves alone what
/// is there. By way of its shell, because it wants to be called by its full path.
fn link_commands() {
    const BUSYBOX: &str = "/bin/busybox";
    if !files::exists(BUSYBOX) || files::exists("/bin/ls") { return; }
    let args = ["sh", "-c", "/bin/busybox --install -s"].map(String::from);
    let status = match rt::fork() {
        0 => { rt::exec_argv(BUSYBOX, &args); rt::exit(127) }
        pid if pid > 0 => rt::waitpid(pid as u32),
        _ => -1,
    };
    if status != 0 { println!("  the commands of busybox have no names of their own; some programs may not start"); }
}

/// Programs may have come or gone.
fn tell_desktop() {
    let Ok(text) = files::read_text(disk::INSTALLED) else { return };
    let paths: Vec<String> = parse_lists(&[], &text).iter().flat_map(|p| disk::listing(p.record)).filter(|f| !f.dir).map(|f| f.path).collect();
    if let Err(e) = apps::refresh(&paths) { println!("  the desktop was not told about the programs: {e}"); }
}

type Change<'a, 'b> = (&'b Package<'a>, Option<&'b Package<'a>>);

fn put_on_disk(changes: &[Change], ready: &[(String, Vec<String>, u64)], all: &[Package]) -> Result<(), String> {
    let installed: Vec<Package> = all.iter().filter(|p| p.repository.is_empty()).copied().collect();
    let mut saved = records(&installed);
    let mut owners: BTreeMap<String, &str> = disk::owners(&installed);
    println!("Unpacking");
    for ((p, old), (path, scripts, data)) in changes.iter().zip(ready) {
        let unpacked = disk::unpack(path, *data, p, *old, &owners).map_err(|e| format!("{} was not installed: {e}", p.name))?;
        let record = format!("{}\n{}", p.record, unpacked.record);
        let now = disk::listing(&record);
        let mut messages = unpacked.messages;
        if let Some(old) = old {
            let names: alloc::collections::BTreeSet<&str> = now.iter().map(|f| f.path.as_str()).collect();
            messages.extend(disk::remove(old, &|path| names.contains(path) || owners.get(path).is_some_and(|o| *o != p.name)));
        }
        for f in now.into_iter().filter(|f| !f.dir) { owners.insert(f.path, p.name); }
        disk::save(&mut saved, p.name, Some(record))?;
        if scripts.iter().any(|s| s.contains("install") || s.contains("upgrade") || s.contains("trigger")) {
            messages.push("its setup script was not run".to_string());
        }
        for m in messages { println!("  {}: {m}", p.name); }
    }
    Ok(())
}

fn remove(names: &[&str]) -> Result<(), String> {
    let text = files::read_text(disk::INSTALLED)?;
    let installed = parse_lists(&[], &text);
    let mut wanted = world()?;
    let bundles: Vec<&Bundle> = names.iter().filter_map(|n| bundle(n)).filter(|b| installed.iter().any(|p| p.name == b.packages[0])).collect();
    // Fonts and icons stay while another of these programs uses them.
    let shared = |name: &str| BUNDLES.iter().any(|b| !names.contains(&b.name) && !names.contains(&b.packages[0])
        && b.packages[1..].contains(&name) && wanted.iter().any(|w| w == b.packages[0]));
    let all: Vec<&str> = names.iter().flat_map(|n| match bundles.iter().find(|b| b.name == *n) {
        Some(b) => b.packages.iter().copied().filter(|p| installed.iter().any(|i| i.name == *p) && !shared(p)).collect(),
        None => alloc::vec![*n],
    }).collect();
    let names = &all[..];
    if let Some(n) = names.iter().find(|n| !installed.iter().any(|p| p.name == **n)) { return Err(format!("{n} is not installed")); }
    wanted.retain(|w| !names.contains(&Need::parse(w).name));
    let roots: Vec<&str> = wanted.iter().map(|w| w.as_str()).collect();
    let gone = index::unneeded(&installed, &roots);
    save_world(wanted.clone())?;
    let mut saved = records(&installed);
    let owners = disk::owners(&installed);
    for p in &gone {
        println!("Removing {} {}", p.name, p.version);
        for m in disk::remove(p, &|path| owners.get(path).is_some_and(|o| *o != p.name)) { println!("  {m}"); }
        disk::save(&mut saved, p.name, None)?;
    }
    for (link, _) in bundles.iter().filter(|b| gone.iter().any(|p| p.name == b.packages[0])).filter_map(|b| b.link) { rt::unlink(link); }
    for n in names.iter().filter(|n| !gone.iter().any(|p| p.name == **n)) {
        println!("{n} stays: other packages need it");
    }
    tell_desktop();
    rt::sync();
    Ok(())
}

fn search(words: &[&str]) -> Result<(), String> {
    let (lists, installed) = (load_lists()?, files::read_text(disk::INSTALLED)?);
    let all = parse_lists(&lists, &installed);
    let words: Vec<String> = words.iter().map(|w| w.to_lowercase()).collect();
    let have: Vec<&str> = all.iter().filter(|p| p.repository.is_empty()).map(|p| p.name).collect();
    let mut found: Vec<&Package> = all.iter().filter(|p| !p.repository.is_empty()
        && words.iter().all(|w| p.name.contains(w.as_str()) || p.description.to_lowercase().contains(w.as_str()))).collect();
    // The name itself first, then names that have the word, then descriptions.
    found.sort_by_key(|p| (p.name != words[0], !p.name.contains(words[0].as_str()), p.name));
    found.dedup_by_key(|p| p.name);
    const MOST: usize = 40;
    for p in found.iter().take(MOST) {
        println!("{} {}{} - {}", p.name, p.version, if have.contains(&p.name) { " [installed]" } else { "" }, p.description);
    }
    match found.len() {
        0 => return Err("nothing found".to_string()),
        n if n > MOST => println!("... and {} more", n - MOST),
        _ => {}
    }
    Ok(())
}

fn list() -> Result<(), String> {
    let text = files::read_text(disk::INSTALLED)?;
    let installed = parse_lists(&[], &text);
    if installed.is_empty() { println!("Nothing is installed."); }
    for p in &installed { println!("{} {} ({})", p.name, p.version, size(p.installed_size)); }
    Ok(())
}

fn info(name: &str) -> Result<(), String> {
    let installed = files::read_text(disk::INSTALLED)?;
    let lists = load_lists().unwrap_or_default();
    let all = parse_lists(&lists, &installed);
    let there = all.iter().find(|p| p.name == name && p.repository.is_empty());
    let p = all.iter().find(|p| p.name == name && !p.repository.is_empty()).or(there).ok_or_else(|| format!("there is no package {name}"))?;
    println!("{} {}\n{}\n{}\nLicense: {}\nSize: {} to download, {} on the disk", p.name, p.version, p.description, p.url,
             p.license, size(p.download_size), size(p.installed_size));
    if !p.depends.is_empty() { println!("Needs: {}", p.depends); }
    println!("Installed: {}", there.map_or("no", |p| p.version));
    Ok(())
}

fn list_files(name: &str) -> Result<(), String> {
    let text = files::read_text(disk::INSTALLED)?;
    let installed = parse_lists(&[], &text);
    let p = installed.iter().find(|p| p.name == name).ok_or_else(|| format!("{name} is not installed"))?;
    for f in disk::listing(p.record).iter().filter(|f| !f.dir) { println!("{}", f.path); }
    Ok(())
}
