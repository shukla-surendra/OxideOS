# Chromium

The Chromium that Alpine Linux ships runs on OxideOS as it is (tested: 159.0.8154.58), on
x86-64 and on ARM. From a terminal window of the desktop:

```
pkg install chromium
chromium https://en.wikipedia.org
```

`chromium` stands for the package of that name, icons and five packages with fonts. Its icon
is then in the dock. It is a download of about 400 MB and takes 1 GB on the disk, so a 2 GB
disk has no room for much else. The machine needs 2 GB of
memory; with 1 GB it stops at the start.

**Did you install it before 1 January 2027?** Run `pkg install chromium` once more: it
writes the settings below, without which Chromium does not start.

![Chromium on OxideOS](screenshots/chromium.png)

## What works

Tabs, typing addresses, scrolling, https and pictures, tried with Wikipedia and a few other
sites. Not tried: sound, video, downloads, signing in. On an Apple Silicon Mac (QEMU, ARM) a
page is there within 15 seconds of the start; emulated x86-64 takes about a minute.

## What does not

- **Its sandbox is off.** It needs seccomp and namespaces, which OxideOS doesn't have.
  Chromium says so in a bar above the page. A page that breaks out of it can do anything that
  you may do: don't use it for anything that matters.
- No graphics card: everything is drawn by the processor.
- Its log complains about D-Bus, IPv6 and `oom_score_adj`, and goes on without them.

## Settings

`pkg` writes `/etc/chromium/oxideos.conf`, which Chromium's start script reads:

- `--no-sandbox --disable-gpu --no-first-run`
- `TMPDIR` in the home directory: Chromium makes symbolic links among its temporary files,
  and `/tmp`, which is in memory, has none

## What it needed

- **Memory that stays read-only.** Chromium sets its settings to read-only, then lets a system
  call try to write there, and stops if that works ([memory.md](memory.md)).
- **Shared memory opened again for reading only**, through `/proc/self/fd/N`, must say that it
  can't be written.
- **The number of threads**, which it reads from the links of `/proc/self/task`.
- `mincore`, which says what pages are in memory.

`vmtest` tests these without Chromium.
