//! hostname — the name of this computer, or a new one.
//! Usage: hostname [name]
#![no_std]
#![no_main]

#[allow(dead_code)]
mod ask;
#[allow(dead_code)]
mod info;
use ask::{what, EINVAL};
use oxide_rt::{account, arg, exit, print_str};

#[unsafe(no_mangle)]
pub extern "C" fn oxide_main() {
    let Some(name) = arg(1) else {
        print_str(&info::system()[1]);
        print_str("\n");
        exit(0)
    };
    match account(what::HOST_NAME, &[name]) {
        0 => exit(0),
        EINVAL => ask::fail(&["Usage: hostname [name]   with letters, digits and - only"]),
        e => ask::fail(&[ask::describe(e)]),
    }
}
