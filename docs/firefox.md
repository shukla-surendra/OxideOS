# Firefox

The Firefox that Alpine Linux ships runs on OxideOS as it is (tested:
`firefox-esr` 153.9.0), on x86-64 and on ARM. From a terminal window:

```
pkg install firefox
firefox https://en.wikipedia.org
```

`firefox` stands for the packages `firefox-esr`, `adwaita-icon-theme` and
`font-cantarell`; `pkg remove firefox` removes them again.

It is a download of about 160 MB. The default machine (2 GB of memory, 2 GB root
disk) is enough. Packages with fonts for other scripts are separate: without them
Chinese or Arabic text shows as boxes.

On an Apple Silicon Mac, use the ARM build in VMware Fusion, where it runs at the
full speed of the processor:

```
make vmware
open oxide_os.vmwarevm
```

Then type the two commands above in the terminal window of the desktop. `make vmware`
again puts a new build in the machine and keeps its disk, with Firefox on it. It needs
a 2 GB disk: a machine made when the disk was smaller must be made anew (move the old
folder away first).

![Firefox on OxideOS, showing Wikipedia](screenshots/firefox.png)

## What works

Tabs, typing, links, scrolling, maximising, JavaScript, WebAssembly, https and
pictures, tried with Wikipedia, Hacker News and YouTube.

## What does not

- **Speed.** All of it runs on one processor core. On an Apple Silicon Mac the window
  is there after about 15 seconds, a page a few seconds later, and YouTube plays.
  Emulated on another kind of processor, the first page takes about 40 seconds, and a
  video shows single pictures until the site gives up. It has not been measured on a
  real x86-64 machine.
- **Sound**: there is none. Firefox logs an error about it when a video starts.
- **Firefox's sandbox is off.** It needs seccomp and namespaces, which OxideOS
  doesn't have, and every program runs as the superuser. A page that breaks out of
  Firefox can do anything to the system: don't use it for anything that matters.
- **HTTP/3**, IPv6 and D-Bus are missing; Firefox does without.

## What it needed

| | |
|---|---|
| Memory that is only reserved, or filled when touched | [memory.md](memory.md) |
| 300 and more threads | `MAX_TASKS`, [scheduler.md](scheduler.md) |
| GS base per thread | WebAssembly code addresses its memory through it (`arch_prctl`) |
| Internet sockets that are ordinary descriptors | `dup`, `fcntl`, `epoll`, waiting `connect` |
| The name server | `/etc/resolv.conf`, a link to `/proc/net/pnp`, which has what DHCP said |
| Smaller calls | `statx`, `waitid`, `prctl`, `mremap`, `msync`, `madvise`: `sys/process.rs`, `proc/vm.rs` |

`vmtest` tests these without Firefox.
