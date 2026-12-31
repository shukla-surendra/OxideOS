//! Containers: `/var/lib/oci/containers/<name>/` has `root`, the files;
//! `settings`, how it is run; `log`, what it wrote in the background; and
//! `state`, how it ended. Whether one is running the kernel knows.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use oxide_archive::files;
use oxide_rt::{self as rt, println};
use serde_json::Value;

use crate::image::{self, Image};
use crate::registry::{self, Reference};
use crate::sys;

pub const CONTAINERS: &str = "/var/lib/oci/containers";
const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
const SIGTERM: u32 = 15;
const SIGKILL: u32 = 9;

/// How a container is run. Kept as lines of a key and values between tabs.
#[derive(Default)]
pub struct Settings {
    pub image: String,
    pub command: Vec<String>,
    pub env: Vec<String>,
    /// Outside, inside.
    pub ports: Vec<(u16, u16)>,
    pub mounts: Vec<(String, String)>,
    pub dir: String,
    pub user: String,
    pub stop_signal: u32,
    /// Start it again when it ends.
    pub restart: bool,
    /// The most memory it may use, in bytes; 0 is no limit.
    pub memory: u64,
}

impl Settings {
    fn to_text(&self) -> String {
        let mut out = format!("image\t{}\ndir\t{}\nuser\t{}\nstop\t{}\nrestart\t{}\n", self.image, self.dir, escape(&self.user), self.stop_signal, self.restart);
        if self.memory != 0 { out.push_str(&format!("memory\t{}\n", self.memory)); }
        for c in &self.command { out.push_str(&format!("command\t{}\n", escape(c))); }
        for e in &self.env { out.push_str(&format!("env\t{}\n", escape(e))); }
        for (o, i) in &self.ports { out.push_str(&format!("port\t{o}\t{i}\n")); }
        for (f, t) in &self.mounts { out.push_str(&format!("mount\t{f}\t{t}\n")); }
        out
    }

    fn from_text(text: &str) -> Self {
        let mut s = Self::default();
        for line in text.lines() {
            let Some((key, value)) = line.split_once('\t') else { continue };
            match key {
                "image" => s.image = value.into(),
                "dir" => s.dir = value.into(),
                "user" => s.user = unescape(value),
                "stop" => s.stop_signal = value.parse().unwrap_or(SIGTERM),
                "memory" => s.memory = value.parse().unwrap_or(0),
                "restart" => s.restart = value == "true",
                "command" => s.command.push(unescape(value)),
                "env" => s.env.push(unescape(value)),
                "port" => if let Some((o, i)) = value.split_once('\t') && let (Ok(o), Ok(i)) = (o.parse(), i.parse()) { s.ports.push((o, i)); },
                "mount" => if let Some((f, t)) = value.split_once('\t') { s.mounts.push((f.into(), t.into())); },
                _ => {}
            }
        }
        s
    }

    /// Fill in what the image says and the user did not.
    pub fn add_image(&mut self, config: &str, entrypoint: Option<String>) -> Result<(), String> {
        let json = registry::parse(config.as_bytes())?;
        let config = &json["config"];
        let list = |v: &Value| v.as_array().into_iter().flatten().filter_map(|s| s.as_str()).map(String::from).collect::<Vec<_>>();
        let mut command = match &entrypoint { Some(e) => alloc::vec![e.clone()], None => list(&config["Entrypoint"]) };
        // The image's own arguments are for its own program.
        if self.command.is_empty() && entrypoint.is_none() { self.command = list(&config["Cmd"]); }
        command.append(&mut self.command);
        self.command = command;
        if self.command.is_empty() { return Err(format!("{} does not say what to run; add a command", self.image)); }
        let mut env = list(&config["Env"]);
        env.append(&mut self.env);
        self.env = env;
        if self.dir.is_empty() { self.dir = config["WorkingDir"].as_str().filter(|d| !d.is_empty()).unwrap_or("/").into(); }
        if self.user.is_empty() { self.user = config["User"].as_str().unwrap_or("").into(); }
        self.stop_signal = signal_number(config["StopSignal"].as_str().unwrap_or(""));
        Ok(())
    }
}

fn signal_number(name: &str) -> u32 {
    match name.trim_start_matches("SIG") {
        "HUP" => 1, "INT" => 2, "QUIT" => 3, "KILL" => 9, "USR1" => 10, "USR2" => 12, "WINCH" => 28,
        n => n.parse().ok().filter(|n| (1..=64).contains(n)).unwrap_or(SIGTERM),
    }
}

fn escape(text: &str) -> String { text.replace('\\', "\\\\").replace('\n', "\\n") }
fn unescape(text: &str) -> String {
    let (mut out, mut chars) = (String::new(), text.chars());
    while let Some(c) = chars.next() {
        out.push(match c { '\\' => if chars.next() == Some('n') { '\n' } else { '\\' }, c => c });
    }
    out
}

pub struct Container { pub name: String, dir: String }

impl Container {
    fn at(name: &str) -> Self { Self { name: name.into(), dir: format!("{CONTAINERS}/{name}") } }

    pub fn find(name: &str) -> Result<Self, String> {
        let c = Self::at(name);
        if valid_name(name) && files::exists(&format!("{}/settings", c.dir)) { Ok(c) } else { Err(format!("there is no container {name}")) }
    }

    pub fn all() -> Vec<Self> { sys::list(CONTAINERS).iter().filter_map(|(name, _)| Self::find(name).ok()).collect() }

    /// Make one with the files of `image`.
    pub fn create(name: Option<&str>, image: &Image, settings: &Settings) -> Result<Self, String> {
        let name = match name {
            Some(n) if !valid_name(n) => return Err(format!("{n} cannot be a name: use letters, digits, - and _")),
            Some(n) => n.to_string(),
            None => free_name(&settings.image),
        };
        let c = Self::at(&name);
        if files::exists(&c.dir) { return Err(format!("there is a container {name} already; remove it with: oci rm {name}")); }
        files::make_dirs(&c.root())?;
        sys::chown(&c.root(), 0, 0);
        let result = image::copy_tree(&image.root(), &c.root())
            .and_then(|()| files::replace(&c.file("settings"), &settings.to_text()));
        if let Err(e) = result { sys::remove_all(&c.dir); return Err(e); }
        Ok(c)
    }

    pub fn root(&self) -> String { format!("{}/root", self.dir) }
    fn file(&self, name: &str) -> String { format!("{}/{name}", self.dir) }
    pub fn settings(&self) -> Result<Settings, String> { files::read_text(&self.file("settings")).map(|t| Settings::from_text(&t)) }
    pub fn running(&self) -> Option<i64> { sys::running(&self.root()) }
    pub fn log(&self) -> String { self.file("log") }

    pub fn status(&self) -> String {
        if let Some(pid) = self.running() { return format!("running, pid {pid}, 10.88.0.{}", sys::address(&self.root())); }
        match files::read_text(&self.file("state")) { Ok(s) if !s.is_empty() => s.trim_end().into(), _ => "not running".into() }
    }

    pub fn remove(&self) -> Result<(), String> {
        if self.running().is_some() { return Err(format!("{} is running; stop it first: oci stop {}", self.name, self.name)); }
        sys::remove_all(&self.dir);
        Ok(())
    }

    /// Run it in this terminal, and return its exit status.
    pub fn run(&self) -> Result<i64, String> {
        rt::unlink(&self.file("stopped"));
        let settings = self.settings()?;
        let status = in_terminal(|| self.become_first(&settings))?;
        self.note(status);
        Ok(status)
    }

    /// Run it in the background. A process of ours stays with it, which keeps
    /// what it writes and starts it again if that is wanted.
    pub fn start(&self) -> Result<(), String> {
        if self.running().is_some() { return Err(format!("{} is running already", self.name)); }
        let settings = self.settings()?;
        rt::unlink(&self.file("stopped"));
        rt::unlink(&self.file("state"));
        match rt::fork() {
            0 => self.watch(&settings),
            p if p < 0 => return Err("cannot start a process".into()),
            _ => {}
        }
        // Did it start, and not end at once?
        for _ in 0..100 {
            rt::sleep_ms(20);
            if self.running().is_some() || files::exists(&self.file("state")) { break; }
        }
        rt::sleep_ms(300);
        if self.running().is_none() { return Err(format!("{} has ended already ({}); see: oci logs {}", self.name, self.status(), self.name)); }
        Ok(())
    }

    fn watch(&self, settings: &Settings) -> ! {
        const APPEND: u32 = 0x1 | 0x40 | 0x400;
        sys::new_session();
        let (nothing, log) = (rt::open("/dev/null", 0), rt::open(&self.log(), APPEND));
        rt::dup2(nothing, 0);
        for fd in [1, 2] { rt::dup2(log, fd); }
        for fd in [nothing, log] { if fd > 2 { rt::close(fd); } }
        let mut wait = 1000;
        loop {
            let begun = rt::unix_time().unwrap_or(0);
            let status = match rt::fork() {
                0 => { rt::setpgid(0, 0); self.become_first(settings) }
                pid if pid > 0 => rt::waitpid(pid as u32),
                _ => 1,
            };
            self.note(status);
            if !settings.restart || files::exists(&self.file("stopped")) { rt::exit(0); }
            // One that fails at once is not tried all the time.
            wait = if rt::unix_time().unwrap_or(0) > begun + 10 { 1000 } else { (wait * 2).min(60_000) };
            let why = files::read_text(&self.file("state")).ok().filter(|t| t.contains("memory")).map_or("", |_| " (out of memory)");
            println!("oci: {} ended with status {status}{why}; starting it again in {} seconds", self.name, wait / 1000);
            for _ in 0..wait / 500 {
                rt::sleep_ms(500);
                if files::exists(&self.file("stopped")) || !files::exists(&self.dir) { rt::exit(0); }
            }
        }
    }

    fn note(&self, status: i64) {
        let why = if sys::lacked_memory(&self.root()) && status == 128 + SIGKILL as i64 { ", out of memory" } else { "" };
        let _ = files::replace(&self.file("state"), &format!("ended, status {status}{why}\n"));
    }

    /// Is it to run whenever the system does, and was not stopped by the user?
    pub fn starts_at_boot(&self) -> bool {
        let mark = self.file("stopped");
        let by_user = files::exists(&mark) && files::read_text(&mark).is_ok_and(|t| t.is_empty());
        self.settings().is_ok_and(|s| s.restart) && !by_user
    }

    /// Whether `oci stop --all` has something to do.
    pub fn is_up(&self) -> bool {
        self.running().is_some() || self.settings().is_ok_and(|s| s.restart) && !files::exists(&self.file("stopped"))
    }

    /// Stop it, until it is started again or, if `for_now`, the system is.
    pub fn stop(&self, for_now: bool) -> Result<(), String> {
        self.ask_to_stop(for_now)?;
        self.wait_for_end()
    }

    pub fn ask_to_stop(&self, for_now: bool) -> Result<(), String> {
        // Also for one that waits to be started again.
        files::replace(&self.file("stopped"), if for_now { "until the next start of the system\n" } else { "" })?;
        if self.running().is_some() { sys::signal(&self.root(), self.settings()?.stop_signal); }
        Ok(())
    }

    /// Wait until it has stopped, and kill it if that takes long.
    pub fn wait_for_end(&self) -> Result<(), String> {
        if self.running().is_none() { return Ok(()); }
        for _ in 0..100 {
            rt::sleep_ms(100);
            if self.running().is_none() { return Ok(()); }
        }
        println!("{} does not stop by itself; killing it", self.name);
        sys::signal(&self.root(), SIGKILL);
        for _ in 0..50 {
            rt::sleep_ms(100);
            if self.running().is_none() { return Ok(()); }
        }
        Err(format!("{} cannot be stopped", self.name))
    }

    /// Run another program in it.
    pub fn exec(&self, command: &[String]) -> Result<i64, String> {
        if self.running().is_none() { return Err(format!("{} is not running", self.name)); }
        let mut settings = self.settings()?;
        settings.command = command.to_vec();
        in_terminal(|| {
            let r = sys::join(&self.root());
            if r < 0 { fail(&format!("cannot go into {} ({r})", self.name)); }
            self.become_program(&settings)
        })
    }

    /// Make the container, and be its first program.
    fn become_first(&self, settings: &Settings) -> ! {
        let mut spec = format!("name\t{}\nroot\t{}\n", self.name, self.root());
        for (from, to) in &settings.mounts { spec.push_str(&format!("mount\t{from}\t{to}\n")); }
        for (outside, inside) in &settings.ports { spec.push_str(&format!("port\t{outside}\t{inside}\n")); }
        if settings.memory != 0 { spec.push_str(&format!("memory\t{}\n", settings.memory)); }
        match sys::enter(&spec) {
            0.. => {}
            -98 => fail("one of its ports is used by another container"),
            -2 => fail("a folder that it is to have is not there"),
            -16 => fail("it is running already"),
            e => fail(&format!("cannot make the container ({e})")),
        }
        // From here on paths are those of the container.
        for dir in ["/proc", "/dev", "/sys", "/tmp", "/etc", "/run"] { let _ = files::make_dirs(dir); }
        rt::chmod("/tmp", 0o1777);
        // What the user has put there from outside is not ours to replace.
        let mounted = |path: &str| settings.mounts.iter().any(|(_, to)| {
            path.strip_prefix(to.trim_end_matches('/')).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        });
        // The kernel keeps these up to date: name servers, and all containers.
        for (path, target) in [("/etc/resolv.conf", "/proc/net/pnp"), ("/etc/hosts", "/proc/net/hosts")] {
            if mounted(path) { continue; }
            rt::unlink(path);
            let _ = files::symlink(target, path);
        }
        if !mounted("/etc/hostname") {
            rt::unlink("/etc/hostname");
            let _ = files::replace("/etc/hostname", &format!("{}\n", self.name));
        }
        self.become_program(settings)
    }

    fn become_program(&self, settings: &Settings) -> ! {
        let (uid, gid, groups, home) = user(&settings.user).unwrap_or_else(|e| fail(&e));
        let mut env: Vec<String> = Vec::new();
        let defaults = [format!("PATH={PATH}"), format!("HOME={home}"), format!("HOSTNAME={}", self.name), "TERM=xterm".into()];
        for e in defaults.iter().chain(&settings.env) {
            let key = e.split('=').next().unwrap_or("");
            env.retain(|old| old.split('=').next() != Some(key));
            env.push(e.clone());
        }
        let _ = files::make_dirs(&settings.dir);
        if rt::chdir(&settings.dir) < 0 { fail(&format!("cannot go to the directory {}", settings.dir)); }
        if !sys::set_ids(uid, gid, &groups) { fail(&format!("cannot become user {uid}")); }

        let program = &settings.command[0];
        let path = env.iter().find_map(|e| e.strip_prefix("PATH=")).unwrap_or(PATH).to_string();
        let places = if program.contains('/') { alloc::vec![program.clone()] } else { path.split(':').map(|d| format!("{d}/{program}")).collect() };
        let mut error = -2;
        for place in places.iter().filter(|p| files::exists(p)) { error = sys::exec(place, &settings.command, &env); }
        fail(&match error {
            -2 => format!("{program}: not found in the image, or something that it needs"),
            e => format!("cannot run {program} ({e})"),
        })
    }
}

/// In a process that was to become a program.
fn fail(why: &str) -> ! {
    println!("oci: {why}");
    rt::exit(127)
}

/// Of a function that does not return.
type Never = core::convert::Infallible;

/// Run `f`, which becomes a program, in a process that has the terminal.
fn in_terminal(f: impl FnOnce() -> Never) -> Result<i64, String> {
    let ours = rt::getpgrp();
    match rt::fork() {
        0 => {
            rt::setpgid(0, 0);
            sys::set_foreground(rt::getpid());
            match f() {}
        }
        pid if pid > 0 => {
            rt::setpgid(pid as u32, 0);
            let status = rt::waitpid(pid as u32);
            sys::set_foreground(ours);
            Ok(status)
        }
        _ => Err("cannot start a process".into()),
    }
}

/// The user `name`, `name:group` or numbers: user id, group id, further groups, home.
fn user(text: &str) -> Result<(u32, u32, Vec<u32>, String), String> {
    let text = if text.is_empty() { "0" } else { text };
    let (name, group) = match text.split_once(':') { Some((u, g)) => (u, Some(g)), None => (text, None) };
    let find = |file: &str, name: &str, field: usize| -> Option<Vec<String>> {
        files::read_text(file).ok()?.lines().map(|l| l.split(':').map(String::from).collect::<Vec<_>>())
            .find(|f| f.len() > 2 && (f[0] == name || f[field] == name))
    };
    let entry = find("/etc/passwd", name, 2);
    let field = |i: usize| entry.as_ref().and_then(|e| e.get(i)).cloned();
    let uid = field(2).and_then(|u| u.parse().ok()).or_else(|| name.parse().ok()).ok_or_else(|| format!("the image has no user {name}"))?;
    let gid = match group {
        Some(g) => find("/etc/group", g, 2).and_then(|e| e[2].parse().ok()).or_else(|| g.parse().ok()).ok_or_else(|| format!("the image has no group {g}"))?,
        None => field(3).and_then(|g| g.parse().ok()).unwrap_or(0),
    };
    // Those that name the user, unless the group was chosen. The kernel takes 32.
    let list = if group.is_none() { files::read_text("/etc/group").unwrap_or_default() } else { String::new() };
    let known = field(0).unwrap_or_default();
    let groups = list.lines().map(|l| l.split(':').collect::<Vec<_>>())
        .filter(|f| f.len() > 3 && !known.is_empty() && f[3].split(',').any(|m| m == known))
        .filter_map(|f| f[2].parse().ok()).take(32).collect();
    Ok((uid, gid, groups, field(5).filter(|h| !h.is_empty()).unwrap_or_else(|| if uid == 0 { "/root".into() } else { "/".into() })))
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 40 && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// `nginx`, `nginx-2` and so on.
fn free_name(image: &str) -> String {
    let base = Reference::parse(image).ok().and_then(|r| r.repository.rsplit('/').next().map(|n| n.replace('.', "-"))).unwrap_or_default();
    let base = &base[..base.len().min(30)];
    (1..).map(|n| if n == 1 { base.to_string() } else { format!("{base}-{n}") })
        .find(|n| !files::exists(&format!("{CONTAINERS}/{n}"))).unwrap()
}
