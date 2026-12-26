//! Reading and writing files, with errors in words.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use oxide_rt as rt;

pub const READ: u32 = 0;
pub const CREATE: u32 = 0x1 | 0x40 | 0x200;

pub fn reason(error: i64) -> &'static str {
    match -error {
        1 | 13 => "not allowed",
        2 | 7 => "not found",
        5 => "the disk reports an error",
        12 => "out of memory",
        17 => "it is there already",
        20 => "part of the path is not a directory",
        21 => "it is a directory",
        28 => "the disk is full",
        30 => "the disk cannot be written to",
        36 => "the name is too long",
        40 => "too many links",
        _ => "it did not work",
    }
}

fn check(result: i64, what: &str, path: &str) -> Result<i64, String> {
    if result >= 0 { Ok(result) } else { Err(format!("cannot {what} {path}: {} ({result})", reason(result))) }
}

/// An open file, closed when it is dropped.
pub struct File { pub fd: i32, path: String }

impl File {
    pub fn open(path: &str, flags: u32) -> Result<Self, String> {
        let fd = check(rt::open(path, flags) as i64, if flags == READ { "open" } else { "create" }, path)? as i32;
        Ok(Self { fd, path: path.into() })
    }

    /// 0 at the end.
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        check(rt::read(self.fd, buf), "read", &self.path).map(|n| n as usize)
    }

    pub fn write(&mut self, mut data: &[u8]) -> Result<(), String> {
        while !data.is_empty() {
            match check(rt::write(self.fd, data), "write", &self.path)? {
                0 => return Err(format!("cannot write {}: the disk is full", self.path)),
                n => data = &data[n as usize..],
            }
        }
        Ok(())
    }

    pub fn seek(&mut self, offset: u64) -> Result<(), String> {
        check(rt::seek(self.fd, offset), "read", &self.path).map(|_| ())
    }

    pub fn finish(self, mode: u32, time: u64) -> Result<(), String> {
        check(rt::fchmod(self.fd, mode), "set the permissions of", &self.path)?;
        if time != 0 { rt::set_file_time(self.fd, time); }
        Ok(())
    }
}

impl Drop for File {
    fn drop(&mut self) { rt::close(self.fd); }
}

pub fn exists(path: &str) -> bool { rt::lstat_mode(path).is_some() }

pub fn is_dir(path: &str) -> bool {
    let mut st = rt::FileStat::zeroed();
    rt::stat(path, &mut st) >= 0 && st.is_dir()
}

pub fn read(path: &str) -> Result<Vec<u8>, String> {
    let mut file = File::open(path, READ)?;
    let mut out = Vec::new();
    let mut chunk = alloc::vec![0u8; 256 * 1024];
    loop {
        match file.read(&mut chunk)? {
            0 => return Ok(out),
            n => out.extend_from_slice(&chunk[..n]),
        }
    }
}

/// The text of a file; empty if it does not exist.
pub fn read_text(path: &str) -> Result<String, String> {
    if !exists(path) { return Ok(String::new()); }
    String::from_utf8(read(path)?).map_err(|_| format!("{path} is damaged"))
}

/// Replace a file in one step, so that it is never half written.
pub fn replace(path: &str, text: &str) -> Result<(), String> {
    let new = format!("{path}.new");
    let mut file = File::open(&new, CREATE)?;
    file.write(text.as_bytes())?;
    drop(file);
    rename(&new, path)
}

pub fn rename(from: &str, to: &str) -> Result<(), String> { check(rt::rename(from, to), "write", to).map(|_| ()) }
pub fn symlink(target: &str, path: &str) -> Result<(), String> { check(rt::symlink(target, path), "create the link", path).map(|_| ()) }
pub fn link(old: &str, new: &str) -> Result<(), String> { check(rt::link(old, new), "create the link", new).map(|_| ()) }

/// Make a directory and those above it.
pub fn make_dirs(path: &str) -> Result<(), String> {
    if is_dir(path) { return Ok(()); }
    if let Some((above, _)) = path.rsplit_once('/') && !above.is_empty() { make_dirs(above)?; }
    check(rt::mkdir(path), "make the directory", path).map(|_| ())
}
