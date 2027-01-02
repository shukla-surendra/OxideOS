//! Virtual Filesystem (VFS) layer for OxideOS.
//!
//! # Mount table (priority order)
//!
//! | Prefix       | Backend       |
//! |--------------|---------------|
//! | `/dev/shm/*` | files in memory (`kobj`) |
//! | `/dev/pts/*` | pseudo-terminals (`pty`) |
//! | `/dev/*`     | DevFS         |
//! | `/disk/*`    | FAT16         |
//! | `/ext2/*`    | ext2 (alias of `/`) |
//! | `/proc/*`, `/sys/*` | procfs |
//! | `/store/*`   | DiskStore     |
//! | `/`          | ext2, or RamFS if no ext2 disk is attached |

extern crate alloc;
use alloc::string::String;

use crate::kernel::procfs::{self, Node};
use crate::kernel::fs::{permissions, rootfs, ramfs::{FdBackend, FdEntry, RAMFS}};

// ── Resolved ──────────────────────────────────────────────────────────────

pub enum Resolved<'a> {
    RamFS     { path: &'a str },
    Fat16     { fat_path: &'a [u8] },
    Ext2      { path: &'a [u8] },
    /// A device by its name; empty is `/dev` itself.
    Dev       { name: &'a str },
    /// Shared memory by its name (`shm_open`); empty is `/dev/shm` itself.
    Shm       { name: &'a str },
    Proc      { path: &'a str },
    /// `/store` or `/store/<id>` — backed by the on-disk record store.
    DiskStore { path: &'a str },
}

fn device(name: &str) -> Option<FdBackend> {
    Some(match name {
        "tty"                => FdBackend::DevTty,
        "null"               => FdBackend::DevNull,
        "zero"               => FdBackend::DevZero,
        "random" | "urandom" => FdBackend::DevRandom,
        _ => return None,
    })
}

/// The number of the pseudo-terminal that a name in `/dev` stands for.
fn terminal(name: &str) -> Option<usize> {
    let n = name.strip_prefix("pts/")?;
    if n.starts_with('0') && n.len() > 1 || !n.bytes().all(|b| b.is_ascii_digit()) { return None; }
    n.parse().ok().filter(|&n| crate::kernel::pty::exists(n))
}

/// The same for an absolute path.
pub fn terminal_at(path: &str) -> Option<usize> { terminal(path.strip_prefix("/dev/")?) }

/// Whether this is a file in `/dev/snd`.
fn is_sound(name: &str) -> bool { matches!(name, "snd/controlC0" | "snd/pcmC0D0p") && crate::kernel::drivers::sound::is_present() }

/// Open a device that is a kernel object: an end of a pseudo-terminal, or the sound
/// card. `None`: it is none.
fn open_object(name: &str, flags: u32) -> Option<Result<crate::kernel::kobj::Id, i64>> {
    use crate::kernel::{drivers::sound, kobj, pty, scheduler};
    const O_NOCTTY:   u32 = 0x100;
    const O_NONBLOCK: u32 = 0x800;
    const ENXIO:      i64 = -6;
    let object = match name {
        "ptmx" => kobj::pty_master(),
        // A session that never had a terminal, or lost it, has not even the console.
        "snd/controlC0" if sound::is_present() => kobj::sound(true),
        "snd/pcmC0D0p" if sound::is_present() => kobj::sound(false),
        "tty" => match scheduler::current_ids() {
            (_, _, 0) => return None,
            (_, _, session) => pty::of_session(session).ok_or(ENXIO).and_then(kobj::pty_slave),
        },
        _ => {
            let n = terminal(name)?;
            kobj::pty_slave(n).inspect(|_| if flags & O_NOCTTY == 0 { pty::adopt(n); })
        }
    };
    Some(object.inspect(|&id| kobj::set_nonblock(id, flags & O_NONBLOCK != 0)))
}

pub fn resolve<'a>(path: &'a str) -> Resolved<'a> {
    if path == "/dev/shm" || path.starts_with("/dev/shm/") {
        return Resolved::Shm { name: path.get(9..).unwrap_or("") };
    }
    if path.starts_with("/dev/") || path == "/dev" {
        return Resolved::Dev { name: path.get(5..).unwrap_or("") };
    }
    if path == "/disk" || path.starts_with("/disk/") {
        return Resolved::Fat16 { fat_path: path.as_bytes() };
    }
    if path == "/ext2" || path.starts_with("/ext2/") {
        return Resolved::Ext2 { path: path.as_bytes() };
    }
    if matches!(path.split('/').nth(1), Some("proc" | "sys")) {
        return Resolved::Proc { path };
    }
    if path == "/store" || path.starts_with("/store/") {
        return Resolved::DiskStore { path };
    }
    if crate::kernel::fs::rootfs::on_ext2(path) {
        return Resolved::Ext2 { path: path.as_bytes() };
    }
    Resolved::RamFS { path }
}

/// Turn a path from a program into an absolute one with no `.`, `..`, extra
/// slashes or symbolic links; see `rootfs::follow` for `last`. Relative paths
/// start at the current task's working directory. Trailing NULs, left by the
/// C-string ABI, are dropped.
pub fn locate(path: &str, last: bool) -> Result<String, i64> {
    use crate::kernel::scheduler::SCHED;
    use crate::kernel::smp::current_proc;
    let task = unsafe { &(*(&raw const SCHED)).tasks[current_proc()] };
    locate_from(core::str::from_utf8(&task.cwd[..task.cwd_len]).unwrap_or("/"), path, last)
}

/// The same, with relative paths starting at `dir`, which is as it is outside
/// of containers. So is the result.
pub fn locate_from(dir: &str, path: &str, last: bool) -> Result<String, i64> {
    let path = path.trim_end_matches('\0');
    let absolute = path.starts_with('/');
    let container = crate::kernel::proc::container::current();
    let dir = match container { Some(c) if !absolute => c.inside(dir), _ => dir.into() };
    let first = if absolute { 0 } else { dir.split('/').filter(|p| !p.is_empty()).count() };
    let held = (!crate::kernel::proc::ids::is_owner()).then_some(first);
    let path = if absolute { path.into() } else { alloc::format!("{dir}/{path}") };
    match container {
        Some(c) => rootfs::walk(&path, last, &|p| c.outside(p), held),
        None    => rootfs::walk(&path, last, &|p| p.into(), held),
    }
}

// ── vfs_open ──────────────────────────────────────────────────────────────

/// Open a file for the running process, if it may.
pub unsafe fn vfs_open(path: &str, flags: u32) -> i64 {
    use crate::kernel::fs::O_CREAT;
    let new = flags & O_CREAT != 0 && unsafe { vfs_stat_linux(path, &mut LinuxStat::zeroed()) } != 0;
    let allowed = if new { permissions::may_make(path) } else { permissions::may(path, wanted(flags)) };
    if let Err(e) = allowed { return e; }
    // Who may write to a program must not get its owner's rights that way.
    if !new && wanted(flags) & permissions::W != 0 && !crate::kernel::proc::ids::is_owner() { permissions::changed(path); }
    let fd = unsafe { open(path, flags) };
    if new && fd >= 0 { permissions::take(path); }
    fd
}

/// What one must be allowed to do with a file to open it like this.
pub fn wanted(flags: u32) -> u32 {
    use crate::kernel::fs::O_TRUNC;
    (match flags & 3 { 0 => permissions::R, 1 => permissions::W, _ => permissions::R | permissions::W }) | if flags & O_TRUNC != 0 { permissions::W } else { 0 }
}

/// Set the mode of a file, whoever asks. The result is the error, or 0.
pub fn set_mode(path: &str, mode: u16) -> i64 {
    match resolve(path) {
        Resolved::Ext2 { path } => unsafe { crate::kernel::ext2::chmod(path, mode) },
        Resolved::Shm { name } => crate::kernel::kobj::shared_owner(name).map_or(-2, |o| { o.0 = mode; 0 }),
        _ if let Some(n) = terminal_at(path) => { crate::kernel::pty::set_mode(n, mode as u32); 0 }
        _ => in_memory(path).map_or(-2, |i| { i.mode = mode; 0 }),
    }
}

/// The same for the owner; `!0` leaves one as it is.
pub fn set_owner(path: &str, uid: u32, gid: u32) -> i64 {
    let set = |u: &mut u32, g: &mut u32| { if uid != !0 { *u = uid; } if gid != !0 { *g = gid; } 0 };
    match resolve(path) {
        Resolved::Ext2 { path } => unsafe { crate::kernel::ext2::chown(path, uid, gid) },
        Resolved::Shm { name } => crate::kernel::kobj::shared_owner(name).map_or(-2, |o| set(&mut o.1, &mut o.2)),
        _ if let Some(n) = terminal_at(path) => { crate::kernel::pty::set_owner(n, uid, gid); 0 }
        _ => in_memory(path).map_or(-2, |i| set(&mut i.uid, &mut i.gid)),
    }
}

fn in_memory(path: &str) -> Option<&'static mut crate::kernel::fs::ramfs::INode> {
    let fs = unsafe { RAMFS.get() }?;
    let i = fs.resolve(path)?;
    fs.inodes.get_mut(i)
}

unsafe fn open(path: &str, flags: u32) -> i64 {
    use crate::kernel::scheduler::SCHED;
    use crate::kernel::smp::current_proc;
    let sched = &raw mut SCHED;
    let idx   = current_proc();
    let fdt   = &raw mut (*sched).tasks[idx].fd_table;

    match resolve(path) {
        Resolved::Dev { name: "" } => (*fdt).open_dir(b"/dev"),
        Resolved::Dev { name: "pts" } => (*fdt).open_dir(b"/dev/pts"),
        Resolved::Dev { name: "snd" } => (*fdt).open_dir(b"/dev/snd"),
        Resolved::Dev { name } => match (open_object(name, flags), device(name)) {
            (Some(Ok(id)), _) => {
                let fd = (*fdt).add(FdEntry::new(FdBackend::Object, id, true));
                if fd < 0 { crate::kernel::kobj::release(id); }
                fd
            }
            (Some(Err(e)), _) => e,
            (None, Some(backend)) => (*fdt).open_dev(backend),
            (None, None) => crate::kernel::fs::ENOENT,
        },

        Resolved::Shm { name: "" } => (*fdt).open_dir(b"/dev/shm"),
        Resolved::Shm { name } => match crate::kernel::kobj::open_shared(name, flags) {
            Ok(id) => {
                let fd = (*fdt).add(FdEntry::new(FdBackend::Object, id, flags & 3 != 0));
                if fd < 0 { crate::kernel::kobj::release(id); }
                fd
            }
            Err(e) => e,
        },

        Resolved::Fat16 { fat_path } => {
            if !crate::kernel::ata::is_present() { return -19; }
            if fat_path == b"/disk" || fat_path == b"/disk/"
                || crate::kernel::fat::resolve_dir(fat_path).is_some()
            {
                return (*fdt).open_dir(fat_path);
            }
            let raw_fd = unsafe { crate::kernel::fat::open(fat_path, flags) };
            if raw_fd < 0 { return raw_fd; }
            let writable = (flags & crate::kernel::fs::O_WRONLY != 0)
                        || (flags & crate::kernel::fs::O_RDWR   != 0);
            let fd = (*fdt).open_fat(raw_fd as i32, writable);
            if fd >= 0 {
                // Unused by this backend: remembers which file it is, for fstat.
                (&mut (&mut *fdt).entries)[fd as usize].as_mut().unwrap().inode_idx = path_id(fat_path, true) as usize;
            }
            fd
        }

        Resolved::Ext2 { path: ext2_path } => {
            if !crate::kernel::ext2::is_ready() { return -19; }
            if crate::kernel::ext2::is_dir(ext2_path) {
                return (*fdt).open_dir(ext2_path);
            }
            let raw_fd = unsafe { crate::kernel::ext2::open(ext2_path, flags) };
            if raw_fd < 0 { return raw_fd; }
            let writable = (flags & crate::kernel::fs::O_WRONLY != 0)
                        || (flags & crate::kernel::fs::O_RDWR   != 0);
            (*fdt).open_ext2(raw_fd as i32, writable)
        }

        Resolved::RamFS { path } => {
            match crate::kernel::fs::ramfs::RAMFS.get() {
                Some(fs) => {
                    if fs.list_dir(path).is_some() {
                        return (*fdt).open_dir(path.as_bytes());
                    }
                    (*fdt).open(fs, path, flags)
                }
                None => -2,
            }
        }

        Resolved::Proc { path } if procfs::is_made(path) => match procfs::node(path) {
            Some(Node::Dir(_)) => (*fdt).open_dir(path.as_bytes()),
            Some(Node::File(_)) if flags & 3 != 0 => crate::kernel::fs::EACCES,
            // A file in memory without a name, which stays as it is while it is open.
            Some(Node::File(text)) => {
                use crate::kernel::kobj;
                let id = match kobj::memory_file(false) { Ok(id) => id, Err(e) => return e };
                let (all, _) = (unsafe { kobj::write(id, text.as_bytes()) }, kobj::seek(id, 0, 0));
                let fd = if all < 0 { all } else { (*fdt).add(FdEntry::new(FdBackend::Object, id, false)) };
                if fd < 0 { kobj::release(id); }
                fd
            }
            _ => crate::kernel::fs::ENOENT,
        },

        Resolved::Proc { path } => {
            crate::kernel::procfs::refresh(path);
            match crate::kernel::fs::ramfs::RAMFS.get() {
                Some(fs) => {
                    if fs.list_dir(path).is_some() {
                        return (*fdt).open_dir(path.as_bytes());
                    }
                    (*fdt).open(fs, path, flags)
                }
                None => -2,
            }
        }

        Resolved::DiskStore { path } => {
            if path == "/store" || path == "/store/" {
                // Directory: refresh all records then open RamFS dir.
                crate::kernel::diskfs::refresh_all_records();
                match crate::kernel::fs::ramfs::RAMFS.get() {
                    Some(fs) => (*fdt).open_dir(path.as_bytes()),
                    None     => -2,
                }
            } else {
                // File: /store/<id>
                match crate::kernel::diskfs::parse_record_id(path) {
                    Some(id) => {
                        crate::kernel::diskfs::refresh_record(id);
                        match crate::kernel::fs::ramfs::RAMFS.get() {
                            Some(fs) => (*fdt).open(fs, path, flags),
                            None     => -2,
                        }
                    }
                    None => -2, // ENOENT — can't parse id
                }
            }
        }
    }
}

// ── vfs_readdir ───────────────────────────────────────────────────────────

pub fn vfs_readdir(path: &str, buf: &mut [u8]) -> i64 {
    match resolve(path) {
        Resolved::Shm { .. } => {
            let mut n = 0;
            for name in crate::kernel::kobj::shared_names() {
                let end = n + name.len() + 1;
                if end > buf.len() { break; }
                buf[n..end - 1].copy_from_slice(name.as_bytes());
                buf[end - 1] = b'\n';
                n = end;
            }
            n as i64
        }
        Resolved::Dev { name: "pts" } => {
            let mut n = 0;
            for number in crate::kernel::pty::numbers() {
                let line = alloc::format!("{number}\n");
                let Some(to) = buf.get_mut(n..n + line.len()) else { break };
                to.copy_from_slice(line.as_bytes());
                n += line.len();
            }
            n as i64
        }
        Resolved::Dev { name } => {
            let listing: &[u8] = match name {
                "snd" if is_sound("snd/controlC0") => b"controlC0\npcmC0D0p\n",
                "snd" => b"",
                _ => b"null\nptmx\npts/\nrandom\nshm\nsnd/\ntty\nurandom\nzero\n",
            };
            let n = listing.len().min(buf.len());
            buf[..n].copy_from_slice(&listing[..n]);
            n as i64
        }
        Resolved::Fat16 { fat_path } => {
            match unsafe { crate::kernel::fat::resolve_dir(fat_path) } {
                Some(loc) => unsafe { crate::kernel::fat::list_dir_raw(loc, buf) },
                None      => -7,
            }
        }
        Resolved::Ext2 { path: ext2_path } => {
            if !crate::kernel::ext2::is_ready() { return -19; }
            let n = unsafe { crate::kernel::ext2::list_dir_raw(ext2_path, buf) };
            // The one file in / that isn't on the disk.
            const EXTRA: &[u8] = b"diskinfo\n";
            if ext2_path == b"/" && n >= 0 && n as usize + EXTRA.len() <= buf.len() {
                buf[n as usize..n as usize + EXTRA.len()].copy_from_slice(EXTRA);
                return n + EXTRA.len() as i64;
            }
            n
        }
        Resolved::RamFS { path } => {
            match unsafe { crate::kernel::fs::ramfs::RAMFS.get() } {
                Some(fs) => fs.read_dir_raw(path, buf),
                None     => -2,
            }
        }
        Resolved::Proc { path } => {
            let put = |to: &mut [u8], names: &[u8]| {
                // Whole names only.
                let n = if names.len() <= to.len() { names.len() } else { names[..to.len()].iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1) };
                to[..n].copy_from_slice(&names[..n]);
                n as i64
            };
            if procfs::is_made(path) {
                return match procfs::node(path) { Some(Node::Dir(names)) => put(buf, &names), _ => -2 };
            }
            let n = match unsafe { crate::kernel::fs::ramfs::RAMFS.get() } {
                Some(fs) => fs.read_dir_raw(path, buf),
                None     => -2,
            };
            if path != "/proc" || n < 0 { return n; }
            n + put(&mut buf[n as usize..], &procfs::made_names())
        }
        Resolved::DiskStore { .. } => {
            crate::kernel::diskfs::list_store_raw(buf)
        }
    }
}

// ── vfs_mkdir ─────────────────────────────────────────────────────────────

pub unsafe fn vfs_mkdir(path: &str) -> i64 {
    // If there is something already, that is what to say.
    let new = unsafe { vfs_stat_linux(path, &mut LinuxStat::zeroed()) } != 0;
    if new && let Err(e) = permissions::may_make(path) { return e; }
    let r = unsafe { mkdir(path) };
    if r == 0 { permissions::take(path); }
    r
}

unsafe fn mkdir(path: &str) -> i64 {
    match resolve(path) {
        Resolved::Fat16 { fat_path } => {
            if !crate::kernel::ata::is_present() { return -19; }
            unsafe { crate::kernel::fat::mkdir(fat_path) }
        }
        Resolved::Ext2 { path: ext2_path } => {
            if !crate::kernel::ext2::is_ready() { return -19; }
            unsafe { crate::kernel::ext2::mkdir(ext2_path) }
        }
        Resolved::Dev { .. } | Resolved::Shm { .. } => -1, // EPERM
        Resolved::Proc  { .. }       => -1, // EPERM
        Resolved::DiskStore { .. }   => -1, // EPERM
        Resolved::RamFS { path } => {
            match unsafe { crate::kernel::fs::ramfs::RAMFS.get() } {
                Some(fs) => fs.create_dir(path).map(|_| 0i64).unwrap_or(-1),
                None     => -2,
            }
        }
    }
}

// ── vfs_chdir ─────────────────────────────────────────────────────────────

pub unsafe fn vfs_chdir(path: &str) -> i64 {
    use crate::kernel::scheduler::{SCHED, CWD_MAX};
    use crate::kernel::smp::current_proc;

    let exists = match resolve(path) {
        Resolved::Fat16 { fat_path } => {
            if !crate::kernel::ata::is_present() { return -19; }
            fat_path == b"/disk" || fat_path == b"/disk/"
            || unsafe { crate::kernel::fat::resolve_dir(fat_path).is_some() }
        }
        Resolved::Ext2 { path: ext2_path } => {
            crate::kernel::ext2::is_ready()
            && (ext2_path == b"/ext2" || ext2_path == b"/ext2/"
                || unsafe { crate::kernel::ext2::is_dir(ext2_path) })
        }
        Resolved::RamFS { path: rpath } => {
            rpath == "/"
            || unsafe { crate::kernel::fs::ramfs::RAMFS.get() }
                   .and_then(|fs| fs.list_dir(rpath))
                   .is_some()
        }
        Resolved::Dev { name: "pts" | "snd" } => true,
        Resolved::Dev { name } | Resolved::Shm { name } => name.is_empty(),
        Resolved::Proc { path: rpath } => {
            rpath == "/proc"
            || matches!(procfs::node(rpath), Some(Node::Dir(_)))
            || unsafe { crate::kernel::fs::ramfs::RAMFS.get() }
                   .and_then(|fs| fs.list_dir(rpath))
                   .is_some()
        }
        Resolved::DiskStore { path: dpath } => {
            dpath == "/store" || dpath == "/store/"
        }
    };

    if !exists { return -7; }
    if let Err(e) = permissions::may(path, permissions::X) { return e; }

    // Cutting a long path short would land in a different directory.
    let path = if path.len() > 1 { path.trim_end_matches('/') } else { path };
    if path.len() >= CWD_MAX { return -36; } // ENAMETOOLONG

    unsafe {
        let sched = &raw mut SCHED;
        let idx   = current_proc();
        let task  = &raw mut (*sched).tasks[idx];
        core::ptr::copy_nonoverlapping(path.as_ptr(), (*task).cwd.as_mut_ptr(), path.len());
        (*task).cwd_len = path.len();
    }
    0
}

// ── vfs_stat helpers ──────────────────────────────────────────────────────

pub const S_IFREG: u32 = 0o100000;
pub const S_IFDIR: u32 = 0o040000;
pub const S_IFCHR: u32 = 0o020000;
pub const S_IFBLK: u32 = 0o060000;
pub const S_IFIFO: u32 = 0o010000;

#[repr(u32)]
#[derive(Copy, Clone, PartialEq, Eq)]
pub enum StatKind { File = 0, Directory = 1, Device = 2 }

#[repr(C)]
pub struct FileStat { pub size: u64, pub kind: u32, pub _pad: u32 }

/// `struct stat`, which is another one on each processor. Our own programs use it, too.
#[cfg(target_arch = "aarch64")]
#[repr(C)]
#[derive(Clone, Copy)]
pub struct LinuxStat {
    pub st_dev: u64, pub st_ino: u64,
    pub st_mode: u32, pub st_nlink: Links, pub st_uid: u32, pub st_gid: u32,
    pub st_rdev: u64, pub __pad1: u64, pub st_size: i64, pub st_blksize: BlockSize, pub __pad2: i32, pub st_blocks: i64,
    pub st_atime: i64, pub st_atime_ns: i64,
    pub st_mtime: i64, pub st_mtime_ns: i64,
    pub st_ctime: i64, pub st_ctime_ns: i64,
    pub __unused: [u32; 2],
}
#[cfg(target_arch = "aarch64")]
type Links = u32;
#[cfg(target_arch = "aarch64")]
type BlockSize = i32;
#[cfg(target_arch = "x86_64")]
type Links = u64;
#[cfg(target_arch = "x86_64")]
type BlockSize = i64;
const _: () = assert!(size_of::<LinuxStat>() == if cfg!(target_arch = "aarch64") { 128 } else { 144 });

#[cfg(target_arch = "x86_64")]
#[repr(C)]
#[derive(Clone, Copy)]
pub struct LinuxStat {
    pub st_dev: u64, pub st_ino: u64, pub st_nlink: Links,
    pub st_mode: u32, pub st_uid: u32, pub st_gid: u32, pub __pad0: u32,
    pub st_rdev: u64, pub st_size: i64, pub st_blksize: BlockSize, pub st_blocks: i64,
    pub st_atime: i64, pub st_atime_ns: i64,
    pub st_mtime: i64, pub st_mtime_ns: i64,
    pub st_ctime: i64, pub st_ctime_ns: i64,
    pub __unused: [i64; 3],
}

/// `st_dev` of the FAT disk; the others are 1 (devices), 2 (ext2), 4 (RamFS), 5 (/proc).
const DEV_FAT: u64 = 3;

fn path_id(path: &[u8], fold_case: bool) -> u64 {
    path.iter().fold(0xCBF2_9CE4_8422_2325, |h: u64, b| {
        (h ^ if fold_case { b.to_ascii_uppercase() } else { *b } as u64).wrapping_mul(0x100_0000_01B3)
    })
}

impl LinuxStat {
    pub fn zeroed() -> Self { unsafe { core::mem::zeroed() } }
    pub fn fill_file(size: u64, ino: u64) -> Self {
        let mut s = Self::zeroed();
        s.st_dev = 1; s.st_ino = ino; s.st_nlink = 1;
        s.st_mode = S_IFREG | 0o644; s.st_uid = 1000; s.st_gid = 1000;
        s.st_size = size as i64; s.st_blksize = 512;
        s.st_blocks = ((size + 511) / 512) as i64; s
    }
    pub fn fill_dir(ino: u64) -> Self {
        let mut s = Self::zeroed();
        s.st_dev = 1; s.st_ino = ino; s.st_nlink = 2;
        s.st_mode = S_IFDIR | 0o755; s.st_uid = 1000; s.st_gid = 1000;
        s.st_blksize = 512; s
    }
    /// Set `st_dev` and `st_ino` for a filesystem that has no inode numbers.
    /// These have no hard links, so a hash of the resolved path identifies the
    /// file. FAT names ignore case, hence the uppercasing.
    fn identify(mut self, dev: u64, path: &[u8]) -> Self {
        self.st_dev = dev;
        self.st_ino = path_id(path, dev == DEV_FAT);
        self
    }
    /// For an open FAT file; `id` is the `path_id` kept in its fd entry.
    pub fn open_fat(size: u64, id: u64) -> Self {
        let mut s = Self::fill_file(size, id);
        s.st_dev = DEV_FAT;
        s
    }
    /// For an open RamFS file, in /proc or elsewhere.
    pub fn open_ramfs(size: u64, path: &str) -> Self {
        let dev = if path.starts_with("/proc/") { 5 } else { 4 };
        Self::fill_file(size, 0).identify(dev, path.as_bytes()).owned(path)
    }
    /// With mode and owner of a file in memory.
    fn owned(mut self, path: &str) -> Self {
        if let Some(i) = in_memory(path) {
            self.st_mode = self.st_mode & !0o7777 | i.mode as u32;
            (self.st_uid, self.st_gid) = (i.uid, i.gid);
        }
        self
    }
    pub fn from_ext2(st: &crate::kernel::ext2::Stat) -> Self {
        let mut s = Self::zeroed();
        s.st_dev = 2; s.st_ino = st.ino as u64; s.st_nlink = st.links as Links;
        s.st_mode = st.mode as u32; s.st_uid = st.uid as u32; s.st_gid = st.gid as u32;
        s.st_size = st.size as i64; s.st_blksize = 4096; s.st_blocks = st.blocks as i64;
        s.st_atime = st.atime as i64; s.st_mtime = st.mtime as i64; s.st_ctime = st.ctime as i64;
        s
    }
    pub fn fill_chardev(ino: u64) -> Self {
        let mut s = Self::zeroed();
        s.st_dev = 1; s.st_ino = ino; s.st_nlink = 1;
        s.st_mode = S_IFCHR | 0o666; s.st_uid = 1000; s.st_gid = 1000; s
    }
    /// An end of a pseudo-terminal: the slave with this number, or a master.
    /// `ttyname` looks whether the open file and the one in `/dev` are the same.
    pub fn terminal(slave: Option<usize>) -> Self {
        let Some(n) = slave else {
            let mut s = Self::fill_chardev(path_id(b"ptmx", false));
            s.st_rdev = 5 << 8 | 2;
            return s;
        };
        let mut s = Self::fill_chardev(path_id(alloc::format!("pts/{n}").as_bytes(), false));
        s.st_rdev = 136 << 8 | n as u64;
        if let Some((mode, uid, gid)) = crate::kernel::pty::owner(n) {
            s.st_mode = S_IFCHR | mode; s.st_uid = uid; s.st_gid = gid;
        }
        s
    }
}

// ── vfs_stat_linux ────────────────────────────────────────────────────────

pub unsafe fn vfs_stat_linux(path: &str, out: *mut LinuxStat) -> i64 {
    unsafe { *out = LinuxStat::zeroed(); }
    match resolve(path) {
        Resolved::Shm { name: "" } => {
            unsafe { *out = LinuxStat { st_mode: S_IFDIR | 0o1777, ..LinuxStat::fill_dir(2) }; }
            0
        }
        Resolved::Shm { name } => match crate::kernel::kobj::shared_size(name) {
            Some(size) => {
                let (mode, uid, gid) = crate::kernel::kobj::shared_owner(name).map_or((0, 0, 0), |o| *o);
                unsafe { *out = LinuxStat { st_mode: S_IFREG | mode as u32, st_uid: uid, st_gid: gid, ..LinuxStat::fill_file(size, path_id(path.as_bytes(), false)) }; }
                0
            }
            None => -2,
        },
        Resolved::Dev { name: "" } => {
            unsafe { *out = LinuxStat::fill_dir(1); }
            0
        }
        Resolved::Dev { name: name @ ("pts" | "snd") } => {
            unsafe { *out = LinuxStat::fill_dir(path_id(name.as_bytes(), false)); }
            0
        }
        Resolved::Dev { name } if name == "ptmx" || terminal(name).is_some() => {
            unsafe { *out = LinuxStat::terminal(terminal(name)); }
            0
        }
        Resolved::Dev { name } => {
            if device(name).is_none() && !is_sound(name) { return -2; }
            unsafe { *out = LinuxStat::fill_chardev(path_id(name.as_bytes(), false)); }
            0
        }
        Resolved::Fat16 { fat_path } => {
            if !crate::kernel::ata::is_present() { return -19; }
            if fat_path == b"/disk" || fat_path == b"/disk/"
                || crate::kernel::fat::resolve_dir(fat_path).is_some()
            {
                unsafe { *out = LinuxStat::fill_dir(2); }
                return 0;
            }
            let fd = unsafe { crate::kernel::fat::open(fat_path, 0) };
            if fd < 0 { return -2; }
            let size = unsafe { crate::kernel::fat::file_size(fd as i32) } as u64;
            unsafe { crate::kernel::fat::close(fd as i32); }
            unsafe { *out = LinuxStat::fill_file(size, 0).identify(DEV_FAT, fat_path); }
            0
        }
        Resolved::Ext2 { path: ext2_path } => {
            if !crate::kernel::ext2::is_ready() { return -19; }
            match unsafe { crate::kernel::ext2::stat(ext2_path) } {
                Some(st) => { unsafe { *out = LinuxStat::from_ext2(&st); } 0 }
                None     => -2,
            }
        }
        Resolved::RamFS { path: rpath } => {
            match unsafe { crate::kernel::fs::ramfs::RAMFS.get() } {
                None => -2,
                Some(fs) => {
                    if let Some(data) = fs.read_file(rpath) {
                        unsafe { *out = LinuxStat::fill_file(data.len() as u64, 0).identify(4, rpath.as_bytes()).owned(rpath); }
                        0
                    } else if fs.list_dir(rpath).is_some() {
                        unsafe { *out = LinuxStat::fill_dir(0).identify(4, rpath.as_bytes()).owned(rpath); }
                        0
                    } else { -2 }
                }
            }
        }
        Resolved::Proc { path: rpath } if procfs::is_made(rpath) => {
            let mut st = match procfs::node(rpath) {
                // Each directory in it counts as a link: programs count their threads this way.
                Some(Node::Dir(names)) => {
                    let mut st = LinuxStat::fill_dir(0);
                    st.st_nlink += names.split(|&b| b == b'\n').filter(|n| n.ends_with(b"/")).count() as Links;
                    st
                }
                Some(Node::File(_)) => LinuxStat::fill_file(0, 0), // as on Linux: nobody knows before it is read
                Some(Node::Link(to)) => { let mut st = LinuxStat::fill_file(to.len() as u64, 0); st.st_mode = 0o120777; st }
                None => return -2,
            }.identify(5, rpath.as_bytes());
            st.st_mode &= !0o222; // nothing can be written
            if let Some((uid, gid)) = procfs::owner(rpath) { (st.st_uid, st.st_gid) = (uid, gid); }
            unsafe { *out = st; }
            0
        }
        Resolved::Proc { path: rpath } => {
            crate::kernel::procfs::refresh(rpath);
            match unsafe { crate::kernel::fs::ramfs::RAMFS.get() } {
                None => -2,
                Some(fs) => {
                    if let Some(data) = fs.read_file(rpath) {
                        unsafe { *out = LinuxStat::fill_file(data.len() as u64, 0).identify(5, rpath.as_bytes()).owned(rpath); }
                        0
                    } else if fs.list_dir(rpath).is_some() {
                        unsafe { *out = LinuxStat::fill_dir(0).identify(5, rpath.as_bytes()).owned(rpath); }
                        0
                    } else { -2 }
                }
            }
        }
        Resolved::DiskStore { path: dpath } => {
            if dpath == "/store" || dpath == "/store/" {
                unsafe { *out = LinuxStat::fill_dir(700); }
                0
            } else {
                match crate::kernel::diskfs::parse_record_id(dpath) {
                    None     => -2,
                    Some(id) => {
                        let mut buf = [0u8; crate::kernel::disk_store::RECORD_DATA_MAX];
                        match unsafe { crate::kernel::disk_store::read_record(0, id, &mut buf) } {
                            None      => -2,
                            Some(len) => {
                                unsafe { *out = LinuxStat::fill_file(len as u64, 700 + id as u64); }
                                0
                            }
                        }
                    }
                }
            }
        }
    }
}

// ── vfs_stat ──────────────────────────────────────────────────────────────

pub unsafe fn vfs_stat(path: &str, out: *mut FileStat) -> i64 {
    unsafe {
        match resolve(path) {
            Resolved::Shm { name } => {
                let size = if name.is_empty() { Some(0) } else { crate::kernel::kobj::shared_size(name) };
                let Some(size) = size else { return -7 };
                let kind = if name.is_empty() { StatKind::Directory } else { StatKind::File };
                (*out) = FileStat { size: size as _, kind: kind as u32, _pad: 0 };
                0
            }
            Resolved::Dev { name } => {
                let dir = matches!(name, "" | "pts" | "snd");
                if !dir && name != "ptmx" && terminal(name).is_none() && device(name).is_none() && !is_sound(name) { return -7; }
                let kind = if dir { StatKind::Directory } else { StatKind::Device };
                (*out) = FileStat { size: 0, kind: kind as u32, _pad: 0 };
                0
            }
            Resolved::Fat16 { fat_path } => {
                if !crate::kernel::ata::is_present() { return -19; }
                if fat_path == b"/disk" || fat_path == b"/disk/"
                    || crate::kernel::fat::resolve_dir(fat_path).is_some()
                {
                    (*out) = FileStat { size: 0, kind: StatKind::Directory as u32, _pad: 0 };
                    return 0;
                }
                let fd = crate::kernel::fat::open(fat_path, 0);
                if fd < 0 { return -7; }
                let size = crate::kernel::fat::file_size(fd as i32) as u64;
                crate::kernel::fat::close(fd as i32);
                (*out) = FileStat { size, kind: StatKind::File as u32, _pad: 0 };
                0
            }
            Resolved::Ext2 { path: ext2_path } => {
                if !crate::kernel::ext2::is_ready() { return -19; }
                match crate::kernel::ext2::stat(ext2_path) {
                    Some(st) => {
                        let dir = st.mode as u32 & 0o170000 == S_IFDIR;
                        (*out) = FileStat {
                            size: if dir { 0 } else { st.size as u64 },
                            kind: if dir { StatKind::Directory } else { StatKind::File } as u32,
                            _pad: 0,
                        };
                        0
                    }
                    None => -7,
                }
            }
            Resolved::RamFS { path: rpath } => {
                match crate::kernel::fs::ramfs::RAMFS.get() {
                    None => -2,
                    Some(fs) => {
                        if let Some(data) = fs.read_file(rpath) {
                            (*out) = FileStat { size: data.len() as u64, kind: StatKind::File as u32, _pad: 0 };
                            0
                        } else if fs.list_dir(rpath).is_some() {
                            (*out) = FileStat { size: 0, kind: StatKind::Directory as u32, _pad: 0 };
                            0
                        } else { -7 }
                    }
                }
            }
            Resolved::Proc { path: rpath } if procfs::is_made(rpath) => {
                let (size, kind) = match procfs::node(rpath) {
                    Some(Node::Dir(_)) => (0, StatKind::Directory),
                    Some(Node::File(text)) => (text.len(), StatKind::File),
                    Some(Node::Link(_)) => (0, StatKind::File),
                    None => return -7,
                };
                (*out) = FileStat { size: size as _, kind: kind as u32, _pad: 0 };
                0
            }
            Resolved::Proc { path: rpath } => {
                crate::kernel::procfs::refresh(rpath);
                match crate::kernel::fs::ramfs::RAMFS.get() {
                    None => -2,
                    Some(fs) => {
                        if let Some(data) = fs.read_file(rpath) {
                            (*out) = FileStat { size: data.len() as u64, kind: StatKind::File as u32, _pad: 0 };
                            0
                        } else if fs.list_dir(rpath).is_some() {
                            (*out) = FileStat { size: 0, kind: StatKind::Directory as u32, _pad: 0 };
                            0
                        } else { -7 }
                    }
                }
            }
            Resolved::DiskStore { path: dpath } => {
                if dpath == "/store" || dpath == "/store/" {
                    (*out) = FileStat { size: 0, kind: StatKind::Directory as u32, _pad: 0 };
                    0
                } else {
                    match crate::kernel::diskfs::parse_record_id(dpath) {
                        None => -7,
                        Some(id) => {
                            let mut buf = [0u8; crate::kernel::disk_store::RECORD_DATA_MAX];
                            match crate::kernel::disk_store::read_record(0, id, &mut buf) {
                                None      => -7,
                                Some(len) => {
                                    (*out) = FileStat { size: len as u64, kind: StatKind::File as u32, _pad: 0 };
                                    0
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
