//! login — ask for a name and a password, and become that user's shell.
//! The console starts it, if people have to log in.
#![no_std]
#![no_main]

#[allow(dead_code)]
mod ask;
use ask::{what, EAGAIN};
use oxide_rt::{account, exec, print_str, sleep_ms};

#[unsafe(no_mangle)]
pub extern "C" fn oxide_main() {
    print_str("\nOxideOS\n\n");
    loop {
        let Some(name) = ask::line("Name: ", true).filter(|n| !n.trim().is_empty()) else { continue };
        let Some(password) = ask::line("Password: ", false) else { continue };
        match account(what::LOG_IN, &[name.trim(), &password]) {
            0 => break,
            EAGAIN => print_str("Wait a moment before you try again.\n\n"),
            _ => { print_str("The name or the password is not right.\n\n"); sleep_ms(2000); }
        }
    }
    let shell = ask::variable("SHELL");
    exec(&shell);
    exec("sh");
    ask::fail(&["login: cannot start ", &shell]);
}
