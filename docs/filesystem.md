# Filesystem — Design Notes

For the storage-stack walkthrough, see
[oxide_cocepts/06_storage_stack.md](oxide_cocepts/06_storage_stack.md) and
[disk_and_filesystem.md](disk_and_filesystem.md). This doc covers the *why*
behind the choices.

## A real VFS layer, not one hardcoded filesystem

`kernel/src/kernel/fs/vfs.rs` resolves every path to one of several
independent backends by prefix — ext2 (`/`), RamFS (`/` without a disk), FAT16
(`/disk`), procfs (`/proc`), a custom record store (`/store`) — rather than
the kernel committing to a single on-disk format.

- RamFS came first because it has zero hardware dependency: no disk is
  needed to boot and get a working `/bin`, `/etc`, `/tmp`. It is still what
  `/` falls back to when no ext2 disk is attached.
- FAT16 was added before ext2 specifically because it's the simpler format
  to implement write support for (a flat cluster-chain table, fixed
  32-byte directory entries) — it proved out the open/create/write/mkdir/
  unlink pattern that ext2's bitmap-based allocator and variable-length
  directory entries later mirrored.
- Each backend's write path (block/cluster allocation, directory-entry
  insert/delete, growth-on-write) independently reimplements the same
  *shape* of logic rather than sharing an abstraction, because the on-disk
  geometry differs enough (FAT chains vs. ext2 bitmaps, fixed vs.
  variable-length dirents) that a shared abstraction would have been
  thinner than the duplication it replaced.

## ext2 is the root filesystem

At boot the kernel looks for ext2 on the whole secondary-slave disk
(`oxide_ext2.img` under QEMU), then in a Linux partition on the primary disk,
which is where the installer puts it (`fs/mkfs_ext2.rs` formats it).
If it finds one, `/` lives there and files survive a reboot. If not, `/` is
RamFS, the boot log says so, and nothing else changes.

- `fs/rootfs.rs` holds the single decision about which backend owns a path.
  `vfs::resolve` uses it for programs; Notepad and the desktop terminal use
  its whole-file helpers. They used to write to RamFS directly, which would
  have given the desktop and the shell two different root directories.
- `/tmp` is on the disk, too, and is emptied at each start. It was in RAM until compilers
  needed what only the disk has: room, times of files, links and mapped files.
- `fs/watch.rs` tells programs about changes (`inotify`). `ext2.rs` announces them, so it
  does not matter who made them; files in RAM and reading are not reported.
- Named pipes (`mkfifo`) are files that only stand for a pipe of the kernel.
- First boot creates the standard directories and default `/etc` files.
  Later boots leave existing files alone, except `/etc/version`, which
  describes the running kernel.
- `/ext2` still works, as another name for `/`.
- Filesystems with features the driver doesn't know (those of ext4, such as
  extents) are refused rather than mounted, because writing would corrupt them.

## ext2 writes: write-through, with a read cache

Every bitmap, inode, directory and data change goes straight to disk. A
64-block direct-mapped cache serves repeated reads, since resolving any path
re-reads the same inode-table and directory blocks. The cache never holds
data the disk doesn't, so `sync`/`fsync` have nothing to flush and killing
the VM loses nothing that was already written.

- Direct, single- and double-indirect blocks are supported: 64 MB per file
  with 1 KB blocks, 4 GB with 4 KB. Beyond that, writes fail with `EFBIG`.
- Open files don't cache the size or block list; the inode is read on every
  operation. Two descriptors for the same file therefore always agree.
- Open files are reference counted across `dup`, `fork` and `exec`, and
  released when a task exits. A file deleted while open is freed when its
  last descriptor closes.

## Links and the block cache

`rootfs::follow` resolves symbolic links before a path reaches ext2, so the
functions in `ext2.rs` never follow one themselves.

Changes gather in the block cache and are written at the end of each operation,
in runs where blocks are neighbours. Nothing is pending between two system calls,
but the drive may hold data in its own cache until `sync`. On x86-64 transfers use
DMA where the controller offers it, and otherwise the CPU copies the data (PIO).

## Nothing writes to a disk it doesn't recognise

`/store` used to format any disk that wasn't obviously something else. On a
partitioned disk its sectors (LBA 2048 onwards) are the start of the first
partition, so booting an installed OxideOS destroyed its own boot files. It now
formats only a disk that is blank where a partition table, boot sector,
superblock or store header would be. Likewise, the installer refuses to write
to the disk that holds the running system's root.

## Two subsystems silently claimed the same disk slot

`disk_store` (`/store`, a custom record-keyed store) and `ext2` both
default to mounting on "the secondary ATA disk" with no coordination
between them. `disk_store::mount()` used to format *any* disk that didn't
match its own magic header — including a disk that was actually a valid
ext2 filesystem, corrupting it.

- This is the kind of bug that stays latent for a long time: it only
  surfaces when both features are actually exercised against the same
  physical disk in the same boot, which most single-feature manual testing
  never does. The fix was to make `disk_store::mount()` check for the
  ext2 superblock magic (`0xEF53`) before formatting and refuse if found,
  rather than trying to give each subsystem a separate disk by convention
  (conventions silently violated are how this bug existed in the first
  place).
- A related, equally latent issue: the secondary-disk ATA wrappers
  (`ata::is_present_sec`/`read_sector_sec`/`write_sector_sec`) targeted
  "secondary master," which is exactly where QEMU's `-cdrom` boot device
  auto-attaches — meaning the secondary disk was unreachable in the
  *documented* boot configuration the whole time this code existed. Fixed
  by moving to secondary *slave* instead.

## Who may do what

Owner, group and mode of files count as on Linux, also for directories on the way, the
sticky bit of `/tmp`, Unix sockets and shared memory. Two users may do everything:

- **User 1000**, the computer's owner, outside of containers, and all programs that they
  start. Other people are held to the permissions: see [users.md](users.md).
- **User 0** in a container, with the files of that container.

Any of their programs can become another user (`setuid`, `setgroups`) and is then held
to the permissions. That is what nginx and databases do in containers.

Only the owner may send signals to programs of others. The rules are in `proc/ids.rs` and `fs/permissions.rs`;
`disktest` and `tools/test-oci.py` test them.

## Current limitations

- File locks (`fcntl`, `flock`; `kernel/src/kernel/fs/locks.rs`) cover ext2, RamFS and
  files in memory. On FAT, and for native programs' `fcntl`, asking for one succeeds
  without an effect.
- A file can have 64 MB on a disk with 1 KB blocks, 4 GB with 4 KB blocks.
- An ext2 disk made without a journal can be damaged by a power cut; run `e2fsck` on it
  then. Those that the Makefile makes have one.
- An ext2 root is limited to 1024 block groups: 128 GB with 4 KB blocks.
- `/proc/PID/maps` does not name the files that are mapped, and there is no `environ`.
  What there is about a program is made when it is read (`fs/procfs.rs`); a container
  finds only its own programs.
- There are no setuid programs, so Linux's `su` and `sudo` do not work; OxideOS has its
  own `su`. The FAT disk has no permissions: only the owner can write to it on the desktop.
