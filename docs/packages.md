# Installing programs

`pkg` installs ready-made Linux programs from the repositories of
[Alpine Linux](https://alpinelinux.org/), whose programs use musl, the C library
OxideOS already runs. x86-64 only. It needs the network and an ext2 root disk.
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

These have been installed and run: `jq`, `tree`, `lua5.4`, `sqlite`, `bash`,
`busybox`, `firefox-esr` (see [firefox.md](firefox.md)), `openssh-client-default`
and `dropbear` (see [ssh.md](ssh.md)). Of `nano`, only
`nano --version`.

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
  incomplete; `busybox`, for one, does not get the links for its commands.
- OxideOS's own commands (`ls`, `wc`, …) are part of the kernel image and not
  files, so programs that search `PATH` themselves, such as `bash`, don't find
  them. Commands of installed packages are found.
- Large programs (Python, compilers, anything graphical) are untested.

## Tests

`userspace/pkg/tests/host.rs` covers versions and the solver, on the build machine
(its first lines say how to run it). `tools/test-pkg.py ISO DISK` runs all commands in QEMU against a repository it makes itself.
