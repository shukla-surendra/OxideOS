//! The file calls of Linux programs: by path, by path from an open directory,
//! and the ones about links, times and space. Native programs make fewer calls
//! with other arguments; `syscall.rs` has those.

extern crate alloc;
use alloc::string::String;

use super::linux::{bytes, entry, fillable, put};
use super::syscall::{user_string, KernelRuntime};
use super::syscall_core::SyscallRuntime;
use crate::kernel::ext2;
use crate::kernel::fs::{permissions::{self, R, W}, rootfs, EACCES, EEXIST, EINVAL, EISDIR, ENOENT, ENOTDIR, O_CREAT, O_RDWR, O_TRUNC, O_WRONLY};
use crate::kernel::fs::ramfs::{FdBackend, FdEntry};
use crate::kernel::kobj;
use super::linux_entry::Call;
use crate::kernel::vfs::{self, LinuxStat, Resolved, S_IFDIR, S_IFIFO, S_IFREG};

const EPERM:      i64 = -1;
const EFAULT:     i64 = -14;
const EXDEV:      i64 = -18;
const ELOOP:      i64 = -40;
const EOPNOTSUPP: i64 = -95;

const S_IFMT:  u32 = 0o170000;
const S_IFLNK: u32 = 0o120000;

const O_EXCL:      u32 = 0x80;
const O_DIRECTORY: u32 = 0x1_0000;
const O_NOFOLLOW:  u32 = 0x2_0000;
const O_TMPFILE:   u32 = 0x40_0000;

const AT_SYMLINK_NOFOLLOW: u64 = 0x100;
const AT_REMOVEDIR:        u64 = 0x200;
const AT_EACCESS:          u64 = 0x200;
const AT_SYMLINK_FOLLOW:   u64 = 0x400;
const AT_EMPTY_PATH:       u64 = 0x1000;

/// The permissions a file gets that the calling process makes with `mode`.
fn masked(mode: u32) -> u16 {
    use crate::kernel::scheduler::SCHED;
    use crate::kernel::smp::current_proc;
    let umask = unsafe { (*(&raw const SCHED)).tasks[current_proc()].umask };
    (mode & !umask & 0o7777) as u16
}

/// umask: set the mask, and return the one before.
fn set_umask(mask: u32) -> i64 {
    use crate::kernel::scheduler::SCHED;
    use crate::kernel::smp::current_proc;
    let task = unsafe { &mut (*(&raw mut SCHED)).tasks[current_proc()] };
    core::mem::replace(&mut task.umask, mask & 0o777) as i64
}

/// The directory a relative path starts from; `None` is the working directory.
type Dir = Option<i32>;

fn dir(fd: u64) -> Dir { if fd as i32 == -100 { None } else { Some(fd as i32) } }

/// Make the call `c` asks for. `None`: it is not one of these.
///
/// Must run in the calling program's address space.
pub unsafe fn call(c: &Call) -> Option<i64> {
    let (a, b, d, e, f) = (c.arg(0), c.arg(1), c.arg(2), c.arg(3), c.arg(4));
    let path = |ptr: u64| unsafe { user_string(ptr) };
    let nofollow = |flags: u64| flags & AT_SYMLINK_NOFOLLOW == 0;
    macro_rules! with { ($ptr:expr, |$p:ident| $body:expr) => {
        match path($ptr) { Some($p) => $body, None => EFAULT }
    } }
    let result = match c.call_number() {
        2   => open(|| with!(a, |p| open_at(None, p, b as u32, d as u32))),
        85  => with!(a, |p| open_at(None, p, O_CREAT | O_WRONLY | O_TRUNC, b as u32)), // creat
        95  => set_umask(a as u32),
        257 => open(|| with!(b, |p| open_at(dir(a), p, d as u32, e as u32))),
        133 => with!(a, |p| make_node(None, p, b as u32)),
        259 => with!(b, |p| make_node(dir(a), p, d as u32)),
        4   => with!(a, |p| stat_at(None, p, b, true)),
        6   => with!(a, |p| stat_at(None, p, b, false)),
        262 => with!(b, |p| if p.is_empty() && e & AT_EMPTY_PATH != 0 {
            match dir(a) { Some(fd) => match unsafe { super::linux::fillable(d, size_of::<LinuxStat>() as u64) } {
                Ok(_) => KernelRuntime.fstat_impl(fd, d),
                Err(e) => e,
            }, None => stat_at(None, b".", d, true) }
        } else { stat_at(dir(a), p, d, nofollow(e)) }),
        332 => with!(b, |p| statx(dir(a), p, d, f)),
        21  => with!(a, |p| access_at(None, p, b, true, false)),
        269 => with!(b, |p| access_at(dir(a), p, d, true, false)),
        439 => with!(b, |p| access_at(dir(a), p, d, nofollow(e), e & AT_EACCESS != 0)),
        76  => with!(a, |p| truncate(p, b)),
        83  => with!(a, |p| make_dir(None, p, b as u32)),
        258 => with!(b, |p| make_dir(dir(a), p, d as u32)),
        84  => with!(a, |p| remove(None, p, true)),
        87  => with!(a, |p| remove(None, p, false)),
        263 => with!(b, |p| remove(dir(a), p, d & AT_REMOVEDIR != 0)),
        82  => with!(a, |p| with!(b, |q| rename(None, p, None, q, 0))),
        264 => with!(b, |p| with!(e, |q| rename(dir(a), p, dir(d), q, 0))),
        316 => with!(b, |p| with!(e, |q| rename(dir(a), p, dir(d), q, f))),
        86  => with!(a, |p| with!(b, |q| link(None, p, None, q, false))),
        265 => with!(b, |p| with!(e, |q| link(dir(a), p, dir(d), q, f & AT_SYMLINK_FOLLOW != 0))),
        88  => with!(a, |p| with!(b, |q| symlink(p, None, q))),
        266 => with!(a, |p| with!(d, |q| symlink(p, dir(b), q))),
        89  => with!(a, |p| read_link(None, p, b, d)),
        267 => with!(b, |p| read_link(dir(a), p, d, e)),
        90  => with!(a, |p| set_mode(None, p, b as u32)),
        268 | 452 => with!(b, |p| set_mode(dir(a), p, d as u32)),
        91  => on_file(a as i32, |raw| permissions::owns_open(raw).map_or_else(|e| e, |_| unsafe { ext2::fchmod(raw, permissions::allowed_mode_open(raw, b as u16)) })),
        92  => with!(a, |p| set_owner(None, p, b as u32, d as u32, true)),
        94  => with!(a, |p| set_owner(None, p, b as u32, d as u32, false)),
        260 => with!(b, |p| if p.is_empty() && f & AT_EMPTY_PATH != 0 {
            own_file(a as i32, d as u32, e as u32)
        } else { set_owner(dir(a), p, d as u32, e as u32, nofollow(f)) }),
        93  => own_file(a as i32, b as u32, d as u32),
        280 => unsafe { set_times(dir(a), b, d, nofollow(e)) },
        137 => with!(a, |p| match locate(None, p, true) { Ok(p) => space(&p, b), Err(e) => e }),
        138 => match entry(a as i32) {
            Ok(e) if e.backend == FdBackend::Ext2 => space("/", b),
            Ok(e) => space(if e.backend == FdBackend::Dir { e.dir_path() } else { "/proc" }, b),
            Err(e) => e,
        },
        306 => KernelRuntime.sync_impl(),
        295 | 296 => vector_at(a as i32, b, d, e as i64, c.call_number() == 296),
        // With flags: those about waiting until it is on the disk change nothing here.
        // Extended attributes: as on a filesystem without them.
        188..=199 => kobj::EOPNOTSUPP,
        327 | 328 if c.arg(5) & !0b111 != 0 => kobj::EOPNOTSUPP,
        327 if e as i64 == -1 => KernelRuntime.readv_impl(a as i32, b, d as u32),
        328 if e as i64 == -1 => KernelRuntime.writev_impl(a as i32, b, d as u32),
        327 | 328 => vector_at(a as i32, b, d, e as i64, c.call_number() == 328),
        _ => return None,
    };
    Some(result)
}

/// `preadv` and `pwritev`: several pieces, at `offset`. The file's own position stays.
fn vector_at(fd: i32, pieces: u64, count: u64, offset: i64, write: bool) -> i64 {
    if offset < 0 || count > 1024 { return EINVAL; }
    let saved = KernelRuntime.lseek_impl(fd, 0, 1);
    if saved < 0 { return saved; }
    let moved = KernelRuntime.lseek_impl(fd, offset, 0);
    if moved < 0 { return moved; }
    let done = if write { KernelRuntime.writev_impl(fd, pieces, count as u32) } else { KernelRuntime.readv_impl(fd, pieces, count as u32) };
    KernelRuntime.lseek_impl(fd, saved, 0);
    done
}

// ── Paths ───────────────────────────────────────────────────────────────────

/// The path of the open directory `fd`.
pub fn directory(fd: i32) -> Result<String, i64> {
    let e = entry(fd)?;
    if e.backend != FdBackend::Dir { return Err(ENOTDIR); }
    Ok(e.dir_path().into())
}

fn locate(from: Dir, path: &[u8], last: bool) -> Result<String, i64> {
    let path = core::str::from_utf8(path).map_err(|_| ENOENT)?;
    if path.is_empty() { return Err(ENOENT); }
    // The program that is running. `gosu`, which changes the user in many images, looks at it.
    if last && let Some(to) = crate::kernel::procfs::target(path) { return vfs::locate(&to, true); }
    match from {
        Some(fd) if !path.starts_with('/') => vfs::locate_from(&directory(fd)?, path, last),
        _ => vfs::locate(path, last),
    }
}

/// The older parts of the kernel have another number for ENOENT.
fn number(result: i64) -> i64 { if result == -7 { ENOENT } else { result } }

/// The descriptor that `/dev/stdout` or `/dev/fd/N` stands for. Servers in
/// containers often write their log to such a file.
fn descriptor(path: &str) -> Option<i32> {
    match path {
        "/dev/stdin"  => Some(0),
        "/dev/stdout" => Some(1),
        "/dev/stderr" => Some(2),
        _ => path.strip_prefix("/dev/fd/").or(path.strip_prefix("/proc/self/fd/"))?.parse().ok(),
    }
}

pub(super) fn stat(path: &str) -> Result<LinuxStat, i64> {
    let mut st = LinuxStat::zeroed();
    if let Some(fd) = descriptor(path) {
        return match KernelRuntime.fstat_impl(fd, &raw mut st as u64) { 0.. => Ok(st), e => Err(e) };
    }
    match number(unsafe { vfs::vfs_stat_linux(path, &mut st) }) {
        0 => {}
        e => return Err(e),
    }
    if kobj::is_bound(path.as_bytes()) { st.st_mode = kobj::S_IFSOCK | st.st_mode & 0o7777; }
    Ok(st)
}

/// `stat` or, without `follow`, `lstat`: of a link to an open file, and not that file.
fn look(path: &str, follow: bool) -> Result<LinuxStat, i64> {
    let mut st = LinuxStat::zeroed();
    if !follow && path.starts_with("/proc/self/fd/") && unsafe { vfs::vfs_stat_linux(path, &mut st) } == 0 { return Ok(st); }
    stat(path)
}

fn is_dir(st: &LinuxStat) -> bool { st.st_mode & S_IFMT == S_IFDIR }
fn on_ext2(path: &str) -> bool { matches!(vfs::resolve(path), Resolved::Ext2 { .. }) }

// ── The calls ───────────────────────────────────────────────────────────────

/// Something new at `path` gets the permissions `mode`. In a directory with setgid,
/// a directory has got that bit already.
pub fn made(path: &str, mode: u32) {
    let kept = stat(path).map_or(0, |st| if is_dir(&st) { st.st_mode as u16 & 0o2000 } else { 0 });
    vfs::set_mode(path, permissions::allowed_mode(path, masked(mode)) | kept);
}

/// Before the file at `path` is changed: if several containers share it, put a
/// copy in its place, or with `contents` unset an empty file like it.
fn own(path: &str, contents: bool) -> i64 {
    if !on_ext2(path) || !unsafe { ext2::is_shared(path.as_bytes()) } { return 0; }
    let new = alloc::format!("{path}.oci-copy");
    let copy = || -> Result<(), i64> {
        let old = unsafe { ext2::stat(path.as_bytes()) }.ok_or(ENOENT)?;
        let ok = |r: i64| if r < 0 { Err(r) } else { Ok(r) };
        let from = ok(unsafe { ext2::open(path.as_bytes(), 0) })? as i32;
        let to = ok(unsafe { ext2::open(new.as_bytes(), O_WRONLY | O_CREAT | O_TRUNC) }).inspect_err(|_| unsafe { ext2::close(from); })? as i32;
        let mut chunk = alloc::vec![0u8; 64 * 1024];
        let copied = loop {
            if !contents { break Ok(()); }
            match unsafe { ext2::read_fd(from, &mut chunk) } {
                0 => break Ok(()),
                n if n < 0 => break Err(n),
                n => match unsafe { ext2::write_fd(to, &chunk[..n as usize]) } {
                    w if w == n => {}
                    w if w < 0 => break Err(w),
                    _ => break Err(-28), // ENOSPC
                },
            }
        };
        unsafe {
            ext2::fchmod(to, old.mode & 0o7777);
            ext2::fchown(to, old.uid as u32, old.gid as u32);
            ext2::fset_times(to, Some(old.atime), Some(old.mtime));
            ext2::close(from);
            ext2::close(to);
        }
        copied?;
        ok(unsafe { ext2::rename(new.as_bytes(), path.as_bytes()) }).map(|_| ())
    };
    copy().err().inspect(|_| unsafe { ext2::unlink(new.as_bytes()); }).unwrap_or(0)
}

/// `mknod`: files and named pipes. There are no devices to make.
fn make_node(from: Dir, path: &[u8], mode: u32) -> i64 {
    let fifo = match mode & S_IFMT { S_IFIFO => true, 0 | S_IFREG => false, _ => return EPERM };
    let path = match locate(from, path, false) { Ok(p) => p, Err(e) => return e };
    if stat(&path).is_ok() { return EEXIST; }
    if fifo && !on_ext2(&path) { return EOPNOTSUPP; }
    if let Err(e) = permissions::may_make(&path) { return e; }
    let r = if fifo { unsafe { ext2::make_fifo(path.as_bytes()) } } else { rootfs::touch(&path).err().unwrap_or(0) };
    if r < 0 { return number(r); }
    permissions::take(&path);
    made(&path, mode);
    0
}

/// Open something. Whoever opens one end of a named pipe waits for the other end; it has
/// its descriptor then, and the call is made again.
fn open(begin: impl FnOnce() -> i64) -> i64 {
    let fd = match super::linux::waited_with() { 0 => begin(), fd => fd as i64 - 1 };
    if let Ok(e) = entry(fd as i32) && e.backend == FdBackend::Pipe && crate::kernel::pipe::is_lonely(e.raw_fd) {
        unsafe { super::linux::wait(None, u64::MAX, fd as usize + 1); }
    }
    fd
}

/// `inotify_add_watch`
pub fn watch(fd: i32, path: u64, mask: u32) -> i64 {
    use crate::kernel::fs::watch::{NO_FOLLOW, ONLY_DIR};
    let Some(path) = (unsafe { user_string(path) }) else { return EFAULT };
    let found = locate(None, path, mask & NO_FOLLOW == 0).and_then(|p| {
        let st = stat(&p)?;
        if mask & ONLY_DIR != 0 && !is_dir(&st) { return Err(ENOTDIR); }
        permissions::may(&p, R)?;
        Ok(p)
    });
    let id = match entry(fd) { Ok(e) if e.backend == FdBackend::Object => e.raw_fd, Ok(_) => return EINVAL, Err(e) => return e };
    match (kobj::watcher(id), found) { (None, _) => EINVAL, (_, Err(e)) => e, (Some(w), Ok(p)) => w.add(p, mask) }
}

fn open_at(from: Dir, path: &[u8], flags: u32, mode: u32) -> i64 {
    const O_CLOEXEC: u32 = 0x8_0000;
    if flags & O_TMPFILE != 0 { return EOPNOTSUPP; }
    let excl = flags & (O_CREAT | O_EXCL) == O_CREAT | O_EXCL;
    let path = match locate(from, path, !excl && flags & O_NOFOLLOW == 0) { Ok(p) => p, Err(e) => return e };
    if let Some(fd) = descriptor(&path) {
        let new = KernelRuntime.dup_impl(fd);
        if new >= 0 {
            super::linux::set_cloexec(new as i32, flags & O_CLOEXEC != 0);
            // Shared memory is handed to others this way, for reading only.
            if flags & (O_WRONLY | O_RDWR) == 0 { super::linux::only_read(new as i32); }
        }
        return new;
    }
    let found = stat(&path).ok();
    match &found {
        Some(_) if excl => return EEXIST,
        Some(st) if st.st_mode & S_IFMT == S_IFLNK => return ELOOP,
        Some(st) if is_dir(st) && flags & (O_WRONLY | O_RDWR | O_CREAT) != 0 => return EISDIR,
        Some(st) if !is_dir(st) && flags & O_DIRECTORY != 0 => return ENOTDIR,
        None if flags & O_CREAT == 0 => return ENOENT,
        _ => {}
    }
    if let Some(st) = &found && st.st_mode & S_IFMT == S_IFIFO {
        if let Err(e) = permissions::may(&path, vfs::wanted(flags & !O_TRUNC)) { return e; }
        return open_fifo(st.st_ino as u32, flags);
    }
    if found.is_some() && flags & (O_WRONLY | O_RDWR | O_TRUNC) != 0 {
        if let Err(e) = permissions::may(&path, vfs::wanted(flags)) { return e; }
        let r = own(&path, flags & O_TRUNC == 0);
        if r < 0 { return r; }
    }
    let fd = number(unsafe { vfs::vfs_open(&path, flags) });
    if fd < 0 { return fd; }
    if found.is_none() { made(&path, mode); }
    super::linux::set_cloexec(fd as i32, flags & O_CLOEXEC != 0);
    fd
}

/// An end of the named pipe that is the file with this number.
fn open_fifo(inode: u32, flags: u32) -> i64 {
    use crate::kernel::pipe;
    const O_NONBLOCK: u32 = 0x800;
    const ENXIO: i64 = -6;
    // Both ends in one descriptor are not supported.
    let write = match flags & 3 { 0 => false, O_WRONLY => true, _ => return EINVAL };
    let waits = flags & O_NONBLOCK == 0;
    if write && !waits && !pipe::has_reader(inode) { return ENXIO; }
    let Some(end) = pipe::open_named(inode, write, waits) else { return kobj::ENFILE };
    super::linux::insert(FdEntry { cloexec: flags & 0x8_0000 != 0, ..FdEntry::new(FdBackend::Pipe, end, write) }, 3)
}

pub fn stat_at(from: Dir, path: &[u8], out: u64, follow: bool) -> i64 {
    match locate(from, path, follow).and_then(|p| look(&p, follow)) {
        Ok(st) => unsafe { put(out, st) }.err().unwrap_or(0),
        Err(e) => e,
    }
}

/// statx: the same with other fields. Everything `stat` knows is given,
/// whatever was asked for.
fn statx(from: Dir, path: &[u8], flags: u64, out: u64) -> i64 {
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Time { sec: i64, nsec: u32, _pad: u32 }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Statx {
        mask: u32, blksize: u32, attributes: u64, nlink: u32, uid: u32, gid: u32, mode: u16, _pad: u16,
        ino: u64, size: u64, blocks: u64, attributes_mask: u64, times: [Time; 4],
        rdev_major: u32, rdev_minor: u32, dev_major: u32, dev_minor: u32, _rest: [u64; 14],
    }
    const _: () = assert!(size_of::<Statx>() == 256);
    const BASIC: u32 = 0x7FF;

    let mut st = LinuxStat::zeroed();
    let r = match from {
        Some(fd) if path.is_empty() && flags & AT_EMPTY_PATH != 0 => KernelRuntime.fstat_impl(fd, &raw mut st as u64),
        None if path.is_empty() && flags & AT_EMPTY_PATH != 0 => locate(None, b".", true).and_then(|p| stat(&p)).map_or_else(|e| e, |s| { st = s; 0 }),
        _ => locate(from, path, flags & AT_SYMLINK_NOFOLLOW == 0).and_then(|p| look(&p, flags & AT_SYMLINK_NOFOLLOW == 0)).map_or_else(|e| e, |s| { st = s; 0 }),
    };
    if r < 0 { return r; }
    let time = |sec, nsec: i64| Time { sec, nsec: nsec as u32, _pad: 0 };
    let made = Time { sec: 0, nsec: 0, _pad: 0 }; // not known, and not in the mask
    unsafe { put(out, Statx {
        mask: BASIC, blksize: st.st_blksize as u32, attributes: 0, nlink: st.st_nlink as u32,
        uid: st.st_uid, gid: st.st_gid, mode: st.st_mode as u16, _pad: 0,
        ino: st.st_ino, size: st.st_size as u64, blocks: st.st_blocks as u64, attributes_mask: 0,
        times: [time(st.st_atime, st.st_atime_ns), made, time(st.st_ctime, st.st_ctime_ns), time(st.st_mtime, st.st_mtime_ns)],
        rdev_major: (st.st_rdev >> 8) as u32, rdev_minor: st.st_rdev as u32 & 0xFF, dev_major: 0, dev_minor: st.st_dev as u32, _rest: [0; 14],
    }) }.err().unwrap_or(0)
}

fn access_at(from: Dir, path: &[u8], mode: u64, follow: bool, effective: bool) -> i64 {
    const X_OK: u64 = 1;
    let look = |p: String| {
        let st = stat(&p)?;
        let want = mode as u32 & 7;
        if effective { permissions::may(&p, want)? } else { permissions::may_really(&p, want)? }
        Ok(st)
    };
    match locate(from, path, follow).and_then(look) {
        // The superuser can execute what somebody can.
        Ok(st) if mode & X_OK != 0 && st.st_dev == 2 && st.st_mode & S_IFMT == S_IFREG && st.st_mode & 0o111 == 0 => EACCES,
        Ok(_)  => 0,
        Err(e) => e,
    }
}

fn truncate(path: &[u8], len: u64) -> i64 {
    let fd = open_at(None, path, O_WRONLY, 0);
    if fd < 0 { return fd; }
    let r = KernelRuntime.truncate_impl(fd as i32, len);
    KernelRuntime.fs_close(fd as i32);
    r
}

fn make_dir(from: Dir, path: &[u8], mode: u32) -> i64 {
    let path = match locate(from, path, false) { Ok(p) => p, Err(e) => return e };
    if stat(&path).is_ok() { return EEXIST; }
    let r = number(unsafe { vfs::vfs_mkdir(&path) });
    if r == 0 { made(&path, mode); }
    r
}

fn remove(from: Dir, path: &[u8], directory: bool) -> i64 {
    let path = match locate(from, path, false) { Ok(p) => p, Err(e) => return e };
    let st = match stat(&path) { Ok(st) => st, Err(e) => return e };
    match (directory, is_dir(&st)) {
        (true, false) => return ENOTDIR,
        (false, true) => return EISDIR,
        _ => {}
    }
    if directory && matches!(vfs::resolve(&path), Resolved::RamFS { .. }) {
        return match rootfs::remove_dir(&path) { Ok(()) => 0, Err(e) => e };
    }
    let r = number(KernelRuntime::unlink_file(&path));
    if r == 0 { kobj::on_unlink(&path); }
    r
}

fn rename(from: Dir, old: &[u8], to: Dir, new: &[u8], flags: u64) -> i64 {
    const RENAME_NOREPLACE: u64 = 1;
    let (old, new) = match (locate(from, old, false), locate(to, new, false)) {
        (Ok(o), Ok(n)) => (o, n),
        (Err(e), _) | (_, Err(e)) => return e,
    };
    if flags & !RENAME_NOREPLACE != 0 { return EINVAL; }
    if flags != 0 && stat(&new).is_ok() { return EEXIST; }
    number(KernelRuntime::rename_at(&old, &new))
}

fn link(from: Dir, old: &[u8], to: Dir, new: &[u8], follow: bool) -> i64 {
    let (old, new) = match (locate(from, old, follow), locate(to, new, false)) {
        (Ok(o), Ok(n)) => (o, n),
        (Err(e), _) | (_, Err(e)) => return e,
    };
    match (on_ext2(&old), on_ext2(&new)) {
        (true, true)   => {
            // Another's file could not be got rid of by its owner any more.
            let mine = permissions::owns(&old).or_else(|_| permissions::may(&old, R | W).map_err(|_| EPERM));
            match permissions::may_make(&new).and(mine) {
                Ok(()) => unsafe { ext2::link(old.as_bytes(), new.as_bytes()) },
                Err(e) => e,
            }
        }
        (false, false) => EPERM, // files in memory have one name
        _              => EXDEV,
    }
}

fn symlink(target: &[u8], to: Dir, path: &[u8]) -> i64 {
    let path = match locate(to, path, false) { Ok(p) => p, Err(e) => return e };
    if stat(&path).is_ok() { return EEXIST; }
    if !on_ext2(&path) { return EPERM; }
    if let Err(e) = permissions::may_make(&path) { return e; }
    let r = unsafe { ext2::symlink(target, path.as_bytes()) };
    if r == 0 { permissions::take(&path); }
    r
}

/// The pseudo-terminal behind `/proc/self/fd/N`: its number, and whether that
/// is the master. Other descriptors are not listed there.
fn open_terminal(path: &[u8]) -> Option<(usize, bool)> {
    let fd = core::str::from_utf8(path.strip_prefix(b"/proc/self/fd/")?).ok()?;
    let e = entry(fd.parse().ok()?).ok()?;
    if e.backend == FdBackend::Object { kobj::pty(e.raw_fd) } else { None }
}

pub fn read_link(from: Dir, path: &[u8], out: u64, size: u64) -> i64 {
    use crate::kernel::scheduler::SCHED;
    use crate::kernel::smp::current_proc;
    let target = if path == b"/proc/self/exe" {
        // Tells a program where it is. The dynamic linker needs that to find
        // libraries in the same directory.
        crate::kernel::proc::container::seen(unsafe { (*(&raw const SCHED)).tasks[current_proc()].exe() })
    } else if let Some((n, master)) = open_terminal(path) {
        // This is how `ttyname` finds the name.
        if master { b"/dev/ptmx".to_vec() } else { alloc::format!("/dev/pts/{n}").into_bytes() }
    } else {
        let path = match locate(from, path, false) { Ok(p) => p, Err(e) => return e };
        let found = if on_ext2(&path) { unsafe { ext2::readlink(path.as_bytes()) } } else { None };
        match found {
            Some(t) => t,
            None if path == "/proc/self" => alloc::format!("{}", crate::kernel::scheduler::current_ids().0).into_bytes(),
            None if let Some(crate::kernel::procfs::Node::Link(to)) = crate::kernel::procfs::node(&path) => to.into_bytes(),
            None    => return match stat(&path) { Ok(_) => EINVAL, Err(e) => e },
        }
    };
    let n = target.len().min(size as usize);
    if n == 0 { return EINVAL; }
    match unsafe { fillable(out, n as u64) } {
        Ok(to) => { to.copy_from_slice(&target[..n]); n as i64 }
        Err(e) => e,
    }
}

fn set_mode(from: Dir, path: &[u8], mode: u32) -> i64 {
    match locate(from, path, true) {
        Ok(p) if let Err(e) = permissions::owns(&p) => e,
        Ok(p) if let e @ ..0 = own(&p, true) => e,
        Ok(p) => number(KernelRuntime::chmod_at(&p, (mode & 0o7777) as u16)),
        Err(e) => e,
    }
}

fn set_owner(from: Dir, path: &[u8], uid: u32, gid: u32, follow: bool) -> i64 {
    let path = match locate(from, path, follow) { Ok(p) => p, Err(e) => return e };
    if let Err(e) = permissions::may_chown(&path, uid, gid) { return e; }
    if let e @ ..0 = own(&path, true) { return e; }
    number(KernelRuntime::chown_at(&path, uid, gid))
}

/// Do something to an open file. Only those on the disk keep such things.
fn on_file(fd: i32, f: impl FnOnce(i32) -> i64) -> i64 {
    match entry(fd) {
        Ok(e) if e.backend == FdBackend::Ext2 => f(e.raw_fd),
        Ok(_)  => 0,
        Err(e) => e,
    }
}

fn own_file(fd: i32, uid: u32, gid: u32) -> i64 {
    on_file(fd, |raw| permissions::may_chown_open(raw, uid, gid).map_or_else(|e| e, |_| { permissions::changed_open(raw); unsafe { ext2::fchown(raw, uid, gid) } }))
}

/// `utimensat`. A null `path` means the file `from` itself.
unsafe fn set_times(from: Dir, path: u64, times: u64, follow: bool) -> i64 {
    const UTIME_NOW:  u64 = 0x3FFF_FFFF;
    const UTIME_OMIT: u64 = 0x3FFF_FFFE;
    let now = Some(ext2::current_time());
    let (mut atime, mut mtime) = (now, now);
    if times != 0 {
        let raw = match unsafe { bytes(times, 32) } { Ok(b) => b, Err(e) => return e };
        let word = |i: usize| u64::from_ne_bytes(raw[i * 8..i * 8 + 8].try_into().unwrap());
        for (i, time) in [&mut atime, &mut mtime].into_iter().enumerate() {
            match word(i * 2 + 1) {
                UTIME_NOW  => {}
                UTIME_OMIT => *time = None,
                0..1_000_000_000 => *time = Some(word(i * 2) as u32),
                _ => return EINVAL,
            }
        }
    }
    if path == 0 {
        let Some(fd) = from else { return EFAULT };
        let writable = entry(fd).is_ok_and(|e| e.writable);
        return on_file(fd, |raw| match permissions::owns_open(raw) {
            Err(e) if times != 0 => e,
            Err(_) if !writable => EACCES,
            _ => unsafe { ext2::fset_times(raw, atime, mtime) },
        });
    }
    let Some(path) = (unsafe { user_string(path) }) else { return EFAULT };
    let path = match locate(from, path, follow) { Ok(p) => p, Err(e) => return e };
    if let Err(e) = stat(&path) { return e; }
    // Whoever may write may also set the time to now.
    if let Err(e) = permissions::owns(&path).or_else(|e| if times != 0 { Err(e) } else { permissions::may(&path, W) }) { return e; }
    if !on_ext2(&path) { return 0; }
    if let e @ ..0 = own(&path, true) { return e; }
    unsafe { ext2::set_times(path.as_bytes(), atime, mtime) }
}

/// `statfs`: how much room there is.
fn space(path: &str, out: u64) -> i64 {
    if let Err(e) = stat(path) { return e; }
    let mut info = [0u64; 15];
    match ext2::usage().filter(|_| on_ext2(path)) {
        Some((size, blocks, free, inodes, free_inodes)) => {
            info[..7].copy_from_slice(&[0xEF53, size as u64, blocks as u64, free as u64, free as u64, inodes as u64, free_inodes as u64]);
        }
        None => {
            let (used, total) = crate::kernel::paging_allocator::frame_stats();
            let free = total.saturating_sub(used) as u64;
            info[..5].copy_from_slice(&[0x0102_1994, 4096, total as u64, free, free]); // tmpfs
        }
    }
    info[8] = 255;     // longest name
    info[9] = info[1]; // fragment size
    unsafe { put(out, info) }.err().unwrap_or(0)
}

// ── Reading directories ─────────────────────────────────────────────────────
//
// What a directory holds is noted when a program begins to read it. So the
// program may delete the files while it goes through the list.
//
// Each record: total length (2 bytes), type as in `d_type`, inode (4), name.

const RECORD: usize = 7;

/// The next entry of the open directory `e`, and the position after it.
pub fn next_entry(e: &FdEntry) -> Option<(usize, &'static [u8], u32, u8)> {
    let list = e.listing()?;
    let at = e.offset();
    if at == 0 {
        list.clear();
        let mut add = |name: &[u8], inode: u32, kind: u8| {
            list.extend_from_slice(&((RECORD + name.len()) as u16).to_le_bytes());
            list.push(kind);
            list.extend_from_slice(&inode.to_le_bytes());
            list.extend_from_slice(name);
        };
        fill(e.dir_path(), &mut add);
    }
    let rest = list.get(at..).filter(|r| r.len() > RECORD)?;
    let len = u16::from_le_bytes([rest[0], rest[1]]) as usize;
    let inode = u32::from_le_bytes(rest[3..7].try_into().unwrap());
    Some((at + len, &rest[RECORD..len], inode, rest[2]))
}

fn fill(path: &str, add: &mut impl FnMut(&[u8], u32, u8)) {
    const DT_DIR: u8 = 4;
    const DT_REG: u8 = 8;
    if on_ext2(path) {
        unsafe { ext2::list_dir(path.as_bytes(), &mut *add); }
        // The one file in / that isn't on the disk.
        if path == "/" { add(b"diskinfo", 1, DT_REG); }
        return;
    }
    let mut names = alloc::vec![0u8; 64 * 1024];
    let n = vfs::vfs_readdir(path, &mut names).max(0) as usize;
    for (i, line) in names[..n].split(|&b| b == b'\n').filter(|l| !l.is_empty()).enumerate() {
        let name = line.strip_suffix(b"/").unwrap_or(line);
        add(name, 1000 + i as u32, if name.len() < line.len() { DT_DIR } else { DT_REG });
    }
}

/// `lseek` on a directory: to a position that reading it gave, or the start.
pub fn seek_dir(e: &FdEntry, offset: i64, whence: u32) -> i64 {
    let end = e.listing().map_or(0, |l| l.len());
    match whence {
        1 if offset == 0 => {}
        0 if (0..=end as i64).contains(&offset) => e.set_offset(offset as usize),
        _ => return EINVAL,
    }
    e.offset() as i64
}
