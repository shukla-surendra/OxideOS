//! ELF64 loader.
//!
//! A program linked at a fixed address (ET_EXEC) goes there; a position-
//! independent one (ET_DYN) goes wherever the `mmap` area has room. A program
//! that uses shared libraries names an interpreter, the dynamic linker. That
//! is loaded next to it and runs first: it maps the libraries itself, with
//! `open` and `mmap`, and then jumps to the program.
//!
//! The file data can start at any address (programs embedded in the kernel
//! do), so headers are read unaligned.

extern crate alloc;
use alloc::{borrow::Cow, vec, vec::Vec};

use crate::kernel::arch::page_table::code_written;
use crate::kernel::paging_allocator;
use super::mmap::{Access, Backing, MmapTable};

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

/// Returns true if `data` begins with the ELF magic bytes.
pub fn is_elf(data: &[u8]) -> bool {
    data.len() >= 4 && data[..4] == ELFMAG
}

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
}

/// One ELF file: the checked headers and the bytes they describe.
struct Elf<'a> {
    data:  &'a [u8],
    ehdr:  Elf64Ehdr,
    phdrs: Vec<Elf64Phdr>,
}

impl<'a> Elf<'a> {
    fn parse(data: &'a [u8]) -> Result<Self, LoadError> {
        use LoadError::Invalid;
        if data.len() < size_of::<Elf64Ehdr>() { return Err(Invalid("file too small")); }
        let ehdr = unsafe { (data.as_ptr() as *const Elf64Ehdr).read_unaligned() };
        if ehdr.e_ident[..4] != ELFMAG     { return Err(Invalid("bad ELF magic")); }
        if ehdr.e_ident[4] != ELFCLASS64   { return Err(Invalid("not ELF64")); }
        if ehdr.e_ident[5] != ELFDATA2LSB  { return Err(Invalid("not little-endian")); }
        if ![ET_EXEC, ET_DYN].contains(&ehdr.e_type) { return Err(Invalid("not an executable")); }
        if ehdr.e_machine != MACHINE       { return Err(Invalid("made for another processor")); }

        let size = ehdr.e_phentsize as usize;
        if size < size_of::<Elf64Phdr>() { return Err(Invalid("phdr too small")); }
        let table = usize::try_from(ehdr.e_phoff).ok()
            .and_then(|at| data.get(at..at.checked_add(size * ehdr.e_phnum as usize)?))
            .ok_or(Invalid("phdr out of bounds"))?;
        let phdrs: Vec<Elf64Phdr> = table.chunks_exact(size)
            .map(|p| unsafe { (p.as_ptr() as *const Elf64Phdr).read_unaligned() })
            .collect();

        for p in phdrs.iter().filter(|p| p.p_type == PT_LOAD) {
            // One of only zeros may have any offset.
            let in_file = p.p_filesz == 0 || p.p_offset.checked_add(p.p_filesz).is_some_and(|end| end <= data.len() as u64);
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
    ///
    /// Segments often share a page at their boundary (the end of the code and
    /// the start of the constants, say), so the whole range is mapped in one
    /// go, writable and executable. When it is filled, every page gets the rights of the
    /// segments in it.
    unsafe fn map(&self, cr3: u64, area: &mut MmapTable) -> Result<u64, LoadError> {
        let first = self.segments().map(|p| p.p_vaddr & !(PAGE_SIZE - 1)).min()
            .ok_or(LoadError::Invalid("nothing to load"))?;
        let end   = self.segments().map(|p| p.p_vaddr + p.p_memsz).max().unwrap_or(first);
        let pages = (end - first).div_ceil(PAGE_SIZE);

        let base = if self.ehdr.e_type == ET_DYN {
            area.place(pages, Access::ALL, Backing::Anonymous).ok_or(LoadError::NoMemory)?
        } else {
            // Usually outside the area; if not, `mmap` must stay clear of it.
            area.insert(first, pages, Access::ALL, Backing::Anonymous);
            first
        };
        let bias = base.wrapping_sub(first);
        unsafe {
            paging_allocator::map_user_region_in(cr3, base, pages as usize, true, true)
                .map_err(|_| LoadError::NoMemory)?;
            // New pages are zeroed, so only what is in the file is written.
            paging_allocator::with_page_table(cr3, || for p in self.segments().filter(|p| p.p_filesz != 0) {
                let src = &self.data[p.p_offset as usize..][..p.p_filesz as usize];
                let dst = p.p_vaddr.wrapping_add(bias) as *mut u8;
                core::ptr::copy_nonoverlapping(src.as_ptr(), dst, src.len());
                code_written(dst as u64, src.len() as u64);
            });
            let rights = |page: u64| {
                let at = first + page * PAGE_SIZE;
                let flags = self.segments().filter(|p| p.p_vaddr < at + PAGE_SIZE && p.p_vaddr + p.p_memsz > at).fold(0, |all, p| all | p.p_flags);
                Access { any: true, write: flags & PF_W != 0, execute: flags & PF_X != 0 }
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
    fn interpreter(&self) -> Result<Option<&'a str>, LoadError> {
        let Some(p) = self.phdrs.iter().find(|p| p.p_type == PT_INTERP) else { return Ok(None) };
        usize::try_from(p.p_offset).ok()
            .and_then(|at| self.data.get(at..at.checked_add(p.p_filesz as usize)?))
            .and_then(|path| core::str::from_utf8(path).ok())
            .map(|path| Some(path.trim_end_matches('\0')))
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

/// Load the ELF program `data`, and its dynamic linker if it needs one, into
/// the address space `cr3`. `area` keeps track of that program's `mmap` area.
/// After an error the address space is only good for throwing away.
pub unsafe fn load_in(data: &[u8], cr3: u64, area: &mut MmapTable) -> Result<Loaded, LoadError> {
    // Linux numbers
    const AT_PHDR:  u64 = 3;
    const AT_PHENT: u64 = 4;
    const AT_PHNUM: u64 = 5;
    const AT_BASE:  u64 = 7;
    const AT_ENTRY: u64 = 9;

    let program = Elf::parse(data)?;
    let interpreter = match program.interpreter()? {
        Some(path) => Some(read_interpreter(path).ok_or(LoadError::NoInterpreter)?),
        None       => None,
    };

    let bias  = unsafe { program.map(cr3, area)? };
    let entry = program.ehdr.e_entry.wrapping_add(bias);
    let mut aux = vec![(AT_ENTRY, entry)];
    if let Some(vaddr) = program.phdr_vaddr() {
        aux.extend([
            (AT_PHDR,  vaddr.wrapping_add(bias)),
            (AT_PHENT, program.ehdr.e_phentsize as u64),
            (AT_PHNUM, program.ehdr.e_phnum as u64),
        ]);
    }

    let Some(file) = interpreter else { return Ok(Loaded { start: entry, aux }) };
    let linker = Elf::parse(&file)?;
    let base   = unsafe { linker.map(cr3, area)? };
    aux.push((AT_BASE, base));
    Ok(Loaded { start: linker.ehdr.e_entry.wrapping_add(base), aux })
}

/// The dynamic linker at `path`. The kernel brings musl's, which is also its C
/// library, so programs run without a root disk; an installed one wins.
fn read_interpreter(path: &str) -> Option<Cow<'static, [u8]>> {
    use crate::kernel::fs::permissions::{may, X};
    if super::container::current().is_some() {
        let path = crate::kernel::vfs::locate(path, true).ok()?;
        may(&path, X).ok()?;
        return crate::kernel::fs::rootfs::read(&path).map(Into::into);
    }
    if may(&crate::kernel::vfs::locate(path, true).ok()?, X).is_ok() && let Some(file) = crate::kernel::fs::rootfs::read(path) { return Some(file.into()); }
    super::programs::linker(path).map(Into::into)
}
