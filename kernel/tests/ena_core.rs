//! Runs the driver for EC2's network card against a card made of software, which is as
//! strict as the specification allows. `make test-ena`.

#[path = "../src/kernel/drivers/net/ena_core.rs"]
mod ena_core;

use ena_core::{Dma, Ena, Hw, Place};
use std::alloc::{alloc_zeroed, Layout};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

#[derive(Clone, Copy)]
struct Kind { by_dma: bool, llq: bool, refuse_llq: bool, no_meta_cache: bool, ext: bool, rx_offset: u8, depth: u32 }
const NEW: Kind = Kind { by_dma: true, llq: true, refuse_llq: false, no_meta_cache: true, ext: true, rx_offset: 14, depth: 1024 };
const OLD: Kind = Kind { by_dma: false, llq: false, refuse_llq: false, no_meta_cache: false, ext: false, rx_offset: 0, depth: 1024 };

#[derive(Clone, Copy, Default)]
struct Queue { base: u64, depth: u32, at: u32, cq: u64, cq_at: u32, llq: bool }

struct Card {
    kind: Kind,
    regs: [u32; 32],
    resetting: bool,
    memory: Vec<u64>,
    admin: u32,
    tx: Queue, rx: Queue, rx_tail: u32,
    /// Depth of the completion queue made last.
    cq: Option<(u64, u32, u32)>,
    host_info: bool, meta: bool,
    sent: Vec<Vec<u8>>,
    waiting: VecDeque<Vec<u8>>,
    stuck: bool,
    resets: u32,
    time: u64,
    /// What the driver wrote, for `ENA_DUMP`.
    dump: Vec<(char, Vec<u8>)>,
}

fn peek<T: Copy>(at: u64) -> T { unsafe { (at as *const T).read_volatile() } }
fn poke<T: Copy>(at: u64, v: T) { unsafe { (at as *mut T).write_volatile(v) } }
fn bytes(at: u64, n: usize) -> Vec<u8> { (0..n).map(|i| peek(at + i as u64)).collect() }

const TX_BELL: usize = 0x1000;
const RX_BELL: usize = 0x1008;
const LLQ_AT: usize = 4096;

impl Card {
    fn value(&self, reg: usize) -> u32 {
        match reg {
            0x08 => 1 | 5 << 1 | 48 << 8,
            0x58 => 1 | (self.resetting as u32) << 3,
            _ => panic!("read of register {reg:#x}"),
        }
    }

    fn write(&mut self, reg: usize, v: u32) {
        match reg {
            TX_BELL => return self.transmit(v as u16),
            RX_BELL => { self.rx_tail = v; return self.deliver(); }
            0x54 if v & 1 != 0 => {
                self.resetting = true;
                self.resets += 1;
                self.stuck = false;
                (self.admin, self.tx, self.rx, self.rx_tail, self.cq) = (0, Queue::default(), Queue::default(), 0, None);
                self.regs = [0; 32]; // also where to answer reads
                return;
            }
            0x54 => self.resetting = false,
            0x5C => {
                assert!(self.kind.by_dma);
                let to = self.regs[0x60 / 4] as u64 | (self.regs[0x64 / 4] as u64) << 32;
                assert_ne!(to, 0, "no address to answer to");
                let reg = v >> 16;
                poke(to + 4, self.value(reg as usize));
                poke(to + 2, reg as u16);
                poke(to, v as u16);
            }
            _ => {}
        }
        self.regs[reg / 4] = v;
        if reg == 0x2C { self.command(v); }
    }

    fn command(&mut self, tail: u32) {
        assert!(!self.resetting);
        assert_eq!((self.regs[0x18 / 4], self.regs[0x28 / 4]), (32 | 64 << 16, 32 | 64 << 16));
        assert_ne!(self.regs[0x34 / 4], 0);
        while self.admin != tail {
            let (slot, phase) = (self.admin % 32, (self.admin / 32 + 1) & 1);
            let at = |reg: usize| self.regs[reg / 4] as u64 | (self.regs[reg / 4 + 1] as u64) << 32;
            let (from, to) = (at(0x10) + slot as u64 * 64, at(0x20) + slot as u64 * 64);
            self.dump.push(('A', bytes(from, 64)));
            let w: [u32; 16] = peek(from);
            assert_eq!(w[0] >> 24, phase, "phase of a command");
            let result = self.execute(w);
            for (i, v) in result.unwrap_or_default().into_iter().enumerate() { poke(to + 8 + i as u64 * 4, v); }
            self.admin += 1;
            poke(to + 4, self.admin << 16);
            poke(to, (w[0] & 0xFFF) | (result.is_none() as u32 * 3) << 16 | phase << 24);
        }
    }

    fn execute(&mut self, w: [u32; 16]) -> Option<[u32; 14]> {
        let mut r = [0u32; 14];
        let feature = w[4] >> 8 & 0xFF;
        match (w[0] >> 16 & 0xFF, feature) {
            (8, 1) => {
                r[2] = 1 << 1 | 1 << 28 | (self.kind.llq as u32) << 4 | 1 << if self.kind.ext { 7 } else { 2 };
                (r[4], r[5], r[8]) = (48, 48, 9216);
                (r[6], r[7]) = (0x3322_1102, 0x5544);
            }
            (8, 2) if !self.kind.ext => r[..8].copy_from_slice(&[8, self.kind.depth, 8, self.kind.depth, 0, 0, 96, 17]),
            (8, 7) if self.kind.ext => {
                assert_eq!(w[4] >> 16 & 0xFF, 1, "version");
                let d = self.kind.depth;
                r[..10].copy_from_slice(&[1, 8, 8, 8, 8, d, d, d, d, 96]);
            }
            (8, 4) if self.kind.llq => r[..8].copy_from_slice(&[8, 512, 1, 1 | 4, 2 | 4, 2, 0, self.kind.no_meta_cache as u32 | 2 | 512 << 16]),
            (9, 4) => {
                if self.kind.refuse_llq { return None; }
                assert_eq!(w[7..13], [1 << 16, 1 << 16, 2 << 16, 2 << 16, 0, 3]);
                self.meta = self.kind.no_meta_cache;
            }
            (9, 28) => {
                let page = w[5] as u64 | (w[6] as u64) << 32;
                assert_eq!((page % 4096, peek::<u32>(page), peek::<u16>(page + 184)), (0, 1, 0x200));
                self.dump.push(('H', bytes(page, 196)));
                self.host_info = true;
            }
            (3, _) => {
                let (words, depth, base) = (w[1] >> 8 & 0x1F, w[1] >> 16, w[3] as u64 | (w[4] as u64) << 32);
                assert!(base != 0 && base % 4096 == 0 && depth.is_power_of_two() && depth <= self.kind.depth);
                assert_eq!((w[1] & 0xFF, w[2]), (0, !0), "no interrupts");
                assert!(self.cq.replace((base, depth, words)).is_none());
                (r[0], r[2]) = (if words == 2 { 5 } else { 6 } | depth << 16, 0);
            }
            (1, _) => {
                let (direction, policy, depth, base) = (w[1] >> 5 & 7, w[1] >> 16 & 0xFF, w[2] >> 16, w[3] as u64 | (w[4] as u64) << 32);
                let (cq, cq_depth, words) = self.cq.take().expect("completions first");
                assert_eq!((w[1] >> 24, cq_depth), (1, depth));
                let q = Queue { base, depth, cq, llq: policy == 3, ..Default::default() };
                if direction == 1 {
                    assert_eq!((words, w[2] & 0xFFFF), (2, 5));
                    assert!(policy == 1 || policy == 3 && self.kind.llq && !self.kind.refuse_llq && depth <= 512);
                    self.tx = q;
                    (r[1], r[2]) = (TX_BELL as u32, LLQ_AT as u32);
                } else {
                    assert_eq!((direction, policy, words, w[2] & 0xFFFF), (2, 1, 4, 6));
                    self.rx = q;
                    r[1] = RX_BELL as u32;
                }
                assert!(q.llq || base != 0 && base % 4096 == 0);
            }
            _ => return None,
        }
        Some(r)
    }

    fn transmit(&mut self, tail: u16) {
        assert!(self.tx.depth != 0);
        while self.tx.at as u16 != tail && !self.stuck {
            let q = self.tx;
            let (slot, phase) = (q.at % q.depth, (q.at / q.depth + 1) & 1);
            let entry: Vec<u8> = if q.llq {
                let at = LLQ_AT / 8 + slot as usize * 16;
                self.memory[at..at + 16].iter().flat_map(|v| v.to_le_bytes()).collect()
            } else { bytes(q.base + slot as u64 * 16, 16) };
            self.dump.push((if q.llq { 'L' } else { 'T' }, entry.clone()));
            let words = |n: usize| -> [u32; 4] { std::array::from_fn(|i| u32::from_le_bytes(entry[n * 16 + i * 4..][..4].try_into().unwrap())) };
            let mut d = words(0);
            assert_eq!(d[0] >> 24 & 1, phase, "phase of a descriptor");
            assert_ne!(d[0] & 1 << 26, 0, "the first one says so");
            if q.llq && self.meta {
                assert_eq!(d, [1 << 23 | 1 << 14 | 1 << 20 | 1 << 21 | phase << 24 | 1 << 26, 0, 0, 0]);
                d = words(1);
                assert_eq!((d[0] >> 24 & 1, d[0] >> 26 & 1), (phase, 0));
            }
            assert_eq!(d[0] >> 27 & 3, 3, "last, with completion");
            assert_eq!(d[0] & (1 << 22 | 1 << 23 | 1 << 25 | 7 << 29), 0);
            let (len, id, header) = (d[0] as usize & 0xFFFF, d[1] >> 22 | (d[0] >> 16 & 63) << 10, d[3] as usize >> 24);
            assert!(header <= 96);
            let mut frame = if q.llq { entry[32..32 + header].to_vec() } else { vec![] };
            if len > 0 { frame.extend(bytes(d[2] as u64 | (d[3] as u64 & 0xFFFF) << 32, len)); }
            self.sent.push(frame);
            self.tx.at += 1;
            let (slot, phase) = (self.tx.cq_at % q.depth, (self.tx.cq_at / q.depth + 1) & 1);
            poke(q.cq + slot as u64 * 8 + 4, (self.tx.at as u32) << 16);
            poke(q.cq + slot as u64 * 8, id | phase << 24);
            self.tx.cq_at += 1;
        }
    }

    /// Write what waits into the buffers that we have.
    fn deliver(&mut self) {
        while let Some(frame) = self.waiting.front() {
            let (q, offset) = (self.rx, self.kind.rx_offset as usize);
            let room = 2048 - offset;
            let pieces = frame.len().div_ceil(room);
            if ((self.rx_tail as u16).wrapping_sub(q.at as u16) as usize) < pieces { return; }
            let frame = self.waiting.pop_front().unwrap();
            for (i, piece) in frame.chunks(room).enumerate() {
                let q = self.rx;
                let at = q.base + (q.at % q.depth) as u64 * 16;
                self.dump.push(('R', bytes(at, 16)));
                let d: [u32; 4] = peek(at);
                assert_eq!((d[0] & 0xFFFF, d[0] >> 24), (2048, 1 << 2 | 1 << 3 | 1 << 4 | (q.at / q.depth + 1) & 1));
                let to = d[2] as u64 | (d[3] as u64) << 32;
                for (j, b) in piece.iter().enumerate() { poke(to + (offset + j) as u64, *b); }
                let done = q.cq + (q.cq_at % q.depth) as u64 * 16;
                poke(done + 4, piece.len() as u32 | (d[1] & 0xFFFF) << 16);
                poke(done + 12, (offset as u32) << 16);
                poke(done, ((q.cq_at / q.depth + 1) & 1) << 24 | ((i == 0) as u32) << 26 | ((i + 1 == pieces) as u32) << 27);
                self.rx.at += 1;
                self.rx.cq_at += 1;
            }
        }
    }
}

#[derive(Clone)]
struct Shared(Rc<RefCell<Card>>);

impl Hw for Shared {
    fn read(&mut self, reg: usize) -> u32 { let c = self.0.borrow(); assert!(!c.kind.by_dma, "this card reads as zero"); c.value(reg) }
    fn write(&mut self, reg: usize, v: u32) { self.0.borrow_mut().write(reg, v) }
    fn reads_by_dma(&self) -> bool { self.0.borrow().kind.by_dma }
    fn card_memory(&self) -> usize { self.0.borrow().memory.len() * 8 }
    fn write_card_memory(&mut self, off: usize, v: u64) { self.0.borrow_mut().memory[off / 8] = v; }
    fn alloc(&mut self, len: usize) -> Option<Dma> {
        let at = unsafe { alloc_zeroed(Layout::from_size_align(len, 4096).unwrap()) };
        Some(Dma { at, bus: at as u64 })
    }
    fn fence(&self) {}
    fn pause(&mut self) {}
    fn now(&self) -> u64 { self.0.borrow().time }
}

fn start(kind: Kind) -> (Ena<Shared>, Rc<RefCell<Card>>) {
    let card = Rc::new(RefCell::new(Card {
        kind, regs: [0; 32], resetting: false, memory: vec![0; if kind.llq { 1 << 14 } else { 0 }], admin: 0, tx: Queue::default(), rx: Queue::default(),
        rx_tail: 0, cq: None, host_info: false, meta: false, sent: vec![], waiting: VecDeque::new(), stuck: false, resets: 0, time: 0, dump: vec![],
    }));
    let ena = Ena::new(Shared(card.clone())).unwrap();
    (ena, card)
}

fn frame(n: usize, len: usize) -> Vec<u8> { (0..len).map(|i| (n * 31 + i * 7 + i / 256) as u8).collect() }

/// Frames of all sizes, enough for each queue to wrap around several times.
fn exchange(ena: &mut Ena<Shared>, card: &Rc<RefCell<Card>>) {
    let mut buf = [0u8; 1514];
    for n in 0..5000 {
        let len = [14, 60, 95, 96, 97, 300, 1514][n % 7];
        assert!(ena.send(&frame(n, len)), "frame {n}");
        assert_eq!(card.borrow_mut().sent.pop().unwrap(), frame(n, len));
        // Now and then many at once.
        if n % 100 == 0 {
            for k in 0..900 { card.borrow_mut().waiting.push_back(frame(n + k, 60 + k)); }
            card.borrow_mut().deliver();
            for k in 0..900 { assert_eq!(ena.recv(&mut buf), 60 + k); assert_eq!(buf[..60 + k], frame(n + k, 60 + k)); }
        }
        assert_eq!(ena.recv(&mut buf), 0);
    }
}

fn check(kind: Kind) -> (Ena<Shared>, Rc<RefCell<Card>>) {
    let (mut ena, card) = start(kind);
    assert_eq!(ena.mac, [0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    assert!(card.borrow().host_info);
    exchange(&mut ena, &card);
    (ena, card)
}

#[test]
fn new_card() { assert_eq!(check(NEW).0.place, Place::Card { at: LLQ_AT, meta: true }); }
#[test]
fn queue_in_card_without_meta() { assert_eq!(check(Kind { no_meta_cache: false, ..NEW }).0.place, Place::Card { at: LLQ_AT, meta: false }); }
#[test]
fn old_card() { assert_eq!(check(OLD).0.place, Place::Memory); }
#[test]
fn falls_back_to_memory() { assert_eq!(check(Kind { refuse_llq: true, ..NEW }).0.place, Place::Memory); }
#[test]
fn shallow_queues() { check(Kind { depth: 1000, ..NEW }); check(Kind { depth: 128, ..OLD }); }

#[test]
fn too_large_frames_are_dropped() {
    let (mut ena, card) = start(NEW);
    let mut buf = [0u8; 1514];
    for n in 0..1000 {
        for len in [9000, 1800, 60] { card.borrow_mut().waiting.push_back(frame(n, len)); }
        card.borrow_mut().deliver();
        assert_eq!(ena.recv(&mut buf), 60);
        assert_eq!(ena.recv(&mut buf), 0);
    }
}

#[test]
fn stuck_card_is_started_again() {
    let (mut ena, card) = start(NEW);
    exchange(&mut ena, &card);
    card.borrow_mut().stuck = true;
    let sent = (0..1000).filter(|&n| ena.send(&frame(n, 100))).count();
    assert_eq!(sent, 255, "all places but one");
    card.borrow_mut().time += 6000;
    assert_eq!(ena.recv(&mut [0; 1514]), 0);
    assert_eq!((ena.resets, card.borrow().resets), (1, 2));
    exchange(&mut ena, &card);
}

/// With ENA_DUMP=file, what the driver wrote goes there, to be read with another
/// program's idea of the layouts.
#[test]
fn dump() {
    let Ok(path) = std::env::var("ENA_DUMP") else { return };
    let mut text = String::new();
    for kind in [NEW, OLD] {
        let (mut ena, card) = start(kind);
        for n in 0..300 { ena.send(&frame(n, 100)); }
        card.borrow_mut().waiting.push_back(frame(1, 100));
        card.borrow_mut().deliver();
        for (what, b) in &card.borrow().dump {
            text += &format!("{what} {}\n", b.iter().map(|b| format!("{b:02x}")).collect::<String>());
        }
    }
    std::fs::write(path, text).unwrap();
}
