# Firefox

The Firefox that Alpine Linux ships runs on OxideOS as it is (tested:
`firefox-esr` 153.9.0), on x86-64 and on ARM. From a terminal window:

```
pkg install firefox
firefox https://en.wikipedia.org
```

`firefox` stands for the packages `firefox-esr`, `adwaita-icon-theme` and five with
fonts; `pkg remove firefox` removes them again. When it is installed, its icon is in the
dock and among all programs. If you installed it before there were icons, sound and more
fonts, run `pkg install firefox` once more: it adds what is missing.

It is a download of about 190 MB. The default machine (2 GB of memory, 2 GB root
disk) is enough.

The fonts that come with it have Latin, Greek, Cyrillic, Devanagari (Hindi), symbols and
emoji. For Chinese, Japanese, Korean, Arabic, Hebrew, Thai and the other scripts of India
there are more, about 130 MB:

```
pkg install fonts
```

On an Apple Silicon Mac, use the ARM build in VMware Fusion, where it runs at the
full speed of the processor:

```
make vm-arm
open oxide_os.vmwarevm
```

Then type the two commands above in the terminal window of the desktop. `make vm-arm`
again puts a new build in the machine and keeps its disk, with Firefox on it. It needs
a 2 GB disk: a machine made when the disk was smaller must be made anew (move the old
folder away first).

![Firefox on OxideOS, playing a film on YouTube](screenshots/firefox.png)

The machine has a screen of 2560x1600, on which the desktop and Firefox draw everything
twice as large. VMware Fusion shows it one to one on a Retina display, so it is sharp.
For another size, for example on a display that is not Retina, say so:
`make vm-arm RESOLUTION=1280x800`.

## What works

Tabs, typing, links, scrolling, maximising, JavaScript, WebAssembly, https and
pictures, tried with Wikipedia, Hacker News and YouTube.

**Sound**, through ALSA (`alsa-lib` comes with Firefox). How loud it is, is set behind the
signs at the right of the bar, or in Settings > Sound.

## What does not

- **Speed.** These times are from before OxideOS used several processor cores. On an Apple Silicon Mac the window
  is there after about 15 seconds, a page a few seconds later, and YouTube plays.
  Emulated on another kind of processor, the first page takes about 40 seconds, and a
  video shows single pictures until the site gives up. It has not been measured on a
  real x86-64 machine.
- **YouTube stops after 40 to 50 seconds if the time zone is wrong** ("Something went wrong").
  Its server compares the browser's time zone with where the connection comes from, or so it
  seems, and takes a browser with another one for a robot. Choose yours in Settings > Date &
  time > Time zone; the first start asks for it, too. Measured on 1 January 2027, nobody
  signed in, each time with a new Firefox: with UTC 4 of 4 stopped, with the right zone
  0 of 8 in 100 seconds each, and a film of ten minutes played to its end. Until then OxideOS told every program UTC, whatever Settings said.
  The same Firefox on Alpine Linux stops just so while its zone is UTC.
- **Firefox's sandbox is off.** It needs seccomp and namespaces, which OxideOS
  doesn't have, and every program that you start may do everything. A page that breaks out of
  Firefox can do anything to the system: don't use it for anything that matters.
- **IPv6** and D-Bus are missing; Firefox does without.

## What it needed

| | |
|---|---|
| Memory that is only reserved, or filled when touched | [memory.md](memory.md) |
| 300 and more threads | `MAX_TASKS`, [scheduler.md](scheduler.md) |
| GS base per thread | WebAssembly code addresses its memory through it (`arch_prctl`) |
| Internet sockets that are ordinary descriptors | `dup`, `fcntl`, `epoll`, waiting `connect` |
| The name server | `/etc/resolv.conf`, a link to `/proc/net/pnp`, which has what DHCP said |
| A sound card | `drivers/sound/` (Intel HD Audio, mixing) and `ipc/pcm.rs` (ALSA's `/dev/snd`) |
| Smaller calls | `statx`, `waitid`, `prctl`, `mremap`, `msync`, `madvise`: `sys/process.rs`, `proc/vm.rs` |

`vmtest` tests these without Firefox.
