//! What is installed: `/lib/apk/db/installed`, in the format of Alpine's own
//! tool, and putting files on the disk and taking them away.
//!
//! Behind a package's description its record lists each directory (`F:`) and
//! the files in it (`R:`) with their permissions (`M:`, `a:`) and SHA-1 (`Z:`).

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use oxide_rt as rt;
use sha1::{Digest, Sha1};

use crate::archive::{Entry, Kind, Tar, Unpack, hash};
use crate::files::{self, CREATE, File};
use crate::index::Package;
use crate::trust::base64;

pub const INSTALLED: &str = "/lib/apk/db/installed";
pub const WORLD: &str = "/etc/apk/world";

pub struct Listed<'a> { pub path: String, pub dir: bool, checksum: &'a str }

/// The directories and files in a package's record.
pub fn listing<'a>(record: &'a str) -> Vec<Listed<'a>> {
    let (mut out, mut dir): (Vec<Listed>, _) = (Vec::new(), "");
    for line in record.lines() {
        match line.split_once(':') {
            Some(("F", d)) => {
                dir = d;
                if !d.is_empty() { out.push(Listed { path: format!("/{d}"), dir: true, checksum: "" }); }
            }
            Some(("R", f)) => {
                let path = if dir.is_empty() { format!("/{f}") } else { format!("/{dir}/{f}") };
                out.push(Listed { path, dir: false, checksum: "" });
            }
            Some(("Z", sum)) => if let Some(last) = out.last_mut() { last.checksum = sum },
            _ => {}
        }
    }
    out
}

/// Which package each file belongs to.
pub fn owners<'a>(installed: &[Package<'a>]) -> BTreeMap<String, &'a str> {
    installed.iter().flat_map(|p| listing(p.record).into_iter().filter(|f| !f.dir).map(|f| (f.path, p.name))).collect()
}

fn checksum(sha1: &[u8]) -> String { format!("Q1{}", base64(sha1)) }

fn is_file(path: &str) -> bool { rt::lstat_mode(path).is_some_and(|m| m & 0o170000 == 0o100000) }

/// Has the user changed the file since it was installed?
fn changed(path: &str, installed_sum: &str) -> bool {
    is_file(path) && hash::<Sha1>(path, 0, u64::MAX).is_ok_and(|h| checksum(&h) != installed_sum)
}

/// The path of an entry on this disk; `None` if it would lead elsewhere.
fn place(path: &str) -> Option<String> {
    let path = path.trim_start_matches("./").trim_end_matches('/');
    let bad = path.starts_with('/') || path.split('/').any(|p| p == ".." || p == "." || p.is_empty()) || path.contains('\n');
    if bad { None } else { Some(format!("/{path}")) }
}

/// Mode, user and group that an entry gets here. Packages are the system's: a number that
/// people have is not for them, and then no program runs with the rights of its owner.
fn rights(entry: &Entry) -> (u32, u32, u32) {
    const PEOPLE: u32 = 1000;
    if entry.uid < PEOPLE && entry.gid < PEOPLE { (entry.mode, entry.uid, entry.gid) } else { (entry.mode & 0o1777, 0, 0) }
}

pub struct Unpacked {
    /// Lines for the database.
    pub record: String,
    pub messages: Vec<String>,
}

/// Unpack the data of `package`, which starts at `offset` of the file at `from`.
/// If that fails, the files that were not there before are removed again.
pub fn unpack(from: &str, offset: u64, package: &Package, old: Option<&Package>, owners: &BTreeMap<String, &str>) -> Result<Unpacked, String> {
    let mut added = Vec::new();
    let result = unpack_to(from, offset, package, old, owners, &mut added);
    if result.is_err() {
        for path in added.iter().rev() { if rt::unlink(path) < 0 { rt::rmdir(path); } }
    }
    result
}

fn unpack_to(from: &str, offset: u64, package: &Package, old: Option<&Package>, owners: &BTreeMap<String, &str>, added: &mut Vec<String>) -> Result<Unpacked, String> {
    let before: BTreeMap<String, &str> = old.map(|p| listing(p.record).into_iter().map(|f| (f.path, f.checksum)).collect()).unwrap_or_default();
    let mut dirs: BTreeMap<String, (u32, String)> = BTreeMap::new();
    let mut messages = Vec::new();
    let mut buf = alloc::vec![0u8; 256 * 1024];
    let mut tar = Tar::new(Unpack::new(from, offset, true)?);
    while let Some(entry) = tar.next()? {
        if entry.path.trim_start_matches("./").is_empty() { continue; }
        let path = place(&entry.path).ok_or_else(|| format!("it has a file with a strange name: {}", entry.path))?;
        let (dir, name) = path.rsplit_once('/').unwrap();
        if entry.kind == Kind::Dir {
            if !files::is_dir(&path) {
                files::make_dirs(&path)?;
                let (mode, uid, gid) = rights(&entry);
                rt::chown(&path, uid, gid);
                rt::chmod(&path, mode as u16);
                added.push(path.clone());
            }
            dirs.entry(path[1..].to_string()).or_default().0 = entry.mode;
            continue;
        }
        if entry.kind == Kind::Other {
            messages.push(format!("left out {path}: devices cannot be created"));
            continue;
        }
        if let Some(owner) = owners.get(&path) && *owner != package.name
            && !package.replaces.split_ascii_whitespace().any(|r| crate::index::Need::parse(r).name == *owner) {
            messages.push(format!("left {path} as it is: it belongs to {owner}"));
            continue;
        }
        if files::is_dir(&path) && rt::lstat_mode(&path).is_some_and(|m| m & 0o170000 == 0o040000) {
            return Err(format!("{path} is a directory here"));
        }
        files::make_dirs(if dir.is_empty() { "/" } else { dir })?;
        // Settings that were changed here stay; the new ones go next to them.
        let keep = path.starts_with("/etc/") && entry.kind == Kind::File && files::exists(&path)
            && before.get(&path).is_none_or(|sum| changed(&path, sum));
        let last = if keep { format!("{path}.apk-new") } else { path.clone() };
        let there = files::exists(&last);
        let new = format!("{dir}/.pkg-new");
        rt::unlink(&new);
        let sum = write_entry(&mut tar, &entry, &new, &mut buf).inspect_err(|_| { rt::unlink(&new); })?;
        files::rename(&new, &last)?;
        // Renaming one name of a file over another name of it does nothing.
        if entry.kind == Kind::HardLink { rt::unlink(&new); }
        if !there { added.push(last.clone()); }
        if keep { messages.push(format!("kept your {path}; the new one is {last}")); }

        // Also the directories above that the archive does not list, to remove them later.
        let listed = dir.trim_start_matches('/');
        for (end, _) in listed.match_indices('/') { dirs.entry(listed[..end].to_string()).or_insert((0o755, String::new())); }
        let files = &mut dirs.entry(dir.trim_start_matches('/').to_string()).or_insert((0o755, String::new())).1;
        files.push_str(&format!("R:{name}\n"));
        let usual = if entry.kind == Kind::Link { 0o777 } else { 0o644 };
        let (mode, uid, gid) = rights(&entry);
        if (mode, uid, gid) != (usual, 0, 0) { files.push_str(&format!("a:{uid}:{gid}:{mode:o}\n")); }
        files.push_str(&format!("Z:{sum}\n"));
    }
    let mut record = String::new();
    for (dir, (mode, files)) in dirs {
        record.push_str(&format!("F:{dir}\n"));
        if mode != 0o755 && mode != 0 { record.push_str(&format!("M:0:0:{mode:o}\n")); }
        record.push_str(&files);
    }
    Ok(Unpacked { record, messages })
}

/// Write a file or link as `new`, and return its checksum.
fn write_entry(tar: &mut Tar, entry: &Entry, new: &str, buf: &mut [u8]) -> Result<String, String> {
    match entry.kind {
        Kind::Link => {
            files::symlink(&entry.target, new)?;
            Ok(checksum(&Sha1::digest(entry.target.as_bytes())))
        }
        Kind::HardLink => {
            let target = place(&entry.target).ok_or("it has a strange link")?;
            files::link(&target, new)?;
            Ok(checksum(&hash::<Sha1>(new, 0, u64::MAX)?))
        }
        _ => {
            let mut file = File::open(new, CREATE)?;
            let mut hash = entry.sha1.is_none().then(Sha1::new);
            loop {
                // Whole buffers: the disk is fastest with large writes.
                let mut n = 0;
                while n < buf.len() {
                    match tar.read(&mut buf[n..])? { 0 => break, r => n += r }
                }
                if n == 0 { break; }
                if let Some(h) = &mut hash { h.update(&buf[..n]); }
                file.write(&buf[..n])?;
            }
            let (mode, uid, gid) = rights(entry);
            rt::fchown(file.fd, uid, gid); // first: it takes away setuid
            file.finish(mode, entry.time)?;
            Ok(checksum(&match hash { Some(h) => h.finalize().into(), None => entry.sha1.unwrap() }))
        }
    }
}

/// Remove a package's files, except those in `keep` and settings that were changed.
pub fn remove(package: &Package, keep: &dyn Fn(&str) -> bool) -> Vec<String> {
    let mut messages = Vec::new();
    let list = listing(package.record);
    for f in list.iter().filter(|f| !f.dir && !keep(&f.path)) {
        if f.path.starts_with("/etc/") && changed(&f.path, f.checksum) {
            messages.push(format!("kept {}: it was changed here", f.path));
        } else if files::exists(&f.path) {
            let r = rt::unlink(&f.path);
            if r < 0 { messages.push(format!("cannot remove {}: {}", f.path, files::reason(r))); }
        }
    }
    // Those that still have something in them stay.
    for d in list.iter().rev().filter(|f| f.dir) { rt::rmdir(&d.path); }
    messages
}

/// Write the database anew, with `record` in place of what it had for `name`.
pub fn save(installed: &mut BTreeMap<String, String>, name: &str, record: Option<String>) -> Result<(), String> {
    match record {
        Some(r) => { installed.insert(name.to_string(), r); }
        None => { installed.remove(name); }
    }
    files::make_dirs("/lib/apk/db")?;
    let mut text = String::new();
    for r in installed.values() {
        text.push_str(r.trim_end());
        text.push_str("\n\n");
    }
    files::replace(INSTALLED, &text)
}
