//! Taking a command line apart: words, quotes, variables, pipes, redirects.
//!
//! Tests: `rustc --edition 2024 --test userspace/sh/src/parse.rs -o /tmp/t && /tmp/t`

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;

#[derive(Debug, Default, PartialEq)]
pub struct Line {
    /// The words of each command; `|` is between the commands.
    pub commands: Vec<Vec<String>>,
    /// Where the output goes, and whether it is appended.
    pub output: Option<(String, bool)>,
    /// The line ends with `&`.
    pub background: bool,
}

/// Split `line`. `var` gives the value of a variable.
pub fn parse(line: &str, var: &dyn Fn(&str) -> String) -> Result<Line, &'static str> {
    let mut out = Line::default();
    let mut command: Vec<String> = Vec::new();
    // `None` between words: `""` is a word too.
    let mut word: Option<String> = None;
    let mut redirect: Option<bool> = None;
    let line = line.trim();
    let line = match line.strip_suffix('&') {
        Some(rest) => { out.background = true; rest }
        None => line,
    };
    let mut chars = line.chars().peekable();
    let mut quoted = false; // inside "..."
    loop {
        let c = chars.next();
        let ends = match c { None => true, Some(c) => !quoted && (c.is_whitespace() || c == '|' || c == '>') };
        if ends {
            if quoted { return Err("a \" is missing"); }
            if let Some(w) = word.take() {
                match redirect.take() {
                    Some(append) => out.output = Some((w, append)),
                    None => command.push(w),
                }
            }
        }
        match c {
            None => break,
            Some('|') if !quoted => {
                if command.is_empty() || redirect.is_some() { return Err("a command is missing before |"); }
                out.commands.push(core::mem::take(&mut command));
            }
            Some('>') if !quoted => {
                if redirect.is_some() { return Err("a file name is missing after >"); }
                redirect = Some(chars.next_if_eq(&'>').is_some());
            }
            Some(c) if ends => debug_assert!(c.is_whitespace()),
            Some('"') => { quoted = !quoted; word.get_or_insert_default(); }
            Some('\'') if !quoted => {
                let w = word.get_or_insert_default();
                loop {
                    match chars.next() {
                        None => return Err("a ' is missing"),
                        Some('\'') => break,
                        Some(c) => w.push(c),
                    }
                }
            }
            Some('\\') => {
                let w = word.get_or_insert_default();
                match chars.peek().copied() {
                    Some(c) if !quoted || matches!(c, '"' | '\\' | '$') => { w.push(c); chars.next(); }
                    _ => w.push('\\'),
                }
            }
            Some('$') if chars.peek().is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '?')) => {
                let mut name = String::new();
                if let Some(c) = chars.next_if_eq(&'?') { name.push(c); } else {
                while let Some(c) = chars.next_if(|c| c.is_ascii_alphanumeric() || *c == '_') { name.push(c); }
                }
                let value = var(&name);
                if quoted || redirect.is_some() {
                    word.get_or_insert_default().push_str(&value);
                    continue;
                }
                // Without quotes, blanks in the value separate words.
                for c in value.chars() {
                    if !c.is_whitespace() { word.get_or_insert_default().push(c); }
                    else if let Some(w) = word.take() { command.push(w); }
                }
            }
            Some(c) => word.get_or_insert_default().push(c),
        }
    }
    if redirect.is_some() { return Err("a file name is missing after >"); }
    if command.is_empty() && !out.commands.is_empty() { return Err("a command is missing after |"); }
    if !command.is_empty() { out.commands.push(command); }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &str) -> Vec<String> {
        let mut l = parse(line, &|n| if n == "V" { "one  two".into() } else { String::new() }).unwrap();
        assert!(l.commands.len() <= 1);
        l.commands.pop().unwrap_or_default()
    }

    #[test]
    fn quotes_and_variables() {
        assert_eq!(words("  a  b\tc "), ["a", "b", "c"]);
        assert_eq!(words("x \"a  b\" 'c | d > $V' e\"f \"g"), ["x", "a  b", "c | d > $V", "ef g"]);
        assert_eq!(words("x \"\" '' $NONE y"), ["x", "", "", "y"]);
        assert_eq!(words("$V a$V \"$V\" $ 5$"), ["one", "two", "aone", "two", "one  two", "$", "5$"]);
        assert_eq!(words(r#"a\ b \"c "say \"hi\" \n" '\'"#), ["a b", "\"c", r#"say "hi" \n"#, "\\"]);
        assert_eq!(words("get http://x/?a=1&b=2"), ["get", "http://x/?a=1&b=2"]);
        assert_eq!(words(""), [""; 0]);
        let l = parse("echo $?x \"$?\" ?", &|n| if n == "?" { "3".into() } else { n.into() }).unwrap();
        assert_eq!(l.commands, [["echo", "3x", "3", "?"]]);
    }

    #[test]
    fn pipes_and_redirects() {
        let p = |l: &str| parse(l, &|_| "v w".into());
        let l = p("a 1|b 2 | c>out").unwrap();
        assert_eq!(l.commands, [vec!["a", "1"], vec!["b", "2"], vec!["c"]]);
        assert_eq!(l.output, Some(("out".into(), false)));
        assert_eq!(p("echo x >> \"my $F\"").unwrap().output, Some(("my v w".into(), true)));
        assert_eq!(p("a > o b").unwrap().commands, [["a", "b"]]);
        assert!(p("sleep 5 &").unwrap().background && !p("sleep 5").unwrap().background);
        for bad in ["a \"b", "a 'b", "a |", "| a", "a | | b", "a >", "a > | b", "a > > b"] { assert!(p(bad).is_err(), "{bad}"); }
    }
}
