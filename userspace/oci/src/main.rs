//! oci — gets container images ("Docker images") from registries and runs them.
//!
//! The kernel gives a container its own root, folders and ports; what that does
//! and does not keep apart is in docs/containers.md. No service runs in the
//! background: each command does its work and ends.
#![no_std]
#![no_main]

extern crate alloc;

mod container;
mod image;
mod registry;
mod sys;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use oxide_archive::files::{self, File, READ};
use oxide_rt::{self as rt, print, println};

use container::{Container, Settings};
use image::Image;
use registry::Reference;

const USAGE: &str = "\
oci - run container images, such as those of Docker Hub

  oci run [options] <image> [command]   make a container and run it
      -d                 in the background
      --name <name>      its name
      -p <port>:<port>   a port of this machine for one of the container
      -v <dir>:<dir>     a folder of this machine for the container
      -e <name>=<value>  a variable
      -m <size>          the most memory it may use, as in 256m
      -w <dir>           the directory to start in
      -u <user>          the user to run as
      --entrypoint <program>
      --restart          start it again whenever it ends (with -d)
      --rm               remove it when it ends (without -d)
  oci ps                 show the containers
  oci stats              what the running ones use
  oci logs <name>        what one in the background wrote
  oci exec <name> <command>             run something in a running one
  oci stop <name>...     oci start <name>...     oci rm <name>...
  oci stop --all         stop all until the next boot, as switching off does
  oci start --all        start those with --restart, as each boot does

  Containers reach each other by name, and this machine as host.

  oci pull <image>       get an image, or its newest version
  oci images             show the images
  oci rmi <image>...     remove images
  oci login [registry] -u <user>        for private images; asks for the password
  oci logout [registry]

An image is nginx, nginx:alpine, ghcr.io/owner/name:tag and so on.";

#[unsafe(no_mangle)]
pub extern "C" fn oxide_main() {
    let args: Vec<&str> = (1..rt::argc()).filter_map(rt::arg).collect();
    let result = match args.split_first() {
        Some((&"run", rest)) => run(rest),
        Some((&"pull", [name])) => Reference::parse(name).and_then(|r| image::pull(&r)).map(|_| 0),
        Some((&"login", rest)) => login(rest),
        Some((&"logout", rest)) if rest.len() < 2 => registry::logout(rest.first().unwrap_or(&"docker.io")).map(|()| 0),
        Some((&"images", [])) => { images(); Ok(0) }
        Some((&"rmi", names)) if !names.is_empty() => each(names, |n| {
            let image = Reference::parse(n).ok().and_then(|r| Image::find(&r)).ok_or_else(|| format!("there is no image {n}"))?;
            // Containers have links to the files, and keep them.
            sys::remove_all(&image.dir);
            Ok(())
        }),
        Some((&("ps" | "list"), _)) => { list(); Ok(0) }
        Some((&"stats", [])) => { stats(); Ok(0) }
        Some((&"logs", [name])) => Container::find(name).and_then(|c| show(&c.log())).map(|()| 0),
        Some((&"exec", rest)) => exec(rest),
        Some((&"stop", ["--all" | "-a"])) => {
            let names: Vec<String> = Container::all().into_iter().filter(|c| c.is_up()).map(|c| c.name).collect();
            // All at once, so that it does not take longer with many.
            for n in &names { if let Ok(c) = Container::find(n) { let _ = c.ask_to_stop(true); } }
            each(&names.iter().map(|n| n.as_str()).collect::<Vec<_>>(), |n| Container::find(n)?.wait_for_end())
        }
        Some((&"stop", names)) if !names.is_empty() => each(names, |n| Container::find(n)?.stop(false)),
        // The kernel runs this once the system is up.
        Some((&"start", ["--boot"])) => { start_at_boot(); Ok(0) }
        Some((&"start", ["--all" | "-a"])) => {
            let names: Vec<String> = Container::all().into_iter()
                .filter(|c| c.running().is_none() && c.settings().is_ok_and(|s| s.restart)).map(|c| c.name).collect();
            each(&names.iter().map(|n| n.as_str()).collect::<Vec<_>>(), |n| Container::find(n)?.start())
        }
        Some((&"start", names)) if !names.is_empty() => each(names, |n| Container::find(n)?.start()),
        Some((&"rm", names)) if !names.is_empty() => each(names, |n| Container::find(n)?.remove()),
        _ => { println!("{USAGE}"); Ok(if args.is_empty() || args[0] == "help" || args[0] == "--help" { 0 } else { 2 }) }
    };
    match result {
        Ok(status) => rt::exit(status as i32),
        Err(e) => { println!("oci: {e}"); rt::exit(1) }
    }
}

/// Start what is to run always, without holding anybody up. What there is to
/// say about it goes to a file.
fn start_at_boot() {
    if rt::fork() != 0 { return; }
    sys::new_session();
    const NEW: u32 = 0x1 | 0x40 | 0x200;
    let (nothing, log) = (rt::open("/dev/null", 0), rt::open("/var/lib/oci/boot.log", NEW));
    rt::dup2(nothing, 0);
    for fd in [1, 2] { rt::dup2(log, fd); }
    for c in Container::all().iter().filter(|c| c.starts_at_boot() && c.running().is_none()) {
        match c.start() { Ok(()) => println!("{} started", c.name), Err(e) => println!("{e}") }
    }
    rt::exit(0);
}

/// Do something for each name, also if it fails for one.
fn each(names: &[&str], f: impl Fn(&str) -> Result<(), String>) -> Result<i64, String> {
    let mut status = 0;
    for name in names {
        match f(name) { Ok(()) => println!("{name}"), Err(e) => { println!("oci: {e}"); status = 1; } }
    }
    rt::sync();
    Ok(status)
}

fn run(args: &[&str]) -> Result<i64, String> {
    let mut s = Settings::default();
    let (mut background, mut remove, mut name, mut entrypoint) = (false, false, None, None);
    let mut rest = args.iter().copied();
    let image = loop {
        let arg = rest.next().ok_or("which image? For help: oci help")?;
        // Both `--name x` and `--name=x`.
        let (option, mut inline) = match arg.split_once('=') { Some((o, v)) if o.starts_with("--") => (o, Some(v)), _ => (arg, None) };
        let mut value = || inline.take().or_else(|| rest.next()).ok_or_else(|| format!("{option} needs a value"));
        match option {
            "-d" | "--detach" => background = true,
            "-i" | "-t" | "-it" | "-ti" => {} // always so
            "--rm" => remove = true,
            "--restart" => s.restart = !matches!(inline, Some("no")),
            "--name" => name = Some(value()?),
            "-p" | "--publish" => {
                let v = value()?;
                let v = v.strip_suffix("/tcp").unwrap_or(v);
                let (o, i) = v.split_once(':').unwrap_or((v, v));
                match (o.parse::<u16>(), i.parse::<u16>()) {
                    (Ok(o), Ok(i)) if o > 0 && i > 0 => s.ports.push((o, i)),
                    _ => return Err(format!("{v} is not two ports, as in 8080:80")),
                }
            }
            "-v" | "--volume" => {
                let v = value()?;
                let (from, to) = v.split_once(':').filter(|(f, t)| f.starts_with('/') && t.starts_with('/') && !t.contains(':') && !v.contains(['\t', '\n']))
                    .ok_or_else(|| format!("{v} is not two folders, as in /home/web:/data"))?;
                if !files::exists(from) { files::make_dirs(from)?; }
                s.mounts.push((from.into(), to.into()));
            }
            "-e" | "--env" => s.env.push(value()?.into()),
            "-m" | "--memory" => { let v = value()?; s.memory = size(v).ok_or_else(|| format!("{v} is not a size of 1m or more, as in 256m or 1g"))?; }
            "-w" | "--workdir" => s.dir = value()?.into(),
            "-u" | "--user" => s.user = value()?.into(),
            "--entrypoint" => entrypoint = Some(value()?.to_string()),
            o if o.starts_with('-') => return Err(format!("there is no option {o}; for help: oci help")),
            image => break image,
        }
    };
    if s.restart && !background { return Err("--restart is for containers in the background; add -d".into()); }
    s.command = rest.map(Into::into).collect();
    let reference = Reference::parse(image)?;
    s.image = image.into();
    let found = match Image::find(&reference) { Some(i) => i, None => image::pull(&reference)? };
    s.add_image(&found.config()?, entrypoint)?;
    let c = Container::create(name, &found, &s)?;
    if background {
        c.start()?;
        println!("{} runs in the background. See: oci ps, oci logs {}, oci stop {}", c.name, c.name, c.name);
        return Ok(0);
    }
    let status = c.run()?;
    if remove { c.remove()?; }
    Ok(status)
}

/// `--password-stdin`, as Docker has it, only leaves out the question.
fn login(args: &[&str]) -> Result<i64, String> {
    let (mut registry, mut user, mut password, mut ask) = ("docker.io", None, None, true);
    let mut rest = args.iter().copied();
    while let Some(arg) = rest.next() {
        match arg {
            "-u" | "--username" => user = rest.next(),
            "-p" | "--password" => password = rest.next().map(String::from),
            "--password-stdin" => ask = false,
            o if o.starts_with('-') => return Err(format!("there is no option {o}; for help: oci help")),
            name => registry = name,
        }
    }
    let user = user.ok_or("whose account? As in: oci login ghcr.io -u name")?;
    let password = match password { Some(p) => p, None => {
        if ask { print!("Password (it will be seen): "); }
        let (mut line, mut buf) = (Vec::new(), [0u8; 512]);
        while !line.contains(&b'\n') {
            match rt::read(0, &mut buf) { n if n > 0 => line.extend_from_slice(&buf[..n as usize]), _ => break }
        }
        String::from_utf8(line).map_err(|_| "the password is not text")?.lines().next().unwrap_or("").into()
    } };
    if password.is_empty() { return Err("there was no password".into()); }
    registry::login(registry, user, &password)?;
    println!("{registry} accepts {user}");
    Ok(0)
}

fn exec(args: &[&str]) -> Result<i64, String> {
    let args: Vec<&str> = args.iter().copied().skip_while(|a| matches!(*a, "-i" | "-t" | "-it" | "-ti")).collect();
    match args.split_first() {
        Some((name, command)) if !command.is_empty() =>
            Container::find(name)?.exec(&command.iter().map(|c| c.to_string()).collect::<Vec<_>>()),
        _ => Err("what is to run in which container? As in: oci exec web ls".into()),
    }
}

fn show(path: &str) -> Result<(), String> {
    if !files::exists(path) { return Ok(()); }
    let mut file = File::open(path, READ)?;
    let mut buf = alloc::vec![0u8; 64 * 1024];
    loop {
        match file.read(&mut buf)? { 0 => return Ok(()), n => rt::print_bytes(&buf[..n]) }
    }
}

fn images() {
    let all = image::all();
    if all.is_empty() { println!("There are no images. To get one: oci pull alpine"); }
    for (name, digest, size, _) in all { println!("{name:<32} {}  {}", &digest[7..19], image::megabytes(size)); }
}

/// `256m`, `1g` and so on; without a letter it is bytes.
fn size(text: &str) -> Option<u64> {
    let text = text.to_ascii_lowercase();
    let text = text.strip_suffix('b').unwrap_or(&text);
    let (number, unit) = match text.as_bytes().last()? {
        b'k' => (&text[..text.len() - 1], 1 << 10),
        b'm' => (&text[..text.len() - 1], 1 << 20),
        b'g' => (&text[..text.len() - 1], 1 << 30),
        _ => (text, 1),
    };
    number.parse::<u64>().ok()?.checked_mul(unit).filter(|n| (1 << 20..1 << 50).contains(n))
}

/// What the running containers use, over one second.
fn stats() {
    let binary = |bytes: u64| format!("{}.{}M", bytes >> 20, (bytes >> 10) % 1024 * 10 / 1024);
    let now = rt::counter;
    let all: Vec<_> = Container::all().into_iter().filter(|c| c.running().is_some()).map(|c| (now(), sys::cycles(&c.root()), c)).collect();
    if all.is_empty() { println!("No container is running."); return; }
    rt::sleep_ms(1000);
    println!("{:<16} {:>6} {:>10} {:>10} {:>10}", "NAME", "CPU", "MEMORY", "LIMIT", "PROCESSES");
    for (begun, before, c) in all {
        let root = c.root();
        let part = sys::cycles(&root).saturating_sub(before) * 1000 / (now() - begun).max(1);
        let (used, limit) = sys::memory(&root);
        let limit = if limit == 0 { "none".into() } else { binary(limit) };
        println!("{:<16} {:>6} {:>10} {limit:>10} {:>10}", c.name, format!("{}.{}%", part / 10, part % 10), binary(used), sys::processes(&root));
    }
}

fn list() {
    let all = Container::all();
    if all.is_empty() { println!("There are no containers. To run one: oci run alpine"); }
    for c in all {
        let s = c.settings().unwrap_or_default();
        let ports: Vec<String> = s.ports.iter().map(|(o, i)| format!("{o}->{i}")).collect();
        println!("{:<16} {:<24} {:<34} {}", c.name, s.image, c.status(), ports.join(" "));
    }
}
