# Users and passwords

OxideOS starts without asking anybody until its owner sets a password. From then on it
asks who you are, on the console and on the desktop, and other people can get accounts.

## On the desktop

- **Settings > Accounts**: set, change or remove your password, change your name, add and
  remove people.
- **Lock the screen**: Windows or Command key + L, or the lock in the panel at the top right.
- **Log out**: next to the lock. Your windows are closed. If a Notepad has text that is
  not saved, it asks you to save first.

## In the terminal

| Command | What it does |
|---|---|
| `passwd` | set or change your password; the owner can also do `passwd alice` |
| `adduser alice "Alice Example"` | add somebody, with a password and `/home/alice` (owner only, after setting a password) |
| `deluser alice` | remove the account; the files stay |
| `su alice`, `su alice -c "ls"` | go on as somebody else, or run one command |
| `exit` | log out |

## Who may do what

There is one owner, `oxide` (user 1000), who may do everything, like root elsewhere.
Everybody else:

- is held to owner, group and mode of files ([filesystem.md](filesystem.md#who-may-do-what)),
  and has a home that others can't open
- can send signals to their own programs only
- can't switch the system off from a program, change accounts, or reach the disks directly

The switch-off buttons on the login screen work for everybody who sits at the computer.

## How it works

- Hashes are SHA-512-crypt (`$6$`) in `/etc/shadow`, which only the system reads. They are
  the same as those of `openssl passwd -6`. After a wrong password the next try has to
  wait 2 seconds.
- Programs never see `/etc/shadow`: they ask the kernel to check or change a password
  (`kernel/src/kernel/proc/accounts.rs`).
- The desktop is a part of the kernel, but does its work on files as the person who is
  logged in (`act_as` in `proc/ids.rs`).

## Tests

`tools/test-accounts.py` logs in as different people and tries what must be refused.
`tools/test-calls.py` runs `calltest` as a user who is not the owner: every system call,
with addresses that are not the program's. The kernel must refuse them and go on.

## Not there yet

- SSH for others than the owner
- setuid programs, and so Linux's own `su` and `sudo`
- encryption: whoever has the disk can read it in another computer
