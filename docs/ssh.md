# SSH with keys

OpenSSH's client from Alpine Linux runs on OxideOS as it is (x86-64 only). It needs
the network and an ext2 root disk. From `sh`:

```
pkg update
pkg install openssh-client-default openssh-keygen
ssh-keygen -t ed25519 -f /.ssh/id_ed25519
cat /.ssh/id_ed25519.pub
```

Add the line that `cat` shows to `~/.ssh/authorized_keys` on the server, or to your
account at a site such as GitHub. Then:

```
ssh you@server
```

The home directory is `/`, so keys and `known_hosts` are in `/.ssh`.

## A key you already have

Copy it to `/.ssh/id_ed25519`. `ssh` ignores a private key that others may read, and
OxideOS has no `chmod` of its own, so:

```
pkg install busybox
busybox chmod 600 /.ssh/id_ed25519
```

## Keep in mind

- **Use a passphrase.** The disk is not encrypted: anyone with the disk image, and any
  program that you start, can read a key file. Better make a key for OxideOS alone than copy yours.
- What you type at a question of `ssh` is not shown, not even a `yes`.

## Logging in to OxideOS

Alpine's `dropbear` is the server. Start OxideOS so that port 2222 of your machine
leads to it (from your machine only):

```
make run GUI=0 SSH_PORT=2222
```

Then, in OxideOS, with the line from your own `id_ed25519.pub` between the quotes:

```
pkg update
pkg install dropbear
mkdir /.ssh
echo "ssh-ed25519 AAAA... you" >> /.ssh/authorized_keys
su root -c "dropbear -R -s -w"
```

`-R` makes a host key when the first login needs it, `-s` refuses passwords, and `-w` keeps
out `root`, whom nobody needs here. `su root` is there because only root can let in others
than itself; without it just you can log in. On your machine:

```
ssh -p 2222 oxide@127.0.0.1
ssh -p 2222 oxide@127.0.0.1 'ls / | wc -l'
```

The computer's owner is `oxide` unless [renamed](users.md#your-name-and-your-home-folder). [Others](users.md) log in
with their own name, and their keys are in `.ssh/authorized_keys` in their home. Without
`-s`, everybody who has a password can use that, too: then choose good ones. The key and the host key stay on the disk, but `dropbear`
has to be started again after each boot.

- The shell is OxideOS's own `sh`: it has pipes, `;`, `&&`, `||` and `*`, but no `if` or
  loops. Ctrl+Z, `fg` and `bg` work. `sh FILE` runs a script of such commands.
- `pkg install bash` or `busybox` also installs busybox's `/bin/sh`, and logins get that
  one from then on. It has the full language, but neither it nor `bash` finds
  OxideOS's own commands, such as `ls` (see [packages.md](packages.md#not-done)).
- `dropbear` hangs up a terminal when its input ends, on any system: `echo exit | ssh -tt
  host` ends with status 255. Leave out `-tt` to run commands from a script.
- `scp` and `sftp` have not been tried.
- Native programs that show what you type themselves (such as `nc`) show it twice.

On EC2 all this happens by itself: see [ec2.md](ec2.md).

## What it needed

| | |
|---|---|
| A name for the user | `/etc/passwd` and `/etc/group`, made at boot if missing |
| `umask` | `ssh-keygen` relies on it to hide private keys |
| Reading the terminal waits for a key | the question for a passphrase, on `/dev/tty` |
| Writing to a copy of stdout | `ssh` writes what the server says to one |
| Pseudo-terminals: `/dev/ptmx`, `/dev/pts/N` | the terminal of a login: line editing, Ctrl+C, window size (`ipc/pty.rs`) |
| Sessions and process groups | who gets Ctrl+C, and the hangup when the connection ends |
| `sh -c`, and `sh` reading descriptor 0 | `ssh host command`, and the shell of a login |

`disktest` and `disktest tty` test the first four without `ssh`, `ptytest` the others.
`tools/test-ssh.py ISO DISK` installs `dropbear` from the internet and logs in to QEMU,
as the owner and as somebody else.
