# Installing programs

`pkg` installs ready-made Linux programs from the repositories of
[Alpine Linux](https://alpinelinux.org/), whose programs use musl, the C library
OxideOS already runs, on x86-64 and ARM64. It needs the network and an ext2 root disk.
Run it from `sh`:

```
pkg update             get the current lists of packages
pkg search <words>     find packages
pkg install <name>...  install packages and what they need
pkg upgrade            replace installed packages with newer versions
pkg remove <name>...   remove packages, and what only they needed
pkg list               show what is installed
pkg info <name>        describe a package
pkg files <name>       list the files of an installed package
```

Three browsers, VLC and LibreOffice have short names, which bring all that they need. `fonts`
stands for fonts for more scripts, among them Chinese, Japanese, Korean and Arabic:

```
pkg install firefox    then: firefox
pkg install chromium   then: chromium
pkg install netsurf    then: netsurf-gtk3
pkg install vlc
pkg install libreoffice
pkg install fonts
```

Type these in a terminal window of the desktop. The first `pkg install` gets the lists
by itself. `netsurf` alone starts the browser built into the kernel, if it was
[built](../README.md#web-browser-netsurf).

Setup scripts of packages are not run. `pkg` itself makes the four lists that graphical
programs need: kinds of files, picture formats, settings and fonts. GTK
reads pictures in a sandbox where it can; here it can't, says so, and goes on
without one.

**[software.md](software.md) lists the programs that were tried, each with its command**: browsers,
office, editors, tools and servers, and those that don't work yet.

With GTK programs `pkg` also installs fonts, icons and what reads pictures.

## Trust

Nothing is unpacked before it is checked:

1. the list of packages carries a signature by a key in `/etc/apk/keys`;
2. the list has the checksum of each package's description;
3. the description has the SHA-256 of the package's files.

A missing key is fetched from alpinelinux.org over https, so the first use trusts
that site.

## Files

Paths and formats are those of Alpine's own `apk`.

| Path | What |
|---|---|
| `/etc/apk/repositories` | Where packages come from, one address per line |
| `/etc/apk/keys/` | Keys that may sign |
| `/etc/apk/world` | What you asked for |
| `/lib/apk/db/installed` | What is installed, with every file |
| `/var/cache/apk/` | The lists |

## Not done

- **Setup scripts of packages are not run.** Packages that need them are
  incomplete. `busybox` is an exception: `pkg` makes the links for its commands.
- OxideOS's own commands (`ls`, `wc`, …) are part of the kernel image and not
  files, so programs that search `PATH` themselves, such as `bash`, don't find
  them. Commands of installed packages are found.
- Most graphical programs and compilers are untested ([software.md](software.md)).

## Tests

`userspace/pkg/tests/host.rs` covers versions and the solver, on the build machine
(its first lines say how to run it). `tools/test-pkg.py ISO DISK` runs all commands in QEMU against a repository it makes itself.
