//! su — go on as another user, with their home and environment.
//! Usage: su [name] [-c command]
#![no_std]
#![no_main]

#[allow(dead_code)]
mod ask;
use ask::{what, EACCES};
use oxide_rt::alloc_prelude::*;
use oxide_rt::{account, arg, argc, exec, exec_argv, exit};

#[unsafe(no_mangle)]
pub extern "C" fn oxide_main() {
    let words: Vec<&str> = (1..argc()).filter_map(arg).filter(|a| !matches!(*a, "-" | "-l")).collect();
    let at = words.iter().position(|w| *w == "-c").unwrap_or(words.len());
    // The computer's owner may do what root can do elsewhere.
    let name = if at > 0 { words[0] } else { "oxide" };
    // The owner gets there without a password.
    let mut r = account(what::BECOME, &[name, ""]);
    if r == EACCES {
        let Some(password) = ask::line("Password: ", false) else { exit(1) };
        r = account(what::BECOME, &[name, &password]);
    }
    if r != 0 { ask::fail(&[ask::describe(r)]); }
    let shell = ask::variable("SHELL");
    let command = words.get(at + 1..).unwrap_or(&[]).join(" ");
    if command.is_empty() { exec(&shell); exec("sh"); }
    else {
        let args = [String::from("-c"), command];
        exec_argv(&shell, &args);
        exec_argv("sh", &args);
    }
    ask::fail(&["su: cannot start ", &shell]);
}
