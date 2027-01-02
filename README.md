<div align="center">

# OxideOS

**The operating system written in Rust, for your server and your screen**

Run containers on Amazon EC2, or a full desktop in a virtual machine

x86-64 and ARM64 · Containers without Docker · EC2 · SSH · Journaling filesystem · Desktop · Runs Linux programs

[![Build](https://github.com/shukla-surendra/OxideOS/actions/workflows/build.yml/badge.svg)](https://github.com/shukla-surendra/OxideOS/actions/workflows/build.yml)
[![License](https://img.shields.io/badge/license-Custom%20Open%20Source-blue)](#license)
[![Rust](https://img.shields.io/badge/language-Rust%20(nightly)-orange?logo=rust)](https://www.rust-lang.org/)
[![Platform](https://img.shields.io/badge/platform-x86--64%20%7C%20aarch64-lightgrey)](#dual-architecture-x86-64--arm64)
[![Latest Release](https://img.shields.io/github/v/release/shukla-surendra/OxideOS?label=latest%20ISO)](https://github.com/shukla-surendra/OxideOS/releases/latest)

![The OxideOS desktop: Files, a film in VLC and a Terminal over a sunset wallpaper, with a bar above and a dock below](./docs/screenshots/desktop.png)

</div>

---

OxideOS is not a Linux distribution. Its kernel is its own, written in Rust, and yet it runs Linux programs: nginx, Redis
and PostgreSQL from their usual images, Bash and Python, and on the desktop even Firefox, Chromium and LibreOffice.

```bash
oci run -d --restart --name web -p 80:80 nginx:alpine
```

> **Before you rely on it:** nobody has reviewed its security yet. Use it for small servers of your own, and keep copies of data that matters.

## Highlights

### As a server

| | |
|---|---|
| **Runs on Amazon EC2** | Make an AMI with one command, log in with SSH, set it up with user data. Tried on a `t3.micro`: SSH answers after 17 seconds ([docs](docs/ec2.md)) |
| **Containers without Docker** | `oci run nginx:alpine`: images from Docker Hub and other registries, private ones too, on x86-64 and ARM64. Ports, volumes, memory limits, names, start at boot ([docs](docs/containers.md)) |
| **Survives power cuts** | A journal like that of ext3, tested with thousands of simulated power cuts |
| **File permissions** | Owner, group and mode count as on Linux: a server in a container that gives up being root is held to them ([docs](docs/filesystem.md#who-may-do-what)) |
| **Made for clouds** | NVMe disks, Amazon's ENA network card, a filesystem that grows with the disk, and a clean stop when the instance is stopped |
| **Small** | No desktop, no services besides SSH; the AMI's snapshot takes about 60 MB |

### As a desktop, and underneath

| | |
|---|---|
| **Boots on real hardware** | BIOS and UEFI via Limine v9 |
| **Preemptive multitasking** | Round-robin scheduler, Ring 3, fork/exec/waitpid |
| **Copy-on-write fork** | Parent/child share refcounted physical frames; private copy made lazily on first write |
| **Desktop** | Dock, launcher with search, window overview, frosted-glass panels, wallpapers and accent colours, sharp on HiDPI screens |
| **Yours from the first start** | It asks for your name, a password and a name for the computer; your home is `/home/NAME`. Others get accounts of their own, and can't read your files ([docs](docs/users.md)) |
| **A real terminal** | Colours, vim, nano and htop in the whole window, scrolling back, and a shell with history, Tab, pipes, `&&` and `*` |
| **Desktop apps** | Settings, Files (file manager), Notepad, Terminal, Photos, System Monitor, Calculator, Browser, calendar, notifications, quick settings |
| **Web browser** | A port of [NetSurf](https://www.netsurf-browser.org/): HTML, CSS, pictures and simple JavaScript over HTTPS ([build it](#web-browser-netsurf)) |
| **Full TCP/IP stack** | RTL8139 / Intel e1000 / AMD PCnet / Amazon ENA NIC (auto-detected) + smoltcp — TCP, UDP, ICMP, DHCP (auto), ARP, DNS |
| **Linux syscall ABI** | 80+ syscalls at Linux x86-64 numbers — musl programs just work |
| **musl libc** | Compile C and C++ programs with `musl-gcc` and run them, static or with shared libraries |
| **Bash** | Full Bash shell, embedded in the kernel |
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
make run        # x86-64, the mature build: everything in the table above
make run-arm    # ARM64
```

x86-64 is the mature target. The ARM64 port has the desktop, storage, network, the
shell and our other programs, and runs ARM Linux programs such as **Firefox**, also in
VMware Fusion on an Apple Silicon Mac (`make vm-arm`, see [docs/firefox.md](docs/firefox.md)). Still x86-64 only: the serial shell tests and the installer. Live status table and per-feature
design docs: **[docs/arm/](docs/arm/README.md)**.

---

## Screenshots

Taken on OxideOS itself, in QEMU on an Apple Silicon Mac, at 2560×1600. Click one to see it in full.

| | |
|:---:|:---:|
| ![The login screen with two people to choose from](./docs/screenshots/login.png) | ![The first start, asking for a name, a password and a name for the computer](./docs/screenshots/welcome.png) |
| **Log in** — everyone has an account and files of their own | **First start** — a few questions, and it is yours |
| ![Firefox playing Big Buck Bunny on YouTube](./docs/screenshots/firefox.png) | ![VLC playing the film Sintel](./docs/screenshots/vlc.png) |
| **Firefox** — YouTube; `pkg install firefox` | **VLC** — `pkg install vlc` |
| ![A terminal that started nginx in a container, and Firefox showing its page](./docs/screenshots/containers.png) | ![A Rust program in Geany, compiled and run in the Terminal](./docs/screenshots/geany.png) |
| **Containers** — nginx from Docker Hub, without Docker | **Write Rust on it** — Geany, with `rustc` from `pkg install cargo` |
| ![LibreOffice Writer with a Word document](./docs/screenshots/libreoffice.png) | ![Chromium showing rust-lang.org](./docs/screenshots/chromium.png) |
| **LibreOffice** — `pkg install libreoffice` | **Chromium** — `pkg install chromium` |
| ![The Files window with pictures, one of them previewed](./docs/screenshots/files.png) | ![htop in the Terminal beside the System Monitor](./docs/screenshots/terminal-sysmon.png) |
| **Files** — with previews | **Terminal** with htop, and the **System Monitor** |
| ![All programs, with a search field above them](./docs/screenshots/launcher.png) | ![Small live pictures of the open windows](./docs/screenshots/overview.png) |
| **All programs** — the Windows key, then type to search | **Overview** — every open window |
| ![Settings, showing the accounts](./docs/screenshots/settings-accounts.png) | ![The wallpaper page of Settings with eleven small pictures](./docs/screenshots/settings-wallpaper.png) |
| **Settings → Accounts** | **Settings → Appearance → Wallpaper** |

<sub>The films are *Sintel* and *Big Buck Bunny*, © Blender Foundation, [CC BY 3.0](https://creativecommons.org/licenses/by/3.0/). Names and logos of other programs belong to their owners.</sub>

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
git clone https://github.com/shukla-surendra/OxideOS
cd OxideOS
```

Install the tools once, on Ubuntu, Debian or a Mac with [Homebrew](https://brew.sh):

```bash
bash install_dep.sh
source "$HOME/.cargo/env"
```

Then choose one of the [five commands](#commands). `make` alone lists them.

---

## Commands

| Command | What you get | Use it on |
|---|---|---|
| [`make run`](#make-run) | OxideOS for Intel/AMD (x86-64) in a QEMU window | Linux, Mac |
| [`make run-arm`](#make-run-arm) | OxideOS for ARM in a QEMU window | Linux, Mac; fast on an Apple Silicon Mac |
| [`make vm`](#make-vm) | A virtual machine for **VMware** or **VirtualBox** | An Intel/AMD computer with Linux, Windows or macOS |
| [`make vm-arm`](#make-vm-arm) | A virtual machine for **VMware Fusion** | An Apple Silicon Mac |
| [`make server`](docs/ec2.md) | A disk image without the desktop that runs containers, to make an **AMI** of | EC2 (tried on a `t3.micro`), QEMU |

Each one builds what it needs, so the first time takes several minutes and downloads
the boot loader. Your files are on a disk of their own: running a
command again brings in the new build and keeps them.

### `make run`

Builds the x86-64 system and starts its desktop in QEMU, on Linux and on a Mac.

- Click in the window to give OxideOS the mouse. Ctrl+Alt+G (Ctrl+Option+G on a Mac) gives it back.
- On an Intel/AMD Linux computer it uses KVM if you may write to `/dev/kvm`, which is much
  faster. On an Apple Silicon Mac the processor is emulated, so expect it to be slow
  and use `make run-arm` for daily use.
- Your files are in `oxide_ext2.img` (2 GB; it only takes the space in use).

### `make run-arm`

The same for ARM. An Apple Silicon Mac runs it on its own processor, at full speed; other
computers emulate one. Your files are in `oxide_ext2-arm.img`: a disk of its own, because
programs you install are for one kind of processor.

### `make vm`

Builds the folder `oxide_os-x86.vmwarevm`. Copy it to the Intel/AMD computer, if you
built it elsewhere. Needs `qemu-img`, which comes with QEMU.

**VMware** (Workstation, Player or Fusion): open `oxide_os.vmx`.

**VirtualBox** uses two files of the same folder:

1. **New**: type *Other*, version *Other/Unknown (64-bit)*, and as ISO image `oxide_os.iso`.
2. **Hardware**: 2048 MB of memory, EFI off. Several processors should work, but were not tried there.
3. **Hard disk**: *Use an existing virtual hard disk file*, `files.vmdk`.
4. **Settings → Storage**: both must be on the **IDE** controller.
5. **Settings → Network → Advanced**: adapter type *Intel PRO/1000 MT Desktop*.
6. **Start**.

### `make vm-arm`

Builds `oxide_os.vmwarevm`. Then:

```bash
open oxide_os.vmwarevm
```

To update it later, choose **Activities → Shut Down** in OxideOS and run `make vm-arm`
again. Closing the window only suspends the machine; the command tells you if that is so.

The machine's disk has 2 GB. `make grow-vm-arm` makes it 8 GB, or `DISK_GB=20` and so on,
and keeps your files. Shut the machine down first.

### Options

Add these behind a command:

| Option | For | What it does |
|---|---|---|
| `GUI=0` | `run`, `run-arm` | No desktop: a shell in your terminal. Quit with Ctrl+A, then X. |
| `SSH_PORT=2222` | `run`, `run-arm` | Port 2222 of your computer leads to [ssh](docs/ssh.md) in OxideOS. |
| `RESOLUTION=1920x1080` | all | Size of the screen. `vm-arm` uses 2560x1600 if you don't say, for a Retina display. |
| `AUDIO=none` | `run`, `run-arm` | No sound card. Otherwise what QEMU finds: `coreaudio`, `pa`, ... |

For example: `make run GUI=0`

### Start again with empty disks

Delete the disk, **and all files on it**: `oxide_ext2.img` (`run`), `oxide_ext2-arm.img`
(`run-arm`) or the folder of the virtual machine. The next command makes a new one.

Working on OxideOS itself? Tests and the rest are in the
[developer workflow](docs/dev_workflow.md).

---

## What's Inside

### Kernel

- **Boot**: Limine v9 (BIOS + UEFI), GDT/TSS, IDT, PIC, PIT at 100 Hz
- **CPU**: `int 0x80` legacy gate + `SYSCALL/SYSRET` fast path, Ring 3
- **Scheduler**: Preemptive round-robin, waits exact to less than a millisecond, up to 1000 programs and threads, per-process CR3
- **Several processor cores**: programs and threads run on up to 16 at the same time; the kernel itself on one at a time; see [docs/scheduler.md](docs/scheduler.md#several-cores) (test: `coretest`)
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
- **Chromium**: `pkg install chromium`, then `chromium`, without its sandbox; see [docs/chromium.md](docs/chromium.md)
- **VLC**: `pkg install vlc`: videos and music, with sound
- **LibreOffice**: `pkg install libreoffice`: also opens and saves Word and Excel files
- **Geany, Neovim, htop and more**: [all programs that were tried, with their commands](docs/software.md)
- **PDF**: a double click in Files opens it in Firefox; Office files, videos and music open in LibreOffice and VLC

### Filesystems

| Filesystem | Access | Mounted at |
|-----------|--------|-----------|
| ext2, and ext3 with its journal | Read/write, persistent, symbolic and hard links | `/` (and `/ext2`) |
| RamFS | Read/write, volatile | `/` when no ext2 disk is attached |
| FAT16 | Read/write | `/disk` |
| procfs | Read-only | `/proc` (`version`, `cpuinfo`, `meminfo`, `uptime`, `mounts`, `net/pnp`) |
| diskfs | Read-only | `/store` (live view of on-disk records), `/diskinfo` |
| VFS devices | — | `/dev/null`, `/dev/zero`, `/dev/random`, `/dev/urandom`, `/dev/tty` |

### Userspace Programs

```
Shells:       sh (history, Tab, pipes, redirection, ; && ||, *, $VAR, jobs), bash
Coreutils:    ls cat ps cp mv rm mkdir pwd echo grep wc
              head tail sort sleep kill touch true false date
              uname whoami hostname oxfetch (the system at a glance)
Accounts:     passwd adduser deluser usermod su login
Network:      wget (http and https, -O FILE, -q), nc (netcat — TCP/UDP), ping
Editor:       edit (nano-like)
GUI apps:     filemanager notepad photos sysmon calculator browser textbrowser
System:       install (live disk installer), pkg (package installer), oci (containers)
musl/C:       hello_musl musl_test threadtest sharedtest ipctest
              disktest signaltest ptytest waylandtest vmtest coretest
Interpreters: lua busybox; Python: pkg install python3
```

### Desktop GUI

A composited desktop environment:

- **Window manager** — windows that move, resize from every edge and corner, maximise (double-click the title) and snap to half the screen at its edges
- **Dock**, **launcher** (Windows key, type to search) and **overview** — starting programs and switching windows (also Alt+Tab)
- **Settings** — system, memory, running programs, power, accent colour, wallpaper, dock, brightness, network with a connection test, date and time zone, apps, storage, mouse and shortcuts; kept in `/etc/desktop.conf`
- **Notepad** — text editor with a menu bar (open/save, find, word wrap, etc.)
- **Terminal** — an `xterm` with 256 and more colours for full-screen programs; runs `sh`, `bash`, coreutils, BusyBox and Lua, and what `pkg` installs, such as Python, git, gcc, Node.js, Go and Rust
- **File Manager** — browse `/` and `/disk` (FAT16), with small previews of pictures
- **Photos** (`photos`) — PNG, JPEG, GIF and BMP: zoom, move, turn, the other pictures of the folder, and "use as wallpaper"
- **Screenshots** — Print, Windows/Command + Shift + S or the desktop's menu; Alt + Print takes only the window in front. They go to `Pictures`
- **System Monitor** (`sysmon`) — graphs of processor and memory, and a list of programs that can be ended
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
userspace/netsurf/build.sh   # once: downloads NetSurf and its libraries, builds userspace/bin/netsurf.elf
make run                     # the browser is now part of the desktop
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
# make run
```

Without `-static` the program uses shared libraries. OxideOS brings musl's C
library and dynamic linker; put any other `.so` files in `/lib` on the root
disk, or next to the program if it was linked with `-rpath '$ORIGIN'`:

```bash
musl-gcc -O2 -o myprogram myprogram.c -L. -lmylib
# On OxideOS: /bin/myprogram, /lib/libmylib.so
```

Programs built for glibc (most desktop distributions) need glibc's dynamic
linker instead and do not run.

---

## Architecture

```
OxideOS/
├── kernel/                      # no_std Rust kernel
│   └── src/
│       ├── main.rs              # entry point, subsystem init
│       ├── gui_loop.rs          # desktop GUI main loop
│       ├── gui/                 # desktop environment
│       │   ├── window_manager.rs, bar.rs, dock.rs, launcher.rs, overview.rs
│       │   ├── notepad.rs, terminal.rs, file_manager.rs, settings.rs
│       │   ├── calendar.rs, notifications.rs, quick_settings.rs
│       │   └── graphics.rs, fonts.rs, icons.rs, wallpapers.rs, theme.rs
│       └── kernel/
│           ├── proc/            # scheduler, ELF loader, programs, tty
│           ├── sys/             # syscall dispatch (syscall_core, syscall)
│           ├── mem/             # paging frame allocator
│           ├── fs/              # vfs, ext2 and its journal, permissions, ramfs, fat, procfs
│           ├── drivers/         # ata, nvme, pic, timer, keyboard, serial, screen, sound
│           │   └── net/         # rtl8139, e1000, pcnet, ena, virtio, smoltcp glue, dns
│           ├── ipc/             # pipes, shared memory, Unix sockets, epoll
│           └── arch/            # gdt, idt, interrupts
├── userspace/                   # Rust userspace crates (workspace)
│   ├── oxide-rt/                # no_std syscall wrappers
│   ├── oxide-widgets/           # GUI widget toolkit
│   ├── sh/, bash                # shells
│   ├── coreutils/               # ls cat grep wc head tail sort …
│   ├── filemanager/, sysmon/, browser/  # GUI apps
│   ├── ping/, wget/, nc/, edit/, install/
│   ├── netsurf/                 # NetSurf browser port and its build script
│   └── hello_musl/              # musl libc reference programs
└── docs/
    ├── plan.md              # full feature roadmap
    ├── production-plan.md   # what has to be true before 1.0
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

### Data disk

Besides `/`, OxideOS mounts a FAT16 disk at `/disk` if there is one. `make run` and
`make run-arm` attach it once it exists:

```bash
make oxide_disk.img                           # once: 4 MB, empty
mcopy -i oxide_disk.img myfile.txt ::         # seen as /disk/myfile.txt
```

### Root Disk (where your files live)

`make run` creates `oxide_ext2.img`, a 2 GB ext2 disk (it takes only the space in use), the first
time you use it, and attaches it as `/`. Files you save anywhere except `/tmp`
are still there after a reboot, and rebuilding the OS doesn't touch them.
Creating it needs `mke2fs` (e2fsprogs); without the disk, OxideOS still boots
but `/` is in RAM. If you start QEMU yourself with `-M pc`, attach it with
`-drive file=oxide_ext2.img,format=raw,if=ide,index=3`.

To copy files in from the host while OxideOS is not running:

```bash
debugfs -w -R "write myfile.txt home/myfile.txt" oxide_ext2.img
```

### ATA Disk and QEMU Machine Types

On x86-64, OxideOS drives IDE disks (port `0x1F0`, with DMA), SATA (AHCI) and NVMe disks. QEMU's
`-M q35` has no IDE; its disks are SATA:

| QEMU flag | Chipset | IDE at 0x1F0? | Use case |
|-----------|---------|--------------|----------|
| `-M pc` | i440FX/PIIX4 | ✓ Yes | Dev testing, BIOS boot |
| `-M q35` + UEFI | ICH9 | ✗ No | GUI testing (no disk needed for ISO boot) |
| `-M q35` + IDE drive | ICH9 | ✓ Yes | Installed disk boot |

### WSL2 Notes

- SDL display requires an X server (VcXsrv, WSLg, or X410).
- KVM acceleration requires nested virtualisation: add `nestedVirtualization=true` to `~/.wslconfig` and restart WSL.
- `make run GUI=0` works without an X server.

---

## Installation on Real Hardware / VirtualBox

### Method A — Pre-built image (simplest)

```bash
make oxide_install.img      # 192 MB
sudo ./install.sh /dev/sdX  # DANGER: replaces ALL data on /dev/sdX
```

Boot the USB on any x86_64 machine with UEFI or legacy BIOS firmware.

For VirtualBox, use [`make vm`](#make-vm).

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
3. Ensure the controller type is **IDE**: the installer looks for the disk there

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
- [x] Per-process procfs: `ps`, `top` and `htop` show what runs
- [x] Copy-on-write fork
- [x] ext2 write support, with a journal
- [x] Stopping programs with `Ctrl+Z`, and `jobs`, `fg` and `bg`
- [x] SATA disks, USB keyboards and mice, on both processors
- [x] Random addresses for programs (ASLR)
- [x] Shared memory (`memfd`, shared `mmap`; System V `shm` calls are missing)
- [x] Package installer
- [x] Wayland display support for Linux programs (drawn by the processor; no OpenGL)
- [x] Accounts and passwords, on the console and on the desktop
- [x] SMP (multi-core): programs on up to 16 cores
- [ ] The kernel on several cores at the same time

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
- [docs/software.md](docs/software.md): programs that were tried, and how to install them
- [docs/users.md](docs/users.md)
- [docs/ssh.md](docs/ssh.md)
- [docs/wayland.md](docs/wayland.md)
- [docs/firefox.md](docs/firefox.md)
- [docs/chromium.md](docs/chromium.md)
- [docs/containers.md](docs/containers.md)
- [docs/ec2.md](docs/ec2.md)

For step-by-step "how it works" walkthroughs instead, see
[docs/oxide_cocepts/](docs/oxide_cocepts/) and [docs/study/](docs/study/).

---

## Contributing

Contributions are welcome! See [CONTRIBUTING.md](CONTRIBUTING.md) for how to add a syscall, write a userspace program, or fix a bug.

Good first issues: [issues labeled `good first issue`](https://github.com/shukla-surendra/OxideOS/issues?q=label%3A%22good+first+issue%22)



## License

Copyright © 2025–2027 Surendra Shukla. See [LICENSE](LICENSE) for terms.

The letters of the desktop are [Inter](https://github.com/rsms/inter) and [JetBrains Mono](https://github.com/JetBrains/JetBrainsMono), which have their own free licenses, in [`kernel/fonts`](kernel/fonts).

Attribution required. Commercial redistribution of OxideOS itself is not permitted — building products on top of it is fine.
