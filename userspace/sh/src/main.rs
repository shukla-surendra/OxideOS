//! OxideOS Shell — minimal userspace shell using fork/exec/waitpid.
//!
//! Features:
//!   - Built-in commands: echo, cd, pwd, clear, help, export, jobs, fg, exit
//!   - External commands: any name in the built-in program registry
//!   - Output redirects: cmd > file, cmd >> file
//!   - Pipelines: cmd1 | cmd2 | ... | cmdN (up to 8 stages)
//!   - Environment variables: $VAR expansion, export VAR=val
//!   - Job control: cmd &, jobs, fg N
#![no_std]
#![no_main]

use oxide_rt::{
    exit, fork, waitpid, exec_args, getchar, sleep_ms,
    print_str, print_bytes, open, write, close, dup2, pipe,
    setenv, getenv_bytes, chdir, getcwd,
};

// ── Open-flag constants ────────────────────────────────────────────────────────

const O_WRONLY: u32 = 1;
const O_CREAT:  u32 = 0x40;
const O_TRUNC:  u32 = 0x200;
const O_APPEND: u32 = 0x400;

// ── Blocking getchar ─────────────────────────────────────────────────────────

fn getchar_blocking() -> u8 {
    loop {
        if let Some(c) = getchar() { return c; }
        sleep_ms(10);
    }
}

// ── Read one line from stdin, echoing each character ─────────────────────────

fn readline(buf: &mut [u8]) -> usize {
    let mut len = 0usize;
    loop {
        let c = getchar_blocking();
        match c {
            b'\n' | b'\r' => {
                print_str("\n");
                break;
            }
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
    len
}

// ── Byte-slice helpers ────────────────────────────────────────────────────────

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.len() > haystack.len() { return None; }
    for i in 0..=(haystack.len() - needle.len()) {
        if &haystack[i..i + needle.len()] == needle { return Some(i); }
    }
    None
}
fn find_byte(haystack: &[u8], b: u8) -> Option<usize> {
    haystack.iter().position(|&x| x == b)
}
fn trim_bytes(s: &[u8]) -> &[u8] {
    let s = if let Some(i) = s.iter().position(|&b| b != b' ' && b != b'\t') { &s[i..] } else { s };
    let end = s.iter().rposition(|&b| b != b' ' && b != b'\t').map(|i| i + 1).unwrap_or(0);
    &s[..end]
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

// ── Redirect parser ───────────────────────────────────────────────────────────

fn parse_redirect(line: &[u8]) -> (&[u8], Option<(bool, &[u8])>) {
    if let Some(pos) = find_bytes(line, b">>") {
        let before = trim_bytes(&line[..pos]);
        let after  = trim_bytes(&line[pos + 2..]);
        return (before, Some((true, after)));
    }
    if let Some(pos) = find_byte(line, b'>') {
        let before = trim_bytes(&line[..pos]);
        let after  = trim_bytes(&line[pos + 1..]);
        return (before, Some((false, after)));
    }
    (line, None)
}

// ── Variable expansion ────────────────────────────────────────────────────────
// Replaces $VAR occurrences with the value from the env store.
// Works on raw byte slices; output written to `out`, returns bytes written.

fn expand_vars(input: &[u8], out: &mut [u8; 512]) -> usize {
    let mut i = 0usize;
    let mut o = 0usize;
    while i < input.len() && o < out.len() - 1 {
        if input[i] == b'$' {
            // Find end of variable name (alphanumeric + _).
            let start = i + 1;
            let mut end = start;
            while end < input.len() && (input[end].is_ascii_alphanumeric() || input[end] == b'_') {
                end += 1;
            }
            if end > start {
                let varname = &input[start..end];
                let mut vbuf = [0u8; 256];
                let key_str = match core::str::from_utf8(varname) { Ok(s) => s, Err(_) => { i += 1; continue; } };
                let n = getenv_bytes(key_str, &mut vbuf);
                if n > 0 {
                    let n = n as usize;
                    let copy = n.min(out.len() - 1 - o);
                    out[o..o + copy].copy_from_slice(&vbuf[..copy]);
                    o += copy;
                }
                i = end;
                continue;
            }
        }
        out[o] = input[i];
        o += 1;
        i += 1;
    }
    o
}

// ── Pipeline split ────────────────────────────────────────────────────────────
// Splits `line` on '|' into up to 8 trimmed segments.
// Returns the number of segments found.

fn split_pipes<'a>(line: &'a [u8], segs: &mut [&'a [u8]; 8]) -> usize {
    let mut n = 0usize;
    let mut rest = line;
    loop {
        if n >= 8 { break; }
        match find_byte(rest, b'|') {
            Some(pos) => {
                segs[n] = trim_bytes(&rest[..pos]);
                n += 1;
                rest = &rest[pos + 1..];
            }
            None => {
                segs[n] = trim_bytes(rest);
                n += 1;
                break;
            }
        }
    }
    n
}

// ── Pipeline executor ─────────────────────────────────────────────────────────
// Runs a slice of command segments as a pipeline.
// If `final_out_fd >= 0` it replaces stdout of the last stage.

fn run_pipeline(segs: &[&[u8]], final_out_fd: i32) {
    let n = segs.len();
    if n == 0 { return; }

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

            // Parse and exec this segment.
            let seg = segs[i];
            if seg.is_empty() { exit(0); }
            let seg_str = match core::str::from_utf8(seg) { Ok(s) => s.trim(), Err(_) => exit(1) };
            if seg_str.is_empty() { exit(0); }
            let (prog, args) = match seg_str.find(' ') {
                Some(idx) => (seg_str[..idx].trim(), seg_str[idx + 1..].trim()),
                None      => (seg_str, ""),
            };
            exec_args(prog, args);
            print_str("sh: ");
            print_str(prog);
            print_str(": not found\n");
            exit(127);
        } else if pid > 0 {
            child_pids[i] = pid as u32;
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

    // Wait for all children.
    for i in 0..n {
        if child_pids[i] > 0 { waitpid(child_pids[i]); }
    }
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
    print_str("  exit                 quit the shell\n");
    print_str("\nExternal programs:\n");
    print_str("  ls cat grep wc head tail sort echo sleep kill touch\n");
    print_str("  ps cp mkdir rm mv wget edit nc filemanager terminal\n");
    print_str("\nPipelines:   cmd1 | cmd2 | cmd3\n");
    print_str("Redirects:   cmd > file   cmd >> file\n");
    print_str("Variables:   export PATH=/bin    echo $HOME\n");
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

#[unsafe(no_mangle)]
pub extern "C" fn oxide_main() {
    print_str("\nOxideOS Shell v0.3\n");
    print_str("Type 'help' for available commands.\n\n");

    let mut line_buf   = [0u8; 256];
    let mut expand_buf = [0u8; 512];
    let mut cwd_buf    = [0u8; 160];
    let mut jobs       = JobTable::new();

    loop {
        // Prompt: the working directory, which `cd` changes.
        let n = getcwd(&mut cwd_buf).max(0) as usize;
        let cwd = core::str::from_utf8(&cwd_buf[..n]).unwrap_or("?");
        print_str(cwd);
        print_str(" $ ");

        let len = readline(&mut line_buf);
        if len == 0 { continue; }

        let raw_bytes = &line_buf[..len];

        // ── Detect trailing '&' (before redirect parsing) ─────────────────────
        let (raw_bytes, background) = {
            let trimmed = trim_bytes(raw_bytes);
            if trimmed.last() == Some(&b'&') {
                (&trimmed[..trimmed.len() - 1], true)
            } else {
                (trimmed, false)
            }
        };

        // ── Redirect parsing ──────────────────────────────────────────────────
        let (cmd_bytes_raw, redir) = parse_redirect(raw_bytes);

        // ── Variable expansion ────────────────────────────────────────────────
        let exp_len = expand_vars(cmd_bytes_raw, &mut expand_buf);
        let cmd_bytes = &expand_buf[..exp_len];

        // ── Pipeline split ────────────────────────────────────────────────────
        let mut pipe_segs: [&[u8]; 8] = [b""; 8];
        let n_segs = split_pipes(cmd_bytes, &mut pipe_segs);

        // Open the redirect file if any (applies to last pipeline stage).
        let redir_fd: i32 = if let Some((append, path_bytes)) = redir {
            let path_str = match core::str::from_utf8(path_bytes) {
                Ok(s) => s.trim(),
                Err(_) => { print_str("sh: bad redirect path\n"); continue; }
            };
            let flags = O_WRONLY | O_CREAT | if append { O_APPEND } else { O_TRUNC };
            let fd = open(path_str, flags);
            if fd < 0 {
                print_str("sh: cannot open '"); print_str(path_str); print_str("' for writing\n");
                continue;
            }
            fd as i32
        } else {
            -1
        };

        // ── Pipeline: 2 or more stages → run_pipeline ─────────────────────────
        if n_segs > 1 {
            run_pipeline(&pipe_segs[..n_segs], redir_fd);
            line_buf[..len].fill(0);
            expand_buf[..exp_len].fill(0);
            continue;
        }

        // ── Single command ────────────────────────────────────────────────────
        let line = match core::str::from_utf8(pipe_segs[0]) {
            Ok(s)  => s.trim(),
            Err(_) => continue,
        };
        if line.is_empty() { if redir_fd >= 0 { close(redir_fd); } continue; }

        let (cmd, args) = match line.find(' ') {
            Some(i) => (line[..i].trim(), line[i + 1..].trim()),
            None    => (line, ""),
        };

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

        match cmd {
            "exit" | "quit" => exit(0),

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

            "pwd" => { print_str(cwd); print_str("\n"); }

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
                    for part in ["cd: no such directory: ", target, "\n"] { write(2, part.as_bytes()); }
                }
            }

            "clear" => { for _ in 0..50usize { print_str("\n"); } }

            "help" => print_help(),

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
                        waitpid(pid);
                        jobs.remove_pid(pid);
                    }
                    None => {
                        print_str("fg: no such job\n");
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

            _ if cmd.is_empty() => {
                if redir_fd >= 0 { close(redir_fd); }
            }

            // External program: fork → exec → waitpid (or background).
            prog => {
                let pid = fork();
                if pid == 0 {
                    if redir_fd >= 0 { dup2(redir_fd, 1); close(redir_fd); }
                    exec_args(prog, args);
                    print_str("sh: "); print_str(prog); print_str(": not found\n");
                    exit(127);
                } else if pid > 0 {
                    if redir_fd >= 0 { close(redir_fd); }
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
                        waitpid(pid as u32);
                    }
                } else {
                    if redir_fd >= 0 { close(redir_fd); }
                    print_str("sh: fork failed\n");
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

        line_buf[..len].fill(0);
        expand_buf[..exp_len].fill(0);
    }
}
