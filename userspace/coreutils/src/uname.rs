//! uname — what system this is.
//! Usage: uname [-asnrvm]
#![no_std]
#![no_main]

#[allow(dead_code)]
mod info;
use oxide_rt::alloc_prelude::*;
use oxide_rt::{arg, argc, exit, print_str, write};

#[unsafe(no_mangle)]
pub extern "C" fn oxide_main() {
    let mut wanted = String::new();
    for a in (1..argc()).filter_map(arg) {
        match a.strip_prefix('-') {
            Some(letters) if !letters.is_empty() && letters.chars().all(|c| "asnrvm".contains(c)) => wanted.push_str(letters),
            _ => { write(2, b"Usage: uname [-asnrvm]\n"); exit(1) }
        }
    }
    if wanted.is_empty() { wanted.push('s'); }
    let names = info::system();
    let shown: Vec<&str> = "snrvm".chars().zip(&names).filter(|(c, _)| wanted.contains('a') || wanted.contains(*c)).map(|(_, n)| &n[..]).collect();
    print_str(&(shown.join(" ") + "\n"));
    exit(0);
}
