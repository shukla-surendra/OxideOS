# Scheduler — Design Notes

For the process-lifecycle walkthrough, see
[study/05_processes.md](study/05_processes.md). This doc covers the *why*
behind the choices, grounded in `kernel/src/kernel/proc/scheduler.rs`.

## Fixed array of 1000 tasks, not a dynamic list

`MAX_TASKS = 1000`: the task table is a fixed-size array, not a heap-allocated
list. Creating one more process or thread simply fails rather than growing the
table. Firefox with a few tabs has over 300 threads.

- Only slots that were ever used are looked at (`slots()`).
- Whether a wait is over is checked for all tasks once per timer tick, or when a
  process ended (`look_at`). At every other switch only the task that ran last is
  checked: with hundreds of threads, looking at all of them each time took a
  quarter of the processor.
- A call that waits for descriptors (`poll`, `select`, `epoll_wait`) notes which (`Interest`), and only
  a change to one of them wakes it. Other waits are still woken by every change, and look again.
- The timer interrupt comes at the beginning of a tick, on each core a little later than on the
  one before. Waits end with a tick, so one of 10 ms takes 10 to 20 ms (`timer::tick_after`).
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
weighting beyond equal time slices (2 ticks @ 100 Hz = 20 ms each).

- This is the simplest scheduling policy that's still preemptive and fair
  by construction (every runnable task gets an equal share over time). For
  a single-user desktop/dev OS where nothing is fighting for CPU under
  real load, the lack of priority isn't yet a felt limitation.
- It will become one the moment something latency-sensitive (audio,
  input handling under load) needs to preempt a CPU-bound task sooner than
  "wait your turn in the ring" — there's no mechanism for that today.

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

Programs and threads run on up to 16 processor cores at the same time. The
kernel does not: whoever enters it takes one lock (`kernel/smp.rs`), and waits if
another core has it. So the rest of the kernel can go on as if there was one core.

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
- **The first core** also has the devices, the clock, and the console or the desktop.
  It is told of processes that end elsewhere, and their number is not used again before.

The limits of this: programs that are in the kernel most of the time gain little, and
nobody gets into the kernel while the desktop is drawn. Finer locks are the next step.

`coretest` checks all this, and `coretest speed` whether several busy programs take as long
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
| `futex` | `WAIT`, `WAKE`, `REQUEUE`, `CMP_REQUEUE` and the `BITSET` forms, with timeouts. Longest-waiting first. No `WAKE_OP`, no priority inheritance. |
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
