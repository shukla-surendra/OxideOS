//! Images on the disk: `/var/lib/oci/images/<name>/` has `root`, with all the
//! files, `config`, what the image says about running it, and `about`.
//!
//! A container's files are links to those of its image. The kernel makes a copy
//! when one is changed, so a container takes little room and is made quickly.

use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use oxide_archive::archive::{Entry, Kind, Tar, Unpack};
use oxide_archive::files::{self, CREATE, File};
use oxide_rt::{self as rt, println};

use crate::registry::{Reference, Registry};
use crate::sys;

pub const IMAGES: &str = "/var/lib/oci/images";
/// Where the layers are to be found while a container unpacks them.
const LAYERS: &str = "/.oci-layers";

pub struct Image { pub dir: String }

impl Image {
    /// `about` is written last, so what has none is not complete.
    pub fn find(name: &Reference) -> Option<Self> {
        let dir = format!("{IMAGES}/{}", name.name().replace('/', "_"));
        files::exists(&format!("{dir}/about")).then_some(Self { dir })
    }
    pub fn root(&self) -> String { format!("{}/root", self.dir) }
    pub fn config(&self) -> Result<String, String> { files::read_text(&format!("{}/config", self.dir)) }
}

pub fn megabytes(bytes: u64) -> String { format!("{}.{} MB", bytes / 1_000_000, bytes / 100_000 % 10) }

pub fn pull(name: &Reference) -> Result<Image, String> {
    println!("Getting {} from {}", name.short(), name.registry);
    let mut registry = Registry::new(name);
    let manifest = registry.manifest()?;
    let dir = format!("{IMAGES}/{}", name.name().replace('/', "_"));
    let about = format!("{}\n{}\n{}\n", name.short(), manifest.digest, manifest.layers.iter().map(|l| l.size).sum::<u64>());
    if files::read_text(&format!("{dir}/about"))? == about {
        println!("It is here already, and up to date.");
        return Ok(Image { dir });
    }
    let config = registry.config(&manifest)?;
    // Containers keep the old files, which they have links to.
    let new = format!("{IMAGES}/.new");
    sys::remove_all(&new);
    files::make_dirs(&format!("{new}/root"))?;
    files::make_dirs(&format!("{new}/layers"))?;
    let result = (|| {
        for (i, layer) in manifest.layers.iter().enumerate() {
            println!("[{}/{}] {}", i + 1, manifest.layers.len(), megabytes(layer.size));
            let path = format!("{new}/layers/{i}");
            registry.layer(layer, &path)?;
            unpack_apart(&new, i)?;
            rt::unlink(&path);
        }
        files::replace(&format!("{new}/config"), &config)?;
        rt::rmdir(&format!("{new}/layers"));
        sys::remove_all(&dir);
        files::rename(&new, &dir)?;
        files::replace(&format!("{dir}/about"), &about)
    })();
    if let Err(e) = result { sys::remove_all(&new); return Err(e); }
    rt::sync();
    println!("Done.");
    Ok(Image { dir })
}

/// Unpack a layer in a process that has the image as its root. Links in it can
/// lead anywhere, but from there not out of the image.
fn unpack_apart(dir: &str, layer: usize) -> Result<(), String> {
    match rt::fork() {
        0 => {
            let spec = format!("root\t{dir}/root\nmount\t{dir}/layers\t{LAYERS}");
            let r = sys::enter(&spec);
            let result = if r < 0 { Err(format!("cannot make a container ({r})")) } else { unpack(&format!("{LAYERS}/{layer}")) };
            if let Err(e) = &result { println!("oci: {e}"); }
            rt::exit(result.is_err() as i32)
        }
        pid if pid > 0 => if rt::waitpid(pid as u32) == 0 { Ok(()) } else { Err("the image cannot be unpacked".to_string()) },
        _ => Err("cannot start a process".to_string()),
    }
}

/// The path of an entry, which must not lead up.
fn place(path: &str) -> Option<String> {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    if parts.contains(&"..") { None } else { Some(format!("/{}", parts.join("/"))) }
}

fn is_real_dir(path: &str) -> bool { rt::lstat_mode(path).is_some_and(|m| m & 0o170000 == 0o040000) }

fn unpack(layer: &str) -> Result<(), String> {
    let mut tar = Tar::new(Unpack::new(layer, 0, true)?);
    let mut buf = alloc::vec![0u8; 256 * 1024];
    let mut here: BTreeSet<String> = BTreeSet::new(); // what this layer has brought
    let mut left_out = 0;
    while let Some(entry) = tar.next()? {
        let path = place(&entry.path).ok_or_else(|| format!("the image has a file with a strange name: {}", entry.path))?;
        let (dir, name) = path.rsplit_once('/').unwrap();
        if name.is_empty() || path == LAYERS || path.starts_with("/.oci-layers/") { continue; }
        // `.wh.name`: `name` of the layers below is not there any more.
        if name == ".wh..wh..opq" {
            for (name, _) in sys::list(if dir.is_empty() { "/" } else { dir }) {
                let old = format!("{dir}/{name}");
                if !here.contains(&old) && old != LAYERS { sys::remove_all(&old); }
            }
            continue;
        }
        if let Some(gone) = name.strip_prefix(".wh.") {
            if !gone.is_empty() && gone != "." && gone != ".." { sys::remove_all(&format!("{dir}/{gone}")); }
            continue;
        }
        if !dir.is_empty() { files::make_dirs(dir)?; }
        for (end, _) in path.match_indices('/').skip(1) { here.insert(path[..end].to_string()); }
        here.insert(path.clone());
        write_entry(&mut tar, &entry, &path, &mut buf, &mut left_out)?;
    }
    if left_out > 0 { println!("  left out {left_out} devices, which cannot be created"); }
    Ok(())
}

fn write_entry(tar: &mut Tar, entry: &Entry, path: &str, buf: &mut [u8], left_out: &mut usize) -> Result<(), String> {
    if entry.kind == Kind::Dir {
        if !is_real_dir(path) {
            rt::unlink(path);
            files::make_dirs(path)?;
        }
        sys::chown(path, entry.uid, entry.gid);
        rt::chmod(path, entry.mode as u16);
        return Ok(());
    }
    if files::exists(path) { sys::remove_all(path); }
    match entry.kind {
        Kind::Link => files::symlink(&entry.target, path),
        Kind::HardLink => files::link(&place(&entry.target).ok_or("the image has a strange link")?, path),
        Kind::Other => { *left_out += 1; Ok(()) }
        _ => {
            let mut file = File::open(path, CREATE)?;
            loop {
                // Whole buffers: the disk is fastest with large writes.
                let mut n = 0;
                while n < buf.len() {
                    match tar.read(&mut buf[n..])? { 0 => break, r => n += r }
                }
                if n == 0 { break; }
                file.write(&buf[..n])?;
            }
            sys::fchown(file.fd, entry.uid, entry.gid);
            sys::share(file.fd);
            file.finish(entry.mode, entry.time)
        }
    }
}

/// Give a new container the files of an image. `from` and `to` are trees of
/// real directories, as links are made anew and never followed.
pub fn copy_tree(from: &str, to: &str) -> Result<(), String> {
    for (name, kind) in sys::list(from) {
        let (old, new) = (format!("{from}/{name}"), format!("{to}/{name}"));
        match kind {
            sys::DIR => {
                files::make_dirs(&new)?;
                copy_tree(&old, &new)?;
                if let Some((mode, uid, gid)) = sys::owner(&old) {
                    if (uid, gid) != (0, 0) { sys::chown(&new, uid, gid); }
                    if mode != 0o755 { rt::chmod(&new, mode as u16); }
                }
            }
            sys::LINK => files::symlink(&sys::read_link(&old).ok_or_else(|| format!("cannot read {old}"))?, &new)?,
            sys::FILE => files::link(&old, &new)?,
            _ => {}
        }
    }
    Ok(())
}

/// All images: name, hash, size to download, directory.
pub fn all() -> Vec<(String, String, u64, String)> {
    sys::list(IMAGES).into_iter().filter_map(|(name, _)| {
        let dir = format!("{IMAGES}/{name}");
        let about = files::read_text(&format!("{dir}/about")).ok()?;
        let mut lines = about.lines();
        Some((lines.next()?.to_string(), lines.next()?.to_string(), lines.next()?.parse().ok()?, dir))
    }).collect()
}
