//! deluser — remove a user. Their files in /home stay, for the computer's owner.
//! Usage: deluser name
#![no_std]
#![no_main]

#[allow(dead_code)]
mod ask;
use ask::what;
use oxide_rt::alloc_prelude::*;
use oxide_rt::{account, arg, exit, print_str};

#[unsafe(no_mangle)]
pub extern "C" fn oxide_main() {
    let Some(name) = arg(1) else { ask::fail(&["Usage: deluser name"]) };
    match account(what::REMOVE, &[name]) {
        0 => print_str(&format!("{name} can no longer log in. The files in /home/{name} are still there.\n")),
        e => ask::fail(&[ask::describe(e)]),
    }
    exit(0);
}
