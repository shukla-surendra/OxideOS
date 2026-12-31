# OxideOS Development Plan

**Goal: an OS a real person can use.** Someone downloads an image, boots it on a real
computer, in a virtual machine or on EC2, logs in, keeps files, uses the network, installs
programs and runs containers, without reading source code to see what works.

Checked against the code on 31 December 2026. An item counts as done when a user can see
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

### 3. Use all processor cores

One core does everything. This is the largest item, and what Firefox and busy servers need most:

- find and start the other cores: from the ACPI tables and with the local APIC on x86-64, with PSCI on ARM64
- data for each core, and a timer interrupt on each
- locks for the scheduler, files, memory, network and window manager, which now rely on
  being alone; one lock for the whole kernel is a good first step

**Done when** `nproc` tells the truth, two busy programs take as long as one, and the
24-hour load test passes on four cores.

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

### Smaller things

- `/proc`: names of mapped files in `maps`, `environ`, and descriptors 0 to 2 of programs in the console
- remove the built-in Python 3 (the one on the FAT disk, with what builds it) and let it come
  from packages: `pkg install python3`, tried with a script and with `pip`
- `timer_create` (vim waits for it) and codes for moving the cursor in the desktop's Terminal
- System V shared memory and `inotify` for Linux programs
- letters other than Latin in the desktop's font (Linux programs bring their own)
- a picture viewer (Firefox shows them until then), and dragging files between windows
- `ls -l` of OxideOS's own `ls` does not show where links lead
- a C compiler on OxideOS itself

## Done

| What | How it is now |
|---|---|
| Log in as yourself | Passwords (SHA-512, `/etc/shadow`), `login`, a login and a lock screen, Settings > Accounts; Alice can't read what is Bob's ([users.md](users.md)) |
| System calls refuse bad addresses | `calltest` makes every call with addresses that are not the program's; the kernel goes on ([users.md](users.md)) |
| Files survive a restart | `/` is ext2 with a journal, a cache, symbolic and hard links; tested with thousands of simulated power cuts ([filesystem.md](filesystem.md)) |
| Honest `ps`, `top` and `htop` | `/proc/PID` with state, arguments, memory, processor time, threads and open files, `/proc/stat`, `/proc/loadavg`. A container sees its own programs only |
| File permissions | Owner, group and mode count as on Linux ([filesystem.md](filesystem.md#who-may-do-what)) |
| Fast disks | NVMe on both, DMA for IDE, SATA and virtio on ARM64 |
| Memory | Loading on demand, mapped files, a page cache, limits for containers, no execution of data ([memory.md](memory.md)) |
| Desktop | One clipboard for all, smooth fonts, resizing, Settings, Files, Notepad, Calculator, System Monitor |
| Linux programs | Shared libraries, threads, signals, timers, `epoll`, Unix sockets, terminals |
| Graphical Linux programs | Wayland; Firefox, LibreOffice and VLC run ([wayland.md](wayland.md)) |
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
