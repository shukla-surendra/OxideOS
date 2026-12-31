//! The journal of the filesystem: the format of ext3 (JBD), so that Linux and e2fsck
//! can read it too.
//!
//! `ext2` gathers what it changes in its own structures and hands it over from time to
//! time, as one transaction. That goes to the journal first and then to its places. When the power
//! fails in between, the next boot copies it from the journal once more. So either all
//! of a transaction is on the disk, or nothing.
//!
//! Only one transaction is in the journal at a time: the next one is written over it,
//! when everything has reached its place. Journals of Linux with several are read too.

use alloc::{collections::BTreeMap, vec, vec::Vec};
use crate::kernel::ata;

const MAGIC: u32 = 0xC03B_3998;
const DESCRIPTOR: u32 = 1;
const COMMIT: u32 = 2;
const REVOKE: u32 = 5;

// Flags of a block in a descriptor
const ESCAPED: u16 = 1; // it began with MAGIC, which was taken out
const SAME_UUID: u16 = 2;
const LAST: u16 = 8;

/// Feature that `replay` understands: a list of blocks not to be copied.
const INCOMPAT_REVOKE: u32 = 1;

const RUN_BYTES: usize = 128 * 1024;

pub struct Journal {
    disk: usize,
    lba: u32,
    /// Blocks of the filesystem: those after it are not ours to write.
    end: u32,
    size: usize,
    /// Where each of the journal's blocks is.
    map: Vec<u32>,
    /// The journal's own superblock.
    head: Vec<u8>,
    /// The number of the next transaction.
    seq: u32,
}

fn get(b: &[u8], at: usize) -> u32 { u32::from_be_bytes(b[at..at + 4].try_into().unwrap()) }
fn put(b: &mut [u8], at: usize, v: u32) { b[at..at + 4].copy_from_slice(&v.to_be_bytes()); }

/// The start of a descriptor or commit block.
fn mark(b: &mut [u8], kind: u32, seq: u32) {
    for (i, v) in [MAGIC, kind, seq].into_iter().enumerate() { put(b, 4 * i, v); }
}

impl Journal {
    /// `map`: the blocks of the journal's file. `None` if there is no journal in it.
    pub fn open(disk: usize, lba: u32, end: u32, size: usize, mut map: Vec<u32>) -> Option<Self> {
        let mut head = vec![0; size];
        let mut j = Self { disk, lba, end, size, seq: 0, head: Vec::new(), map: vec![*map.first()?] };
        if map.iter().any(|&b| b == 0 || b >= end) || !j.read(0, &mut head) { return None; }
        let blocks = get(&head, 16) as usize;
        if get(&head, 0) != MAGIC || !matches!(get(&head, 4), 3 | 4) || get(&head, 12) as usize != size
            || blocks > map.len() || blocks < 64 || get(&head, 20) != 1 { return None; }
        map.truncate(blocks);
        j.seq = get(&head, 24).max(1);
        (j.map, j.head) = (map, head);
        Some(j)
    }

    /// The most blocks that a transaction can have.
    pub fn room(&self) -> usize {
        let rest = self.map.len() - 2;
        rest - rest.div_ceil(self.per_descriptor() + 1)
    }

    fn per_descriptor(&self) -> usize { (self.size - 12 - 16) / 8 }
    fn sectors(&self) -> u32 { self.size as u32 / 512 }
    fn read_home(&self, block: u32, to: &mut [u8]) -> bool {
        unsafe { ata::read_sectors(self.disk, self.lba + block * self.sectors(), self.sectors(), to) }
    }
    fn write_home(&self, block: u32, from: &[u8]) -> bool {
        unsafe { ata::write_sectors(self.disk, self.lba + block * self.sectors(), (from.len() / 512) as u32, from) }
    }
    fn read(&self, at: usize, to: &mut [u8]) -> bool { self.read_home(self.map[at], to) }
    fn flush(&self) -> bool { unsafe { ata::flush(self.disk) } }

    /// Store where the journal begins; 0 says that it is empty.
    fn write_head(&mut self, start: u32) -> bool {
        // As an ext3 without any extras, whatever used it before.
        if get(&self.head, 4) == 4 { for at in [36, 40, 44] { put(&mut self.head, at, 0); } }
        put(&mut self.head, 24, self.seq);
        put(&mut self.head, 28, start);
        self.write_home(self.map[0], &self.head)
    }

    /// Everything is in its place: nothing is to be copied any more.
    pub fn empty(&mut self) -> bool { self.flush() && self.write_head(0) && self.flush() }

    /// Copy the whole transactions in the journal to their places. Returns how many
    /// blocks that were; `None` if it can't be done.
    pub fn replay(&mut self) -> Option<usize> {
        let start = get(&self.head, 28) as usize;
        if start == 0 { return Some(0); }
        if get(&self.head, 4) == 4 && get(&self.head, 40) & !INCOMPAT_REVOKE != 0 || start >= self.map.len() { return None; }

        // Which block is where in the journal; later ones replace earlier ones.
        let mut found: Vec<(u32, usize, bool, u32)> = Vec::new();
        let mut revoked: BTreeMap<u32, u32> = BTreeMap::new();
        let (mut blocks, mut revokes) = (Vec::new(), Vec::new());
        let mut b = vec![0; self.size];
        let len = self.map.len();
        let next = |at: usize, n: usize| 1 + (at - 1 + n) % (len - 1);
        let (mut at, mut seen) = (start, 0);
        while seen < len {
            if !self.read(at, &mut b) { return None; }
            if get(&b, 0) != MAGIC || get(&b, 8) != self.seq { break; }
            at = next(at, 1);
            seen += 1;
            match get(&b, 4) {
                DESCRIPTOR => {
                    let mut tag = 12;
                    while tag + 8 <= self.size {
                        let flags = u16::from_be_bytes([b[tag + 6], b[tag + 7]]);
                        blocks.push((get(&b, tag), at, flags & ESCAPED != 0, self.seq));
                        at = next(at, 1);
                        seen += 1;
                        tag += if flags & SAME_UUID != 0 { 8 } else { 24 };
                        if flags & LAST != 0 { break; }
                    }
                }
                REVOKE => {
                    let used = (get(&b, 12) as usize).min(self.size);
                    revokes.extend((16..used.saturating_sub(3)).step_by(4).map(|i| get(&b, i)));
                }
                COMMIT => {
                    found.append(&mut blocks);
                    for r in revokes.drain(..) { revoked.insert(r, self.seq); }
                    self.seq = self.seq.wrapping_add(1);
                }
                _ => break,
            }
        }

        let mut copied = 0;
        for (block, at, escaped, seq) in found {
            if revoked.get(&block).is_some_and(|&r| r >= seq) { continue; }
            if block >= self.end || !self.read(at, &mut b) { return None; }
            if escaped { put(&mut b, 0, MAGIC); }
            if !self.write_home(block, &b) { return None; }
            copied += 1;
        }
        // Not the number of a transaction that was begun but not finished.
        self.seq = self.seq.wrapping_add(1);
        self.empty().then_some(copied)
    }

    /// Store one transaction for good. After that its blocks can go to their places,
    /// in any order. There must be room for them.
    pub fn store(&mut self, blocks: &BTreeMap<u32, *mut u8>) -> bool {
        // What the transaction speaks of, and what the one before it changed, must be on the
        // disk before this replaces the latter. And the head with the new number must be there
        // before the first new block: else a power cut could leave the beginning and the end
        // of the old transaction with blocks of this one between them, to be copied to the
        // old one's places.
        if !self.flush() || !self.write_head(1) || !self.flush() { return false; }
        let mut out = Run { at: 1, bytes: Vec::with_capacity(RUN_BYTES) };
        let mut rest = blocks.len();
        let mut all = blocks.iter();
        while rest > 0 {
            let n = rest.min(self.per_descriptor());
            rest -= n;
            let part: Vec<_> = all.by_ref().take(n).collect();
            let mut desc = vec![0; self.size];
            mark(&mut desc, DESCRIPTOR, self.seq);
            let mut tag = 12;
            for (i, &(&block, &page)) in part.iter().enumerate() {
                let bytes = unsafe { core::slice::from_raw_parts(page, self.size) };
                let flags = if get(bytes, 0) == MAGIC { ESCAPED } else { 0 }
                    | if i > 0 { SAME_UUID } else { 0 } | if i + 1 == n { LAST } else { 0 };
                put(&mut desc, tag, block);
                desc[tag + 6..tag + 8].copy_from_slice(&flags.to_be_bytes());
                tag += 8;
                if i == 0 {
                    desc[tag..tag + 16].copy_from_slice(&self.head[48..64]);
                    tag += 16;
                }
            }
            if !out.add(self, &desc) { return false; }
            for (_, page) in part {
                let bytes = unsafe { core::slice::from_raw_parts(*page, self.size) };
                let ok = if get(bytes, 0) == MAGIC {
                    let mut copy = bytes.to_vec();
                    put(&mut copy, 0, 0);
                    out.add(self, &copy)
                } else { out.add(self, bytes) };
                if !ok { return false; }
            }
        }
        // It counts from the moment that this last block is there.
        if !out.write(self) || !self.flush() { return false; }
        let mut commit = vec![0; self.size];
        mark(&mut commit, COMMIT, self.seq);
        if !out.add(self, &commit) || !out.write(self) || !self.flush() { return false; }
        self.seq = self.seq.wrapping_add(1);
        true
    }
}

/// Blocks on their way to the journal, written many at a time.
struct Run { at: usize, bytes: Vec<u8> }

impl Run {
    fn add(&mut self, j: &Journal, block: &[u8]) -> bool {
        let n = self.bytes.len() / j.size;
        if n > 0 && (self.bytes.len() + j.size > RUN_BYTES || j.map[self.at + n] != j.map[self.at] + n as u32)
            && !self.write(j) { return false; }
        self.bytes.extend_from_slice(block);
        true
    }

    fn write(&mut self, j: &Journal) -> bool {
        if self.bytes.is_empty() { return true; }
        let ok = j.write_home(j.map[self.at], &self.bytes);
        self.at += self.bytes.len() / j.size;
        self.bytes.clear();
        ok
    }
}
