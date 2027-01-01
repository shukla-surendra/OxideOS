//! Who a process is: its user and groups, and the calls that change them.
//!
//! The machine's owner, user 1000, may do everything. Inside a container the
//! superuser, 0, may do everything with the container's files. All others are held
//! to the permissions of files; see `fs/permissions.rs`. Who there is: `accounts.rs`.

use super::binary::Binary;
use crate::kernel::fs::{EINVAL, permissions::{SETGID, SETUID}};
use crate::kernel::scheduler::{SCHED, USER};
use crate::kernel::smp::{self, current_proc};
use crate::kernel::sys::linux::{bytes, fillable, put};

const EPERM: i64 = -1;
/// As an argument: leave this one as it is.
const SAME: u32 = u32::MAX;
const MAX_GROUPS: usize = 32;

/// Real, effective and saved. The effective one counts; a program can go back to
/// the others.
#[derive(Clone, Copy)]
pub struct Ids {
    pub user:  [u32; 3],
    pub group: [u32; 3],
    /// Further groups.
    more:      [u32; MAX_GROUPS],
    count:     usize,
    /// After giving up being the superuser, the program may still choose its groups, until
    /// it starts another one: whether it asked for that, and whether it is so.
    keep:      bool,
    kept:      bool,
    /// No program that it starts may have more rights than it has (`PR_SET_NO_NEW_PRIVS`).
    /// For good, and for its children.
    limited:   bool,
}

impl Ids {
    pub const fn new(user: u32, group: u32) -> Self {
        Self { user: [user; 3], group: [group; 3], more: [0; MAX_GROUPS], count: 0, keep: false, kept: false, limited: false }
    }
    /// Who the process is once it runs the program `file`. One with the setuid or setgid
    /// bit runs as the user or group that it belongs to, whoever starts it.
    pub fn running(self, file: &Binary) -> Self {
        let (mut user, mut group) = (self.user[1], self.group[1]);
        if !self.limited && let Some((mode, uid, gid)) = file.owner() {
            if mode & SETUID != 0 { user = uid; }
            // Without the right for the group to run it, the bit means something else.
            if mode & (SETGID | 0o010) == SETGID | 0o010 { group = gid; }
        }
        Self { user: [self.user[0], user, user], group: [self.group[0], group, group], keep: false, kept: false, ..self }
    }
    /// Whether the program has other rights than the user that started it. Then it must
    /// not listen to them in everything: libraries leave out LD_PRELOAD, say.
    pub fn raised(&self) -> bool { self.user[0] != self.user[1] || self.group[0] != self.group[1] }
    /// The same limits as `other`.
    pub fn limited_as(self, other: &Self) -> Self { Self { limited: self.limited || other.limited, ..self } }
    /// Be in one more group.
    pub fn join(&mut self, group: u32) {
        if self.count < MAX_GROUPS && !self.is_in(group, false) { self.more[self.count] = group; self.count += 1; }
    }
    pub fn real(&self) -> (u32, u32) { (self.user[0], self.group[0]) }
    fn groups(&self) -> &[u32] { &self.more[..self.count] }
    /// `group` is one of its groups. `real`: as the user that started it.
    pub fn is_in(&self, group: u32, real: bool) -> bool {
        self.group[!real as usize] == group || self.groups().contains(&group)
    }
}

/// Whom the desktop works for now. It is part of the kernel and no process.
static mut ACTING: Option<Ids> = None;

/// The desktop does something for the user with these ids, or (None) no longer. Returns
/// how it was before. While programs run it must be None; other cores don't heed it.
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
pub fn act_as(ids: Option<Ids>) -> Option<Ids> { unsafe { core::mem::replace(&mut *(&raw mut ACTING), ids) } }

/// Whether it does now. Otherwise the kernel's own use of files is not checked.
pub fn acting() -> bool { smp::this().id == 0 && unsafe { (*(&raw const ACTING)).is_some() } }

/// Do something for the system itself, whoever is at the desktop.
pub fn as_system<T>(f: impl FnOnce() -> T) -> T {
    let before = act_as(None);
    let result = f();
    act_as(before);
    result
}

fn mine() -> &'static mut Ids {
    unsafe {
        if smp::this().id == 0 && let Some(ids) = &mut *(&raw mut ACTING) { return ids; }
        &mut (*(&raw mut SCHED)).tasks[current_proc()].ids
    }
}

pub fn current() -> Ids { *mine() }

/// The effective user and group of the running process.
pub fn effective() -> (u32, u32) { (mine().user[1], mine().group[1]) }

fn may_all(user: u32) -> bool { user == 0 || user == USER && (acting() || super::container::number() == 0) }

/// May the running process do everything?
pub fn is_owner() -> bool { may_all(mine().user[1]) }
/// The same for the user that started it, which is what `access` asks about.
pub fn is_owner_really() -> bool { may_all(mine().user[0]) }

/// setreuid and setresuid, and the same for groups: real, effective, saved.
fn change(ids: &mut [u32; 3], new: [u32; 3], free: bool) -> i64 {
    if !free && new.iter().any(|n| *n != SAME && !ids.contains(n)) { return EPERM; }
    for (id, n) in ids.iter_mut().zip(new) { if n != SAME { *id = n; } }
    0
}

/// The calls about user ids. `None`: it is not one of these.
pub unsafe fn call(nr: u64, a: u64, b: u64, c: u64) -> Option<i64> {
    let me = mine();
    let owner = is_owner();
    let groups_free = owner || me.kept;
    let (x, y, z) = (a as u32, b as u32, c as u32);
    let store = |r: Result<(), i64>| r.err().unwrap_or(0);
    let result = match nr {
        102 => me.user[0] as i64,
        104 => me.group[0] as i64,
        107 => me.user[1] as i64,
        108 => me.group[1] as i64,
        105 | 106 if x == SAME => EINVAL,
        // setuid, setgid: all three, if one may; else only the effective one
        105 => change(&mut me.user, if owner { [x; 3] } else { [SAME, x, SAME] }, owner),
        106 => change(&mut me.group, if groups_free { [x; 3] } else { [SAME, x, SAME] }, groups_free),
        113 | 114 => {
            let (ids, free) = if nr == 113 { (&mut me.user, owner) } else { (&mut me.group, groups_free) };
            let saved = if x != SAME || y != SAME && y != ids[0] { if y != SAME { y } else { ids[1] } } else { SAME };
            change(ids, [x, y, saved], free)
        }
        117 => change(&mut me.user, [x, y, z], owner),
        119 => change(&mut me.group, [x, y, z], groups_free),
        118 => store([a, b, c].into_iter().zip(me.user).try_for_each(|(p, id)| unsafe { put(p, id) })),
        120 => store([a, b, c].into_iter().zip(me.group).try_for_each(|(p, id)| unsafe { put(p, id) })),
        // getgroups: with no room given, how many there are
        115 if a == 0 => me.count as i64,
        115 if (x as usize) < me.count => EINVAL,
        115 => match unsafe { fillable(b, me.count as u64 * 4) } {
            Ok(to) => {
                for (to, id) in to.chunks_exact_mut(4).zip(me.groups()) { to.copy_from_slice(&id.to_ne_bytes()); }
                me.count as i64
            }
            Err(e) => e,
        },
        116 if !groups_free => EPERM,
        116 if a as usize > MAX_GROUPS => EINVAL,
        116 => match unsafe { bytes(b, a * 4) } {
            _ if a == 0 => { me.count = 0; 0 }
            Ok(from) => {
                for (id, from) in me.more.iter_mut().zip(from.chunks_exact(4)) { *id = u32::from_ne_bytes(from.try_into().unwrap()); }
                me.count = a as usize;
                0
            }
            Err(e) => e,
        },
        _ => return None,
    };
    if owner && !is_owner() { me.kept = me.keep; }
    Some(result)
}

/// `prctl(PR_SET_KEEPCAPS)`, and the question whether it is set.
pub fn keep(on: Option<bool>) -> i64 {
    match on { Some(on) => { mine().keep = on; 0 } None => mine().keep as i64 }
}

/// `prctl(PR_SET_NO_NEW_PRIVS)`, and the question whether it is set.
pub fn limit() -> i64 { mine().limited = true; 0 }
pub fn limited() -> i64 { mine().limited as i64 }

/// `capget`: what the superuser may do beyond others, which is everything.
/// The computer's owner may do it all as well, but not as user 0, and is not told: bwrap
/// takes that for a mistake and gives up. `header` is a version and a pid; each half of the bits comes as three words.
pub unsafe fn capabilities(header: u64, out: u64) -> i64 {
    const VERSION_3: u32 = 0x2008_0522;
    const CHOOSE_GROUPS: u32 = 1 << 6;
    if let Err(e) = unsafe { put(header, VERSION_3) } { return e; }
    let all = if is_owner() && mine().user[1] == 0 { [!0u32, 0x1FF] } else if mine().kept { [CHOOSE_GROUPS, 0] } else { [0, 0] };
    if out == 0 { return 0; }
    unsafe { put(out, [all[0], all[0], 0, all[1], all[1], 0]) }.err().unwrap_or(0)
}
