//! Package lists in Alpine's text format, and working out what an
//! installation needs. A list is a record per package, with an empty line
//! after each; a line is a letter, a colon and the value.

use alloc::borrow::ToOwned;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::cmp::Ordering;

use crate::version;

#[derive(Clone, Copy, Default)]
pub struct Package<'a> {
    pub name: &'a str,
    pub version: &'a str,
    pub description: &'a str,
    pub url: &'a str,
    pub license: &'a str,
    /// SHA-1 of the package's control part, as `Q1` and base64.
    pub checksum: &'a str,
    pub download_size: u64,
    pub installed_size: u64,
    pub depends: &'a str,
    pub provides: &'a str,
    pub replaces: &'a str,
    pub priority: u64,
    /// Where it can be downloaded; empty for an installed package.
    pub repository: &'a str,
    /// The whole record. That of an installed package also lists its files.
    pub record: &'a str,
}

pub fn parse<'a>(text: &'a str, repository: &'a str, out: &mut Vec<Package<'a>>) {
    for record in text.split("\n\n") {
        let record = record.trim_matches('\n');
        let mut p = Package { repository, record, ..Default::default() };
        for line in record.lines() {
            let Some((key, value)) = line.split_once(':') else { continue };
            match key {
                "P" => p.name = value,
                "V" => p.version = value,
                "T" => p.description = value,
                "U" => p.url = value,
                "L" => p.license = value,
                "C" => p.checksum = value,
                "S" => p.download_size = value.parse().unwrap_or(0),
                "I" => p.installed_size = value.parse().unwrap_or(0),
                "D" => p.depends = value,
                "p" => p.provides = value,
                "r" => p.replaces = value,
                "k" => p.priority = value.parse().unwrap_or(0),
                "F" => break, // files follow
                _ => {}
            }
        }
        if !p.name.is_empty() && !p.version.is_empty() { out.push(p); }
    }
}

/// `name`, `name=1.2`, `name>=1.2`, `name~1.2`, or `!name` for a package that
/// must not be there.
#[derive(Clone, Copy)]
pub struct Need<'a> {
    pub text: &'a str,
    pub name: &'a str,
    pub not: bool,
    op: &'a str,
    version: &'a str,
}

impl<'a> Need<'a> {
    pub fn parse(text: &'a str) -> Self {
        let bare = text.strip_prefix('!').unwrap_or(text);
        let is_op = |c: char| "<>=~".contains(c);
        let at = bare.find(is_op).unwrap_or(bare.len());
        let rest = &bare[at..];
        let version = rest.trim_start_matches(is_op);
        Need { text, name: &bare[..at], not: bare.len() != text.len(), op: &rest[..rest.len() - version.len()], version }
    }

    /// Would `version` do? It is empty for something without a version.
    fn accepts(&self, version: &str) -> bool {
        if self.op.is_empty() { return true; }
        if version.is_empty() { return false; }
        if self.op.contains('~') { return version::in_series(version, self.version); }
        match version::compare(version, self.version) {
            Ordering::Less => self.op.contains('<'),
            Ordering::Equal => self.op.contains('='),
            Ordering::Greater => self.op.contains('>'),
        }
    }
}

impl<'a> Package<'a> {
    pub fn needs(&self) -> impl Iterator<Item = Need<'a>> + use<'a> {
        self.depends.split_ascii_whitespace().map(Need::parse)
    }

    /// Everything others can ask for that this package is: name and version.
    fn offers(&self) -> impl Iterator<Item = (&'a str, &'a str)> + use<'a> {
        core::iter::once((self.name, self.version))
            .chain(self.provides.split_ascii_whitespace().map(|p| p.split_once('=').unwrap_or((p, ""))))
    }
}

/// Packages by what they offer.
struct Offers<'a>(BTreeMap<&'a str, Vec<(&'a str, usize)>>);

impl<'a> Offers<'a> {
    fn new() -> Self { Self(BTreeMap::new()) }

    fn add(&mut self, id: usize, p: &Package<'a>) {
        for (name, version) in p.offers() { self.0.entry(name).or_default().push((version, id)); }
    }

    fn remove(&mut self, id: usize, p: &Package<'a>) {
        for (name, _) in p.offers() {
            if let Some(list) = self.0.get_mut(name) { list.retain(|(_, i)| *i != id); }
        }
    }

    fn matching<'b>(&'b self, need: &'b Need) -> impl Iterator<Item = usize> + 'b {
        self.0.get(need.name).into_iter().flatten().filter(|(v, _)| need.accepts(v)).map(|(_, id)| *id)
    }
}

/// A set of packages, by name, that is to be on the disk; and its changes.
pub struct Solver<'a, 'b> {
    all: &'b [Package<'a>],
    available: Offers<'a>,
    chosen: BTreeMap<&'a str, usize>,
    offered: Offers<'a>,
}

impl<'a, 'b> Solver<'a, 'b> {
    /// `all` has the available packages and the installed ones, which have no repository.
    pub fn new(all: &'b [Package<'a>]) -> Self {
        let mut s = Self { all, available: Offers::new(), chosen: BTreeMap::new(), offered: Offers::new() };
        for (id, p) in all.iter().enumerate() {
            if p.repository.is_empty() { s.choose(id) } else { s.available.add(id, p) }
        }
        s
    }

    fn choose(&mut self, id: usize) {
        let p = &self.all[id];
        if let Some(old) = self.chosen.insert(p.name, id) { self.offered.remove(old, &self.all[old]); }
        self.offered.add(id, p);
    }

    /// The available package that fits `need` best.
    pub fn best(&self, need: &Need) -> Option<usize> {
        let mut best: Option<usize> = None;
        for id in self.available.matching(need) {
            let rank = |id: usize| {
                let p = &self.all[id];
                (p.name == need.name, self.chosen.contains_key(p.name), p.priority)
            };
            let better = best.is_none_or(|b| {
                rank(id).cmp(&rank(b)).then_with(|| {
                    let (x, y) = (&self.all[id], &self.all[b]);
                    if x.name == y.name { version::compare(x.version, y.version) } else { y.name.cmp(x.name) }
                }) == Ordering::Greater
            });
            if better { best = Some(id); }
        }
        best
    }

    /// Take the newest version of everything that is installed.
    pub fn upgrade(&mut self) {
        let names: Vec<&str> = self.chosen.keys().copied().collect();
        for name in names { self.renew(name); }
    }

    /// Take the newest version of `name`, if there is a newer one.
    fn renew(&mut self, name: &'a str) -> bool {
        let Some(newest) = self.best(&Need::parse(name)).filter(|id| self.all[*id].name == name) else { return false };
        if version::compare(self.all[newest].version, self.all[self.chosen[name]].version) != Ordering::Greater { return false; }
        self.choose(newest);
        true
    }

    /// Add packages until `wanted` and everything the packages need is there.
    pub fn solve(&mut self, wanted: &[Need<'a>]) -> Result<(), String> {
        for _ in 0..100 {
            let mut changed = false;
            for need in wanted { changed |= self.satisfy(None, need)?; }
            let ids: Vec<usize> = self.chosen.values().copied().collect();
            for id in ids {
                let p = &self.all[id];
                for need in p.needs() {
                    if self.chosen.get(p.name) != Some(&id) { break; } // replaced meanwhile
                    changed |= self.satisfy(Some(id), &need)?;
                }
            }
            if !changed { return Ok(()); }
        }
        Err("these packages need versions of each other that do not fit together".to_owned())
    }

    fn satisfy(&mut self, by: Option<usize>, need: &Need<'a>) -> Result<bool, String> {
        let there = self.offered.matching(need).find(|id| !need.not || Some(*id) != by);
        if need.not {
            return match (there, by) {
                (Some(id), Some(by)) => Err(format!("{} and {} cannot be installed together", self.all[by].name, self.all[id].name)),
                _ => Ok(false),
            };
        }
        if there.is_some() { return Ok(false); }
        // An installed package may need the old version of something that is
        // about to be replaced; its own new version goes with that.
        if let Some(by) = by && self.all[by].repository.is_empty() && self.renew(self.all[by].name) { return Ok(true); }
        match (self.best(need), by) {
            (Some(id), _) => { self.choose(id); Ok(true) }
            (None, Some(by)) => Err(format!("{} needs {}, which no repository has", self.all[by].name, need.text)),
            (None, None) => Err(format!("there is no package {} (try: pkg search {})", need.text, need.name)),
        }
    }

    /// What has to be installed, with the version it replaces.
    pub fn changes(&self) -> Vec<(&'b Package<'a>, Option<&'b Package<'a>>)> {
        self.chosen.values().map(|id| &self.all[*id]).filter(|p| !p.repository.is_empty())
            .map(|p| (p, self.all.iter().find(|o| o.repository.is_empty() && o.name == p.name)))
            .collect()
    }
}

/// Of the packages `installed`, those that nothing in `wanted` needs.
pub fn unneeded<'a, 'b>(installed: &'b [Package<'a>], wanted: &[&str]) -> Vec<&'b Package<'a>> {
    let mut offers = Offers::new();
    for (id, p) in installed.iter().enumerate() { offers.add(id, p); }
    let mut needed = alloc::vec![false; installed.len()];
    let mut queue: Vec<usize> = wanted.iter().flat_map(|w| offers.matching(&Need::parse(w)).collect::<Vec<_>>()).collect();
    while let Some(id) = queue.pop() {
        if core::mem::replace(&mut needed[id], true) { continue; }
        for need in installed[id].needs().filter(|n| !n.not) { queue.extend(offers.matching(&need)); }
    }
    installed.iter().zip(needed).filter(|(_, n)| !n).map(|(p, _)| p).collect()
}
