//! oxfetch — this computer and its system at a glance.
#![no_std]
#![no_main]

extern crate alloc;
#[allow(dead_code)]
mod info;
use alloc::vec;
use oxide_rt::alloc_prelude::*;
use oxide_rt::{exit, print_str};

const LOGO: [&str; 11] = [
    "        .:-====-:.        ",
    "     :=+**********+=:     ",
    "   :+****+=----=+****+:   ",
    "  =***+:          :+***=  ",
    " =***-    .::::.    -***= ",
    " +**+    -******-    +**+ ",
    " =***-    '::::'    -***= ",
    "  =***+:          :+***=  ",
    "   :+****+=----=+****+:   ",
    "     :=+**********+=:     ",
    "        ':-====-:'        ",
];

#[unsafe(no_mangle)]
pub extern "C" fn oxide_main() {
    let colours = !matches!(&info::variable("TERM")[..], "" | "dumb");
    let paint = |code: &str, text: &str| if colours { format!("\x1b[{code}m{text}\x1b[0m") } else { text.into() };
    let [_, host, ..] = info::system();
    let arch = &info::system()[4];
    let user = info::variable("USER");
    let (cpus, memory) = (info::file("/proc/cpuinfo"), info::file("/proc/meminfo"));
    let value = |text: &str, key: &str| text.lines().find(|l| l.starts_with(key)).and_then(|l| l.split_once(':')).map_or(String::new(), |l| l.1.trim().into());
    let kb = |key| value(&memory, key).split(' ').next().and_then(|n| n.parse::<u64>().ok()).unwrap_or(0);
    let up = info::file("/proc/uptime").split('.').next().and_then(|n| n.parse::<u64>().ok()).unwrap_or(0) / 60;
    let installed = info::file("/lib/apk/db/installed").lines().filter(|l| l.starts_with("P:")).count();
    let (total, free) = (kb("MemTotal"), kb("MemFree"));
    let version = info::file("/etc/version");
    let version = version.lines().next().unwrap_or("OxideOS");
    let cores = cpus.lines().filter(|l| l.starts_with("processor")).count();

    let mut rows = vec![
        format!("{}@{}", paint("1;38;5;208", &user), paint("1;38;5;208", &host)),
        "-".repeat(user.len() + host.len() + 1),
    ];
    let mut row = |name: &str, text: String| rows.push(format!("{}  {text}", paint("1;38;5;208", &format!("{name:8}"))));
    row("System", format!("{version} {arch}"));
    row("Kernel", "OxideOS, written in Rust".into());
    row("On for", if up < 60 { format!("{up} min") } else { format!("{} h {} min", up / 60, up % 60) });
    row("CPU", format!("{} ({cores})", value(&cpus, "model name")));
    row("Memory", format!("{} of {} MB in use", total.saturating_sub(free) / 1024, total / 1024));
    row("Packages", if installed == 0 { "none yet (pkg install)".into() } else { format!("{installed} (pkg)") });
    row("Home", info::variable("HOME"));
    rows.push(String::new());
    if colours { rows.push((1..8).map(|c| format!("\x1b[4{c}m   ")).collect::<String>() + "\x1b[0m"); }
    for i in 0..LOGO.len().max(rows.len()) {
        print_str(&format!(" {}   {}\n", paint("38;5;208", LOGO.get(i).unwrap_or(&"")), rows.get(i).map_or("", |r| r)));
    }
    exit(0);
}
