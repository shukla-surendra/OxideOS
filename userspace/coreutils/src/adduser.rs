//! adduser — add somebody who may use this computer.
//! Usage: adduser name [full name]
#![no_std]
#![no_main]

#[allow(dead_code)]
mod ask;
use ask::{what, EPERM};
use oxide_rt::alloc_prelude::*;
use oxide_rt::{account, arg, argc, exit, print_str};

#[unsafe(no_mangle)]
pub extern "C" fn oxide_main() {
    let Some(name) = arg(1).filter(|n| !n.starts_with('-')) else { ask::fail(&["Usage: adduser name [full name]"]) };
    let full = (2..argc()).filter_map(arg).collect::<Vec<_>>().join(" ");
    print_str(&format!("The password for {name}, who can change it with passwd:\n"));
    let password = ask::new_password();
    match account(what::ADD, &[name, &full, &password]) {
        0 => print_str(&format!("{name} can log in now. Their files are in /home/{name}.\n")),
        // The owner may not either, before there is something to tell them from others.
        EPERM => ask::fail(&["Only the computer's owner may do that, and only with a password of their own: passwd sets it."]),
        e => ask::fail(&[ask::describe(e)]),
    }
    exit(0);
}
