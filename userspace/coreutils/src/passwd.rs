//! passwd — change a password: your own, or as the computer's owner anybody's.
//! Usage: passwd [name]
#![no_std]
#![no_main]

#[allow(dead_code)]
mod ask;
use ask::what;
use oxide_rt::alloc_prelude::*;
use oxide_rt::{account, arg, exit, print_str};

#[unsafe(no_mangle)]
pub extern "C" fn oxide_main() {
    let own = ask::variable("USER");
    let name = arg(1).map_or(own.clone(), String::from);
    print_str(&format!("Changing the password of {name}.\n"));
    let old = if name == own && account(what::HAS_PASSWORD, &[&name]) == 1 {
        ask::line("Password until now: ", false).unwrap_or_else(|| exit(1))
    } else { String::new() };
    let new = ask::new_password();
    match account(what::PASSWORD, &[&name, &old, &new]) {
        0 => print_str("The password is changed.\n"),
        e => ask::fail(&[ask::describe(e)]),
    }
    exit(0);
}
