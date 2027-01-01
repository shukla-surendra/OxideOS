# Chromium

The Chromium that Alpine Linux ships runs on OxideOS as it is (tested: 159.0.8154.58), on
x86-64 and on ARM. From a terminal window of the desktop:

```
pkg install chromium
chromium https://en.wikipedia.org
```

`chromium` stands for the package of that name, icons and five packages with fonts. Its icon
is then in the dock. It is a download of about 400 MB and takes 1 GB on the disk, so a 2 GB
disk has no room for much else. Give the machine 2 GB of memory:
five tabs, one with a video, fit in that. It starts with 1 GB, too.

**Did you install it before 1 January 2027?** Run `pkg install chromium` once more: it
writes the settings below, without which Chromium does not start.

![Chromium on OxideOS](screenshots/chromium.png)

## What works

Tabs, typing addresses, scrolling, https, pictures and video, tried with Wikipedia, YouTube,
GitHub and a few other sites. Not tried: sound, long videos, downloads, signing in. On an Apple Silicon Mac (QEMU, ARM) a
page is there within 15 seconds of the start; emulated x86-64 takes about a minute.

## What does not

- **YouTube stops** after about 40 seconds if the time zone in Settings is wrong, [as in Firefox](firefox.md#what-does-not).
  With the right one it was tried in Firefox only.
- Its very first start once left a page half loaded. It was fine after starting it again.
- **Its sandbox is off.** It needs seccomp and namespaces, which OxideOS doesn't have.
  Chromium says so in a bar above the page. A page that breaks out of it can do anything that
  you may do: don't use it for anything that matters.
- No graphics card: everything is drawn by the processor.
- Its log complains about D-Bus, IPv6 and `oom_score_adj`, and goes on without them.

## Settings

`pkg` writes `/etc/chromium/oxideos.conf`, which Chromium's start script reads:

- `--no-sandbox --disable-gpu --no-first-run`
- `TMPDIR` in the home directory: Chromium makes symbolic links among its temporary files,
  and `/tmp` had none when it was in memory

## What it needed

- **Memory that stays read-only.** Chromium sets its settings to read-only, then lets a system
  call try to write there, and stops if that works ([memory.md](memory.md)).
- **Shared memory opened again for reading only**, through `/proc/self/fd/N`, must say that it
  can't be written.
- **The number of threads**, which it reads from the links of `/proc/self/task`.
- **Starting without reading the whole program.** Each of its processes read all 275 MB into
  memory, and YouTube, which starts several, stopped the system ([memory.md](memory.md)).
- `mincore`, which says what pages are in memory.

`vmtest` and `tools/test-pkg.py` test these without Chromium.
