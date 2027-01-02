//! How much memory programs may have.
//!
//! Memory is given out when it is touched, so there is no call that could fail
//! when it runs out: a process has to end. That is the biggest one, of all if the
//! system has no more, or of a container that is over its limit.
//!
//! What a container uses is counted by looking at the page tables of its
//! processes, as forks share memory. That takes time, so it is done only when
//! what was given out since the last count could be too much.

use super::container;
use super::mmap::{Backing, BASE, LIMIT};
use super::scheduler::{self, slots, Task, TaskState, SCHED};
use crate::kernel::smp::current_proc;
use crate::kernel::{page_cache, paging_allocator as pa, serial::SERIAL_PORT};

const PAGE: u64 = 4096;
/// Pages that programs don't get: the kernel can't go on without memory.
const RESERVE: usize = 2048;
/// A container this close to its limit is not counted at every page.
const SLACK: u64 = 64 * PAGE;

fn task(slot: usize) -> &'static mut Task { unsafe { &mut (*(&raw mut SCHED)).tasks[slot] } }

/// The bytes of a process, not those of files that can be read again. Of what it
/// shares with others it has its part.
pub fn size(slot: usize) -> u64 {
    let t = task(slot);
    if t.cr3 == 0 { return 0; }
    let count = |from, to, file, others| unsafe { pa::memory_in(t.cr3, from, to, file, others) };
    count(0, BASE, false, 0) + count(LIMIT, 1 << 47, false, 0)
        + t.mmap.regions().iter().map(|r| match r.backing {
            Backing::Anonymous => count(r.start, r.end, false, 0),
            Backing::Memory { .. } => count(r.start, r.end, false, 1), // the object holds it, too
            Backing::File { .. } => count(r.start, r.end, true, 0),
        }).sum::<u64>()
}

/// Processes that have memory; those of container `id`, or all if it is 0.
fn processes(id: u16) -> impl Iterator<Item = usize> {
    slots().filter(move |&i| {
        let t = task(i);
        t.leader == i && t.cr3 != 0 && t.state != TaskState::Empty && (id == 0 || t.container == id)
    })
}

/// The bytes that a container uses.
pub fn used(id: u16) -> u64 { processes(id).map(size).sum() }

/// Memory in all and unused, as the running program is to see it.
pub fn seen() -> (u64, u64) {
    if let Some(limit) = container::current().map(|c| c.memory).filter(|&m| m != 0) {
        return (limit, limit.saturating_sub(used(container::number())));
    }
    let (used, total) = pa::frame_stats();
    (total as u64 * PAGE, total.saturating_sub(used) as u64 * PAGE)
}

/// The running process was told to end, because memory ran out.
pub fn ending() -> bool { task(unsafe { current_proc() }).out_of_memory }

/// End the biggest process, unless one is ending already.
fn end_biggest(id: u16) {
    if processes(id).any(|i| task(i).out_of_memory || matches!(task(i).state, TaskState::Dead(_))) { return; }
    let Some(slot) = processes(id).max_by_key(|&i| size(i)) else { return };
    unsafe {
        SERIAL_PORT.write_str(if id == 0 { "[memory] none is left; ending pid " } else { "[memory] container over its limit; ending pid " });
        SERIAL_PORT.write_decimal(task(slot).pid as u32);
        SERIAL_PORT.write_str("\n");
    }
    container::lacked_memory(task(slot).container);
    task(slot).out_of_memory = true;
    unsafe { scheduler::end_soon(slot); }
}

/// Unused pages, after dropping those of files if there are few.
fn free_pages() -> usize {
    let free = || { let (used, total) = pa::frame_stats(); total.saturating_sub(used) };
    if free() < 2 * RESERVE { page_cache::reclaim(4 * RESERVE); }
    free()
}

/// Nobody has to care about one page more or less.
pub fn is_plenty() -> bool { let (used, total) = pa::frame_stats(); total.saturating_sub(used) > 2 * RESERVE }

/// Somebody needs a page that can be dropped again.
pub fn make_room() { if free_pages() < RESERVE { end_biggest(0); } }

/// The program in slot `slot` is about to get a page. It does in any case: the
/// kernel may be in the middle of something for it.
pub fn take_page(slot: usize) {
    make_room();
    let id = task(slot).container;
    if !fits(id, 1) { end_biggest(id); }
}

/// The same for memory that is given out at once, which can be refused.
pub fn may_take(slot: usize, pages: usize) -> bool {
    free_pages() >= RESERVE + pages && fits(task(slot).container, pages as u64)
}

fn fits(id: u16, pages: u64) -> bool {
    let Some(c) = container::by_number(id).filter(|c| c.memory != 0) else { return true };
    let more = pages * PAGE;
    if c.counted + more > c.memory {
        let now = used(id);
        if now + more > c.memory { c.counted = c.memory; return false; }
        c.counted = now.min(c.memory.saturating_sub(SLACK));
    }
    c.counted += more;
    true
}
