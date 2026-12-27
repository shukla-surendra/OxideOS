# 06 — Plan: running a first program on ARM

Status: **parts 1 to 3 are done**, the rest is a plan (B2, B4 and B5 in [docs/plan.md](../plan.md)).

**Goal:** programs run in VMware Fusion on an Apple Silicon Mac, each with memory
of its own, several at a time, with working system calls. x86 keeps working.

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
- `fs`, `proc`, `ipc` and `sys` are compiled for x86 only. `stubs.rs` stands
  in for them; its `spawn` always fails.
- Test programs run, one at a time. Files with programs can't be started yet.
- Exceptions save all registers and can return. One of the kernel that it does not
  expect stops the CPU, after writing out the registers.
- Little of the shared code names x86 directly. Lines with `asm!` / with x86 registers:

| File | `asm!` | Registers |
|---|---|---|
| `proc/user_mode.rs` | 7 | 2, and the entry code |
| `proc/signals.rs` | 3 | 35 |
| `proc/scheduler.rs` | 1 | 16 |
| `sys/syscall_handler.rs` | 3 | 22, and the entry code |
| `sys/syscall.rs` | 7 | 5 |
| `sys/linux.rs`, `process.rs`, `files.rs` | 0 | 15 |
| `proc/fpu.rs` | 2 | 0 |

`fs`, `ipc`, `proc/vm.rs` and `proc/mmap.rs` have none, but `vm.rs` relies on how x86
page tables behave (see part 5).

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
- Until part 4, `stubs.rs` answers four calls (write, yield, get the number of the
  process, exit), and nothing stops a program that never makes one.
- System calls run with interrupts masked. Part 4 must decide where to allow them.

`make KARCH=aarch64 PROGRAM_TESTS=1 run-aarch64-native` runs 20 small programs once the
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

## Part 4 — Many programs

- Compile `fs`, `proc`, `ipc` and `sys` for ARM and remove their stand-ins from
  `stubs.rs`. This is the largest part: they depend on each other, so they have to
  come together. The network code comes along without a card.
- Leave `gui/` (windows of programs), `installer` and the network cards on x86.
- `elf_loader.rs` accepts ARM programs (machine 183) on ARM. The addresses that
  programs are given now fit ARM, too.
- The timer interrupt takes the CPU away from a program: tell the interrupt
  controller first, then switch. In the other order there is never another tick.
- Save per program: the 32 vector registers with `FPCR` and `FPSR` (528 bytes, not
  512), and `TPIDR_EL0`. Programs change `TPIDR_EL0` without a system call, so it is
  read each time a program stops.
- `signals.rs`: enough to compile and to end programs. Handlers can wait.

**Done when** two programs that never give up the CPU both make progress, with
different values in their vector registers and `TPIDR_EL0`, which never mix.

## Part 5 — Memory on demand, and fork

- A page fault leads to `vm::fault_in` or `try_resolve_cow_fault`, by the reason in
  `ESR_EL1`. Faults of the kernel on a program's memory count as well.
- **"Written" pages** are ready (part 2): the first write to a shared page is a fault,
  and `try_resolve_cow_fault` lets it go on.
- **New program code:** after the kernel has written instructions to memory, it must
  call `page_table::code_written`, which is there for ARM. x86 needs nothing. Places: program loading, `fault_in` and `mprotect` for executable pages.

**Done when** the test program passes: `mmap`, `brk`, fork with both sides writing,
a shared file mapping that reaches the disk, 60 processes that fork and wait.

## Part 6 — Tests and VMware

- `userspace/arm-tests/`: small C programs without a library, built with
  `aarch64-linux-musl-gcc`, which is installed here.
- `make test-arm`: boots the test kernel and reads the serial port, on the
  machines below. Aim for under a minute, all at the same time.
- Then the same image in VMware Fusion, by hand or with `vmrun`, on a copy of the VM.
- x86: all existing suites.
- Update this file, the status table in `README.md` and `docs/plan.md`.

## Test machines

| Machine | What it finds | Checked with part 1 |
|---|---|---|
| QEMU, `-cpu cortex-a72` | Mistakes in general; the oldest CPU we support | Starts to the desktop |
| QEMU, `-cpu cortex-a76` | Trouble with `PAN` | Starts to the desktop |
| QEMU, `-accel hvf -cpu host -M virt,gic-version=3` | Missing cache and TLB maintenance, at full speed | Starts to the desktop |
| VMware Fusion | The goal itself | Starts to the desktop |

`-accel hvf` runs on the Mac's own CPU. It needs `gic-version=3`; QEMU refuses 2.
An emulated CPU does not imitate caches, so **the first two alone can pass with
code that fails on the Mac**.

## Traps

| Trap | What it looks like | Answer |
|---|---|---|
| `PAN`: newer CPUs stop the kernel from touching programs' memory | Works on the Cortex-A72, fails on the Mac at the first system call with a pointer | Done in part 1 |
| No cache maintenance after loading code | Random illegal instructions, only on real CPUs | Part 5 |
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
| 4 Many programs | Large | **Yes** |
| 5 On demand, fork | Medium | A little |
| 6 Tests, VMware | Small | No |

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
