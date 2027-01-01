# OxideOS Developer Workflow

Quick reference for building, running, and testing OxideOS during development.

---

## First-Time Setup

```bash
# 1. Rust nightly
curl https://sh.rustup.rs -sSf | sh
rustup override set nightly

# 2. System tools (Ubuntu/Debian)
sudo apt install \
    build-essential nasm \
    qemu-system-x86 \
    xorriso \
    mtools dosfstools \
    e2fsprogs \
    util-linux \
    gcc-x86-64-linux-gnu

# 3. Build and run; the boot loader is fetched the first time
make run
```

---

## Commands

The commands for using OxideOS are in the [README](../README.md#commands): `make run`,
`make run-arm`, `make vm`, `make vm-arm`. All of them rebuild what changed, programs
included. For development there are also:

| Command | What it does |
|---|---|
| `make test` | All tests: `test-x86`, then `test-arm` |
| `make test-x86` | Boots without the desktop, uses the serial shell, checks that files survive a power cut |
| `python3 tools/test-server.py` | The server image for EC2, after `make server`; needs the internet |
| `python3 tools/test-hardware.py ISO --e2fsprogs DIR` | A PC as they are built now: SATA disks, USB keyboard and mouse, and that disks of other systems stay as they are. Part of `test-x86` |
| `python3 tools/test-journal.py ISO` | Simulated power cuts while files are written: is the filesystem whole, and are the files right? Part of `test-x86` |
| `python3 tools/soak.py --hours 24` | The server image under load for as long as you like: answers, databases, memory, filesystem |
| `make -C kernel test-ena` | The driver for EC2's network card, against a card made of software |
| `make test-arm` | Runs the ARM test programs on several emulated processors and on that of an Apple Silicon Mac |
| `make docs` | Shows this documentation and that of the code at http://localhost:8000 |
| `make clean` | Deletes what was built, except `userspace/bin`. Disks and virtual machines stay |

Files can be made by name, too: `make oxide_os-x86_64.iso`, `make oxide_os-aarch64.iso KARCH=aarch64`,
`make oxide_disk.img` (a FAT16 disk for `/disk`), `make oxide_install.img` (for a USB drive).

| What you're testing | Use |
|--------------------|-----|
| Kernel logic, syscalls, shell | `make run GUI=0`: a shell in the terminal, quick to start |
| Desktop, windows, mouse | `make run` |
| On fewer or more processor cores than 4 | `make run CORES=1`; the tests take it as `CORES=1 python3 tools/...` |
| With other QEMU options | `make run QEMUFLAGS="-m 4G"` |
| Installer (`/bin/install`) | See [Testing the Installer](#testing-the-installer) below |

---

## Kernel Development

### Adding a Syscall

1. Add a new variant to the `Syscall` enum in `kernel/src/kernel/sys/syscall_core.rs`
2. Add the name to `Syscall::name()`
3. Add the number mapping in `impl From<u64> for Syscall`
4. Add a default implementation to the `SyscallRuntime` trait (returns `ENOSYS`)
5. Implement it in `KernelRuntime` in `kernel/src/kernel/sys/syscall.rs`
6. Add the dispatch arm in `dispatch()` in `syscall_core.rs`
7. Add a wrapper in `userspace/oxide-rt/src/lib.rs`

OxideOS-specific syscalls use numbers ≥ 400. Current highest: `435` (DnsResolve).

### Adding a Userspace Program

1. Create `userspace/<name>/Cargo.toml` and `src/main.rs`
   - `#![no_std]` `#![no_main]`, implement `pub extern "C" fn oxide_main()`
2. Add the crate to `userspace/Cargo.toml` `[workspace.members]`
3. Add `-p <name>` to the cargo build line in `userspace/Makefile`
4. Add `cp target/.../release/<name> bin/<name>.elf` to `userspace/Makefile`
5. Add `pub static NAME: &[u8] = include_bytes!(.../<name>.elf)` to `kernel/src/kernel/programs.rs`
6. Add `"<name>" => Some(NAME)` to `programs::find()`
7. Add `"<name>"` to `programs::NAMES`

### Adding a Kernel Module

1. Create `kernel/src/kernel/<module>.rs`
2. Add `pub mod <module>;` to `kernel/src/kernel/mod.rs`
3. Call `crate::kernel::<module>::init()` at the appropriate place in `kmain()` in `main.rs`

### Debugging

Serial output is always available — check the terminal running QEMU for `SERIAL_PORT.write_str(...)` messages. The kernel writes detailed boot progress to serial.

For userspace, `println!()` from `oxide-rt` writes to the program's terminal. What a desktop Terminal shows goes to the serial port too.

---

## Filesystem Layout (Runtime)

| Path | Filesystem | Notes |
|------|-----------|-------|
| `/disk/` | FAT16 (primary ATA) | Persistent, writable. Maps to `oxide_disk.img` in QEMU |
| `/` | ext2 (secondary ATA slave) | Persistent, writable. Maps to `oxide_ext2.img`; RamFS if not attached. Also at `/ext2/` |
| `/dev/null` | VFS | Discard writes, EOF on reads |
| `/dev/tty` | VFS | Terminal I/O |
| `/tmp/` | as `/` | Emptied at each start |

Built-in programs are embedded in the kernel binary and are found by name via `programs::find()`. They do not appear on any filesystem path but are accessible to the shell and the desktop by name.

---

## Testing the Installer

### Quick test in QEMU

```bash
# 1. Create a blank target disk
dd if=/dev/zero bs=1M count=256 of=test_target.img

# 2. Boot the ISO with the blank disk as second drive
qemu-system-x86_64 \
    -M pc -serial stdio \
    -cdrom oxide_os-x86_64.iso -boot d \
    -drive file=oxide_disk.img,format=raw,if=ide,index=0 \
    -drive file=test_target.img,format=raw,if=ide,index=3 \
    -m 2G -cpu max \
    -netdev user,id=net0 -device rtl8139,netdev=net0

# 3. In the desktop terminal: type  run install  and then  YES

# 4. Ctrl+C to quit QEMU after install completes

# 5. Boot from the installed disk (UEFI)
qemu-system-x86_64 \
    -M pc -serial stdio \
    -drive if=pflash,unit=0,format=raw,file=ovmf/ovmf-code-x86_64.fd,readonly=on \
    -drive if=pflash,unit=1,format=raw,file=ovmf/ovmf-vars-x86_64.fd \
    -drive file=test_target.img,format=raw,if=ide,index=0 \
    -display sdl -m 2G -cpu max \
    -netdev user,id=net0 -device rtl8139,netdev=net0
```

### Inspecting the installed disk

```bash
# Show partition table
sfdisk -l test_target.img

# List files on the EFI partition (starts at byte offset 1 MB = sector 2048)
mdir -i test_target.img@@1M -/ ::

# List files in boot/limine on the EFI partition
mdir -i test_target.img@@1M :: /boot/limine/

# Check FAT type on data partition (starts at byte 65 MB = sector 133120)
minfo -i test_target.img@@65M ::
```

### What to verify after install

```
✓ sfdisk shows three partitions: type EF (64 MB), type 06 (64 MB), type 83 (the rest)
✓ mdir shows: EFI/BOOT/BOOTX64.EFI, boot/limine/limine.conf,
              boot/limine/limine-bios.sys, boot/kernel
✓ minfo shows FAT16 on data partition
✓ QEMU boots from installed disk without ISO
✓ OxideOS GUI appears and shell works
✓ Serial log says "Root filesystem: ext2 (persistent)"
```

---

## Pre-built Install Image

For sharing or testing without running the installer:

```bash
make oxide_install.img  # 192 MB
qemu-system-x86_64 -M pc -cpu max -m 2G -serial stdio -drive file=oxide_install.img,format=raw,if=ide,index=0
```

The pre-built image is functionally equivalent to a freshly-installed disk. It is rebuilt from scratch each time and includes the latest kernel binary.

---

## Common Issues

### "ATA: no disk" in serial output

There is no IDE controller, as on q35 and newer computers. Their disks appear as `[sata]` or `[nvme]` instead.

### Kernel panic / BSOD

Check the serial output (the terminal running QEMU). The panic handler prints a register dump and the fault address. Common causes:
- Stack overflow: bump the task stack size in `proc/scheduler.rs`
- Page fault in ring-3: the user ELF might access unmapped memory

### Userspace program not found

Ensure the binary was:
1. Built by the userspace Makefile and copied to `userspace/bin/<name>.elf`
2. Added to `proc/programs.rs` with `include_bytes!`
3. Registered in `programs::find()` and `programs::NAMES`

The `make` commands build the programs before the kernel, which embeds them.

### Installer: "No secondary disk detected"

The installer uses the secondary ATA bus, slave position (`0x170`, device-select bit 4) — not master, since QEMU's `-cdrom` boot path auto-attaches at secondary master. In QEMU, use `-drive if=ide,index=3`. In VirtualBox, make sure the blank HDD is on an IDE controller (Controller: IDE), not SATA.

---

## Project Structure

```
OxideOS/
├── kernel/src/
│   ├── main.rs                  ← kernel entry point, boot sequence, GUI loop
│   ├── kernel/
│   │   ├── installer.rs         ← disk installer (FAT32 writer, MBR writer)
│   │   ├── drivers/ata.rs       ← ATA PIO driver (primary + secondary bus)
│   │   ├── fs/fat.rs            ← FAT16 r/w filesystem
│   │   ├── fs/ext2.rs           ← ext2 filesystem, mounted at /
│   │   ├── fs/rootfs.rs         ← picks ext2 or RamFS for /
│   │   ├── fs/mbr.rs            ← MBR partition table parser
│   │   ├── proc/scheduler.rs    ← preemptive round-robin scheduler
│   │   ├── sys/syscall_core.rs  ← syscall numbers, dispatch, trait
│   │   ├── sys/syscall.rs       ← KernelRuntime: wires syscalls to kernel services
│   │   ├── proc/programs.rs     ← embedded userspace binaries
│   │   └── ...
│   └── gui/                     ← window manager, compositor, terminal, fonts
├── userspace/
│   ├── oxide-rt/                ← no_std runtime: syscall wrappers, allocator
│   ├── sh/                      ← shell
│   ├── coreutils/               ← ls, cat, cp, grep, wc, head, tail, sort, …
│   ├── install/                 ← /bin/install (installer UI)
│   └── bin/                     ← compiled .elf binaries (gitignored)
├── limine.conf                  ← bootloader configuration
├── Makefile                     ← build system
├── install.sh                   ← write oxide_install.img to a real device
└── docs/
    ├── installation.md          ← full installation guide
    └── dev_workflow.md          ← this file
```
