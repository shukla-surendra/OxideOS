//! `inotify`: programs are told when files and folders change. Editors and
//! development servers use it to notice what others write.
//!
//! Only files on the disk are watched. `ext2.rs` announces every change, whoever
//! makes it, by the path; a watch is a path, too. Reading (IN_ACCESS) is not reported.

extern crate alloc;
use alloc::{collections::VecDeque, string::String, vec::Vec};
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};

pub const MODIFY:      u32 = 0x002;
pub const ATTRIB:      u32 = 0x004;
pub const CLOSE_WRITE: u32 = 0x008;
pub const CLOSE_READ:  u32 = 0x010;
pub const OPEN:        u32 = 0x020;
pub const MOVED_FROM:  u32 = 0x040;
pub const MOVED_TO:    u32 = 0x080;
pub const CREATE:      u32 = 0x100;
pub const DELETE:      u32 = 0x200;
const DELETE_SELF:     u32 = 0x400;
const MOVE_SELF:       u32 = 0x800;
const ALL:             u32 = 0xFFF;
const OVERFLOW:        u32 = 0x4000;
const IGNORED:         u32 = 0x8000;
pub const ONLY_DIR:    u32 = 0x0100_0000;
pub const NO_FOLLOW:   u32 = 0x0200_0000;
const MASK_CREATE:     u32 = 0x1000_0000;
const MASK_ADD:        u32 = 0x2000_0000;
/// The event is about a folder.
pub const IS_DIR:      u32 = 0x4000_0000;
const ONE_SHOT:        u32 = 0x8000_0000;

/// Events that may wait to be read.
const MOST_EVENTS: usize = 16384;
const MOST_WATCHES: usize = 65536;

struct Watch { number: i32, path: String, mask: u32 }

#[derive(PartialEq)]
struct Event { number: i32, mask: u32, cookie: u32, name: String }

impl Event {
    /// The name ends with a zero, and fills up to a multiple of 16.
    fn name_room(&self) -> usize { if self.name.is_empty() { 0 } else { (self.name.len() + 1).next_multiple_of(16) } }
    fn size(&self) -> usize { 16 + self.name_room() }
}

/// What one `inotify` descriptor watches, and what it has to tell.
pub struct Watcher { watches: Vec<Watch>, events: VecDeque<Event>, last: i32 }

/// How many watches there are in the whole system: mostly none, and then a change costs nothing.
static WATCHES: AtomicUsize = AtomicUsize::new(0);

pub fn any() -> bool { WATCHES.load(Relaxed) > 0 }

impl Watcher {
    pub const fn new() -> Self { Self { watches: Vec::new(), events: VecDeque::new(), last: 0 } }

    /// Watch `path`. Returns the number of the watch, which stays if it is there already.
    pub fn add(&mut self, path: String, mask: u32) -> i64 {
        if mask & ALL == 0 { return super::EINVAL; }
        if let Some(w) = self.watches.iter_mut().find(|w| w.path == path) {
            if mask & MASK_CREATE != 0 { return super::EEXIST; }
            w.mask = if mask & MASK_ADD != 0 { w.mask | mask } else { mask };
            return w.number as i64;
        }
        if self.watches.len() >= MOST_WATCHES { return super::ENOSPC; }
        self.last += 1;
        self.watches.push(Watch { number: self.last, path, mask });
        WATCHES.fetch_add(1, Relaxed);
        self.last as i64
    }

    pub fn remove(&mut self, number: i32) -> i64 {
        let Some(i) = self.watches.iter().position(|w| w.number == number) else { return super::EINVAL };
        self.end(i);
        0
    }

    fn end(&mut self, i: usize) {
        let number = self.watches.remove(i).number;
        WATCHES.fetch_sub(1, Relaxed);
        self.push(Event { number, mask: IGNORED, cookie: 0, name: String::new() });
    }

    fn push(&mut self, event: Event) {
        // The same again before it was read says nothing new.
        if self.events.back() == Some(&event) { return; }
        match self.events.len() {
            ..MOST_EVENTS => self.events.push_back(event),
            MOST_EVENTS => self.events.push_back(Event { number: -1, mask: OVERFLOW, cookie: 0, name: String::new() }),
            _ => {}
        }
    }

    /// Something happened to `path`. Returns whether that is news here.
    fn tell(&mut self, path: &str, what: u32, cookie: u32) -> bool {
        let before = self.events.len();
        let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
        let folder = if folder.is_empty() { "/" } else { folder };
        let mut i = 0;
        while i < self.watches.len() {
            let w = &self.watches[i];
            let (number, mask) = (w.number, w.mask);
            let (itself, inside) = (w.path == path, w.path == folder && path != "/");
            // For the file itself, some events have another name or none.
            let own = match what & ALL { DELETE => DELETE_SELF, MOVED_FROM => MOVE_SELF, CREATE | MOVED_TO => 0, same => same };
            let mut told = false;
            if itself && mask & own != 0 {
                self.push(Event { number, mask: own | what & IS_DIR, cookie: 0, name: String::new() });
                told = true;
            }
            if inside && mask & what & ALL != 0 {
                self.push(Event { number, mask: what, cookie, name: name.into() });
                told = true;
            }
            if itself && own == DELETE_SELF || told && mask & ONE_SHOT != 0 { self.end(i); } else { i += 1; }
        }
        self.events.len() != before
    }

    pub fn has_events(&self) -> bool { !self.events.is_empty() }
    /// Bytes that reading all would give.
    pub fn available(&self) -> usize { self.events.iter().map(Event::size).sum() }

    /// As many whole events as fit. `None`: there is none; 0: the first does not fit.
    pub fn read(&mut self, buf: &mut [u8]) -> Option<usize> {
        let mut done = 0;
        self.events.front()?;
        while let Some(size) = self.events.front().map(Event::size) && done + size <= buf.len() {
            let Some(e) = self.events.pop_front() else { break };
            let to = &mut buf[done..done + size];
            to.fill(0);
            to[..4].copy_from_slice(&e.number.to_ne_bytes());
            to[4..8].copy_from_slice(&e.mask.to_ne_bytes());
            to[8..12].copy_from_slice(&e.cookie.to_ne_bytes());
            to[12..16].copy_from_slice(&(e.name_room() as u32).to_ne_bytes());
            to[16..16 + e.name.len()].copy_from_slice(e.name.as_bytes());
            done += size;
        }
        Some(done)
    }
}

impl Drop for Watcher {
    fn drop(&mut self) { WATCHES.fetch_sub(self.watches.len(), Relaxed); }
}

/// Something happened to the file or folder at `path`.
pub fn tell(path: &[u8], what: u32) { tell_with(path, what, 0) }

/// It got another name.
pub fn moved(from: &[u8], to: &[u8], dir: bool) {
    if !any() { return; }
    static LAST: AtomicUsize = AtomicUsize::new(0);
    let cookie = LAST.fetch_add(1, Relaxed) as u32 + 1;
    let dir = if dir { IS_DIR } else { 0 };
    tell_with(from, MOVED_FROM | dir, cookie);
    tell_with(to, MOVED_TO | dir, cookie);
}

fn tell_with(path: &[u8], what: u32, cookie: u32) {
    if !any() { return; }
    let Ok(path) = core::str::from_utf8(path) else { return };
    crate::kernel::kobj::each_watcher(|w| w.tell(path, what, cookie));
}
