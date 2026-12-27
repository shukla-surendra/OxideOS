//! Containers: processes that have a directory of the disk as their root, and
//! see other folders only if they are mounted there. `/proc` and `/dev` are
//! everybody's. Each has an address of its own; see `net/socket.rs`.
//!
//! This keeps programs apart that mean no harm. It is no wall against those
//! that do: all share one kernel, and there is no limit on time. Memory can have
//! one; see `limits`.
//!
//! A container is known by its root, which stays right over restarts, unlike a
//! pid. It exists as long as a process is in it, and ends with its first one.
//!
//! Paths are kept as they are outside, in `cwd`, open directories and so on.
//! `vfs::locate` takes them from inside to outside, `inside` goes back.

extern crate alloc;
use alloc::{format, string::String, vec::Vec};

use crate::kernel::fs::{rootfs, EINVAL, ENOENT, ENOTDIR};
use crate::kernel::scheduler::{self, Pid, Task, TaskState, CURRENT_PROC_IDX, SCHED, SIGKILL};

const EPERM: i64 = -1;
const ESRCH: i64 = -3;
const EBUSY: i64 = -16;
const ENOSYS: i64 = -38;
const EADDRINUSE: i64 = -98;

pub struct Container {
    name: String,
    root: String,
    /// Folders and files from outside: where they are inside, and outside.
    mounts: Vec<(String, String)>,
    /// Ports: the number outside, and inside.
    ports: Vec<(u16, u16)>,
    /// Slot of the first process.
    first: usize,
    /// The most memory that it may have, in bytes; 0 is no limit.
    pub memory: u64,
    /// What it uses, or somewhat more, as `limits` keeps it.
    pub counted: u64,
    /// Cycles of the processor that it had.
    cycles: u64,
}

/// Roots of containers in which a process had to end for lack of memory.
static mut LACKED_MEMORY: Vec<String> = Vec::new();
fn lacked() -> &'static mut Vec<String> { unsafe { &mut *(&raw mut LACKED_MEMORY) } }

pub fn lacked_memory(number: u16) {
    if let Some(c) = by_number(number) && !lacked().contains(&c.root) { lacked().push(c.root.clone()); }
}

/// A task's `container` is the place here plus one; 0 is none.
static mut LIST: Vec<Option<Container>> = Vec::new();

fn list() -> &'static mut Vec<Option<Container>> { unsafe { &mut *(&raw mut LIST) } }
fn task(slot: usize) -> &'static mut Task { unsafe { &mut (*(&raw mut SCHED)).tasks[slot] } }
fn me() -> &'static mut Task { task(unsafe { CURRENT_PROC_IDX }) }

/// What of `path` is below `dir`: empty or beginning with a slash.
fn below<'a>(path: &'a str, dir: &str) -> Option<&'a str> {
    path.strip_prefix(dir).filter(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn shared(path: &str) -> bool { ["/proc", "/dev"].iter().any(|d| below(path, d).is_some()) }

impl Container {
    /// Where the clean absolute path `path` of the container really is.
    pub fn outside(&self, path: &str) -> String {
        let mount = self.mounts.iter().filter_map(|(to, from)| Some((to.len(), from, below(path, to)?))).max_by_key(|m| m.0);
        match mount {
            Some((_, from, rest)) if from == "/" && !rest.is_empty() => rest.into(),
            Some((_, from, rest)) => format!("{from}{rest}"),
            None if shared(path) => path.into(),
            None => format!("{}{}", self.root, if path == "/" { "" } else { path }),
        }
    }

    /// The other way round. What the container cannot see is `/`.
    pub fn inside(&self, path: &str) -> String {
        if let Some(rest) = below(path, &self.root) { return if rest.is_empty() { "/".into() } else { rest.into() }; }
        let mount = self.mounts.iter().filter_map(|(to, from)| {
            Some((from.len(), to, below(path, if from == "/" { "" } else { from })?))
        }).max_by_key(|m| m.0);
        match mount {
            Some((_, to, rest)) => format!("{to}{rest}"),
            None if shared(path) => path.into(),
            None => "/".into(),
        }
    }

    pub fn host_name(&self) -> &str { if self.name.is_empty() { "oxideos" } else { &self.name } }

}

pub fn by_number(number: u16) -> Option<&'static mut Container> { list().get_mut((number as usize).checked_sub(1)?)?.as_mut() }

/// A process of the container was running for so long.
pub fn ran(number: u16, cycles: u64) { if let Some(c) = by_number(number) { c.cycles += cycles; } }

pub fn any() -> bool { list().iter().any(|c| c.is_some()) }

/// The number of the running process's container; 0 is none.
pub fn number() -> u16 { me().container }

/// The port of this machine that stands for `port` of a container.
pub fn published(number: u16, port: u16) -> Option<u16> {
    list().get((number as usize).checked_sub(1)?)?.as_ref()?.ports.iter().find(|p| p.1 == port).map(|p| p.0)
}

/// `/proc/net/hosts`, to which `/etc/hosts` of containers leads: the names of
/// all that run now.
pub fn hosts() -> String {
    let mut text = String::from("127.0.0.1\tlocalhost\n10.88.0.1\thost host.docker.internal\n");
    for (i, c) in list().iter().enumerate() {
        if let Some(c) = c { text.push_str(&format!("10.88.0.{}\t{}\n", i + 2, c.host_name())); }
    }
    text
}

/// Start the containers that are to run always, if there are any.
pub fn start_at_boot() {
    if !rootfs::list("/var/lib/oci/containers").is_some_and(|l| !l.is_empty()) { return; }
    let Some(code) = crate::kernel::programs::find("oci") else { return };
    let _ = unsafe { scheduler::spawn_with(code, "oci", &[b"start", b"--boot"]) };
}

/// The container of the running process.
pub fn current() -> Option<&'static Container> {
    list().get((me().container as usize).checked_sub(1)?)?.as_ref()
}

/// Whether the running process is a program of a container, which must not make
/// the calls of native programs: those know nothing of containers.
pub fn confined() -> bool { me().container != 0 && !me().guest }

/// A path as the running process knows it.
pub fn seen(path: &[u8]) -> Vec<u8> {
    match (current(), core::str::from_utf8(path)) {
        (Some(c), Ok(path)) => c.inside(path).into_bytes(),
        _ => path.into(),
    }
}

/// User and group of the running process.
pub fn ids() -> (u32, u32) { (me().uid, me().gid) }

/// May the running process know of the one with this pid, and send signals?
pub fn sees(pid: Pid) -> bool {
    let mine = me().container;
    mine == 0 || members(mine).any(|slot| task(slot).pid == pid)
        // a thread, which is not a member itself
        || scheduler::slots().any(|i| task(i).pid == pid && task(i).state != TaskState::Empty && task(task(i).leader).container == mine)
}

/// The same for all of a process group.
pub fn sees_group(group: Pid) -> bool {
    let mine = me().container;
    mine == 0 || scheduler::slots().all(|i| task(i).pgid != group || task(i).leader != i
        || matches!(task(i).state, TaskState::Empty | TaskState::Dead(_)) || task(i).container == mine)
}

/// Slots of the processes in a container.
fn members(id: u16) -> impl Iterator<Item = usize> {
    scheduler::slots().filter(move |&i| {
        let t = task(i);
        id != 0 && t.container == id && t.leader == i && t.state != TaskState::Empty
    })
}

fn find(root: &str) -> Option<u16> {
    list().iter().position(|c| c.as_ref().is_some_and(|c| c.root == root)).map(|i| i as u16 + 1)
}

/// The process in `slot` has ended. The first one takes the others with it.
pub fn process_ended(slot: usize) {
    let id = core::mem::take(&mut task(slot).container);
    if id == 0 { return; }
    let Some(c) = &mut list()[id as usize - 1] else { return };
    if c.first == slot {
        c.first = usize::MAX;
        for other in members(id) { unsafe { scheduler::send_signal(task(other).pid, SIGKILL); } }
    }
    if members(id).next().is_none() { list()[id as usize - 1] = None; }
}

/// `kill(-1)`: everybody in the container but the caller and the first process.
pub fn signal_others(signum: u8) -> i64 {
    let id = me().container;
    let (Some(c), mine) = (current(), me().pid) else { return EPERM };
    let first = c.first;
    let mut any = false;
    for slot in members(id).filter(|&s| s != first && task(s).pid != mine) {
        any = true;
        if signum != 0 { unsafe { scheduler::send_signal(task(slot).pid, signum); } }
    }
    if any { 0 } else { ESRCH }
}

/// The calls of `oci`, which are not open to programs in a container.
///
/// 0: make a container and be its first process. `text` has lines of words
///    with tabs between: `name NAME`, `root DIR`, `mount FROM TO`,
///    `port OUTSIDE INSIDE` and `memory BYTES`.
/// 1: join the one with the root `text`.
/// 2: send a signal to its first process; SIGKILL is for all of them.
/// 3: the pid of its first process.
/// 4: the last part of its address, 10.88.0.x.
/// 5: the bytes of memory it uses. 6: the most it may. 7: the cycles it had.
/// 8: how many processes it has.
/// 9: whether one had to end for lack of memory since this was last asked.
pub fn call(what: u64, text: &str, signum: u64) -> i64 {
    if me().container != 0 { return ENOSYS; }
    let result = match what {
        0 => enter(text),
        1 => find(text).ok_or(ESRCH).and_then(join),
        4 => find(text).map(|id| id as i64 + 1).ok_or(ESRCH),
        5 => find(text).map(|id| super::limits::used(id) as i64).ok_or(ESRCH),
        6 => find(text).and_then(by_number).map(|c| c.memory as i64).ok_or(ESRCH),
        7 => find(text).and_then(by_number).map(|c| c.cycles as i64).ok_or(ESRCH),
        8 => find(text).map(|id| members(id).count() as i64).ok_or(ESRCH),
        9 => Ok(lacked().iter().position(|r| r == text).map(|i| lacked().swap_remove(i)).is_some() as i64),
        2 | 3 => (|| {
            let id = find(text).ok_or(ESRCH)?;
            let first = list()[id as usize - 1].as_ref().ok_or(ESRCH)?.first;
            if what == 2 && signum == SIGKILL as u64 {
                for slot in members(id) { unsafe { scheduler::send_signal(task(slot).pid, SIGKILL); } }
                return Ok(0);
            }
            if first == usize::MAX { return Err(ESRCH); }
            let pid = task(first).pid;
            if what == 3 { return Ok(pid as i64); }
            let signum = u8::try_from(signum).map_err(|_| EINVAL)?;
            if unsafe { scheduler::send_signal(pid, signum) } { Ok(0) } else { Err(ESRCH) }
        })(),
        _ => Err(EINVAL),
    };
    result.unwrap_or_else(|e| e)
}

fn join(id: u16) -> Result<i64, i64> {
    let c = list()[id as usize - 1].as_ref().ok_or(ESRCH)?;
    let me = me();
    if c.root.len() >= me.cwd.len() { return Err(EINVAL); }
    me.cwd[..c.root.len()].copy_from_slice(c.root.as_bytes());
    me.cwd_len = c.root.len();
    (me.uid, me.gid) = (0, 0);
    me.container = id;
    me.guest = true;
    Ok(0)
}

fn enter(text: &str) -> Result<i64, i64> {
    let mut c = Container { name: String::new(), root: String::new(), mounts: Vec::new(), ports: Vec::new(), first: unsafe { CURRENT_PROC_IDX }, memory: 0, counted: 0, cycles: 0 };
    let mut mounts = Vec::new();
    for line in text.lines() {
        let mut words = line.split('\t');
        match (words.next(), words.next(), words.next()) {
            (Some("name"), Some(name), None) => c.name = name.into(),
            (Some("root"), Some(dir), None) => c.root = rootfs::follow(dir, true)?,
            (Some("mount"), Some(from), Some(to)) => mounts.push((from, to)),
            (Some("port"), Some(o), Some(i)) => c.ports.push((o.parse().map_err(|_| EINVAL)?, i.parse().map_err(|_| EINVAL)?)),
            (Some("memory"), Some(bytes), None) => c.memory = bytes.parse().map_err(|_| EINVAL)?,
            _ => return Err(EINVAL),
        }
    }
    if c.root.len() < 2 || !rootfs::on_ext2(&c.root) { return Err(EINVAL); }
    if !rootfs::is_dir(&c.root) { return Err(ENOTDIR); }
    if find(&c.root).is_some() { return Err(EBUSY); }
    let taken = |port: u16| list().iter().flatten().any(|c| c.ports.iter().any(|p| p.0 == port));
    if c.ports.iter().any(|p| taken(p.0)) { return Err(EADDRINUSE); }
    for (from, to) in mounts {
        let from = rootfs::follow(from, true)?;
        if rootfs::stat(&from).is_none() { return Err(ENOENT); }
        // Links on the way to it are those of the container.
        let to = c.inside(&rootfs::walk(to, true, &|p| c.outside(p))?);
        if to == "/" || shared(&to) { return Err(EINVAL); }
        c.mounts.push((to, from));
    }
    let place = list().iter().position(|c| c.is_none()).unwrap_or_else(|| { list().push(None); list().len() - 1 });
    if place > 252 { list().pop(); return Err(-11); } // no address is left
    list()[place] = Some(c);
    join(place as u16 + 1).inspect_err(|_| list()[place] = None)
}

/// `capget`: what the superuser may do beyond others, which is everything.
/// `header` is a version and a pid; each half of the bits comes as three words.
pub unsafe fn capabilities(header: u64, out: u64) -> i64 {
    use crate::kernel::sys::linux::put;
    const VERSION_3: u32 = 0x2008_0522;
    if let Err(e) = unsafe { put(header, VERSION_3) } { return e; }
    let all = if me().uid == 0 { [!0u32, 0x1FF] } else { [0, 0] };
    if out == 0 { return 0; }
    unsafe { put(out, [all[0], all[0], 0, all[1], all[1], 0]) }.err().unwrap_or(0)
}

/// The calls about user ids. Outside of containers there is one user, 1000.
/// Inside, a process starts as the superuser and can become another one. It is
/// only the name that changes: nothing is forbidden to anybody.
pub fn user_call(nr: u64, a: u64, b: u64, c: u64) -> Option<i64> {
    const SAME: u32 = u32::MAX;
    let me = me();
    let set = |id: &mut u32, allowed: bool, new: u64| {
        let new = new as u32;
        if new == SAME || new == *id { return 0; }
        if !allowed { return EPERM; }
        *id = new;
        0
    };
    let root = me.uid == 0;
    // Some change the user first and keep the right to change the group.
    let group = true;
    Some(match nr {
        102 | 107 => me.uid as i64,
        104 | 108 => me.gid as i64,
        116 => 0, // setgroups
        105 | 106 | 113 | 114 | 117 | 119 if me.container == 0 => 0,
        105 => set(&mut me.uid, root, a),
        106 => set(&mut me.gid, group, a),
        // Only the effective one, for a while: nothing depends on it here.
        113 | 114 if a as u32 == SAME => 0,
        117 | 119 if a as u32 == SAME && c as u32 == SAME => 0,
        113 => set(&mut me.uid, root, a),
        114 => set(&mut me.gid, group, a),
        117 => set(&mut me.uid, root, if a as u32 == SAME { b } else { a }),
        119 => set(&mut me.gid, group, if a as u32 == SAME { b } else { a }),
        _ => return None,
    })
}
