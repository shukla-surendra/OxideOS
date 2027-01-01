# Memory Management — Design Notes

For the paging/allocator walkthrough, see
[oxide_cocepts/03_memory_management.md](oxide_cocepts/03_memory_management.md)
and [study/04_memory.md](study/04_memory.md). This doc covers the *why*
behind the choices.

## Two separate allocators, on purpose

OxideOS has two independent allocators rather than one:

1. **Physical frame allocator** (`kernel/src/kernel/mem/paging_allocator.rs`)
   — hands out raw 4 KB physical frames, tracked by a bitmap.
2. **Kernel heap allocator** (`kernel/src/kernel/mem/allocator.rs`) — backs
   Rust's `Vec`/`Box`/`String` inside the kernel itself, currently
   `linked_list_allocator` (replacing an earlier bump allocator that never
   freed memory).

These solve different problems: the frame allocator manages *physical*
memory handed out a page at a time (to processes, to the heap allocator
itself for its own backing storage, to page tables), while the heap
allocator manages *sub-page* allocations within whatever virtual range it's
been given. Conflating them would mean every small kernel `Vec` allocation
wastes a full page, or that physical-frame bookkeeping has to understand
byte-granularity allocation — neither is worth it.

## Bitmap frame allocator

One bit per frame, for all the memory that Limine's map shows. A bitmap is
trivially right (no pointers to follow, nothing to use after it is freed). The cost
is that finding a free frame is a search, which starts where the last one ended.

## Copy-on-write fork: refcounted frames

`fork()` doesn't copy a child's address space immediately. Instead, every
writable user page is marked read-only in both parent and child page
tables, a bit 9 PTE flag marks it COW, and a parallel `[u16; 65536]`
refcount array (indexed by frame number, alongside the bitmap) tracks how
many page tables currently point at that frame.

- The page-fault handler for a COW-marked page checks the refcount: if it's
  ≤ 1 (no other owner), the fault just reclaims write access in place; if
  it's shared, a new frame is allocated, the data copied, the page
  remapped, and the old frame's refcount decremented.
- This is the standard approach because `fork()`+`exec()` is by far the
  common case (shell pipelines, process spawning) — copying the entire
  address space up front would make every `fork()` pay for memory the
  child usually never even touches before calling `exec()`.

## Memory of programs: regions first, pages when touched

`mmap` only notes a region in the process's table (`proc/mmap.rs`: start, end,
what may be done with it, what is behind it). A page gets memory when it is first
touched: the page-fault handler calls `vm::fault_in`, which looks up the region.
So a program can reserve far more than there is, as Firefox does. `proc/vm.rs`
has the calls: `mmap`, `munmap`, `mprotect`, `mremap`, `madvise`, `msync`.

| Behind a region | The first touch gives |
|---|---|
| nothing | a page of zeros |
| a file, private | the page from the page cache, copied when written to |
| a file, shared | the same page for everybody; written back by `msync`, `munmap` or the end of the program |
| an object in memory (`memfd`, `shm_open`, shared anonymous memory) | the object's own page |

The **page cache** (`mem/page_cache.rs`) keeps pages of ext2 files. Programs that
use the same library share its memory. `read` and `write` see what is changed in a
shared mapping. Pages nobody has mapped are given up when memory runs out.

System calls run with interrupts off and can't be interrupted by reading a disk
halfway, so buffers given to them are brought in when they are checked
(`validate_user_range`, `user_can_access`).

The stack is a region of 8 MB somewhere in the 16 GB below `0x7F00_0000_0000`, filled in the same way.

What a program may do with a page is enforced: nothing (`PROT_NONE`), not write, not
execute. Each page remembers in its entry (`LOCKED`) that the program is not to write to
it, apart from being shared or copy-on-write: a page whose copy is still to be made looks
read-only to the processor, too. A program's code and constants are read-only from the
start. System calls ask the same before they fill memory (`user_can_write`), and fail with
"bad address". Should one forget to ask, the log says `the kernel wrote to read-only memory`.

There is no swap: a program that touches a page when there is no memory left gets
SIGSEGV.

## How a program with shared libraries starts

`proc/image.rs` builds the memory of every new program, for `spawn` and `exec`.

1. `elf_loader` maps the program. A position-independent one on the disk is not read, only
   mapped: each page comes when it is first used, and all processes that run it share them.
   Nobody can write to its file meanwhile (`ETXTBSY`); replacing it is fine. One linked at a fixed address, such as most that are written in Go, is copied there
   (up to 60 GB), and its heap begins behind it; a
   position-independent one goes into the `mmap` area
   (from `0x10_0000_0000`).
2. If it has a `PT_INTERP` header, the dynamic linker named there is mapped
   too. `/lib/ld-musl-x86_64.so.1` is built into the kernel (it is musl's
   `libc.so`, taken from the build machine's toolchain); a file with that name
   on the root disk is used instead.
3. The stack gets the arguments, the environment and the auxiliary vector,
   which says where the program (`AT_PHDR`, `AT_ENTRY`) and the linker
   (`AT_BASE`) are.
4. The program starts in the linker, which opens and maps the libraries with
   ordinary system calls and then jumps to the program.

The linker recognises a library it already has by `st_dev` and `st_ino`, so
`fstat` must give every file its own pair. `$ORIGIN` in a library path comes
from `readlink("/proc/self/exe")`.

### Random addresses

Whoever finds a mistake in a program must not also know where everything is. At each start,
`proc/image.rs` picks where things go: programs that may be anywhere (1 TB from `0x5500_0000_0000`),
libraries and what `mmap` gives (1 TB from `0x7A00_0000_0000`), the stack, the page that signal
handlers return to, and the heap. Programs linked to a fixed address stay there, as OxideOS's
own do. `fork` keeps the addresses, `exec` picks new ones.

## When memory runs out

Memory is given out when it is touched, so no call could fail when there is no more.
`proc/limits.rs` keeps 8 MB for the kernel. When only that is left, and dropping
cached file pages does not help, the biggest process is ended (SIGKILL, status 137)
and the serial log has a line that begins with `[memory]`. A container with a limit
(`oci run -m`) is handled the same way, among its own processes.

What a process uses is counted from its page tables. A page that several share counts
in part for each. Counting takes time, so a container is counted only when what it was
given since the last time could bring it over its limit.
