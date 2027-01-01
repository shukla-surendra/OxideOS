# Plan: more programs

Goal: after `pkg install`, a program has its icon in the dock, starts, and does its job,
as Firefox does. VLC comes first, then a small set of tools for a new machine.

The programs come from Alpine Linux, so nothing has to be ported. What is needed is what
OxideOS still lacks, short names in `pkg`, and a test of each program.

## What happens today

The full list, with the commands to install them, is in [software.md](software.md).

Tried on 28 December 2026 in VMware Fusion on ARM. Sizes are downloads, on top of Firefox.

| Program | For | Size | Result |
|---|---|---|---|
| Mousepad | Text | 2 MB | Opens, takes text |
| Geany | Code | | Opens, takes text; icons and menus are there (31 December, QEMU, x86-64) |
| AbiWord | Letters, documents | 7 MB | Opens; pictures on its buttons are missing: try the package `glycin-image-rs` |
| Galculator | Calculator | 0.1 MB | Opens |
| foot | Full terminal | 1 MB | Works, also with nano in it |
| nano | Text, in a terminal | 0.2 MB | Works in foot; not in the desktop's Terminal, which leaves out the codes that move the cursor |
| htop | Running programs | 0.2 MB | Works |
| git | Source code | 5 MB | Starts; `git clone` does not find github.com |
| mpv | Video | 110 MB | Stopped after its first pictures. VLC's fixes may help it; not tried since |
| VLC | Video, music | 150 MB | Works: `pkg install vlc` |
| LibreOffice | Documents, tables, slides | 270 MB | Works: `pkg install libreoffice` |

## Steps

### 1. VLC (done)

`pkg install vlc` brings it, with an icon. MP4 and MP3 play, from the command line and from
its menu; pause, seeking and a large window work. What it took:

- `FUTEX_LOCK_PI` and its relatives, which PulseAudio's library asks for
- `FUTEX_WAKE_OP`, with which Qt wakes its threads
- `rt_sigtimedwait`: VLC waits in it for the signal to end
- the package `qt5-qtwayland`
- two settings, which `pkg` writes to `/.config/vlc/vlcrc`: its first question opens behind
  its window, and it crashes when it makes the window as large as the video
- an optimised kernel: before, every second picture was lost at 2560x1600

Left: `--vout=wl_shm` shows the picture too large on a screen with scale 2. Try mpv again.

### LibreOffice (done, before its turn)

`pkg install libreoffice` brings all of it, with spell checking in English. Writer, Calc and
Impress were tried: Word and Excel files, PDF, a slide show. What it took:

- links for BusyBox's commands: LibreOffice is started by a script that uses `ls` and `sed`
- the packages `libreoffice-gtk` and `glycin-image-rs` (pictures on buttons)
- the directory `/Documents`: it cannot open its window for files in `/`, the home directory
- windows larger than the screen are now offered the room there is

It takes 0.65 GB. With Firefox and VLC, a 2 GB disk has about 0.3 GB left.

### 2. Tools for the terminal

- Find why git's lookup fails (it reports "DNS server returned answer with no data";
  Firefox and `pkg` find their servers).
- The desktop's Terminal: either teach it the codes for moving the cursor, or bring foot
  and use it for programs that need them. Foot is far less work.
- Programs for the terminal have icons too. A click must open them in foot; and foot
  should have one icon, not three.

**Done when** `pkg install tools` brings foot, nano, htop, git, curl, wget, openssh,
unzip, 7zip, tree and file, about 10 MB, and each does one real job.

### 3. Programs for every day

| Job | Program | Size | Why this one |
|---|---|---|---|
| Text | Mousepad | 2 MB | Works already |
| Pictures | Eye of GNOME | 1.4 MB | GTK 3; until then Firefox shows them |
| PDF | Firefox | 0 | Done: a double click in Files opens it |
| Files | PCManFM | 0.6 MB | Optional: the desktop has its own |

GTK 3 programs come first, because Firefox has brought most of what they need.

**Done when** `pkg install desktop` brings them, and each opens,
changes and saves a file. A double click in Files opens the right one: `OPENERS` in
`kernel/src/gui/apps.rs` has the kinds of files and their programs.

### 4. Larger ones, as wanted

| Program | Size | Open question |
|---|---|---|
| Thunderbird (mail) | 111 MB | Close to Firefox, so likely to work |
| GIMP (pictures) | 57 MB | Memory |

Compilers, languages and other tools for developers have a part of their own in
[plan.md](plan.md#3-develop-software-on-oxideos).

### 5. Finding programs

A **Software** window in the desktop: a list with icon, one line and size, and buttons to
install and remove. Until then, `pkg install` without a name lists the short names.

## For all steps

- **File locks** (`fcntl`, `flock`) are real since 28 December 2026, for files on the disk
  and in memory. A second Firefox with the same bookmarks and history says that it is
  already running, and ends. It does not open a window of the first one: for that the two
  would have to talk by D-Bus, which is missing. Files on the FAT disk (`/disk`) have no locks yet.
- **Tests**: each step adds its kernel calls to the C test programs, which run on x86 and
  ARM. Each program is tried by hand in VMware, and this table is brought up to date.
- **CI on ARM** has been red since before this plan: it builds the kernel without
  `userspace/bin/aarch64/`. Mend it first, so that a green build means something.
- **Room**: Firefox, VLC and LibreOffice nearly fill the 2 GB disk. Before step 3, make new
  disks 8 GB.

## Order

CI, then 2, 3. Step 5 can come any time after 3; step 4 one at a time.
