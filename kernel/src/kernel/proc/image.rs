//! Building the memory of a new program, for both `spawn` and `exec`.

extern crate alloc;
use alloc::{vec, vec::Vec};

use crate::kernel::arch::signal_frame::SIGTRAMP_BYTES;
use crate::kernel::paging_allocator as pa;
use super::binary::Binary;
use super::elf_loader::{self, LoadError};
use super::mmap::{Access, Backing, MmapTable};
use super::scheduler::{
    HEAP_START, PAGE_SIZE, USER_CODE_ADDR, USER_SIGTRAMP, USER_STACK_SIZE, USER_STACK_TOP,
};

/// Most that arguments and environment may take of the stack.
const MAX_STRINGS: usize = 64 * 1024;

/// A complete address space that no task owns yet.
pub struct Image {
    pub cr3:   u64,
    /// First instruction to run, and the stack pointer to run it with.
    pub entry: u64,
    pub rsp:   u64,
    /// Where the heap begins: behind the program, if that has a fixed address.
    pub heap:  u64,
    pub mmap:  MmapTable,
    /// What it was started with, each argument ended by a 0: for `/proc/PID/cmdline`.
    pub args:  Vec<u8>,
}

/// Load `code`, an ELF file or a flat binary, into a new address space, with a
/// stack holding `args` and `env`. Nothing is left behind when that fails.
pub unsafe fn build(code: &Binary, args: &[&[u8]], env: &[&[u8]]) -> Result<Image, LoadError> {
    if code.len() == 0 { return Err(LoadError::Invalid("empty file")); }
    let cr3 = unsafe { pa::create_user_page_table() }.ok_or(LoadError::NoMemory)?;
    let image = unsafe { fill(cr3, code, args, env) };
    if image.is_err() { unsafe { pa::free_user_page_table(cr3); } }
    image
}

/// `build` with the system's environment variables.
pub unsafe fn build_native(code: &Binary, args: &[&[u8]], env: &[u8]) -> Result<Image, LoadError> {
    unsafe { build(code, args, &super::env::list(env)) }
}

unsafe fn fill(cr3: u64, code: &Binary, args: &[&[u8]], env: &[&[u8]]) -> Result<Image, LoadError> {
    let mut mmap = MmapTable::new();
    // Everything is mapped writable: the kernel fills it in through the same
    // mapping, and it faults on read-only pages like a program does.
    let map = |at: u64, pages: usize, executable: bool| unsafe {
        pa::map_user_region_in(cr3, at, pages, true, executable).map_err(|_| LoadError::NoMemory)
    };

    // The stack gets its memory as it grows, but for what is filled in here.
    let filled = MAX_STRINGS / PAGE_SIZE + 1;
    let pages  = USER_STACK_SIZE / PAGE_SIZE as u64;
    if !mmap.insert(USER_STACK_TOP - USER_STACK_SIZE, pages, Access::DATA, Backing::Anonymous) { return Err(LoadError::NoMemory); }
    map(USER_STACK_TOP - (filled * PAGE_SIZE) as u64, filled, false)?;
    map(USER_SIGTRAMP, 1, true)?;
    unsafe {
        pa::copy_to_region_in(cr3, USER_SIGTRAMP, SIGTRAMP_BYTES);
        pa::set_access(cr3, USER_SIGTRAMP, USER_SIGTRAMP + PAGE_SIZE as u64, true, false, true);
    }

    let mut program = if elf_loader::is_elf(code) {
        unsafe { elf_loader::load_in(code, cr3, &mut mmap)? }
    } else {
        map(USER_CODE_ADDR, (code.len() as usize).div_ceil(PAGE_SIZE), true)?;
        code.each_piece(0, code.len(), |at, bytes| unsafe { pa::copy_to_region_in(cr3, USER_CODE_ADDR + at, bytes) })
            .ok_or(LoadError::Invalid("the file can't be read"))?;
        elf_loader::Loaded { start: USER_CODE_ADDR, aux: Vec::new(), fixed_end: USER_CODE_ADDR + code.len() }
    };

    // Linux numbers. Without the user ids musl takes the program for one that
    // runs with raised rights, and ignores LD_LIBRARY_PATH.
    const AT_PAGESZ: u64 = 6;
    const AT_UID:    u64 = 11;
    const AT_EUID:   u64 = 12;
    const AT_GID:    u64 = 13;
    const AT_EGID:   u64 = 14;
    #[cfg(target_arch = "aarch64")]
    const AT_HWCAP:  u64 = 16;
    let ids = super::ids::current();
    let [uid, gid] = [ids.user, ids.group].map(|i| i.map(u64::from));
    program.aux.extend([
        (AT_PAGESZ, PAGE_SIZE as u64), (AT_UID, uid[0]), (AT_EUID, uid[1]), (AT_GID, gid[0]), (AT_EGID, gid[1]),
    ]);
    // What the CPU can do. On x86 programs ask it themselves.
    #[cfg(target_arch = "aarch64")]
    program.aux.push((AT_HWCAP, crate::kernel::arch::fpu::abilities()));
    let mut random = [0u8; 16];
    let random = crate::kernel::random::fill(&mut random).then_some(random);
    // glibc's dynamic linker needs the stack that the ABI promises: a multiple
    // of 16. Our own older programs start as if they had been called, but for
    // those on ARM, where the CPU refuses any other stack.
    const AT_BASE: u64 = 7;
    let called = cfg!(target_arch = "x86_64") && !program.aux.iter().any(|a| a.0 == AT_BASE) && super::container::current().is_none();
    let (rsp, stack) = initial_stack(args, env, program.aux, random, called).ok_or(LoadError::TooManyArguments)?;
    unsafe { pa::copy_to_region_in(cr3, rsp, &stack); }
    let args = args.iter().flat_map(|a| a.iter().copied().chain([0])).collect();
    Ok(Image { cr3, entry: program.start, rsp, heap: program.fixed_end.next_multiple_of(PAGE_SIZE as u64).max(HEAP_START), mmap, args })
}

/// What a program finds on its stack (System V AMD64 ABI): the stack pointer
/// and the bytes from there up. `None` if the strings are too long.
///
///   argc, argv[0..argc], NULL, envp[..], NULL    one 64-bit word each
///   auxiliary vector: (type, value) pairs, ended by (0, 0)
///   16 random bytes, if there are any, then the NUL-terminated strings
fn initial_stack(
    args: &[&[u8]], env: &[&[u8]], mut aux: Vec<(u64, u64)>, random: Option<[u8; 16]>, called: bool,
) -> Option<(u64, Vec<u8>)> {
    const AT_RANDOM: u64 = 25;
    if random.is_some() { aux.push((AT_RANDOM, 0)); } // its address follows
    let random = random.as_ref().map_or(&[][..], |r| &r[..]);

    let words   = 1 + args.len() + 1 + env.len() + 1 + 2 * (aux.len() + 1);
    let strings = args.iter().chain(env).map(|s| s.len() + 1).sum::<usize>();
    let used    = words * 8 + random.len() + strings;
    if used > MAX_STRINGS { return None; }
    let total = used.next_multiple_of(16) + if called { 8 } else { 0 };
    let rsp   = USER_STACK_TOP - total as u64;

    if let Some(last) = aux.last_mut().filter(|a| a.0 == AT_RANDOM) { last.1 = rsp + words as u64 * 8; }
    aux.push((0, 0));

    let mut table = Vec::with_capacity(words);
    let mut next  = words * 8 + random.len();
    table.push(args.len() as u64);
    for list in [args, env] {
        for s in list {
            table.push(rsp + next as u64);
            next += s.len() + 1;
        }
        table.push(0);
    }
    table.extend(aux.iter().flat_map(|&(kind, value)| [kind, value]));

    let mut bytes = vec![0u8; total];
    for (slot, word) in bytes.chunks_exact_mut(8).zip(&table) { slot.copy_from_slice(&word.to_le_bytes()); }
    let mut at = words * 8;
    bytes[at..at + random.len()].copy_from_slice(random);
    at += random.len();
    for s in args.iter().chain(env) {
        bytes[at..at + s.len()].copy_from_slice(s);
        at += s.len() + 1;
    }
    Some((rsp, bytes))
}
