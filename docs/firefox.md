# Firefox

The Firefox that Alpine Linux ships runs on OxideOS as it is (tested:
`firefox-esr` 153.9.0, x86-64 only). From a terminal window:

```
pkg install firefox
firefox https://en.wikipedia.org
```

`firefox` stands for the packages `firefox-esr`, `adwaita-icon-theme` and
`font-cantarell`; `pkg remove firefox` removes them again.

It is a download of about 160 MB. The default machine (2 GB of memory, 2 GB root
disk) is enough. Packages with fonts for other scripts are separate: without them
Chinese or Arabic text shows as boxes.

![Firefox on OxideOS, showing Wikipedia](screenshots/firefox.png)

## What works

Tabs, typing, links, scrolling, maximising, JavaScript, WebAssembly, https and
pictures, tried with Wikipedia, Hacker News and YouTube.

## What does not

- **Speed.** All of it runs on one processor core. Emulated on another kind of
  processor, the first page takes about 40 seconds, and a YouTube video shows single
  pictures until the site gives up. It has not been measured on a real x86-64
  machine.
- **Sound**: there is none.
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
