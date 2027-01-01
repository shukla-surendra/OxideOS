//! The file of a program that is to be started.
//!
//! One on the disk is not read as a whole: Chromium has 275 MB, of which it uses a part,
//! and each of its processes starts it anew. `elf_loader.rs` maps what can be mapped.

extern crate alloc;
use alloc::{borrow::Cow, vec};

use crate::kernel::fs::ext2;
use super::mmap::Backing;

pub enum Binary<'a> {
    Bytes(Cow<'a, [u8]>),
    /// Open on the disk, by the driver's number.
    File { file: i32, len: u64 },
}

impl Binary<'_> {
    /// The file at `path` of the disk. Nobody can write to it while it runs.
    pub fn on_disk(path: &str) -> Option<Self> {
        let file = unsafe { ext2::open_program(path.as_bytes()) };
        (file >= 0).then(|| Binary::File { file: file as i32, len: unsafe { ext2::size_of(file as i32) } })
    }

    /// Mode, user and group of a file on the disk.
    pub fn owner(&self) -> Option<(u32, u32, u32)> {
        let Binary::File { file, .. } = self else { return None };
        unsafe { ext2::fstat(*file) }.map(|st| (st.mode as u32, st.uid, st.gid))
    }

    pub fn len(&self) -> u64 { match self { Binary::Bytes(b) => b.len() as u64, Binary::File { len, .. } => *len } }

    /// `len` bytes from `at`, if there are as many. For little: they are copied into the
    /// kernel's own memory.
    pub fn read(&self, at: u64, len: u64) -> Option<Cow<'_, [u8]>> {
        let end = at.checked_add(len).filter(|&end| end <= self.len())?;
        match self {
            Binary::Bytes(b) => Some(Cow::Borrowed(&b[at as usize..end as usize])),
            Binary::File { file, .. } => {
                let mut bytes = vec![0; len as usize];
                let mut done = 0;
                while done < bytes.len() {
                    let n = unsafe { ext2::read_at(*file, at + done as u64, &mut bytes[done..]) };
                    if n <= 0 { return None; }
                    done += n as usize;
                }
                Some(Cow::Owned(bytes))
            }
        }
    }

    /// Call `f` with the `len` bytes from `at`, a piece after the other, and where each is.
    pub fn each_piece(&self, at: u64, len: u64, mut f: impl FnMut(u64, &[u8])) -> Option<()> {
        const PIECE: u64 = 64 * 1024;
        for from in (0..len).step_by(PIECE as usize) { f(from, &*self.read(at + from, PIECE.min(len - from))?); }
        Some(())
    }

    /// For mapping it, from its page `page`.
    pub fn backing(&self, page: u64) -> Option<Backing> {
        match self { Binary::File { file, .. } => Some(Backing::File { file: *file, page, shared: false }), _ => None }
    }
}

impl Drop for Binary<'_> {
    fn drop(&mut self) { if let Binary::File { file, .. } = self { unsafe { ext2::close(*file); } } }
}
