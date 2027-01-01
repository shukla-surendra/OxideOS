//! The time zone from Settings, for programs: they find it in `/etc/localtime`.
//!
//! Settings knows a distance from Greenwich, without summer time. So the zones here are
//! places that have none either, and one that a program finds by its name has the same time
//! as the desktop. Browsers compare the file with those in `/usr/share/zoneinfo` to learn
//! the name. The package `tzdata` has them all; without it, ours is there alone.

extern crate alloc;
use alloc::{format, vec::Vec};

use super::{accounts, ids};
use crate::kernel::fs::rootfs;

const LOCAL: &str = "/etc/localtime";
const ALL:   &str = "/usr/share/zoneinfo";

#[rustfmt::skip]
const PLACES: [(i32, &str); 28] = [
    (-600, "Pacific/Honolulu"), (-540, "Pacific/Gambier"), (-480, "Pacific/Pitcairn"), (-420, "America/Phoenix"),
    (-360, "America/Costa_Rica"), (-300, "America/Lima"), (-240, "America/La_Paz"),
    (-210, "America/St_Johns"), // has summer time, but nobody else is there
    (-180, "America/Sao_Paulo"), (-60, "Atlantic/Cape_Verde"),
    (0, "Africa/Abidjan"), (60, "Africa/Lagos"), (120, "Africa/Johannesburg"),
    (180, "Africa/Nairobi"), (210, "Asia/Tehran"), (240, "Asia/Dubai"), (270, "Asia/Kabul"),
    (300, "Asia/Karachi"), (330, "Asia/Kolkata"), (345, "Asia/Kathmandu"), (360, "Asia/Dhaka"),
    (390, "Asia/Yangon"), (420, "Asia/Bangkok"), (480, "Asia/Singapore"),
    (540, "Asia/Tokyo"), (570, "Australia/Darwin"), (600, "Australia/Brisbane"), (720, "Pacific/Fiji"),
];

/// The file for a zone (RFC 8536) that is always `minutes` east of Greenwich.
fn file(minutes: i32) -> Vec<u8> {
    let (sign, other) = if minutes < 0 { ('-', '+') } else { ('+', '-') };
    let (h, m) = (minutes.unsigned_abs() / 60, minutes.unsigned_abs() % 60);
    let name = if m == 0 { format!("{sign}{h:02}") } else { format!("{sign}{h:02}{m:02}") };
    let mut out = Vec::new();
    // Twice the same: for programs that know only the first version, and for the others.
    for _ in 0..2 {
        out.extend_from_slice(b"TZif2");
        out.extend_from_slice(&[0; 15]);
        for count in [0, 0, 0, 0, 1, name.len() as u32 + 1] { out.extend_from_slice(&count.to_be_bytes()); }
        out.extend_from_slice(&(minutes * 60).to_be_bytes());
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(name.as_bytes());
        out.push(0);
    }
    // The rule from then on, where west is positive.
    out.extend_from_slice(format!("\n<{name}>{other}{h}:{m:02}\n").as_bytes());
    out
}

/// Settings say that it is `minutes` east of Greenwich here.
pub fn tell(minutes: i32) {
    // The files are the system's, whoever is logged in.
    let before = ids::act_as(Some(accounts::owner().ids()));
    write(minutes);
    ids::act_as(before);
}

fn write(minutes: i32) {
    // Without a file everybody takes it for Greenwich.
    let old = rootfs::read(LOCAL);
    if minutes == 0 && old.is_none() { return; }
    let data = match PLACES.iter().find(|p| p.0 == minutes) {
        None => file(minutes),
        Some((_, place)) => {
            let path = format!("{ALL}/{place}");
            rootfs::read(&path).filter(|d| d.starts_with(b"TZif")).unwrap_or_else(|| {
                let data = file(minutes);
                for (end, _) in path.match_indices('/').skip(1) { let _ = rootfs::mkdir(&path[..end]); }
                let _ = rootfs::write(&path, &data);
                data
            })
        }
    };
    if old.as_deref() != Some(&data[..]) { let _ = rootfs::write(LOCAL, &data); }
}
