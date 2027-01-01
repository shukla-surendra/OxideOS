//! OxideOS Shell — minimal userspace shell using fork/exec/waitpid.
//!
//! Features:
//!   - Built-in commands: see `BUILT_IN`
//!   - External commands: any name in the built-in program registry
//!   - Redirects: cmd > file, >> file, < file, 2> file, 2>&1
//!   - Pipelines: cmd1 | cmd2 | ... | cmdN (up to 8 stages)
//!   - Several commands: a; b, a && b, a || b
//!   - Names of files: *.txt, and ~ for the home folder
//!   - Environment variables: $VAR expansion, export VAR=val, VAR=val
//!   - History and Tab (edit.rs)
//!   - Job control: cmd &, Ctrl+Z, jobs, fg N, bg N
//!   - sh -c COMMAND, sh FILE, and commands from a pipe: no prompt, and the exit
//!     status is that of the last command
//!   - Lines that begin with # are comments
#![no_std]
#![no_main]

extern crate alloc;

mod edit;
mod parse;

use alloc::string::String;
use alloc::vec::Vec;
use oxide_rt::{
    arg, argc, exit, fork, exec_argv, sleep_ms, getpid, getpgrp, setpgid, sigaction, sig, SIG_DFL, SIG_IGN,
    print_str, print_bytes, open, read, write, close, dup2, pipe,
    setenv, getenv_bytes, chdir, getcwd, ioctl, Termios,
};
use oxide_rt::ioctl::{TCGETS, TCSETS, TIOCGSID, TIOCSPGRP};

// ── Open-flag constants ────────────────────────────────────────────────────────

const O_WRONLY: u32 = 1;
const O_CREAT:  u32 = 0x40;
const O_TRUNC:  u32 = 0x200;
const O_APPEND: u32 = 0x400;

// ── The terminal ─────────────────────────────────────────────────────────────

/// The settings of the terminal that commands come from. `None`: from a pipe
/// or a file.
fn terminal() -> Option<Termios> {
    let mut t = Termios::zeroed();
    (ioctl(0, TCGETS, &raw mut t as u64) == 0).then_some(t)
}

/// Whether this is a terminal with sessions, as in an SSH login, and not the
/// console. The console handles Ctrl+C itself.
fn has_session() -> bool {
    let mut session = 0i32;
    ioctl(0, TIOCGSID, &raw mut session as u64) == 0
}

/// Say which process group Ctrl+C is for.
fn set_foreground(group: u32) { ioctl(0, TIOCSPGRP, &raw const group as u64); }

/// The next byte of input. `None`: there will be no more.
fn next_byte() -> Option<u8> {
    const EINTR:  i64 = -4;
    const EAGAIN: i64 = -6; // the console doesn't wait
    let mut byte = [0u8];
    loop {
        match read(0, &mut byte) {
            1 => return Some(byte[0]),
            EINTR => {}
            EAGAIN => sleep_ms(10),
            _ => return None,
        }
    }
}

/// What the shell does itself.
pub const BUILT_IN: [&str; 15] = ["bg", "cd", "clear", "echo", "exit", "export", "fg", "help", "history", "jobs", "poweroff", "pwd", "reboot", "run", "shutdown"];

/// Read a line from a pipe or a file. `None`: the end.
fn plain_line(buf: &mut [u8]) -> Option<usize> {
    let mut len = 0;
    loop {
        match next_byte() {
            None if len == 0 => return None,
            None | Some(b'\n') => return Some(len),
            Some(c) => if len < buf.len() { buf[len] = c; len += 1; },
        }
    }
}

// ── Jobs ──────────────────────────────────────────────────────────────────────

/// Programs that run in the background or are stopped. From a terminal, they are a process
/// group with the number of the first one.
struct Job { group: u32, pids: Vec<u32>, name: String, stopped: bool, status: i64 }

/// What `wait4` said: nothing new, stopped, goes on, or ended with a status.
enum News { None, Stopped, GoesOn, Ended(i64) }

const WNOHANG: u64 = 1;
const WUNTRACED: u64 = 2;
const WCONTINUED: u64 = 8;

fn wait_for(pid: u32, options: u64) -> News {
    let mut word = 0u32;
    loop {
        match unsafe { oxide_rt::linux_call(61, [pid as u64, &raw mut word as u64, options, 0, 0, 0]) } {
            0 => return News::None,
            -4 => continue, // EINTR
            ..0 => return News::Ended(1),
            _ => {}
        }
        return match word {
            0xFFFF => News::GoesOn,
            w if w & 0xFF == 0x7F => News::Stopped,
            w if w & 0x7F != 0 => News::Ended(128 + (w & 0x7F) as i64),
            w => News::Ended((w >> 8 & 0xFF) as i64),
        };
    }
}

impl Job {
    fn new(pids: Vec<u32>, name: String) -> Self { Self { group: pids[0], pids, name, stopped: false, status: 0 } }

    /// Note what is new. Returns whether all its programs ended. With `wait`, only then or
    /// when it is stopped.
    fn look(&mut self, wait: bool) -> bool {
        let options = if wait { WUNTRACED } else { WNOHANG | WUNTRACED | WCONTINUED };
        while let Some(&pid) = self.pids.first() {
            match wait_for(pid, options) {
                News::None => return false,
                News::GoesOn => self.stopped = false,
                News::Stopped => { self.stopped = true; return false; }
                // The last one's status counts.
                News::Ended(status) => { self.pids.remove(0); self.status = status; }
            }
        }
        true
    }

    fn go_on(&mut self) {
        self.stopped = false;
        unsafe { oxide_rt::linux_call(62, [-(self.group as i64) as u64, sig::SIGCONT as u64, 0, 0, 0, 0]); }
    }

    fn show(&self, number: usize, state: &str) { print_str(&alloc::format!("[{number}] {}  {state}  {}\n", self.group, self.name)); }
}

/// Wait for a job in front, and keep it if it was stopped.
fn run_in_front(mut job: Job, jobs: &mut Vec<Job>, interactive: bool) {
    let ended = job.look(true);
    if interactive { set_foreground(getpgrp()); }
    // After ^C the prompt begins a line.
    if ended { if interactive && job.status == 130 { print_str("\n"); } return set_status(job.status); }
    set_status(128 + 20); // SIGTSTP
    print_str("\n");
    job.show(jobs.len() + 1, "Stopped");
    jobs.push(job);
}

/// Say which jobs ended since the last time.
fn tell_ended(jobs: &mut Vec<Job>) {
    let mut number = 0;
    jobs.retain_mut(|job| {
        number += 1;
        let ended = job.look(false);
        if ended { job.show(number, "Done"); }
        !ended
    });
}

// ── Variables ─────────────────────────────────────────────────────────────────

/// The exit status of the last command.
static mut STATUS: i32 = 0;

fn set_status(status: i64) { unsafe { STATUS = status as i32 & 0xFF; } }

fn variable(name: &str) -> String { if name == "?" { alloc::format!("{}", unsafe { STATUS }) } else { edit::variable(name) } }

/// Files that the input, output and errors of a command go to, or -1.
#[derive(Clone, Copy)]
struct Io { input: i32, output: i32, errors: i32, joined: bool }

impl Io {
    fn open(line: &parse::Line) -> Result<Io, String> {
        let mut io = Io { input: -1, output: -1, errors: -1, joined: line.joined };
        let made = |file: &Option<(String, bool)>| {
            let Some((path, append)) = file else { return Ok(-1) };
            match open(path, O_WRONLY | O_CREAT | if *append { O_APPEND } else { O_TRUNC }) { fd @ 0.. => Ok(fd), _ => Err(alloc::format!("cannot open '{path}' for writing")) }
        };
        let result = (|| {
            if let Some(path) = &line.input {
                io.input = open(path, 0);
                if io.input < 0 { return Err(alloc::format!("cannot open '{path}'")); }
            }
            io.output = made(&line.output)?;
            io.errors = made(&line.errors)?;
            Ok(())
        })();
        result.inspect_err(|_| io.close()).map(|_| io)
    }

    fn close(&self) { for fd in [self.input, self.output, self.errors] { if fd >= 0 { close(fd); } } }

    /// In the program's process: the first of a pipeline reads the input, the last writes the output.
    fn wire(&self, first: bool, last: bool) {
        if first && self.input >= 0 { dup2(self.input, 0); }
        if last && self.output >= 0 { dup2(self.output, 1); }
        if self.errors >= 0 { dup2(self.errors, 2); } else if self.joined { dup2(1, 2); }
        self.close();
    }
}

/// Become the program that `words` names; ends the process if there is none.
fn show_history() {
    let text = read_file(&edit::history_file()).unwrap_or_default();
    for (i, line) in text.lines().enumerate() { print_str(&alloc::format!("{:5}  {line}\n", i + 1)); }
}

fn exec_words(words: &[String]) -> ! {
    if words[0] == "history" { show_history(); exit(0); }
    exec_argv(&words[0], &words[1..]);
    for part in ["sh: ", &words[0], ": not found\n"] { write(2, part.as_bytes()); }
    if let name @ ("firefox" | "netsurf") = &words[0][..] {
        for part in ["To get it: pkg install ", name, "\n"] { write(2, part.as_bytes()); }
    }
    exit(127);
}

// ── Pipeline executor ─────────────────────────────────────────────────────────
// Runs commands as a pipeline.
//
// If the shell is used from a terminal, every pipeline is a process group of its own, and
// Ctrl+C and Ctrl+Z are for the one that the shell waits for.

const TERMINAL_SIGNALS: [u32; 5] = [sig::SIGINT, sig::SIGQUIT, 20, 21, 22]; // and TSTP, TTIN, TTOU

/// After `fork`, in the child: be in the job's group, whose number is that of
/// the first process (0: this is the first), and heed the keys again.
fn join_job(interactive: bool, group: u32, foreground: bool) {
    if !interactive { return; }
    setpgid(0, group);
    if foreground { set_foreground(if group == 0 { getpid() } else { group }); }
    for signum in TERMINAL_SIGNALS { sigaction(signum, SIG_DFL); }
}

fn run_pipeline(commands: &[Vec<String>], io: Io, jobs: &mut Vec<Job>, interactive: bool, background: bool) {
    let n = commands.len().min(8);
    if n == 0 { return set_status(0); }

    // Allocate n-1 pipes.
    let mut pipe_rd = [-1i32; 7];
    let mut pipe_wr = [-1i32; 7];
    for i in 0..(n - 1) {
        let mut r = -1i32;
        let mut w = -1i32;
        pipe(&mut r, &mut w);
        pipe_rd[i] = r;
        pipe_wr[i] = w;
    }

    let mut children: Vec<u32> = Vec::new();

    for i in 0..n {
        let pid = fork();
        if pid == 0 {
            join_job(interactive, children.first().copied().unwrap_or(0), !background);
            // ── Child: wire stdin/stdout ──────────────────────────────────────
            if i > 0        { dup2(pipe_rd[i - 1], 0); }
            if i < n - 1    { dup2(pipe_wr[i],     1); }

            // Close all pipe ends.
            for j in 0..(n - 1) {
                close(pipe_rd[j]);
                close(pipe_wr[j]);
            }
            io.wire(i == 0, i == n - 1);
            exec_words(&commands[i]);
        } else if pid > 0 {
            children.push(pid as u32);
            // Both do it, as either may run first.
            if interactive { setpgid(pid as u32, children[0]); }
        } else {
            print_str("sh: fork failed\n");
        }
    }

    // Parent: close all pipe ends.
    for i in 0..(n - 1) {
        close(pipe_rd[i]);
        close(pipe_wr[i]);
    }
    io.close();

    if children.is_empty() { return set_status(1); }
    let name = commands.iter().map(|words| words.join(" ")).collect::<Vec<_>>().join(" | ");
    start_job(Job::new(children, name), jobs, interactive, background);
}

fn start_job(job: Job, jobs: &mut Vec<Job>, interactive: bool, background: bool) {
    if !background { return run_in_front(job, jobs, interactive); }
    print_str(&alloc::format!("[{}] {}\n", jobs.len() + 1, job.group));
    jobs.push(job);
    set_status(0);
}

// ── Built-in: help ────────────────────────────────────────────────────────────

fn print_help() {
    print_str("Built-in commands:\n");
    print_str("  echo <text>          print text\n");
    print_str("  cd [dir]             change directory (default $HOME or /)\n");
    print_str("  pwd                  print working directory\n");
    print_str("  export VAR=val       set environment variable\n");
    print_str("  clear                empty the screen\n");
    print_str("  history              what was typed before\n");
    print_str("  jobs                 list background and stopped jobs\n");
    print_str("  fg [N]               bring job N to foreground\n");
    print_str("  bg [N]               let stopped job N go on in the background\n");
    print_str("  help                 this message\n");
    print_str("  poweroff, reboot     switch off or start again, after programs have ended\n");
    print_str("  exit [N]             quit the shell, with exit status N\n");
    print_str("\nExternal programs:\n");
    print_str("  ls cat grep wc head tail sort echo sleep kill touch\n");
    print_str("  ps cp mkdir rm mv wget edit nc date uname whoami hostname oxfetch\n");
    print_str("  passwd adduser deluser usermod su  users and passwords\n");
    print_str("  pkg install NAME     install a program, such as firefox\n");
    print_str("\nKeys:        Tab completes names, Up and Down show older commands\n");
    print_str("Several:     cmd1; cmd2   cmd1 && cmd2   cmd1 || cmd2\n");
    print_str("Pipelines:   cmd1 | cmd2 | cmd3\n");
    print_str("Redirects:   cmd > file   cmd >> file   cmd < file   cmd 2> file   cmd 2>&1\n");
    print_str("Files:       ls *.txt   cd ~\n");
    print_str("Quotes:      \"a b\" or 'a b' is one argument\n");
    print_str("Variables:   export PATH=/bin    echo $HOME $?\n");
    print_str("Background:  sleep 5 &\n");
}

// ── u32 → decimal string ──────────────────────────────────────────────────────

fn fmt_u32(n: u32, buf: &mut [u8; 12]) -> &[u8] {
    if n == 0 { buf[0] = b'0'; return &buf[..1]; }
    let mut tmp = [0u8; 12];
    let mut i = 0usize;
    let mut v = n;
    while v > 0 { tmp[i] = b'0' + (v % 10) as u8; i += 1; v /= 10; }
    for j in 0..i { buf[j] = tmp[i - 1 - j]; }
    &buf[..i]
}

// ── Parse leading integer from ASCII bytes ────────────────────────────────────

fn parse_u32(s: &[u8]) -> Option<u32> {
    let s = {
        let mut start = 0;
        while start < s.len() && s[start] == b' ' { start += 1; }
        &s[start..]
    };
    if s.is_empty() { return None; }
    let mut v = 0u32;
    let mut any = false;
    for &b in s {
        if b < b'0' || b > b'9' { break; }
        v = v * 10 + (b - b'0') as u32;
        any = true;
    }
    if any { Some(v) } else { None }
}

// ── Main entry ────────────────────────────────────────────────────────────────

fn working_directory() -> String {
    let mut buf = [0u8; 160];
    let n = getcwd(&mut buf).max(0) as usize;
    core::str::from_utf8(&buf[..n.min(160)]).unwrap_or("?").into()
}

#[unsafe(no_mangle)]
pub extern "C" fn oxide_main() {
    let mut jobs: Vec<Job> = Vec::new();

    // sh -c COMMAND, maybe among other options, as in `sh -lc COMMAND`.
    let options = (1..argc()).filter_map(arg).take_while(|a| a.starts_with('-')).count();
    if (1..=options).filter_map(arg).any(|a| !a.starts_with("--") && a.contains('c')) {
        let Some(text) = arg(options + 1) else {
            write(2, b"sh: -c needs a command\n");
            exit(2);
        };
        for line in text.lines() { run_line(line, &mut jobs, false); }
        exit(unsafe { STATUS });
    }

    // sh FILE. What it runs gets our input, not the rest of the file.
    if let Some(path) = arg(options + 1) {
        let Some(text) = read_file(path) else {
            for part in ["sh: cannot read ", path, "\n"] { write(2, part.as_bytes()); }
            exit(127);
        };
        for line in text.replace("\\\n", "").lines() { run_line(line, &mut jobs, false); }
        exit(unsafe { STATUS });
    }

    let interactive = terminal().is_some();
    if interactive {
        // Ctrl+C and Ctrl+Z are for the programs. They get the usual again in `join_job`.
        for signum in TERMINAL_SIGNALS { sigaction(signum, SIG_IGN); }
        print_str("\nOxideOS Shell v0.3\n");
        print_str("Type 'help' for available commands.\n\n");
    }

    let (mut line_buf, mut editor) = ([0u8; 1024], interactive.then(edit::Editor::new));
    loop {
        if interactive { tell_ended(&mut jobs); }
        // A program may have changed the settings for good.
        let text = match (terminal(), &mut editor) {
            (Some(settings), Some(editor)) => editor.read(settings),
            _ => plain_line(&mut line_buf).map(|len| String::from_utf8_lossy(&line_buf[..len]).into_owned()),
        };
        let Some(text) = text else { exit(unsafe { STATUS }) };
        if let Some(editor) = &mut editor {
            editor.remember(&text);
        }
        run_line(&text, &mut jobs, interactive);
    }
}

fn read_file(path: &str) -> Option<String> {
    let fd = open(path, 0);
    if fd < 0 { return None; }
    let (mut all, mut part) = (Vec::new(), [0u8; 4096]);
    let end = loop {
        let n = read(fd, &mut part);
        if n <= 0 { break n; }
        all.extend_from_slice(&part[..n as usize]);
    };
    close(fd);
    (end == 0).then(|| String::from_utf8_lossy(&all).into_owned())
}

/// Run one line of commands and note its exit status.
fn run_line(text: &str, jobs: &mut Vec<Job>, interactive: bool) {
    if text.trim_start().starts_with('#') { return; }
    for (when, part) in parse::parts(text) {
        let good = unsafe { STATUS } == 0;
        if match when { parse::When::Always => true, parse::When::Good => good, parse::When::Bad => !good } { run_part(part, jobs, interactive); }
    }
}

/// The files that a word with `*` or `?` stands for, or the word as it was typed.
fn expand(word: String, into: &mut Vec<String>) {
    let special = |w: &str| w.contains([parse::ANY, parse::ONE]);
    if !special(&word) { return into.push(word); }
    fn fits(name: &[char], pattern: &[char]) -> bool {
        match pattern.first() {
            None => name.is_empty(),
            Some(&parse::ANY) => (0..=name.len()).any(|i| fits(&name[i..], &pattern[1..])),
            Some(&c) => name.first().is_some_and(|n| c == parse::ONE || c == *n) && fits(&name[1..], &pattern[1..]),
        }
    }
    // One part of the path after the other
    let mut found: Vec<String> = alloc::vec![String::new()];
    let parts: Vec<&str> = word.split('/').collect();
    for (i, part) in parts.iter().enumerate() {
        let last = i + 1 == parts.len();
        let end = if last { "" } else { "/" };
        if !special(part) { for f in &mut found { f.push_str(part); f.push_str(end); } continue; }
        let pattern: Vec<char> = part.chars().collect();
        found = found.iter().flat_map(|dir| {
            let mut names: Vec<String> = edit::names(if dir.is_empty() { "." } else { dir }).into_iter().filter_map(|n| {
                let name = n.trim_end_matches('/');
                if !last && !n.ends_with('/') || name.starts_with('.') && !part.starts_with('.') { return None; }
                fits(&name.chars().collect::<Vec<_>>(), &pattern).then(|| alloc::format!("{dir}{name}{end}"))
            }).collect();
            names.sort_unstable();
            names
        }).collect();
    }
    if found.is_empty() { found.push(word.replace(parse::ANY, "*").replace(parse::ONE, "?")); }
    into.append(&mut found);
}

fn run_part(text: &str, jobs: &mut Vec<Job>, interactive: bool) {
    let mut line = match parse::parse(text, &variable) {
        Ok(line) => line,
        Err(e) => { for part in ["sh: ", e, "\n"] { write(2, part.as_bytes()); } set_status(2); return; }
    };
    let background = line.background;
    for command in &mut line.commands {
        let words = core::mem::take(command);
        for word in words { expand(word, command); }
        // As in the Terminal of older versions
        if command.len() > 1 && command[0] == "run" { command.remove(0); }
    }
    for (path, _) in line.output.iter_mut().chain(&mut line.errors) { *path = path.replace(parse::ANY, "*").replace(parse::ONE, "?"); }

    let io = match Io::open(&line) {
        Ok(io) => io,
        Err(e) => { for part in ["sh: ", &e, "\n"] { write(2, part.as_bytes()); } return set_status(1); }
    };
    let redir_fd = io.output;

    // ── Pipeline: 2 or more stages → run_pipeline ─────────────────────────
    if line.commands.len() > 1 {
        run_pipeline(&line.commands, io, jobs, interactive, background);
        return;
    }

    // ── Single command ────────────────────────────────────────────────────
    let Some(words) = line.commands.first() else {
        return io.close();
    };
    // NAME=value
    if words.len() == 1 && let Some((name, value)) = words[0].split_once('=')
        && name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        setenv(name, value);
        set_status(0);
        return io.close();
    }
    let cmd = words[0].as_str();
    // What the built-ins get: the words behind the command as one text.
    let args = words[1..].join(" ");
    let args = args.as_str();

    // These built-ins print to fd 1; point it at the redirect target while
    // they run.
    const SAVED_STDOUT: i32 = 31;
    let redirected = redir_fd >= 0 && matches!(cmd, "pwd" | "help" | "history" | "jobs" | "clear");
    let mut had_stdout = false;
    if redirected {
        had_stdout = dup2(1, SAVED_STDOUT) >= 0;
        dup2(redir_fd, 1);
        close(redir_fd);
    }

    let last = unsafe { STATUS };
    set_status(0);
    match cmd {
        "exit" | "quit" => exit(parse_u32(args.as_bytes()).map_or(last, |n| n as i32 & 0xFF)),

        "echo" => {
            if redir_fd >= 0 {
                let b = args.as_bytes();
                let _ = write(redir_fd, b);
                let _ = write(redir_fd, b"\n");
                close(redir_fd);
            } else {
                print_str(args);
                print_str("\n");
            }
        }

        "pwd" => { print_str(&working_directory()); print_str("\n"); }

        // cd [dir]: without an argument, go to $HOME, or / if it is unset.
        "cd" => {
            let mut home = [0u8; 128];
            let target = if args.is_empty() {
                let n = getenv_bytes("HOME", &mut home).max(0) as usize;
                match core::str::from_utf8(&home[..n.min(128)]) {
                    Ok(h) if !h.is_empty() => h,
                    _ => "/",
                }
            } else {
                args
            };
            if chdir(target) < 0 {
                set_status(1);
                for part in ["cd: no such directory: ", target, "\n"] { write(2, part.as_bytes()); }
            }
        }

        "clear" => print_str("\x1b[H\x1b[2J\x1b[3J"),

        "help" => print_help(),

        // Programs get the time to save their work; again: at once.
        "poweroff" | "shutdown" | "reboot" => {
            const RESTART: u64 = 0x0123_4567;
            const OFF: u64 = 0x4321_FEDC;
            let how = if cmd == "reboot" { RESTART } else { OFF };
            if unsafe { oxide_rt::linux_call(169, [0xFEE1_DEAD, 672274793, how, 0, 0, 0]) } < 0 {
                set_status(1);
                write(2, b"this cannot switch the system off\n");
            }
        }

        "history" => show_history(),
        "jobs" => {
            tell_ended(jobs);
            for (i, job) in jobs.iter().enumerate() { job.show(i + 1, if job.stopped { "Stopped" } else { "Running" }); }
        }

        // fg [N], bg [N] — let a job go on, in front or in the background; the last one if no number
        "fg" | "bg" => {
            let n = if args.is_empty() { jobs.len() } else { parse_u32(args.trim_start_matches('%').as_bytes()).unwrap_or(0) as usize };
            if n == 0 || n > jobs.len() {
                write(2, alloc::format!("{cmd}: no such job\n").as_bytes());
                set_status(1);
            } else if cmd == "bg" {
                jobs[n - 1].go_on();
                jobs[n - 1].show(n, "Running");
                set_status(0);
            } else {
                let mut job = jobs.remove(n - 1);
                print_str(&job.name);
                print_str("\n");
                if interactive { set_foreground(job.group); }
                job.go_on();
                run_in_front(job, jobs, interactive);
            }
        }

        // export VAR=val  or  export VAR (no value → empty string)
        "export" => {
            if let Some(eq) = args.find('=') {
                let key = args[..eq].trim();
                let val = args[eq + 1..].trim();
                setenv(key, val);
            } else if !args.is_empty() {
                // export VAR with no value: no-op (already set or unset)
            }
        }

        // External program: fork → exec → wait (or background).
        _ => {
            let pid = fork();
            if pid == 0 {
                join_job(interactive, 0, !background);
                io.wire(true, true);
                exec_words(words);
            } else if pid > 0 {
                io.close();
                if interactive { setpgid(pid as u32, 0); }
                start_job(Job::new(alloc::vec![pid as u32], words.join(" ")), jobs, interactive, background);
            } else {
                io.close();
                print_str("sh: fork failed\n");
                set_status(1);
            }
        }
    }

    if redirected {
        // With no fd 1 entry to restore, closing it goes back to the console.
        if had_stdout { dup2(SAVED_STDOUT, 1); close(SAVED_STDOUT); } else { close(1); }
    } else if redir_fd >= 0 && matches!(cmd, "cd" | "export" | "fg" | "bg") {
        // Built-ins with no output to redirect.
        close(redir_fd);
    }
    if BUILT_IN.contains(&cmd) { for fd in [io.input, io.errors] { if fd >= 0 { close(fd); } } }
}
