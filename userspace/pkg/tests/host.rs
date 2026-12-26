//! Tests of the parts that need no OxideOS, run on the build machine:
//!   rustc --edition 2024 --test userspace/pkg/tests/host.rs -o /tmp/t && /tmp/t
#![allow(dead_code)]
extern crate alloc;

#[path = "../src/index.rs"]
mod index;
#[path = "../src/version.rs"]
mod version;

use index::{Need, Package, Solver, parse, unneeded};
use std::cmp::Ordering::*;

#[test]
fn versions() {
    let sorted = ["0.9", "1.0_alpha", "1.0_alpha2", "1.0_beta1", "1.0_pre1", "1.0_rc1", "1.0_rc1-r3", "1.0", "1.0-r0",
        "1.0-r1", "1.0-r10", "1.0_git20240101", "1.0_p1", "1.0_p2-r1", "1.0a", "1.0b", "1.0.05", "1.0.1", "1.0.2", "1.0.10",
        "1.1", "1.10", "2", "20240101"];
    for (i, a) in sorted.iter().enumerate() {
        for (j, b) in sorted.iter().enumerate() {
            assert_eq!(version::compare(a, b), i.cmp(&j), "{a} {b}");
        }
    }
    assert_eq!(version::compare("1.2~abc-r1", "1.2-r1"), Equal);
    assert!(version::in_series("3.12.4-r0", "3.12") && !version::in_series("3.120", "3.12") && version::in_series("3.12", "3.12"));
}

const AVAILABLE: &str = "\
P:app\nV:2.0-r0\nD:so:libone.so.1 helper>=1.5 !rival\n\n\
P:one\nV:1.4-r0\np:so:libone.so.1=1.0.3\nD:so:libc.so\n\n\
P:libc\nV:1.2-r3\np:so:libc.so=1\n\n\
P:helper\nV:1.6-r0\nD:/bin/sh\n\n\
P:helper-data\nV:1.6-r0\nD:helper=1.6-r0\n\n\
P:shell-a\nV:1-r0\np:/bin/sh\nk:10\n\n\
P:shell-b\nV:1-r0\np:/bin/sh\nk:100\n\n\
P:rival\nV:1-r0\n\n\
P:broken\nV:1-r0\nD:nothing-has-this\n\n\
P:old\nV:1-r0\nD:helper<1.6\n\n";

fn run(installed: &str, want: &[&'static str], upgrade: bool) -> Result<Vec<String>, String> {
    let mut all: Vec<Package> = Vec::new();
    parse(AVAILABLE, "repo", &mut all);
    parse(installed, "", &mut all);
    let mut s = Solver::new(&all);
    if upgrade { s.upgrade(); }
    s.solve(&want.iter().map(|w| Need::parse(w)).collect::<Vec<_>>())?;
    Ok(s.changes().iter().map(|(p, old)| format!("{}{}", p.name, old.map_or("".into(), |o| format!("<{}", o.version)))).collect())
}

#[test]
fn dependencies() {
    assert_eq!(run("", &["app"], false).unwrap(), ["app", "helper", "libc", "one", "shell-b"]);
    // what is there already stays, whichever shell it is
    assert_eq!(run("P:shell-a\nV:1-r0\np:/bin/sh\n\nP:libc\nV:1.2-r3\np:so:libc.so=1\n", &["app"], false).unwrap(), ["app", "helper", "one"]);
    assert_eq!(run("P:app\nV:1\n", &["app"], false).unwrap(), [""; 0]);
    // too old: replaced, and with it the package that needs exactly the old one
    let old = "P:helper\nV:1.4-r0\n\nP:helper-data\nV:1.4-r0\nD:helper=1.4-r0\n";
    assert_eq!(run(old, &["app"], false).unwrap(), ["app", "helper<1.4-r0", "helper-data<1.4-r0", "libc", "one", "shell-b"]);
    assert_eq!(run(old, &[], true).unwrap(), ["helper<1.4-r0", "helper-data<1.4-r0", "shell-b"]);
    assert_eq!(run("P:helper\nV:9\n", &[], true).unwrap(), [""; 0]);
}

#[test]
fn impossible() {
    assert!(run("", &["app", "rival"], false).unwrap_err().contains("together"));
    assert!(run("", &["broken"], false).unwrap_err().contains("nothing-has-this"));
    assert!(run("", &["missing"], false).unwrap_err().contains("no package missing"));
    assert!(run("", &["old"], false).is_err());
    assert!(run("", &["old", "app"], false).is_err());
}

#[test]
fn leftovers() {
    let mut all = Vec::new();
    parse(AVAILABLE, "", &mut all);
    let gone: Vec<_> = unneeded(&all, &["app"]).iter().map(|p| p.name).collect();
    assert_eq!(gone, ["helper-data", "rival", "broken", "old"]);
}
