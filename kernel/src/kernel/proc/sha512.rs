//! SHA-512, and the way passwords are kept that is made of it: `$6$salt$hash`, as in
//! `crypt` of Linux systems. It is slow on purpose, so that guessing is, too.

extern crate alloc;
use alloc::{format, string::String, vec::Vec};

const K: [u64; 80] = constants();

/// The first 64 bits of the fractional parts of the cube roots of the first 80 primes.
const fn constants() -> [u64; 80] {
    let (mut k, mut n, mut p) = ([0; 80], 0, 2u64);
    while n < 80 {
        let mut prime = true;
        let mut d = 2;
        while d * d <= p { if p % d == 0 { prime = false; } d += 1; }
        if prime { k[n] = root(p, 3); n += 1; }
        p += 1;
    }
    k
}

/// The fraction of the square or cube root of `p`: the largest r with (r / 2^64)^power <= p.
const fn root(p: u64, power: u32) -> u64 {
    let mut r = 0u128; // at most 9 * 2^64
    let mut bit = 1u128 << 68;
    while bit > 0 {
        let t = r | bit;
        if at_most(t, p, power) { r = t; }
        bit >>= 1;
    }
    r as u64
}

const fn at_most(r: u128, p: u64, power: u32) -> bool {
    // In pieces of 32 bits, as r^3 has over 200.
    let mut product = [0u64; 8];
    product[0] = 1;
    let r = [r as u32 as u64, (r >> 32) as u32 as u64, (r >> 64) as u32 as u64];
    let mut n = 0;
    while n < power {
        let mut next = [0u64; 8];
        let mut i = 0;
        while i < 3 {
            let mut carry = 0;
            let mut j = 0;
            while i + j < 8 {
                let sum = next[i + j] + product[j] * r[i] + carry;
                next[i + j] = sum & 0xFFFF_FFFF;
                carry = sum >> 32;
                j += 1;
            }
            i += 1;
        }
        product = next;
        n += 1;
    }
    // Is it at most p * 2^(64 * power)?
    let whole = power as usize * 2;
    let high = product[whole] | product[whole + 1] << 32;
    high < p
}

pub struct Sha512 { state: [u64; 8], block: [u8; 128], len: usize }

impl Sha512 {
    pub const fn new() -> Self {
        const START: [u64; 8] = [root(2, 2), root(3, 2), root(5, 2), root(7, 2), root(11, 2), root(13, 2), root(17, 2), root(19, 2)];
        Self { state: START, block: [0; 128], len: 0 }
    }

    pub fn add(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let at = self.len % 128;
            let n = data.len().min(128 - at);
            self.block[at..at + n].copy_from_slice(&data[..n]);
            self.len += n;
            data = &data[n..];
            if self.len % 128 == 0 { self.mix(); }
        }
    }

    fn mix(&mut self) {
        let mut w = [0u64; 80];
        for (w, b) in w.iter_mut().zip(self.block.chunks_exact(8)) { *w = u64::from_be_bytes(b.try_into().unwrap()); }
        for i in 16..80 {
            let (a, b) = (w[i - 15], w[i - 2]);
            let s0 = a.rotate_right(1) ^ a.rotate_right(8) ^ a >> 7;
            let s1 = b.rotate_right(19) ^ b.rotate_right(61) ^ b >> 6;
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..80 {
            let s1 = e.rotate_right(14) ^ e.rotate_right(18) ^ e.rotate_right(41);
            let t1 = h.wrapping_add(s1).wrapping_add(e & f ^ !e & g).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(28) ^ a.rotate_right(34) ^ a.rotate_right(39);
            let t2 = s0.wrapping_add(a & b ^ a & c ^ b & c);
            (h, g, f, e, d, c, b, a) = (g, f, e, d.wrapping_add(t1), c, b, a, t1.wrapping_add(t2));
        }
        for (s, v) in self.state.iter_mut().zip([a, b, c, d, e, f, g, h]) { *s = s.wrapping_add(v); }
    }

    pub fn finish(mut self) -> [u8; 64] {
        let bits = self.len as u128 * 8;
        self.add(&[0x80]);
        while self.len % 128 != 112 { self.add(&[0]); }
        self.add(&bits.to_be_bytes());
        let mut out = [0; 64];
        for (o, s) in out.chunks_exact_mut(8).zip(self.state) { o.copy_from_slice(&s.to_be_bytes()); }
        out
    }
}

fn hash(parts: &[&[u8]]) -> [u8; 64] {
    let mut h = Sha512::new();
    for p in parts { h.add(p); }
    h.finish()
}

pub const LETTERS: &[u8; 64] = b"./0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// What is kept for `password`, with the salt of `like`: `$6$salt$` or a kept one, maybe
/// with `rounds=N$` before the salt. None if it was made in another way.
/// The steps are those of https://www.akkadia.org/drepper/SHA-crypt.txt
pub fn crypt(password: &[u8], like: &str) -> Option<String> {
    let mut rest = like.strip_prefix("$6$")?;
    let mut rounds = None;
    if let Some(r) = rest.strip_prefix("rounds=") {
        let (n, after) = r.split_once('$')?;
        rounds = Some(n.parse::<u32>().ok()?.clamp(1000, 1_000_000));
        rest = after;
    }
    let salt = rest.split('$').next()?;
    let salt = salt.get(..salt.len().min(16))?;
    let (s, len) = (salt.as_bytes(), password.len());

    let b = hash(&[password, s, password]);
    let mut a = Sha512::new();
    a.add(password);
    a.add(s);
    let cycle = |h: &[u8; 64], len: usize| -> Vec<u8> { h.iter().copied().cycle().take(len).collect() };
    a.add(&cycle(&b, len));
    let mut n = len;
    while n > 0 {
        a.add(if n & 1 != 0 { &b } else { password });
        n >>= 1;
    }
    let mut last = a.finish();

    let mut h = Sha512::new();
    for _ in 0..len { h.add(password); }
    let p = cycle(&h.finish(), len);
    let mut h = Sha512::new();
    for _ in 0..16 + last[0] as usize { h.add(s); }
    let s = cycle(&h.finish(), s.len());

    for i in 0..rounds.unwrap_or(5000) {
        let mut h = Sha512::new();
        h.add(if i & 1 != 0 { &p } else { &last });
        if i % 3 != 0 { h.add(&s); }
        if i % 7 != 0 { h.add(&p); }
        h.add(if i & 1 != 0 { &last } else { &p });
        last = h.finish();
    }

    let mut out = match rounds { Some(n) => format!("$6$rounds={n}${salt}$"), None => format!("$6${salt}$") };
    let mut put = |a: u8, b: u8, c: u8, letters: u32| {
        let word = (a as u32) << 16 | (b as u32) << 8 | c as u32;
        for i in 0..letters { out.push(LETTERS[(word >> (6 * i) & 63) as usize] as char); }
    };
    let (mut x, mut y, mut z) = (0, 21, 42);
    for _ in 0..21 {
        put(last[x], last[y], last[z], 4);
        (x, y, z) = (y + 1, z + 1, x + 1);
    }
    put(0, 0, last[63], 2);
    Some(out)
}
