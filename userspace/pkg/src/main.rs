//! pkg — installs ready-made Linux programs from Alpine package repositories.
//!
//! It keeps its files where Alpine's own tool has them and in the same formats:
//! `/etc/apk/repositories`, `/etc/apk/keys`, `/etc/apk/world` (what the user
//! asked for) and `/lib/apk/db/installed`. Setup scripts in packages are not run.
#![no_std]
#![no_main]

extern crate alloc;

mod archive;
mod disk;
mod files;
mod index;
mod trust;
mod version;

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use oxide_rt::{self as rt, print, println};

use archive::{Tar, Unpack};
use files::{CREATE, File};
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

The repositories are in /etc/apk/repositories.";

const REPOSITORIES: &str = "/etc/apk/repositories";
const MIRROR: &str = "dl-cdn.alpinelinux.org/alpine";
const CACHE: &str = "/var/cache/apk";
const ARCH: &str = "x86_64";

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
    let (lists, installed) = (load_lists()?, files::read_text(disk::INSTALLED)?);
    let all = parse_lists(&lists, &installed);
    let mut wanted = world()?;
    wanted.extend(names.iter().map(|n| n.to_string()));
    let needs: Vec<Need> = names.iter().map(|n| Need::parse(n)).collect();
    if let Some(n) = needs.iter().find(|n| n.not || n.name.is_empty()) { return Err(format!("{} is not a package name", n.text)); }

    let mut solver = Solver::new(&all);
    if upgrade { solver.upgrade(); }
    solver.solve(&needs)?;
    let changes = solver.changes();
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
    rt::sync();
    println!("Done.");
    Ok(())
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
    if let Some(n) = names.iter().find(|n| !installed.iter().any(|p| p.name == **n)) { return Err(format!("{n} is not installed")); }
    let mut wanted = world()?;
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
    for n in names.iter().filter(|n| !gone.iter().any(|p| p.name == **n)) {
        println!("{n} stays: other packages need it");
    }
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
