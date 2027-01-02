# OxideOS Development Plan

**Goal: an OS a real person can use.** Someone downloads an image, boots it on a real
computer, in a virtual machine or on EC2, logs in, keeps files, uses the network, installs
programs and runs containers, without reading source code to see what works.

Checked against the code on 1 January 2027. An item counts as done when a user can see
it work, not when there is code for it. Everything holds for x86-64 and ARM64, unless it
says otherwise. Which desktop programs come next is in [software-plan.md](software-plan.md).

## Where to begin

What has to be true before version 1.0, security and updates included, and in which order,
is in [production-plan.md](production-plan.md). The list below is about features.

1. [Where we stopped](production-plan.md#where-we-stopped) there says what comes next. Item 1 below
   is part of it.
2. `make run` (or `make run-arm` on a Mac with Apple's processor) starts the desktop.
3. The tests: `tools/smoke-headless.py`, `test-accounts.py`, `test-install.py`, `test-hardware.py`,
   `test-wayland.py`, `test-arm.py` and the others in `tools/`. Each says at its top how it
   is used; GitHub runs most of them at every push.

## Open, in this order

### 1. The kernel on many cores

- the load test for 24 hours on four cores
- tries on EC2, in VMware on x86-64 (whose machines are set to one core until then; on ARM four work), and on a computer without the old timer chip (PIT)
- network, files and memory have locks of their own for what is done most often (page faults, reading
  files, sending and receiving); writing, `mmap`, `poll`, pipes and sockets between programs still need the one
  for all of the kernel ([scheduler.md](scheduler.md#locks-for-a-part))
- text, shadows and icons of the desktop are still drawn with that lock; pictures are not any more

Programs run on all cores already ([scheduler.md](scheduler.md#several-cores)).

The kernel's lock has no queue any more, so systems on a busy host no longer stand still.

**Done when** all tests pass on GitHub ten times in a row (four so far).

### 2. Pictures

Photos shows PNG, JPEG, GIF and BMP files, and Files shows them small. Left: WebP, which
needs Firefox so far, and moving pictures that are very large.

**Done when** WebP files open in Photos, too.

### 3. Develop software on OxideOS

On hold while the kernel comes first.

Write, build, run, debug and publish a program without another computer. The tools come
from Alpine's packages; OxideOS has to give them what they need. One step at a time:

1. **Terminal and editor.** vim, Neovim, helix, micro, nano, Geany and Mousepad work
   ([software.md](software.md)), vim and nano also in the desktop's Terminal.
2. **Git.** Works: clone over HTTPS and SSH, commit, push over SSH. Left: a push to GitHub.
3. **C and C++.** Works: `pkg install build-base`, cmake and ninja.
4. **Python.** Works: `pip`, virtual environments, and packages that must be compiled.
5. **Other languages.** Node.js with `npm`, Go, and Rust with `cargo` work with small
   projects. Left: Java, and large projects.
6. **Finding mistakes.** `inotify` is there: programs notice changed files. Left: `ptrace`,
   for `gdb` and `strace`.
7. **Databases and services** run in containers already; a project with several of them
   should start with one command, as with Docker Compose.
8. **A short name for all of it:** `pkg install dev` brings editor, git, C and Python, and
   says how much room it takes. New disks need more than 2 GB for this.

All of this was tried on ARM64 only; x86-64 is left.

VSCodium, which is VS Code, starts, edits and has a working terminal ([vscode.md](vscode.md)). Open:
extensions, and Enter in its "Save As" window.
Its server part, used from a browser on another computer, may be the shorter way.

**Done when** somebody clones a project from GitHub, changes it in an editor, builds and
debugs it and pushes the change, for one project each in C, Python, Node.js and Rust; and
OxideOS builds one of its own programs on itself.

### 4. More real computers (x86-64)

- SATA disks, USB keyboards and mice work in QEMU; they have to be tried on real computers
- USB hubs, and keyboards and mice behind them
- USB drives: after the start, OxideOS can't read the one it came from
- touchpads that are neither PS/2 nor USB (I2C), as in most newer laptops
- virtio disk and network cards for x86-64 clouds and virtual machines other than Amazon's
- the first start asks for the network, too

**Done when** a laptop made after 2015 starts from a USB drive, and keyboard, touchpad or
mouse, and disk work.

### 5. Harder to attack

All of it is in stages 2 to 5 of the [production plan](production-plan.md).

- OxideOS's own programs at another address each time; those from packages are already
- containers as a boundary: today they separate, but are not a protection against an attacker

### Smaller things

- VMware on ARM starts with 2 GB of memory only: with 3 or 4 GB the boot loader (Limine) finds no configuration
- a time zone with summer time
- One descriptor for both ends of a named pipe (`O_RDWR`)
- `/proc`: names of mapped files in `maps`, `environ`, and descriptors 0 to 2 of programs in the console
- System V shared memory
- letters other than Latin in the desktop's font (Linux programs bring their own)
- dragging files between windows
- the desktop's Terminal: tabs, clicks for programs that want them (`htop`, `vim`), and pasting several lines without running them
- the shell: `if`, `for` and scripts with functions (`pkg install bash` has them)
- stopping a program in the background that writes to the terminal (`SIGTTOU`, `stty tostop`)
- `ls -l` of OxideOS's own `ls` does not show where links lead

## Done

| What | How it is now |
|---|---|
| Videos on YouTube to the end | A film of ten minutes plays through in Firefox. Programs learn the time zone from Settings, which the first start asks for; with a wrong one YouTube stops ([firefox.md](firefox.md#what-does-not)) |
| Log in as yourself | Passwords (SHA-512, `/etc/shadow`), `login`, a login and a lock screen, Settings > Accounts; Alice can't read what is Bob's ([users.md](users.md)). The installer asks for name and password, too |
| SSH for everybody, and `sudo` | Alice logs in with her password or key; programs with the setuid bit run as their owner ([ssh.md](ssh.md), [users.md](users.md#programs-that-run-as-somebody-else)) |
| A name of your own | The first start asks for it; `usermod -l`, `hostname` and Settings change it later; the home folder and open Terminals follow ([users.md](users.md#your-name-and-your-home-folder)) |
| Terminal | Colours, full-screen programs such as vim, nano and htop, scrolling back, selecting and copying; the shell has history, Tab, `;`, `&&`, `\|\|`, `<`, `2>` and `*` |
| All processor cores | Programs and threads run on up to 16 cores, on both; `coretest` ([scheduler.md](scheduler.md#several-cores)) |
| Stop and continue programs | `Ctrl+Z`, `fg`, `bg`, `jobs`, `SIGSTOP`, `SIGCONT`, `SIGPIPE`, in the console, the Terminal and over SSH ([scheduler.md](scheduler.md#signals)) |
| Random addresses | Stack, heap, libraries and programs from packages are elsewhere at each start ([memory.md](memory.md)) |
| SATA disks, USB keyboards and mice | On both; disks with another system on them are left alone ([installation.md](installation.md)) |
| System calls refuse bad addresses | `calltest` makes every call with addresses that are not the program's; the kernel goes on ([users.md](users.md)) |
| Files survive a restart | `/` is ext2 with a journal, a cache, symbolic and hard links; tested with thousands of simulated power cuts ([filesystem.md](filesystem.md)) |
| Honest `ps`, `top` and `htop` | `/proc/PID` with state, arguments, memory, processor time, threads and open files, `/proc/stat`, `/proc/loadavg`. A container sees its own programs only |
| File permissions | Owner, group and mode count as on Linux ([filesystem.md](filesystem.md#who-may-do-what)) |
| Fast disks | NVMe on both, DMA for IDE, SATA on both, virtio on ARM64 |
| Memory | Loading on demand, mapped files, a page cache, limits for containers, no execution of data, read-only memory stays read-only ([memory.md](memory.md)) |
| Desktop | One clipboard for all, smooth fonts, resizing, Settings, Files (Ctrl+H shows hidden files), Notepad, Calculator, System Monitor |
| Linux programs | Shared libraries, threads, signals, timers (`timer_create` too), `epoll`, Unix sockets, terminals |
| Graphical Linux programs | Wayland; Firefox, Chromium, LibreOffice and VLC run, and their dialogs stay in front ([wayland.md](wayland.md)) |
| Installing programs | `pkg`, with the packages of Alpine Linux ([packages.md](packages.md)) |
| Sound | Desktop and Linux programs |
| Network | Calls that don't wait, socket options, renewing of the address, SSH ([ssh.md](ssh.md)) |
| Servers | Container images run without Docker, nginx and databases among them ([containers.md](containers.md)) |
| Amazon EC2 (x86-64) | An AMI with one command ([ec2.md](ec2.md)) |
| Installer | Writes a disk with an ext2 root, and updates one without touching the files ([installation.md](installation.md)) |
| ARM64 | All of the old port plan: memory, scheduler, Linux programs, network, disks, USB, desktop ([arm/](arm/README.md)) |

## Dropped

| What | Why |
|---|---|
| `opkg`, a package format of our own | `pkg` installs from 28,000 packages that others maintain |
| `/bin/httpd` | nginx runs in a container |
| oxide-libc, a C library of our own | musl works, and programs expect it |
| A window protocol of our own, second version | Wayland does this for new programs; the messages that our own need are there |
| Capabilities in the style of `pledge` | Users and permissions first; no program would use it |

Older documents and commits mention phases such as "P12.1". They come from an earlier form
of this plan, which is in the history of this file.
