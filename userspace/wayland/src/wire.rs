//! The message format: an object, a size and an opcode, then the arguments in
//! 32-bit words. Descriptors travel beside it.

use alloc::string::String;
use alloc::vec::Vec;

/// A message ended before its arguments did, or held nonsense.
#[derive(Debug, PartialEq)]
pub struct Malformed;

/// The first message in `data`: object, opcode, and its whole length. `Ok(None)`
/// if it is not complete yet.
pub fn header(data: &[u8]) -> Result<Option<(u32, u16, usize)>, Malformed> {
    let Some(head) = data.first_chunk::<8>() else { return Ok(None) };
    let word = |i: usize| u32::from_ne_bytes([head[i], head[i + 1], head[i + 2], head[i + 3]]);
    let len = (word(4) >> 16) as usize;
    if len < 8 || len % 4 != 0 { return Err(Malformed); }
    Ok((data.len() >= len).then_some((word(0), word(4) as u16, len)))
}

/// Reads the arguments of a message.
pub struct Args<'a>(pub &'a [u8]);

impl<'a> Args<'a> {
    pub fn uint(&mut self) -> Result<u32, Malformed> {
        let (word, rest) = self.0.split_first_chunk::<4>().ok_or(Malformed)?;
        self.0 = rest;
        Ok(u32::from_ne_bytes(*word))
    }

    pub fn int(&mut self) -> Result<i32, Malformed> { Ok(self.uint()? as i32) }

    /// `None` is the null string.
    pub fn string(&mut self) -> Result<Option<String>, Malformed> {
        let len = self.uint()? as usize;
        if len == 0 { return Ok(None); }
        let padded = len.checked_next_multiple_of(4).filter(|&n| n <= self.0.len()).ok_or(Malformed)?;
        let (text, rest) = self.0.split_at(padded);
        self.0 = rest;
        if text[len - 1] != 0 { return Err(Malformed); }
        Ok(Some(String::from_utf8_lossy(&text[..len - 1]).into_owned()))
    }
}

/// Builds a message at the end of a buffer.
pub struct Event<'a> { out: &'a mut Vec<u8>, start: usize, opcode: u16 }

impl<'a> Event<'a> {
    pub fn new(out: &'a mut Vec<u8>, object: u32, opcode: u16) -> Self {
        let start = out.len();
        out.extend_from_slice(&object.to_ne_bytes());
        out.extend_from_slice(&[0; 4]);
        Self { out, start, opcode }
    }

    pub fn uint(self, v: u32) -> Self { self.out.extend_from_slice(&v.to_ne_bytes()); self }
    pub fn int(self, v: i32) -> Self { self.uint(v as u32) }
    /// A coordinate, sent in 1/256.
    pub fn fixed(self, v: i32) -> Self { self.int(v.saturating_mul(256)) }

    pub fn string(self, s: &str) -> Self {
        let this = self.uint(s.len() as u32 + 1);
        this.out.extend_from_slice(s.as_bytes());
        this.out.push(0);
        this.pad()
    }

    pub fn array(self, words: &[u32]) -> Self {
        words.iter().fold(self.uint(words.len() as u32 * 4), |e, &w| e.uint(w))
    }

    fn pad(self) -> Self {
        while (self.out.len() - self.start) % 4 != 0 { self.out.push(0); }
        self
    }
}

impl Drop for Event<'_> {
    fn drop(&mut self) {
        let word = ((self.out.len() - self.start) as u32) << 16 | self.opcode as u32;
        self.out[self.start + 4..self.start + 8].copy_from_slice(&word.to_ne_bytes());
    }
}
