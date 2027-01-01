//! The name of this computer, kept in `/etc/hostname`.

extern crate alloc;
use alloc::{format, string::String};

use super::{accounts, ids};
use crate::kernel::fs::{rootfs, EINVAL};

const FILE: &str = "/etc/hostname";
const HOSTS: &str = "/etc/hosts";

static mut NAME: Option<String> = None;

pub fn get() -> &'static str {
    let name = unsafe { &mut *(&raw mut NAME) };
    name.get_or_insert_with(|| {
        let text = ids::as_system(|| rootfs::read(FILE)).unwrap_or_default();
        let text = String::from_utf8_lossy(&text);
        String::from(Some(text.trim()).filter(|n| good(n)).unwrap_or("oxideos"))
    })
}

pub fn good(name: &str) -> bool {
    (1..=63).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !name.starts_with('-') && !name.ends_with('-')
}

/// Until the next start, as Linux's own call does it.
pub fn set_for_now(name: &str) -> Result<(), i64> {
    if !good(name) { return Err(EINVAL); }
    unsafe { NAME = Some(name.into()); }
    Ok(())
}

/// For good. Programs also have to find the address of the name.
pub fn set(name: &str) -> Result<(), i64> {
    if !good(name) { return Err(EINVAL); }
    let old = String::from(get());
    let hosts: String = accounts::text(HOSTS).lines().map(|line| {
        let words: alloc::vec::Vec<&str> = line.split_whitespace().map(|w| if w == old { name } else { w }).collect();
        if line.split_whitespace().any(|w| w == old) { format!("{}\t{}\n", words[0], words[1..].join(" ")) } else { format!("{line}\n") }
    }).collect();
    accounts::store(HOSTS, &hosts, 0o644)?;
    accounts::store(FILE, &format!("{name}\n"), 0o644)?;
    set_for_now(name)
}
