//! Sets up a server on EC2. The kernel starts this at boot if there is a file
//! `/etc/cloud`, as in the server image. It asks EC2's metadata service about this
//! instance, then
//!   - lets the SSH key in that was chosen for the instance, and starts `dropbear`
//!     (after installing it, the first time);
//!   - on the first boot of an instance, runs its user data if that is a script.
//! `cloud user-data` runs the user data again.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::{format, string::{String, ToString}, vec::Vec};
use oxide_net::fetch_with;
use oxide_rt::{self as rt, println};

const SERVICE: &str = "169.254.169.254";
/// The instance that this disk was last used by.
const INSTANCE: &str = "/var/lib/cloud/instance-id";
const SCRIPT: &str = "/var/lib/cloud/user-data";
const LOG: &str = "/var/log/cloud.log";

#[unsafe(no_mangle)]
pub extern "C" fn oxide_main() {
    let again = match rt::arg(1) {
        None => false,
        Some("user-data") => true,
        Some(_) => { println!("Usage: cloud              set up this EC2 instance, as at boot\n       cloud user-data    run its user data again"); rt::exit(2) }
    };
    // A session of its own, so that Ctrl+C at the console is not for this.
    if !again { unsafe { rt::linux_call(112, [0; 6]); } }
    for dir in ["/var", "/var/lib", "/var/lib/cloud", "/var/log", &format!("{}/.ssh", owner().1)] { rt::mkdir(dir); }
    rt::chmod(&format!("{}/.ssh", owner().1), 0o700);

    let ok = match Metadata::find() {
        Some(service) if again => user_data(&service),
        Some(service) => set_up(&service),
        None => {
            println!("cloud: no metadata service, so this is not EC2, or it is off for this instance");
            if !again { start_ssh(); }
            !again
        }
    };
    rt::sync();
    rt::exit(!ok as i32);
}

fn set_up(service: &Metadata) -> bool {
    let id = service.get("meta-data/instance-id").unwrap_or_default();
    let new = !id.is_empty() && read(INSTANCE).trim() != id;
    println!("cloud: instance {id}{}", if new { ", for the first time" } else { "" });
    if new {
        // The disk may be a copy of another server's, whose identity is not ours.
        for kind in ["ed25519", "ecdsa", "rsa"] { rt::unlink(&format!("/etc/dropbear/dropbear_{kind}_host_key")); }
    }
    if let Some(key) = service.get("meta-data/public-keys/0/openssh-key") { allow(&key); }
    start_ssh();
    if !new { return true; }
    // Noted first: a script that restarts the machine must not do so for ever.
    write(INSTANCE, &format!("{id}\n"));
    rt::sync();
    user_data(service)
}

/// The name of the computer's owner, and their home without a `/` at the end.
fn owner() -> (String, String) {
    read("/etc/passwd").lines().find_map(|line| {
        let f: Vec<&str> = line.split(':').collect();
        (f.len() == 7 && f[2] == "1000").then(|| (f[0].into(), f[5].trim_end_matches('/').into()))
    }).unwrap_or(("oxide".into(), String::new()))
}

fn keys() -> String { format!("{}/.ssh/authorized_keys", owner().1) }

/// Let whoever has this key log in.
fn allow(key: &str) {
    let mut keys = read(&self::keys());
    if keys.lines().any(|k| k.trim() == key.trim()) { return; }
    if !keys.is_empty() && !keys.ends_with('\n') { keys.push('\n'); }
    write(&self::keys(), &format!("{keys}{}\n", key.trim()));
}

fn start_ssh() {
    if read(&keys()).trim().is_empty() { println!("cloud: no SSH key, so nobody can log in over the network"); return; }
    if !exists("/usr/sbin/dropbear") {
        println!("cloud: installing the SSH server");
        // The network may take a while.
        if !(0..5).any(|n| { rt::sleep_ms(n * 3000); run(&["pkg", "update"]) && run(&["pkg", "install", "dropbear"]) }) {
            println!("cloud: that failed; see {LOG}. It needs the internet, and is tried again at the next boot");
            return;
        }
        rt::sync();
    }
    if run_as(Some("root"), &["dropbear", "-R", "-s", "-w"]) { println!("cloud: SSH is ready, for the user {} and all who have a key in ~/.ssh/authorized_keys", owner().0); } else { println!("cloud: the SSH server did not start"); }
}

fn user_data(service: &Metadata) -> bool {
    let Some(script) = service.get("user-data") else { return true };
    if !script.starts_with("#!") { println!("cloud: the user data is no script (it doesn't start with #!), so it is left alone"); return true; }
    write(SCRIPT, &script);
    println!("cloud: running the user data; what it says goes to {LOG}");
    let ok = run(&["sh", SCRIPT]);
    println!("cloud: the user data {}", if ok { "is done" } else { "ended with an error" });
    ok
}

/// Run a program to its end, with its output going to the log.
fn run(command: &[&str]) -> bool { run_as(None, command) }

/// The same as another user. Only root can let in others than itself.
fn run_as(user: Option<&str>, command: &[&str]) -> bool {
    const BECOME: u64 = 1;
    let pid = rt::fork();
    if pid == 0 {
        const APPEND: u32 = 0x1 | 0x40 | 0x400;
        let (nothing, log) = (rt::open("/dev/null", 0), rt::open(LOG, APPEND));
        if let Some(user) = user && rt::account(BECOME, &[user, ""]) != 0 { rt::exit(126); }
        rt::dup2(nothing, 0);
        for fd in [1, 2] { rt::dup2(log, fd); }
        let args: Vec<String> = command[1..].iter().map(|a| a.to_string()).collect();
        rt::exec_argv(command[0], &args);
        rt::exit(127);
    }
    pid > 0 && rt::waitpid(pid as u32) == 0
}

// ── Files ────────────────────────────────────────────────────────────────────

fn exists(path: &str) -> bool { rt::stat(path, &mut rt::FileStat::zeroed()) >= 0 }

fn read(path: &str) -> String {
    let (fd, mut all, mut part) = (rt::open(path, 0), Vec::new(), [0u8; 4096]);
    if fd < 0 { return String::new(); }
    loop {
        let n = rt::read(fd, &mut part);
        if n <= 0 { break; }
        all.extend_from_slice(&part[..n as usize]);
    }
    rt::close(fd);
    String::from_utf8_lossy(&all).into_owned()
}

/// Write a file that only we may read: user data often has passwords.
fn write(path: &str, text: &str) {
    const NEW: u32 = 0x1 | 0x40 | 0x200;
    let fd = rt::open(path, NEW);
    if fd < 0 { println!("cloud: cannot write {path}"); return; }
    rt::fchmod(fd, 0o600);
    let mut rest = text.as_bytes();
    while !rest.is_empty() {
        let n = rt::write(fd, rest);
        if n <= 0 { println!("cloud: cannot write {path}"); break; }
        rest = &rest[n as usize..];
    }
    rt::close(fd);
}

// ── The metadata service ─────────────────────────────────────────────────────

struct Metadata { token: String }

impl Metadata {
    /// Get a token for the service. Waits for the network, which starts with us.
    fn find() -> Option<Metadata> {
        (0..20).find_map(|n| {
            if n > 0 { rt::sleep_ms(1000); }
            token()
        }).map(|token| Metadata { token })
    }

    fn get(&self, what: &str) -> Option<String> {
        let header = format!("X-aws-ec2-metadata-token: {}\r\n", self.token);
        for _ in 0..5 {
            match fetch_with(&format!("http://{SERVICE}/latest/{what}"), &header) {
                Ok(r) if r.status == 200 => return Some(String::from_utf8_lossy(&r.body).into_owned()),
                Ok(r) if r.status == 404 => return None, // there is none
                _ => rt::sleep_ms(1000),
            }
        }
        println!("cloud: the metadata service doesn't say {what}");
        None
    }
}

fn token() -> Option<String> {
    const EAGAIN: i64 = -11;
    const PATIENCE: u64 = 300; // ticks of 10 ms
    let request = format!("PUT /latest/api/token HTTP/1.1\r\nHost: {SERVICE}\r\nX-aws-ec2-metadata-token-ttl-seconds: 21600\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    let socket = rt::socket(rt::AF_INET, rt::SOCK_STREAM, 0);
    if socket < 0 { return None; }
    let begun = rt::get_time();
    let mut wait = |n: i64| n == EAGAIN && rt::get_time().wrapping_sub(begun) < PATIENCE && { rt::sleep_ms(10); true };
    let mut answer = Vec::new();
    if rt::connect(socket, &rt::SockAddrIn::new([169, 254, 169, 254], 80)) >= 0 {
        let sent = loop { let n = rt::send(socket, request.as_bytes()); if !wait(n) { break n; } };
        let mut part = [0u8; 1024];
        while sent == request.len() as i64 {
            let n = rt::recv(socket, &mut part);
            if n > 0 { answer.extend_from_slice(&part[..n as usize]); }
            else if !wait(n) { break; }
            if complete(&answer).is_some() { break; }
        }
    }
    rt::close_socket(socket);
    complete(&answer)
}

/// The body of a whole answer with status 200.
fn complete(answer: &[u8]) -> Option<String> {
    let text = core::str::from_utf8(answer).ok()?;
    let (head, body) = text.split_once("\r\n\r\n")?;
    let mut lines = head.lines();
    if lines.next()?.split(' ').nth(1)? != "200" { return None; }
    let len: usize = lines.filter_map(|l| l.split_once(':')).find(|l| l.0.eq_ignore_ascii_case("content-length"))?.1.trim().parse().ok()?;
    (len > 0).then(|| body.get(..len).map(|t| t.into())).flatten()
}
