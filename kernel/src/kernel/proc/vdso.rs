//! The clock without the kernel: a page of code that every program gets, which tells the time.
//!
//! Browsers and games ask for the time tens of thousands of times a second. As a system call,
//! each of these goes through the kernel's one lock, and the other cores wait. Linux gives its
//! programs a small library instead, the "vDSO", and the C libraries look for it at the address
//! in `AT_SYSINFO_EHDR`. This is the same: an ELF file of one page, and behind it a page
//! with what the kernel has to tell. The time must be the one that `clock_gettime` gives
//! as a system call: see `timer::nanos` and `realtime_base`.
//!
//! Only on ARM so far. On x86-64 the kernel's clock is the count of its ticks.

use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

use super::mmap::{Access, Backing, MmapTable};
use crate::kernel::{kobj, paging_allocator as pa};

core::arch::global_asm!(r#"
.pushsection .rodata.vdso, "a"
.balign 4096
vdso_start:
    // ELF header: a library for this processor, linked to address 0
    .byte 0x7F, 0x45, 0x4C, 0x46, 2, 1, 1, 0
    .quad 0
    .hword 3, 183
    .word 1
    .quad 0, vdso_segments - vdso_start, 0
    .word 0
    .hword 64, 56, 2, 64, 0, 0
vdso_segments:
    // What to load: this page
    .word 1, 5
    .quad 0, 0, 0, vdso_end - vdso_start, vdso_end - vdso_start, 4096
    // Where the tables are
    .word 2, 4
    .quad vdso_dynamic - vdso_start, vdso_dynamic - vdso_start, vdso_dynamic - vdso_start
    .quad vdso_dynamic_end - vdso_dynamic, vdso_dynamic_end - vdso_dynamic, 8
vdso_dynamic:
    .quad 4, vdso_hash - vdso_start
    .quad 5, vdso_strings - vdso_start
    .quad 6, vdso_symbols - vdso_start
    .quad 10, vdso_strings_end - vdso_strings
    .quad 11, 24
    .quad 14, vdso_name - vdso_strings
    .quad 0, 0
vdso_dynamic_end:
vdso_symbols:
    .word 0, 0
    .quad 0, 0
    // A function that others can call, in "section" 1
    .word vdso_gettime_name - vdso_strings
    .byte 0x12, 0
    .hword 1
    .quad vdso_gettime - vdso_start, vdso_end - vdso_gettime
vdso_hash:
    // One bucket with one chain: 1, the end
    .word 1, 2, 1, 0, 0
vdso_strings:
    .byte 0
vdso_name:
    .asciz "linux-vdso.so.1"
vdso_gettime_name:
    .asciz "__kernel_clock_gettime"
vdso_strings_end:
    .balign 16
vdso_gettime:
    // x0: which clock, x1: where the seconds and nanoseconds go
    cmp     w0, #7
    b.hi    3f
    mov     w2, #1
    lsl     w2, w2, w0
    mov     w3, #0xF3           // not those that count a program's own time
    tst     w2, w3
    b.eq    3f
    isb
    mrs     x5, cntvct_el0
    mrs     x6, cntfrq_el0
    cbz     x6, 3f
    udiv    x7, x5, x6
    msub    x8, x7, x6, x5
    movz    x9, #0xCA00         // 1,000,000,000
    movk    x9, #0x3B9A, lsl #16
    mul     x8, x8, x9
    udiv    x8, x8, x6
    mov     w3, #0x21           // the clock on the wall
    tst     w2, w3
    b.eq    2f
    adr     x4, vdso_start + 4096
    ldr     x10, [x4]
    cbz     x10, 3f
    add     x7, x7, x10
2:  stp     x7, x8, [x1]
    mov     x0, #0
    ret
3:  mov     x8, #113            // the kernel knows
    svc     #0
    ret
vdso_end:
.popsection
"#);

unsafe extern "C" {
    static vdso_start: u8;
    static vdso_end: u8;
}

/// The object with both pages, and the address of the second one here. 0: there is none.
static OBJECT: AtomicU64 = AtomicU64::new(0);
static TOLD: AtomicU64 = AtomicU64::new(0);

fn make() -> Option<kobj::Id> {
    let id = kobj::memory_file(false).ok()?;
    let frames = (kobj::resize(id, 2 * 4096) >= 0).then(|| [0, 1].map(|page| kobj::page_frame(id, page).ok().flatten()));
    let Some([Some(code), Some(told)]) = frames else { kobj::release(id); return None };
    let bytes = unsafe { core::slice::from_raw_parts(&raw const vdso_start, (&raw const vdso_end).offset_from_unsigned(&raw const vdso_start)) };
    pa::frame_bytes(code)[..bytes.len()].copy_from_slice(bytes);
    crate::kernel::arch::page_table::code_written(pa::frame_bytes(code).as_ptr() as u64, 4096);
    TOLD.store(pa::frame_bytes(told).as_ptr() as u64, Relaxed);
    OBJECT.store(id as u64 + 1, Relaxed);
    tell(crate::kernel::sys::syscall::realtime_base(unsafe { crate::kernel::timer::get_ticks() }));
    Some(id)
}

/// The time of day in seconds when the counter was 0 has changed.
pub fn tell(realtime: u64) {
    let at = TOLD.load(Relaxed) as *const AtomicU64;
    if let Some(at) = unsafe { at.as_ref() } { at.store(realtime, Relaxed); }
}

/// Give a new program the page. Returns the address, if it has one.
pub fn add(table: &mut MmapTable) -> Option<u64> {
    let id = match OBJECT.load(Relaxed) { 0 => make()?, id => (id - 1) as kobj::Id };
    // Not shared: one that makes it writable gets a copy of its own.
    table.place(2, Access { any: true, write: false, execute: true }, Backing::Memory { id, page: 0, shared: false })
}
