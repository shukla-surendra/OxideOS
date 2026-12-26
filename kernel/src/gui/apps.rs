//! The programs the desktop knows: for the dock, the launcher and Settings.

extern crate alloc;
use alloc::vec::Vec;

use super::icons::Icon;
use super::prefs::{self, Key};
use crate::kernel::programs;

pub struct App {
    /// What `spawn_program` starts.
    pub id:   &'static str,
    pub name: &'static str,
    pub desc: &'static str,
    pub icon: Icon,
    /// Part of the kernel, so there on every machine.
    pub built_in: bool,
    /// A small demonstration rather than something to work with.
    pub example:  bool,
}

const fn app(id: &'static str, name: &'static str, desc: &'static str, icon: Icon) -> App {
    App { id, name, desc, icon, built_in: false, example: false }
}
const fn built_in(id: &'static str, name: &'static str, desc: &'static str, icon: Icon) -> App {
    App { built_in: true, ..app(id, name, desc, icon) }
}
const fn example(id: &'static str, name: &'static str, desc: &'static str) -> App {
    App { example: true, ..app(id, name, desc, Icon::Program) }
}

/// The order is kept in the settings file (`Key::Pins`): add new ones at the end.
pub const APPS: [App; 18] = [
    built_in("filemanager", "Files", "Look through folders, copy and move files", Icon::Files),
    app("browser", "Browser", "Read the web", Icon::Browser),
    built_in("terminal", "Terminal", "Type commands", Icon::Terminal),
    built_in("notepad", "Notepad", "Write and edit text", Icon::Notepad),
    built_in("settings", "Settings", "Change how OxideOS looks and works", Icon::Settings),
    app("sysmon", "System Monitor", "See what is running", Icon::Monitor),
    app("calculator", "Calculator", "Work out sums", Icon::Calculator),
    app("sh", "Shell", "The small Unix shell", Icon::Shell),
    app("edit", "Edit", "A text editor for the keyboard", Icon::Edit),
    example("hello_rust", "Hello", "Says hello from Rust"),
    example("sysinfo", "System Info", "Prints the time since the start and the memory"),
    example("fib", "Fibonacci", "Prints the first Fibonacci numbers"),
    example("primes", "Primes", "Prints the primes up to 100"),
    example("counter", "Counter", "Counts from 1 to 9"),
    example("countdown", "Countdown", "Counts down from 10"),
    example("spinner", "Spinner", "Turns a line for three seconds"),
    example("filetest", "File Test", "Writes a file and reads it back"),
    example("input", "Echo", "Repeats what you type"),
];

/// In the dock to begin with: the first seven.
pub const PINNED: i32 = 0b111_1111;

pub fn index(id: &str) -> Option<usize> { APPS.iter().position(|a| a.id == id) }

/// Whether this build has it.
pub fn present(app: &App) -> bool { app.built_in || programs::find(app.id).is_some() }

pub fn pinned(i: usize) -> bool { prefs::get(Key::Pins) & 1 << i != 0 }

pub fn all() -> Vec<usize> { (0..APPS.len()).filter(|&i| present(&APPS[i])).collect() }
