<div align="center">

# OxideOS

**A hobby operating system written in Rust**

x86-64 **and ARM64** · Limine bootloader · BIOS + UEFI · Ring 3 userspace · GUI desktop · TCP/IP · musl libc · Bash · Python 3 · Lua 5.4 · BusyBox 1.36

[![Build](https://github.com/shukla-surendra/OxideOS/actions/workflows/build.yml/badge.svg)](https://github.com/shukla-surendra/OxideOS/actions/workflows/build.yml)
[![License](https://img.shields.io/badge/license-Custom%20Open%20Source-blue)](#license)
[![Rust](https://img.shields.io/badge/language-Rust%20(nightly)-orange?logo=rust)](https://www.rust-lang.org/)
[![Platform](https://img.shields.io/badge/platform-x86--64%20%7C%20aarch64-lightgrey)](#dual-architecture-x86-64--arm64)
[![Latest Release](https://img.shields.io/github/v/release/shukla-surendra/OxideOS?label=latest%20ISO)](https://github.com/shukla-surendra/OxideOS/releases/latest)

![OxideOS desktop at 1920x1080: the NetSurf browser showing a Wikipedia article with a picture over HTTPS](./docs/screenshots/desktop-browser.png)

</div>

---

OxideOS is a fully preemptive, multi-process operating system written from scratch in Rust (`no_std`). It boots on real hardware and in QEMU, runs a composited desktop GUI (window manager, dock, program launcher, window overview, Settings, Files, Notepad, Terminal, calendar, notifications and quick settings), has a TCP/IP network stack, and can execute programs compiled with **musl libc** — including a full **Bash** shell, the **Lua 5.4 interpreter**, **BusyBox 1.36**, and (loaded from the FAT disk at runtime) the **CPython 3** interpreter.

## Highlights

| | |
|---|---|
| **Boots on real hardware** | BIOS and UEFI via Limine v9 |
| **Preemptive multitasking** | Round-robin scheduler, Ring 3, fork/exec/waitpid |
| **Copy-on-write fork** | Parent/child share refcounted physical frames; private copy made lazily on first write |
| **GUI desktop** | Compositor, window manager, dock, launcher with search, window overview, wallpapers and accent colours, PS/2 mouse |
| **Desktop apps** | Settings, Files (file manager), Notepad, Terminal, System Monitor, Calculator, Browser, calendar, notifications, quick settings |
| **Web browser** | A port of [NetSurf](https://www.netsurf-browser.org/): HTML, CSS, pictures and simple JavaScript over HTTPS ([build it](#web-browser-netsurf)) |
| **Full TCP/IP stack** | RTL8139 / Intel e1000 / AMD PCnet NIC (auto-detected) + smoltcp — TCP, UDP, ICMP, DHCP (auto), ARP, DNS |
| **Linux syscall ABI** | 80+ syscalls at Linux x86-64 numbers — musl programs just work |
| **musl libc** | Compile C and C++ programs with `musl-gcc` and run them, static or with shared libraries |
| **Bash** | Full Bash shell, embedded in the kernel |
| **Python 3** | CPython 3 interpreter, loaded from the FAT disk at runtime via PATH fallback (not embedded) |
| **Lua 5.4.7** | Full REPL and script execution, embedded in the kernel |
| **BusyBox 1.36.1** | 300+ Unix applets — ash, awk, sed, find, gzip, tar, … |
| **Installable** | `/bin/install` writes OxideOS to a second disk from inside the OS, or updates it and keeps your files |
| **Two architectures** | One tree builds for x86-64 and ARM64 — see below |

---

## Dual architecture: x86-64 + ARM64

The same kernel tree builds for **x86-64** and **AArch64 (ARMv8-A)** from one
source tree — portable code is shared, and architecture-specific code lives
under `kernel/src/kernel/arch/<arch>/` behind an `arch::cpu` facade (no raw
`asm!` outside it). Both boot through the same Limine v9 protocol, so the
kernel receives an identical environment on either.

```bash
make KARCH=x86_64  run     # mature build: everything in the table above
make KARCH=aarch64 run     # QEMU virt, Cortex-A72, UEFI (AAVMF)
```

x86-64 is the mature target. The ARM64 port has the desktop, storage, network, the
shell and our other programs, and runs ARM Linux programs such as **Firefox**, also in
VMware Fusion on an Apple Silicon Mac (`make vmware`, see [docs/firefox.md](docs/firefox.md)).
`make test-arm` tests it. Still x86-64 only: the serial shell tests and the installer. Live status table and per-feature
design docs: **[docs/arm/](docs/arm/README.md)**.

---

## Screenshots

All captured in QEMU at 1920×1080.

| | |
|:---:|:---:|
| ![Settings, showing the System page over the file manager](./docs/screenshots/settings.png) | ![The wallpaper page of Settings with eleven small pictures](./docs/screenshots/settings-wallpaper.png) |
| **Settings** — eight sections with deeper pages | **Settings → Appearance → Wallpaper** |
| ![All programs, with a search field above them](./docs/screenshots/launcher.png) | ![Small live pictures of four open windows](./docs/screenshots/overview.png) |
| **All programs** — the Windows key, then type to search | **Overview** — every open window |
| ![The file manager with a text file selected and previewed](./docs/screenshots/files.png) | ![Terminal after running primes, with the System Monitor app](./docs/screenshots/terminal-sysmon.png) |
| **Files** — the file manager, with a preview | **Terminal** and the **System Monitor** app |
| ![Settings, showing the network card and its addresses](./docs/screenshots/settings-network.png) | ![Browser refusing a site whose certificate expired](./docs/screenshots/certificate-error.png) |
| **Settings → Network → Network card** | **Text browser** refusing an expired certificate |

---

## Quick Start

### Download and run (no build needed)

Download the latest ISO from [Releases](https://github.com/shukla-surendra/OxideOS/releases/latest):

```bash
qemu-system-x86_64 \
    -M pc -serial stdio -cdrom oxide_os-x86_64.iso -boot d \
    -m 2G -cpu max \
    -netdev user,id=net0 -device rtl8139,netdev=net0
```

### Build from source

```bash
# 1. Clone the repo
git clone https://github.com/shukla-surendra/OxideOS
cd OxideOS

# 2. Install all dependencies (Ubuntu/Debian) — Rust nightly, QEMU, cross
#    toolchains, ISO/disk tools, LLD, etc. Safe to re-run on an existing system.
make setup
source "$HOME/.cargo/env"

# 3. Build and run
make run               # desktop in a QEMU window (Cocoa on macOS, SDL on Linux)
make run-bios          # BIOS boot, serial output — best for development
make run-gui-x86_64    # UEFI boot, SDL window with mouse and GUI
make run-headless      # no desktop: the shell runs on the serial console in your terminal
```

The desktop is an optional Cargo feature (`gui`, on by default). `GUI=0` builds a
headless kernel without the window manager, compositor or GUI syscalls; the
userspace shell runs on the serial port instead. It works with any target (e.g.
`make run-bios GUI=0`), and `export GUI=0` makes it the default for your shell.

**On macOS** `make setup` does not apply (it uses apt). Install QEMU, xorriso
and a nightly Rust toolchain yourself (for example `brew install qemu xorriso e2fsprogs ca-certificates`
and [rustup](https://rustup.rs)), then `make all && make run`. Click inside the
window to give the OS the mouse; Ctrl+Option+G releases it. In the desktop, open
**Browser** from the dock (or type `run browser` in the terminal) to browse the web.
Run `make netsurf` once before `make` to get the [graphical browser](#web-browser-netsurf)
instead of the text one.

Prefer to install manually? See `install_dep.sh` or the [dependency table](#dependencies) below.

---

## What's Inside

### Kernel

- **Boot**: Limine v9 (BIOS + UEFI), GDT/TSS, IDT, PIC, PIT at 100 Hz
- **CPU**: `int 0x80` legacy gate + `SYSCALL/SYSRET` fast path, Ring 3
- **Scheduler**: Preemptive round-robin, up to 1000 programs and threads, per-process CR3
- **Threads**: Linux-compatible `clone` and `futex`, so pthreads from musl work (test: `threadtest`)
- **Processes**: copy-on-write `fork` / `exec` / `waitpid` / `exit`, ELF64 loader, argv/envp (SysV ABI)
- **Shared libraries**: position-independent programs, `.so` files and `dlopen`, through musl's own dynamic linker (test: `sharedtest`)
- **Links between programs**: Unix sockets with descriptor passing, `epoll`, `eventfd`, `timerfd`, `memfd` and shared memory; see [docs/ipc.md](docs/ipc.md) (test: `ipctest`)
- **Memory**: Physical frame allocator, `mmap` with pages loaded when touched, a page cache shared between programs, shared file mappings, `mremap`, `brk/sbrk`; when none is left the biggest program ends, not the system; see [docs/memory.md](docs/memory.md) (test: `vmtest`)
- **Signals**: handlers, masks, alternate stacks, real-time signals and timers as on Linux; see [docs/scheduler.md](docs/scheduler.md#signals) (test: `signaltest`)
- **Pseudo-terminals**: `/dev/ptmx`, line editing, sessions and job control, so you can log in with SSH; see [docs/ssh.md](docs/ssh.md) (test: `ptytest`)
- **Packages**: `pkg` installs programs from Alpine Linux's repositories, signatures checked; see [docs/packages.md](docs/packages.md)
- **Wayland**: graphical Linux programs open windows on the desktop; see [docs/wayland.md](docs/wayland.md) (test: `waylandtest`)
- **Containers**: `oci run -d -p 8080:80 nginx:alpine` runs images from Docker Hub, without Docker; they reach each other by name, can start at boot and have a memory limit; they are not a security boundary; see [docs/containers.md](docs/containers.md)
- **Firefox**: `pkg install firefox`, then `firefox`: Alpine Linux's own package, slow; see [docs/firefox.md](docs/firefox.md)

### Filesystems

| Filesystem | Access | Mounted at |
|-----------|--------|-----------|
| ext2 | Read/write, persistent, symbolic and hard links | `/` (and `/ext2`) |
| RamFS | Read/write, volatile | `/tmp`, and `/` when no ext2 disk is attached |
| FAT16 | Read/write | `/disk` |
| procfs | Read-only | `/proc` (`version`, `cpuinfo`, `meminfo`, `uptime`, `mounts`, `net/pnp`) |
| diskfs | Read-only | `/store` (live view of on-disk records), `/diskinfo` |
| VFS devices | — | `/dev/null`, `/dev/zero`, `/dev/random`, `/dev/urandom`, `/dev/tty` |

### Userspace Programs

```
Shells:       sh (pipes, quotes, $VAR, export, redirection), bash
Coreutils:    ls cat ps cp mv rm mkdir pwd echo grep wc
              head tail sort sleep kill touch true false
Network:      wget nc (netcat — TCP/UDP), ping
Editor:       edit (nano-like)
GUI apps:     terminal filemanager notepad sysmon browser textbrowser
System:       install (live disk installer), pkg (package installer), oci (containers)
musl/C:       hello_musl musl_test threadtest sharedtest ipctest
              disktest signaltest ptytest waylandtest vmtest
Interpreters: lua busybox (embedded), python3 (loaded from /disk at runtime)
```

### Desktop GUI

A composited desktop environment:

- **Window manager** — windows that move, resize, maximise (double-click the title) and snap to half the screen at its edges
- **Dock**, **launcher** (Windows key, type to search) and **overview** — starting programs and switching windows (also Alt+Tab)
- **Settings** — system, memory, running programs, power, accent colour, wallpaper, dock, brightness, network with a connection test, date and time zone, apps, storage, mouse and shortcuts; kept in `/etc/desktop.conf`
- **Notepad** — text editor with a menu bar (open/save, find, word wrap, etc.)
- **Terminal** — runs `sh`, `bash`, coreutils, BusyBox, Lua, and Python 3 (from disk)
- **File Manager** — browse `/` and `/disk` (FAT16)
- **System Monitor** (`sysmon`) — live memory, uptime and process stats
- **Browser** (`browser`) — [NetSurf](#web-browser-netsurf) when it has been built: CSS, pictures (PNG, JPEG, GIF, SVG), forms, cookies and simple JavaScript
- **Text browser** (`textbrowser`, and `browser` in a build without NetSurf) — text-mode web browser: HTTP/1.1 and HTTPS (TLS 1.3) with certificate verification against the current list of trusted authorities, redirects, links and DuckDuckGo search
- **Calendar, notifications and quick settings** — behind the clock and the icons at the right of the top bar

### Linux-Compatible Syscalls (80+)

OxideOS uses Linux x86-64 syscall numbers so musl-compiled binaries run without modification:

```
read write open close stat fstat lstat poll lseek mmap mprotect munmap brk
sigaction sigprocmask sigreturn sigsuspend sigaltstack setitimer ioctl readv writev access pipe sched_yield
mremap madvise dup dup2 nanosleep getpid fork vfork execve exit waitpid
kill uname fcntl fsync truncate ftruncate getdents64 getcwd chdir rename
mkdir rmdir unlink link symlink readlink openat fstatat … chmod fchmod chown fchown umask gettimeofday
getrlimit getrusage sysinfo getuid getgid getpgrp setsid getppid gettid
arch_prctl set_tid_address clock_gettime exit_group pipe2 pread64 pwrite64
socket bind connect listen accept accept4 sendto recvfrom sendmsg recvmsg
shutdown socketpair getsockname getpeername getsockopt setsockopt fcntl dup3
epoll_create1 epoll_ctl epoll_wait eventfd2 timerfd_create timerfd_settime
memfd_create fallocate ppoll close_range … (+OxideOS's own: 400 and up through int 0x80,
1400 and up through syscall)
```

---

## Demo

### The desktop

| | |
|:---:|:---:|
| ![A Wikipedia article with pictures in the maximised browser](./docs/screenshots/browser-wikipedia.png) | ![The Hacker News front page in the browser](./docs/screenshots/browser-hackernews.png) |
| **Browser** — Wikipedia, with its pictures | **Browser** — Hacker News |
| ![Firefox showing a Wikipedia article](./docs/screenshots/firefox.png) | |
| **Firefox** — Alpine Linux's package, unchanged | |

More pictures are under [Screenshots](#screenshots).

### Lua 5.4 REPL

```
$ lua
Lua 5.4.7  Copyright (C) 1994-2024 Lua.org, PUC-Rio
> print("Hello from OxideOS!")
Hello from OxideOS!
> for i = 1, 5 do io.write(i*i .. " ") end
1 4 9 16 25
```

### BusyBox

```
$ busybox ls /bin
busybox.elf  cat.elf  cp.elf  edit.elf  grep.elf ...
$ busybox ash
~ $ echo "BusyBox shell on OxideOS"
BusyBox shell on OxideOS
```

### Web browser (NetSurf)

```bash
make netsurf    # once: downloads NetSurf and its libraries, builds userspace/bin/netsurf.elf
make run        # the browser is now part of the desktop
```

This needs `x86_64-linux-musl-gcc`, a host C compiler with libpng and zlib,
`pkg-config`, `flex`, `bison`, `gperf`, `perl`, `python3`, `curl`, and the DejaVu fonts
(`apt install fonts-dejavu`, or set `NETSURF_FONTS` to the folder with the `.ttf`
files). The port itself — window surface, HTTP/HTTPS fetcher, font and SVG
drawing — is in [`userspace/netsurf/`](userspace/netsurf/).

What it does not do: video, sites that are built entirely in JavaScript, modern
JavaScript (`let`, `=>`, `Promise`, `fetch`), or redrawing for what a script
changes after the page has loaded. It is x86-64 only, like all user programs.

NetSurf is licensed under the GPL v2, not under the OxideOS license, so neither
its source nor its binary is in this repository. If you pass on an image that
contains it, the GPL's terms apply to it, including offering its source.

### Run your own C program with musl libc

```bash
# On your host:
musl-gcc -static -O2 -o myprogram myprogram.c
# Copy to userspace/bin/myprogram.elf
# Add to kernel/src/kernel/programs.rs
# make && make run-bios
```

Without `-static` the program uses shared libraries. OxideOS brings musl's C
library and dynamic linker; put any other `.so` files in `/lib` on the root
disk, or next to the program if it was linked with `-rpath '$ORIGIN'`:

```bash
musl-gcc -O2 -o myprogram myprogram.c -L. -lmylib
# On OxideOS: /bin/myprogram, /lib/libmylib.so
```

Programs built for glibc (most desktop distributions) need glibc's dynamic
linker instead and do not run. Symbolic links are not followed yet, so copy a
library under the name the program asks for (`libz.so.1`, not `libz.so.1.3`).

---

## Architecture

```
OxideOS/
├── kernel/                      # no_std Rust kernel
│   └── src/
│       ├── main.rs              # entry point, subsystem init
│       ├── gui_loop.rs          # desktop GUI main loop
│       ├── gui/                 # desktop environment
│       │   ├── window_manager.rs, dock, launcher, settings, themes
│       │   ├── notepad.rs, terminal.rs, text_editor.rs
│       │   ├── start_menu.rs, launcher.rs, overview.rs
│       │   ├── calendar.rs, notifications.rs, quick_settings.rs
│       │   └── menu.rs, widgets.rs, fonts.rs, colors.rs
│       └── kernel/
│           ├── proc/            # scheduler, ELF loader, programs, tty
│           ├── sys/             # syscall dispatch (syscall_core, syscall)
│           ├── mem/             # paging frame allocator
│           ├── fs/              # vfs, ramfs, fat, ext2, procfs, diskfs, mbr
│           ├── drivers/         # ata, pic, timer, keyboard, serial
│           │   └── net/         # rtl8139, e1000, pcnet, smoltcp glue, dns
│           ├── ipc/             # pipes, shared memory, Unix sockets, epoll
│           └── arch/            # gdt, idt, interrupts
├── userspace/                   # Rust userspace crates (workspace)
│   ├── oxide-rt/                # no_std syscall wrappers
│   ├── oxide-widgets/           # GUI widget toolkit
│   ├── sh/, bash                # shells
│   ├── coreutils/               # ls cat grep wc head tail sort …
│   ├── terminal/, filemanager/, sysmon/, browser/  # GUI apps
│   ├── ping/, wget/, nc/, edit/, install/
│   ├── netsurf/                 # NetSurf browser port and its build script
│   └── hello_musl/              # musl libc reference programs
└── docs/
    ├── plan.md              # full feature roadmap
    ├── installation.md
    └── dev_workflow.md
```

---

## Developer Workflow

### Dependencies

| Tool | Purpose | Install |
|------|---------|---------|
| `qemu-system-x86_64` | Run the OS | `apt install qemu-system-x86` |
| `xorriso` | Build the boot ISO | `apt install xorriso` |
| `mtools` (`mformat`, `mcopy`) | Create FAT disk images | `apt install mtools` |
| `dosfstools` (`mkfs.fat`) | FAT formatter | `apt install dosfstools` |
| `e2fsprogs` (`mke2fs`) | Create the ext2 root disk | `apt install e2fsprogs` |
| Rust nightly | Compile kernel + userspace | `rustup override set nightly` |
| `nasm` | Assemble `.asm` programs | `apt install nasm` |
| `gcc` cross | Compile C userspace programs | `apt install gcc-x86-64-linux-gnu` |

### QEMU Run Targets

| Target | Machine | Display | Disk | Notes |
|--------|---------|---------|------|-------|
| `make run-bios` | `-M pc` (i440FX) | stdio serial | FAT16 on ATA | **Best for dev** — ATA works, fast boot |
| `make run-gui-x86_64` | q35 + UEFI | SDL window | FAT16 on ATA | Full GUI + mouse; grab with first click, release Ctrl+Alt+G |
| `make run-x86_64` | q35 + UEFI | stdio serial | none | Headless UEFI boot |
| `make run-headless` | q35 + UEFI | none (serial shell) | FAT16 on ATA | Builds with `GUI=0`; Ctrl+C to guest, quit with Ctrl+A X |
| `make run-kvm-x86_64` | q35 + KVM | GTK | FAT16 | Hardware-accelerated (WSL2: enable nested virt) |
| `make run-install-x86_64` | q35 + UEFI | SDL | install image | Test the pre-built install image |
| `make run-install-bios` | `-M pc` | stdio | install image | BIOS-boot the install image |

### Typical Dev Loop

```bash
# Edit kernel source
$EDITOR kernel/src/kernel/syscall.rs

# Rebuild and test (fastest path)
make kernel && make run-bios

# After editing userspace
make userspace && make kernel && make run-bios

# Full clean rebuild
make distclean && make run-bios
```

### Persistent FAT16 Data Disk

The kernel mounts a FAT16 disk at `/disk/`. Create it once and it persists across boots:

```bash
make disk              # creates oxide_disk.img (4 MB FAT16, only needed once)
make run-bios          # ATA disk auto-detected on this target
```

Files placed in `oxide_disk.img` are visible as `/disk/<name>`. To populate from the host:

```bash
sudo mount -o loop oxide_disk.img /mnt
sudo cp myfile.txt /mnt/
sudo umount /mnt
```

#### Running CPython 3 from disk

Python 3 is not embedded in the kernel — it ships as a plain ELF on the FAT
disk and is found via a PATH-style fallback (bare command names are looked
up as `/disk/<name>` and `/disk/<name>.elf`):

```bash
cd userspace
make python3-rebuild   # builds a static musl CPython 3.12 (run once, slow)
make python3           # copies python onto ../oxide_disk.img as /python3.elf
cd ..
make run-bios
```

```
$ python3
Python 3.12.9 (main, ...) on oxide
>>> print("Hello from CPython on OxideOS!")
Hello from CPython on OxideOS!
```

### Root Disk (where your files live)

The `make run*` targets create `oxide_ext2.img`, a 2 GB ext2 disk (it takes only the space in use), the first
time you use them, and attach it as `/`. Files you save anywhere except `/tmp`
are still there after a reboot, and rebuilding the OS doesn't touch them.
Creating it needs `mke2fs` (e2fsprogs); without the disk, OxideOS still boots
but `/` is in RAM. If you start QEMU yourself with `-M pc`, attach it with
`-drive file=oxide_ext2.img,format=raw,if=ide,index=3`.

To copy files in from the host while OxideOS is not running:

```bash
debugfs -w -R "write myfile.txt home/myfile.txt" oxide_ext2.img
```

### Full Makefile Reference

| Target | Description |
|--------|-------------|
| `make` | Build ISO (`oxide_os-x86_64.iso`) |
| `make kernel` | Rebuild kernel only |
| `make userspace` | Rebuild userspace only |
| `make netsurf` | Download and build the NetSurf browser (once) |
| `make run-bios` | QEMU BIOS boot, ATA disk, serial output |
| `make run-gui-x86_64` | QEMU UEFI boot, SDL window + mouse |
| `make run-x86_64` | QEMU UEFI boot, serial only |
| `make run-kvm-x86_64` | QEMU with KVM acceleration |
| `make disk` | Create 4 MB FAT16 data disk (once) |
| `make ext2-disk` | Create the 2 GB ext2 root disk (the run targets do this for you) |
| `make smoke-persist` | Test that files survive a reboot |
| `make clean-ext2` | Delete the root disk **and the files on it** |
| `make install-image` | Build 192 MB bootable install image |
| `make test-arm` | Run the ARM test programs on several emulated machines, and on the CPU of an Apple Silicon Mac |
| `make vmware` | VM for VMware Fusion on an Apple Silicon Mac: the ARM build, with network; runs Firefox |
| `make vmware-x86` | VM for VMware on an Intel or AMD computer: the full system |
| `make install-vdi` | Convert install image to VirtualBox VDI |
| `make run-install-x86_64` | Boot install image in QEMU (UEFI, SDL) |
| `make run-install-bios` | Boot install image in QEMU (BIOS) |
| `make clean` | Remove ISO and build artefacts |
| `make clean-disk` | Remove `oxide_disk.img` |
| `make clean-install` | Remove install images |
| `make distclean` | Remove all build output including `limine/` and `ovmf/` |

### ATA Disk and QEMU Machine Types

OxideOS uses ATA PIO for disk I/O (port `0x1F0`). This requires the legacy IDE controller:

| QEMU flag | Chipset | IDE at 0x1F0? | Use case |
|-----------|---------|--------------|----------|
| `-M pc` | i440FX/PIIX4 | ✓ Yes | Dev testing, BIOS boot |
| `-M q35` + UEFI | ICH9 | ✗ No | GUI testing (no disk needed for ISO boot) |
| `-M q35` + IDE drive | ICH9 | ✓ Yes | Installed disk boot |

### WSL2 Notes

- SDL display requires an X server (VcXsrv, WSLg, or X410).
- KVM acceleration requires nested virtualisation: add `nestedVirtualization=true` to `~/.wslconfig` and restart WSL.
- All non-GUI targets (`run-bios`, `run-x86_64`) work without an X server.

---

## Installation on Real Hardware / VirtualBox

### Method A — Pre-built image (simplest)

```bash
make install-image          # builds oxide_install.img (192 MB)
sudo ./install.sh /dev/sdX  # DANGER: replaces ALL data on /dev/sdX
```

Boot the USB on any x86_64 machine with UEFI or legacy BIOS firmware.

#### VirtualBox with pre-built VDI

```bash
make install-vdi            # converts oxide_install.img → oxide_install.vdi
```

1. **New VM** → Name: `OxideOS`, Type: `Other`, Version: `Other/Unknown (64-bit)`
2. **Hardware** → RAM: 256 MB minimum
3. **Hard Disk** → *Use an existing virtual hard disk file* → select `oxide_install.vdi`
4. **Settings → System → Motherboard** → Enable EFI for UEFI boot *(or leave disabled for BIOS boot)*
5. **Start**

---

### Method B — Live installer (boot from ISO, install to disk)

This is the traditional "boot from CD, install to disk" workflow.

#### VirtualBox Setup

**Step 1 — Create the VM**

1. Open VirtualBox → **New**
2. Name: `OxideOS`, Type: `Other`, Version: `Other/Unknown (64-bit)`
3. RAM: 256 MB (512 MB recommended)
4. **Hard Disk** → *Create a new virtual hard disk*
   - Format: VDI (or VMDK), Size: **256 MB minimum**
   - This is the **installation target** — starts blank

**Step 2 — Attach the boot ISO**

1. **Settings → Storage**
2. Click the CD icon → *Choose a disk file* → select `oxide_os-x86_64.iso`
3. Ensure the controller type is **IDE** (not SATA) for compatibility

**Step 3 — Configure boot order**

1. **Settings → System → Motherboard**
2. Boot order: **Optical** first, then **Hard Disk**
3. Enable EFI if you want UEFI boot (optional)

**Step 4 — Start and install**

1. **Start** the VM — OxideOS boots from the ISO
2. In the terminal window, type:
   ```
   install
   ```
3. The installer shows the target disk size and asks for confirmation:
   ```
   OxideOS Installer  v0.1
   Target disk: 256 MB  (524288 sectors)

   Type YES to continue, anything else to abort: YES

   Installing OxideOS...
     [1/4] Formatting EFI boot partition (FAT32)...
     [2/4] Formatting data partition (FAT16)...
     [3/4] Writing Limine + kernel to boot partition...
     [4/4] Writing MBR partition table...

   Installation complete!
   ```
4. **Shut down** the VM (power icon at the top right → Shut down, or `kill 1` in shell)

**Step 5 — Remove the ISO and boot from disk**

1. **Settings → Storage** → remove the ISO from the optical drive
2. **Settings → System → Motherboard** → move **Hard Disk** to first in boot order
3. **Start** — OxideOS boots from the installed disk

#### QEMU equivalent

```bash
# 1. Create blank target disk
dd if=/dev/zero bs=1M count=256 of=install_target.img

# 2. Boot ISO with blank disk as second drive
qemu-system-x86_64 \
    -M pc -serial stdio \
    -cdrom oxide_os-x86_64.iso -boot d \
    -drive file=oxide_disk.img,format=raw,if=ide,index=0 \
    -drive file=install_target.img,format=raw,if=ide,index=1 \
    -m 2G -cpu max

# 3. Run 'install' in the OxideOS shell, type YES

# 4. Boot the installed disk (UEFI)
qemu-system-x86_64 \
    -M q35 -serial stdio \
    -drive if=pflash,unit=0,format=raw,file=ovmf/ovmf-code-x86_64.fd,readonly=on \
    -drive if=pflash,unit=1,format=raw,file=ovmf/ovmf-vars-x86_64.fd \
    -drive file=install_target.img,format=raw,if=ide,index=0 \
    -display sdl -m 2G -cpu max
```

#### What the installer writes

| Step | Action |
|------|--------|
| 1 | Format partition 1 (64 MB, FAT32) — EFI boot |
| 2 | Format partition 2 (64 MB, FAT16) — OxideOS data |
| 3 | Write `EFI/BOOT/BOOTX64.EFI`, Limine BIOS stage, `limine.conf`, kernel binary |
| 4 | Write MBR — **written last** (safe failure state) |

#### Installed Disk Layout

```
oxide_install.img  (192 MB)
├── MBR  [LBA 0]
│   ├── Limine BIOS bootstrap
│   ├── Partition 1: EFI  (FAT32, 64 MB)
│   └── Partition 2: Data (FAT16, 64 MB)
│
├── Partition 1 — FAT32 (EFI System)
│   ├── EFI/BOOT/BOOTX64.EFI     ← UEFI entry point
│   ├── boot/limine/limine.conf
│   ├── boot/limine/limine-bios.sys
│   └── boot/kernel              ← full kernel + all userspace embedded
│
└── Partition 2 — FAT16 (user data, mounted as /disk/)
```

---

## Roadmap

See [docs/plan.md](docs/plan.md) for the full feature roadmap. Key upcoming milestones:
- [x] DHCP auto-activation (DNS resolver and `dhcpv4::Socket` wired into the net stack)
- [x] Basic procfs (`/proc/version`, `/proc/cpuinfo`, `/proc/meminfo`, `/proc/uptime`, `/proc/mounts`)
- [ ] Per-process procfs (`/proc/PID/maps`, `/proc/PID/status`)
- [x] Copy-on-write fork
- [x] ext2 write support
- [ ] Job control (`bg`, `fg`, `Ctrl+Z`)
- [x] Shared memory (`memfd`, shared `mmap`; System V `shm` calls are missing)
- [x] Package installer
- [x] Wayland display support for Linux programs (drawn by the processor; no OpenGL)
- [ ] SMP (multi-core)

---

## Design Docs

Short, why-not-how design-rationale docs — decisions made, tradeoffs, and
known limitations for each subsystem:

- [docs/boot.md](docs/boot.md)
- [docs/interrupts.md](docs/interrupts.md)
- [docs/memory.md](docs/memory.md)
- [docs/scheduler.md](docs/scheduler.md)
- [docs/filesystem.md](docs/filesystem.md)
- [docs/ipc.md](docs/ipc.md)
- [docs/packages.md](docs/packages.md)
- [docs/ssh.md](docs/ssh.md)
- [docs/wayland.md](docs/wayland.md)
- [docs/firefox.md](docs/firefox.md)
- [docs/containers.md](docs/containers.md)

For step-by-step "how it works" walkthroughs instead, see
[docs/oxide_cocepts/](docs/oxide_cocepts/) and [docs/study/](docs/study/).

---

## Contributing

Contributions are welcome! See [CONTRIBUTING.md](CONTRIBUTING.md) for how to add a syscall, write a userspace program, or fix a bug.

Good first issues: [issues labeled `good first issue`](https://github.com/shukla-surendra/OxideOS/issues?q=label%3A%22good+first+issue%22)



## License

Copyright © 2025 Surendra Shukla. See [LICENSE](LICENSE) for terms.

Attribution required. Commercial redistribution of OxideOS itself is not permitted — building products on top of it is fine.
