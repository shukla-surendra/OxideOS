# Plan: ready for production

**Goal: version 1.0, which people can trust with their files and put on a network.**
[plan.md](plan.md) says what OxideOS can do and which features come next. This plan says
what has to be true before 1.0, and in which order to get there.

Written on 1 January 2027, from reading the code, the documents and the history. The
security part comes from **reading only**: nothing was attacked. What it lists as missing
has to be confirmed in the code when its turn comes.

## Where we stopped

On 2 January 2027, in stage 1. The first three rows of its table are done as far as the
table says; stages 2 to 8 have not begun. Everything until then is in `master`, and all
tests passed on a Mac. To go on, in this order:

1. **Measure x86-64 speed once more.** Run `coretest kernel` with this kernel and with the
   one from before the exact waits. Two comparisons showed no difference; the third, after a
   small fix for network ports, was spoiled because the Mac went to sleep. Keep the lid open
   and the power connected.
2. **VMware on ARM with 3 GB and more** (stage 1, fourth row). With 2 GB it starts; with 3
   or 4 GB Limine finds no configuration. The cause is not known. First see whether a newer
   Limine does the same, and whether it depends on the disk or only on the memory. The
   machine is `tools/vmware-arm.vmx`.
3. **The other rows of stage 1** from top to bottom, then what is left of the first two.
4. **The 24 hours under load**: `tools/soak.py`, which starts x86-64 machines only. For ARM
   it has to be extended first.

Small things that were noticed and not tried:

- `sudo` that asks for a password. `tools/test-ssh.py` tries it only with a rule that asks
  for none.
- About 2 in 100 waits of 1 ms still take longer than 2 ms; on an idle emulated x86-64
  machine about 1 in 7 when a signal ends the wait. See what a real x86-64 computer does
  before working on it.

## What 1.0 promises

| Promise | For 1.0 |
|---|---|
| Where it runs | QEMU and VMware on ARM64; QEMU, VMware and EC2 on x86-64. Real computers are a preview, with a list of those that were tried |
| Files | No file that was saved is lost by a crash, a power cut or an update |
| People | Users of one machine can't read or change what belongs to others, or stop the machine |
| Network | Nothing listens that the owner did not start |
| Updates | Signed, and the version before can be started again |
| Time | Fixes for security problems come for the newest version |

Not promised: protection from somebody who holds the computer in their hands (until disks
are encrypted), containers as a wall against hostile programs (until stage 5), Secure Boot.

## Earlier work this builds on

| Part | There already |
|---|---|
| Accounts | Passwords (SHA-512), login and lock screen, a wait after a wrong password, `su`, `sudo`, setuid ([users.md](users.md)) |
| Files | Permissions as on Linux; a journal, tested with thousands of simulated power cuts ([filesystem.md](filesystem.md)) |
| System calls | `calltest` makes every call with addresses that are not the program's |
| Memory | Data is not executed, read-only stays read-only, random addresses for packages ([memory.md](memory.md)) |
| Kernel | On x86-64 it can't execute a program's memory (SMEP); it ends the largest program before memory runs out |
| Downloads | TLS with checked certificates; signed package lists; archives can't write outside their place |
| Containers | Own files and processes, memory limits, no access to EC2's metadata service ([containers.md](containers.md)) |
| Tests | Start, restart, accounts, installer, hardware, Wayland, SSH, journal, containers and ARM in `tools/`; GitHub runs many at every push |
| Load | `tools/soak.py` keeps a server busy for as long as wanted |

## The stages

Each stage leaves a system that works. Size: S is a few changes, M a part of the system,
L many parts.

### Stage 1: a kernel that keeps going

Everything else rests on this.

| Work | Size | Done when |
|---|---|---|
| Drawing the desktop no longer holds the kernel's lock. Done for pictures, wallpaper and frosted glass; left: text, shadows and icons, when all of the desktop is drawn | M | `waylandtest film`: another program gets at most 6% fewer system calls done, also while a window is moved |
| Locks of their own for network, files and memory. Done for page faults, reading files, sending and receiving; left: writing, `mmap`, `poll`, pipes and sockets between programs | L | `coretest kernel`: three programs, each using another part, get more than twice the work of one done. Now 242% on ARM (87% before) and 245% on x86-64 (101%) |
| Waits more exact than 10 ms. Done | M | `coretest waits`: a wait of 1 ms takes less than 2 ms, on both, done. Now 1.0 to 1.5 ms on ARM and 1.3 to 2.0 ms on emulated x86-64, in all eight ways to wait (10 to 20 ms before) |
| VMware on ARM with 3 GB and more: the boot loader finds no configuration | M | It starts with 2, 3, 4 and 8 GB |
| Errors in place of panics: go through each `unwrap`, `expect` and `panic!` that a program, a disk or the network can reach | M | Each is gone, or has a comment that says why it can't happen |
| The kernel's own memory running out fails one call, not the system | M | A test fills it, and the system goes on |
| A crash leaves a report on the disk, and a server restarts by itself | M | The report is there after the restart |
| Tries on EC2, VMware x86-64, and a computer without the PIT | S | All tests pass there |

**Gate:** 24 hours of `soak.py` on four cores on both, and all tests ten times in a row
on GitHub (four so far).

### Stage 2: security review

Reading, with a list of results. No stage after it starts from guesses.

1. **Write down who is trusted with what**: the owner, other users, packages, containers,
   web pages, the network, a disk that is plugged in. One page, `docs/security.md`.
2. **Read each border**, and note every place where the check is missing or unclear:

| Border | What to look at |
|---|---|
| Programs to the kernel | System calls, `ioctl`, addresses, sizes that overflow, objects used after they are closed, two threads changing the same thing |
| User to user | `/proc`, shared memory, queues, sockets, terminals, windows, clipboard, signals, setuid programs |
| Network to the kernel | DHCP, DNS, TCP, and the choice of numbers that others must not guess |
| Disk to the kernel | ext2, FAT, partition tables, the journal, programs (ELF) that are damaged on purpose |
| Devices to the kernel | USB descriptors, lengths that virtual hardware reports |
| Internet to the system | `pkg`, `oci`, TLS, archives, pictures in Photos |

3. **Go through `unsafe`** (about 3,300 lines mention it): each block gets a reason or goes.
4. **Check what others wrote**: versions and known problems of every crate and of Limine.

**Gate:** each result has a weight (critical, high, medium, low), an owner and a test that
would catch it. Serious ones are fixed before they are described in public.

### Stage 3: hardening

Critical and high results of stage 2 come first. Then:

| Work | Size |
|---|---|
| The kernel reads a program's memory only through a few functions; SMAP (x86-64) and PAN (ARM64) stop all else | L |
| The kernel's code can't be written, its data can't be executed | M |
| An empty page below each kernel stack, so that an overflow stops instead of spreading | S |
| UMIP, and the answers to processor faults such as Meltdown and Spectre, on processors that need them | M |
| The kernel at another address at each start | M |
| OxideOS's own programs at random addresses, too | M |
| Limits for each user: processes, memory, open files, sockets, disk; some kept back for the owner | M |
| Random numbers from several sources on x86-64, and wherever the network needs numbers that can't be guessed | S |
| A firewall: nothing comes in unless allowed, with a page in Settings | M |
| A log of logins, `sudo` and changes of accounts, which only the owner can read | S |
| Longer waits after repeated wrong passwords, also over SSH | S |

**Gate:** each has a test that fails without it, and the system is at most 5% slower in
the comparison page and `coretest`.

### Stage 4: testing that looks for mistakes

- **Fuzzing on the development computer**, for code that reads foreign data: ext2, FAT,
  partition tables, ELF, tar, gzip, certificates, DNS and DHCP answers, pictures. The
  code has to be built as a library first, which makes it easier to test anyway.
- **Random system calls** in QEMU, as an extension of `calltest`: sequences, several
  threads, and arguments that are nearly right.
- **Automatic checks at each push**: `cargo audit`, `cargo deny`, Clippy, and ARM64
  started as well as built, where GitHub's computers allow it.
- **A penetration test, later and only when asked for.** In machines made for it, by
  somebody other than the author of the code, with a written scope. It comes after
  stage 3: before that it would find what stage 2 lists already.

**Gate:** 24 hours of fuzzing for each reader without a crash; no critical or high
result open.

### Stage 5: programs kept apart

| Work | Size | Done when |
|---|---|---|
| `seccomp` and namespaces | L | Firefox and Chromium run with their own sandboxes on |
| Containers: limits on processor, processes and disk; fewer calls; root inside is nobody outside | L | [containers.md](containers.md) no longer says "not a wall" |
| Questions before a program uses files outside its own, for programs from the desktop | M | Decide after the first two |

### Stage 6: updates, recovery and release

| Work | Size | Done when |
|---|---|---|
| Update from the running system, signed, with a key that is not on GitHub | L | A changed image is refused |
| Two kernels on the disk; the old one starts if the new one fails | M | A broken kernel on purpose ends in the old one |
| Hints for updates of packages, security ones first | S | Settings shows them |
| Backup and restore of the home folder; `fsck` at the start | M | A restored home is the same |
| Encrypted disks | L | The installer offers it; without the password nothing can be read |
| Version numbers, a list of changes, and the same image from the same source | M | Two builds are equal |
| `SECURITY.md`: how to report a problem, and how soon there is an answer | S | It is there |

**Gate:** an update from the version before keeps files, accounts and packages, on both;
pulling the power at any point of it leaves a system that starts.

### Stage 7: features for 1.0

They can go on beside stages 2 to 6, one at a time.

| Area | For 1.0 | After 1.0 |
|---|---|---|
| Network | IPv6, a page for fixed addresses, the network in the first start | Wi-Fi, VPN |
| Desktop | WebP, letters other than Latin, dragging files, tabs in the Terminal, a Software window | Bluetooth, several screens, printing |
| Ease of use | Large text, strong contrast, everything by keyboard, other keyboard layouts | Reading aloud |
| Time | Summer time | |
| Programs | D-Bus, System V shared memory, the gaps in `/proc`, `O_RDWR` on pipes, `SIGTTOU` | |
| Developers | `gdb` and `strace` (`ptrace`), all tools on x86-64, `pkg install dev` | Java, compose files |
| Shell | `if`, `for`, functions | |
| Computers | USB drives and hubs | I2C touchpads, sleep, graphics cards |

Details are in [plan.md](plan.md) and [software-plan.md](software-plan.md).

### Stage 8: release candidate

1. No new features; only fixes.
2. Two weeks of daily use on the desktop, and a server under load for seven days.
3. Somebody who has never seen OxideOS installs it with the documents alone.
4. Every document is checked against the system.

## 1.0 is ready when

- [ ] every gate above is passed, on x86-64 and ARM64
- [ ] no critical or high security result is open, and the medium ones are in the documents
- [ ] no known way to lose a saved file
- [ ] seven days under load without a restart, and with no memory lost
- [ ] update, going back, and restoring a backup were each done on a system in use
- [ ] the documents name what is not supported

## Order, and what can go wrong

1 → 2 → 3 → 4 → 6 → 8, with 7 beside them. Stage 5 can follow 1.0, as long as the
documents say that containers and browsers are not walled off.

| Risk | Answer |
|---|---|
| Splitting the kernel's lock brings mistakes that show up rarely | One part at a time, each with its own load test, the old lock kept until it passes |
| SMAP and PAN touch every system call | First the few functions, then the switch |
| The list of features grows | What is not in the 1.0 column waits |
| One person, 54,000 lines of kernel | Less code: what nobody uses is removed in stage 2 |
