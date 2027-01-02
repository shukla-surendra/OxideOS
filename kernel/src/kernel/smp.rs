//! Several processor cores, and the locks of the kernel.
//!
//! Programs run on all cores at the same time. The kernel does not: whoever enters it, by a
//! system call, an interrupt or an error, takes the lock (`enter`), and gives it back when
//! a program goes on (`leave`, `leave_for`) or the core has nothing to do (`rest`). So
//! the rest of the kernel can go on as if there was one core.
//!
//! A core may be in a program, or wait at the door of the kernel, while another one changes
//! what it relies on: the program's memory, or whether there is such a program at all. Before
//! that, `step_out` makes it leave the program's page table, and forget what it knew about
//! it. It then waits for the lock like any other.
//!
//! Copying large pictures takes long and needs nothing of the kernel. `aside` does it without
//! the lock.
//!
//! Some things have a lock of their own, too, a `Part`: the memory of programs, files, and the
//! network. Who has the kernel's lock takes a part when it first touches what belongs to it
//! (`need`), and gives all back along with the kernel's lock. So one can do many things with a
//! part alone, while another core has the kernel's lock: see `quick`. That never waits for
//! another lock with a part in hand, but for the innermost one (`Leaf`), and gives up
//! if it is asked out. So nobody waits in a circle.

use core::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::*};

use alloc::{boxed::Box, vec::Vec};

use super::arch::{cores as hardware, cpu, page_table};
use super::scheduler::{self, Interest};
use super::user_mode::TaskContext;

pub const MAX_CORES: usize = 16;

/// What each core has for itself. Assembly knows the first fields.
#[repr(C, align(64))]
pub struct Core {
    me: *mut Core,
    /// The stack pointer of a program that makes a system call, for a moment.
    pub user_sp: u64,
    /// The stack for its system calls; on ARM the core's only one.
    pub kernel_sp: u64,
    /// How to get back from a program to the scheduler.
    pub saved: [u64; 8],
    pub id: usize,
    /// How interrupts are sent to it.
    pub address: u64,
    /// The task it runs, or ran last, and the first thread of its process.
    pub task: usize,
    pub proc: usize,
    /// When that began, and when it is the next task's turn.
    pub begun: u64,
    pub slice: u64,
    /// The task's time had come, and it went before the others; and how much longer tasks
    /// like that had this core than the others. See `scheduler::may_hurry`.
    pub hurried: bool,
    pub ahead: u64,
    /// When its timer comes for a wait that is over then; see `due`.
    pub ring: u64,
    /// The cycles that programs had here.
    pub cycles: u64,
    /// Between `begin` and `end`: a task has this core.
    running: bool,
    /// A program is running, or the kernel works for it.
    pub active: bool,
    /// The registers at the system call that is being handled, for calls that wait.
    pub syscall_ctx: Option<TaskContext>,
    /// It has stepped out of this page table and must go back in.
    left: u64,
    /// What it knows of the kernel's own memory; see `kernel_unmapped`.
    knows: u32,
    /// Copies of what its program passed to the running system call; see `keep`.
    kept: Vec<Box<[u8]>>,
    /// The page table of the program that it is in. 0 while it has the lock.
    inside: AtomicU64,
    /// Another core waits until it has stepped out.
    asked: AtomicBool,
    /// Its task was taken away meanwhile.
    evicted: AtomicBool,
    /// Whom to wake as soon as it has the kernel's lock.
    later: Interest,
    idle: AtomicBool,
}

impl Core {
    const fn new() -> Self {
        Self {
            me: core::ptr::null_mut(), user_sp: 0, kernel_sp: 0, saved: [0; 8], id: 0, address: 0,
            task: 0, proc: 0, begun: 0, slice: 0, hurried: false, ahead: 0, ring: u64::MAX, cycles: 0, running: false, active: false, syscall_ctx: None, left: 0, knows: 0, kept: Vec::new(),
            inside: AtomicU64::new(0), asked: AtomicBool::new(false), evicted: AtomicBool::new(false), later: Interest::NONE, idle: AtomicBool::new(false),
        }
    }
}

static mut CORES: [Core; MAX_CORES] = [const { Core::new() }; MAX_CORES];
/// Those in the table, and those that work.
static KNOWN: AtomicUsize = AtomicUsize::new(1);
static ONLINE: AtomicUsize = AtomicUsize::new(1);

/// This core.
#[inline(always)]
pub fn this() -> &'static mut Core { unsafe { &mut *hardware::this() } }

fn others() -> impl Iterator<Item = &'static Core> {
    let me = this().id;
    all().filter(move |c| c.id != me)
}

fn all() -> impl DoubleEndedIterator<Item = &'static Core> {
    (0..KNOWN.load(Relaxed)).map(|i| unsafe { &*(&raw const CORES[i]) })
}

/// How many cores work.
pub fn count() -> usize { ONLINE.load(Relaxed) }

/// The cycles that programs had, on each core.
pub fn cycles() -> impl Iterator<Item = u64> { all().take(count()).map(|c| c.cycles) }

/// The slot of the running task, and the one with what its process shares.
#[inline(always)]
pub fn current_task() -> usize { this().task }
#[inline(always)]
pub fn current_proc() -> usize { this().proc }
pub fn syscall_ctx() -> *mut Option<TaskContext> { &raw mut this().syscall_ctx }

// ── The lock ────────────────────────────────────────────────────────────────

// When it is free, any core that waits may take it. There is no queue: in a virtual machine
// the one whose turn it is may not be running just then, and all others would wait for it.
// On a busy host that happens at nearly every turn, and the machine stands still.

/// The core that has it, counted from 1; 0 if it is free. The first core has it from the start.
static OWNER: AtomicUsize = AtomicUsize::new(1);
/// How many wait.
static WAITING: AtomicUsize = AtomicUsize::new(0);
/// How long a core that comes lets those go first who wait already. So one that is in and
/// out of the kernel all the time doesn't keep the others out.
const POLITE: u32 = 64;

/// Whether this core has it.
pub fn held() -> bool { OWNER.load(Relaxed) == this().id + 1 }

/// Interrupts must be masked: one would wait for the lock behind us.
fn lock() {
    let me = this();
    let take = || OWNER.load(Relaxed) == 0 && OWNER.compare_exchange(0, me.id + 1, Acquire, Relaxed).is_ok();
    for _ in 0..POLITE {
        if WAITING.load(Relaxed) == 0 { break; }
        cpu::spin_hint();
    }
    WAITING.fetch_add(1, Relaxed);
    while !take() {
        if me.asked.load(Acquire) {
            unsafe { page_table::switch(hardware::no_program()); }
            me.left = me.inside.swap(0, Relaxed);
            fence(SeqCst); // for `barrier`
            me.asked.store(false, Release);
        }
        cpu::spin_hint();
    }
    WAITING.fetch_sub(1, Relaxed);
    me.inside.store(0, Relaxed);
    let left = core::mem::take(&mut me.left);
    let stays = left != 0 && !me.evicted.load(Relaxed);
    let now = UNMAPPED.load(Relaxed);
    if stays || me.knows != now { unsafe { page_table::switch(if stays { left } else { page_table::current() }); } }
    me.knows = now;
}

/// How often the kernel gave up memory of its own.
static UNMAPPED: AtomicU32 = AtomicU32::new(0);

/// This core has forgotten a page of the kernel. The others do so when they come in:
/// until then they don't use any.
pub fn kernel_unmapped() { this().knows = UNMAPPED.fetch_add(1, Relaxed).wrapping_add(1); }

fn unlock() {
    for part in PARTS { part.let_go(); }
    if MORE.swap(false, Relaxed) { wake_one(); }
    OWNER.store(0, Release);
}

/// What `enter` found.
#[derive(Clone, Copy, PartialEq)]
pub enum Entered {
    /// The kernel was interrupted, which has the lock already.
    Within,
    /// This core has the lock now.
    Now,
    /// The same, but the program that it comes from is no more: call `give_up`.
    Evicted,
}

/// The first thing in the kernel, with interrupts masked.
pub fn enter() -> Entered {
    if held() { return Entered::Within; }
    lock();
    this().kept.clear();
    if !this().evicted.swap(false, Relaxed) { return Entered::Now; }
    this().running = false;
    Entered::Evicted
}

/// Copy what a program passed to a system call. Its other threads can change the original
/// at any time, after it was checked, too. The copy lasts until the next call.
pub fn keep(text: &[u8]) -> &'static [u8] {
    let copy: Box<[u8]> = text.into();
    let bytes = &raw const *copy;
    this().kept.push(copy);
    unsafe { &*bytes }
}

/// The program that this core comes from has ended: back to the scheduler.
pub unsafe fn give_up() -> ! { unsafe { super::user_mode::exit_to_kernel(scheduler::EXIT_EVICTED) } }

/// The last thing in the kernel, before what was interrupted goes on.
pub fn leave(entered: Entered, to_program: bool) {
    if entered == Entered::Within { return; }
    if to_program { leave_for(page_table::current()); } else { unlock(); }
}

/// A program with this page table goes on now. Interrupts must be masked until then.
pub fn leave_for(root: u64) {
    this().inside.store(root, Relaxed); // before the lock is free
    unlock();
}

/// Wait for an interrupt, and let the others in for that time. Not in a program's system
/// call: it would have to expect that all has changed after this.
pub fn rest() {
    debug_assert!(!this().active);
    let on = cpu::irq_save();
    let me = this();
    me.idle.store(true, Relaxed);
    unlock();
    hardware::rest();
    lock();
    me.idle.store(false, Relaxed);
    cpu::irq_restore(on);
}

/// Let the others into the kernel while `f` copies pictures. All that it touches must stay
/// where it is, whatever the others do: hold it before. `f` must not use the kernel
/// otherwise, not even allocate memory. After this, much may have changed.
///
/// False: this was a system call, and its program is no more. Let go of what you hold, then
/// call `give_up`.
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
#[must_use]
pub fn aside(f: impl FnOnce()) -> bool {
    debug_assert!(held());
    let on = cpu::irq_save();
    let me = this();
    let program = me.active.then(page_table::current);
    // Its page table may be freed meanwhile.
    if program.is_some() { unsafe { page_table::switch(hardware::no_program()); } }
    unlock();
    // An interrupt would take the lock and give it back, which a system call doesn't expect.
    if program.is_none() { cpu::irq_restore(on); }
    f();
    cpu::irq_save();
    lock();
    let Some(root) = program else { cpu::irq_restore(on); return true };
    let stays = !me.evicted.swap(false, Relaxed);
    if stays { unsafe { page_table::switch(root); } } else { me.running = false; }
    cpu::irq_restore(on);
    stays
}

// ── Locks for a part ────────────────────────────────────────────────────────

/// A part of the kernel with a lock of its own.
pub struct Part { owner: AtomicUsize }

/// The regions and page tables of programs.
pub static MEMORY: Part = Part::new();
/// The disks, and what is known of the files on them.
pub static FILES: Part = Part::new();
/// Internet sockets and the network card.
pub static NETWORK: Part = Part::new();
static PARTS: [&Part; 3] = [&MEMORY, &FILES, &NETWORK];

impl Part {
    const fn new() -> Self { Self { owner: AtomicUsize::new(0) } }

    fn is_mine(&self) -> bool { self.owner.load(Relaxed) == this().id + 1 }

    fn take(&self) -> bool {
        self.owner.load(Relaxed) == 0 && self.owner.compare_exchange(0, this().id + 1, Acquire, Relaxed).is_ok()
    }

    /// Before anything that belongs to this part is touched. It stays this core's until
    /// that gives back the kernel's lock.
    #[inline]
    pub fn need(&self) { if !self.is_mine() { self.wait(); } }

    fn wait(&self) {
        debug_assert!(held(), "something was touched without its lock");
        // An interrupt of this core may be first.
        while !self.take() && !self.is_mine() { cpu::spin_hint(); }
        forget_unmapped();
    }

    /// For `quick`: None if another core waits for this one.
    pub fn hold(&'static self) -> Option<Hold> {
        debug_assert!(!held());
        while !self.take() {
            if this().asked.load(Relaxed) { return None; }
            cpu::spin_hint();
        }
        forget_unmapped();
        Some(Hold(self))
    }

    fn let_go(&self) { if self.is_mine() { self.owner.store(0, Release); } }
}

/// A part that is held without the kernel's lock.
pub struct Hold(&'static Part);
impl Drop for Hold { fn drop(&mut self) { self.0.let_go(); } }

/// Something that belongs to a part. Whoever looks at it gets that part's lock.
pub struct Of<T> { part: &'static Part, value: T }

impl<T> Of<T> { pub const fn new(part: &'static Part, value: T) -> Self { Self { part, value } } }
impl<T> core::ops::Deref for Of<T> {
    type Target = T;
    fn deref(&self) -> &T { self.part.need(); &self.value }
}
impl<T> core::ops::DerefMut for Of<T> {
    fn deref_mut(&mut self) -> &mut T { self.part.need(); &mut self.value }
}

/// What others gave up of the kernel's memory may be at these addresses again, elsewhere.
fn forget_unmapped() {
    let (me, now) = (this(), UNMAPPED.load(Relaxed));
    if me.knows != now { unsafe { page_table::switch(page_table::current()); } }
    me.knows = now;
}

/// Something for the program of this core, which has just come into the kernel, without the
/// kernel's lock. None if it has to be done with it. Then `f` must not have done anything yet.
///
/// Meanwhile nobody changes an entry of the program's page table that is there, or its
/// descriptors, nor can it end: who wants that asks this core out first, and waits. `f`
/// may look at those, and at what belongs to a part that it holds; only one at a time. It must
/// not use memory of the program that is not there yet, and do nothing that can wait.
pub fn quick<T>(f: impl FnOnce() -> Option<T>) -> Option<T> {
    let me = this();
    if held() || !me.active || me.asked.load(Relaxed) { return None; }
    let result = f();
    debug_assert!(PARTS.iter().all(|p| !p.is_mine()));
    if !me.later.is_none() {
        let entered = enter();
        scheduler::wake_waiting_for(core::mem::replace(&mut me.later, Interest::NONE));
        if entered == Entered::Evicted { unsafe { give_up(); } }
        leave(entered, true);
    }
    result
}

/// Do `f` with this part only, and let the others have the rest of the kernel. Like `rest`,
/// not in a program's system call.
pub fn alone(part: &'static Part, f: impl FnOnce()) {
    debug_assert!(held() && !this().active);
    // An interrupt would wait for the kernel's lock with the part in hand.
    let on = cpu::irq_save();
    unlock();
    if let Some(_part) = part.hold() { f(); }
    lock();
    let later = core::mem::replace(&mut this().later, Interest::NONE);
    if !later.is_none() { scheduler::wake_waiting_for(later); }
    cpu::irq_restore(on);
}

/// Without the kernel's lock nobody can be woken: do it afterwards.
pub fn wake_later(what: Interest) { this().later.add(what); }

/// The innermost lock, for a moment: whoever has it takes no other one. Who has it
/// already can take it once more.
pub struct Leaf { owner: AtomicUsize, more: AtomicUsize }

impl Leaf {
    pub const fn new() -> Self { Self { owner: AtomicUsize::new(0), more: AtomicUsize::new(0) } }

    pub fn hold(&self) -> LeafHold<'_> {
        let on = cpu::irq_save();
        let id = this().id + 1;
        if self.owner.load(Relaxed) == id {
            self.more.fetch_add(1, Relaxed);
        } else {
            while self.owner.load(Relaxed) != 0 || self.owner.compare_exchange(0, id, Acquire, Relaxed).is_err() { cpu::spin_hint(); }
            forget_unmapped();
        }
        LeafHold(self, on)
    }
}

pub struct LeafHold<'a>(&'a Leaf, bool);
impl Drop for LeafHold<'_> {
    fn drop(&mut self) {
        if self.0.more.load(Relaxed) > 0 { self.0.more.fetch_sub(1, Relaxed); } else { self.0.owner.store(0, Release); }
        cpu::irq_restore(self.1);
    }
}

// ── Work for the others ─────────────────────────────────────────────────────

/// There may be a task that another core can run.
static MORE: AtomicBool = AtomicBool::new(false);
pub fn more_to_run() { MORE.store(true, Relaxed); }

pub fn any_idle() -> bool { others().any(|c| c.idle.load(Relaxed)) }

/// The first core has the desktop or the console to do: ask it last.
fn wake_one() {
    let me = this().id;
    if let Some(c) = all().rev().find(|c| c.id != me && c.idle.load(Relaxed)) {
        c.idle.store(false, Relaxed);
        unsafe { hardware::interrupt(c); }
    }
}

/// This core waits for an interrupt, or did until this one.
pub fn is_idle() -> bool { this().idle.load(Relaxed) }

/// Another core is to look at what is due, best one that has nothing to do.
pub fn ask_another() {
    let me = this().id;
    let mut them = || all().rev().filter(|c| c.id != me);
    let resting = them().find(|c| c.idle.load(Relaxed));
    if let Some(c) = resting.or_else(|| them().find(|c| c.running)) { unsafe { hardware::interrupt(c); } }
}

/// The first core is to look at what happened.
pub fn wake_first() {
    let first = unsafe { &*(&raw const CORES[0]) };
    if this().id != 0 && first.idle.load(Relaxed) { unsafe { hardware::interrupt(first); } }
}

/// Something came up for the task in this slot. If it runs on another core, that one is to
/// look now, and not when its time is up.
pub fn nudge(task: usize) {
    if let Some(c) = others().find(|c| c.running && c.task == task) { unsafe { hardware::interrupt(c); } }
}

// ── What others rely on ─────────────────────────────────────────────────────

fn ask_out(which: impl Fn(&Core) -> bool) {
    if KNOWN.load(Relaxed) == 1 { return; }
    let affected = |c: &&Core| c.inside.load(Relaxed) != 0 && which(c);
    for c in others().filter(affected) {
        c.asked.store(true, Release);
        unsafe { hardware::interrupt(c); }
    }
    for c in others() { while c.asked.load(Acquire) { cpu::spin_hint(); } }
}

/// No other core uses this page table any more, until the lock is free. To be called
/// before an entry is changed that a program may be using.
pub fn step_out(root: u64) { ask_out(|c| c.inside.load(Relaxed) == root); }

/// No other thread of this process is in `quick`, or comes into it until the lock is free. To
/// be called before the process's descriptors are changed.
pub fn step_out_all() {
    let proc = this().proc;
    ask_out(|c| c.running && c.proc == proc);
}

/// Every program on another core has seen all that this one wrote, and the reverse.
pub fn barrier() {
    fence(SeqCst);
    ask_out(|_| true);
    fence(SeqCst);
}

/// Take the tasks of the process in slot `proc` off the other cores. What their registers
/// held is lost.
pub fn evict(proc: usize) {
    ask_out(|c| c.running && c.proc == proc);
    for c in others().filter(|c| c.running && c.proc == proc) { c.evicted.store(true, Relaxed); }
}

/// This core belongs to a task from now on, or no longer.
pub fn begin(task: usize, proc: usize, hurried: bool) {
    let (me, now) = (this(), super::timer::nanos());
    (me.task, me.proc, me.running, me.hurried) = (task, proc, true, hurried);
    (me.begun, me.slice) = (now, now + scheduler::SLICE);
}
pub fn end() { this().running = false; }
/// Not if the program was taken away.
pub fn is_running() -> bool { this().running }

// ── Start ───────────────────────────────────────────────────────────────────

#[used] #[unsafe(link_section = ".requests")]
static MP_REQUEST: limine::request::MpRequest = limine::request::MpRequest::new();

/// The very first thing at boot: this is core 0.
pub unsafe fn init_first() {
    unsafe {
        let core = &raw mut CORES[0];
        (*core).me = core;
        hardware::set_this(core);
    }
}

/// Start the other cores. Call it when the kernel is ready for programs.
pub unsafe fn start() {
    // One alone needs its own timer as well.
    let ready = unsafe { hardware::prepare() };
    let Some(found) = MP_REQUEST.get_response() else { return };
    if found.cpus().len() < 2 { return; }
    let log = |text: core::fmt::Arguments| unsafe { super::serial::SERIAL_PORT.write_fmt(text) };
    if !ready { return log(format_args!("[cores] no way to reach the others; using one\n")); }
    let mut known = 1;
    for cpu in found.cpus().iter().filter(|c| !hardware::is_this(c)).take(MAX_CORES - 1) {
        unsafe {
            let core = &raw mut CORES[known];
            (*core).me = core;
            (*core).id = known;
            hardware::set_up(&mut *core, cpu);
            cpu.extra.store(core as u64, Release);
        }
        known += 1;
    }
    KNOWN.store(known, Relaxed);
    for cpu in found.cpus().iter().filter(|c| c.extra.load(Relaxed) != 0) { cpu.goto_address.write(hardware::START); }
    // They need the lock for a moment each.
    for _ in 0..100 {
        if count() == known { break; }
        rest();
    }
    log(format_args!("[cores] {} of {} are working\n", count(), found.cpus().len()));
}

/// Where the other cores arrive, able to take interrupts, but with all masked.
pub unsafe fn work(prepare: unsafe fn(&Core)) -> ! {
    lock();
    unsafe { prepare(this()); }
    ONLINE.fetch_add(1, Relaxed);
    loop {
        unsafe { scheduler::take_turns(); }
        if !scheduler::has_more_to_run() { rest(); }
    }
}
