# Users and passwords

The first start of the desktop from a disk asks for your name, a password and a name for
the computer. With "Later", or without a password, OxideOS starts without asking anybody.
Once the owner has a password it asks who you are, on the console and on the desktop, and
other people can get accounts.

## On the desktop

- **Settings > Accounts**: set, change or remove your password, change your name and the
  name to log in with, add and remove people.
- **Settings > System > About**: the computer's name.
- **Lock the screen**: Windows or Command key + L, or the lock in the panel at the top right.
- **Log out**: next to the lock. Your windows are closed. If a Notepad has text that is
  not saved, it asks you to save first.

## In the terminal

| Command | What it does |
|---|---|
| `passwd` | set or change your password; the owner can also do `passwd alice` |
| `adduser alice "Alice Example"` | add somebody, with a password and `/home/alice` (owner only, after setting a password) |
| `usermod -l robin` | change your name to log in with; the home folder becomes `/home/robin`. For others: `usermod -l carol alice` (owner only) |
| `usermod -c "Robin Example"` | change your full name |
| `hostname rustbox` | change the computer's name (owner only) |
| `deluser alice` | remove the account; the files stay |
| `su alice`, `su alice -c "ls"` | go on as somebody else, or run one command |
| `exit` | log out |

## Your name and your home folder

The Terminal shows `name@computer:folder`. To change it: `usermod -l` and `hostname`, or the
two places in Settings. Terminals that are open follow at once. Linux programs that are
running, such as Firefox, keep the old names until you log in again: close them first.

Until the owner gets a name of their own it is `oxide`, and their files are in `/`. With the
first new name, documents, downloads and the settings of programs move to `/home/NAME`.

## Who may do what

There is one owner (user 1000, `oxide` if nobody changed it), who may do everything, like root elsewhere.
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

`tools/test-accounts.py` logs in as different people, tries what must be refused, and
gives people and computer other names.
`tools/test-calls.py` runs `calltest` as a user who is not the owner: every system call,
with addresses that are not the program's. The kernel must refuse them and go on.

## Not there yet

- SSH for others than the owner
- setuid programs, and so Linux's own `su` and `sudo`
- encryption: whoever has the disk can read it in another computer
