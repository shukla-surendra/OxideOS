# Software that was tried

Programs that were installed and used on OxideOS, with the commands for it. All are Alpine
Linux's own packages; [packages.md](packages.md) explains `pkg`. State of 1 January 2027.

You need the network and a root disk (ext2). Type the commands in the desktop's Terminal
or on the console. The first `pkg install` gets the lists of packages by itself. Desktop
programs then have an icon in the dock, or start by the name in the column "Start".

Something else? `pkg search <words>` finds it. Most of Alpine's packages have never been
tried here: they may work or not.

## On the desktop

| Program | For | Install | Start | Result |
|---|---|---|---|---|
| Firefox | Web | `pkg install firefox` | `firefox` | Works, slowly; YouTube often stops ([firefox.md](firefox.md)) |
| Chromium | Web | `pkg install chromium` | `chromium` | Works, without its sandbox ([chromium.md](chromium.md)) |
| NetSurf | Web, small and light | `pkg install netsurf` | `netsurf-gtk3` | Opens pages |
| LibreOffice | Documents, tables, slides | `pkg install libreoffice` | `libreoffice` | Works, also with Word and Excel files |
| VLC | Video, music | `pkg install vlc` | `vlc` | MP4 and MP3 play, with sound |
| Geany | Code | `pkg install geany` | `geany` | Opens, takes text |
| VSCodium (VS Code) | Code | [needs a few steps](vscode.md) | `codium` | Writes and saves files, its terminal works |
| Mousepad | Text | `pkg install mousepad` | `mousepad` | Opens, takes text |
| AbiWord | Letters | `pkg install abiword` | `abiword` | Opens; pictures on its buttons were missing when tried |
| Galculator | Calculator | `pkg install galculator` | `galculator` | Opens |
| foot | Full terminal | `pkg install foot` | `foot` | Works, also with nano in it |
| wev | Shows keys and mouse events | `pkg install wev` | `wev` | Works |

`pkg install fonts` adds Chinese, Japanese, Korean, Arabic, Hebrew, Thai and more scripts
of India, about 130 MB.

Large ones: Chromium is a download of about 400 MB, LibreOffice 270 MB, Firefox 190 MB,
VLC 150 MB. The last three together nearly fill a 2 GB disk; Chromium alone fills half.

## Editors for the terminal

| Editor | Install | Start | Result |
|---|---|---|---|
| nano | `pkg install nano` | `nano FILE` | Works |
| micro | `pkg install micro` | `micro FILE` | Works |
| Neovim | `pkg install neovim` | `nvim FILE` | Works |
| Helix | `pkg install helix` | `hx FILE` | Works |
| vim | `pkg install vim` | `vim FILE` | Wrote a file from a script; not used by hand yet |
| vi | `pkg install busybox` | `busybox vi FILE` | Works |

"Works" means: text was typed, saved and read back, on the text console. The desktop's own Terminal
does not know the codes for moving the cursor yet. On the desktop, install `foot` and start
the editor in it; nano and Python's prompt were tried there.

A first Python program: `pkg install python3 nano`, `nano hello.py`, write it, `Ctrl+O` and
Enter to save, `Ctrl+X` to leave, `python3 hello.py` to run it. `python3` alone gives the prompt `>>>`;
in the desktop's Terminal it is the plain one, in `foot` and on the console the one with colours.

## Commands

| Program | For | Install | Start |
|---|---|---|---|
| htop | Running programs | `pkg install htop` | `htop` |
| Bash | Shell | `pkg install bash` | `bash` |
| BusyBox | Many small commands | `pkg install busybox` | `busybox` |
| jq | JSON | `pkg install jq` | `jq` |
| tree | Folders as a tree | `pkg install tree` | `tree` |
| SQLite | Database | `pkg install sqlite` | `sqlite3 FILE` |
| Python 3 | Language | `pkg install python3 py3-pip` | `python3`; virtual environments: `python3 -m venv DIR`, then `DIR/bin/pip install NAME` |
| Lua | Language | `pkg install lua5.4` | `lua5.4` |
| OpenSSH client | Other computers | `pkg install openssh-client-default openssh-keygen` | `ssh you@server` ([ssh.md](ssh.md)) |
| Dropbear | Lets you in with SSH | `pkg install dropbear` | `dropbear -R -s` ([ssh.md](ssh.md)) |

All of these work. Bash does not find OxideOS's own commands, such as `ls`
([why](packages.md#not-done)).

## For developers

Each was tried with a small project, on ARM64 in QEMU. Use a root disk of 8 GB
for several of them.

| Tools | Install | What was done |
|---|---|---|
| git | `pkg install git` | Clone from GitHub over HTTPS, commit, `gc`; clone and push over SSH (also install `openssh-client-default`) |
| C, C++ | `pkg install build-base` | Programs with threads and exceptions, built with `make` |
| cmake, ninja | `pkg install build-base cmake ninja` | A C program |
| Node.js, npm | `pkg install nodejs npm` | `npm install express`, a server with it, worker threads, `fs.watch` |
| Go | `pkg install go` | A program with a module from the network |
| Rust | `pkg install cargo build-base` | A program with a crate from crates.io, `cargo test` |
| Python, compiled packages | `pkg install python3 py3-pip python3-dev build-base` | `pip install --no-binary :all: markupsafe` |

## Servers, as containers

These come from Docker Hub, not from `pkg` ([containers.md](containers.md)):

| Program | Command |
|---|---|
| nginx | `oci run -d --restart --name web -p 80:80 nginx:alpine` |
| Caddy (written in Go) | `oci run -d --restart --name site -p 80:80 caddy:alpine` |
| PostgreSQL | `oci run -d --restart --name db -e POSTGRES_PASSWORD=example -v /data/db:/var/lib/postgresql/data postgres:16-alpine` |
| Redis | `oci run -d --restart --name cache redis:alpine` |
| Python | `oci run --rm python:3-alpine python3 --version` |
| Alpine | `oci run --rm alpine echo hello` |
| Debian | `oci run --rm debian:stable-slim echo hello`; `apt-get install` works in it |

Take a password of your own for PostgreSQL.

## Does not work yet

| Program | Package | What happens |
|---|---|---|
| gdb | `gdb` | Starts, but can't run a program: `ptrace` is missing |
| strace | `strace` | The same |
| mpv | `mpv` | Stopped after its first pictures; not tried since. Use VLC |

What is next for developers is in the [plan](plan.md#3-develop-software-on-oxideos).

## Where it was tried

- **x86-64 and ARM, in QEMU:** Chromium
- **ARM64, in QEMU:** VSCodium, vim, and everything for developers
- **x86-64, in QEMU:** Geany, NetSurf, wev, the editors for the terminal, and the commands but htop
- **ARM64, in VMware Fusion:** VLC, LibreOffice, AbiWord, Galculator, foot, htop and mpv
- **Both:** Firefox, Mousepad and nano
- **On Amazon EC2** (x86-64): nginx and PostgreSQL; see [ec2.md](ec2.md)

Nothing here has been tried on every kind of computer. The same package names exist for
x86-64 and ARM64.

Tried another one? Add a line here: name, command, and what you did with it.
