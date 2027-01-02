# Scheduler — Design Notes

For the process-lifecycle walkthrough, see
[study/05_processes.md](study/05_processes.md). This doc covers the *why*
behind the choices, grounded in `kernel/src/kernel/proc/scheduler.rs`.

## Fixed array of 1000 tasks, not a dynamic list

`MAX_TASKS = 1000`: the task table is a fixed-size array, not a heap-allocated
list. Creating one more process or thread simply fails rather than growing the
table. Firefox with a few tabs has over 300 threads.

- Only slots that were ever used are looked at (`slots()`).
- Whether a wait is over is checked for all tasks once per timer tick, when the time of one has
  come, or when a process ended (`wake_due`, `look_at`). At every other switch only the task that ran last is
  checked: with hundreds of threads, looking at all of them each time took a
  quarter of the processor.
- A call that waits for descriptors (`poll`, `select`, `epoll_wait`) notes which (`Interest`), and only
  a change to one of them wakes it. Other waits are still woken by every change, and look again.
- The timer interrupt comes at the beginning of a tick, on each core a little later than on the
  one before. In between it comes when a wait is over, see [Exact waits](#exact-waits).
- The clock is finer than the ticks. On ARM programs read it without a system call, from a
  page that every program gets (`proc/vdso.rs`).
- A fixed array means the scheduler's hot path (find the next `Ready` task)
  never allocates and never needs a lock around a resizable structure.
- The cost is an arbitrary ceiling on concurrent processes and threads. Raising it
  is a one-line constant change today (no design barrier), but doing it
  "properly" (a growable table) would mean deciding how task-table growth
  interacts with code that currently assumes a fixed array size end to end
  (FD-table-per-task sizing, the round-robin index wraparound, etc.) —
  that audit hasn't been done, so the constant has stayed conservative.

## Strict round-robin, no priority

The next task is simply "the next `Ready` slot after the current one,
wrapping around" — no priority levels, no nice values, no fairness
weighting beyond equal time slices (at least 9 ms, then until the next tick: up to 20 ms each).
One exception: a task whose time has come goes first, see below.

- This is the simplest scheduling policy that's still preemptive and fair
  by construction (every runnable task gets an equal share over time). For
  a single-user desktop/dev OS where nothing is fighting for CPU under
  real load, the lack of priority isn't yet a felt limitation.
- A task that waits for input or for another program still has to wait for its turn in
  the ring when it is woken. Only waits for a time, and signals, go before it.

## Exact waits

The clock ticks every 10 ms, which is enough to share the cores. A program that waits for 1 ms
must not wait for ten, so all waits are kept in nanoseconds (`proc/due.rs`): `nanosleep`, `poll`,
`epoll_wait`, futexes, `timerfd`, `setitimer`, `timer_create`, time limits of sockets.

- The kernel knows when the earliest of all is due, and one core's timer comes at that time.
  It wakes every task whose time has come, sends the signals that are due, and sets the
  timer for the next. On ARM64 that is the timer that also makes the ticks. On x86-64 each core has
  one in its local APIC; the ticks of the first come from the old timer chip (PIT), or from the same
  timer if there is none.
- If the first core is in the kernel when its timer comes, another core does the waking.
- A woken task takes an idle core, or the place of a program that computes (`may_hurry`). Such
  tasks together get no more of a core than the others: one that computes for long and sleeps for a
  microsecond would otherwise keep all others out.
- A timer comes at the earliest 50 µs from now, as on Linux, so that one which repeats every few
  nanoseconds can't keep a core busy.
- A program that comes back from a signal handler goes on at once. Before, it went to the
  end of the ring.

How long a wait of 1 ms takes, in QEMU on a Mac, four cores, middle of 300
(`coretest waits` shows all eight ways):

| | before | now |
|---|---|---|
| ARM64, idle | 10.0 ms | 1.3 to 1.5 ms |
| ARM64, all cores busy | 20.0 ms | 1.0 ms |
| x86-64 (emulated), idle | 10.0 ms | 1.3 to 2.0 ms |
| x86-64 (emulated), all cores busy | 20.0 ms | 1.3 to 1.6 ms |

On an idle machine most of the rest is the Mac's: a program of its own that sleeps for 1 ms sleeps
for 1.3 to 1.5 ms. One or two waits in a hundred still take longer than 2 ms; on an idle
emulated machine up to one in seven, where a signal ends the wait. Without an ACPI clock and without the PIT, no timer works at all.

## Context switches: timer IRQ + explicit voluntary yields

Preemption happens on the timer IRQ when a task's slice expires. Tasks also
yield voluntarily on blocking syscalls — `sleep`, `waitpid`, `msgrcv` — by
setting their own state to `Sleeping`/`Waiting`/`WaitingForMsg` and calling
into the scheduler rather than spinning.

- Voluntary yield on blocking calls matters because otherwise a task
  blocked on `waitpid` would burn its entire timeslice doing nothing until
  the *next* timer tick gave another task a turn — explicit yield hands
  the CPU over immediately instead of wasting up to 20 ms per blocking
  call.

## Several cores

Programs and threads run on up to 16 processor cores at the same time. Most of the
kernel does not: whoever enters it takes one lock (`kernel/smp.rs`), and waits if
another core has it. So that part can go on as if there was one core. What programs ask for
most often goes without it: see [Locks for a part](#locks-for-a-part).

Cores that wait for the lock don't queue: when it is free, any of them may take it, and one
that just comes lets the others go first for a moment. With a queue, a virtual machine on a
busy host nearly stood still: the core whose turn it was often was not running just then, and
nobody else could go on.

- **What each core has for itself** is in `smp::Core`: the running task, its time
  slice, the stack for system calls. `GS` (x86-64) or `TPIDR_EL1` (ARM64) points to it.
- **There is one list of tasks.** A core that has nothing to do takes the next one that
  is ready. If there is more to do and a core sleeps, it gets an interrupt.
- **Memory that is taken away.** A core remembers page table entries. Before one is
  changed that another core may be using (`munmap`, `mprotect`, `fork`, a copy at the first
  write), `smp::step_out` makes that core leave the page table and wait for the lock.
- **Programs that end** (`kill`, `exec`, `exit_group`) are taken off the other cores by
  `smp::evict` before their memory is freed.
- **What a program passes** to a system call can be changed by its other threads while the
  kernel looks at it. So paths and names are copied first (`smp::keep`).
- **Pictures are copied without the lock** (`smp::aside`): from a program into its window, from
  there to the desktop's picture, and on to the screen; the wallpaper and the frosted glass,
  too. What is copied is held before, so that it stays even if its window or its program goes
  meanwhile. A window's picture is counted (`Canvas` in `gui_proc.rs`), and of a
  program's memory the frames are held and read directly, not through its page table.
- **The first core** also has the devices, the clock, and the console or the desktop.
  It is told of processes that end elsewhere, and their number is not used again before.

### Locks for a part

Three parts of the kernel have a lock of their own (`smp::Part`):

| Part | What belongs to it | What needs only this one |
|---|---|---|
| `MEMORY` | Regions and page tables of programs | The first touch of new memory; a page's own copy after a fork, in a program with one thread |
| `FILES` | Descriptors, the file system, its caches, the disks | `read` and `pread64` of a file on the disk |
| `NETWORK` | Internet sockets, the network stack, the card | `sendto`, `recvfrom`, `read` and `write` on a socket; the desktop's and the console's regular look at the card |

- **With the kernel's lock** everything works as before. The first time that code touches
  something of a part, it takes that lock, too (`need`), and both are given back together. So none
  can be forgotten: the tables of a program are in a wrapper (`smp::Of`) that does this, and
  the rest is reached through one function for each (`ext2()`, `cache()`, `net()`).
- **Without it**, `smp::quick` tries the short way first. That holds one part at a time and
  never waits for the kernel's lock. If anything is unusual (a page that is not there yet, a signal,
  a call that has to wait, little memory left, a container's memory), it has done nothing yet,
  and the call goes the old way.
- **Nobody waits in a circle.** Who has the kernel's lock may wait for a part. Who has a part only
  waits for the allocator's lock (`smp::Leaf`), the innermost one, and if another core wants it
  to step out, it gives up.
- **Bytes of a file are copied with no lock at all.** `ext2::gather` holds the cache's pages
  meanwhile. If the cache needs such a place for something else, it takes a new page for that.
- **A socket** could be closed by another thread between looking up the descriptor and sending.
  Who closes one makes the program's other threads step out first.

`coretest kernel` measures it. In QEMU on a Mac, ARM64, four cores, rounds a second:

| | One program | Four, before | Four, now |
|---|---|---|---|
| New memory, touched and given back | 6,100–6,400 | 6,000–7,200 | 9,900–11,000 |
| Reading 64 KB from a file, 16 times | 23,500 | 22,000 | 62,600–67,700 |
| 16 packets to itself | 41,500 (34,700 before) | 27,800 | 36,400 |

When three programs do one of these each at the same time, they got 87% of one program's work done
together, and now 242%. On x86-64, emulated, it was 101% and is 245%. Programs that all use the network still wait for each other.

The limits of this: all other calls still take the kernel's lock: opening and writing files, `mmap` and
`munmap`, pipes, sockets between programs, `poll`, `readv`, `sendmsg`. Text, shadows
and icons are still drawn with it, which matters when all of the desktop is drawn again:
while a window is moved, or a menu opens.

### Measured

`waylandtest film` shows a large window with a new picture as often as the desktop takes one, and
counts the system calls of another process meanwhile. In QEMU on a Mac, with a screen
of 2560x1600, that one got 15% fewer done than alone while pictures were copied with the lock,
and gets 5 to 6% fewer now. It was held up for more than 0.2 ms 430 times in 4 seconds, now 50 times.

`coretest` checks all this (`coretest parts` only the locks for a part: every byte that is read or sent,
while other threads close, unmap, fork and overwrite), and `coretest speed` whether several busy programs take as long
as one. In QEMU, a program took 780 ms alone, and four of them 1100 ms on four cores.

## Threads

A thread is a task of its own (registers, TLS pointer, FPU state, signal mask,
kernel id) that shares everything else with the other threads of its process:
page table, open files, working directory, heap and mmap bookkeeping, signal
handlers, output. The shared part lives in the slot of the process's first
thread. `Task::leader` names that slot; `current_proc()` is the running task's
leader, `current_task()` the running task itself, both on this core. Code that touches shared
state must use the first.

| Call | What it does here |
|---|---|
| `clone` | With `CLONE_THREAD`: a thread. Otherwise a new process, as `fork`; `CLONE_VM` alone gets a copy of the memory. |
| `futex` | `WAIT`, `WAKE`, `REQUEUE`, `CMP_REQUEUE` and the `BITSET` forms, with timeouts. Longest-waiting first. `WAKE_OP`, and locks with an owner (`LOCK_PI`, `TRYLOCK_PI`, `UNLOCK_PI`); as threads have no priorities, there is none to inherit. Programs change these values without the kernel, so it changes them only in one step (`swap_user_u32`). |
| `exit` | Ends the calling thread; the last one ends the process. |
| `exit_group` | Ends the process. So do a fault, a fatal signal and `SIGKILL` in any thread. |
| `sched_yield` | Runs the other ready tasks first. |

The first thread may end before the others: its slot stays, as
`TaskState::ThreadDone`, until the process is over. A thread that calls `exec`
moves to the first thread's slot, so the process keeps its id.

When a task blocks before its slice is over, `tick()` runs the next one right
away, for up to a timer tick, before going back to the main loop. Otherwise
threads that hand work to each other would wait for a screen frame every time.

`mmap` with `PROT_NONE` and `mprotect` make pages inaccessible, which is how
thread libraries guard the end of each stack. Read-only memory stays as it is, also
when a system call would fill it ([memory.md](memory.md)).

## Signals

`proc/signals.rs`. A signal is noted in `Task::pending_signals` and
acted on just before that task next runs, so there is one place where handlers
start, whatever sent the signal.

- The registers, FPU state included, are saved on the program's stack in Linux's
  layout, because programs look into it and change it. What comes back through
  `sigreturn` is therefore untrusted and is cleaned before use.
- A signal ends a waiting system call with `EINTR`, or restarts it if the
  handler has `SA_RESTART`.
- A fault (bad address, division by zero, …) becomes a signal if the program
  handles it; otherwise it ends the program.
- `exec` resets handlers; `fork` copies them.

- `SIGSTOP`, `Ctrl+Z` and the like stop a whole process (`stopped_by`): none of its threads
  runs until `SIGCONT`. The parent is told, and `waitpid` with `WUNTRACED` and `WCONTINUED` sees it.
- The shell says which process group is in front (`TIOCSPGRP`). `Ctrl+C` and `Ctrl+Z` go to
  that one, and a group in the background that reads from the terminal is stopped (`SIGTTIN`).
- Writing to a pipe or connection that nobody reads gives `SIGPIPE`.
