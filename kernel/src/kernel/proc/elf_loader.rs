//! ELF64 loader.
//!
//! A program linked at a fixed address (ET_EXEC) goes there; a position-
//! independent one (ET_DYN) goes wherever the `mmap` area has room. A program
//! that uses shared libraries names an interpreter, the dynamic linker. That
//! is loaded next to it and runs first: it maps the libraries itself, with
//! `open` and `mmap`, and then jumps to the program.
//!
//! A position-independent program on the disk is mapped, as `mmap` would: a page is read
//! when it is first used, and all processes that run the program share what they don't
//! change. Others are copied: those in the kernel or in memory, and those at a fixed
//! address, which is outside of the `mmap` area.
//!
//! The file data can start at any address (programs embedded in the kernel
//! do), so headers are read unaligned.

extern crate alloc;
use alloc::{string::String, vec, vec::Vec};

use crate::kernel::paging_allocator;
use super::binary::Binary;
use super::mmap::{Access, Backing, MmapTable, BASE};
use super::scheduler::FIXED_END;

const PAGE_SIZE: u64 = 4096;
const ELFMAG: [u8; 4] = [0x7F, b'E', b'L', b'F'];
const ELFCLASS64:  u8  = 2;
const ELFDATA2LSB: u8  = 1;
const ET_EXEC:     u16 = 2;
const ET_DYN:      u16 = 3;
/// Programs for this processor: x86-64 or AArch64.
const MACHINE:     u16 = if cfg!(target_arch = "aarch64") { 183 } else { 62 };
const PT_LOAD:     u32 = 1;
const PF_X:        u32 = 1;
const PF_W:        u32 = 2;
const PT_INTERP:   u32 = 3;
/// End of the half of the address space that belongs to programs.
const USER_END:    u64 = 1 << 47;

/// Returns true if the file begins with the ELF magic bytes.
pub fn is_elf(file: &Binary) -> bool { file.read(0, 4).is_some_and(|b| *b == ELFMAG) }

#[repr(C)]
struct Elf64Ehdr {
    e_ident:     [u8; 16],
    e_type:      u16,
    e_machine:   u16,
    e_version:   u32,
    e_entry:     u64,
    e_phoff:     u64,
    _e_shoff:    u64,
    _e_flags:    u32,
    _e_ehsize:   u16,
    e_phentsize: u16,
    e_phnum:     u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Elf64Phdr {
    p_type:   u32,
    p_flags:  u32,
    p_offset: u64,
    p_vaddr:  u64,
    _p_paddr: u64,
    p_filesz: u64,
    p_memsz:  u64,
    _p_align: u64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LoadError {
    Invalid(&'static str),
    NoMemory,
    /// The dynamic linker the program asks for is not installed.
    NoInterpreter,
    TooManyArguments,
}

impl LoadError {
    pub fn message(self) -> &'static str {
        match self {
            LoadError::Invalid(why)  => why,
            LoadError::NoMemory      => "out of memory",
            LoadError::NoInterpreter => "the program's dynamic linker is not installed",
            LoadError::TooManyArguments => "arguments and environment are too long",
        }
    }
}

/// A program that is ready to run.
pub struct Loaded {
    /// Where to start: in the dynamic linker, if there is one.
    pub start: u64,
    /// What the program's C library or dynamic linker has to be told, as
    /// (type, value) pairs for the auxiliary vector.
    pub aux: Vec<(u64, u64)>,
    /// Its end, if it is below the `mmap` area; else 0.
    pub fixed_end: u64,
}

/// One ELF file: the checked headers and the bytes they describe.
struct Elf<'a> {
    data:  &'a Binary<'a>,
    ehdr:  Elf64Ehdr,
    phdrs: Vec<Elf64Phdr>,
}

impl<'a> Elf<'a> {
    fn parse(data: &'a Binary<'a>) -> Result<Self, LoadError> {
        use LoadError::Invalid;
        let head = data.read(0, size_of::<Elf64Ehdr>() as u64).ok_or(Invalid("file too small"))?;
        let ehdr = unsafe { (head.as_ptr() as *const Elf64Ehdr).read_unaligned() };
        if ehdr.e_ident[..4] != ELFMAG     { return Err(Invalid("bad ELF magic")); }
        if ehdr.e_ident[4] != ELFCLASS64   { return Err(Invalid("not ELF64")); }
        if ehdr.e_ident[5] != ELFDATA2LSB  { return Err(Invalid("not little-endian")); }
        if ![ET_EXEC, ET_DYN].contains(&ehdr.e_type) { return Err(Invalid("not an executable")); }
        if ehdr.e_machine != MACHINE       { return Err(Invalid("made for another processor")); }

        let size = ehdr.e_phentsize as usize;
        if size < size_of::<Elf64Phdr>() { return Err(Invalid("phdr too small")); }
        let len = (size * ehdr.e_phnum as usize) as u64;
        let table = Some(len).filter(|&l| l <= 64 * 1024).and_then(|l| data.read(ehdr.e_phoff, l))
            .ok_or(Invalid("phdr out of bounds"))?;
        let phdrs: Vec<Elf64Phdr> = table.chunks_exact(size)
            .map(|p| unsafe { (p.as_ptr() as *const Elf64Phdr).read_unaligned() })
            .collect();

        for p in phdrs.iter().filter(|p| p.p_type == PT_LOAD) {
            // One of only zeros may have any offset.
            let in_file = p.p_filesz == 0 || p.p_offset.checked_add(p.p_filesz).is_some_and(|end| end <= data.len());
            if !in_file { return Err(Invalid("segment beyond EOF")); }
            let in_memory = p.p_vaddr.checked_add(p.p_memsz).is_some_and(|end| end <= USER_END - PAGE_SIZE);
            if !in_memory || p.p_filesz > p.p_memsz { return Err(Invalid("bad segment address")); }
        }
        Ok(Self { data, ehdr, phdrs })
    }

    fn segments(&self) -> impl Iterator<Item = &Elf64Phdr> {
        self.phdrs.iter().filter(|p| p.p_type == PT_LOAD && p.p_memsz != 0)
    }

    /// Map and fill all segments in the address space `cr3`. Returns how far
    /// from its linked address the file ended up.
    unsafe fn map(&self, cr3: u64, area: &mut MmapTable) -> Result<u64, LoadError> {
        if self.can_be_mapped() { unsafe { self.map_file(cr3, area) } } else { unsafe { self.copy(cr3, area) } }
    }

    /// The addresses from the first segment to the end of the last, in whole pages.
    fn extent(&self) -> Result<(u64, u64), LoadError> {
        let first = self.segments().map(|p| p.p_vaddr & !(PAGE_SIZE - 1)).min()
            .ok_or(LoadError::Invalid("nothing to load"))?;
        let end   = self.segments().map(|p| p.p_vaddr + p.p_memsz).max().unwrap_or(first);
        Ok((first, (end - first).div_ceil(PAGE_SIZE)))
    }

    /// Whether every page in memory is one page of the file: no two segments share one,
    /// and they begin at the same place of a page in both.
    fn can_be_mapped(&self) -> bool {
        let mut free = 0;
        self.ehdr.e_type == ET_DYN && self.data.backing(0).is_some() && self.segments().all(|p| {
            let fits = p.p_vaddr & !(PAGE_SIZE - 1) >= free && (p.p_vaddr ^ p.p_offset) % PAGE_SIZE == 0;
            free = (p.p_vaddr + p.p_memsz).next_multiple_of(PAGE_SIZE);
            fits
        })
    }

    unsafe fn map_file(&self, cr3: u64, area: &mut MmapTable) -> Result<u64, LoadError> {
        use LoadError::{Invalid, NoMemory};
        let (first, pages) = self.extent()?;
        // What is between the segments stays closed.
        let closed = Access { any: false, write: false, execute: false };
        let bias = area.place(pages, closed, Backing::Anonymous).ok_or(NoMemory)?.wrapping_sub(first);
        for p in self.segments() {
            let at = p.p_vaddr.wrapping_add(bias);
            let start = at & !(PAGE_SIZE - 1);
            let (file_end, end) = (at + p.p_filesz, (at + p.p_memsz).next_multiple_of(PAGE_SIZE));
            // If zeros follow, the last page with something of the file can't be the file's own.
            let own = if p.p_memsz > p.p_filesz { (file_end & !(PAGE_SIZE - 1)).max(start) } else { end };
            let rights = Access::of(p.p_flags);
            if own > start {
                let backing = self.data.backing(p.p_offset / PAGE_SIZE).ok_or(Invalid("not a file"))?;
                if !area.insert(start, (own - start) / PAGE_SIZE, rights, backing) { return Err(NoMemory); }
            }
            if own == end { continue; }
            if !area.insert(own, (end - own) / PAGE_SIZE, rights, Backing::Anonymous) { return Err(NoMemory); }
            if p.p_filesz == 0 || file_end == own { continue; }
            let from = own.max(at);
            let bytes = self.data.read(p.p_offset + (from - at), file_end - from).ok_or(Invalid("the file can't be read"))?;
            unsafe {
                paging_allocator::map_user_region_in(cr3, own, 1, true, true).map_err(|_| NoMemory)?;
                paging_allocator::copy_to_region_in(cr3, from, &bytes);
                super::vm::set_rights(cr3, area, own, own + PAGE_SIZE, rights);
            }
        }
        Ok(bias)
    }

    /// Segments often share a page at their boundary (the end of the code and
    /// the start of the constants, say), so the whole range is mapped in one
    /// go, writable and executable. When it is filled, every page gets the rights of the
    /// segments in it.
    unsafe fn copy(&self, cr3: u64, area: &mut MmapTable) -> Result<u64, LoadError> {
        let (first, pages) = self.extent()?;
        let base = if self.ehdr.e_type == ET_DYN {
            area.place(pages, Access::ALL, Backing::Anonymous).ok_or(LoadError::NoMemory)?
        } else {
            // Usually below the area; if not, `mmap` must stay clear of it.
            let fits = first + pages * PAGE_SIZE <= FIXED_END || area.insert(first, pages, Access::ALL, Backing::Anonymous);
            if !fits { return Err(LoadError::Invalid("its fixed address is taken")); }
            first
        };
        let bias = base.wrapping_sub(first);
        // All of it gets memory now. Asking first also takes back what files have in the cache.
        if !super::limits::may_take(crate::kernel::smp::current_proc(), pages as usize) { return Err(LoadError::NoMemory); }
        unsafe {
            paging_allocator::map_user_region_in(cr3, base, pages as usize, true, true)
                .map_err(|_| LoadError::NoMemory)?;
            // New pages are zeroed, so only what is in the file is written.
            for p in self.segments().filter(|p| p.p_filesz != 0) {
                let to = p.p_vaddr.wrapping_add(bias);
                self.data.each_piece(p.p_offset, p.p_filesz, |at, bytes| paging_allocator::copy_to_region_in(cr3, to + at, bytes))
                    .ok_or(LoadError::Invalid("the file can't be read"))?;
            }
            let rights = |page: u64| {
                let at = first + page * PAGE_SIZE;
                let flags = self.segments().filter(|p| p.p_vaddr < at + PAGE_SIZE && p.p_vaddr + p.p_memsz > at).fold(0, |all, p| all | p.p_flags);
                Access::of(flags)
            };
            let mut from = 0;
            for page in 1..=pages {
                let same = rights(from);
                if page < pages && rights(page) == same { continue; }
                super::vm::set_rights(cr3, area, base + from * PAGE_SIZE, base + page * PAGE_SIZE, same);
                from = page;
            }
        }
        Ok(bias)
    }

    /// Path of the dynamic linker this program needs, if it does.
    fn interpreter(&self) -> Result<Option<String>, LoadError> {
        let Some(p) = self.phdrs.iter().find(|p| p.p_type == PT_INTERP) else { return Ok(None) };
        Some(p.p_filesz).filter(|&len| len <= PAGE_SIZE)
            .and_then(|len| self.data.read(p.p_offset, len))
            .and_then(|path| Some(Some(core::str::from_utf8(&path).ok()?.trim_end_matches('\0').into())))
            .ok_or(LoadError::Invalid("bad interpreter path"))
    }

    /// Linked address of the program headers, or `None` if no segment has them.
    fn phdr_vaddr(&self) -> Option<u64> {
        let (at, len) = (self.ehdr.e_phoff, self.ehdr.e_phentsize as u64 * self.ehdr.e_phnum as u64);
        self.segments()
            .find(|p| at >= p.p_offset && at - p.p_offset + len <= p.p_filesz)
            .map(|p| p.p_vaddr + (at - p.p_offset))
    }
}

impl Access {
    /// The rights that a segment asks for.
    fn of(flags: u32) -> Self { Self { any: true, write: flags & PF_W != 0, execute: flags & PF_X != 0 } }
}

/// Load the ELF program `data`, and its dynamic linker if it needs one, into
/// the address space `cr3`. `area` keeps track of that program's `mmap` area.
/// The dynamic linker and what it loads go to `libraries`, or behind it.
/// After an error the address space is only good for throwing away.
pub unsafe fn load_in(data: &Binary, cr3: u64, area: &mut MmapTable, libraries: u64) -> Result<Loaded, LoadError> {
    // Linux numbers
    const AT_PHDR:  u64 = 3;
    const AT_PHENT: u64 = 4;
    const AT_PHNUM: u64 = 5;
    const AT_BASE:  u64 = 7;
    const AT_ENTRY: u64 = 9;

    let program = Elf::parse(data)?;
    let interpreter = match program.interpreter()? {
        Some(path) => Some(read_interpreter(&path).ok_or(LoadError::NoInterpreter)?),
        None       => None,
    };

    let bias  = unsafe { program.map(cr3, area)? };
    area.from = libraries;
    let entry = program.ehdr.e_entry.wrapping_add(bias);
    let fixed_end = match program.extent()? { (first, pages) if program.ehdr.e_type == ET_EXEC && first < BASE => first + pages * PAGE_SIZE, _ => 0 };
    let mut aux = vec![(AT_ENTRY, entry)];
    if let Some(vaddr) = program.phdr_vaddr() {
        aux.extend([
            (AT_PHDR,  vaddr.wrapping_add(bias)),
            (AT_PHENT, program.ehdr.e_phentsize as u64),
            (AT_PHNUM, program.ehdr.e_phnum as u64),
        ]);
    }

    let Some(file) = interpreter else { return Ok(Loaded { start: entry, aux, fixed_end }) };
    let linker = Elf::parse(&file)?;
    let base   = unsafe { linker.map(cr3, area)? };
    aux.push((AT_BASE, base));
    Ok(Loaded { start: linker.ehdr.e_entry.wrapping_add(base), aux, fixed_end })
}

/// The dynamic linker at `path`. The kernel brings musl's, which is also its C
/// library, so programs run without a root disk; an installed one wins.
fn read_interpreter(path: &str) -> Option<Binary<'static>> {
    use crate::kernel::fs::permissions::{may, X};
    if super::container::current().is_some() {
        let path = crate::kernel::vfs::locate(path, true).ok()?;
        may(&path, X).ok()?;
        return crate::kernel::fs::rootfs::program(&path);
    }
    if may(&crate::kernel::vfs::locate(path, true).ok()?, X).is_ok() && let Some(file) = crate::kernel::fs::rootfs::program(path) { return Some(file); }
    super::programs::linker(path).map(|b| Binary::Bytes(b.into()))
}
