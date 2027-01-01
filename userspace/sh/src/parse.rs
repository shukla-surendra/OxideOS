//! Taking a command line apart: `;`, `&&` and `||`, words, quotes, variables, pipes, redirects.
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
    /// The same for what goes wrong (`2>`).
    pub errors: Option<(String, bool)>,
    /// That goes where the output does (`2>&1`).
    pub joined: bool,
    /// Where the input comes from.
    pub input: Option<String>,
    /// The line ends with `&`.
    pub background: bool,
}

/// Stand for `*` and `?` outside of quotes, which are for the names of files.
pub const ANY: char = '\u{F0000}';
pub const ONE: char = '\u{F0001}';

/// When the next part of a line runs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum When { Always, Good, Bad }

/// The parts of a line that run one after the other, by `;`, `&&` and `||`.
pub fn parts(line: &str) -> Vec<(When, &str)> {
    let (mut found, mut from, mut when, mut quote) = (Vec::new(), 0, When::Always, None);
    let mut chars = line.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let next = |with: char| line[i + 1..].starts_with(with);
        let (len, then) = match (quote, c) {
            (Some(q), c) if c == q => { quote = None; continue }
            (None | Some('"'), '\\') => { chars.next(); continue }
            (None, '"' | '\'') => { quote = Some(c); continue }
            // A comment, to the end
            (None, '#') if line[..i].ends_with([' ', ';', '\t']) || i == 0 => { found.push((when, &line[from..i])); return found; }
            (None, ';') => (1, When::Always),
            (None, '&') if next('&') => (2, When::Good),
            (None, '|') if next('|') => (2, When::Bad),
            _ => continue,
        };
        found.push((when, &line[from..i]));
        if len == 2 { chars.next(); }
        (from, when) = (i + len, then);
    }
    found.push((when, &line[from..]));
    found
}

#[derive(Clone, Copy, PartialEq)]
enum To { Output(bool), Errors(bool), Input }

/// Split `line`. `var` gives the value of a variable.
pub fn parse(line: &str, var: &dyn Fn(&str) -> String) -> Result<Line, &'static str> {
    let mut out = Line::default();
    let mut command: Vec<String> = Vec::new();
    // `None` between words: `""` is a word too.
    let mut word: Option<String> = None;
    let mut redirect: Option<To> = None;
    let line = line.trim();
    let line = match line.strip_suffix('&') {
        Some(rest) => { out.background = true; rest }
        None => line,
    };
    let mut chars = line.chars().peekable();
    let mut quoted = false; // inside "..."
    let (mut errors, mut was_quoted) = (false, false);
    loop {
        let c = chars.next();
        let ends = match c { None => true, Some(c) => !quoted && (c.is_whitespace() || matches!(c, '|' | '>' | '<')) };
        if ends {
            if quoted { return Err("a \" is missing"); }
            if let Some(w) = word.take() {
                // `2>` is for errors, if nothing is between.
                if w == "2" && c == Some('>') && redirect.is_none() && !was_quoted { errors = true; }
                else { match redirect.take() {
                    Some(To::Output(append)) => out.output = Some((w, append)),
                    Some(To::Errors(append)) => out.errors = Some((w, append)),
                    Some(To::Input) => out.input = Some(w),
                    None => command.push(w),
                } }
            }
            was_quoted = false;
        }
        match c {
            None => break,
            Some('|') if !quoted => {
                if command.is_empty() || redirect.is_some() { return Err("a command is missing before |"); }
                out.commands.push(core::mem::take(&mut command));
            }
            Some('>') if !quoted => {
                if redirect.is_some() { return Err("a file name is missing after >"); }
                let append = chars.next_if_eq(&'>').is_some();
                if core::mem::take(&mut errors) {
                    let mut ahead = chars.clone();
                    if ahead.next() == Some('&') && ahead.next() == Some('1') { chars = ahead; out.joined = true; continue; }
                    redirect = Some(To::Errors(append));
                } else { redirect = Some(To::Output(append)); }
            }
            Some('<') if !quoted => {
                if redirect.is_some() { return Err("a file name is missing after >"); }
                redirect = Some(To::Input);
            }
            Some('*') if !quoted => word.get_or_insert_default().push(ANY),
            // Not in `$?`, which is further down, nor in an address: that is one only with a `/` before.
            Some('?') if !quoted && word.as_deref().is_none_or(|w| !w.contains("://")) => word.get_or_insert_default().push(ONE),
            // Your own folder
            Some('~') if !quoted && word.is_none() && chars.peek().is_none_or(|c| c.is_whitespace() || *c == '/') => {
                let home = var("HOME");
                let home = home.trim_end_matches('/');
                word = Some(if home.is_empty() && chars.peek() != Some(&'/') { "/".into() } else { home.into() });
            }
            Some(c) if ends => debug_assert!(c.is_whitespace()),
            Some('"') => { quoted = !quoted; was_quoted = true; word.get_or_insert_default(); }
            Some('\'') if !quoted => {
                was_quoted = true;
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
        let line = line.to_string();
        let mut l = parse(&line, &|n| if n == "V" { "one  two".into() } else { String::new() }).unwrap();
        assert!(l.commands.len() <= 1);
        l.commands.pop().unwrap_or_default().into_iter().map(|w| w.replace(ONE, "?")).collect()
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
        assert_eq!(l.commands, [["echo", "3x", "3", "\u{F0001}"]]);
        assert_eq!(parse("ls ~ ~/x a~ \"~\" *.c '*'", &|_| "/home/me".into()).unwrap().commands[0], ["ls", "/home/me", "/home/me/x", "a~", "~", "\u{F0000}.c", "*"]);
    }

    #[test]
    fn several_commands() {
        use When::*;
        assert_eq!(parts("a; b && c d || e"), [(Always, "a"), (Always, " b "), (Good, " c d "), (Bad, " e")]);
        assert_eq!(parts("a ';' \"&& \\\";\" \\; b # c; d"), [(Always, "a ';' \"&& \\\";\" \\; b ")]);
        assert_eq!(parts("a | b &"), [(Always, "a | b &")]);
        assert_eq!(parts("get http://x/#a"), [(Always, "get http://x/#a")]);
    }

    #[test]
    fn input_and_errors() {
        let p = |l: &str| parse(l, &|_| String::new()).unwrap();
        let l = p("a 2 < in 2> err > out");
        assert_eq!(l.commands, [["a", "2"]]);
        assert_eq!((l.input.as_deref(), l.errors, l.output), (Some("in"), Some(("err".into(), false)), Some(("out".into(), false))));
        let l = p("a >o 2>&1");
        assert!(l.joined && l.output == Some(("o".into(), false)) && l.commands == [["a"]]);
        assert_eq!(p("a \"2\">o").commands, [["a", "2"]]);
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
