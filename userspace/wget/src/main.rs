//! wget — gets a file over http or https: `wget [-q] [-O FILE] URL…`.
//!
//! The file gets its name from the address; one that is there already stays, and the new one
//! gets a number. `-O -` writes to the output instead.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::{format, string::{String, ToString}, vec::Vec};
use oxide_rt::{arg, argc, close, exit, open, print, println, stat, unlink, write, FileStat};

macro_rules! complain { ($($a:tt)*) => { write(2, format!("{}\n", format_args!($($a)*)).as_bytes()) } }

const NEW: u32 = 1 | 0x40 | 0x200; // O_WRONLY | O_CREAT | O_TRUNC

fn write_all(fd: i32, mut part: &[u8]) -> Result<(), String> {
    while !part.is_empty() {
        let n = write(fd, part);
        if n <= 0 { return Err("could not write the file (is the disk full?)".to_string()); }
        part = &part[n as usize..];
    }
    Ok(())
}

fn exists(path: &str) -> bool { stat(path, &mut FileStat::zeroed()) == 0 }

fn name_for(url: &str) -> String {
    let path = url.split_once("://").map_or(url, |(_, rest)| rest).split(['?', '#']).next().unwrap_or("");
    let name = match path.rsplit_once('/') { Some((_, n)) if !n.is_empty() && n != "." && n != ".." => n, _ => "index.html" };
    let mut free = name.to_string();
    let mut n = 0;
    while exists(&free) { n += 1; free = format!("{name}.{n}"); }
    free
}

fn size(bytes: u64) -> String {
    match bytes {
        0..1000 => format!("{bytes} bytes"),
        1000..1_000_000 => format!("{} KB", bytes.div_ceil(1000)),
        _ => format!("{}.{} MB", bytes / 1_000_000, bytes / 100_000 % 10),
    }
}

fn get(url: &str, to: Option<&str>, quiet: bool) -> Result<(), String> {
    let url = if url.contains("://") { url.to_string() } else { format!("http://{url}") };
    let name = to.map_or_else(|| name_for(&url), str::to_string);
    let (output, quiet) = (name == "-", quiet || name == "-");
    let (mut fd, mut done, mut shown) = (if output { 1 } else { -1 }, 0u64, 0u64);
    // The network gives small pieces; the disk is fastest with large ones.
    let mut waiting: Vec<u8> = Vec::new();
    let result = oxide_net::download(&url, &mut |part, total| {
        // Only now: an address that gives nothing must not empty the file.
        if fd < 0 {
            fd = open(&name, NEW);
            if fd < 0 { return Err(format!("can't write to {name}")); }
        }
        waiting.extend_from_slice(part);
        done += part.len() as u64;
        if waiting.len() >= 256 * 1024 { write_all(fd, &waiting)?; waiting.clear(); }
        let tenths = done * 10 / total.max(1) as u64;
        if !quiet && total > 3_000_000 && tenths > shown { print!("{}%{}", tenths * 10, if tenths < 10 { " " } else { "\n" }); shown = tenths; }
        Ok(())
    });
    // Pages that are made as they are sent: nobody says how large they are.
    let result = match result {
        Err(why) if why.ends_with("does not say how large the file is") => oxide_net::fetch_whole(&url, "").and_then(|r| {
            if r.status != 200 { return Err(format!("the server answers with {}", r.status)); }
            done = r.body.len() as u64;
            waiting = r.body;
            Ok(())
        }),
        other => other,
    }.and_then(|()| {
        if fd < 0 { fd = open(&name, NEW); }
        if fd < 0 { return Err(format!("can't write to {name}")); }
        write_all(fd, &waiting)
    });
    if !output && fd >= 0 {
        close(fd);
        if result.is_err() { unlink(&name); }
    }
    result?;
    if !quiet { println!("Saved {name}, {}", size(done)); }
    Ok(())
}

#[unsafe(no_mangle)]
pub extern "C" fn oxide_main() {
    let (mut urls, mut to, mut quiet, mut i) = (Vec::new(), None, false, 1);
    while i < argc() {
        match arg(i).unwrap_or("") {
            "-q" => quiet = true,
            "-O" => { i += 1; to = arg(i); }
            "-qO-" => { quiet = true; to = Some("-"); }
            a if a.starts_with('-') => { complain!("wget: there is no option {a}"); exit(1); }
            a => urls.push(a),
        }
        i += 1;
    }
    if urls.is_empty() { complain!("usage: wget [-q] [-O FILE] URL…"); exit(1); }
    let mut failed = false;
    for url in urls {
        if let Err(why) = get(url, to, quiet) { complain!("wget: {why}"); failed = true; }
    }
    exit(failed as i32);
}
