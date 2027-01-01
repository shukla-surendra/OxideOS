//! What each part of a program's `mmap` area is for.
//!
//! The table holds one entry for every stretch of addresses with the same
//! rights and the same contents, sorted by address. Neighbours that continue
//! each other are merged, so a program that maps and unmaps all day keeps a
//! short table. Mapping something only adds an entry here: `vm.rs` gives a page
//! its memory when the program first touches it.
//!
//! Position-independent programs, the dynamic linker and the first thread's
//! stack are in this area too.

extern crate alloc;
use alloc::vec::Vec;

const PAGE: u64 = 4096;

/// First address handed out by `mmap`. Below are programs linked to a fixed
/// address, the heap (`brk`) and shared memory segments.
pub const BASE: u64 = 0x10_0000_0000;
pub const LIMIT: u64 = 0x7F00_0000_0000;

/// Most entries a process can have; Linux has the same limit.
const MAX_REGIONS: usize = 65530;

/// Where the contents of a page come from.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Backing {
    /// Zeros.
    Anonymous,
    /// An open file on the disk, by the driver's number, and the page of the
    /// file that the region starts with. What is written to a `shared` one
    /// goes to the file.
    File { file: i32, page: u64, shared: bool },
    /// The same for a file in memory (`kobj.rs`).
    Memory { id: i32, page: u64, shared: bool },
}

impl Backing {
    /// The same thing, `pages` pages further on.
    pub fn skip(self, pages: u64) -> Self {
        match self {
            Backing::Anonymous => self,
            Backing::File { file, page, shared } => Backing::File { file, page: page + pages, shared },
            Backing::Memory { id, page, shared } => Backing::Memory { id, page: page + pages, shared },
        }
    }

    pub fn is_shared(self) -> bool {
        matches!(self, Backing::File { shared: true, .. } | Backing::Memory { shared: true, .. })
    }
}

/// What the program may do with the pages of a region.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Access {
    /// Anything at all.
    pub any:     bool,
    pub write:   bool,
    pub execute: bool,
}

impl Access {
    pub const ALL: Self = Self { any: true, write: true, execute: true };
    pub const DATA: Self = Self { any: true, write: true, execute: false };
}

/// Every region has a hold on the file behind it.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Region { pub start: u64, pub end: u64, pub access: Access, pub backing: Backing }

impl Region {
    /// The backing of the page at `addr`.
    pub fn backing_at(&self, addr: u64) -> Backing { self.backing.skip((addr - self.start) / PAGE) }

    fn part(&self, start: u64, end: u64) -> Self {
        Self { start, end, access: self.access, backing: self.backing_at(start) }
    }

    fn continues(&self, before: &Self) -> bool {
        before.end == self.start && before.access == self.access && before.backing_at(before.end) == self.backing
    }
}

#[cfg(not(test))]
mod holds {
    use super::Backing;
    use crate::kernel::{ext2, kobj};
    pub fn add(b: Backing) {
        match b {
            Backing::Anonymous => {}
            Backing::File { file, .. } => unsafe { ext2::addref(file) },
            Backing::Memory { id, .. } => kobj::addref(id),
        }
    }
    pub fn drop(b: Backing) {
        match b {
            Backing::Anonymous => {}
            Backing::File { file, .. } => unsafe { ext2::close(file); },
            Backing::Memory { id, .. } => kobj::release(id),
        }
    }
}

/// Dropping the table gives up its holds.
pub struct MmapTable {
    regions: Vec<Region>,
    /// Where the search for a free address begins: another one in every process, so that
    /// nobody can tell where things are.
    pub from: u64,
    /// The page with the code that returns from a signal handler.
    pub sigpage: u64,
    /// End of the first thread's stack.
    pub stack_end: u64,
}

impl MmapTable {
    pub const fn new() -> Self { Self { regions: Vec::new(), from: BASE, sigpage: 0, stack_end: LIMIT } }

    /// The same regions for a forked process.
    pub fn duplicate(&self) -> Self {
        for r in &self.regions { holds::add(r.backing); }
        Self { regions: self.regions.clone(), ..*self }
    }

    pub fn regions(&self) -> &[Region] { &self.regions }

    /// Index of the first region that ends after `addr`.
    fn first_after(&self, addr: u64) -> usize { self.regions.partition_point(|r| r.end <= addr) }

    pub fn find(&self, addr: u64) -> Option<Region> {
        self.regions.get(self.first_after(addr)).filter(|r| r.start <= addr).copied()
    }

    /// The lowest free address with room for `pages` pages, if possible one after `from`.
    pub fn find_free(&self, pages: u64) -> Option<u64> {
        let len = pages.checked_mul(PAGE).filter(|&l| l > 0)?;
        let first_after = |from: u64| {
            let mut start = from;
            for r in &self.regions[self.first_after(from)..] {
                if r.start.saturating_sub(start) >= len { break; }
                start = r.end;
            }
            (start.checked_add(len)? <= LIMIT).then_some(start)
        };
        first_after(self.from).or_else(|| first_after(BASE))
    }

    /// Whether `pages` pages at `addr` are inside the area and all free.
    pub fn is_free(&self, addr: u64, pages: u64) -> bool {
        Self::range(addr, pages).is_some_and(|(start, end)| {
            self.regions.get(self.first_after(start)).is_none_or(|r| r.start >= end)
        })
    }

    /// The addresses of `pages` pages at `addr`, if the area contains them.
    pub fn range(addr: u64, pages: u64) -> Option<(u64, u64)> {
        let end = addr.checked_add(pages.checked_mul(PAGE)?)?;
        (addr % PAGE == 0 && addr >= BASE && end > addr && end <= LIMIT).then_some((addr, end))
    }

    /// Put a region in place of whatever is there, with a hold of its own on
    /// its backing. False if that is outside the area or the table is full.
    pub fn insert(&mut self, addr: u64, pages: u64, access: Access, backing: Backing) -> bool {
        let Some((start, end)) = Self::range(addr, pages) else { return false };
        if self.regions.len() + 2 > MAX_REGIONS { return false; }
        self.remove(start, end);
        holds::add(backing);
        let at = self.first_after(start);
        self.regions.insert(at, Region { start, end, access, backing });
        self.merge(at, at + 1);
        true
    }

    /// `insert` at the lowest free address.
    pub fn place(&mut self, pages: u64, access: Access, backing: Backing) -> Option<u64> {
        let addr = self.find_free(pages)?;
        self.insert(addr, pages, access, backing).then_some(addr)
    }

    /// Make `addr` a boundary between regions, if it is inside one.
    fn split(&mut self, addr: u64) {
        let at = self.first_after(addr);
        let Some(&r) = self.regions.get(at) else { return };
        if r.start >= addr { return; }
        holds::add(r.backing);
        self.regions[at] = r.part(r.start, addr);
        self.regions.insert(at + 1, r.part(addr, r.end));
    }

    /// Merge the regions `first` to `last` with those before them.
    fn merge(&mut self, first: usize, last: usize) {
        for at in (first.max(1)..=last).rev() {
            if at >= self.regions.len() || !self.regions[at].continues(&self.regions[at - 1]) { continue; }
            let r = self.regions.remove(at);
            self.regions[at - 1].end = r.end;
            holds::drop(r.backing);
        }
    }

    /// Forget everything in `[start, end)`.
    pub fn remove(&mut self, start: u64, end: u64) {
        self.split(start);
        self.split(end);
        let (first, last) = (self.first_after(start), self.first_after(end));
        // `first_after(end)` is the one that starts at `end`, or a later one.
        for r in self.regions.drain(first..last) { holds::drop(r.backing); }
    }

    /// Change what the program may do in `[start, end)`. False if there are
    /// gaps; the rest is changed all the same.
    pub fn protect(&mut self, start: u64, end: u64, access: Access) -> bool {
        self.split(start);
        self.split(end);
        let (first, last) = (self.first_after(start), self.first_after(end));
        let mut covered = 0;
        for r in &mut self.regions[first..last] {
            r.access = access;
            covered += r.end - r.start;
        }
        self.merge(first, last);
        covered == end - start
    }
}

impl Drop for MmapTable {
    fn drop(&mut self) {
        for r in &self.regions { holds::drop(r.backing); }
    }
}

#[cfg(test)]
mod holds {
    use super::Backing;
    use std::cell::Cell;
    thread_local!(pub static COUNT: Cell<i32> = const { Cell::new(0) });
    pub fn add(b: Backing) { if b != Backing::Anonymous { COUNT.set(COUNT.get() + 1) } }
    pub fn drop(b: Backing) { if b != Backing::Anonymous { COUNT.set(COUNT.get() - 1) } }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: Access = Access { any: false, write: false, execute: false };
    fn file(page: u64) -> Backing { Backing::File { file: 80, page, shared: false } }
    fn ranges(t: &MmapTable) -> Vec<(u64, u64)> {
        t.regions().iter().map(|r| ((r.start - BASE) / PAGE, (r.end - BASE) / PAGE)).collect()
    }

    #[test]
    fn neighbours_merge_and_space_is_reused() {
        let mut t = MmapTable::new();
        let mut place = |t: &mut MmapTable, pages| t.place(pages, Access::DATA, Backing::Anonymous).unwrap();
        let a = place(&mut t, 4);
        let b = place(&mut t, 2);
        let c = place(&mut t, 1);
        assert_eq!((a, b, c), (BASE, BASE + 4 * PAGE, BASE + 6 * PAGE));
        assert_eq!(ranges(&t), [(0, 7)]);
        t.remove(b, b + 2 * PAGE);
        assert_eq!(ranges(&t), [(0, 4), (6, 7)]);
        assert_eq!(t.find_free(3), Some(c + PAGE)); // too big for the hole
        assert_eq!(place(&mut t, 2), b);
        assert_eq!(ranges(&t), [(0, 7)]);
    }

    #[test]
    fn parts_of_a_file_keep_their_place() {
        let mut t = MmapTable::new();
        assert!(t.insert(BASE, 10, Access::DATA, file(5)));
        assert!(t.protect(BASE + 3 * PAGE, BASE + 6 * PAGE, NONE));
        assert_eq!(ranges(&t), [(0, 3), (3, 6), (6, 10)]);
        assert_eq!(t.regions()[2].backing, file(11));
        assert_eq!(t.find(BASE + 7 * PAGE + 5).unwrap().backing_at(BASE + 7 * PAGE), file(12));
        assert_eq!(holds::COUNT.get(), 3);
        // Back to one.
        assert!(t.protect(BASE + 3 * PAGE, BASE + 6 * PAGE, Access::DATA));
        assert_eq!(ranges(&t), [(0, 10)]);
        assert_eq!(holds::COUNT.get(), 1);
        // The same file, but not the page that would follow.
        assert!(t.insert(BASE + 10 * PAGE, 1, Access::DATA, file(0)));
        assert!(t.insert(BASE + 4 * PAGE, 2, Access::DATA, Backing::Anonymous));
        assert_eq!(ranges(&t), [(0, 4), (4, 6), (6, 10), (10, 11)]);
        let copy = t.duplicate();
        assert_eq!(holds::COUNT.get(), 6);
        drop(t);
        drop(copy);
        assert_eq!(holds::COUNT.get(), 0);
    }

    #[test]
    fn removing_splits_and_trims() {
        let mut t = MmapTable::new();
        t.insert(BASE, 10, Access::DATA, Backing::Anonymous);
        for (a, b) in [(0, 1), (9, 10), (4, 6)] { t.remove(BASE + a * PAGE, BASE + b * PAGE); }
        assert_eq!(ranges(&t), [(1, 4), (6, 9)]);
        assert!(t.find(BASE + 4 * PAGE).is_none() && t.find(BASE + 4 * PAGE - 1).is_some());
        assert!(!t.protect(BASE + 2 * PAGE, BASE + 8 * PAGE, NONE)); // a gap
        assert_eq!(ranges(&t), [(1, 2), (2, 4), (6, 8), (8, 9)]);
        t.remove(0, u64::MAX);
        assert!(t.regions().is_empty());
    }

    #[test]
    fn search_begins_elsewhere() {
        let mut t = MmapTable::new();
        t.from = LIMIT - 4 * PAGE;
        assert_eq!(t.place(3, NONE, Backing::Anonymous), Some(LIMIT - 4 * PAGE));
        assert_eq!(t.find_free(1), Some(LIMIT - PAGE));
        assert_eq!(t.place(2, NONE, Backing::Anonymous), Some(BASE)); // no room behind
        assert_eq!(t.duplicate().from, t.from);
    }

    #[test]
    fn fixed_addresses() {
        let mut t = MmapTable::new();
        let mut put = |t: &mut MmapTable, at, n| t.insert(BASE + at * PAGE, n, Access::DATA, Backing::Anonymous);
        assert!(put(&mut t, 8, 2) && put(&mut t, 2, 2));
        assert!(!t.is_free(BASE + 3 * PAGE, 1) && !t.is_free(BASE, 9) && t.is_free(BASE + 4 * PAGE, 4));
        assert!(put(&mut t, 3, 6)); // over the gap and parts of both
        assert_eq!(ranges(&t), [(2, 10)]);
        assert_eq!((t.find_free(2), t.find_free(3)), (Some(BASE), Some(BASE + 10 * PAGE)));
        for (addr, pages) in [(BASE - PAGE, 2), (LIMIT - PAGE, 2), (BASE + 1, 1), (BASE, 0), (BASE, u64::MAX)] {
            assert!(!t.insert(addr, pages, NONE, Backing::Anonymous) && !t.is_free(addr, pages));
        }
        assert_eq!(t.find_free((LIMIT - BASE) / PAGE), None);
        assert_eq!(t.find_free(u64::MAX), None);
    }
}
