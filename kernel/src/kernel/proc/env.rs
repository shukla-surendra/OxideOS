//! The environment of a process: `NAME=value` strings, each ended by a 0. A child gets
//! a copy of its parent's. Native programs read and change theirs with system calls,
//! those for Linux keep their own copy on the stack.

extern crate alloc;
use alloc::{format, string::String, vec::Vec};

use super::accounts::Account;
use crate::kernel::scheduler::SCHED;
use crate::kernel::smp::current_proc;

/// What a process may keep.
const MAX: usize = 64 * 1024;

/// What a program starts with that the kernel starts for this user.
pub fn defaults(who: &Account) -> Vec<u8> {
    // The keys and colours: those of Linux's console, and in the desktop's Terminal xterm's.
    let term = if cfg!(feature = "gui") { "xterm-256color" } else { "linux" };
    let mut text: String = format!(
        "PATH=/bin:/usr/bin:/sbin:/usr/sbin:/usr/local/bin\0HOME={}\0TERM={term}\0USER={}\0LOGNAME={1}\0SHELL={}\0HOSTNAME={}\0",
        who.home, who.name, who.shell, super::hostname::get());
    // Where graphical Linux programs find the `wayland` server.
    if cfg!(feature = "gui") { text.push_str("XDG_RUNTIME_DIR=/tmp\0WAYLAND_DISPLAY=wayland-0\0"); }
    text.into_bytes()
}

pub fn list(env: &[u8]) -> Vec<&[u8]> { env.split(|&b| b == 0).filter(|s| !s.is_empty()).collect() }

pub fn mine() -> &'static mut Vec<u8> { unsafe { &mut (*(&raw mut SCHED)).tasks[current_proc()].env } }

fn is(entry: &[u8], key: &[u8]) -> bool { entry.strip_prefix(key).is_some_and(|rest| rest.first() == Some(&b'=')) }

pub fn get(key: &[u8]) -> Option<&'static [u8]> {
    mine().split(|&b| b == 0).find(|e| is(e, key)).map(|e| &e[key.len() + 1..])
}

/// Running programs of `user` learn of another name and home, as far as they have the old.
pub fn renamed(user: u32, name: (&str, &str), home: (&str, &str)) {
    for task in unsafe { (*(&raw mut SCHED)).tasks.iter_mut() }.filter(|t| t.pid != 0 && t.ids.real().0 == user && !t.env.is_empty()) {
        let mut text = Vec::with_capacity(task.env.len() + 64);
        for e in list(&task.env) {
            let change = [(&b"USER"[..], name), (b"LOGNAME", name), (b"HOME", home)].into_iter().find(|(key, (old, _))| is(e, key) && &e[key.len() + 1..] == old.as_bytes());
            match change {
                Some((key, (_, new))) => for part in [key, b"=", new.as_bytes()] { text.extend_from_slice(part); },
                None => text.extend_from_slice(e),
            }
            text.push(0);
        }
        task.env = text;
    }
}

/// Set `key`, or with an empty `value` remove it. False if that can't be.
pub fn set(key: &[u8], value: &[u8]) -> bool {
    if key.is_empty() || key.contains(&b'=') || key.contains(&0) || value.contains(&0) { return false; }
    let env = mine();
    if !value.is_empty() && env.len() + key.len() + value.len() + 2 > MAX { return false; }
    let mut new: Vec<u8> = Vec::with_capacity(env.len() + key.len() + value.len() + 2);
    for e in list(env).into_iter().filter(|e| !is(e, key)) { new.extend_from_slice(e); new.push(0); }
    if !value.is_empty() { for part in [key, b"=", value, &[0]] { new.extend_from_slice(part); } }
    *env = new;
    true
}
