//! date — the date and time, in the time zone that was chosen in Settings.
//! Usage: date [-u] [+format]   with %Y %m %d %H %M %S %a %b %e %y %j %s %F %T
#![no_std]
#![no_main]

#[allow(dead_code)]
mod info;
use oxide_rt::alloc_prelude::*;
use oxide_rt::{arg, argc, exit, print_str, unix_time, write};

/// Year, month and day, from days since 1970.
fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + (month <= 2) as i64, month, doy - (153 * mp + 2) / 5 + 1)
}

#[unsafe(no_mangle)]
pub extern "C" fn oxide_main() {
    let args: Vec<&str> = (1..argc()).filter_map(arg).collect();
    if args.iter().any(|a| *a != "-u" && !a.starts_with('+')) { write(2, b"Usage: date [-u] [+format]\n"); exit(1) }
    let Some(now) = unix_time() else { write(2, b"date: the clock is not set\n"); exit(1) };
    let zone: i64 = if args.contains(&"-u") { 0 } else {
        info::file("/etc/desktop.conf").lines().find_map(|l| l.strip_prefix("time-zone=")?.trim().parse().ok()).unwrap_or(0)
    };
    let local = now as i64 + zone * 60;
    let (days, second) = (local.div_euclid(86_400), local.rem_euclid(86_400));
    let (year, month, day) = civil(days);
    let of_year = days - (0..366).map(|n| days - n).find(|d| { let c = civil(*d); c.1 == 1 && c.2 == 1 }).unwrap_or(days) + 1;
    let week = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"][days.rem_euclid(7) as usize];
    let name = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"][month as usize - 1];
    let (h, m, s) = (second / 3600, second / 60 % 60, second % 60);
    let offset = format!("{}{:02}{:02}", if zone < 0 { '-' } else { '+' }, zone.abs() / 60, zone.abs() % 60);
    let format = args.iter().find_map(|a| a.strip_prefix('+')).unwrap_or("%a %b %e %T %z %Y");
    let (mut text, mut chars) = (String::new(), format.chars());
    while let Some(c) = chars.next() {
        if c != '%' { text.push(c); continue; }
        text += &match chars.next() {
            Some('Y') => format!("{year}"), Some('y') => format!("{:02}", year % 100),
            Some('m') => format!("{month:02}"), Some('d') => format!("{day:02}"), Some('e') => format!("{day:2}"),
            Some('H') => format!("{h:02}"), Some('M') => format!("{m:02}"), Some('S') => format!("{s:02}"),
            Some('a') => week.into(), Some('b') => name.into(), Some('j') => format!("{of_year:03}"),
            Some('s') => format!("{now}"), Some('z') => offset.clone(), Some('%') => "%".into(),
            Some('F') => format!("{year}-{month:02}-{day:02}"), Some('T') => format!("{h:02}:{m:02}:{s:02}"),
            Some(c) => format!("%{c}"), None => "%".into(),
        };
    }
    print_str(&(text + "\n"));
    exit(0);
}
