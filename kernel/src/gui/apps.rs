//! The programs the desktop knows: for the dock, the launcher and Settings.

extern crate alloc;
use alloc::{boxed::Box, format, string::String, vec::Vec};

use super::fileops;
use super::icons::{self, Icon};
use super::prefs::{self, Key};
use crate::kernel::{fs::rootfs, programs};

pub struct App {
    /// What `spawn_program` starts.
    pub id:   &'static str,
    pub name: &'static str,
    pub desc: &'static str,
    pub icon: Icon,
    /// Part of the kernel, so there on every machine.
    pub built_in: bool,
    /// A small demonstration rather than something to work with.
    pub example:  bool,
    /// A package's: the command that starts it, and the name its windows have.
    pub command:  Option<&'static str>,
    windows:      &'static str,
}

const fn app(id: &'static str, name: &'static str, desc: &'static str, icon: Icon) -> App {
    App { id, name, desc, icon, built_in: false, example: false, command: None, windows: "" }
}
const fn built_in(id: &'static str, name: &'static str, desc: &'static str, icon: Icon) -> App {
    App { built_in: true, ..app(id, name, desc, icon) }
}
const fn example(id: &'static str, name: &'static str, desc: &'static str) -> App {
    App { example: true, ..app(id, name, desc, Icon::Program) }
}

/// The order is kept in the settings file (`Key::Pins`): add new ones at the end.
const OWN: [App; 18] = [
    built_in("filemanager", "Files", "Look through folders, copy and move files", Icon::Files),
    app("browser", "Browser", "Read the web", Icon::Browser),
    built_in("terminal", "Terminal", "Type commands", Icon::Terminal),
    built_in("notepad", "Notepad", "Write and edit text", Icon::Notepad),
    built_in("settings", "Settings", "Change how OxideOS looks and works", Icon::Settings),
    app("sysmon", "System Monitor", "See what is running", Icon::Monitor),
    app("calculator", "Calculator", "Work out sums", Icon::Calculator),
    app("sh", "Shell", "The small Unix shell", Icon::Shell),
    app("edit", "Edit", "A text editor for the keyboard", Icon::Edit),
    example("hello_rust", "Hello", "Says hello from Rust"),
    example("sysinfo", "System Info", "Prints the time since the start and the memory"),
    example("fib", "Fibonacci", "Prints the first Fibonacci numbers"),
    example("primes", "Primes", "Prints the primes up to 100"),
    app("photos", "Photos", "Look at pictures", Icon::Photos),
    example("countdown", "Countdown", "Counts down from 10"),
    example("spinner", "Spinner", "Turns a line for three seconds"),
    example("filetest", "File Test", "Writes a file and reads it back"),
    example("input", "Echo", "Repeats what you type"),
];

/// Those of packages, one for each line of the list. Their numbers follow after ours; None
/// where a package was removed.
static mut INSTALLED: Vec<Option<&'static App>> = Vec::new();
/// Size and time of the list when it was read.
static mut READ: Option<(u64, u32)> = None;
/// `pkg` writes it: see userspace/pkg/src/apps.rs.
const LIST: &str = "/var/lib/oxideos/apps";
const ICONS: &str = "/var/lib/oxideos/icons";
/// `Key::Pins` has 31 bits.
const MAX_INSTALLED: usize = 31 - OWN.len();

/// All of them, by number. A number from `index` or `all` is good until `reload`.
pub struct Apps;
pub static APPS: Apps = Apps;

// Only the GUI loop and the calls of programs, one at a time, get at the list.
fn installed() -> &'static [Option<&'static App>] { unsafe { &*core::ptr::addr_of!(INSTALLED) } }

impl core::ops::Index<usize> for Apps {
    type Output = App;
    fn index(&self, i: usize) -> &App {
        static GONE: App = app("", "Removed", "", Icon::Program);
        if i < OWN.len() { return &OWN_APPS[i]; }
        installed().get(i - OWN.len()).copied().flatten().unwrap_or(&GONE)
    }
}
static OWN_APPS: [App; OWN.len()] = OWN;

/// Read the list of installed programs again if it changed. True if so.
pub fn reload() -> bool {
    let now = rootfs::stat(LIST).map(|(_, size, time)| (size, time));
    if unsafe { READ } == now { return false; }
    let text = fileops::read(LIST).unwrap_or_default();
    let mut pictures = Vec::new();
    let list = String::from_utf8_lossy(&text).lines().take(MAX_INSTALLED).map(|line| {
        // It is kept: windows and the dock refer to it. The list changes seldom.
        let line: &'static str = Box::leak(Box::from(line));
        let mut parts = line.split('\t');
        let mut next = || parts.next().unwrap_or("");
        let (id, name, desc, command, windows) = (next(), next(), next(), next(), next());
        if name.is_empty() || command.is_empty() || id.contains('/') { return None; }
        let icon = fileops::read(&format!("{ICONS}/{id}")).and_then(|d| icons::Picture::new(&d)).map_or(Icon::Letter(name), |p| {
            pictures.push(p);
            Icon::Picture(pictures.len() - 1)
        });
        Some(&*Box::leak(Box::new(App { command: Some(command), windows, ..app(id, name, desc, icon) })))
    }).collect();
    unsafe { (INSTALLED, READ) = (list, now); }
    icons::set_pictures(pictures);
    true
}

/// The program that a window of this name belongs to.
pub fn of_window(name: &str) -> Option<&'static str> {
    installed().iter().flatten().find(|a| a.windows == name).or_else(|| installed().iter().flatten().find(|a| a.id.eq_ignore_ascii_case(name))).map(|a| a.id)
}

/// What opens files that are not text: their endings, a part of the program's id, what
/// follows its command, and what to say when it is not there.
const OPENERS: [(&[&str], &str, &str, &str); 3] = [
    (&["pdf", "webp"], "firefox", VIEWER, "Firefox shows these files. In the Terminal: pkg install firefox"),
    (&["odt", "ods", "odp", "odg", "doc", "docx", "rtf", "xls", "xlsx", "ppt", "pptx"], "libreoffice-startcenter", "",
        "LibreOffice opens these files. In the Terminal: pkg install libreoffice"),
    (&["mp4", "mkv", "webm", "avi", "mov", "mp3", "m4a", "ogg", "opus", "flac", "wav"], "vlc", "", "VLC plays these files. In the Terminal: pkg install vlc"),
];

/// As a viewer Firefox has settings of its own. Two of them must not share the user's
/// bookmarks and history at a time, and one may be open already. Not in /.mozilla: where
/// that exists, Firefox looks there for the user's, too.
const VIEWER: &str = "/.config/viewer";
const VIEWER_SETTINGS: &str = r#"user_pref("browser.aboutwelcome.enabled", false);
user_pref("browser.startup.homepage_override.mstone", "ignore");
user_pref("browser.startup.page", 0);
user_pref("browser.sessionstore.resume_from_crash", false);
user_pref("browser.shell.checkDefaultBrowser", false);
user_pref("datareporting.policy.dataSubmissionEnabled", false);
user_pref("termsofuse.bypassNotification", true);
"#;

/// The program for a file, and the command for the shell. None: it may be text. The error
/// says what is missing.
pub fn opener(path: &str) -> Option<Result<(&'static str, String), &'static str>> {
    let ending = fileops::file_name(path).rsplit_once('.')?.1.to_ascii_lowercase();
    let (_, id, options, missing) = OPENERS.iter().find(|o| o.0.contains(&ending.as_str()))?;
    let Some((name, command)) = installed().iter().flatten().find(|a| a.id.contains(id)).and_then(|a| Some((a.name, a.command?))) else {
        return Some(Err(missing));
    };
    let own = fileops::own();
    let mut options = String::from(*options);
    if options == VIEWER {
        let dir = &format!("{own}{VIEWER}");
        options = format!("--no-remote --profile {dir}");
        let file = format!("{dir}/user.js");
        if rootfs::stat(&file).is_none() {
            let _ = rootfs::mkdir(&format!("{own}/.config"));
            let _ = rootfs::mkdir(dir);
            let _ = fileops::write(&file, VIEWER_SETTINGS.as_bytes());
        }
    }
    Some(Ok((name, format!("{command} {options} '{}'", path.replace('\'', "'\\''")))))
}

/// What Photos shows.
pub fn is_picture(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, e)| ["png", "jpg", "jpeg", "gif", "bmp"].iter().any(|k| e.eq_ignore_ascii_case(k)))
}

/// In the dock to begin with: the first seven, and Photos.
pub const PINNED: i32 = 0b10_0000_0111_1111;

pub fn index(id: &str) -> Option<usize> {
    if id.is_empty() { return None; }
    OWN_APPS.iter().position(|a| a.id == id)
        .or_else(|| installed().iter().position(|a| a.is_some_and(|a| a.id == id)).map(|i| i + OWN.len()))
}

/// Whether this build has it.
pub fn present(app: &App) -> bool { app.built_in || app.command.is_some() || programs::find(app.id).is_some() }

/// Whether it is in the dock. For installed ones a bit says that it is not: they are
/// there until someone takes them out.
pub fn pinned(i: usize) -> bool { (prefs::get(Key::Pins) & 1 << i != 0) != (i >= OWN.len()) }

pub fn all() -> Vec<usize> { (0..OWN.len() + installed().len()).filter(|&i| present(&APPS[i])).collect() }
