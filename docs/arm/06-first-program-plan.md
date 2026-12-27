# 06 — Plan: running a first program on ARM

Status: **done**, all six parts (B2, B4 and most of B5 in [docs/plan.md](../plan.md)).
To test it: `make test-arm`.

**Goal:** programs run in VMware Fusion on an Apple Silicon Mac, each with memory
of its own, several at a time, with working system calls. x86 keeps working.

What came after it is in [07-linux-programs.md](07-linux-programs.md).

**Not in this step:** the shell and our other programs, Linux programs, network,
windows of programs. What they need from this step is at the end.

## Start condition

This changes `mem/paging_allocator.rs`, `proc/vm.rs`, `proc/scheduler.rs`,
`proc/signals.rs` and `sys/syscall*.rs`. Other work on them (memory limits, clean
shutdown) must be finished and committed first, or the two will collide.

## Where we are

- The kernel's half is mapped by Limine's page tables, to which we add the heap. The
  programs' half is ours, and empty.
- `mem` is shared by both CPUs.
- `fs`, `proc`, `ipc` and `sys` are shared, too. Only windows of programs, the
  installer, the network cards and the entry for calls of Linux programs are x86 only.
- Many programs run at a time, also from files: `run /path` in the desktop's terminal.
  None of ours are built for ARM yet, but for the test programs.
- Exceptions save all registers and can return. One of the kernel that it does not
  expect stops the CPU, after writing out the registers.

## Decisions

1. **Share, don't copy.** Scheduler, `vm.rs` and system calls stay one code base.
   What differs moves to `arch/<cpu>/`: page table entries, saved registers,
   entering and leaving programs, floating point.
2. **Keep the scheduler's model.** `launch_at` and `resume_user_context` go into a
   program and return when it stops; `exit_to_kernel` unwinds. ARM gets the same
   three functions, so `scheduler::run` does not change.
3. **Build the kernel without floating point**, with the target
   `aarch64-unknown-none-softfloat`. The present target lets the compiler use the
   vector registers in the kernel, which would destroy those of programs. x86 has
   the same rule. Check that the desktop is not noticeably slower.
4. **Two kinds of system call, told apart by the number in the instruction:**
   `svc #0` is a Linux call, `svc #1` one of OxideOS's own, like `int 0x80` on x86.
   The CPU reports that number, so the two numberings can't be confused.
   This step needs only `svc #1`.
5. **Flush the whole TLB at each change of address space.** Simple and right.
   Address space numbers (ASIDs) can come later, if measurements ask for them.

## Part 1 — Ground work (done)

| What | Where |
|---|---|
| Kernel without floating point: target `aarch64-unknown-none-softfloat` | both Makefiles, `rust-toolchain.toml`, CI |
| Entry code: `SP_EL1`, a stack of our own, then `kmain` | `arch/aarch64/cpu_setup.rs`, `linker-aarch64.ld` |
| Control registers | `arch/aarch64/cpu_setup.rs` |
| All registers, `ELR` and `SPSR` saved in a `Frame` at every exception, and put back | `arch/aarch64/exceptions.rs` |
| QEMU on the Mac's CPU | `make KARCH=aarch64 run-aarch64-native` |

- **The stack** has 1 MB, not 256 KB: the desktop runs on it, too, and needs more than
  64 KB. System calls will use what is below the main loop.
- **Overflow is found at once**, so there is no guard word. The stack is the first
  thing in the kernel's addresses and nothing is mapped below. The entry code of
  exceptions tests bit 31 of the stack pointer, which only the kernel's addresses have,
  and reports on a small stack of its own. Part 2 must leave what is below unmapped.
- Control registers: `CPACR_EL1` lets programs use floating point, but not SVE and
  SME, whose registers nobody saves. `SCTLR_EL1` allows `DC ZVA`, cache maintenance and
  reading `CTR_EL0`, which C libraries use, and sets `SPAN` (see Traps). `CNTKCTL_EL1`
  lets programs read the clock.
- At each boot, `exceptions::self_test` fills all registers, causes an exception with
  another inside, and checks that nothing changed.

**Checked** on all four machines below: the desktop starts; in QEMU the self-test
passes, too, and with `-accel hvf` keys and mouse work. With mistakes put in on purpose,
a changed register, a stack overflow and a bad address were each reported. Drawing the
whole desktop takes 5.2 ms with and without floating point (`-accel hvf`).
In VMware there is no serial port, so that the self-test's result can't be seen there.

## Part 2 — Memory (done)

| What | Where |
|---|---|
| Shared: frames, kernel heap, mapping, fork, copy-on-write | `mem/paging_allocator.rs` |
| Per CPU: the bits of an entry, the table in use, flushing | `arch/<cpu>/page_table.rs` |

The shared code asks an `Entry` (`is_writable`, `as_cow`, `set_access` …) and never
looks at bits. The two `page_table.rs` offer the same functions:

| Meaning | x86 | ARM |
|---|---|---|
| Present, last level | bit 0 | bits 0 and 1 |
| Program may use it | bit 2 set | `AP[1]`, bit 6 set |
| Writable | bit 1 **set** | `AP[2]`, bit 7 **clear** |
| Not executable | bit 63 | `UXN` bit 54, `PXN` bit 53 |
| Device memory | bits 3, 4 | `AttrIndx`, by `MAIR_EL1` |
| Our marks: copy-on-write, shared | bits 9, 10 | bits 55, 56 |
| Written to | bit 6, set by the CPU | A shared page is read-only until then |
| Must also be set | — | `AF` bit 10, `SH` bits 8–9, `nG` bit 11 for programs |
| Physical memory is mapped at | `0xFFFF_8000_0000_0000` | `0xFFFF_0000_0000_0000` |
| A new program's table | Holds the kernel's half, too | Is empty |

- On ARM a page that a program may not read must also be marked not executable, or the
  program could still run code there. `set_access` does both.
- An entry in use gets another frame by `replace`: on ARM the page is gone for a
  moment, as the CPU must never know both.
- While no program runs, `TTBR0` points to an empty table.
- Drivers get memory for devices from `alloc_dma`; the heap is no longer in the direct
  map, so that `virtual - offset` does not work for it.
- `MAIR_EL1` is left as it is. Limine describes ordinary memory only; an entry that is
  0 means device memory, and we use the first such.

At each ARM boot, `page_table::self_test` makes a page table for a program, maps,
forks, writes, protects, moves and unmaps, and counts the frames afterwards. What a
program could do is asked of the CPU (`AT S1E0R` and `S1E0W`).

**Checked:** x86 passes all suites, with the split alone and with ARM added. The ARM
desktop runs on all four machines, with disks (virtio, SATA) and USB input. Seven
mistakes put in on purpose were each found at boot. Drawing the desktop takes as long
as before (5.0 ms, `-accel hvf`).

## Part 3 — One program (done)

| What | Where |
|---|---|
| `launch_at`, `resume_user_context`, `exit_to_kernel`, `TaskContext` | `arch/aarch64/user_mode.rs` |
| System calls and errors of programs | `on_program_exception` there |
| Test programs | `arch/aarch64/program_tests.rs` |

- `TaskContext` is `x0`–`x30`, `sp`, `pc`, `pstate`: how a `Frame` begins. Both CPUs
  have the same functions for it: `pc`, `stack`, `call_number`, `set_result`,
  `repeat_call`, `skip_call`. The scheduler uses only these. `signals.rs`, the entry of
  system calls and the starting of programs still name x86 registers.
- A system call is `svc #1` with the number in `x8`, arguments from `x0` and the result
  in `x0`. The numbers are those of x86. `svc #0` is answered with "no such call".
- Of `pstate`, only the condition flags are taken from a program.
- An error ends the program with the number of a signal, as on x86.
- **Programs could run the kernel's code.** Limine maps it so that programs can't read
  it, but on ARM that does not stop them from running it. `page_table::init` closes the
  kernel's half at the top level (`UXNTable`, `APTable`).

`make KARCH=aarch64 PROGRAM_TESTS=1 run-aarch64-native` runs small programs (55 since part 6) once the
desktop is there, and shows the outcome as a notification, so that it can be seen in
VMware, too. They print, use bad pointers, touch memory of the kernel, run code where
none may be, use instructions of the kernel, compare all registers after 50 ms of
interrupts, and five of them take turns at the same addresses. After each, all pages must
be back.

**Checked:** all pass on the four machines, with the desktop and without, and the
desktop goes on. QEMU does not emulate the check for a stack pointer that is not
aligned, so that one counts only on a real CPU. Mistakes put in on purpose were found:
`pstate` not cleaned, TLB not flushed, vector registers not cleared, a register lost,
any `svc` accepted.

**Does the approach hold?** Yes. Entering, leaving and waiting work as on x86, with the
same functions, and the scheduler needed no change of its logic.

## Part 4 — Many programs (done)

| What differs | x86 | ARM |
|---|---|---|
| Vector registers of programs | `x86_64/fpu.rs` | `aarch64/fpu.rs`: 32 registers, `FPCR`, `FPSR` |
| Thread pointer: `set_segment_bases`, `thread_base` | `proc/user_mode.rs` | `aarch64/user_mode.rs` |
| Stack of a signal handler; signal for an error | `x86_64/signal_frame.rs` | `aarch64/signal_frame.rs` |
| Switching off | `x86_64/power.rs` | `psci.rs` |
| Network card | `net/card.rs` | `net/no_card.rs` |
| Programs in the kernel | `proc/programs.rs` | `proc/programs_arm.rs`: none |

- Shared code names no registers any more: a system call has `call_number()` and
  `arg(n)`.
- **The timer takes the CPU away from a program** after two ticks. The interrupt
  controller is told first, then `scheduler::preempt` switches.
- `TPIDR_EL0` is read each time a program stops, and at `fork` and `clone`: programs
  change it without a system call.
- `code_written` is called wherever a program is loaded.
- System calls run with interrupts masked, as on x86.
- **An error of the kernel on a program's memory** ends the program, for example when it
  asks to read into memory that it can't write.
- Setting a handler for a signal fails with "no such call"; ignoring one works.
- Programs on this machine can talk to each other over the network; there is no card.
- Switching off asks programs to end first, as on x86.

Found on the way, in shared code: a program that waits for a message (`msgrcv_wait`) was
given it at its address, but in the kernel's address space; the order of a message's
fields was up to the compiler; and programs with a part that has nothing in the file,
which the ARM compiler makes of `.bss`, were refused.

**Checked:** 33 test programs on the four machines, in QEMU with the desktop and without.
Four that never give up the CPU run at the same time, each with its own values in all
vector registers, `FPCR` and `TPIDR_EL0`; one that never ends is ended from outside.
Also: files, pipes, sleeping, threads, `fork`, `exec` of ELF files, signals and messages.
A C program with floating point runs from a disk. The x86 suites pass. Mistakes put in on
purpose were found, but for one: without invalidating the instruction cache all tests
still pass on this Mac.

## Part 5 — Memory on demand, and fork (done)

- **A page fault** leads to `give_page` in `aarch64/user_mode.rs`. By the reason in
  `ESR_EL1` it calls `vm::fault_in` (nothing is there yet) or `try_resolve_cow_fault`
  (a write was refused). Then the instruction is tried again. This holds for programs,
  and for the kernel when it uses their memory. If neither helps, the program ends.
- **"Written" pages:** the first write to a page of a shared file is a fault, too. So
  the kernel knows what to write back.
- **New program code:** `code_written` is called for every executable page that is
  mapped, copied after `fork`, or made executable by `mprotect`.
- **No memory left:** the biggest program ends with 137, as on x86.

Found on the way, in shared code: system calls used memory that the program had closed
with `mprotect`. Now they fail with "bad address"; `vmtest` checks it on x86.

**Checked:** 45 test programs on the four machines. New are `mmap`, `brk`, 1 MB of
stack, `mprotect`, code that a program writes itself, `fork` with both sides writing,
60 children at a time, and files in memory. The three with files need an ext2 disk and
are left out without one; `/arm-test-file` stays there, to be looked at from outside. The
x86 suites pass.

Mistakes put in on purpose were found, but for two: without `code_written` for mapped
or copied pages all tests still pass on this Mac. Without it in `mprotect`, `new_code`
fails there, and only there: the emulated CPUs don't notice.

**Not enforced, as on x86:** `mprotect` with only `PROT_READ` leaves private memory
writable.

## Part 6 — Tests and VMware (done)

`make test-arm` builds the test kernel, boots it on the first three machines below at
the same time, and ends with an error if anything is wrong. It takes about 30 seconds.
`GUI=0` tests the kernel without the desktop.

| What | Where |
|---|---|
| 9 C programs without a library, for `svc #1` | `userspace/arm-tests/` |
| Building them into the kernel, only with `PROGRAM_TESTS=1` | `kernel/build.rs` |
| Starting the machines, reading the serial port, looking at the disks | `tools/test-arm.py` |

- The image is `oxide_os-aarch64-tests.iso`, so that it never replaces the normal one.
- The kernel runs the 45 programs of part 5, each C program alone, and then all C
  programs at the same time: 55 tests. After each, all pages must be back.
- The script also checks that no program is missing, that `/arm-test-file` has the right
  contents, and that `e2fsck` finds nothing. What the kernel said is in `test-arm-logs/`.
- To add a test, put a C file with a new name into `userspace/arm-tests/`; it passes if
  `main` returns 0. `oxide.h` has what it needs.
- **VMware Fusion** has no serial port that we can use, so it is not part of the command.
  Start a copy of the VM with the same image: the outcome is a notification after about
  15 seconds.

Found by these programs, in shared code, so x86 had the same mistakes:

- **Bad addresses stopped the whole system on x86.** 13 of OxideOS's own calls, such as
  `connect`, `readv`, `poll` and `uname`, used an address without looking at it. They
  fail with "bad address" now. `bad_pointers` tries all calls. Should a check be missing
  again, that ends only the program, as on ARM.
- **Shared memory (`shmget`) was freed when a program that used it ended,** while others
  went on using it. The programs' page tables now hold the pages, too. It also
  stays shared in the children of children, and `shmdt` really takes it away.
- **A killed child's memory was lost** if the parent asked for its end soon enough.

`vmtest` checks the first two on x86.

**Checked:** all 55 pass on the four machines, in QEMU without the desktop, too. The x86
suites pass. Nine mistakes put in on purpose were each found: shared memory not held, an
address not checked, a killed child's memory not freed, no copy-on-write, a vector register
lost, a panic, an endless loop, a missing program, and a file not written back.

## Test machines

| Machine | What it finds | Name in `make test-arm` |
|---|---|---|
| QEMU, `-cpu cortex-a72` | Mistakes in general; the oldest CPU we support | `a72` |
| QEMU, `-cpu cortex-a76` | Trouble with `PAN` | `a76` |
| QEMU, `-accel hvf -cpu host -M virt,gic-version=3` | Missing cache and TLB maintenance, at full speed | `mac`, only on such a Mac |
| VMware Fusion | The goal itself | By hand |

`-accel hvf` runs on the Mac's own CPU. It needs `gic-version=3`; QEMU refuses 2.
An emulated CPU does not imitate caches, so **the first two alone can pass with
code that fails on the Mac**.

## Traps

| Trap | What it looks like | Answer |
|---|---|---|
| `PAN`: newer CPUs stop the kernel from touching programs' memory | Works on the Cortex-A72, fails on the Mac at the first system call with a pointer | Done in part 1 |
| No cache maintenance after loading code | Random illegal instructions, only on real CPUs | Done in parts 4 and 5 |
| `AF` not set in an entry | Endless faults on a page that is there | Done in part 2 |
| An exception inside an exception overwrites `ELR` and `SPSR` | Returns to a wrong place, seldom | Done in part 1 |
| No barrier after changing a page table | Seldom, only on real CPUs | Done in part 2: `page_table::flush` and `installed` |
| Kernel stack overflow | Silence: the exception needs the same stack | Done in part 1 |

## Size and order

| Part | Size | Can break x86 |
|---|---|---|
| 1 Ground work (done) | Small | No |
| 2 Memory (done) | Large | **Yes** |
| 3 One program (done) | Medium | A little (`TaskContext`) |
| 4 Many programs (done) | Large | **Yes** |
| 5 On demand, fork (done) | Medium | A little |
| 6 Tests, VMware (done) | Small | A little |

The order is fixed. Each part leaves both systems working and is a commit of its
own. After part 3 we know whether the approach holds; that is the point to stop and
look again.

## What later steps need, so that nothing here is in the way

- **Shell and our programs:** `oxide-rt` for ARM with `svc #1`, a linker script, an
  ARM build of `userspace/`, and random numbers without `rdrand`.
- **Linux programs:** ARM has its own call numbers and lacks the older calls (`open`,
  `fork`, `pipe`…). Translate them to the x86 numbers on entry, so that the shared
  code stays as it is. Different, too: the order of `clone`'s arguments, `struct
  stat`, `epoll_event`, some `open` flags, and the frame of a signal handler.
