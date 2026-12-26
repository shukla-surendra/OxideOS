# Programs that talk to each other

Linux programs can use Unix sockets, `epoll`, `eventfd`, `timerfd`, `poll`,
`select` and `memfd` (x86-64 only). [Wayland](wayland.md) and the processes of a browser are
built on these. `ipctest` exercises all of it, and is part of the smoke test.

| Where | What |
|---|---|
| `ipc/kobj.rs` | The objects: sockets, counters, timers, epoll sets, files in memory. Never waits. |
| `sys/linux.rs` | The system calls: the program's memory, flags, error numbers, waiting. |
| `ipc/pipe.rs` | Pipes: 256 of them, 64 KB each. |

## Descriptors

A process has 128. A slot holds what belongs to the descriptor (close-on-exec)
and points to the open file, which `dup`, `fork` and sockets share together with
its position and `O_NONBLOCK`. When a Linux program calls `exec`, only
close-on-exec descriptors are closed; when a native one does, all from 3 up are.

Internet sockets are numbered from 200, outside the table. They can be polled,
but not duplicated or sent to another process, and they never wait.

## Waiting

A call that has to wait parks its task (`TaskState::Event`) and is made again
from the start when any pipe or object changes. All waiting tasks look again
each time: there are at most 64, and nobody keeps track of who waits for what.
The terminal and internet sockets announce nothing, so whoever waits for them
looks once a tick.

Two rules follow. A call changes nothing before it is certain to finish; the
exception is a long write to a stream, which notes in `Task::resume` how much is
sent. And nothing on the kernel heap may be held while parking, since that never
returns to free it.

## Shared memory

`mmap` with `MAP_SHARED` works for memfd files and for anonymous memory. Such
pages carry a bit of their own in the page table, so that `fork` shares them for
good instead of copying on the first write, and futexes in them are known by
physical address, equal in every process.

`shm_open` gives such a file a name in `/dev/shm`. All who open it share one
position for `read` and `write`; programs map these files instead.

## Not done

- `signalfd`, and the signal masks of `ppoll`, `pselect` and `epoll_pwait`
- sending on a closed socket gives `EPIPE`, but not the signal `SIGPIPE`
- a file mapped before it grew does not show the new pages: map it again
- sockets sent through each other in a circle are never freed
- `mremap`, and writable shared mappings of files on disk
- timers are looked at every 10 ms
