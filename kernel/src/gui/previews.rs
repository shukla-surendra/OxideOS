//! Small versions of the pictures in Files. Picture files come from anywhere, so the kernel
//! doesn't read them: Photos does, as a program of the user's, and leaves them small.

extern crate alloc;
use alloc::{format, string::String, vec::Vec};

use super::file_view::Rect;
use super::fileops;
use super::graphics::Graphics;
use super::icons::Picture;
use crate::kernel::{programs, scheduler};

/// How large they are at most, both ways.
const SIDE: usize = 192;
const KEPT: usize = 96;
/// For one run of the program.
const AT_ONCE: usize = 6;

/// Path, size and time tell whether it is still the same file.
#[derive(Clone, PartialEq)]
struct Of { path: String, size: u64, time: u32 }

/// `None`: it can't be shown.
static mut DONE: Vec<(Of, Option<Picture>)> = Vec::new();
static mut WANTED: Vec<Of> = Vec::new();
/// The program gave up on several at once: one at a time shows which one it was.
static mut ALONE: bool = false;
static mut WORK: Option<(scheduler::Pid, Vec<Of>)> = None;

// Only the GUI loop gets here.
fn done() -> &'static mut Vec<(Of, Option<Picture>)> { unsafe { &mut *(&raw mut DONE) } }
fn wanted() -> &'static mut Vec<Of> { unsafe { &mut *(&raw mut WANTED) } }

fn folder() -> String { format!("{}/.cache", fileops::own()) }
fn file(n: usize) -> String { format!("{}/preview-{n}", folder()) }

/// Draw the picture in the middle of `area`. If it isn't there yet it will be made.
pub fn draw(g: &Graphics, area: Rect, path: &str, size: u64, time: u32) -> bool {
    if size == 0 || size > 64 << 20 { return false; }
    let of = Of { path: String::from(path), size, time };
    if let Some((_, picture)) = done().iter().find(|d| d.0 == of) {
        if let Some(p) = picture { p.draw_in(g, area); }
        return picture.is_some();
    }
    let working = unsafe { (*(&raw const WORK)).as_ref() }.is_some_and(|w| w.1.contains(&of));
    if !working && !wanted().contains(&of) { wanted().push(of); }
    false
}

/// Have the next ones made. Those asked for last come first: they are on the screen.
pub fn poll() {
    if unsafe { (*(&raw const WORK)).is_some() } || wanted().is_empty() { return; }
    let from = wanted().len().saturating_sub(if unsafe { ALONE } { 1 } else { AT_ONCE });
    let now: Vec<Of> = wanted().split_off(from).into_iter().rev().collect();
    if wanted().len() > KEPT { wanted().clear(); }
    let _ = fileops::mkdir(&folder());
    let side = format!("{SIDE}");
    let mut args = Vec::from([String::from("--small"), side]);
    for (n, of) in now.iter().enumerate() { args.extend([of.path.clone(), file(n)]); }
    let args: Vec<&[u8]> = args.iter().map(|a| a.as_bytes()).collect();
    let started = programs::find("photos").and_then(|code| unsafe { scheduler::spawn_with(code, "photos", &args) }.ok());
    match started {
        Some(pid) => unsafe { WORK = Some((pid, now)); },
        None => done().extend(now.into_iter().map(|of| (of, None))),
    }
}

/// A program ended. True if there is something new to draw.
pub fn ended(pid: scheduler::Pid) -> bool {
    let work = unsafe { &mut *(&raw mut WORK) };
    let Some((_, files)) = work.take_if(|w| w.0 == pid) else { return false };
    let several = files.len() > 1;
    if !several && wanted().is_empty() { unsafe { ALONE = false; } }
    for (n, of) in files.into_iter().enumerate() {
        let data = fileops::read(&file(n));
        if data.is_none() && several { unsafe { ALONE = true; } wanted().push(of); continue; }
        let picture = data.and_then(|d| Picture::new(&d));
        let _ = crate::kernel::fs::rootfs::remove(&file(n));
        done().retain(|d| d.0.path != of.path);
        if done().len() >= KEPT { done().remove(0); }
        done().push((of, picture));
    }
    true
}

/// Somebody else is at the desktop now.
pub fn forget() { unsafe { DONE = Vec::new(); WANTED = Vec::new(); WORK = None; } }
