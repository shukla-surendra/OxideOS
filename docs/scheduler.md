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

## Single-core only — no per-CPU state

There's exactly one `CURRENT_TASK_IDX` global and no per-CPU scheduler
state of any kind. This isn't an optimization left on the table; it's a
direct consequence of the PIC-based interrupt model (see
[interrupts.md](interrupts.md)) — APIC is the prerequisite for routing
interrupts to multiple cores at all, and SMP (Phase 17) is scoped as its
own phase precisely because moving the scheduler to per-CPU run queues
and locking the shared task table properly is a substantial change, not
an incremental one on top of today's single global index.

## Threads

A thread is a task of its own (registers, TLS pointer, FPU state, signal mask,
kernel id) that shares everything else with the other threads of its process:
page table, open files, working directory, heap and mmap bookkeeping, signal
handlers, output. The shared part lives in the slot of the process's first
thread. `Task::leader` names that slot; `CURRENT_PROC_IDX` is the running task's
leader, `CURRENT_TASK_IDX` the running task itself. Code that touches shared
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
thread libraries guard the end of each stack. Other protection changes are
accepted and ignored.

Not done: running threads on more than one processor core.

## Signals

`proc/signals.rs` (x86-64 only). A signal is noted in `Task::pending_signals` and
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

Not done: stopping and continuing (`Ctrl+Z`, `SIGSTOP`), and `SIGPIPE`.
