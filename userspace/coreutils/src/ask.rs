//! Questions on the terminal, for the programs about users.

use oxide_rt::alloc_prelude::*;
use oxide_rt::ioctl::{TCGETS, TCSETS};
use oxide_rt::{exit, getenv_bytes, ioctl, print_str, read, sleep_ms, write, Termios};

pub const EPERM:  i64 = -1;
pub const ENOENT: i64 = -2;
pub const EAGAIN: i64 = -11;
pub const EACCES: i64 = -13;
pub const EEXIST: i64 = -17;
pub const EINVAL: i64 = -22;

/// What the kernel is asked for; see `accounts::call` there.
pub mod what {
    pub const LOG_IN:       u64 = 0;
    pub const BECOME:       u64 = 1;
    pub const PASSWORD:     u64 = 2;
    pub const ADD:          u64 = 3;
    pub const REMOVE:       u64 = 4;
    pub const HAS_PASSWORD: u64 = 6;
    pub const FULL_NAME:    u64 = 8;
    pub const RENAME:       u64 = 9;
    pub const HOST_NAME:    u64 = 10;
}

pub fn fail(parts: &[&str]) -> ! {
    for p in parts { write(2, p.as_bytes()); }
    write(2, b"\n");
    exit(1)
}

/// A line from the terminal, or from a file or pipe. None at the end of the input or
/// after Ctrl+C.
pub fn line(prompt: &str, show: bool) -> Option<String> {
    print_str(prompt);
    let mut before = Termios::zeroed();
    let terminal = ioctl(0, TCGETS, &raw mut before as u64) == 0;
    if terminal {
        let mut raw = before;
        raw.c_lflag &= !(0x1 | 0x2 | 0x8 | 0x8000); // ISIG, ICANON, ECHO, IEXTEN
        (raw.c_cc[6], raw.c_cc[5]) = (1, 0); // VMIN, VTIME
        ioctl(0, TCSETS, &raw const raw as u64);
    }
    let mut text: Vec<u8> = Vec::new();
    let end = loop {
        let mut c = [0];
        match read(0, &mut c) {
            1 => {}
            -4 => continue, // EINTR
            -6 => { sleep_ms(10); continue; } // the console doesn't wait
            _ => break !text.is_empty(),
        }
        match c[0] {
            b'\n' | b'\r' => break true,
            3 if terminal => break false,
            4 if terminal && text.is_empty() => break false,
            8 | 127 if terminal => if let Some(last) = text.pop() {
                // The rest of a character of several bytes, too.
                let mut b = last;
                while b & 0xC0 == 0x80 { match text.pop() { Some(more) => b = more, None => break } }
                if show { print_str("\x08 \x08"); }
            },
            c if (c >= b' ' || !terminal) && text.len() < 256 => {
                text.push(c);
                if show && terminal { write(1, &[c]); }
            }
            _ => {}
        }
    };
    if terminal {
        ioctl(0, TCSETS, &raw const before as u64);
        print_str("\n");
    }
    if end { String::from_utf8(text).ok() } else { None }
}

/// A new password, asked for twice.
pub fn new_password() -> String {
    let Some(first) = line("New password: ", false) else { exit(1) };
    if first.is_empty() { fail(&["No password was given, so nothing was changed."]); }
    if line("The same again: ", false).as_deref() != Some(&first) { fail(&["They are not the same, so nothing was changed."]); }
    first
}

#[allow(dead_code)]
pub fn variable(name: &str) -> String {
    let mut buf = [0u8; 256];
    let n = getenv_bytes(name, &mut buf).max(0) as usize;
    String::from_utf8_lossy(&buf[..n.min(256)]).into_owned()
}

pub fn describe(error: i64) -> &'static str {
    match error {
        EPERM  => "Only the computer's owner may do that.",
        ENOENT => "There is no such user.",
        EAGAIN => "Wait a moment before you try again.",
        EACCES => "That is not the right password.",
        EEXIST => "There is a user, a group or a folder in /home with that name.",
        EINVAL => "That is not possible as a name or password.",
        _      => "The files with the accounts could not be written.",
    }
}
