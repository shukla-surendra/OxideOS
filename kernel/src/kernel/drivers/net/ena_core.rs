//! How to talk to EC2's network card, the ENA ("Elastic Network Adapter"). What it
//! needs from the kernel is behind the trait `Hw`, so that `tests/ena_core.rs` can run
//! it on any computer, against a card made of software: QEMU has none.
//!
//! The card takes commands from an **admin queue** in memory. With these we ask what
//! it can do, and make two pairs of queues, for sending and receiving. In each pair,
//! we write **descriptors** ("send this buffer") to a submission queue, and the card
//! writes to a completion queue which of them it is done with. Our descriptors and
//! its answers carry a **phase** bit that changes each time a queue wraps around: that
//! is how one side tells new entries from old ones.
//!
//! The queue for sending can also be inside the card (LLQ, "low latency queue"). We
//! write the start of the frame there together with its descriptors. Newer machines
//! want it this way.
//!
//! The layouts follow Linux's driver (`drivers/net/ethernet/amazon/ena`).

use core::sync::atomic::{AtomicU16, Ordering};

/// Memory that the card can reach, and its address there.
#[derive(Clone, Copy)]
pub struct Dma { pub at: *mut u8, pub bus: u64 }

impl Dma {
    fn get<T: Copy>(self, off: usize) -> T { unsafe { (self.at.add(off) as *const T).read_volatile() } }
    fn set<T: Copy>(self, off: usize, v: T) { unsafe { (self.at.add(off) as *mut T).write_volatile(v) } }
    fn lo(self) -> u32 { self.bus as u32 }
    fn hi(self) -> u32 { (self.bus >> 32) as u32 & 0xFFFF }
    fn part(self, off: usize) -> Dma { Dma { at: unsafe { self.at.add(off) }, bus: self.bus + off as u64 } }
    fn clear(self, len: usize) { for i in 0..len / 8 { self.set(i * 8, 0u64); } }
}

pub trait Hw {
    fn read(&mut self, reg: usize) -> u32;
    fn write(&mut self, reg: usize, v: u32);
    /// Does the card answer to reads of its registers itself, or by a write to memory?
    fn reads_by_dma(&self) -> bool;
    /// The size of the card's own memory for queues; 0 if it has none.
    fn card_memory(&self) -> usize;
    fn write_card_memory(&mut self, off: usize, v: u64);
    /// Zeroed, one piece, starting at a page. It is never given back.
    fn alloc(&mut self, len: usize) -> Option<Dma>;
    /// What was written before is seen before what is written after.
    fn fence(&self);
    /// Wait for about a tenth of a millisecond.
    fn pause(&mut self);
    /// Milliseconds since some time.
    fn now(&self) -> u64;
}

// ── Registers ────────────────────────────────────────────────────────────────

const CAPS: usize = 0x08;
const AQ_BASE: usize = 0x10; // and the upper half after it, as with the other bases
const AQ_CAPS: usize = 0x18;
const ACQ_BASE: usize = 0x20;
const ACQ_CAPS: usize = 0x28;
const AQ_DOORBELL: usize = 0x2C;
const AENQ_CAPS: usize = 0x34;
const AENQ_BASE: usize = 0x38;
const INTR_MASK: usize = 0x4C;
const DEV_CTL: usize = 0x54;
const DEV_STS: usize = 0x58;
const READ_BY_DMA: usize = 0x5C;
const READ_ANSWER: usize = 0x60;

const READY: u32 = 1;
const RESETTING: u32 = 1 << 3;

// ── Admin commands ───────────────────────────────────────────────────────────

const CREATE_SQ: u32 = 1;
const CREATE_CQ: u32 = 3;
const GET_FEATURE: u32 = 8;
const SET_FEATURE: u32 = 9;

const ATTRIBUTES: u32 = 1;
const MAX_QUEUES: u32 = 2;
const LLQ: u32 = 4;
const MAX_QUEUES_EXT: u32 = 7;
const HOST_INFO: u32 = 28;

const ADMIN_DEPTH: usize = 32;
const ADMIN_ENTRY: usize = 64;

// ── The two pairs of queues ──────────────────────────────────────────────────

/// The network is looked after 100 times a second when nothing else happens. A
/// thousand frames is what arrives until then at 1 Gbit/s.
const RX_DEPTH: usize = 1024;
const TX_DEPTH: usize = 256;
const BUF: usize = 2048;
const TX: u32 = 1;
const RX: u32 = 2;

const PHASE: u32 = 1 << 24;
const FIRST: u32 = 1 << 26;
const LAST: u32 = 1 << 27;
const COMP_REQ: u32 = 1 << 28;
/// A descriptor about the headers: "extended", valid, to be kept. All else in it is 0,
/// as we ask for no help with them.
const META: u32 = 1 << 23 | 1 << 20 | 1 << 14 | 1 << 21;

/// An entry of the queue inside the card: two descriptors, then the start of the frame.
const ENTRY: usize = 128;
const INLINE: usize = ENTRY - 2 * 16;

/// Without a completion for so long, the card is taken to be stuck.
const STUCK_MS: u64 = 5000;

/// Where the queue for sending is.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Place {
    Memory,
    /// In the card, at this offset. `meta`: it wants a `META` descriptor with each frame.
    Card { at: usize, meta: bool },
}

/// Both queues of a pair, and what is needed to go on in them. The positions count
/// on without wrapping at the depth.
#[derive(Clone, Copy)]
struct Pair {
    sq: Dma, cq: Dma, bufs: Dma,
    depth: usize,
    tail: u16, head: u16,
    sq_phase: bool, cq_phase: bool,
    doorbell: usize,
    /// Where to say how far we read; 0 if the card doesn't want to know.
    head_doorbell: usize,
}

impl Pair {
    fn slot(&self) -> usize { self.tail as usize % self.depth }
    fn advance(&mut self) {
        self.tail = self.tail.wrapping_add(1);
        if self.slot() == 0 { self.sq_phase = !self.sq_phase; }
    }
    fn advance_head(&mut self) {
        self.head = self.head.wrapping_add(1);
        if self.head as usize % self.depth == 0 { self.cq_phase = !self.cq_phase; }
    }
}

pub struct Ena<H: Hw> {
    hw: H,
    pub mac: [u8; 6],
    pub place: Place,
    /// Admin queue, its completions, its events (which we don't use), and one page each
    /// for register reads and for what we tell about ourselves.
    aq: Dma, acq: Dma, aenq: Dma, answer: Dma, about: Dma,
    sent: u16,
    tx: Pair, rx: Pair,
    max_inline: usize,
    /// Which buffers for sending are in use, and how many.
    busy: [bool; TX_DEPTH],
    in_flight: usize,
    /// When something was last completed, or first sent with nothing in flight.
    progress: u64,
    /// In the middle of a frame that is too large for one buffer.
    skipping: bool,
    working: bool,
    pub resets: u32,
}

static READS: AtomicU16 = AtomicU16::new(0);

impl<H: Hw> Ena<H> {
    pub fn new(mut hw: H) -> Result<Self, &'static str> {
        let mut alloc = |len| hw.alloc(len).ok_or("no memory");
        let mut pair = |depth: usize, sq: usize, cq: usize| Ok::<_, &'static str>(Pair {
            sq: alloc(depth * sq)?, cq: alloc(depth * cq)?, bufs: alloc(depth * BUF)?, depth,
            tail: 0, head: 0, sq_phase: true, cq_phase: true, doorbell: 0, head_doorbell: 0,
        });
        let (tx, rx) = (pair(TX_DEPTH, 16, 8)?, pair(RX_DEPTH, 16, 16)?);
        let mut ena = Ena {
            aq: alloc(4096)?, acq: alloc(4096)?, aenq: alloc(4096)?, answer: alloc(4096)?, about: alloc(4096)?,
            hw, mac: [0; 6], place: Place::Memory, sent: 0, tx, rx, max_inline: 0,
            busy: [false; TX_DEPTH], in_flight: 0, progress: 0, skipping: false, working: false, resets: 0,
        };
        ena.start()?;
        Ok(ena)
    }

    // ── Bringing it up ───────────────────────────────────────────────────────

    fn write_address(&mut self, reg: usize, to: Dma) {
        self.hw.write(reg, to.bus as u32);
        self.hw.write(reg + 4, (to.bus >> 32) as u32);
    }

    fn read(&mut self, reg: usize) -> Result<u32, &'static str> {
        let v = if self.hw.reads_by_dma() {
            // The answer has our number, the register's offset, and the value.
            let seq = READS.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
            self.answer.set(0, !seq);
            self.hw.fence();
            self.hw.write(READ_BY_DMA, (reg as u32) << 16 | seq as u32);
            let mut tries = 0;
            while self.answer.get::<u16>(0) != seq {
                tries += 1;
                if tries > 2000 { return Err("a register can't be read"); }
                self.hw.pause();
            }
            self.hw.fence();
            if self.answer.get::<u16>(2) != reg as u16 { return Err("the wrong register was read"); }
            self.answer.get(4)
        } else {
            self.hw.read(reg)
        };
        if v == !0 { Err("the card is gone") } else { Ok(v) }
    }

    fn wait_for_reset(&mut self, state: u32, ms: u32) -> Result<(), &'static str> {
        for _ in 0..ms * 10 {
            if self.read(DEV_STS)? & RESETTING == state { return Ok(()); }
            self.hw.pause();
        }
        Err("it can't be reset")
    }

    /// Reset the card and set everything up. Also used when it is stuck.
    fn start(&mut self) -> Result<(), &'static str> {
        self.working = false;
        self.write_address(READ_ANSWER, self.answer);
        let caps = self.read(CAPS)?;
        if self.read(DEV_STS)? & READY == 0 { return Err("it isn't ready"); }
        let patience = (caps >> 1 & 0x1F) * 100;
        self.hw.write(DEV_CTL, 1);
        self.write_address(READ_ANSWER, self.answer);
        self.wait_for_reset(RESETTING, patience)?;
        self.hw.write(DEV_CTL, 0);
        self.wait_for_reset(0, patience)?;

        self.sent = 0;
        self.aq.clear(4096);
        self.acq.clear(4096);
        self.aenq.clear(4096);
        self.hw.fence();
        let caps = (ADMIN_DEPTH | ADMIN_ENTRY << 16) as u32;
        self.write_address(AQ_BASE, self.aq);
        self.write_address(ACQ_BASE, self.acq);
        self.hw.write(AQ_CAPS, caps);
        self.hw.write(ACQ_CAPS, caps);
        self.write_address(AENQ_BASE, self.aenq);
        self.hw.write(AENQ_CAPS, caps);
        self.hw.write(INTR_MASK, 1);

        self.introduce();
        let about = self.feature(ATTRIBUTES, 0)?;
        let supported = about[2];
        for (i, byte) in self.mac.iter_mut().enumerate() { *byte = (about[6 + i / 4] >> (i % 4 * 8)) as u8; }
        let has = |feature: u32| supported >> feature & 1 != 0;

        // The largest depths of: sending, its completions, receiving, its completions.
        let depths;
        if has(MAX_QUEUES_EXT) {
            let q = self.feature(MAX_QUEUES_EXT, 1)?;
            depths = [q[5], q[6], q[7], q[8]];
            self.max_inline = q[9] as usize;
        } else {
            let q = self.feature(MAX_QUEUES, 0)?;
            depths = [q[1], q[3], q[1], q[3]];
            self.max_inline = q[6] as usize;
        }
        let mut most = depths[0].min(depths[1]);
        self.place = Place::Memory;
        if has(LLQ) && self.hw.card_memory() > 0 {
            if let Some((depth, meta)) = self.choose_card_memory() {
                self.place = Place::Card { at: 0, meta };
                most = depth.min(depths[1]);
            }
        }
        let fits = |most: u32, ours: usize| if most == 0 { Err("it has no queues") } else { Ok(ours.min(1 << most.ilog2())) };
        self.tx.depth = fits(most, TX_DEPTH)?;
        self.rx.depth = fits(depths[2].min(depths[3]), RX_DEPTH)?;

        self.tx = self.create(TX, self.tx, 8)?;
        self.rx = self.create(RX, self.rx, 16)?;
        self.busy = [false; TX_DEPTH];
        self.in_flight = 0;
        self.skipping = false;
        // One place stays free, so that full and empty are not the same.
        for id in 0..self.rx.depth - 1 { self.offer(id as u16); }
        self.ring_rx();
        self.working = true;
        Ok(())
    }

    /// One admin command: its words after the first, and those of the answer after the
    /// first two.
    fn command(&mut self, opcode: u32, words: &[u32]) -> Result<[u32; 14], &'static str> {
        let slot = self.sent as usize % ADMIN_DEPTH;
        let phase = (self.sent as usize / ADMIN_DEPTH + 1) as u32 & 1;
        let (to, from) = (self.aq.part(slot * ADMIN_ENTRY), self.acq.part(slot * ADMIN_ENTRY));
        for i in 1..16 { to.set(i * 4, words.get(i - 1).copied().unwrap_or(0)); }
        to.set(0, slot as u32 | opcode << 16 | phase << 24);
        self.sent = self.sent.wrapping_add(1);
        self.hw.fence();
        self.hw.write(AQ_DOORBELL, self.sent as u32);

        let mut tries = 0;
        let first = loop {
            let first: u32 = from.get(0);
            if first >> 24 & 1 == phase { break first; }
            tries += 1;
            if tries > 30_000 { return Err("a command is not answered"); }
            self.hw.pause();
        };
        self.hw.fence();
        if first & 0xFFF != slot as u32 { return Err("the answer to another command"); }
        if first >> 16 & 0xFF != 0 { return Err("a command failed"); }
        Ok(core::array::from_fn(|i| from.get(8 + i * 4)))
    }

    fn feature(&mut self, id: u32, version: u32) -> Result<[u32; 14], &'static str> {
        self.command(GET_FEATURE, &[0, 0, 0, id << 8 | version << 16])
    }

    /// Say who we are. The card may treat drivers differently by what they know; there is
    /// no number for us, and we do as Linux does. If it doesn't want to hear, fine.
    fn introduce(&mut self) {
        const LINUX: u32 = 1;
        const RX_OFFSET: u32 = 1 << 1;
        for (i, b) in b"OxideOS".iter().enumerate() { self.about.set(4 + i, *b); self.about.set(136 + i, *b); }
        self.about.set(0, LINUX);
        self.about.set(172, 1u32); // version of the driver
        self.about.set(184, 2u16 << 8); // of the card's specification
        self.about.set(188, 1u16); // processors
        self.about.set(192, RX_OFFSET);
        self.hw.fence();
        let _ = self.command(SET_FEATURE, &[0, 0, 0, HOST_INFO << 8, self.about.lo(), self.about.hi()]);
    }

    /// Ask for the queue in the card, in the one form that we know. Its largest depth,
    /// and whether it wants `META`; `None` if it can't be had.
    fn choose_card_memory(&mut self) -> Option<(u32, bool)> {
        // Each of these has what is supported in its lower half, and takes the choice in
        // its upper half: header within the entry, 128 bytes, two descriptors before
        // the header, several in an entry.
        const CHOICE: [u32; 4] = [1, 1, 2, 2];
        const NO_META_CACHE: u32 = 1 << 0;
        const LIMITED_BURST: u32 = 1 << 1;
        let can = self.feature(LLQ, 0).ok()?;
        if can[0] == 0 || can[1] == 0 || (0..4).any(|i| can[2 + i] & CHOICE[i] == 0) { return None; }
        let [header, size, before, stride] = CHOICE.map(|c| c << 16);
        // We ring the doorbell after each entry, so no limit on a burst matters.
        self.command(SET_FEATURE, &[0, 0, 0, LLQ << 8, 0, 0, header, size, before, stride, 0, NO_META_CACHE | LIMITED_BURST]).ok()?;
        Some((can[1], can[7] & NO_META_CACHE != 0))
    }

    /// Make a pair of queues. `entry`: the size of a completion.
    fn create(&mut self, direction: u32, mut p: Pair, entry: usize) -> Result<Pair, &'static str> {
        p.sq.clear(p.depth * 16);
        p.cq.clear(p.depth * entry);
        (p.tail, p.head, p.sq_phase, p.cq_phase) = (0, 0, true, true);
        let depth = (p.depth as u32) << 16;

        const NO_INTERRUPT: u32 = !0;
        let made = self.command(CREATE_CQ, &[(entry as u32 / 4) << 8 | depth, NO_INTERRUPT, p.cq.lo(), p.cq.hi()])?;
        if made[0] >> 16 != p.depth as u32 { return Err("a queue of another size"); }
        p.head_doorbell = made[2] as usize;

        let in_card = direction == TX && self.place != Place::Memory;
        let policy: u32 = if in_card { 3 } else { 1 };
        let base = if in_card { [0, 0] } else { [p.sq.lo(), p.sq.hi()] };
        const ONE_PIECE: u32 = 1 << 24;
        let made = self.command(CREATE_SQ, &[direction << 5 | policy << 16 | ONE_PIECE, made[0] & 0xFFFF | depth, base[0], base[1]])?;
        p.doorbell = made[1] as usize;
        if let (true, Place::Card { at, .. }) = (in_card, &mut self.place) {
            *at = made[2] as usize;
            if *at + p.depth * ENTRY > self.hw.card_memory() { return Err("a queue outside of its memory"); }
        }
        Ok(p)
    }

    // ── Sending ──────────────────────────────────────────────────────────────

    /// Take back the buffers of what was sent.
    fn reap(&mut self) {
        let mut any = false;
        loop {
            let at = self.tx.cq.part(self.tx.head as usize % self.tx.depth * 8);
            // Number (16 bits), status, and flags with the phase.
            let v: u32 = at.get(0);
            if (v >> 24 & 1 != 0) != self.tx.cq_phase { break; }
            if let Some(busy) = self.busy.get_mut(v as usize & 0xFFFF) {
                if core::mem::take(busy) { self.in_flight -= 1; }
            }
            self.tx.advance_head();
            any = true;
        }
        if any {
            self.progress = self.hw.now();
            if self.tx.head_doorbell != 0 { self.hw.write(self.tx.head_doorbell, self.tx.head as u32); }
        }
    }

    /// Send a frame. False if that isn't possible now.
    pub fn send(&mut self, frame: &[u8]) -> bool {
        self.look_after();
        let slot = self.tx.slot();
        if !self.working || frame.is_empty() || frame.len() > BUF || self.busy[slot] || self.in_flight + 1 >= self.tx.depth { return false; }

        let buf = self.tx.bufs.part(slot * BUF);
        unsafe { core::ptr::copy_nonoverlapping(frame.as_ptr(), buf.at, frame.len()); }
        // In the card go the first bytes themselves. In memory, this only tells it how
        // much it may want to read first.
        let inline = frame.len().min(if self.place == Place::Memory { self.max_inline } else { INLINE }).min(255);
        let (skip, meta) = match self.place { Place::Memory => (0, false), Place::Card { meta, .. } => (inline, meta) };
        let rest = buf.part(skip);
        let len = (frame.len() - skip) as u32;
        let phase = if self.tx.sq_phase { PHASE } else { 0 };
        let id = slot as u32;
        let descriptor = [
            len | phase | LAST | COMP_REQ | if meta { 0 } else { FIRST } | id >> 10 << 16,
            id << 22,
            if len > 0 { rest.lo() } else { 0 },
            if len > 0 { rest.hi() } else { 0 } | (inline as u32) << 24,
        ];
        match self.place {
            Place::Memory => {
                let at = self.tx.sq.part(slot * 16);
                for i in [1, 2, 3, 0] { at.set(i * 4, descriptor[i]); }
                self.hw.fence();
            }
            Place::Card { at, .. } => {
                let mut entry = [0u8; ENTRY];
                let mut put = |n: usize, d: [u32; 4]| for i in 0..4 { entry[n * 16 + i * 4..][..4].copy_from_slice(&d[i].to_le_bytes()); };
                if meta { put(0, [META | FIRST | phase, 0, 0, 0]); }
                put(meta as usize, descriptor);
                entry[ENTRY - INLINE..][..inline].copy_from_slice(&frame[..inline]);
                self.hw.fence();
                for (i, eight) in entry.chunks_exact(8).enumerate() {
                    self.hw.write_card_memory(at + slot * ENTRY + i * 8, u64::from_le_bytes(eight.try_into().unwrap()));
                }
                self.hw.fence();
            }
        }
        if self.in_flight == 0 { self.progress = self.hw.now(); }
        self.busy[slot] = true;
        self.in_flight += 1;
        self.tx.advance();
        self.hw.write(self.tx.doorbell, self.tx.tail as u32);
        true
    }

    /// Clean up after sending, and start the card again if it is stuck.
    fn look_after(&mut self) {
        if self.working { self.reap(); }
        let now = self.hw.now();
        let stuck = if self.working { self.in_flight > 0 } else { true };
        if stuck && now.wrapping_sub(self.progress) > STUCK_MS {
            self.resets += 1;
            let _ = self.start(); // if not, again after the same time
            self.progress = self.hw.now();
        }
    }

    // ── Receiving ────────────────────────────────────────────────────────────

    /// Give the card a buffer to fill.
    fn offer(&mut self, id: u16) {
        const FIRST_LAST_COMP_REQ: u32 = 1 << 2 | 1 << 3 | 1 << 4;
        let buf = self.rx.bufs.part(id as usize * BUF);
        let at = self.rx.sq.part(self.rx.slot() * 16);
        at.set(4, id as u32);
        at.set(8, buf.lo());
        at.set(12, buf.hi());
        self.hw.fence();
        at.set(0, BUF as u32 | (FIRST_LAST_COMP_REQ | self.rx.sq_phase as u32) << 24);
        self.rx.advance();
    }

    fn ring_rx(&mut self) {
        self.hw.fence();
        self.hw.write(self.rx.doorbell, self.rx.tail as u32);
    }

    /// Take a frame that arrived. 0 if there is none.
    pub fn recv(&mut self, out: &mut [u8]) -> usize {
        self.look_after();
        if !self.working { return 0; }
        let mut len = 0;
        while len == 0 {
            let at = self.rx.cq.part(self.rx.head as usize % self.rx.depth * 16);
            let status: u32 = at.get(0);
            if (status & PHASE != 0) != self.rx.cq_phase { break; }
            self.hw.fence();
            let (size, id, offset) = (at.get::<u16>(4) as usize, at.get::<u16>(6), at.get::<u8>(14) as usize);
            self.rx.advance_head();
            if self.rx.head_doorbell != 0 { self.hw.write(self.rx.head_doorbell, self.rx.head as u32); }
            if id as usize >= self.rx.depth { continue; }
            // A frame in several buffers is larger than any that we take.
            let last = status & LAST != 0;
            if last && !self.skipping && offset + size <= BUF && size <= out.len() {
                unsafe { core::ptr::copy_nonoverlapping(self.rx.bufs.part(id as usize * BUF + offset).at, out.as_mut_ptr(), size); }
                len = size;
            }
            self.skipping = !last;
            self.offer(id);
            self.ring_rx();
        }
        len
    }
}
