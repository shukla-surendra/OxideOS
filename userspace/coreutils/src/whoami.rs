//! whoami — the name you are logged in with.
#![no_std]
#![no_main]

#[allow(dead_code)]
mod info;
use oxide_rt::{exit, print_str};

#[unsafe(no_mangle)]
pub extern "C" fn oxide_main() {
    print_str(&info::variable("USER"));
    print_str("\n");
    exit(0);
}
