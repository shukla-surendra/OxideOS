# OxideOS Development Plan

**Goal: an OS a real person can use.** Someone downloads an image, boots it on a real
computer, in a virtual machine or on EC2, logs in, keeps files, uses the network, installs
programs and runs containers, without reading source code to see what works.

Checked against the code on 1 January 2027. An item counts as done when a user can see
it work, not when there is code for it. Everything holds for x86-64 and ARM64, unless it
says otherwise. Which desktop programs come next is in [software-plan.md](software-plan.md).

## Open, in this order

### 1. Log in as yourself

Passwords, `login`, the login and lock screens, `su`, `passwd` and `adduser` are there
([users.md](users.md)). What is left:

- the installer and the first start ask for a name and a password; an AMI stays with SSH keys
- SSH for others than the owner: `dropbear` lets in only the user that it runs as
- programs with the setuid bit, for Linux's own `su` and `sudo`

**Done when** a new computer asks for a name and a password at its first start, and Alice
can log in with SSH.

### 2. The kernel on many cores

- On GitHub's small machines, with more virtual cores than real ones, a system sometimes
  stops right after the start. The tests now say where each core stood.
- the load test for 24 hours on four cores
- tries on EC2, in VMware (whose machines are set to one core until then), and on a computer without the old timer chip (PIT)
- locks for each part of the kernel in place of the one for all of it, first so that
  drawing the desktop does not hold up programs

Programs run on all cores already ([scheduler.md](scheduler.md#several-cores)).

**Done when** all tests pass on GitHub ten times in a row.

### 3. A picture viewer

A double click on a PNG, JPEG, GIF, BMP or WebP file in Files opens it: zoom, move, turn, the next
picture of the folder. Until then Firefox shows pictures.

**Done when** somebody looks through a folder of photos without installing anything.

### 4. Develop software on OxideOS

On hold while the kernel comes first.

Write, build, run, debug and publish a program without another computer. The tools come
from Alpine's packages; OxideOS has to give them what they need. One step at a time:

1. **Terminal and editor.** vim, Neovim, helix, micro, nano, Geany and Mousepad work
   ([software.md](software.md)). Left: the desktop's Terminal learns the codes for moving
   the cursor, or `foot` takes its place.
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

### 5. More real computers (x86-64)

- SATA disks, USB keyboards and mice work in QEMU; they have to be tried on real computers
- USB hubs, and keyboards and mice behind them
- USB drives: after the start, OxideOS can't read the one it came from
- touchpads that are neither PS/2 nor USB (I2C), as in most newer laptops
- virtio disk and network cards for x86-64 clouds and virtual machines other than Amazon's
- the first start asks for time zone, account and network

**Done when** a laptop made after 2015 starts from a USB drive, and keyboard, touchpad or
mouse, and disk work.

### 6. Harder to attack

- OxideOS's own programs at another address each time; those from packages are already
- containers as a boundary: today they separate, but are not a protection against an attacker

### Smaller things

- One descriptor for both ends of a named pipe (`O_RDWR`)
- `/proc`: names of mapped files in `maps`, `environ`, and descriptors 0 to 2 of programs in the console
- System V shared memory
- letters other than Latin in the desktop's font (Linux programs bring their own)
- dragging files between windows
- the desktop's Terminal: after `bg`, `fg` can't bring a program back to the front
- stopping a program in the background that writes to the terminal (`SIGTTOU`, `stty tostop`)
- `ls -l` of OxideOS's own `ls` does not show where links lead

## Done

| What | How it is now |
|---|---|
| Log in as yourself | Passwords (SHA-512, `/etc/shadow`), `login`, a login and a lock screen, Settings > Accounts; Alice can't read what is Bob's ([users.md](users.md)) |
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
| Desktop | One clipboard for all, smooth fonts, resizing, Settings, Files, Notepad, Calculator, System Monitor |
| Linux programs | Shared libraries, threads, signals, timers, `epoll`, Unix sockets, terminals |
| Graphical Linux programs | Wayland; Firefox, Chromium, LibreOffice and VLC run ([wayland.md](wayland.md)) |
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
