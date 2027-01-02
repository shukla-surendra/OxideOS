//! The memory of programs: `mmap` and its relatives, and page faults.
//!
//! `mmap.rs` records what every address stands for. A page gets its memory
//! when something first touches it: the program, which brings the page fault
//! handler to `fault_in`, or a system call on its behalf, through
//! `paging_allocator::user_can_access` and the like. Pages of files come from
//! the page cache and are shared until someone writes to them.
//!
//! What is mapped to a file and written goes back to it when it is unmapped,
//! at `msync` and when the program ends.

use super::mmap::{Access, Backing, MmapTable, Region, BASE, LIMIT};
use super::limits;
use super::scheduler::{self, SCHED, slots, Task};
use crate::kernel::smp::{self, current_proc};
use crate::kernel::{ext2, kobj, page_cache};
use crate::kernel::fs::{EACCES, EBADF, EEXIST, EINVAL, EIO, ramfs::{FdBackend, FdEntry}};
use crate::kernel::paging_allocator::{self as pa, PageKind};

const PAGE: u64 = 4096;
const ENOMEM: i64 = -12;
const EFAULT: i64 = -14;
const ENODEV: i64 = -19;
const ENXIO: i64 = -6;

/// Pages mapped at once when they are in the page cache already.
const AROUND: u64 = 16;
/// Pages read from the disk at once.
const READ_AHEAD: u64 = 32;

const PROT_WRITE: u64 = 2;
const PROT_EXEC:  u64 = 4;

/// Reading always comes with any of the others.
fn access(prot: u64) -> Access {
    Access { any: prot & 7 != 0, write: prot & PROT_WRITE != 0, execute: prot & PROT_EXEC != 0 }
}

/// A zeroed page for the program in `slot`.
fn new_frame(slot: usize) -> Option<u64> {
    limits::take_page(slot);
    pa::alloc_frame()
}

/// The running program is about to get its own copy of a page.
pub fn before_copy() { unsafe { limits::take_page(current_proc()) } }

/// The process whose memory is active now. Not always the running one: `clone`
/// and signals write to others.
unsafe fn active() -> Option<(usize, *mut Task)> {
    let cr3 = pa::current_page_table();
    unsafe {
        let tasks = &raw mut (*(&raw mut SCHED)).tasks;
        let owns = |i: usize| (*tasks)[i].cr3 == cr3;
        let slot = if owns(current_proc()) { current_proc() } else { slots().find(|&i| owns(i))? };
        Some((slot, &raw mut (*tasks)[slot]))
    }
}

unsafe fn current() -> *mut Task { unsafe { &raw mut (*(&raw mut SCHED)).tasks[current_proc()] } }

/// Give the page at `addr` its memory, if it is one that the program may use
/// and has not touched yet.
pub unsafe fn fault_in(addr: u64) -> bool {
    if !(BASE..LIMIT).contains(&addr) { return false; }
    smp::MEMORY.need();
    // Another thread on another core was first.
    if unsafe { pa::is_page_present(addr) } { return true; }
    unsafe {
        let Some((slot, task)) = active() else { return false };
        let Some(region) = (*task).mmap.find(addr).filter(|r| r.access.any) else { return false };
        let page = addr & !(PAGE - 1);
        let kind = |shared| match (shared, region.access.write) {
            (true, true) => PageKind::Shared,
            (true, false) => PageKind::SharedForReading,
            (false, _) => PageKind::CopyOnWrite,
        };
        let map = |page, frame, kind| pa::map_page((*task).cr3, page, frame, kind, region.access.write, region.access.execute);

        match region.backing_at(page) {
            Backing::Anonymous => {
                let Some(frame) = new_frame(slot) else { return false };
                if !map(page, frame, PageKind::Private) { pa::release_frame(frame); return false; }
                true
            }
            Backing::Memory { id, page: index, shared } => {
                limits::take_page(slot);
                let Ok(Some(frame)) = kobj::page_frame(id, index) else { return false };
                pa::hold_frame(frame);
                if !map(page, frame, kind(shared)) { pa::release_frame(frame); return false; }
                true
            }
            Backing::File { file, page: index, shared } => {
                let Some(inode) = ext2::inode_of(file) else { return false };
                if page_cache::get(inode, index).is_none() && !load(file, inode, index) { return false; }
                // The others that are at hand save their own faults.
                let first = page.saturating_sub(page % (AROUND * PAGE)).max(region.start);
                let last  = (page - page % (AROUND * PAGE) + AROUND * PAGE).min(region.end);
                for at in (first..last).step_by(PAGE as usize) {
                    let Some(frame) = page_cache::get(inode, index + at / PAGE - page / PAGE) else { continue };
                    if at != page && pa::is_page_present(at) { continue; }
                    pa::hold_frame(frame);
                    if !map(at, frame, kind(shared)) {
                        pa::release_frame(frame);
                        if at == page { return false; }
                    }
                }
                true
            }
        }
    }
}

/// What is done most often, without the kernel's lock: new memory, and a page's own copy
/// after a fork. None: nothing was done. To be called right after the program touched `addr`.
pub unsafe fn fault_quickly(addr: u64, copy: bool) -> Option<()> {
    smp::quick(|| unsafe {
        let task = current();
        if (*task).container != 0 || !limits::is_plenty() || (*task).cr3 != pa::current_page_table() { return None; }
        if copy {
            if !scheduler::is_alone() { return None; }
            let frame = pa::alloc_frame_as_is()?;
            let used = smp::MEMORY.hold().and_then(|_part| pa::copy_quickly(addr, frame));
            if used != Some(true) { pa::release_frame(frame); }
            return used.map(|_| ());
        }
        if !(BASE..LIMIT).contains(&addr) { return None; }
        let find = || (*task).mmap.find(addr).filter(|r| r.access.any && r.backing == Backing::Anonymous);
        { let _part = smp::MEMORY.hold()?; find()?; }
        // It is zeroed while others can use the lock.
        let frame = pa::alloc_frame()?;
        let done = smp::MEMORY.hold().and_then(|_part| {
            // Another thread can have been first.
            if pa::is_page_present(addr) { return Some(false); }
            let access = find()?.access;
            pa::map_page((*task).cr3, addr & !(PAGE - 1), frame, PageKind::Private, access.write, access.execute).then_some(true)
        });
        if done != Some(true) { pa::release_frame(frame); }
        done.map(|_| ())
    })
}

/// Read page `index` of an open file into the page cache, and some after it.
/// False if that page is past the end or can't be read.
unsafe fn load(file: i32, inode: u32, index: u64) -> bool {
    unsafe {
        let pages = ext2::size_of(file).div_ceil(PAGE);
        let first = index - index % READ_AHEAD;
        for page in index..(first + READ_AHEAD).min(pages) {
            if page_cache::get(inode, page).is_some() { continue; }
            limits::make_room();
            let Some(frame) = pa::alloc_frame() else { break };
            if ext2::read_at(file, page * PAGE, pa::frame_bytes(frame)) < 0 {
                pa::release_frame(frame);
                break;
            }
            page_cache::insert(inode, page, frame);
        }
        page_cache::get(inode, index).is_some()
    }
}

/// Write the changed pages of shared files in `[start, end)` back to them.
unsafe fn write_back(cr3: u64, table: &MmapTable, start: u64, end: u64) -> bool {
    let mut ok = true;
    for r in table.regions().iter().filter(|r| r.start < end && r.end > start) {
        let Backing::File { file, shared: true, .. } = r.backing else { continue };
        unsafe {
            pa::take_dirty_pages(cr3, r.start.max(start), r.end.min(end), |at, frame| {
                let Backing::File { page, .. } = r.backing_at(at) else { return };
                let len = ext2::size_of(file).saturating_sub(page * PAGE).min(PAGE) as usize;
                ok &= len == 0 || ext2::write_at(file, page * PAGE, &pa::frame_bytes(frame)[..len]) >= 0;
            });
        }
    }
    ok
}

/// Take the memory in `[start, end)` away from the running program, but not
/// what the addresses stand for.
unsafe fn drop_pages(task: *mut Task, start: u64, end: u64) {
    unsafe {
        write_back((*task).cr3, &(*task).mmap, start, end);
        pa::unmap_range((*task).cr3, start, end);
    }
}

/// Free all the memory of a process. Its page table must not be in use.
pub unsafe fn free(cr3: u64, table: MmapTable) {
    unsafe {
        write_back(cr3, &table, BASE, LIMIT);
        drop(table);
        pa::free_user_page_table(cr3);
    }
}

/// `mmap` for OxideOS's own programs: new memory, anywhere.
pub unsafe fn map_anonymous(len: u64) -> i64 {
    if len == 0 { return EINVAL; }
    if len > LIMIT { return ENOMEM; }
    unsafe { (*current()).mmap.place(len.div_ceil(PAGE), Access::DATA, Backing::Anonymous).map_or(ENOMEM, |a| a as i64) }
}

/// `mmap` as Linux programs call it.
pub unsafe fn map(hint: u64, len: u64, prot: u64, flags: u64, fd: i32, offset: u64) -> i64 {
    const MAP_SHARED:          u64 = 0x01;
    const MAP_FIXED:           u64 = 0x10;
    const MAP_ANONYMOUS:       u64 = 0x20;
    const MAP_FIXED_NOREPLACE: u64 = 0x10_0000;

    let shared = flags & MAP_SHARED != 0;
    let no_replace = flags & MAP_FIXED_NOREPLACE != 0;
    let fixed = no_replace || flags & MAP_FIXED != 0;
    if len == 0 || (fixed && hint % PAGE != 0) { return EINVAL; }
    if len > LIMIT { return ENOMEM; }
    let pages = len.div_ceil(PAGE);
    let first = offset / PAGE;

    unsafe {
        let task = current();
        // An object made here, or a file whose bytes are copied.
        let (mut made, mut copy) = (None, false);
        let backing = if flags & MAP_ANONYMOUS != 0 {
            if !shared { Backing::Anonymous } else {
                // Forks share it, so it can't be each one's own zeros.
                let id = match kobj::memory_file(false) { Ok(id) => id, Err(e) => return e };
                made = Some(id);
                if kobj::resize(id, pages * PAGE) < 0 { kobj::release(id); return ENOMEM; }
                Backing::Memory { id, page: 0, shared: true }
            }
        } else {
            if offset % PAGE != 0 || offset > i64::MAX as u64 { return EINVAL; }
            let Some(entry) = usize::try_from(fd).ok().and_then(|fd| *(&(&(*task).fd_table).entries).get(fd)?) else { return EBADF };
            let write = shared && prot & PROT_WRITE != 0;
            match entry {
                FdEntry { backend: FdBackend::Object, raw_fd: id, writable, .. } if kobj::is_memory_file(id) => {
                    if write && !writable { return EACCES; }
                    if write && kobj::seals(id).unwrap_or(0) & kobj::SEAL_WRITE != 0 { return kobj::EPERM; }
                    Backing::Memory { id, page: first, shared }
                }
                // The buffer of a sound that is played. Other places stand for things that
                // programs do without if they can't have them.
                FdEntry { backend: FdBackend::Object, raw_fd: id, .. } if let Some(Some(n)) = kobj::sound_of(id) => {
                    let Some(id) = crate::kernel::ipc::pcm::memory(n).filter(|_| first == 0 && shared) else { return ENXIO };
                    Backing::Memory { id, page: 0, shared }
                }
                FdEntry { backend: FdBackend::Ext2, raw_fd: file, writable, .. } => {
                    if write && !writable { return EACCES; }
                    if let Some(inode) = ext2::inode_of(file).filter(|_| write) { page_cache::expect_writes(inode); }
                    Backing::File { file, page: first, shared }
                }
                FdEntry { backend: FdBackend::DevZero, .. } if !shared => Backing::Anonymous,
                FdEntry { backend: FdBackend::RamFS | FdBackend::Fat16, .. } if !write => {
                    copy = true;
                    Backing::Anonymous
                }
                _ => return ENODEV,
            }
        };

        let hint = hint & !(PAGE - 1);
        let table = &mut (*task).mmap;
        let base = if fixed {
            if no_replace && !table.is_free(hint, pages) { Err(EEXIST) } else { Ok(hint) }
        } else if table.is_free(hint, pages) { Ok(hint) } else { table.find_free(pages).ok_or(ENOMEM) };
        let result = base.and_then(|base| {
            let (start, end) = MmapTable::range(base, pages).ok_or(ENOMEM)?;
            if fixed { drop_pages(task, start, end); }
            // A copy is filled in first, whatever the program may do with it.
            let access = if copy { Access::ALL } else { access(prot) };
            if !(*task).mmap.insert(base, pages, access, backing) { return Err(ENOMEM); }
            Ok(base)
        });
        if let Some(id) = made { kobj::release(id); } // the region has its own hold
        let base = match result { Ok(base) => base, Err(e) => return e };

        if copy {
            // What the file does not cover stays zero.
            use crate::kernel::syscall_core::SyscallRuntime;
            let mut runtime = crate::kernel::syscall::KernelRuntime;
            let mut done = 0;
            while done < len {
                match runtime.pread64_impl(fd, base + done, len - done, (offset + done) as i64) {
                    0 => break,
                    n if n < 0 => { unmap(base, len); return EIO; }
                    n => done += n as u64,
                }
            }
            protect(base, len, prot);
        }
        base as i64
    }
}

/// The part of `len` bytes at `addr` that is in the `mmap` area.
fn in_area(addr: u64, len: u64) -> Option<(u64, u64)> {
    let end = addr.saturating_add(len).min(LIMIT).next_multiple_of(PAGE);
    (addr.max(BASE) < end).then_some((addr.max(BASE), end))
}

pub unsafe fn unmap(addr: u64, len: u64) -> i64 {
    if len == 0 || addr % PAGE != 0 { return EINVAL; }
    let Some((start, end)) = in_area(addr, len) else { return 0 };
    unsafe {
        let task = current();
        drop_pages(task, start, end);
        (*task).mmap.remove(start, end);
    }
    0
}

/// `mprotect`. What lies outside the `mmap` area, such as the heap, has all its pages.
pub unsafe fn protect(addr: u64, len: u64, prot: u64) -> i64 {
    if addr % PAGE != 0 { return EINVAL; }
    let (rights, outside) = (access(prot), addr.saturating_add(len).min(BASE));
    if addr < outside { unsafe { pa::set_access((*current()).cr3, addr, outside, rights.any, rights.write, rights.execute); } }
    let Some((start, end)) = in_area(addr, len) else { return 0 };
    unsafe {
        let task = current();
        // Pages of shared files are mapped again as they are used.
        for i in 0..(*task).mmap.regions().len() {
            let Region { start: s, end: e, backing, .. } = (&(*task).mmap.regions())[i];
            if backing.is_shared() && s < end && e > start { drop_pages(task, s.max(start), e.min(end)); }
        }
        if set_rights((*task).cr3, &mut (*task).mmap, start, end, rights) { 0 } else { ENOMEM }
    }
}

/// Change what a program may do in `[start, end)`. False if not all of it is mapped.
pub unsafe fn set_rights(cr3: u64, table: &mut MmapTable, start: u64, end: u64, rights: Access) -> bool {
    unsafe { pa::set_access(cr3, start, end, rights.any, rights.write, rights.execute); }
    table.protect(start, end, rights)
}

/// `madvise`. Most advice is only that.
pub unsafe fn advise(addr: u64, len: u64, advice: u64) -> i64 {
    const DONTNEED: u64 = 4;
    const FREE:     u64 = 8;
    if addr % PAGE != 0 { return EINVAL; }
    if !matches!(advice, DONTNEED | FREE) { return 0; }
    if let Some((start, end)) = in_area(addr, len) { unsafe { drop_pages(current(), start, end); } }
    0
}

/// `mincore`: which pages have their memory, a byte at `out` for each.
pub unsafe fn in_memory(addr: u64, len: u64, out: u64) -> i64 {
    if addr % PAGE != 0 { return EINVAL; }
    let pages = len.div_ceil(PAGE);
    // `len` may be anything: rounded up to pages, it may not fit in 64 bits.
    let end = pages.checked_mul(PAGE).and_then(|bytes| addr.checked_add(bytes));
    if end.is_none_or(|end| end > pa::USER_END) { return ENOMEM; }
    unsafe {
        if pages > 0 && !pa::user_can_write(out, pages) { return EFAULT; }
        for i in 0..pages {
            let at = addr + i * PAGE;
            let there = pa::is_page_present(at);
            if !there && (*current()).mmap.find(at).is_none() { return ENOMEM; }
            ((out + i) as *mut u8).write(there as u8);
        }
    }
    0
}

pub unsafe fn sync(addr: u64, len: u64) -> i64 {
    if addr % PAGE != 0 { return EINVAL; }
    let Some((start, end)) = in_area(addr, len) else { return 0 };
    unsafe { if write_back((*current()).cr3, &(*current()).mmap, start, end) { 0 } else { EIO } }
}

/// `mremap`.
pub unsafe fn remap(old: u64, old_len: u64, new_len: u64, flags: u64, to: u64) -> i64 {
    const MAY_MOVE: u64 = 1;
    const FIXED:    u64 = 2;
    let fixed = flags & FIXED != 0;
    if old % PAGE != 0 || new_len == 0 || flags & !3 != 0 || (fixed && flags & MAY_MOVE == 0) { return EINVAL; }
    let (pages, new_pages) = (old_len.div_ceil(PAGE), new_len.div_ceil(PAGE));
    if pages == 0 { return EINVAL; }
    unsafe {
        let task = current();
        let Some((start, end)) = MmapTable::range(old, pages) else { return EFAULT };
        let Some(region) = (*task).mmap.find(start).filter(|r| r.end >= end) else { return EFAULT };
        let backing = region.backing_at(start);

        if !fixed {
            if new_pages <= pages {
                if new_pages < pages { unmap(start + new_pages * PAGE, (pages - new_pages) * PAGE); }
                return old as i64;
            }
            let more = new_pages - pages;
            if (*task).mmap.is_free(end, more) && (*task).mmap.insert(end, more, region.access, backing.skip(pages)) {
                return old as i64;
            }
            if flags & MAY_MOVE == 0 { return ENOMEM; }
        }
        let to = if fixed { to } else { match (*task).mmap.find_free(new_pages) { Some(a) => a, None => return ENOMEM } };
        let Some((to_start, to_end)) = MmapTable::range(to, new_pages) else { return EINVAL };
        if to_start < end && to_end > start { return EINVAL; }
        drop_pages(task, to_start, to_end);
        if !(*task).mmap.insert(to, new_pages, region.access, backing) { return ENOMEM; }
        pa::move_pages((*task).cr3, start, start + pages.min(new_pages) * PAGE, to);
        // What was not moved, because it is too much or there was no memory
        // for page tables.
        drop_pages(task, start, end);
        (*task).mmap.remove(start, end);
        to as i64
    }
}
