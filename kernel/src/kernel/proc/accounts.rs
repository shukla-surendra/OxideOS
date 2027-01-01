//! Who may use this computer: the accounts in `/etc/passwd`, their groups, and their
//! passwords in `/etc/shadow`, all in the form that Linux programs know.
//!
//! User 1000 is the computer's owner and may do everything. While they have no
//! password, nobody is asked for one. Before others can be added, they must have one.
//!
//! Programs that log people in (`login`, `su`, `passwd`, `adduser`) ask for that with
//! one system call; see `call`. So they need no special rights of their own.

extern crate alloc;
use alloc::{format, string::String, vec::Vec};

use super::{env, hostname, ids, sha512};
use crate::kernel::fs::{permissions, rootfs, EACCES, EEXIST, EINVAL, ENOENT, ENOTEMPTY};
use crate::kernel::scheduler::{SCHED, USER};
use crate::kernel::smp::current_proc;
use crate::kernel::{random, timer, vfs};

const EPERM: i64 = -1;
const EAGAIN: i64 = -11;

const PASSWD: &str = "/etc/passwd";
const GROUP: &str = "/etc/group";
const SHADOW: &str = "/etc/shadow";

/// The numbers for people. Those below are the system's own.
const PEOPLE: core::ops::Range<u32> = USER..60_000;
/// After a wrong password: so many ticks until the next try.
const WAIT: u64 = 200;

#[derive(Clone)]
pub struct Account {
    pub name:  String,
    pub user:  u32,
    pub group: u32,
    /// What the person is called; empty if nobody said.
    pub full:  String,
    pub home:  String,
    pub shell: String,
}

impl Account {
    /// What to show for a name.
    pub fn title(&self) -> &str { if self.full.is_empty() { &self.name } else { &self.full } }
    pub fn is_owner(&self) -> bool { self.user == USER }

    /// Their user and groups, for a process.
    pub fn ids(&self) -> ids::Ids {
        let mut ids = ids::Ids::new(self.user, self.group);
        for line in text(GROUP).lines() {
            let mut parts = line.split(':');
            let (Some(number), Some(members)) = (parts.nth(2).and_then(|n| n.parse().ok()), parts.next()) else { continue };
            if members.split(',').any(|m| m == self.name) { ids.join(number); }
        }
        ids
    }
}

pub(super) fn text(path: &str) -> String { ids::as_system(|| rootfs::read(path)).map_or(String::new(), |d| String::from_utf8_lossy(&d).into_owned()) }

/// Replace a file as a whole, so that a power cut leaves the old one or the new one.
pub(super) fn store(path: &str, text: &str, mode: u16) -> Result<(), i64> {
    let new = format!("{path}.new");
    ids::as_system(|| {
        let _ = rootfs::remove(&new);
        rootfs::touch(&new)?;
        vfs::set_mode(&new, mode);
        vfs::set_owner(&new, 0, 0);
        rootfs::write(&new, text.as_bytes())?;
        rootfs::rename(&new, path).unwrap_or(Err(EINVAL))
    })
}

/// The lines of a file, but for the one of `name`; and that one's place and text.
fn without(path: &str, name: &str) -> (Vec<String>, Option<(usize, String)>) {
    let mut lines: Vec<String> = text(path).lines().filter(|l| !l.is_empty()).map(String::from).collect();
    let at = lines.iter().position(|l| l.split(':').next() == Some(name));
    let line = at.map(|i| (i, lines.remove(i)));
    (lines, line)
}

fn join(lines: Vec<String>) -> String { lines.join("\n") + "\n" }

fn every() -> impl Iterator<Item = Account> {
    let lines: Vec<String> = text(PASSWD).lines().map(String::from).collect();
    lines.into_iter().filter_map(|line| {
        let f: Vec<&str> = line.split(':').collect();
        let [name, _, user, group, full, home, shell] = f[..] else { return None };
        let or = |s: &str, other: &str| String::from(if s.is_empty() { other } else { s });
        Some(Account {
            name: name.into(), user: user.parse().ok()?, group: group.parse().ok()?,
            full: full.split(',').next().unwrap_or("").into(), home: or(home, "/"), shell: or(shell, "/bin/sh"),
        })
    })
}

/// The people that can log in.
pub fn people() -> Vec<Account> { every().filter(|a| PEOPLE.contains(&a.user) && !a.shell.ends_with("/nologin") && !a.shell.ends_with("/false")).collect() }
pub fn find(name: &str) -> Option<Account> { every().find(|a| a.name == name) }

pub fn by_number(user: u32) -> Option<Account> { every().find(|a| a.user == user) }

/// The computer's owner, also if the file is lost.
pub fn owner() -> Account {
    every().find(|a| a.user == USER).unwrap_or_else(|| Account {
        name: "oxide".into(), user: USER, group: USER, full: String::new(), home: "/".into(), shell: "/bin/sh".into(),
    })
}

/// What is kept of a password: `$6$salt$...`. None if there is none, or the account is locked.
fn kept(name: &str) -> Option<String> {
    let line = without(SHADOW, name).1?.1;
    line.split(':').nth(1).filter(|h| h.starts_with('$')).map(String::from)
}

pub fn has_password(name: &str) -> bool { kept(name).is_some() }

/// Whether people have to log in.
pub fn needed() -> bool { has_password(&owner().name) }

// ── Passwords ────────────────────────────────────────────────────────────────

/// Who tried a wrong password, and until when they have to wait.
static mut WAITING: Vec<(u32, u64)> = Vec::new();
fn waiting() -> &'static mut Vec<(u32, u64)> { unsafe { &mut *(&raw mut WAITING) } }

/// The account, if this is its password. EACCES: it is not. EAGAIN: too soon after the
/// last wrong one. Whether there is such an account it doesn't tell.
pub fn check(name: &str, password: &str) -> Result<Account, i64> {
    if password.is_empty() { return Err(EACCES); } // nobody has that, so it is no try
    // Whoever asks has to wait, not the account, which nobody can lock for others so.
    let asking = ids::effective().0;
    let now = unsafe { timer::get_ticks() };
    waiting().retain(|w| w.1 > now);
    if waiting().iter().any(|w| w.0 == asking) { return Err(EAGAIN); }
    let kept = kept(name);
    // As much work for a name that isn't there.
    let hash = sha512::crypt(password.as_bytes(), kept.as_deref().unwrap_or("$6$nobody$"));
    let same = match (&kept, &hash) {
        (Some(k), Some(h)) => k.len() == h.len() && k.bytes().zip(h.bytes()).fold(0, |all, (a, b)| all | a ^ b) == 0,
        _ => false,
    };
    match find(name) {
        Some(account) if same => Ok(account),
        _ => { waiting().push((asking, now + WAIT)); Err(EACCES) }
    }
}

pub fn set_password(name: &str, password: &str) -> Result<(), i64> { keep_hash(name, &hash(password)?) }

/// What to keep of a new password.
fn hash(password: &str) -> Result<String, i64> {
    if password.is_empty() || password.len() > 256 || password.contains(['\0', '\n']) { return Err(EINVAL); }
    let mut salt = [0u8; 16];
    // It is no secret; it only has to be another one each time.
    if !random::fill(&mut salt) { for (i, b) in salt.iter_mut().enumerate() { *b = (crate::kernel::cpu::cycles() >> (i % 5 * 3)) as u8; } }
    let salt: String = salt.iter().map(|b| sha512::LETTERS[*b as usize % 64] as char).collect();
    sha512::crypt(password.as_bytes(), &format!("$6${salt}$")).ok_or(EINVAL)
}

fn keep_hash(name: &str, hash: &str) -> Result<(), i64> {
    if find(name).is_none() { return Err(ENOENT); }
    let (mut lines, old) = without(SHADOW, name);
    let days = unsafe { crate::kernel::syscall::realtime_base(timer::get_ticks()) } / 86_400;
    let line = format!("{name}:{hash}:{days}:0:99999:7:::");
    lines.insert(old.map_or(lines.len(), |o| o.0), line);
    store(SHADOW, &join(lines), 0o600)
}

/// No password for the owner, so nobody is asked for one. Only while there are no others.
pub fn remove_password() -> Result<(), i64> {
    if people().len() > 1 { return Err(ENOTEMPTY); }
    store(SHADOW, &join(without(SHADOW, &owner().name).0), 0o600)
}

// ── Adding and removing ──────────────────────────────────────────────────────

pub fn good_name(name: &str) -> bool {
    (1..=31).contains(&name.len()) && name.as_bytes()[0].is_ascii_lowercase()
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_".contains(&b))
}

fn good_full(full: &str) -> bool { full.len() <= 100 && !full.contains([':', ',', '\n', '\0']) }

/// A new account with a home of its own.
pub fn add(name: &str, full: &str, password: &str) -> Result<Account, i64> {
    if !good_name(name) || !good_full(full) || password.is_empty() { return Err(EINVAL); }
    if !needed() { return Err(EPERM); }
    let groups = text(GROUP);
    if find(name).is_some() || groups.lines().any(|l| l.split(':').next() == Some(name)) { return Err(EEXIST); }
    let used: Vec<u32> = every().flat_map(|a| [a.user, a.group])
        .chain(groups.lines().filter_map(|l| l.split(':').nth(2)?.parse().ok())).collect();
    let number = PEOPLE.skip(1).find(|n| !used.contains(n) && !owns_home(*n)).ok_or(EINVAL)?;
    let home = format!("/home/{name}");
    // Somebody else's files are not for a new account that happens to have the name.
    ids::as_system(|| {
        if rootfs::stat(&home).is_some() { return Err(EEXIST); }
        rootfs::mkdir(&home)?;
        vfs::set_owner(&home, number, number);
        vfs::set_mode(&home, 0o700);
        Ok(())
    })?;
    store(GROUP, &format!("{}\n{name}:x:{number}:\n", groups.trim_end()), 0o644)?;
    store(PASSWD, &format!("{}\n{name}:x:{number}:{number}:{full}:{home}:/bin/sh\n", text(PASSWD).trim_end()), 0o644)?;
    set_password(name, password)?;
    find(name).ok_or(EINVAL)
}

/// Whether there are files left in `/home` of a user with this number, whose account is gone.
fn owns_home(user: u32) -> bool {
    ids::as_system(|| rootfs::list("/home").unwrap_or_default()).iter().any(|(name, _)| permissions::owner(&format!("/home/{name}")) == Some(user))
}

/// Remove an account. Its files stay, and are then for the computer's owner only.
pub fn remove(name: &str) -> Result<(), i64> {
    let account = find(name).ok_or(ENOENT)?;
    if account.is_owner() || !PEOPLE.contains(&account.user) { return Err(EPERM); }
    super::scheduler::end_user(account.user);
    for (path, mode) in [(SHADOW, 0o600), (PASSWD, 0o644), (GROUP, 0o644)] { store(path, &join(without(path, name).0), mode)?; }
    Ok(())
}

/// Another name to log in with, and a home of that name. The number stays, and with it
/// what belongs to them. Our own programs that are running learn of it, those for Linux
/// keep the old name.
pub fn rename(name: &str, new: &str) -> Result<(), i64> {
    let account = find(name).filter(|a| PEOPLE.contains(&a.user)).ok_or(ENOENT)?;
    if !good_name(new) { return Err(EINVAL); }
    if name == new && account.home != "/" { return Ok(()); }
    let taken = |path| name != new && text(path).lines().any(|l| l.split(':').next() == Some(new));
    if taken(PASSWD) || taken(GROUP) { return Err(EEXIST); }
    let home = ids::as_system(|| move_home(&account, new))?;

    // The password under both names first: at no time may there be an account without its own.
    let (_, kept) = without(SHADOW, name);
    if let Some((_, line)) = kept.filter(|_| name != new) {
        let (mut lines, _) = without(SHADOW, new);
        lines.push(format!("{new}{}", &line[name.len()..]));
        store(SHADOW, &join(lines), 0o600)?;
    }
    let (mut lines, old) = without(PASSWD, name);
    let (at, line) = old.ok_or(ENOENT)?;
    let mut parts: Vec<&str> = line.split(':').collect();
    (parts[0], parts[5]) = (new, &home);
    lines.insert(at, parts.join(":"));
    store(PASSWD, &join(lines), 0o644)?;
    let groups: String = text(GROUP).lines().filter(|l| !l.is_empty()).map(|line| {
        let mut parts: Vec<&str> = line.split(':').collect();
        if parts[0] == name { parts[0] = new; }
        let members: Vec<&str> = parts.get(3).map_or("", |m| m).split(',').map(|m| if m == name { new } else { m }).collect();
        let members = members.join(",");
        if let Some(m) = parts.get_mut(3) { *m = &members; }
        parts.join(":") + "\n"
    }).collect();
    store(GROUP, &groups, 0o644)?;
    if name != new { store(SHADOW, &join(without(SHADOW, name).0), 0o600)?; }
    if home != account.home && account.home != "/" { super::scheduler::folder_moved(&account.home, &home); }
    super::env::renamed(account.user, (name, new), (&account.home, &home));
    if session().is_some_and(|s| s.user == account.user) { set_session(find(new)); }
    Ok(())
}

/// Give `who` the home `/home/NEW`, and say where it is then. The computer's owner begins
/// with `/` as home, where the settings of programs are, and with their files in `/home`.
fn move_home(who: &Account, new: &str) -> Result<String, i64> {
    let to = format!("/home/{new}");
    if who.home == to { return Ok(to); }
    if rootfs::stat(&to).is_some() { return Err(EEXIST); }
    if who.home != "/" {
        // Without a disk a folder can't move. A home elsewhere was chosen by somebody.
        let moves = who.home == format!("/home/{}", who.name);
        return match moves.then(|| rootfs::rename(&who.home, &to)).flatten() { Some(r) => r.map(|_| to), None => Ok(who.home.clone()) };
    }
    rootfs::mkdir(&to)?;
    vfs::set_owner(&to, who.user, who.group);
    vfs::set_mode(&to, 0o700);
    let homes: Vec<String> = every().map(|a| a.home).collect();
    for dir in ["/", "/home/"] {
        for (name, _) in rootfs::list(dir).unwrap_or_default() {
            let from = format!("{dir}{name}");
            let own = match dir {
                "/" => name == "Documents" || name == "Downloads" || name.starts_with('.') && !name.starts_with(".oci"),
                // Not what is left of somebody else whose account is gone.
                _ => from != to && !homes.contains(&from) && permissions::owner(&from).is_none_or(|u| u == 0 || u == who.user),
            };
            if own && name != "." && name != ".." { let _ = rootfs::rename(&from, &format!("{to}/{name}")); }
        }
    }
    // `pkg` wrote that there for LibreOffice.
    let dirs = format!("{to}/.config/user-dirs.dirs");
    if let Some(text) = rootfs::read(&dirs) {
        rootfs::write(&dirs, String::from_utf8_lossy(&text).replace("=\"/Documents\"", "=\"$HOME/Documents\"").as_bytes())?;
    }
    Ok(to)
}

pub fn set_full_name(name: &str, full: &str) -> Result<(), i64> {
    if !good_full(full) { return Err(EINVAL); }
    let (mut lines, old) = without(PASSWD, name);
    let (at, line) = old.ok_or(ENOENT)?;
    let mut parts: Vec<&str> = line.split(':').collect();
    if parts.len() != 7 { return Err(EINVAL); }
    parts[4] = full;
    lines.insert(at, parts.join(":"));
    store(PASSWD, &join(lines), 0o644)
}

// ── The owner of a new system ────────────────────────────────────────────────

/// Made by the installer on the new disk: what `plan` noted.
const SETUP: &str = "/etc/oxide-setup";
/// There once the owner was asked for their name.
pub const ASKED: &str = "/etc/setup-done";

/// For the disk that will be installed next: name, full name, password (only its hash) and
/// name of the computer, a line each.
static mut PLANNED: String = String::new();

/// Note who will own the system that is installed next; with an empty name, nobody yet.
/// Without a password it asks nobody.
fn plan(name: &str, full: &str, password: &str, host: &str) -> Result<(), i64> {
    planned();
    if name.is_empty() { return Ok(()); }
    if name == "root" { return Err(EEXIST); }
    if !good_name(name) || !good_full(full) || !hostname::good(host) { return Err(EINVAL); }
    let hash = if password.is_empty() { String::new() } else { hash(password)? };
    unsafe { PLANNED = format!("{name}\n{full}\n{hash}\n{host}\n"); }
    Ok(())
}

/// What the installer writes to the new disk as `SETUP`; empty if nobody was asked.
pub fn planned() -> String { unsafe { core::mem::take(&mut *(&raw mut PLANNED)) } }

/// At the start: if the installer asked for the owner's name, give it to them now. The
/// power may fail at any point of this; then the next start does it again.
pub fn set_up() {
    let text = text(SETUP);
    if text.is_empty() { return; }
    let mut lines = text.lines();
    let mut next = || lines.next().unwrap_or("");
    let (name, full, hash, host) = (next(), next(), next(), next());
    let all = || {
        if hash.starts_with("$6$") { keep_hash(&owner().name, hash)?; }
        set_full_name(&owner().name, full)?;
        rename(&owner().name, name)?;
        hostname::set(host)
    };
    if all().is_err() { unsafe { crate::kernel::serial::SERIAL_PORT.write_str("accounts: what the installer asked for could not be set\n"); } }
    ids::as_system(|| { let _ = rootfs::write(ASKED, b""); let _ = rootfs::remove(SETUP); });
}

// ── Who sits at the desktop ──────────────────────────────────────────────────

static mut SESSION: Option<Account> = None;

/// Who is logged in on the desktop.
pub fn session() -> Option<&'static Account> { unsafe { (*(&raw const SESSION)).as_ref() } }
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
pub fn set_session(who: Option<Account>) { unsafe { SESSION = who; } }

/// Whether the running program may have windows and see the clipboard: only what the
/// person at the desktop runs.
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
pub fn at_desktop() -> bool { session().is_some_and(|s| s.user == ids::effective().0) }

// ── The system call ──────────────────────────────────────────────────────────

/// Make the running process one of `who`, with their home and environment.
fn become_user(who: &Account) {
    let task = unsafe { &mut (*(&raw mut SCHED)).tasks[current_proc()] };
    task.ids = who.ids().limited_as(&task.ids);
    let term = env::get(b"TERM").map(Vec::from);
    task.env = env::defaults(who);
    if let Some(term) = term { env::set(b"TERM", &term); }
    let home = if rootfs::is_dir(&who.home) && who.home.len() < task.cwd.len() { &who.home[..] } else { "/" };
    task.cwd[..home.len()].copy_from_slice(home.as_bytes());
    task.cwd_len = home.len();
}

/// The call of native programs. `text` has what it needs, with zeros between.
/// 0: log in, with name and password. Works for the computer's owner, who runs `login`.
/// 1: become NAME, with their password unless the computer's owner asks.
/// 2: change the password of NAME from OLD to NEW. The owner may leave out OLD.
/// 3: add NAME, with their full name and a password. 4: remove NAME.
/// 5: whether people have to log in. 6: whether NAME has a password.
/// 7: remove the owner's password. 8: change the full name of NAME.
/// 9: give NAME another name to log in with, and a home of that name.
/// 10: name this computer NAME.
/// 11: the system that is installed next belongs to NAME, with their full name, a password
/// or none, and a name for that computer. Without a NAME, to nobody yet.
pub fn call(what: u64, text: &str) -> i64 {
    let mut parts = text.split('\0');
    let mut next = || parts.next().unwrap_or("");
    let (name, second, third, fourth) = (next(), next(), next(), next());
    let owner = ids::is_owner();
    let done = |r: Result<(), i64>| r.err().unwrap_or(0);
    match what {
        0 | 1 => {
            let who = if what == 1 && owner { find(name).ok_or(ENOENT) } else { check(name, second) };
            match who { Ok(who) => { become_user(&who); 0 } Err(e) => e }
        }
        2 => {
            let own = find(name).is_some_and(|a| a.user == ids::effective().0);
            if !owner && !own { return EPERM; }
            if (!owner || !second.is_empty()) && let Err(e) = check(name, second) { return e; }
            done(set_password(name, third))
        }
        8 if !owner && find(name).is_none_or(|a| a.user != ids::effective().0) => EPERM,
        8 => done(set_full_name(name, second)),
        5 => needed() as i64,
        6 => has_password(name) as i64,
        3 | 4 | 7 | 9..=11 if !owner => EPERM,
        3 => done(add(name, second, third).map(|_| ())),
        4 => done(remove(name)),
        7 => done(remove_password()),
        9 => done(rename(name, second)),
        10 => done(hostname::set(name)),
        11 => done(plan(name, second, third, fourth)),
        _ => EINVAL,
    }
}
