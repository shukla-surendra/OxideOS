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

### 2. Stop and continue programs

`Ctrl+Z`, `bg`, `SIGSTOP`, `SIGCONT`, and `SIGPIPE`. `jobs`, `fg` and `&` work.

**Done when** `Ctrl+Z` stops `htop`, `ps` shows it as `T`, and `fg` brings it back.

### 3. Develop software on OxideOS

Write, build, run, debug and publish a program without another computer. The tools come
from Alpine's packages; OxideOS has to give them what they need. One step at a time:

1. **Terminal and editor.** The desktop's Terminal learns the codes for moving the cursor
   (or `foot` takes its place), and vim starts, which waits for `timer_create`. Geany,
   Mousepad, neovim, helix, micro and nano work ([software.md](software.md)).
2. **Git.** `git clone`, `commit` and `push`, over HTTPS and SSH. When last tried, `git`
   did not find github.com.
3. **C and C++.** `pkg install build-base`: gcc, make, headers. Then cmake and ninja.
4. **Python.** Done: `pkg install python3 py3-pip`, with `pip` and virtual environments.
   Packages that must be compiled wait for step 3.
5. **Other languages.** Node.js with `npm`, Go, Rust with `cargo`, Java. Each needs a lot
   of memory, threads and small files, so each will show something that is missing.
6. **Finding mistakes.** `ptrace`, for `gdb` and `strace`, and `inotify`, with which
   editors and development servers notice changed files.
7. **Databases and services** run in containers already; a project with several of them
   should start with one command, as with Docker Compose.
8. **A short name for all of it:** `pkg install dev` brings editor, git, C and Python, and
   says how much room it takes. New disks need more than 2 GB for this.

VSCodium, which is VS Code, starts, edits and has a working terminal ([vscode.md](vscode.md)). Open:
extensions, notice of changed files (`inotify`), and Enter in its "Save As" window.
Its server part, used from a browser on another computer, may be the shorter way.

**Done when** somebody clones a project from GitHub, changes it in an editor, builds and
debugs it and pushes the change, for one project each in C, Python, Node.js and Rust; and
OxideOS builds one of its own programs on itself.

### 4. More real computers (x86-64)

- SATA disks (AHCI) and USB keyboards and mice (xHCI). Both drivers exist for ARM64
  only; they have to move to the shared part. x86-64 has IDE, NVMe and PS/2.
- virtio disk and network cards for x86-64 clouds and virtual machines other than Amazon's
- the first start asks for time zone, account and network

**Done when** a laptop made after 2015 starts from a USB drive, and keyboard, touchpad or
mouse, and disk work.

### 5. Harder to attack

- programs, libraries and stacks at another address each time (ASLR)
- containers as a boundary: today they separate, but are not a protection against an attacker

### Several cores, what is left

Programs run on all cores ([scheduler.md](scheduler.md#several-cores)). Still to do:

- the load test for 24 hours on four cores
- tries on EC2, in VMware (whose machines are set to one core until then), and on a computer without the old timer chip (PIT)
- locks for each part of the kernel in place of the one for all of it, first so that
  drawing the desktop does not hold up programs

### Smaller things

- The text console does not show what is typed at a program's question, such as Python's
  `input()`; the desktop's Terminal and `foot` do
- `/proc`: names of mapped files in `maps`, `environ`, and descriptors 0 to 2 of programs in the console
- System V shared memory
- letters other than Latin in the desktop's font (Linux programs bring their own)
- a picture viewer (Firefox shows them until then), and dragging files between windows
- `ls -l` of OxideOS's own `ls` does not show where links lead

## Done

| What | How it is now |
|---|---|
| Log in as yourself | Passwords (SHA-512, `/etc/shadow`), `login`, a login and a lock screen, Settings > Accounts; Alice can't read what is Bob's ([users.md](users.md)) |
| All processor cores | Programs and threads run on up to 16 cores, on both; `coretest` ([scheduler.md](scheduler.md#several-cores)) |
| System calls refuse bad addresses | `calltest` makes every call with addresses that are not the program's; the kernel goes on ([users.md](users.md)) |
| Files survive a restart | `/` is ext2 with a journal, a cache, symbolic and hard links; tested with thousands of simulated power cuts ([filesystem.md](filesystem.md)) |
| Honest `ps`, `top` and `htop` | `/proc/PID` with state, arguments, memory, processor time, threads and open files, `/proc/stat`, `/proc/loadavg`. A container sees its own programs only |
| File permissions | Owner, group and mode count as on Linux ([filesystem.md](filesystem.md#who-may-do-what)) |
| Fast disks | NVMe on both, DMA for IDE, SATA and virtio on ARM64 |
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
