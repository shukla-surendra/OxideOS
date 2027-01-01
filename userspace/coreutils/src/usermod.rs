//! usermod — another name for somebody who may use this computer.
//! Usage: usermod -l newname [name]       the name to log in with, and the home folder
//!        usermod -c "Full Name" [name]
#![no_std]
#![no_main]

#[allow(dead_code)]
mod ask;
use ask::what;
use oxide_rt::alloc_prelude::*;
use oxide_rt::{account, arg, exit, print_str};

#[unsafe(no_mangle)]
pub extern "C" fn oxide_main() {
    let (Some(option @ ("-l" | "-c")), Some(new)) = (arg(1), arg(2)) else {
        ask::fail(&["Usage: usermod -l newname [name]       change the name to log in with\n       usermod -c \"Full Name\" [name]   change what the person is called"])
    };
    let own = ask::variable("USER");
    let name = arg(3).unwrap_or(&own);
    match account(if option == "-l" { what::RENAME } else { what::FULL_NAME }, &[name, new]) {
        0 if option == "-l" => print_str(&format!("{name} is now {new}. Programs that are open, and this shell, know it when they are started again.\n")),
        0 => {}
        e => ask::fail(&[ask::describe(e)]),
    }
    exit(0);
}
