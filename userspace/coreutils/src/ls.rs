//! ls — what is in a folder.
//! Usage: ls [-la] [path...]
#![no_std]
#![no_main]

#[allow(dead_code)]
mod info;
use oxide_rt::alloc_prelude::*;
use oxide_rt::ioctl::TIOCGWINSZ;
use oxide_rt::{arg, argc, exit, ioctl, print_str, readdir, write, FileStat, Winsize};

fn letters(mode: u32) -> String {
    let kind = match mode & 0xF000 { 0x4000 => 'd', 0xA000 => 'l', 0x2000 => 'c', 0x6000 => 'b', 0x1000 => 'p', 0xC000 => 's', _ => '-' };
    core::iter::once(kind).chain((0..9).map(|i| if mode >> (8 - i) & 1 != 0 { ['r', 'w', 'x'][i % 3] } else { '-' })).collect()
}

/// Year, month and day, from days since 1970.
fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + (month <= 2) as i64, month, doy - (153 * mp + 2) / 5 + 1)
}

/// With permissions, owner, size and time. Linux's `lstat` tells more than ours.
fn long(path: &str, name: &str, people: &[(u32, String)]) -> String {
    #[cfg(target_arch = "x86_64")]
    const AT: [usize; 5] = [24, 28, 32, 48, 88]; // mode, user, group, size, time
    #[cfg(target_arch = "aarch64")]
    const AT: [usize; 5] = [16, 24, 28, 48, 88];
    let (mut buf, path) = ([0u8; 256], format!("{path}\0"));
    if unsafe { oxide_rt::linux_call(262, [-100i64 as u64, path.as_ptr() as u64, buf.as_mut_ptr() as u64, 0x100, 0, 0]) } < 0 { return format!("?  {name}\n"); }
    let word = |at: usize| u32::from_le_bytes(buf[at..at + 4].try_into().unwrap());
    let number = |at: usize| u64::from_le_bytes(buf[at..at + 8].try_into().unwrap());
    let who = |id: u32| people.iter().find(|p| p.0 == id).map_or(format!("{id}"), |p| p.1.clone());
    let time = number(AT[4]) as i64;
    let (year, month, day) = civil(time.div_euclid(86_400));
    format!("{} {:8} {:8} {:>10} {year}-{month:02}-{day:02} {:02}:{:02} {name}\n", letters(word(AT[0])), who(word(AT[1])), who(word(AT[2])), number(AT[3]),
            time.rem_euclid(86_400) / 3600, time / 60 % 60)
}

#[unsafe(no_mangle)]
pub extern "C" fn oxide_main() {
    let (mut all, mut details, mut paths) = (false, false, Vec::new());
    for a in (1..argc()).filter_map(arg) {
        match a.strip_prefix('-') {
            Some(options) if !options.is_empty() && options.chars().all(|c| "la1h".contains(c)) => { all |= options.contains('a'); details |= options.contains('l'); }
            Some(_) => { write(2, b"Usage: ls [-la] [path...]\n"); exit(2) }
            None => paths.push(a),
        }
    }
    if paths.is_empty() { paths.push("."); }
    let mut size = Winsize { ws_row: 0, ws_col: 0, ws_xpixel: 0, ws_ypixel: 0 };
    let terminal = ioctl(1, TIOCGWINSZ, &raw mut size as u64) == 0;
    let columns = if size.ws_col == 0 { 80 } else { size.ws_col as usize };
    let colours = terminal && !matches!(&info::variable("TERM")[..], "" | "dumb");
    let people: Vec<(u32, String)> = info::file("/etc/passwd").lines().filter_map(|l| { let mut p = l.split(':'); let name = p.next()?; Some((p.nth(1)?.parse().ok()?, name.into())) }).collect();
    // A folder is blue, and a '/' says so without colours.
    let paint = |name: &str| if colours && name.ends_with('/') { format!("\x1b[1;34m{}\x1b[0m/", &name[..name.len() - 1]) } else { name.into() };
    let (many, mut bad) = (paths.len() > 1, false);
    let mut buf = Vec::new();
    buf.resize(1 << 20, 0u8);
    // Files first
    let mut files = Vec::new();
    let mut folders = Vec::new();
    for p in paths {
        let mut st = FileStat::zeroed();
        if oxide_rt::stat(p, &mut st) < 0 { write(2, format!("ls: {p}: there is no such file, or it is not yours to see\n").as_bytes()); bad = true; }
        else if st.is_dir() { folders.push(p); } else { files.push(String::from(p)); }
    }
    let show = |dir: &str, names: &[String]| {
        let mut out = String::new();
        if details {
            for n in names { out += &long(&format!("{dir}{}", n.trim_end_matches('/')), &paint(n), &people); }
        } else if !terminal {
            for n in names { out += n; out.push('\n'); }
        } else if !names.is_empty() {
            let wide = names.iter().map(|n| n.chars().count()).max().unwrap_or(0) + 2;
            let rows = names.len().div_ceil((columns / wide).max(1));
            for r in 0..rows {
                let row: Vec<&String> = names.iter().skip(r).step_by(rows).collect();
                for (i, n) in row.iter().enumerate() {
                    out += &paint(n);
                    if i + 1 < row.len() { out += &" ".repeat(wide - n.chars().count()); }
                }
                out.push('\n');
            }
        }
        print_str(&out);
    };
    show("", &files);
    let mut space = !files.is_empty();
    for p in folders {
        let n = readdir(p, &mut buf);
        if n < 0 { write(2, format!("ls: {p}: this folder is not yours to read\n").as_bytes()); bad = true; continue; }
        if many { print_str(&format!("{}{p}:\n", if core::mem::replace(&mut space, true) { "\n" } else { "" })); }
        let mut names: Vec<String> = String::from_utf8_lossy(&buf[..n as usize]).lines().filter(|n| all || !n.starts_with('.')).map(String::from).collect();
        names.sort_unstable();
        show(&format!("{}/", p.trim_end_matches('/')), &names);
    }
    exit(bad as i32);
}
