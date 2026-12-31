//! OxideOS Shell — minimal userspace shell using fork/exec/waitpid.
//!
//! Features:
//!   - Built-in commands: echo, cd, pwd, clear, help, export, jobs, fg, exit
//!   - External commands: any name in the built-in program registry
//!   - Output redirects: cmd > file, cmd >> file
//!   - Pipelines: cmd1 | cmd2 | ... | cmdN (up to 8 stages)
//!   - Environment variables: $VAR expansion, export VAR=val
//!   - Job control: cmd &, jobs, fg N
//!   - sh -c COMMAND, sh FILE, and commands from a pipe: no prompt, and the exit
//!     status is that of the last command
//!   - Lines that begin with # are comments
#![no_std]
#![no_main]

extern crate alloc;

mod parse;

use alloc::string::String;
use alloc::vec::Vec;
use oxide_rt::{
    arg, argc, exit, fork, waitpid, exec_argv, sleep_ms, getpid, getpgrp, setpgid, sigaction, sig, SIG_DFL, SIG_IGN,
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

/// Read a line from the terminal, which has the settings `cooked`, and show
/// what is typed. `None`: the end.
fn edit_line(buf: &mut [u8], cooked: Termios) -> Option<usize> {
    const ISIG_ICANON_ECHO_IEXTEN: u32 = 0x1 | 0x2 | 0x8 | 0x8000;
    const VTIME: usize = 5;
    const VMIN:  usize = 6;
    let mut raw = cooked;
    raw.c_lflag &= !ISIG_ICANON_ECHO_IEXTEN;
    raw.c_cc[VMIN]  = 1;
    raw.c_cc[VTIME] = 0;
    ioctl(0, TCSETS, &raw const raw as u64);
    let line = edit(buf);
    ioctl(0, TCSETS, &raw const cooked as u64); // for the programs
    line
}

fn edit(buf: &mut [u8]) -> Option<usize> {
    let session = has_session();
    let mut len = 0usize;
    loop {
        let c = next_byte()?;
        match c {
            b'\n' | b'\r' => {
                print_str("\n");
                break;
            }
            3 if session => { print_str("^C\n"); return Some(0); }
            4 if session && len == 0 => { print_str("\n"); return None; }
            8 | 127 => {
                if len > 0 {
                    len -= 1;
                    print_str("\x08 \x08");
                }
            }
            c if c >= 32 && len < buf.len() - 1 => {
                buf[len] = c;
                len += 1;
                print_bytes(core::slice::from_ref(&c));
            }
            _ => {}
        }
    }
    Some(len)
}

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

// ── Job table ─────────────────────────────────────────────────────────────────

const MAX_JOBS: usize = 8;

struct JobTable {
    pids:  [u32; MAX_JOBS],
    names: [[u8; 32]; MAX_JOBS],
    nlens: [u8; MAX_JOBS],
    count: usize,
}

impl JobTable {
    const fn new() -> Self {
        Self {
            pids:  [0; MAX_JOBS],
            names: [[0u8; 32]; MAX_JOBS],
            nlens: [0; MAX_JOBS],
            count: 0,
        }
    }

    fn add(&mut self, pid: u32, name: &[u8]) -> usize {
        if self.count >= MAX_JOBS { return 0; }
        let idx = self.count;
        self.pids[idx] = pid;
        let n = name.len().min(31);
        self.names[idx][..n].copy_from_slice(&name[..n]);
        self.nlens[idx] = n as u8;
        self.count += 1;
        idx + 1 // 1-based job number
    }

    fn remove_pid(&mut self, pid: u32) {
        for i in 0..self.count {
            if self.pids[i] == pid {
                // Shift remaining jobs down.
                for j in i..self.count - 1 {
                    self.pids[j]  = self.pids[j + 1];
                    self.names[j] = self.names[j + 1];
                    self.nlens[j] = self.nlens[j + 1];
                }
                self.count -= 1;
                return;
            }
        }
    }

    fn get_by_num(&self, n: usize) -> Option<u32> {
        if n == 0 || n > self.count { return None; }
        Some(self.pids[n - 1])
    }
}

// ── Variables ─────────────────────────────────────────────────────────────────

/// The exit status of the last command.
static mut STATUS: i32 = 0;

fn set_status(status: i64) { unsafe { STATUS = status as i32 & 0xFF; } }

fn variable(name: &str) -> String {
    if name == "?" { return alloc::format!("{}", unsafe { STATUS }); }
    let mut buf = [0u8; 256];
    let n = getenv_bytes(name, &mut buf).clamp(0, 256) as usize;
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

/// Become the program that `words` names; ends the process if there is none.
fn exec_words(words: &[String]) -> ! {
    exec_argv(&words[0], &words[1..]);
    for part in ["sh: ", &words[0], ": not found\n"] { write(2, part.as_bytes()); }
    if let name @ ("firefox" | "netsurf") = &words[0][..] {
        for part in ["To get it: pkg install ", name, "\n"] { write(2, part.as_bytes()); }
    }
    exit(127);
}

// ── Pipeline executor ─────────────────────────────────────────────────────────
// Runs commands as a pipeline.
// If `final_out_fd >= 0` it replaces stdout of the last stage.
//
// With `jobs`, the shell is used from a terminal: every pipeline is a process
// group of its own, and Ctrl+C is for the one that the shell waits for.

/// After `fork`, in the child: be in the job's group, whose number is that of
/// the first process (0: this is the first), and stop for Ctrl+C.
fn join_job(jobs: bool, group: u32, foreground: bool) {
    if !jobs { return; }
    setpgid(0, group);
    if foreground { set_foreground(if group == 0 { getpid() } else { group }); }
    for signum in [sig::SIGINT, sig::SIGQUIT] { sigaction(signum, SIG_DFL); }
}

fn run_pipeline(commands: &[Vec<String>], final_out_fd: i32, jobs: bool) -> i64 {
    let n = commands.len().min(8);
    if n == 0 { return 0; }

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

    let mut child_pids = [0u32; 8];

    for i in 0..n {
        let pid = fork();
        if pid == 0 {
            join_job(jobs, child_pids[0], true);
            // ── Child: wire stdin/stdout ──────────────────────────────────────
            if i > 0        { dup2(pipe_rd[i - 1], 0); }
            if i < n - 1    { dup2(pipe_wr[i],     1); }
            else if final_out_fd >= 0 { dup2(final_out_fd, 1); }

            // Close all pipe ends.
            for j in 0..(n - 1) {
                close(pipe_rd[j]);
                close(pipe_wr[j]);
            }
            if final_out_fd >= 0 { close(final_out_fd); }

            exec_words(&commands[i]);
        } else if pid > 0 {
            child_pids[i] = pid as u32;
            // Both do it, as either may run first.
            if jobs { setpgid(pid as u32, child_pids[0]); }
        } else {
            print_str("sh: fork failed\n");
        }
    }

    // Parent: close all pipe ends.
    for i in 0..(n - 1) {
        close(pipe_rd[i]);
        close(pipe_wr[i]);
    }
    if final_out_fd >= 0 { close(final_out_fd); }

    // Wait for all children. The last one's status counts.
    let mut status = 1;
    for i in 0..n {
        status = if child_pids[i] > 0 { waitpid(child_pids[i]) } else { 1 };
    }
    if jobs { set_foreground(getpgrp()); }
    status
}

// ── Built-in: help ────────────────────────────────────────────────────────────

fn print_help() {
    print_str("Built-in commands:\n");
    print_str("  echo <text>          print text\n");
    print_str("  cd [dir]             change directory (default $HOME or /)\n");
    print_str("  pwd                  print working directory\n");
    print_str("  export VAR=val       set environment variable\n");
    print_str("  clear                scroll screen\n");
    print_str("  jobs                 list background jobs\n");
    print_str("  fg [N]               bring job N to foreground\n");
    print_str("  help                 this message\n");
    print_str("  poweroff, reboot     switch off or start again, after programs have ended\n");
    print_str("  exit [N]             quit the shell, with exit status N\n");
    print_str("\nExternal programs:\n");
    print_str("  ls cat grep wc head tail sort echo sleep kill touch\n");
    print_str("  ps cp mkdir rm mv wget edit nc filemanager terminal\n");
    print_str("\nPipelines:   cmd1 | cmd2 | cmd3\n");
    print_str("Redirects:   cmd > file   cmd >> file\n");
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
    let mut jobs = JobTable::new();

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
        // Ctrl+C is for the programs. They get the usual again in `join_job`.
        for signum in [sig::SIGINT, sig::SIGQUIT] { sigaction(signum, SIG_IGN); }
        print_str("\nOxideOS Shell v0.3\n");
        print_str("Type 'help' for available commands.\n\n");
    }

    let mut line_buf = [0u8; 1024];
    loop {
        // Prompt: the working directory, which `cd` changes.
        if interactive {
            print_str(&working_directory());
            print_str(" $ ");
        }
        // A program may have changed the settings for good.
        let line = match terminal() {
            Some(settings) if interactive => edit_line(&mut line_buf, settings),
            _ => plain_line(&mut line_buf),
        };
        let Some(len) = line else { exit(unsafe { STATUS }) };
        let text = String::from_utf8_lossy(&line_buf[..len]);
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
fn run_line(text: &str, jobs: &mut JobTable, interactive: bool) {
    if text.trim_start().starts_with('#') { return; }
    let line = match parse::parse(text, &variable) {
        Ok(line) => line,
        Err(e) => { for part in ["sh: ", e, "\n"] { write(2, part.as_bytes()); } set_status(2); return; }
    };
    let background = line.background;

    // Open the redirect file if any (applies to last pipeline stage).
    let redir_fd: i32 = if let Some((path, append)) = &line.output {
        let flags = O_WRONLY | O_CREAT | if *append { O_APPEND } else { O_TRUNC };
        let fd = open(path, flags);
        if fd < 0 {
            for part in ["sh: cannot open '", path, "' for writing\n"] { write(2, part.as_bytes()); }
            set_status(1);
            return;
        }
        fd
    } else {
        -1
    };

    // ── Pipeline: 2 or more stages → run_pipeline ─────────────────────────
    if line.commands.len() > 1 {
        set_status(run_pipeline(&line.commands, redir_fd, interactive));
        return;
    }

    // ── Single command ────────────────────────────────────────────────────
    let Some(words) = line.commands.first() else {
        if redir_fd >= 0 { close(redir_fd); }
        return;
    };
    let cmd = words[0].as_str();
    // What the built-ins get: the words behind the command as one text.
    let args = words[1..].join(" ");
    let args = args.as_str();

    // These built-ins print to fd 1; point it at the redirect target while
    // they run.
    const SAVED_STDOUT: i32 = 31;
    let redirected = redir_fd >= 0 && matches!(cmd, "pwd" | "help" | "jobs" | "clear");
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

        "clear" => { for _ in 0..50usize { print_str("\n"); } }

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

        // jobs — list background jobs
        "jobs" => {
            if jobs.count == 0 {
                print_str("(no background jobs)\n");
            } else {
                for i in 0..jobs.count {
                    let mut nbuf = [0u8; 12];
                    let jn = fmt_u32((i + 1) as u32, &mut nbuf);
                    let mut pbuf = [0u8; 12];
                    let pn = fmt_u32(jobs.pids[i], &mut pbuf);
                    print_str("[");
                    print_bytes(jn);
                    print_str("] ");
                    print_bytes(pn);
                    print_str("  ");
                    print_bytes(&jobs.names[i][..jobs.nlens[i] as usize]);
                    print_str("\n");
                }
            }
        }

        // fg [N] — wait for background job N (default: last job)
        "fg" => {
            let jnum = if args.is_empty() {
                jobs.count
            } else {
                parse_u32(args.as_bytes()).unwrap_or(0) as usize
            };
            match jobs.get_by_num(jnum) {
                Some(pid) => {
                    let mut nbuf = [0u8; 12];
                    let pn = fmt_u32(pid, &mut nbuf);
                    print_str("fg: pid ");
                    print_bytes(pn);
                    print_str("\n");
                    if interactive { set_foreground(pid); }
                    set_status(waitpid(pid));
                    if interactive { set_foreground(getpgrp()); }
                    jobs.remove_pid(pid);
                }
                None => {
                    print_str("fg: no such job\n");
                    set_status(1);
                }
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

        // External program: fork → exec → waitpid (or background).
        prog => {
            let pid = fork();
            if pid == 0 {
                join_job(interactive, 0, !background);
                if redir_fd >= 0 { dup2(redir_fd, 1); close(redir_fd); }
                exec_words(words);
            } else if pid > 0 {
                if redir_fd >= 0 { close(redir_fd); }
                if interactive { setpgid(pid as u32, 0); }
                if background {
                    let jn = jobs.add(pid as u32, prog.as_bytes());
                    let mut nbuf1 = [0u8; 12];
                    let mut nbuf2 = [0u8; 12];
                    print_str("[");
                    print_bytes(fmt_u32(jn as u32, &mut nbuf1));
                    print_str("] ");
                    print_bytes(fmt_u32(pid as u32, &mut nbuf2));
                    print_str("\n");
                } else {
                    set_status(waitpid(pid as u32));
                    if interactive { set_foreground(getpgrp()); }
                }
            } else {
                if redir_fd >= 0 { close(redir_fd); }
                print_str("sh: fork failed\n");
                set_status(1);
            }
        }
    }

    if redirected {
        // With no fd 1 entry to restore, closing it goes back to the console.
        if had_stdout { dup2(SAVED_STDOUT, 1); close(SAVED_STDOUT); } else { close(1); }
    } else if redir_fd >= 0 && matches!(cmd, "cd" | "export" | "fg") {
        // Built-ins with no output to redirect.
        close(redir_fd);
    }
}
