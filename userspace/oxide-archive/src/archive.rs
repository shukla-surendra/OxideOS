//! Alpine's archives: several gzip files back to back, which are parts of one
//! tar file. A package has three: signature, control (`.PKGINFO` and scripts)
//! and data. An index has the signature and the rest.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use miniz_oxide::inflate::stream::{InflateState, inflate};
use miniz_oxide::{DataFormat, MZError, MZFlush, MZStatus};
use sha2::Digest;

use crate::files::{File, READ};

const CHUNK: usize = 128 * 1024;

/// The unpacked bytes of one part, or of everything from there on.
pub struct Unpack {
    file: File,
    buf: Vec<u8>,
    at: usize,
    len: usize,
    /// Where in the file `buf` ends.
    offset: u64,
    state: Box<InflateState>,
    open: bool,
    to_end: bool,
}

impl Unpack {
    /// Unpack the part that starts at `offset`; with `to_end`, also those after it.
    pub fn new(path: &str, offset: u64, to_end: bool) -> Result<Self, String> {
        let mut file = File::open(path, READ)?;
        file.seek(offset)?;
        let mut u = Self { file, buf: alloc::vec![0; CHUNK], at: 0, len: 0, offset, open: false, to_end,
                           state: InflateState::new_boxed(DataFormat::Raw) };
        if !u.header()? { return Err("the archive is incomplete".to_string()); }
        Ok(u)
    }

    /// Position in the file; after the last byte of a part, where the next starts.
    pub fn position(&self) -> u64 { self.offset - (self.len - self.at) as u64 }

    fn more(&mut self) -> Result<bool, String> {
        if self.at < self.len { return Ok(true); }
        self.at = 0;
        self.len = self.file.read(&mut self.buf)?;
        self.offset += self.len as u64;
        Ok(self.len > 0)
    }

    fn byte(&mut self) -> Result<u8, String> {
        if !self.more()? { return Err("the archive is incomplete".to_string()); }
        self.at += 1;
        Ok(self.buf[self.at - 1])
    }

    /// Read a gzip header. `false` at the end of the file.
    fn header(&mut self) -> Result<bool, String> {
        if !self.more()? { return Ok(false); }
        let mut h = [0u8; 10];
        for b in &mut h { *b = self.byte()?; }
        if h[..3] != [0x1f, 0x8b, 8] { return Err("this is not a gzip archive".to_string()); }
        let flags = h[3];
        if flags & 4 != 0 {
            let n = self.byte()? as usize | (self.byte()? as usize) << 8;
            for _ in 0..n { self.byte()?; }
        }
        for text in [8, 16] {
            if flags & text != 0 { while self.byte()? != 0 {} }
        }
        if flags & 2 != 0 { self.byte()?; self.byte()?; }
        self.state.reset(DataFormat::Raw);
        self.open = true;
        Ok(true)
    }

    /// 0 at the end.
    pub fn read(&mut self, out: &mut [u8]) -> Result<usize, String> {
        while self.open {
            let more = self.more()?;
            let r = inflate(&mut self.state, &self.buf[self.at..self.len], out, MZFlush::None);
            self.at += r.bytes_consumed;
            match r.status {
                Ok(MZStatus::StreamEnd) => {
                    for _ in 0..8 { self.byte()?; } // CRC and size; the hashes cover them
                    self.open = false;
                    if self.to_end { self.header()?; }
                }
                Ok(_) | Err(MZError::Buf) => {
                    if r.bytes_written == 0 && !more { return Err("the archive is incomplete".to_string()); }
                }
                Err(_) => return Err("the archive is damaged".to_string()),
            }
            if r.bytes_written > 0 { return Ok(r.bytes_written); }
        }
        Ok(0)
    }

    /// Read to the end and return the position there.
    pub fn skip(&mut self) -> Result<u64, String> {
        let mut out = alloc::vec![0u8; CHUNK];
        while self.read(&mut out)? > 0 {}
        Ok(self.position())
    }

    fn read_all(&mut self, out: &mut [u8]) -> Result<usize, String> {
        let mut n = 0;
        while n < out.len() {
            match self.read(&mut out[n..])? { 0 => break, r => n += r }
        }
        Ok(n)
    }
}

#[derive(PartialEq, Clone, Copy)]
pub enum Kind { File, HardLink, Link, Dir, Other }

pub struct Entry {
    pub path: String,
    pub target: String,
    pub kind: Kind,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub time: u64,
    pub size: u64,
    /// SHA-1 of the contents, if the archive says it.
    pub sha1: Option<[u8; 20]>,
}

pub struct Tar { from: Unpack, left: u64, padding: u64 }

fn field(bytes: &[u8]) -> Result<String, String> {
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    core::str::from_utf8(&bytes[..end]).map(|s| s.to_string()).map_err(|_| "a file name in the archive is not text".to_string())
}

/// A number: octal digits, or binary if the first bit is set.
fn numeric(bytes: &[u8]) -> u64 {
    if bytes[0] & 0x80 != 0 {
        return bytes[1..].iter().fold((bytes[0] & 0x7f) as u64, |n, b| n << 8 | *b as u64);
    }
    bytes.iter().filter(|b| (b'0'..=b'7').contains(b)).fold(0, |n, b| n << 3 | (b - b'0') as u64)
}

impl Tar {
    pub fn new(from: Unpack) -> Self { Self { from, left: 0, padding: 0 } }

    /// The contents of the current entry; 0 at its end.
    pub fn read(&mut self, out: &mut [u8]) -> Result<usize, String> {
        let n = out.len().min(self.left as usize);
        if n == 0 { return Ok(0); }
        match self.from.read(&mut out[..n])? {
            0 => Err("the archive is incomplete".to_string()),
            n => { self.left -= n as u64; Ok(n) }
        }
    }

    /// The current entry as a whole, for small ones.
    pub fn contents(&mut self) -> Result<Vec<u8>, String> {
        if self.left > 64 << 20 { return Err("the archive is damaged".to_string()); }
        let mut out = alloc::vec![0; self.left as usize];
        let n = self.from.read_all(&mut out)?;
        self.left -= n as u64;
        if self.left > 0 { Err("the archive is incomplete".to_string()) } else { Ok(out) }
    }

    pub fn next(&mut self) -> Result<Option<Entry>, String> {
        let (mut path, mut target, mut sha1) = (None, None, None);
        loop {
            let mut skip = self.left + self.padding;
            let mut h = [0u8; 512];
            while skip > 0 {
                let n = skip.min(512) as usize;
                if self.from.read_all(&mut h[..n])? < n { return Err("the archive is incomplete".to_string()); }
                skip -= n as u64;
            }
            (self.left, self.padding) = (0, 0);
            // The end is an empty block, or in all but the last part just the end.
            match self.from.read_all(&mut h)? {
                0 => return Ok(None),
                512 => {}
                _ => return Err("the archive is incomplete".to_string()),
            }
            if h == [0; 512] { return Ok(None); }
            let sum: u64 = h.iter().enumerate().map(|(i, b)| if (148..156).contains(&i) { 32 } else { *b as u64 }).sum();
            if sum != numeric(&h[148..156]) { return Err("the archive is damaged".to_string()); }

            let size = numeric(&h[124..136]);
            let kind = h[156];
            // Only files have contents; a link may still state a size.
            self.left = if (b'1'..=b'6').contains(&kind) { 0 } else { size };
            self.padding = self.left.wrapping_neg() % 512;
            match kind {
                b'x' => {
                    let records = self.contents()?;
                    let mut rest = &records[..];
                    // "<length> <key>=<value>\n"
                    while let Some(space) = rest.iter().position(|b| *b == b' ') {
                        let len: usize = core::str::from_utf8(&rest[..space]).ok().and_then(|s| s.parse().ok()).unwrap_or(0);
                        if len <= space + 1 || len > rest.len() { return Err("the archive is damaged".to_string()); }
                        let record = core::str::from_utf8(&rest[space + 1..len - 1]).unwrap_or("");
                        match record.split_once('=') {
                            Some(("path", v)) => path = Some(v.to_string()),
                            Some(("linkpath", v)) => target = Some(v.to_string()),
                            Some(("APK-TOOLS.checksum.SHA1", v)) => sha1 = from_hex(v),
                            _ => {}
                        }
                        rest = &rest[len..];
                    }
                    continue;
                }
                b'L' => { path = Some(field(&self.contents()?)?); continue; }
                b'K' => { target = Some(field(&self.contents()?)?); continue; }
                b'g' => continue,
                _ => {}
            }
            let mut name = field(&h[..100])?;
            if h[257..262] == *b"ustar" && h[345] != 0 { name = format!("{}/{}", field(&h[345..500])?, name); }
            return Ok(Some(Entry {
                path: path.unwrap_or(name),
                target: match target { Some(t) => t, None => field(&h[157..257])? },
                kind: match kind { 0 | b'0' | b'7' => Kind::File, b'1' => Kind::HardLink, b'2' => Kind::Link, b'5' => Kind::Dir, _ => Kind::Other },
                mode: numeric(&h[100..108]) as u32 & 0o7777,
                uid: numeric(&h[108..116]) as u32,
                gid: numeric(&h[116..124]) as u32,
                time: numeric(&h[136..148]),
                size,
                sha1,
            }));
        }
    }
}

fn from_hex(text: &str) -> Option<[u8; 20]> {
    let mut out = [0; 20];
    if text.len() != 40 || !text.is_ascii() { return None; }
    for (i, b) in out.iter_mut().enumerate() { *b = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()?; }
    Some(out)
}

/// The hash of the bytes `from..to` of a file.
pub fn hash<D: Digest>(path: &str, from: u64, to: u64) -> Result<Vec<u8>, String> {
    let mut file = File::open(path, READ)?;
    file.seek(from)?;
    let (mut hash, mut left, mut buf) = (D::new(), to.saturating_sub(from), alloc::vec![0u8; CHUNK]);
    while left > 0 {
        let want = left.min(CHUNK as u64) as usize;
        let n = file.read(&mut buf[..want])?;
        if n == 0 { break; }
        hash.update(&buf[..n]);
        left -= n as u64;
    }
    Ok(hash.finalize().to_vec())
}
