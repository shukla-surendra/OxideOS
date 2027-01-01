//! What the user chose in Settings. Kept in a small file, so it survives a
//! restart when the system runs from a disk.

extern crate alloc;
use alloc::{format, string::String};
use core::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use super::fileops;
use crate::kernel::{accounts, drivers::{mouse, sound}, rtc};

/// The owner's, which are also those of the login screen, and what others begin with.
const FILE: &str = "/etc/desktop.conf";

/// What others changed is in their home.
fn own_file() -> Option<String> { accounts::session().filter(|s| !s.is_owner()).map(|s| format!("{}/.config/desktop.conf", s.home)) }

#[derive(Clone, Copy, PartialEq)]
pub enum Key { Accent, Wallpaper, Brightness, DockSize, DockHides, Clock24, Zone, PointerSpeed, WheelReversed, Pins, Volume }

/// Name in the file, value to begin with, smallest and largest value.
const KEYS: [(&str, i32, i32, i32); 11] = [
    ("accent",         0,   0,    super::theme::ACCENTS.len() as i32 - 1),
    ("wallpaper",      0,   0,    super::wallpapers::ALL.len() as i32 - 1),
    ("brightness",     100, 20,   100),
    ("dock-size",      1,   0,    2),
    ("dock-hides",     0,   0,    1),
    ("clock-24",       0,   0,    1),
    ("time-zone",      0,   -720, 840), // minutes east of Greenwich
    ("pointer-speed",  2,   0,    4),
    ("wheel-reversed", 0,   0,    1),
    ("pins",           super::apps::PINNED, 0, i32::MAX), // one bit for each of `apps::APPS`
    ("volume",         80,  0,    100),
];

static VALUES: [AtomicI32; KEYS.len()] = {
    let mut v = [const { AtomicI32::new(0) }; KEYS.len()];
    let mut i = 0;
    while i < KEYS.len() { v[i] = AtomicI32::new(KEYS[i].1); i += 1; }
    v
};

static CHANGED: AtomicBool = AtomicBool::new(false);

pub fn get(key: Key) -> i32 { VALUES[key as usize].load(Ordering::Relaxed) }

/// The smallest and the largest value.
pub fn range(key: Key) -> (i32, i32) { let k = &KEYS[key as usize]; (k.2, k.3) }

pub fn on(key: Key) -> bool { get(key) != 0 }

/// Takes effect at once. `save` puts it in the file.
pub fn set(key: Key, value: i32) {
    let (_, _, min, max) = KEYS[key as usize];
    VALUES[key as usize].store(value.clamp(min, max), Ordering::Relaxed);
    CHANGED.store(true, Ordering::Relaxed);
    apply();
}

fn apply() {
    super::graphics::set_brightness(get(Key::Brightness) as u32);
    sound::set_volume(get(Key::Volume) as u32);
    rtc::set_tz_offset(get(Key::Zone));
    crate::kernel::proc::zone::tell(get(Key::Zone));
    mouse::set_speed([50, 75, 100, 150, 200][get(Key::PointerSpeed) as usize], on(Key::WheelReversed));
}

/// Read the settings of whoever is logged in now.
pub fn load() {
    for (v, k) in VALUES.iter().zip(KEYS) { v.store(k.1, Ordering::Relaxed); }
    read(FILE);
    if let Some(own) = own_file() { read(&own); }
    CHANGED.store(false, Ordering::Relaxed);
    apply();
}

fn read(file: &str) {
    let data = fileops::read(file).unwrap_or_default();
    for line in String::from_utf8_lossy(&data).lines() {
        let Some((name, value)) = line.split_once('=') else { continue };
        let (Some(i), Ok(v)) = (KEYS.iter().position(|k| k.0 == name.trim()), value.trim().parse::<i32>()) else { continue };
        VALUES[i].store(v.clamp(KEYS[i].2, KEYS[i].3), Ordering::Relaxed);
    }
}

/// Write the file, if anything changed since the last time.
pub fn save() {
    if !CHANGED.swap(false, Ordering::Relaxed) { return; }
    let mut text = String::from("# The desktop's settings. Change them in Settings.\n");
    for (i, k) in KEYS.iter().enumerate() {
        text.push_str(&format!("{}={}\n", k.0, VALUES[i].load(Ordering::Relaxed)));
    }
    let own = own_file();
    if let Some(own) = &own { let _ = fileops::mkdir(fileops::parent(own)); }
    let _ = fileops::write(own.as_deref().unwrap_or(FILE), text.as_bytes());
}
