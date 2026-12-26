//! Package versions, ordered the way Alpine orders them:
//! `1.2.3b_rc1_p2~hash-r4`.

use core::cmp::Ordering;

/// One step of a version. The order of the variants is the order of versions
/// that are equal up to here: `1.2_rc1` < `1.2` < `1.2-r1` < `1.2_p1` < `1.2a` < `1.2.1`.
#[derive(PartialEq, Eq, PartialOrd, Ord, Clone, Copy, Debug)]
enum Part<'a> {
    /// `_alpha`, `_beta`, `_pre`, `_rc`: before the version itself.
    Early(u8, u64),
    End,
    Revision(u64),
    /// `_cvs`, `_svn`, `_git`, `_hg`, `_p`: after it.
    Late(u8, u64),
    Letter(u8),
    Number(u64),
    /// A number behind a dot that starts with 0 compares like a decimal fraction.
    Fraction(&'a str),
}

struct Parts<'a> { rest: &'a str, first: bool }

fn number(s: &str) -> (u64, &str) {
    let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let n = s[..end].bytes().fold(0u64, |n, d| n.saturating_mul(10).saturating_add((d - b'0') as u64));
    (n, &s[end..])
}

impl<'a> Parts<'a> {
    fn next(&mut self) -> Part<'a> {
        const EARLY: [&str; 4] = ["alpha", "beta", "pre", "rc"];
        const LATE: [&str; 5] = ["cvs", "svn", "git", "hg", "p"];
        let s = self.rest;
        let Some(c) = s.bytes().next() else { return Part::End };
        let tail = s.get(1..).unwrap_or("");
        let first = core::mem::replace(&mut self.first, false);
        match c {
            b'0'..=b'9' if first => {
                let (n, rest) = number(s);
                self.rest = rest;
                Part::Number(n)
            }
            b'.' => {
                let (n, rest) = number(tail);
                let digits = &tail[..tail.len() - rest.len()];
                self.rest = rest;
                if digits.len() > 1 && digits.starts_with('0') { Part::Fraction(digits) } else { Part::Number(n) }
            }
            b'a'..=b'z' => { self.rest = tail; Part::Letter(c) }
            b'_' => {
                let end = tail.find(|c: char| !c.is_ascii_lowercase()).unwrap_or(tail.len());
                let (n, rest) = number(&tail[end..]);
                self.rest = rest;
                let at = |list: &[&str]| list.iter().position(|x| *x == &tail[..end]).map(|i| i as u8);
                match (at(&EARLY), at(&LATE)) {
                    (Some(i), _) => Part::Early(i, n),
                    (_, Some(i)) => Part::Late(i, n),
                    _ => { self.rest = ""; Part::End }
                }
            }
            b'~' => { // a commit; it says nothing about the order
                self.rest = &s[s.find('-').unwrap_or(s.len())..];
                self.next()
            }
            b'-' if tail.starts_with('r') => {
                let (n, rest) = number(&tail[1..]);
                self.rest = rest;
                Part::Revision(n)
            }
            _ => { self.rest = ""; Part::End }
        }
    }
}

fn order(a: Part, b: Part) -> Ordering {
    match (a, b) {
        (Part::Fraction(_), Part::Number(_)) => Ordering::Less,
        (Part::Number(_), Part::Fraction(_)) => Ordering::Greater,
        _ => a.cmp(&b),
    }
}

pub fn compare(a: &str, b: &str) -> Ordering {
    let mut a = Parts { rest: a, first: true };
    let mut b = Parts { rest: b, first: true };
    loop {
        let (x, y) = (a.next(), b.next());
        match order(x, y) {
            Ordering::Equal if x == Part::End => return Ordering::Equal,
            Ordering::Equal => {}
            different => return different,
        }
    }
}

/// `~`: is `version` one of the `wanted` series? `1.2` has `1.2.3` and `1.2-r1`, not `1.20`.
pub fn in_series(version: &str, wanted: &str) -> bool {
    version.strip_prefix(wanted).is_some_and(|rest| {
        !(rest.starts_with(|c: char| c.is_ascii_digit()) && wanted.ends_with(|c: char| c.is_ascii_digit()))
    })
}
