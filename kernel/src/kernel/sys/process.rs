//! What Linux programs ask and set about themselves: user ids, names,
//! priorities, processors. There is one user and one processor, so much of it
//! has a fixed answer.

use super::linux::{bytes, put};
use crate::kernel::fs::EINVAL;
use crate::kernel::scheduler::{CURRENT_TASK_IDX, SCHED};
use crate::kernel::proc::container;
use crate::kernel::user_mode::TaskContext;

const EFAULT: i64 = -14;

/// Make the call `c` asks for. `None`: it is not one of these.
pub unsafe fn call(c: &TaskContext) -> Option<i64> {
    let (a, b, d) = (c.arg(0), c.arg(1), c.arg(2));
    let store = |r: Result<(), i64>| r.err().unwrap_or(0);
    if let Some(result) = container::user_call(c.call_number(), a, b, d) { return Some(result); }
    Some(unsafe { match c.call_number() {
        // getresuid, getresgid: real, effective, saved
        118 => store([a, b, d].into_iter().try_for_each(|p| put(p, container::ids().0))),
        120 => store([a, b, d].into_iter().try_for_each(|p| put(p, container::ids().1))),
        157 => control(a, b),
        // getsid; the console's session goes by the number of the first process
        124 => crate::kernel::scheduler::session_of(a as i32).map_or(-3, |s| s.max(1) as i64),
        247 => super::syscall::linux_waitid(a, b as i32, d, c.arg(3)),
        // clock_getres: time comes in ticks of the timer
        229 => if b == 0 { 0 } else { store(put(b, [0i64, 10_000_000])) },
        // readahead, fadvise, mlock and its relatives, ioprio_set, ioprio_get
        187 | 221 | 149..=152 | 325 | 251 | 252 => 0,
        // time
        201 => {
            let ticks = crate::kernel::timer::get_ticks();
            let now = super::syscall::realtime_base(ticks) + ticks / 100;
            if a == 0 { now as i64 } else { put(a, now).err().unwrap_or(now as i64) }
        }
        // set_robust_list: for threads that end while they hold a lock
        273 => 0,
        // rseq: glibc goes without
        334 => -38,
        125 => container::capabilities(a, b),
        126 => 0, // capset
        // reboot, which is also how to switch off. Two numbers guard against accidents.
        169 if container::number() != 0 => -1, // EPERM
        169 if a as u32 != 0xFEE1_DEAD => EINVAL,
        169 => match d as u32 {
            0x4321_FEDC | 0xCDEF_0123 => { crate::kernel::shutdown::request(false); 0 }
            0x0123_4567 => { crate::kernel::shutdown::request(true); 0 }
            0 | 0x89AB_CDEF => 0, // what Ctrl+Alt+Del does
            _ => EINVAL,
        },
        // Nice values are accepted; a raw getpriority of 20 means nice 0.
        140 => 20,
        141 => 0,
        // sched_setparam, sched_getparam, sched_setscheduler, sched_getscheduler
        142 | 144 | 145 => 0,
        143 => store(put(b, 0u32)),
        // sched_get_priority_max and _min; real-time policies have a range
        146 => if matches!(a, 1 | 2) { 99 } else { 0 },
        147 => if matches!(a, 1 | 2) { 1 } else { 0 },
        // sched_setaffinity, sched_getaffinity: the first processor
        203 => 0,
        204 if b < 8 || b % 8 != 0 => EINVAL,
        204 => put(d, 1u64).err().unwrap_or(8),
        // getcpu
        309 => store([a, b].into_iter().filter(|&p| p != 0).try_for_each(|p| put(p, 0u32))),
        _ => return None,
    } })
}

/// `prctl`.
unsafe fn control(option: u64, arg: u64) -> i64 {
    unsafe {
        let task = &raw mut (*(&raw mut SCHED)).tasks[CURRENT_TASK_IDX];
        match option {
            // Signal when the parent ends (not sent), dumpable, timer slack,
            // no new privileges, may be traced by
            1 | 4 | 29 | 38 | 0x5961_6d61 => 0,
            3 | 39 => 1,
            2 => put(arg, 0i32).err().unwrap_or(0), // signal when the parent ends: none
            30 => 50_000,
            // The name of the thread.
            15 => {
                let Some(name) = super::syscall::user_string(arg) else { return EFAULT };
                (*task).set_name(name);
                0
            }
            16 => match bytes(arg, 16) {
                Ok(to) => { to.copy_from_slice(&(*task).name); to[15] = 0; 0 }
                Err(e) => e,
            },
            // Capabilities: keep them for the next user, read and drop the
            // bounding set. There are 41, and programs count them.
            7 | 8 | 27 | 28 => 0,
            23 | 24 if arg > 40 => EINVAL,
            23 | 24 => (option == 23) as i64,
            47 => 0, // ambient capabilities
            21 => 0, // seccomp is off
            _ => EINVAL,
        }
    }
}
