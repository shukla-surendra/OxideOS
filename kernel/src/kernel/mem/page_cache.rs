//! Pages of disk files that programs map.
//!
//! Every program that maps a page of a file uses the same frame, found here by
//! inode and page number, so a library is in memory once however many programs
//! load it. A program that writes to a private mapping gets a copy of the page
//! first (copy on write). The frames stay after the last mapping is gone, until
//! memory runs low.
//!
//! `read` and `write` go through the file system's block cache. It tells this
//! one about every change; see also `overlay`.

extern crate alloc;
use alloc::{collections::BTreeMap, vec::Vec};
use super::paging_allocator as pa;

#[derive(Default)]
struct File {
    /// Frame of each page; 0 = not loaded. The cache has one hold on each.
    frames:  Vec<u64>,
    /// Programs may write to these pages directly, so that they can be newer
    /// than what the file system has.
    written: bool,
}

static mut FILES: BTreeMap<u32, File> = BTreeMap::new();

/// They belong to `smp::FILES`.
fn files() -> &'static mut BTreeMap<u32, File> { crate::kernel::smp::FILES.need(); unsafe { &mut *(&raw mut FILES) } }

pub fn get(inode: u32, page: u64) -> Option<u64> {
    files().get(&inode)?.frames.get(page as usize).copied().filter(|&f| f != 0)
}

/// Add a page. The caller's hold on the frame goes to the cache.
pub fn insert(inode: u32, page: u64, frame: u64) {
    let frames = &mut files().entry(inode).or_default().frames;
    let page = page as usize;
    if frames.len() <= page { frames.resize(page + 1, 0); }
    let old = core::mem::replace(&mut frames[page], frame);
    if old != 0 { pa::release_frame(old); }
}

/// A program is about to map pages of this file to write to them.
pub fn expect_writes(inode: u32) { files().entry(inode).or_default().written = true; }

/// Call `f` with each cached page of the `len` bytes at `pos`: its bytes that
/// are in the range, and where they are in the range.
fn each_page(file: &File, pos: u64, len: usize, mut f: impl FnMut(&mut [u8], usize)) {
    let end = pos + len as u64;
    for page in pos / 4096..end.div_ceil(4096).min(file.frames.len() as u64) {
        let frame = file.frames[page as usize];
        if frame == 0 { continue; }
        let (from, to) = (pos.max(page * 4096), end.min((page + 1) * 4096));
        let bytes = &mut pa::frame_bytes(frame)[(from - page * 4096) as usize..][..(to - from) as usize];
        f(bytes, (from - pos) as usize);
    }
}

/// `bytes` were written to the file at `pos`.
pub fn update(inode: u32, pos: u64, bytes: &[u8]) {
    let Some(file) = files().get(&inode) else { return };
    each_page(file, pos, bytes.len(), |page, at| {
        // They can come from this very page.
        unsafe { core::ptr::copy(bytes[at..].as_ptr(), page.as_mut_ptr(), page.len()); }
    });
}

/// `buf` was read from the file at `pos`; put in what programs wrote since.
pub fn overlay(inode: u32, pos: u64, buf: &mut [u8]) {
    let Some(file) = files().get(&inode).filter(|f| f.written) else { return };
    each_page(file, pos, buf.len(), |page, at| {
        unsafe { core::ptr::copy(page.as_ptr(), buf[at..].as_mut_ptr(), page.len()); }
    });
}

/// Whether `overlay` may have something to do.
pub fn is_newer(inode: u32) -> bool { files().get(&inode).is_some_and(|f| f.written) }

/// The file was cut to `len` bytes, or made longer.
pub fn truncate(inode: u32, len: u64) {
    let Some(file) = files().get_mut(&inode) else { return };
    let keep = len.div_ceil(4096) as usize;
    if file.frames.len() < keep { return; }
    for frame in file.frames.drain(keep..) {
        if frame != 0 { pa::release_frame(frame); }
    }
    if len % 4096 != 0 && file.frames[keep - 1] != 0 {
        pa::frame_bytes(file.frames[keep - 1])[(len % 4096) as usize..].fill(0);
    }
}

/// The file is gone; its inode may become another one.
pub fn forget(inode: u32) {
    truncate(inode, 0);
    files().remove(&inode);
}

/// Another disk was mounted.
pub fn clear() {
    while let Some((&inode, _)) = files().first_key_value() { forget(inode); }
}

/// Free up to `count` pages that no program has mapped.
pub fn reclaim(count: usize) {
    let mut freed = 0;
    for file in files().values_mut() {
        for frame in &mut file.frames {
            if freed == count { return; }
            if *frame != 0 && pa::frame_holds(*frame) == 1 {
                pa::release_frame(*frame);
                *frame = 0;
                freed += 1;
            }
        }
    }
}
