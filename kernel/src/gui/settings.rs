//! System Settings: pages with what can be changed and what there is to know,
//! some leading to deeper ones. Only things that really work are here.

extern crate alloc;
use alloc::{format, string::String, vec::Vec};

use super::file_view::{self as fv, Answer, Look, Rect};
use super::graphics::Graphics;
use super::icons::{self, Sign};
use super::prefs::{self, Key};
use super::quick_settings::address;
use super::terminal::{pop_key_event, EVENT_ARROW_DOWN, EVENT_ARROW_LEFT, EVENT_ARROW_UP, EVENT_PAGE_DOWN, EVENT_PAGE_UP};
use super::theme::{self, TITLE_H};
use super::window_manager::WindowManager;
use super::form::Form;
use super::{apps, calendar, fileops, fonts, wallpapers};
use crate::kernel::{fs::procfs, proc::hostname};
use crate::kernel::{accounts, ata, ext2, fat, net, programs, scheduler, shutdown, timer};
use crate::net_probe::{NetProbe, NetProbePhase, ProbeFailReason};
use crate::version;

#[derive(Clone, Copy, PartialEq)]
pub enum Page {
    System, About, Memory, Programs, Power,
    Appearance, Wallpaper, Dock,
    Display,
    Sound,
    Network, Adapter, Connection,
    Time, Zone,
    Apps, App(usize),
    Storage, Disks,
    Input, Shortcuts,
    Accounts,
}

/// The pages in the side bar.
const TOP: [(Page, Sign, u32); 10] = [
    (Page::System,     Sign::Info,     0xFF3F7FD6),
    (Page::Accounts,   Sign::People,   0xFF2CA352),
    (Page::Appearance, Sign::Drop,     0xFFC94F7C),
    (Page::Display,    Sign::Sun,      0xFFC98A1E),
    (Page::Sound,      Sign::Speaker,  0xFFB8478F),
    (Page::Network,    Sign::Globe,    0xFF12A0A0),
    (Page::Time,       Sign::Clock,    0xFFD9622F),
    (Page::Apps,       Sign::Apps,     0xFF8A5CCB),
    (Page::Storage,    Sign::Disk,     0xFF6A7186),
    (Page::Input,      Sign::Keyboard, 0xFF2F9A6A),
];

impl Page {
    fn title(self) -> &'static str {
        match self {
            Page::System => "System", Page::About => "About", Page::Memory => "Memory",
            Page::Programs => "Running programs", Page::Power => "Power",
            Page::Appearance => "Appearance", Page::Wallpaper => "Wallpaper", Page::Dock => "Dock",
            Page::Display => "Display", Page::Sound => "Sound", Page::Network => "Network", Page::Adapter => "Network card",
            Page::Connection => "Connection test", Page::Time => "Date & time", Page::Zone => "Time zone",
            Page::Apps => "Apps", Page::App(i) => apps::APPS[i].name,
            Page::Storage => "Storage", Page::Disks => "Disks",
            Page::Accounts => "Accounts", Page::Input => "Mouse & keyboard", Page::Shortcuts => "Shortcuts",
        }
    }

    /// The page this one is reached from.
    fn parent(self) -> Option<Page> {
        Some(match self {
            Page::About | Page::Memory | Page::Programs | Page::Power => Page::System,
            Page::Wallpaper | Page::Dock => Page::Appearance,
            Page::Adapter | Page::Connection => Page::Network,
            Page::Zone => Page::Time,
            Page::App(_) => Page::Apps,
            Page::Disks => Page::Storage,
            Page::Shortcuts => Page::Input,
            _ => return None,
        })
    }

    fn top(self) -> Page { self.parent().map_or(self, Page::top) }
}

/// Minutes from Greenwich and places that have it. In winter: see `Page::Zone`.
const ZONES: [(i32, &str); 28] = [
    (-600, "Honolulu"), (-540, "Anchorage"), (-480, "Los Angeles, Vancouver"), (-420, "Denver, Phoenix"),
    (-360, "Chicago, Mexico City"), (-300, "New York, Toronto, Lima"), (-240, "Halifax, Santiago"),
    (-210, "St. John's"), (-180, "Buenos Aires, Sao Paulo"), (-60, "Azores"),
    (0, "London, Lisbon, Accra"), (60, "Berlin, Paris, Lagos"), (120, "Athens, Cairo, Johannesburg"),
    (180, "Istanbul, Moscow, Nairobi"), (210, "Tehran"), (240, "Dubai, Baku"), (270, "Kabul"),
    (300, "Karachi, Tashkent"), (330, "Mumbai, Delhi, Colombo"), (345, "Kathmandu"), (360, "Dhaka, Almaty"),
    (390, "Yangon"), (420, "Bangkok, Jakarta, Hanoi"), (480, "Beijing, Singapore, Perth"),
    (540, "Tokyo, Seoul"), (570, "Adelaide, Darwin"), (600, "Sydney, Brisbane"), (720, "Auckland, Fiji"),
];

/// More places that somebody may type, by their zones.
const CITIES: [(i32, &str); 12] = [
    (-480, "San Francisco, San Diego, Seattle, Las Vegas"), (-360, "Dallas, Houston, Austin"),
    (-300, "Washington, Boston, Miami, Atlanta, Montreal, Bogota"), (-180, "Rio de Janeiro, Brasilia, Montevideo"),
    (0, "Dublin, Reykjavik, Greenwich, UTC"), (60, "Madrid, Rome, Amsterdam, Brussels, Vienna, Zurich, Stockholm, Oslo, Copenhagen, Warsaw, Prague, Budapest"),
    (120, "Helsinki, Kyiv, Kiev, Bucharest, Jerusalem, Cape Town"), (180, "Riyadh, Baghdad, Kuwait, Doha"),
    (300, "Lahore, Islamabad"), (330, "Kolkata, Chennai, Bengaluru, Bangalore, Hyderabad, Pune, Ahmedabad, Lucknow, Jaipur"),
    (420, "Ho Chi Minh City"), (480, "Shanghai, Hong Kong, Taipei, Manila, Kuala Lumpur"),
];

/// The zone that somebody means: with a place, or a time such as `+5:30`.
pub fn zone_named(text: &str) -> Option<i32> {
    let text = text.trim().to_ascii_lowercase();
    let time = text.strip_prefix("utc").or(text.strip_prefix("gmt")).unwrap_or(&text).trim();
    if let Some(rest) = time.strip_prefix(['+', '-']) {
        let (h, m) = rest.split_once(':').unwrap_or((rest, "0"));
        let (h, m) = (h.parse::<u32>().ok().filter(|&h| h <= 14)?, m.parse::<u32>().ok().filter(|&m| m < 60)?);
        let minutes = (h * 60 + m) as i32;
        let (least, most) = prefs::range(Key::Zone);
        return Some(if time.starts_with('-') { -minutes } else { minutes }).filter(|z| (least..=most).contains(z));
    }
    if text.len() < 3 { return None; }
    let place = |exact: bool| ZONES.iter().chain(&CITIES).find(|z| z.1.split(", ").any(|p| {
        let p = p.to_ascii_lowercase();
        if exact { p == text } else { p.starts_with(&text) }
    })).map(|z| z.0);
    place(true).or_else(|| place(false))
}

fn zone_text(minutes: i32) -> String {
    let m = minutes.unsigned_abs();
    format!("UTC{}{:02}:{:02}", if minutes < 0 { '-' } else { '+' }, m / 60, m % 60)
}

#[derive(Clone, Copy, PartialEq)]
enum Cmd {
    Go(Page), Back,
    Set(Key, i32),
    Slide(Key, i32, i32), // smallest and largest value
    Pin(usize), Launch(usize),
    End(scheduler::Pid),
    TestNetwork,
    Restart, Off,
    Ask(Asking),
    /// The user with this number.
    RemoveUser(u32),
    RemovePassword,
}

/// What a form is for.
#[derive(Clone, Copy, PartialEq)]
enum Asking { Password, FullName, LoginName, ComputerName, NewUser }

impl Cmd {
    /// These ask for a second click.
    fn drastic(self) -> bool { matches!(self, Cmd::End(_) | Cmd::Restart | Cmd::Off | Cmd::RemoveUser(_) | Cmd::RemovePassword) }
}

enum Row {
    /// Ends the card above and names the next.
    Heading(&'static str),
    Note(String),
    Banner,
    AppBanner(usize),
    Info(&'static str, String),
    Link { sign: Sign, label: &'static str, detail: String, to: Page },
    AppLink(usize),
    Switch { label: String, detail: &'static str, on: bool, cmd: Cmd },
    Slider { label: &'static str, key: Key, min: i32, max: i32, unit: &'static str },
    Choice { label: &'static str, key: Key, options: &'static [&'static str] },
    Pick { label: String, detail: &'static str, on: bool, cmd: Cmd },
    Button { label: String, detail: String, button: &'static str, cmd: Cmd },
    /// How much of something is used.
    Usage { label: &'static str, used: u64, total: u64 },
    Accents,
    /// The first one in this line, and how many there may be.
    Wallpapers(usize, usize),
    Shortcut(&'static str, &'static str),
}

const SIDE_W: u64 = 220;
const HEAD_H: u64 = 76;
const PAD: u64 = 28;
/// Small wallpapers: size and distance.
const THUMB: (u64, u64, u64) = (166, 93, 14);

/// What a click does, and what the desktop then has to do.
pub enum Action { None, Redraw, Launch(usize) }

pub struct Settings {
    window_id: usize,
    page:      Page,
    scroll:    u64,
    longest:   u64, // the furthest it scrolls
    zones:     Vec<(Rect, Cmd)>,
    hover:     Option<Cmd>,
    /// Pressed once and waiting for the second click.
    sure:      Option<Cmd>,
    sliding:   Option<(Rect, Key, i32, i32)>,
    probe:     NetProbe,
    /// Used and total bytes of the FAT disk; it takes a moment to find out.
    fat:       Option<(u64, u64)>,
    form:      Option<(Form, Asking)>,
}

/// The wallpapers in small.
static mut THUMBS: Vec<Vec<u32>> = Vec::new();
pub fn forget_thumbs() { unsafe { THUMBS = Vec::new(); } }

/// Used and total bytes.
pub fn memory() -> (u64, u64) {
    let (used, total) = crate::kernel::paging_allocator::frame_stats();
    (used as u64 * 4096, total as u64 * 4096)
}

fn uptime() -> String {
    let s = unsafe { timer::get_ticks() } / 100;
    match (s / 86_400, s / 3600 % 24, s / 60 % 60) {
        (0, 0, 0) => format!("{} seconds", s),
        (0, 0, m) => format!("{} min {} s", m, s % 60),
        (0, h, m) => format!("{} h {} min", h, m),
        (d, h, _) => format!("{} days {} h", d, h),
    }
}

fn running() -> Vec<scheduler::TaskInfo> {
    scheduler::task_infos().into_iter()
        .filter(|t| !matches!(t.state, scheduler::TaskState::Empty | scheduler::TaskState::Dead(_))).collect()
}

fn count(n: usize, what: &str) -> String { format!("{} {}{}", n, what, if n == 1 { "" } else { "s" }) }

impl Settings {
    pub fn new(window_id: usize, page: Page) -> Self {
        let mut s = Self { window_id, page, scroll: 0, longest: 0, zones: Vec::new(), hover: None, sure: None,
                           sliding: None, probe: NetProbe::new(), fat: None, form: None };
        s.go(page);
        s
    }

    pub fn window_id(&self) -> usize { self.window_id }

    pub fn go(&mut self, page: Page) {
        self.page = page;
        self.scroll = 0;
        self.hover = None;
        self.form = None;
        if page == Page::Storage { self.fat = unsafe { fat::usage() }; }
    }

    /// Something is counting or being tested here, so it is out of date soon.
    pub fn is_live(&self) -> bool {
        matches!(self.page, Page::About | Page::Memory | Page::Programs | Page::System | Page::Time)
    }

    /// Returns whether the connection test got further.
    pub fn tick(&mut self) -> bool { self.probe.tick() }

    // ── What is on the pages ─────────────────────────────────────────────────

    fn rows(&self, g: &Graphics, width: u64) -> Vec<Row> {
        let link = |sign, label, detail: String, to| Row::Link { sign, label, detail, to };
        let info = |label, value: &str| Row::Info(label, String::from(value));
        let note = |text: &str| Row::Note(String::from(text));
        let switch = |label: &str, detail, key| Row::Switch { label: String::from(label), detail, on: prefs::on(key), cmd: Cmd::Set(key, !prefs::on(key) as i32) };
        // Settings live in a file, which needs a disk to last.
        let kept = |rows: &mut Vec<Row>| if ext2::usage().is_none() {
            rows.push(note("The system isn't running from a disk now, so changes last until it is restarted."));
        };
        let mut r = Vec::new();
        match self.page {
            Page::System => {
                let (used, total) = memory();
                r.push(Row::Banner);
                r.push(link(Sign::Info, "About", String::from("Version, processor and what the system is made of"), Page::About));
                r.push(link(Sign::Chip, "Memory", format!("{} of {} in use", fv::size_text(used), fv::size_text(total)), Page::Memory));
                r.push(link(Sign::Pulse, "Running programs", count(running().len(), "program"), Page::Programs));
                r.push(link(Sign::Power, "Power", String::from("Restart or shut down"), Page::Power));
            }
            Page::About => {
                r.push(Row::Banner);
                r.push(info("Version", version::VERSION));
                r.push(info("Release", version::CODENAME));
                r.push(info("Built on", version::BUILD_DATE));
                r.push(Row::Heading("THIS COMPUTER"));
                r.push(Row::Button { label: String::from("Name"), detail: String::from(hostname::get()), button: "Change", cmd: Cmd::Ask(Asking::ComputerName) });
                r.push(Row::Info("Processor", procfs::processor()));
                r.push(Row::Info("Memory", fv::size_text(memory().1)));
                r.push(Row::Info("On for", uptime()));
                r.push(Row::Heading("UNDER THE HOOD"));
                r.push(info("Architecture", version::ARCH));
                r.push(info("Kernel written in", version::KERNEL_LANG));
                r.push(info("Started by", version::BOOTLOADER));
            }
            Page::Memory => {
                let (used, total) = memory();
                r.push(Row::Usage { label: "In use", used, total });
                r.push(Row::Info("Used", fv::size_text(used)));
                r.push(Row::Info("Free", fv::size_text(total - used.min(total))));
                r.push(Row::Info("Total", fv::size_text(total)));
                r.push(note("Files outside a disk are kept in memory too, and count as used."));
            }
            Page::Programs => {
                for t in running() {
                    let state = match t.state {
                        scheduler::TaskState::Running | scheduler::TaskState::Ready => "working",
                        _ => "waiting",
                    };
                    r.push(Row::Button {
                        label: String::from_utf8_lossy(&t.name[..t.name_len]).into_owned(),
                        detail: format!("Number {}, {}", t.pid, state), button: "End", cmd: Cmd::End(t.pid),
                    });
                }
                r.push(if r.is_empty() { note("Nothing is running besides the system itself. Terminal, Files, Notepad and Settings are part of it.") }
                       else { note("Ending a program closes its windows, and what wasn't saved in it is lost. The system starts \"wayland\" again by itself: Linux programs need it for their windows.") });
            }
            Page::Accounts => if let Some(me) = accounts::session() {
                let button = |label: &str, detail: &str, button, cmd| Row::Button { label: label.into(), detail: detail.into(), button, cmd };
                let (people, set) = (accounts::people(), accounts::has_password(&me.name));
                r.push(button(me.title(), if me.is_owner() { "You: the computer's owner, who may change everything" } else { "You" }, "Change", Cmd::Ask(Asking::FullName)));
                r.push(if me.is_owner() { button("Name to log in with", &me.name, "Change", Cmd::Ask(Asking::LoginName)) } else { info("Name to log in with", &me.name) });
                r.push(info("Home folder", &me.home));
                r.push(button("Password", if set { "Asked for when you log in and to unlock the screen" } else { "None: whoever switches the computer on can use it" },
                              if set { "Change" } else { "Set" }, Cmd::Ask(Asking::Password)));
                if me.is_owner() {
                    if set && people.len() == 1 { r.push(button("No password", "Start without asking anybody", "Remove", Cmd::RemovePassword)); }
                    r.push(Row::Heading("OTHER PEOPLE"));
                    for p in people.iter().filter(|p| !p.is_owner()) { r.push(button(p.title(), &format!("{}, files in {}", p.name, p.home), "Remove", Cmd::RemoveUser(p.user))); }
                    if set { r.push(button("Somebody else", "With a password and files of their own", "Add", Cmd::Ask(Asking::NewUser))); }
                    r.push(note(if set { "Others can't read or change your files, and you can read theirs. When you remove somebody, their files stay in /home." }
                                else { "Set a password for yourself first. Then you can add other people." }));
                }
                kept(&mut r);
            },
            Page::Power => {
                r.push(Row::Button { label: String::from("Restart"), detail: String::from("Close everything and start again"), button: "Restart", cmd: Cmd::Restart });
                r.push(Row::Button { label: String::from("Shut down"), detail: String::from("Close everything and switch off"), button: "Shut down", cmd: Cmd::Off });
                r.push(note("Save your work first: programs aren't asked before the system stops."));
            }
            Page::Appearance => {
                r.push(Row::Heading("ACCENT COLOUR"));
                r.push(Row::Accents);
                r.push(Row::Heading("DESKTOP"));
                r.push(link(Sign::Picture, "Wallpaper", String::from(wallpapers::ALL[prefs::get(Key::Wallpaper) as usize].0), Page::Wallpaper));
                r.push(link(Sign::Dock, "Dock", String::from(if prefs::on(Key::DockHides) { "Hides by itself" } else { "Always there" }), Page::Dock));
                kept(&mut r);
            }
            Page::Wallpaper => {
                let columns = (width / (THUMB.0 + THUMB.2)).max(1) as usize;
                r.extend((0..wallpapers::count()).step_by(columns).map(|n| Row::Wallpapers(n, columns)));
            }
            Page::Dock => {
                r.push(Row::Choice { label: "Size", key: Key::DockSize, options: &["Small", "Medium", "Large"] });
                r.push(switch("Hide by itself", "It comes back when the pointer touches the bottom of the screen", Key::DockHides));
                r.push(Row::Heading("PROGRAMS IN THE DOCK"));
                for i in apps::all() {
                    if apps::APPS[i].example { continue; }
                    r.push(Row::Switch { label: String::from(apps::APPS[i].name), detail: "", on: apps::pinned(i), cmd: Cmd::Pin(i) });
                }
            }
            Page::Display => {
                let (w, h) = g.get_dimensions();
                r.push(Row::Slider { label: "Brightness", key: Key::Brightness, min: 20, max: 100, unit: "%" });
                r.push(Row::Heading("SCREEN"));
                r.push(Row::Info("Size", match g.scale() { 1 => format!("{} x {}", w, h), k => format!("{} x {}, everything {} times as large", w * k, h * k, k) }));
                r.push(info("Colours", "16.7 million (24 bit)"));
                r.push(note("The size is chosen when the computer starts. Brightness darkens the picture itself, not the lamp behind the screen."));
                kept(&mut r);
            }
            Page::Sound => {
                r.push(Row::Slider { label: "Volume", key: Key::Volume, min: 0, max: 100, unit: "%" });
                r.push(Row::Heading("SOUND CARD"));
                let there = crate::kernel::drivers::sound::is_present();
                r.push(info("State", if there { "HD Audio, ready" } else { "No sound card found" }));
                if there { r.push(Row::Info("Interruptions", format!("{} since the start", crate::kernel::drivers::sound::gaps()))); }
                if there { r.push(note("Up to 16 programs can play at the same time. Linux programs use it through ALSA.")); }
                kept(&mut r);
            }
            Page::Network => {
                let state = match net::config() {
                    None => "No network card found",
                    Some(c) if c.dhcp_ok => "Address received from the network",
                    Some(_) => "The network gave no address: a usual one is tried",
                };
                r.push(info("State", state));
                if let Some(c) = net::config() {
                    r.push(Row::Info("Address", address(c.ip)));
                    r.push(link(Sign::Chip, "Network card", String::from(net::nic_name()), Page::Adapter));
                    r.push(link(Sign::Pulse, "Connection test", String::from("See if the internet can be reached"), Page::Connection));
                }
            }
            Page::Adapter => if let Some(c) = net::config() {
                r.push(info("Name", net::nic_name()));
                let mac: Vec<String> = net::get_mac().unwrap_or_default().iter().map(|b| format!("{:02X}", b)).collect();
                r.push(Row::Info("Hardware address", mac.join(":")));
                r.push(Row::Heading("ADDRESSES"));
                r.push(Row::Info("This computer", format!("{}/{}", address(c.ip), c.prefix_len)));
                r.push(Row::Info("Router", address(c.gateway)));
                r.push(Row::Info("Name server", address(c.dns)));
            },
            Page::Connection => {
                let detail = match self.probe.phase {
                    NetProbePhase::Idle => String::from("Not tested yet"),
                    NetProbePhase::Connecting { .. } => String::from("Waiting for an answer.."),
                    NetProbePhase::Connected { ms } => format!("The internet answered after {} ms", ms.max(10)),
                    NetProbePhase::Failed { reason: ProbeFailReason::Timeout } => String::from("No answer within 10 seconds"),
                    NetProbePhase::Failed { .. } => String::from("The connection couldn't be started"),
                };
                r.push(Row::Button { label: String::from("Internet"), detail, button: "Test", cmd: Cmd::TestNetwork });
                r.push(note("The test opens a connection to 1.1.1.1, a public name server, and closes it again. Nothing is sent."));
            }
            Page::Time => {
                r.push(Row::Info("Time", calendar::now_text()));
                r.push(Row::Info("Date", calendar::date_text()));
                r.push(Row::Heading("FORMAT AND PLACE"));
                r.push(switch("24-hour clock", "16:30 rather than 4:30 PM", Key::Clock24));
                r.push(link(Sign::Globe, "Time zone", zone_text(prefs::get(Key::Zone)), Page::Zone));
                kept(&mut r);
            }
            Page::Zone => {
                r.push(note("Summer time isn't added by itself. While it applies, choose the zone one hour further on."));
                for (offset, places) in ZONES {
                    r.push(Row::Pick { label: zone_text(offset), detail: places, on: prefs::get(Key::Zone) == offset, cmd: Cmd::Set(Key::Zone, offset) });
                }
            }
            Page::Apps => {
                let (examples, own): (Vec<usize>, Vec<usize>) = apps::all().into_iter().partition(|&i| apps::APPS[i].example);
                r.extend(own.into_iter().map(Row::AppLink));
                if !examples.is_empty() { r.push(Row::Heading("EXAMPLES")); }
                r.extend(examples.into_iter().map(Row::AppLink));
            }
            Page::App(i) => {
                let app = &apps::APPS[i];
                r.push(Row::AppBanner(i));
                r.push(Row::Button { label: String::from("Open"), detail: String::from("Start it in a new window"), button: "Open", cmd: Cmd::Launch(i) });
                r.push(Row::Switch { label: String::from("Keep in the dock"), detail: "", on: apps::pinned(i), cmd: Cmd::Pin(i) });
                r.push(Row::Heading("DETAILS"));
                r.push(info("Kind", if app.built_in { "Part of the desktop" } else { "Separate program" }));
                if let Some(code) = programs::find(app.id).filter(|_| !app.built_in) {
                    r.push(Row::Info("Size", fv::size_text(code.len() as u64)));
                    r.push(info("Name in the terminal", app.id));
                }
            }
            Page::Storage => {
                match ext2::usage() {
                    Some((block, blocks, free, inodes, free_inodes)) => {
                        let (total, free) = (block as u64 * blocks as u64, block as u64 * free as u64);
                        r.push(Row::Usage { label: "System disk", used: total - free, total });
                        r.push(Row::Info("Free", fv::size_text(free)));
                        r.push(Row::Info("Files and folders", format!("{} of at most {}", inodes - free_inodes, inodes)));
                    }
                    None => r.push(note("The system runs from memory: files outside a disk are gone after a restart.")),
                }
                if let Some((used, total)) = self.fat {
                    r.push(Row::Heading("FAT DISK, IN /DISK"));
                    r.push(Row::Usage { label: "FAT disk", used, total });
                    r.push(Row::Info("Free", fv::size_text(total - used)));
                }
                r.push(Row::Heading("HARDWARE"));
                r.push(link(Sign::Disk, "Disks", count(ata::disk_count(), "disk"), Page::Disks));
            }
            Page::Disks => {
                for i in 0..4 {
                    let Some((sectors, ..)) = ata::disk_info(i) else { continue };
                    r.push(Row::Info(["Disk 1", "Disk 2", "Disk 3", "Disk 4"][i], fv::size_text(sectors * 512)));
                }
                if r.is_empty() { r.push(note("No disk is connected.")); }
            }
            Page::Input => {
                r.push(Row::Heading("MOUSE"));
                r.push(Row::Choice { label: "Pointer speed", key: Key::PointerSpeed, options: &["Slowest", "Slow", "Normal", "Fast", "Fastest"] });
                r.push(switch("Turn the wheel's direction round", "Pages follow the fingers, as on a phone", Key::WheelReversed));
                r.push(Row::Heading("KEYBOARD"));
                r.push(link(Sign::Keyboard, "Shortcuts", String::from("Keys that save a trip with the mouse"), Page::Shortcuts));
                kept(&mut r);
            }
            Page::Shortcuts => {
                r.push(Row::Heading("DESKTOP"));
                r.push(Row::Shortcut("Windows / Command", "Show all programs"));
                r.push(Row::Shortcut("Alt + Tab", "Go to the next window"));
                r.push(Row::Shortcut("Windows / Command + L", "Lock the screen"));
                r.push(Row::Shortcut("Print or Windows + Shift + S", "Take a picture of the screen"));
                r.push(Row::Shortcut("Alt + Print", "Take a picture of the window in front"));
                r.push(Row::Shortcut("Escape", "Close a menu or panel"));
                r.push(Row::Heading("TERMINAL"));
                r.push(Row::Shortcut("Ctrl + Shift + C or Command + C", "Copy what is selected"));
                r.push(Row::Shortcut("Ctrl + Shift + V or Command + V", "Paste (also with the right mouse button)"));
                r.push(Row::Shortcut("Page Up / Page Down", "Look through the output"));
                r.push(Row::Shortcut("Ctrl + C", "Stop the program that is running"));
                r.push(Row::Heading("NOTEPAD"));
                r.push(Row::Shortcut("Ctrl + S", "Save"));
                r.push(Row::Shortcut("Ctrl + F", "Find"));
                r.push(Row::Shortcut("Ctrl + Z / Ctrl + Y", "Undo and do again"));
                r.push(Row::Heading("PHOTOS"));
                r.push(Row::Shortcut("Left / Right", "The picture before or after"));
                r.push(Row::Shortcut("+ / - or the wheel", "Zoom"));
                r.push(Row::Shortcut("0 / 1", "All of it / each pixel as it is"));
                r.push(Row::Shortcut("R", "Turn it"));
            }
        }
        r
    }

    // ── Input ────────────────────────────────────────────────────────────────

    pub fn process_input(&mut self, focused: bool) -> bool {
        let mut changed = false;
        while focused {
            let Some(ev) = pop_key_event() else { break };
            if let Some((form, _)) = &mut self.form {
                let answer = form.key(ev);
                self.answer(answer);
                changed = true;
                continue;
            }
            match ev {
                0x1B | 8 | EVENT_ARROW_LEFT => self.back(),
                EVENT_ARROW_UP   => self.scroll_by(1),
                EVENT_ARROW_DOWN => self.scroll_by(-1),
                EVENT_PAGE_UP    => self.scroll_by(6),
                EVENT_PAGE_DOWN  => self.scroll_by(-6),
                _ => continue,
            }
            changed = true;
        }
        changed
    }

    /// Go on with a form after a key or a click.
    fn answer(&mut self, answer: Answer) {
        if answer == Answer::Cancel { self.form = None; }
        let (Answer::Ok, Some((form, asking)), Some(me)) = (answer, &mut self.form, accounts::session().cloned()) else { return };
        let last = match asking { Asking::FullName | Asking::LoginName | Asking::ComputerName => None, Asking::NewUser => Some(2), Asking::Password => Some(accounts::has_password(&me.name) as usize) };
        if let Some(p) = last {
            if form.text(p).is_empty() { form.error = "Enter a password"; return; }
            if form.text(p) != form.text(p + 1) { form.error = "The two passwords are not the same"; return; }
        }
        // The kernel's call for programs checks who may do what.
        let result = match asking {
            Asking::FullName => accounts::call(8, &format!("{}\0{}", me.name, form.text(0).trim())),
            Asking::LoginName => accounts::call(9, &format!("{}\0{}", me.name, form.text(0).trim())),
            Asking::ComputerName => accounts::call(10, form.text(0).trim()),
            Asking::NewUser => accounts::call(3, &format!("{}\0{}\0{}", form.text(1).trim(), form.text(0).trim(), form.text(2))),
            Asking::Password if last == Some(1) => accounts::call(2, &format!("{}\0{}\0{}", me.name, form.text(0), form.text(1))),
            Asking::Password => accounts::call(2, &format!("{}\0\0{}", me.name, form.text(0))),
        };
        form.error = match result {
            0 => { self.form = None; accounts::set_session(accounts::by_number(me.user)); return }
            -1 => "Only the computer's owner may do that",
            -11 => "Wait a moment before you try again",
            -13 => "The password until now is not right",
            -17 => "There is a user or a folder in /home with that name",
            -22 if *asking == Asking::ComputerName => "Only letters, digits and - can be in it",
            -22 if matches!(asking, Asking::NewUser | Asking::LoginName) => "The name to log in with needs small letters a to z",
            -22 => "That is not possible",
            _ => "The accounts could not be saved",
        };
    }

    fn ask(&mut self, asking: Asking) {
        let Some(me) = accounts::session() else { return };
        let form = match asking {
            Asking::Password => {
                let all = [("Password until now", true), ("New password", true), ("The same again", true)];
                let set = accounts::has_password(&me.name);
                Form::new(format!("{} password", if set { "Change your" } else { "Set a" }), &all[!set as usize..], if set { "Change" } else { "Set" })
            }
            Asking::FullName => {
                let mut form = Form::new(String::from("What is your name?"), &[("Name", false)], "Save");
                form.set(0, me.title());
                form
            }
            Asking::LoginName => {
                let mut form = Form::new(String::from("Change your home folder and name to log in with"), &[("New name, like alice", false)], "Change");
                form.set(0, &me.name);
                form
            }
            Asking::ComputerName => {
                let mut form = Form::new(String::from("What is this computer called?"), &[("Name", false)], "Save");
                form.set(0, hostname::get());
                form
            }
            Asking::NewUser => Form::new(String::from("Add somebody"),
                &[("Name", false), ("Name to log in with, like alice", false), ("Password", true), ("The same again", true)], "Add"),
        };
        self.form = Some((form, asking));
    }

    fn back(&mut self) { if let Some(p) = self.page.parent() { self.go(p); } }

    /// Up for more than 0, as the wheel counts.
    pub fn scroll_by(&mut self, notches: i32) {
        self.scroll = (self.scroll as i64 + notches as i64 * 56).clamp(0, self.longest as i64) as u64;
    }

    fn at(&self, mx: u64, my: u64) -> Option<(Rect, Cmd)> { self.zones.iter().find(|z| z.0.has(mx, my)).copied() }

    pub fn mouse_move(&mut self, mx: u64, my: u64, held: bool, wm: &WindowManager) -> bool {
        if !held { self.sliding = None; }
        if let Some((form, _)) = &mut self.form { return form.mouse_move(mx, my); }
        if let Some((r, key, min, max)) = self.sliding { slide(r, key, min, max, mx); return true; }
        let here = wm.window_at(mx, my) == Some(self.window_id);
        let hover = self.at(mx, my).filter(|_| here).map(|z| z.1);
        core::mem::replace(&mut self.hover, hover) != hover
    }

    pub fn click(&mut self, mx: u64, my: u64) -> Action {
        if let Some((form, _)) = &mut self.form {
            let answer = form.click(mx, my);
            self.answer(answer);
            return Action::Redraw;
        }
        let sure = self.sure.take();
        let Some((r, cmd)) = self.at(mx, my) else { return if sure.is_some() { Action::Redraw } else { Action::None } };
        if cmd.drastic() && sure != Some(cmd) { self.sure = Some(cmd); return Action::Redraw; }
        match cmd {
            Cmd::Go(page)       => self.go(page),
            Cmd::Back           => self.back(),
            Cmd::Set(key, v)    => prefs::set(key, v),
            Cmd::Slide(key, min, max) => { self.sliding = Some((r, key, min, max)); slide(r, key, min, max, mx); }
            Cmd::Pin(i)         => prefs::set(Key::Pins, prefs::get(Key::Pins) ^ 1 << i),
            Cmd::Launch(i)      => return Action::Launch(i),
            Cmd::End(pid)       => if scheduler::may_signal_pid(pid) { unsafe { scheduler::kill(pid); } },
            Cmd::Ask(asking)    => self.ask(asking),
            Cmd::RemoveUser(id) => if let Some(p) = accounts::people().iter().find(|p| p.user == id) { accounts::call(4, &p.name); },
            Cmd::RemovePassword => { accounts::call(7, ""); }
            Cmd::TestNetwork    => self.probe.start(),
            Cmd::Restart        => { prefs::save(); shutdown::request(true) }
            Cmd::Off            => { prefs::save(); shutdown::request(false) }
        }
        Action::Redraw
    }

    // ── Drawing ──────────────────────────────────────────────────────────────

    pub fn draw(&mut self, g: &Graphics, wm: &WindowManager) {
        if !wm.is_window_visible(self.window_id) { return; }
        let Some(w) = wm.get_window(self.window_id) else { return };
        let area = Rect::new(w.x, w.y + TITLE_H, w.width, w.height.saturating_sub(TITLE_H));
        self.zones.clear();
        fv::fill(g, area, theme::BG);

        // A narrow window has room for the signs only.
        let side_w = if area.w < 640 { 60 } else { SIDE_W };
        fv::fill(g, Rect::new(area.x, area.y, side_w, area.h), theme::PANEL);
        g.fill_rect(area.x + side_w, area.y, 1, area.h, theme::LINE);
        for (i, (page, sign, color)) in TOP.into_iter().enumerate() {
            let r = Rect::new(area.x + 10, area.y + 14 + i as u64 * 42, side_w - 20, 38);
            if r.y + r.h > area.y + area.h { break; }
            let here = self.page.top() == page;
            if here { fv::smooth(g, r, 9, theme::selected()); } else if self.hover == Some(Cmd::Go(page)) { fv::smooth(g, r, 9, theme::HOVER); }
            g.fill_smooth_rect(r.x + 7, r.y + 6, 26, 26, 7, color);
            icons::sign(g, r.x + 12, r.y + 11, 16, sign, 0xFFFFFFFF);
            if side_w == SIDE_W { fv::text(g, Rect::new(r.x + 44, r.y, r.w - 48, r.h), page.title(), theme::TEXT); }
            self.zones.push((r, Cmd::Go(page)));
        }

        // The page's name, and the way back.
        let left = area.x + side_w + PAD;
        let width = area.w.saturating_sub(side_w + 2 * PAD).min(780);
        let mut x = left;
        if let Some(parent) = self.page.parent() {
            let r = Rect::new(left, area.y + 24, 32, 32);
            fv::smooth(g, r, 9, if self.hover == Some(Cmd::Back) { theme::BUTTON_ON } else { theme::BUTTON });
            icons::sign(g, r.x + 9, r.y + 9, 14, Sign::Left, theme::TEXT);
            self.zones.push((r, Cmd::Back));
            x += 46;
            // Every page on the way here can be gone back to.
            let r = Rect::new(x, area.y + 14, fonts::get_text_width(parent.title()), 20);
            fv::text(g, r, parent.title(), if self.hover == Some(Cmd::Go(parent)) { theme::TEXT } else { theme::accent_light() });
            self.zones.push((r, Cmd::Go(parent)));
            fonts::draw_string_large(g, x, area.y + 34, self.page.title(), theme::TEXT, 24, true);
        } else {
            fonts::draw_string_large(g, x, area.y + 22, self.page.title(), theme::TEXT, 32, true);
        }

        // The page itself, as far as it is scrolled.
        let view = Rect::new(area.x + side_w + 1, area.y + HEAD_H, area.w.saturating_sub(side_w + 1), area.h.saturating_sub(HEAD_H));
        let rows = self.rows(g, width);
        let heights: Vec<u64> = rows.iter().map(|r| row_height(r, width)).collect();
        self.longest = (heights.iter().sum::<u64>() + PAD).saturating_sub(view.h);
        self.scroll = self.scroll.min(self.longest);
        g.clip(view.x, view.y, view.w, view.h);
        // Positions are kept above zero by drawing nothing that starts above the screen.
        let mut y = view.y as i64 - self.scroll as i64;
        let mut i = 0;
        while i < rows.len() {
            if !in_card(&rows[i]) {
                if y >= 0 && y < (view.y + view.h) as i64 { self.draw_row(g, &rows[i], Rect::new(left, y as u64, width, heights[i]), view); }
                y += heights[i] as i64;
                i += 1;
                continue;
            }
            // Rows that belong together share a card.
            let end = (i..rows.len()).find(|&j| !in_card(&rows[j])).unwrap_or(rows.len());
            let tall: u64 = heights[i..end].iter().sum();
            let top = y.max(0);
            let bottom = y + tall as i64;
            if bottom > top {
                g.fill_smooth_rect(left, top as u64, width, (bottom - top) as u64, 12, theme::PANEL);
                g.stroke_smooth_rect(left, top as u64, width, (bottom - top) as u64, 12, 0xFFFFFFFF, 16);
            }
            for j in i..end {
                if y >= 0 && y < (view.y + view.h) as i64 {
                    self.draw_row(g, &rows[j], Rect::new(left, y as u64, width, heights[j]), view);
                    if j > i { g.fill_rect(left + 16, y as u64, width - 32, 1, theme::LINE); }
                }
                y += heights[j] as i64;
            }
            i = end;
        }
        g.unclip();
        if self.longest > 0 {
            let all = self.longest + view.h;
            let tall = (view.h * view.h / all).max(30);
            g.fill_smooth_rect(area.x + area.w - 9, view.y + (view.h - tall) * self.scroll / self.longest, 5, tall, 2, theme::BUTTON_ON);
        }
        if let Some((form, _)) = &mut self.form { form.draw(g, area); }
    }

    /// Something to click, as far as it is in sight.
    fn zone(&mut self, r: Rect, view: Rect, cmd: Cmd) {
        let (top, bottom) = (r.y.max(view.y), (r.y + r.h).min(view.y + view.h));
        if top < bottom { self.zones.push((Rect::new(r.x, top, r.w, bottom - top), cmd)); }
    }

    fn draw_row(&mut self, g: &Graphics, row: &Row, r: Rect, view: Rect) {
        let inner = Rect::new(r.x + 18, r.y, r.w.saturating_sub(36), r.h);
        let right = inner.x + inner.w;
        // A name with something smaller below it.
        let two = |x: u64, w: u64, label: &str, detail: &str| {
            if detail.is_empty() { fv::text(g, Rect::new(x, r.y, w, r.h), label, theme::TEXT); return; }
            fv::text(g, Rect::new(x, r.y + r.h / 2 - 20, w, 20), label, theme::TEXT);
            fv::text(g, Rect::new(x, r.y + r.h / 2, w, 20), detail, theme::DIM);
        };
        let hover = |cmd| if self.hover == Some(cmd) { fv::smooth(g, Rect::new(r.x + 4, r.y + 4, r.w - 8, r.h - 8), 9, theme::HOVER); };
        match row {
            Row::Heading(label) => fonts::draw_string_bold(g, r.x + 4, r.y + r.h - 24, label, theme::FAINT),
            Row::Note(text) => for (n, line) in fonts::wrap(text, r.w - 8).iter().enumerate() {
                fonts::draw_string(g, r.x + 4, r.y + 12 + n as u64 * 20, line, theme::DIM);
            },
            Row::Banner => {
                g.fill_smooth_rect(r.x + 18, r.y + 16, 60, 60, 15, theme::accent());
                icons::sign(g, r.x + 30, r.y + 28, 36, Sign::Logo, 0xFFFFFFFF);
                fonts::draw_string_large(g, r.x + 96, r.y + 18, version::NAME, theme::TEXT, 32, true);
                fonts::draw_string(g, r.x + 97, r.y + 54, &format!("Version {} \"{}\"", version::VERSION, version::CODENAME), theme::DIM);
            }
            Row::AppBanner(i) => {
                icons::draw(g, r.x + 18, r.y + 16, 60, apps::APPS[*i].icon);
                fonts::draw_string_large(g, r.x + 96, r.y + 18, apps::APPS[*i].name, theme::TEXT, 32, true);
                fv::text(g, Rect::new(r.x + 97, r.y + 52, r.w - 110, 20), apps::APPS[*i].desc, theme::DIM);
            }
            Row::Info(label, value) => {
                fv::text(g, inner, label, theme::DIM);
                let value = fv::fit(value, inner.w.saturating_sub(fonts::get_text_width(label) + 20));
                fv::text(g, Rect::new(right - fonts::get_text_width(&value), r.y, inner.w, r.h), &value, theme::TEXT);
            }
            Row::Shortcut(keys, what) => {
                let w = fonts::get_text_width(keys) + 20;
                fv::boxed(g, Rect::new(inner.x, r.y + 8, w, 26), 6, theme::LINE, theme::FIELD);
                fv::text(g, Rect::new(inner.x + 10, r.y, w, r.h), keys, theme::TEXT);
                fv::text(g, Rect::new(inner.x + 250, r.y, inner.w.saturating_sub(250), r.h), what, theme::DIM);
            }
            Row::Link { sign, label, detail, to } => {
                hover(Cmd::Go(*to));
                icons::sign(g, inner.x + 2, r.y + r.h / 2 - 11, 22, *sign, theme::accent_light());
                two(inner.x + 42, inner.w.saturating_sub(70), label, detail);
                icons::sign(g, right - 14, r.y + r.h / 2 - 7, 14, Sign::Right, theme::FAINT);
                self.zone(r, view, Cmd::Go(*to));
            }
            Row::AppLink(i) => {
                hover(Cmd::Go(Page::App(*i)));
                icons::draw(g, inner.x - 2, r.y + r.h / 2 - 17, 34, apps::APPS[*i].icon);
                two(inner.x + 46, inner.w.saturating_sub(74), apps::APPS[*i].name, apps::APPS[*i].desc);
                icons::sign(g, right - 14, r.y + r.h / 2 - 7, 14, Sign::Right, theme::FAINT);
                self.zone(r, view, Cmd::Go(Page::App(*i)));
            }
            Row::Switch { label, detail, on, cmd } => {
                hover(*cmd);
                let mut x = inner.x;
                if let Cmd::Pin(i) = cmd { if r.h < 60 && detail.is_empty() && self.page == Page::Dock { icons::draw(g, x, r.y + r.h / 2 - 13, 26, apps::APPS[*i].icon); x += 40; } }
                two(x, inner.w.saturating_sub(60 + x - inner.x), label, detail);
                fv::switch(g, right - 40, r.y + r.h / 2 - 11, *on);
                self.zone(r, view, *cmd);
            }
            Row::Pick { label, detail, on, cmd } => {
                hover(*cmd);
                fv::text(g, Rect::new(inner.x, r.y, 90, r.h), label, if *on { theme::accent_light() } else { theme::DIM });
                fv::text(g, Rect::new(inner.x + 110, r.y, inner.w.saturating_sub(140), r.h), detail, theme::TEXT);
                if *on { icons::sign(g, right - 18, r.y + r.h / 2 - 8, 16, Sign::Check, theme::accent_light()); }
                self.zone(r, view, *cmd);
            }
            Row::Button { label, detail, button, cmd } => {
                two(inner.x, inner.w.saturating_sub(130), label, detail);
                let b = Rect::new(right - 110, r.y + r.h / 2 - 16, 110, 32);
                let sure = self.sure == Some(*cmd);
                let look = if sure { Look::Danger } else if cmd.drastic() { Look::Plain } else { Look::Primary };
                fv::button(g, b, if sure { "Sure?" } else { button }, look, self.hover == Some(*cmd));
                self.zone(b, view, *cmd);
            }
            Row::Slider { label, key, min, max, unit } => {
                fv::text(g, inner, label, theme::TEXT);
                let v = prefs::get(*key);
                let s = Rect::new(inner.x + 150, r.y + r.h / 2 - 14, inner.w.saturating_sub(150 + 70), 28);
                fv::slider(g, s, ((v - min) * 1000 / (max - min)) as u64);
                let value = format!("{}{}", v, unit);
                fv::text(g, Rect::new(right - fonts::get_text_width(&value), r.y, 100, r.h), &value, theme::DIM);
                self.zone(s, view, Cmd::Slide(*key, *min, *max));
            }
            Row::Choice { label, key, options } => {
                fv::text(g, inner, label, theme::TEXT);
                let each = (inner.w.saturating_sub(150) / options.len() as u64).min(96);
                let all = Rect::new(right - each * options.len() as u64, r.y + r.h / 2 - 17, each * options.len() as u64, 34);
                fv::smooth(g, all, 9, theme::FIELD);
                for (n, option) in options.iter().enumerate() {
                    let o = Rect::new(all.x + n as u64 * each + 3, all.y + 3, each - 6, 28);
                    let cmd = Cmd::Set(*key, n as i32);
                    let on = prefs::get(*key) == n as i32;
                    if on { fv::smooth(g, o, 7, theme::accent()); } else if self.hover == Some(cmd) { fv::smooth(g, o, 7, theme::BUTTON); }
                    fv::text_centered(g, o, option, if on { 0xFFFFFFFF } else { theme::DIM });
                    self.zone(o, view, cmd);
                }
            }
            Row::Usage { label, used, total } => {
                let total = (*total).max(1);
                fv::text(g, Rect::new(inner.x, r.y + 12, inner.w, 20), label, theme::TEXT);
                let value = format!("{} of {} ({}%)", fv::size_text(*used), fv::size_text(total), used * 100 / total);
                fv::text(g, Rect::new(right - fonts::get_text_width(&value), r.y + 12, inner.w, 20), &value, theme::DIM);
                g.fill_smooth_rect(inner.x, r.y + 42, inner.w, 10, 5, theme::BUTTON);
                g.fill_smooth_rect(inner.x, r.y + 42, (inner.w * (*used).min(total) / total).max(10), 10, 5,
                                   if used * 100 / total >= 90 { theme::DANGER } else { theme::accent() });
            }
            Row::Accents => for (n, (name, color)) in theme::ACCENTS.into_iter().enumerate() {
                let c = Rect::new(inner.x + n as u64 * (inner.w / 6), r.y, inner.w / 6, r.h);
                let cmd = Cmd::Set(Key::Accent, n as i32);
                let on = prefs::get(Key::Accent) == n as i32;
                let x = c.x + c.w / 2 - 18;
                if on || self.hover == Some(cmd) { g.stroke_smooth_rect(x - 5, r.y + 11, 46, 46, 23, if on { color } else { theme::DIM }, 255); }
                g.fill_smooth_rect(x, r.y + 16, 36, 36, 18, color);
                if on { icons::sign(g, x + 9, r.y + 25, 18, Sign::Check, 0xFFFFFFFF); }
                fv::text_centered(g, Rect::new(c.x, r.y + 62, c.w, 20), name, if on { theme::TEXT } else { theme::DIM });
                self.zone(c, view, cmd);
            },
            Row::Wallpapers(first, columns) => {
                // Only the GUI loop gets here.
                let thumbs = unsafe { &mut *core::ptr::addr_of_mut!(THUMBS) };
                let (tw, th, gap) = THUMB;
                if thumbs.len() != wallpapers::count() { thumbs.clear(); thumbs.extend((0..wallpapers::count()).map(|i| wallpapers::render(i, tw * g.scale(), th * g.scale()))); }
                for (n, (name, _)) in wallpapers::ALL.iter().enumerate().take(thumbs.len()).skip(*first).take(*columns) {
                    let (x, y) = (r.x + 4 + (n - first) as u64 * (tw + gap), r.y + 6);
                    let cmd = Cmd::Set(Key::Wallpaper, n as i32);
                    let on = prefs::get(Key::Wallpaper) == n as i32;
                    if on || self.hover == Some(cmd) { g.fill_smooth_rect(x - 4, y - 4, tw + 8, th + 8, 6, if on { theme::accent() } else { theme::BUTTON_ON }); }
                    g.blit(x, y, tw, th, tw * g.scale(), &thumbs[n]);
                    fv::text(g, Rect::new(x + 2, y + th + 8, tw, 20), name, if on { theme::TEXT } else { theme::DIM });
                    self.zone(Rect::new(x, y, tw, th + 28), view, cmd);
                }
            }
        }
    }
}

fn slide(r: Rect, key: Key, min: i32, max: i32, mx: u64) {
    prefs::set(key, min + (fv::slider_at(r, mx) as i32 * (max - min) + 500) / 1000);
}

fn in_card(row: &Row) -> bool { !matches!(row, Row::Heading(_) | Row::Note(_) | Row::Wallpapers(..)) }

fn row_height(row: &Row, width: u64) -> u64 {
    match row {
        Row::Heading(_) => 46,
        Row::Note(text) => fonts::wrap(text, width - 8).len() as u64 * 20 + 24,
        Row::Banner | Row::AppBanner(_) => 92,
        Row::Info(..) | Row::Shortcut(..) => 42,
        Row::Pick { .. } => 40,
        Row::Switch { detail, .. } if detail.is_empty() => 48,
        Row::Usage { .. } => 70,
        Row::Accents => 92,
        Row::Wallpapers(..) => THUMB.1 + 40,
        _ => 62,
    }
}

/// Every file system is read once a page is opened, so say when it changed.
pub fn disk_changed(open: &mut [Settings]) {
    static SEEN: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
    let now = fileops::change_count();
    if SEEN.swap(now, core::sync::atomic::Ordering::Relaxed) == now { return; }
    for s in open.iter_mut().filter(|s| s.page == Page::Storage) { s.fat = unsafe { fat::usage() }; }
}
