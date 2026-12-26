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

## Bitmap frame allocator, capped at 256 MB

The frame allocator is a fixed `[u64; 1024]` bitmap covering exactly
65536 frames (256 MB). Physical memory beyond that is invisible to the
allocator — not detected incorrectly, just never tracked or handed out.

- **Why a bitmap and not a free-list:** a bitmap is trivially correct (one
  bit per frame, no pointer chasing, no use-after-free class of bugs) and
  cheap to scan at boot. The known cost is allocation is O(n) in the worst
  case (linear scan from `next_frame`), which is the explicit motivation
  for Phase 11.6 in `docs/plan.md` (a stack-based free list for O(1)
  alloc/free) — this is recognized debt, not an oversight.
- **Why 256 MB:** it's a fixed, simple bound that comfortably covers a
  QEMU/dev VM without dynamically sizing the bitmap from the Limine memory
  map. The real cost is this is a hard ceiling, not a soft default — boot
  on a host with more RAM than 256 MB doesn't crash, it just leaves the
  rest of physical memory permanently unused.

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

## Files are mapped by copying; no swap

`mmap` of a file reads the bytes in at once, into memory of the program's own.
That is all `MAP_PRIVATE` promises. What it does not give: programs that use
the same library do not share its memory, and mapping a large file costs its
full size at once. A `MAP_SHARED` mapping that can be written is refused
(`ENODEV`), because the changes would never reach the file.

`PROT_NONE` and missing `PROT_EXEC` are enforced. Read-only is not: the kernel
writes to program buffers without checking them first, and would fault itself.

There is no swap: a workload that exceeds the available frames gets `ENOMEM`.

## How a program with shared libraries starts

`proc/image.rs` builds the memory of every new program, for `spawn` and `exec`.

1. `elf_loader` maps the program. One linked at a fixed address goes there; a
   position-independent one goes into the `mmap` area
   (`0x0800_0000`-`0x2000_0000`).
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
