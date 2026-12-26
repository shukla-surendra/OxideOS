//! Per-process bookkeeping of the address range that `mmap` hands out.
//!
//! Regions are kept sorted by address and merged with their neighbours, so a
//! program that maps and unmaps all day reuses its address space instead of
//! walking up to the shared-memory window. Only which addresses are taken is
//! recorded: a file mapping is a private copy made when it is mapped, and
//! protection lives in the page tables, so any two neighbours can be merged.
//!
//! Position-independent programs and the dynamic linker are loaded here too.

const PAGE: u64 = 4096;

/// Most separate regions a process can have; adjacent ones count as one.
pub const MAX_REGIONS: usize = 128;
/// First address handed out by `mmap`.
pub const BASE: u64 = 0x0800_0000;
/// End of the area: shared memory segments are attached from here.
pub const LIMIT: u64 = 0x2000_0000;

#[derive(Clone, Copy, PartialEq, Debug)]
struct Region { start: u64, end: u64 }

#[derive(Clone, Copy)]
pub struct MmapTable {
    regions: [Region; MAX_REGIONS],
    count:   usize,
}

impl MmapTable {
    pub const fn new() -> Self {
        Self { regions: [Region { start: 0, end: 0 }; MAX_REGIONS], count: 0 }
    }

    /// Reserve `pages` pages at the lowest free address.
    pub fn reserve(&mut self, pages: u64) -> Option<u64> {
        let len = pages.checked_mul(PAGE)?;
        if len == 0 { return None; }
        let mut start = BASE;
        let mut at = 0;
        while at < self.count && self.regions[at].start - start < len {
            start = self.regions[at].end;
            at += 1;
        }
        let end = start.checked_add(len)?;
        if end > LIMIT { return None; }

        self.add(start, end).then_some(start)
    }

    /// Reserve `pages` pages at `addr`, whether or not some of them already
    /// are. False if that is outside the area or the table is full.
    pub fn reserve_at(&mut self, addr: u64, pages: u64) -> bool {
        Self::range(addr, pages).is_some_and(|(start, end)| self.add(start, end))
    }

    /// Whether `pages` pages at `addr` are inside the area and all free.
    pub fn is_free(&self, addr: u64, pages: u64) -> bool {
        Self::range(addr, pages).is_some_and(|(start, end)| {
            self.regions[..self.count].iter().all(|r| r.end <= start || r.start >= end)
        })
    }

    fn range(addr: u64, pages: u64) -> Option<(u64, u64)> {
        let end = addr.checked_add(pages.checked_mul(PAGE)?)?;
        (addr % PAGE == 0 && addr >= BASE && end > addr && end <= LIMIT).then_some((addr, end))
    }

    /// Mark `[start, end)` as taken, merging every region it touches.
    fn add(&mut self, start: u64, end: u64) -> bool {
        let first = self.regions[..self.count].iter().take_while(|r| r.end < start).count();
        let touching = self.regions[first..self.count].iter().take_while(|r| r.start <= end).count();
        if touching == 0 { return self.insert(first, Region { start, end }); }
        let last = first + touching - 1;
        self.regions[first] = Region {
            start: start.min(self.regions[first].start),
            end:   end.max(self.regions[last].end),
        };
        self.regions.copy_within(last + 1..self.count, first + 1);
        self.count -= touching - 1;
        true
    }

    /// Give back `[addr, addr + pages)`. Parts that were never reserved are
    /// ignored. When the table has no room to split a region the hole stays
    /// reserved: the address range is lost, never handed out twice.
    pub fn release(&mut self, addr: u64, pages: u64) {
        let end = addr.saturating_add(pages.saturating_mul(PAGE));
        let mut i = 0;
        while i < self.count {
            let r = self.regions[i];
            if r.end <= addr { i += 1; continue; }
            if r.start >= end { break; }
            match (addr <= r.start, end >= r.end) {
                (true, true) => { self.remove(i); continue; }
                (true, false) => self.regions[i].start = end,
                (false, true) => self.regions[i].end = addr,
                (false, false) => if self.insert(i + 1, Region { start: end, end: r.end }) {
                    self.regions[i].end = addr;
                },
            }
            i += 1;
        }
    }

    fn insert(&mut self, at: usize, r: Region) -> bool {
        if self.count == MAX_REGIONS { return false; }
        self.regions.copy_within(at..self.count, at + 1);
        self.regions[at] = r;
        self.count += 1;
        true
    }

    fn remove(&mut self, at: usize) {
        self.regions.copy_within(at + 1..self.count, at);
        self.count -= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neighbours_merge_and_space_is_reused() {
        let mut t = MmapTable::new();
        let a = t.reserve(4).unwrap();
        let b = t.reserve(2).unwrap();
        let c = t.reserve(1).unwrap();
        assert_eq!((a, b, c), (BASE, BASE + 4 * PAGE, BASE + 6 * PAGE));
        assert_eq!(t.count, 1);
        t.release(b, 2);
        assert_eq!(t.count, 2);
        assert_eq!(t.reserve(3), Some(c + PAGE)); // too big for the hole
        assert_eq!(t.reserve(2), Some(b));
        assert_eq!(t.count, 1);
    }

    #[test]
    fn partial_release_splits_and_trims() {
        let mut t = MmapTable::new();
        let a = t.reserve(10).unwrap();
        t.release(a, 1);
        t.release(a + 9 * PAGE, 1);
        t.release(a + 4 * PAGE, 2);
        assert_eq!(&t.regions[..t.count], &[
            Region { start: a + PAGE, end: a + 4 * PAGE },
            Region { start: a + 6 * PAGE, end: a + 9 * PAGE },
        ]);
        t.release(0, u64::MAX / PAGE);
        assert_eq!(t.count, 0);
    }

    #[test]
    fn fixed_addresses() {
        let mut t = MmapTable::new();
        assert!(t.reserve_at(BASE + 8 * PAGE, 2));
        assert!(t.reserve_at(BASE + 2 * PAGE, 2));
        assert_eq!(t.count, 2);
        assert!(!t.is_free(BASE + 3 * PAGE, 1));
        assert!(!t.is_free(BASE, 9));
        assert!(t.is_free(BASE + 4 * PAGE, 4));
        // Inside a region, then over the gap and both regions.
        assert!(t.reserve_at(BASE + 8 * PAGE, 1));
        assert_eq!(t.count, 2);
        assert!(t.reserve_at(BASE + 3 * PAGE, 6));
        assert_eq!(&t.regions[..t.count], &[Region { start: BASE + 2 * PAGE, end: BASE + 10 * PAGE }]);
        assert_eq!(t.reserve(2), Some(BASE));
        assert_eq!(t.reserve(1), Some(BASE + 10 * PAGE));
        for (addr, pages) in [(BASE - PAGE, 2), (LIMIT - PAGE, 2), (BASE + 1, 1), (BASE, 0), (BASE, u64::MAX)] {
            assert!(!t.reserve_at(addr, pages) && !t.is_free(addr, pages));
        }
    }

    #[test]
    fn full_table_and_limit() {
        let mut t = MmapTable::new();
        assert_eq!(t.reserve((LIMIT - BASE) / PAGE + 1), None);
        assert_eq!(t.reserve(u64::MAX), None);
        let a = t.reserve(MAX_REGIONS as u64 * 2 + 2).unwrap();
        for i in 0..MAX_REGIONS as u64 { t.release(a + (2 * i + 1) * PAGE, 1); }
        assert_eq!(t.count, MAX_REGIONS);
        // The last hole did not fit in the table, so it is not reused.
        assert_eq!(t.reserve(1), Some(a + PAGE));
    }
}
