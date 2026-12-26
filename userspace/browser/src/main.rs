//! OxideBrowser — lightweight text web browser for OxideOS.
//!
//! Speaks HTTP/1.1 and HTTPS (TLS 1.3, see `net.rs`), follows redirects and
//! renders HTML as styled, wrapped text with clickable links.
//!
//! Network fetch runs in a forked child process so the GUI stays responsive.
//! The child writes the parsed result into a shared-memory segment, then
//! writes one byte to a pipe to signal completion.  The parent polls the pipe
//! each frame (non-blocking) and reads the SHM when ready.
#![no_std]
#![no_main]

extern crate alloc;

use oxide_net as net;

use alloc::borrow::ToOwned;
use alloc::vec::Vec;
use oxide_rt::{
    clipboard_get, clipboard_set,
    exit, sleep_ms,
    gui_create, gui_fill_rect, gui_draw_text, gui_present, gui_poll_event,
    GuiWindow, GuiEvent,
    fork, getpid,
    pipe  as os_pipe,
    set_nonblocking,
    close as fd_close,
    read  as fd_read,
    write as fd_write,
    shmget, shmat, shmdt,
};

// ── Layout ─────────────────────────────────────────────────────────────────────

// Requested window size; the kernel clamps it to the screen and the layout
// below adapts to whatever content size we actually get.
const WIN_W: u32 = 1180;
const WIN_H: u32 = 800;

/// Advance per character of the system font (monospace, 8×16 cell).
const CHAR_W: u32 = 8;
const LINE_H: u32 = 18;
const PAD_X:  u32 = 20;

const TOOLBAR_H:   u32 = 44;
const STATUSBAR_H: u32 = 24;

const BTN_BACK_X:    u32 = 8;
const BTN_BACK_W:    u32 = 32;
const BTN_FWD_X:     u32 = 44;
const BTN_FWD_W:     u32 = 32;
const BTN_URL_X:     u32 = 84;
const BTN_GO_W:      u32 = 60;
const BTN_Y:         u32 = 8;
const BTN_H:         u32 = 28;

const CONTENT_Y:  u32 = TOOLBAR_H + 1;

fn content_h(win: GuiWindow) -> u32 { win.height.saturating_sub(CONTENT_Y + 1 + STATUSBAR_H) }
fn status_y(win: GuiWindow) -> u32 { win.height.saturating_sub(STATUSBAR_H) }
/// Text columns that fit the content area (capped by the line buffer).
fn cols(win: GuiWindow) -> usize {
    ((win.width.saturating_sub(PAD_X * 2 + 12) / CHAR_W) as usize).min(LINE_BUF).max(20)
}
fn visible_lines(win: GuiWindow) -> usize { (content_h(win).saturating_sub(8) / LINE_H) as usize }

// ── Colour palette ─────────────────────────────────────────────────────────────

const C_BG:        u32 = 0xFF0D1117;
const C_PANEL:     u32 = 0xFF161B22;
const C_SECURE:    u32 = 0xFF3FB950;
const C_SCROLL:    u32 = 0xFF30363D;
const C_BORDER:    u32 = 0xFF30363D;
const C_TEXT:      u32 = 0xFFB4BEC9;
const C_DIM:       u32 = 0xFF6E7681;
const C_H1:        u32 = 0xFFF0F6FC;
const C_H2:        u32 = 0xFFCDD9E5;
const C_H3:        u32 = 0xFF8B949E;
const C_LINK:      u32 = 0xFF58A6FF;
const C_LINK_HOV:  u32 = 0xFF79C0FF;
const C_BTN_BG:    u32 = 0xFF21262D;
const C_BTN_FG:    u32 = 0xFFC9D1D9;
const C_BTN_BORD:  u32 = 0xFF444C56;
const C_INPUT_BG:  u32 = 0xFF010409;
const C_INPUT_FG:  u32 = 0xFFE6EDF3;
const C_CURSOR:    u32 = 0xFF58A6FF;
const C_STATUS_FG: u32 = 0xFF7D8590;
const C_OK:        u32 = 0xFF3FB950;
const C_ERR:       u32 = 0xFFF85149;
const C_WARN:      u32 = 0xFFD29922;

// Status color codes stored in SHM (mapped back to actual colours on read)
const SCOL_STATUS: u32 = 0;
const SCOL_OK:     u32 = 1;
const SCOL_ERR:    u32 = 2;
const SCOL_WARN:   u32 = 3;
const SCOL_DIM:    u32 = 4;

fn decode_status_color(code: u32) -> u32 {
    match code {
        SCOL_OK   => C_OK,
        SCOL_ERR  => C_ERR,
        SCOL_WARN => C_WARN,
        SCOL_DIM  => C_DIM,
        _         => C_STATUS_FG,
    }
}

// ── SHM layout ─────────────────────────────────────────────────────────────────
//
// The forked child writes parsed page data here; the parent reads it back.
//
// Header (512 bytes):
//   [0..4]   u32 status: 1=ok  2=err
//   [4..8]   u32 line_count
//   [8..12]  u32 link_count
//  [12..16]  u32 title_len
//  [16..144] title bytes (max 128)
// [144..148] u32 status_msg_len
// [148..268] status_msg bytes (max 120)
// [268..272] u32 status_color_code
// [272..276] u32 final_url_len   (URL after redirects; 0 = unchanged)
// [276..280] u32 flags           (bit 0: fetched over HTTPS)
// [280..512] final_url bytes (max 232)
//
// Lines (starting at SHMO_LINES, LINE_BYTES each):
//   [0..LINE_BUF]            text bytes
//   [LINE_BUF..LINE_BUF+4]   u32 len
//   [LINE_BUF+4..LINE_BUF+8] u32 color
//   [LINE_BUF+8..LINE_BUF+10] u16 link_idx
//
// Links (starting at SHMO_LINKS, LINK_BYTES each):
//   [0..4]    u32 len
//   [4..516]  url bytes (max 512)

const SHM_SIZE:      u64   = 1024 * 1024; // kernel maximum per segment
const MAX_LINES_SHM: usize = 4000;
const MAX_LINKS_SHM: usize = 400;
const LINE_BYTES:    usize = LINE_BUF + 10;
const LINK_BYTES:    usize = 516;

const SHMO_STATUS:    usize = 0;
const SHMO_LINE_CNT:  usize = 4;
const SHMO_LINK_CNT:  usize = 8;
const SHMO_TITLE_LEN: usize = 12;
const SHMO_TITLE:     usize = 16;
const SHMO_SMSG_LEN:  usize = 144;
const SHMO_SMSG:      usize = 148;
const SHMO_SCOL:      usize = 268;
const SHMO_URL_LEN:   usize = 272;
const SHMO_FLAGS:     usize = 276;
const SHMO_URL:       usize = 280;
const SHM_URL_MAX:    usize = 512 - SHMO_URL;
const SHMO_LINES:     usize = 512;
const SHMO_LINKS:     usize = SHMO_LINES + MAX_LINES_SHM * LINE_BYTES;
const _: () = assert!(SHMO_LINKS + MAX_LINKS_SHM * LINK_BYTES <= SHM_SIZE as usize);

unsafe fn shm_write_u32(base: *mut u8, off: usize, v: u32) {
    let b = v.to_le_bytes();
    unsafe { core::ptr::copy_nonoverlapping(b.as_ptr(), base.add(off), 4); }
}
unsafe fn shm_write_u16(base: *mut u8, off: usize, v: u16) {
    let b = v.to_le_bytes();
    unsafe { core::ptr::copy_nonoverlapping(b.as_ptr(), base.add(off), 2); }
}
unsafe fn shm_read_u32(base: *const u8, off: usize) -> u32 {
    let mut b = [0u8; 4];
    unsafe { core::ptr::copy_nonoverlapping(base.add(off), b.as_mut_ptr(), 4); }
    u32::from_le_bytes(b)
}
unsafe fn shm_read_u16(base: *const u8, off: usize) -> u16 {
    let mut b = [0u8; 2];
    unsafe { core::ptr::copy_nonoverlapping(base.add(off), b.as_mut_ptr(), 2); }
    u16::from_le_bytes(b)
}

// ── FixStr ─────────────────────────────────────────────────────────────────────

#[derive(Copy, Clone)]
struct FixStr<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> FixStr<N> {
    const fn new() -> Self { Self { buf: [0; N], len: 0 } }

    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }

    fn len(&self) -> usize { self.len }
    fn is_empty(&self) -> bool { self.len == 0 }
    fn clear(&mut self) { self.len = 0; }

    fn push_byte(&mut self, b: u8) {
        if self.len < N { self.buf[self.len] = b; self.len += 1; }
    }

    fn push_str(&mut self, s: &str) {
        for b in s.bytes() { self.push_byte(b); }
    }

    fn insert(&mut self, pos: usize, b: u8) {
        if self.len >= N || pos > self.len { return; }
        let mut i = self.len;
        while i > pos { self.buf[i] = self.buf[i - 1]; i -= 1; }
        self.buf[pos] = b;
        self.len += 1;
    }

    fn remove(&mut self, pos: usize) {
        if pos >= self.len { return; }
        let mut i = pos;
        while i + 1 < self.len { self.buf[i] = self.buf[i + 1]; i += 1; }
        self.len -= 1;
    }
}

// ── Rendered line ──────────────────────────────────────────────────────────────

/// Widest rendered line, in characters (1280 px of text).
const LINE_BUF: usize = 160;

#[derive(Copy, Clone)]
struct RenderLine {
    text: [u8; LINE_BUF],
    len:  usize,
    color: u32,
    link_idx: u16, // 0xFFFF = no link
}

impl RenderLine {
    const fn empty() -> Self {
        Self { text: [0; LINE_BUF], len: 0, color: C_TEXT, link_idx: 0xFFFF }
    }
    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.text[..self.len]).unwrap_or("")
    }
}

// ── URL helpers ────────────────────────────────────────────────────────────────

fn resolve_url(href: &str, base: &str) -> FixStr<512> {
    let mut out: FixStr<512> = FixStr::new();
    out.push_str(&net::resolve_url(href, base));
    out
}

/// Map a decoded non-ASCII code point to something the ASCII font can show.
/// Typographic punctuation is common in real pages; dropping it silently
/// glued words together ("don t", "2020 2024").
fn ascii_fallback(cp: u32) -> &'static str {
    match cp {
        0xA0 | 0x2000..=0x200A | 0x202F | 0x205F | 0x3000 => " ",
        0x2018 | 0x2019 | 0x201A | 0x2032 | 0xB4 => "'",
        0x201C | 0x201D | 0x201E | 0x2033 | 0xAB | 0xBB => "\"",
        0x2010..=0x2015 | 0x2212 => "-",
        0x2026 => "...",
        0x2022 | 0x00B7 | 0x25CF | 0x25AA => "*",
        0x2190 => "<-", 0x2192 => "->",
        0xA9 => "(c)", 0xAE => "(R)", 0x2122 => "(TM)",
        0xD7 => "x", 0xF7 => "/", 0xB0 => "deg",
        0x20AC => "EUR", 0xA3 => "GBP", 0xA5 => "JPY", 0x20B9 => "Rs",
        0xC0..=0xC5 => "A", 0xC7 => "C", 0xC8..=0xCB => "E", 0xCC..=0xCF => "I",
        0xD1 => "N", 0xD2..=0xD6 | 0xD8 => "O", 0xD9..=0xDC => "U", 0xDD => "Y",
        0xDF => "ss",
        0xE0..=0xE5 => "a", 0xE7 => "c", 0xE8..=0xEB => "e", 0xEC..=0xEF => "i",
        0xF1 => "n", 0xF2..=0xF6 | 0xF8 => "o", 0xF9..=0xFC => "u", 0xFD | 0xFF => "y",
        0x200B..=0x200D | 0xFEFF | 0xAD => "", // zero-width / soft hyphen
        _ => "?",
    }
}

// ── HTML attribute extractor ───────────────────────────────────────────────────

fn extract_attr(tag: &[u8], attr: &[u8]) -> FixStr<256> {
    let mut result: FixStr<256> = FixStr::new();
    let alen = attr.len();
    if alen == 0 || tag.len() <= alen { return result; }

    let mut i = 0;
    while i + alen <= tag.len() {
        let matched = tag[i..i+alen].iter().zip(attr.iter())
            .all(|(&a, &b)| a.to_ascii_lowercase() == b.to_ascii_lowercase());

        if matched {
            let mut j = i + alen;
            while j < tag.len() && (tag[j] == b' ' || tag[j] == b'\t' || tag[j] == b'=') {
                j += 1;
            }
            if j < tag.len() {
                let quote = if tag[j] == b'"' || tag[j] == b'\'' { tag[j] } else { 0 };
                if quote != 0 { j += 1; }
                while j < tag.len() {
                    let c = tag[j];
                    if quote != 0 && c == quote { break; }
                    if quote == 0 && (c == b' ' || c == b'>' || c == b'\t' || c == b'\r' || c == b'\n') { break; }
                    result.push_byte(c);
                    j += 1;
                }
                return result;
            }
        }
        i += 1;
    }
    result
}

/// Named entities that browsers also accept without the trailing ';'.
fn legacy_entity(name: &[u8]) -> Option<&'static str> {
    Some(match name {
        b"amp" => "&", b"lt" => "<", b"gt" => ">", b"quot" => "\"", b"nbsp" => " ",
        b"copy" => "(c)", b"reg" => "(R)",
        _ => return None,
    })
}

// ── HTML parser ────────────────────────────────────────────────────────────────

struct PageContent {
    lines: Vec<RenderLine>,
    links: Vec<FixStr<512>>,
    title: FixStr<128>,
}

fn parse_html(body: &[u8], cols: usize, base_url: &str) -> PageContent {
    let mut lines: Vec<RenderLine> = Vec::new();
    let mut links: Vec<FixStr<512>> = Vec::new();
    let mut title: FixStr<128> = FixStr::new();

    let mut in_tag      = false;
    let mut in_script   = false;
    let mut in_style    = false;
    let mut in_comment  = false;
    let mut in_title    = false;
    let mut in_svg      = false;
    // Partial UTF-8 sequence: code point so far and continuation bytes left.
    let mut utf_cp: u32 = 0;
    let mut utf_need: u8 = 0;
    let mut tag_buf     = [0u8; 512];
    let mut tag_len     = 0usize;

    let mut in_entity   = false;
    let mut ent_buf     = [0u8; 16];
    let mut ent_len     = 0usize;

    let mut cur_buf     = [0u8; LINE_BUF];
    let mut cur_len     = 0usize;
    let mut cur_color   = C_TEXT;
    let mut cur_link: u16 = 0xFFFF;

    let mut heading: u8 = 0;
    let mut in_link     = false;
    let mut active_link: u16 = 0xFFFF;

    macro_rules! emit_line {
        () => {
            if lines.len() < MAX_LINES_SHM && cur_len > 0 {
                let mut line = RenderLine::empty();
                let n = cur_len.min(LINE_BUF);
                line.text[..n].copy_from_slice(&cur_buf[..n]);
                line.len = n;
                line.color = cur_color;
                line.link_idx = cur_link;
                lines.push(line);
                cur_len = 0;
            }
        }
    }

    macro_rules! newline {
        () => { emit_line!(); }
    }

    macro_rules! blank_line {
        () => {
            emit_line!();
            let last_empty = lines.last().map(|l| l.len == 0).unwrap_or(true);
            if !last_empty && lines.len() < MAX_LINES_SHM {
                lines.push(RenderLine::empty());
            }
        }
    }

    macro_rules! push_char {
        ($b:expr) => {
            let b = $b;
            if in_title {
                title.push_byte(b);
            } else {
                // Lines carry one colour/link, taken from their last visible
                // character: whitespace between `</a>` and the next tag must
                // not turn a link line back into plain text.
                if b != b' ' {
                    cur_color = if in_link { C_LINK }
                        else { match heading { 1 => C_H1, 2 => C_H2, 3..=6 => C_H3, _ => C_TEXT } };
                    cur_link = active_link;
                }
                if cur_len < LINE_BUF {
                    cur_buf[cur_len] = b;
                    cur_len += 1;
                }
                if cur_len >= cols.min(LINE_BUF) {
                    let wrap_at = {
                        let mut w = cur_len;
                        for k in (0..cur_len).rev() {
                            if cur_buf[k] == b' ' { w = k + 1; break; }
                            if cur_len - k > 15 { break; }
                        }
                        w
                    };
                    if lines.len() < MAX_LINES_SHM {
                        let mut line = RenderLine::empty();
                        let n = wrap_at.min(LINE_BUF);
                        line.text[..n].copy_from_slice(&cur_buf[..n]);
                        line.len = n;
                        line.color = cur_color;
                        line.link_idx = cur_link;
                        lines.push(line);
                        let remainder = cur_len.saturating_sub(wrap_at);
                        if remainder > 0 && wrap_at < cur_len {
                            for k in 0..remainder { cur_buf[k] = cur_buf[wrap_at + k]; }
                        }
                        cur_len = remainder;
                    }
                }
            }
        }
    }

    macro_rules! push_text {
        ($s:expr) => {
            for b in $s.bytes() {
                if b.is_ascii() { push_char!(b); }
            }
        }
    }

    macro_rules! process_tag {
        () => {{
            let mut local = [0u8; 512];
            let tlen = tag_len.min(511);
            local[..tlen].copy_from_slice(&tag_buf[..tlen]);
            let raw = core::str::from_utf8(&local[..tlen]).unwrap_or("").trim();

            if raw.starts_with("!--") {
                // handled in stream
            } else if !raw.is_empty() {
                let closing = raw.starts_with('/');
                let name_start = if closing { 1 } else { 0 };
                let name_bytes = raw[name_start..].as_bytes();
                let name_end = name_bytes.iter()
                    .position(|&b| b == b' ' || b == b'\t' || b == b'/' || b == b'>')
                    .unwrap_or(name_bytes.len());
                let mut name_lc = [0u8; 16];
                let nlen = name_end.min(16);
                for (i, &b) in name_bytes[..nlen].iter().enumerate() {
                    name_lc[i] = b.to_ascii_lowercase();
                }
                let name = core::str::from_utf8(&name_lc[..nlen]).unwrap_or("");

                match name {
                    "script" => { in_script = !closing; if closing { newline!(); } }
                    "style"  => { in_style  = !closing; }
                    "title"  => { in_title  = !closing; }
                    // Content that is never useful as text: drawings,
                    // dropdown option lists, inert templates.
                    "svg" | "select" | "template" => { in_svg = !closing; }
                    _ if in_script || in_style || in_svg => {}
                    "h1" => {
                        if closing { heading = 0; newline!(); } else { newline!(); heading = 1; }
                    }
                    "h2" => {
                        if closing { heading = 0; newline!(); } else { newline!(); heading = 2; }
                    }
                    "h3" | "h4" | "h5" | "h6" => {
                        if closing { heading = 0; newline!(); } else { newline!(); heading = 3; }
                    }
                    "p" | "section" | "article" | "header" | "footer" | "main" | "nav" | "aside" => {
                        if closing { blank_line!(); } else { newline!(); }
                    }
                    "div" | "form" | "fieldset" => { newline!(); }
                    "br"  => { newline!(); }
                    "hr"  => {
                        newline!();
                        let mut line = RenderLine::empty();
                        let n = cols.min(80).min(LINE_BUF);
                        for k in 0..n { line.text[k] = b'-'; }
                        line.len = n;
                        line.color = C_BORDER;
                        if lines.len() < MAX_LINES_SHM { lines.push(line); }
                    }
                    "li" => { if !closing { newline!(); push_text!("  * "); } }
                    "ul" | "ol" | "menu" => { if closing { newline!(); } }
                    "blockquote" => { newline!(); if !closing { push_text!("  "); } }
                    "pre" | "code" => { if closing { newline!(); } }
                    "a" => {
                        if closing {
                            in_link = false; active_link = 0xFFFF;
                        } else {
                            let href = extract_attr(&local[..tlen], b"href");
                            if !href.is_empty() && links.len() < MAX_LINKS_SHM {
                                let resolved = resolve_url(href.as_str(), base_url);
                                let idx = links.len() as u16;
                                links.push(resolved);
                                in_link = true; active_link = idx;
                            }
                        }
                    }
                    "img" => {
                        let alt = extract_attr(&local[..tlen], b"alt");
                        if !alt.is_empty() {
                            push_char!(b'[');
                            for b in alt.as_str().bytes().take(40) { if b.is_ascii() { push_char!(b); } }
                            push_char!(b']');
                        }
                    }
                    "table" | "tr" => { newline!(); }
                    "td" | "th" => {
                        // Separate cells with spacing; layout tables (HN,
                        // forums) turned into walls of pipes otherwise.
                        if closing && cur_len > 0 && cur_buf[cur_len - 1] != b' ' { push_text!("  "); }
                    }
                    "input" => {
                        let itype = extract_attr(&local[..tlen], b"type");
                        let placeholder = extract_attr(&local[..tlen], b"placeholder");
                        let invisible = matches!(itype.as_str(), "hidden" | "checkbox" | "radio");
                        if !itype.is_empty() && !invisible {
                            push_char!(b'[');
                            for b in itype.as_str().bytes().take(12) { if b.is_ascii() { push_char!(b); } }
                            if !placeholder.is_empty() {
                                push_text!(": ");
                                for b in placeholder.as_str().bytes().take(20) { if b.is_ascii() { push_char!(b); } }
                            }
                            push_char!(b']');
                        }
                    }
                    "button" => { if !closing { push_char!(b'['); } else { push_char!(b']'); } }
                    _ => {}
                }
            }
            tag_len = 0;
        }}
    }

    macro_rules! process_entity {
        () => {{
            let entity = core::str::from_utf8(&ent_buf[..ent_len]).unwrap_or("");
            let decoded: &str = match entity {
                "amp" => "&", "lt" => "<", "gt" => ">", "nbsp" => " ",
                "quot" => "\"", "apos" => "'", "copy" => "(c)", "reg" => "(R)",
                "trade" => "(TM)", "mdash" => "--", "ndash" => "-",
                "laquo" => "<<", "raquo" => ">>", "hellip" => "...",
                "bull" => "* ", "middot" => "*", "times" => "x",
                "divide" => "/", "euro" => "EUR", "pound" => "GBP",
                "lsquo" | "rsquo" | "sbquo" | "prime" => "'",
                "ldquo" | "rdquo" | "bdquo" => "\"",
                "larr" => "<-", "rarr" => "->", "uarr" => "^", "darr" => "v",
                "deg" => "deg", "para" => "P", "sect" => "S", "shy" => "",
                "ensp" | "emsp" | "thinsp" => " ", "zwj" | "zwnj" => "",
                _ => {
                    if entity.starts_with('#') {
                        let n: u32 = if entity.get(1..2) == Some("x") || entity.get(1..2) == Some("X") {
                            u32::from_str_radix(entity.get(2..).unwrap_or(""), 16).unwrap_or(0)
                        } else {
                            entity.get(1..).unwrap_or("").parse::<u32>().unwrap_or(0)
                        };
                        if (32..128).contains(&n) { push_char!(n as u8); }
                        else if n >= 128 { push_text!(ascii_fallback(n)); }
                    }
                    ent_len = 0;
                    ""
                }
            };
            push_text!(decoded);
            ent_len = 0;
        }}
    }

    for &b in body {
        if in_comment {
            if tag_len < 511 { tag_buf[tag_len] = b; tag_len += 1; }
            if tag_len >= 3
                && tag_buf[tag_len-3] == b'-'
                && tag_buf[tag_len-2] == b'-'
                && tag_buf[tag_len-1] == b'>'
            {
                in_comment = false; tag_len = 0;
            }
            continue;
        }

        if in_entity {
            if b == b';' {
                in_entity = false; process_entity!();
            } else if ent_len < 16 && (b.is_ascii_alphanumeric() || b == b'#') {
                ent_buf[ent_len] = b; ent_len += 1;
            } else if let Some(d) = legacy_entity(&ent_buf[..ent_len]) {
                // Entities written without ';' (`&copy 2024`, `&nbsp`).
                push_text!(d);
                in_entity = false; ent_len = 0;
                if b == b'<' { in_tag = true; tag_len = 0; }
                else if b.is_ascii() && b >= 32 { push_char!(b); }
            } else {
                push_char!(b'&');
                for k in 0..ent_len { let c = ent_buf[k]; push_char!(c); }
                in_entity = false; ent_len = 0;
                if b == b'<' { in_tag = true; tag_len = 0; }
                else if b != b';' && b.is_ascii() && b >= 32 { push_char!(b); }
            }
            continue;
        }

        if in_tag {
            if b == b'>' {
                in_tag = false;
                if tag_len >= 3 && &tag_buf[..3] == b"!--" {
                    if tag_len < 5 || !(tag_buf[tag_len-2] == b'-' && tag_buf[tag_len-1] == b'-') {
                        in_comment = true; tag_len = 0; continue;
                    }
                }
                process_tag!();
            } else {
                if tag_len < 511 { tag_buf[tag_len] = b; tag_len += 1; }
                if tag_len == 3 && &tag_buf[..3] == b"!--" {
                    in_comment = true; in_tag = false; tag_len = 0;
                }
            }
            continue;
        }

        if b >= 0x80 {
            if in_script || in_style || in_svg { continue; }
            if b & 0xC0 == 0x80 {
                if utf_need > 0 {
                    utf_cp = (utf_cp << 6) | (b & 0x3F) as u32;
                    utf_need -= 1;
                    if utf_need == 0 { push_text!(ascii_fallback(utf_cp)); }
                }
            } else if b & 0xE0 == 0xC0 { utf_cp = (b & 0x1F) as u32; utf_need = 1; }
            else if b & 0xF0 == 0xE0 { utf_cp = (b & 0x0F) as u32; utf_need = 2; }
            else if b & 0xF8 == 0xF0 { utf_cp = (b & 0x07) as u32; utf_need = 3; }
            else { utf_need = 0; }
            continue;
        }
        utf_need = 0;

        match b {
            b'<' => { in_tag = true; tag_len = 0; }
            b'&' if !in_script && !in_style && !in_svg => { in_entity = true; ent_len = 0; }
            // HTML whitespace collapses: one space between words, none at
            // the start of a line (indented source would otherwise render
            // as runs of leading blanks).
            b'\n' | b'\r' | b'\t' | b' ' => {
                if !in_script && !in_style && !in_svg {
                    if in_title {
                        if !title.is_empty() && title.buf[title.len() - 1] != b' ' { title.push_byte(b' '); }
                    } else {
                        let last = if cur_len > 0 { cur_buf[cur_len - 1] } else { b' ' };
                        if last != b' ' { push_char!(b' '); }
                    }
                }
            }
            _ => {
                if !in_script && !in_style && !in_svg && b >= 32 { push_char!(b); }
            }
        }
    }

    emit_line!();
    PageContent { lines, links, title }
}

// ── Page loading (runs in the forked child) ──────────────────────────────────

/// Render a non-HTML text body (text/plain, JSON, CSS…) as wrapped lines.
fn plain_text_page(body: &[u8], cols: usize) -> PageContent {
    let mut lines: Vec<RenderLine> = Vec::new();
    let cols = cols.min(LINE_BUF).max(1);
    for raw_line in body.split(|&b| b == b'\n') {
        if lines.len() >= MAX_LINES_SHM { break; }
        let mut line = RenderLine::empty();
        for &b in raw_line {
            let b = match b { b'\t' => b' ', b'\r' => continue, 32..=126 => b, _ => b'?' };
            if line.len >= cols {
                lines.push(line);
                line = RenderLine::empty();
                if lines.len() >= MAX_LINES_SHM { break; }
            }
            line.text[line.len] = b;
            line.len += 1;
        }
        lines.push(line);
    }
    PageContent { lines, links: Vec::new(), title: FixStr::new() }
}

/// Fetch `url` and serialise the result into the shared-memory segment.
fn load_into_shm(url: &str, cols: usize, shm: *mut u8) {
    let resp = match net::fetch(url) {
        Ok(r) => r,
        Err(e) => { unsafe { shm_write_error(shm, &e); } return; }
    };
    let ct = resp.content_type.as_str();
    let content = if ct.is_empty() || ct.contains("html") || ct.contains("xml") {
        parse_html(&resp.body, cols, &resp.final_url)
    } else if ct.starts_with("text/") || ct.contains("json") || ct.contains("javascript") {
        plain_text_page(&resp.body, cols)
    } else {
        let mut b: FixStr<160> = FixStr::new();
        b.push_str("This page is ");
        b.push_str(&ct[..ct.len().min(60)]);
        b.push_str(", which OxideBrowser cannot display.");
        plain_text_page(b.as_str().as_bytes(), cols)
    };
    unsafe { shm_write_page(shm, &content, &resp, resp.body.len()); }
}

// ── SHM serialisation (called in child process) ────────────────────────────────

unsafe fn shm_write_page(ptr: *mut u8, content: &PageContent, resp: &net::Response, body_size: usize) {
    let line_count = content.lines.len().min(MAX_LINES_SHM);
    let link_count = content.links.len().min(MAX_LINKS_SHM);

    let title_str = if !content.title.is_empty() { content.title.as_str().trim() } else { resp.final_url.as_str() };
    let title_bytes = title_str.as_bytes();
    let title_len = title_bytes.len().min(128);

    let mut stat: FixStr<120> = FixStr::new();
    if resp.status >= 400 {
        stat.push_str("HTTP ");
        for d in [resp.status / 100, resp.status / 10 % 10, resp.status % 10] { stat.push_byte(b'0' + d as u8); }
        stat.push_str(" - ");
    }
    stat.push_str(&title_str[..floor_char(title_str, 56)]);
    stat.push_str("  (");
    let mut sz_buf = [0u8; 32];
    stat.push_str(fmt_size(body_size, &mut sz_buf));
    stat.push_str(")");
    if resp.secure { stat.push_str("   TLS 1.3, "); stat.push_str(&resp.trust_note); }
    let stat_bytes = stat.as_str().as_bytes();
    let stat_len = stat_bytes.len().min(120);

    let url = resp.final_url.as_bytes();
    let url_len = if url.len() <= SHM_URL_MAX { url.len() } else { 0 };

    unsafe {
        shm_write_u32(ptr, SHMO_STATUS,    1); // ok
        shm_write_u32(ptr, SHMO_LINE_CNT,  line_count as u32);
        shm_write_u32(ptr, SHMO_LINK_CNT,  link_count as u32);
        shm_write_u32(ptr, SHMO_TITLE_LEN, title_len as u32);
        core::ptr::copy_nonoverlapping(title_bytes.as_ptr(), ptr.add(SHMO_TITLE), title_len);
        shm_write_u32(ptr, SHMO_SMSG_LEN, stat_len as u32);
        core::ptr::copy_nonoverlapping(stat_bytes.as_ptr(), ptr.add(SHMO_SMSG), stat_len);
        shm_write_u32(ptr, SHMO_SCOL, if resp.status >= 400 { SCOL_WARN } else { SCOL_OK });
        shm_write_u32(ptr, SHMO_URL_LEN, url_len as u32);
        shm_write_u32(ptr, SHMO_FLAGS, resp.secure as u32);
        core::ptr::copy_nonoverlapping(url.as_ptr(), ptr.add(SHMO_URL), url_len);

        for (i, line) in content.lines.iter().take(line_count).enumerate() {
            shm_write_line(ptr, i, line);
        }

        for (i, link) in content.links.iter().take(link_count).enumerate() {
            let off = SHMO_LINKS + i * LINK_BYTES;
            let lb = link.as_str().as_bytes();
            let ll = lb.len().min(LINK_BYTES - 4);
            shm_write_u32(ptr, off, ll as u32);
            core::ptr::copy_nonoverlapping(lb.as_ptr(), ptr.add(off + 4), ll);
        }
    }
}

unsafe fn shm_write_line(ptr: *mut u8, i: usize, line: &RenderLine) {
    let off = SHMO_LINES + i * LINE_BYTES;
    unsafe {
        core::ptr::copy_nonoverlapping(line.text.as_ptr(), ptr.add(off), LINE_BUF);
        shm_write_u32(ptr, off + LINE_BUF, line.len as u32);
        shm_write_u32(ptr, off + LINE_BUF + 4, line.color);
        shm_write_u16(ptr, off + LINE_BUF + 8, line.link_idx);
    }
}

/// Largest index <= `max` that falls on a char boundary of `s`.
fn floor_char(s: &str, max: usize) -> usize {
    let mut i = max.min(s.len());
    while !s.is_char_boundary(i) { i -= 1; }
    i
}

/// Report a failed fetch. The status bar gets the first 120 bytes; the whole
/// message also goes into the page lines, word-wrapped, for the error page.
unsafe fn shm_write_error(ptr: *mut u8, msg: &str) {
    let msg_bytes = msg.as_bytes();
    let msg_len = floor_char(msg, 120);

    let mut line_count = 0;
    let mut rest = msg.trim();
    while !rest.is_empty() && line_count < 12 {
        let mut cut = floor_char(rest, 92);
        if cut < rest.len() {
            if let Some(sp) = rest[..cut].rfind(' ') { if sp > 0 { cut = sp; } }
        }
        let mut line = RenderLine::empty();
        line.text[..cut].copy_from_slice(&rest.as_bytes()[..cut]);
        line.len = cut;
        line.color = C_ERR;
        unsafe { shm_write_line(ptr, line_count, &line); }
        line_count += 1;
        rest = rest[cut..].trim_start();
    }

    unsafe {
        shm_write_u32(ptr, SHMO_STATUS,   2); // err
        shm_write_u32(ptr, SHMO_LINE_CNT, line_count as u32);
        shm_write_u32(ptr, SHMO_LINK_CNT, 0);
        shm_write_u32(ptr, SHMO_TITLE_LEN, 0);
        shm_write_u32(ptr, SHMO_SMSG_LEN, msg_len as u32);
        core::ptr::copy_nonoverlapping(msg_bytes.as_ptr(), ptr.add(SHMO_SMSG), msg_len);
        shm_write_u32(ptr, SHMO_SCOL, SCOL_ERR);
        shm_write_u32(ptr, SHMO_URL_LEN, 0);
        shm_write_u32(ptr, SHMO_FLAGS, 0);
    }
}

// ── SHM deserialisation (called in parent after child signals done) ────────────

struct FetchedPage {
    status_msg: FixStr<120>,
    status_col: u32,
    is_err:     bool,
    /// URL after redirects, when it fit in the header.
    final_url:  Option<FixStr<URL_CAP>>,
    secure:     bool,
}

/// Read the child's result. Page lines/links go into `page`, reusing its
/// buffers: the userspace allocator never frees, so allocating fresh vectors
/// on every navigation would leak a few hundred KB per page.
unsafe fn shm_read_page(ptr: *const u8, page: &mut PageContent) -> FetchedPage {
    unsafe {
        let smsg_len = (shm_read_u32(ptr, SHMO_SMSG_LEN) as usize).min(120);
        let mut status_msg: FixStr<120> = FixStr::new();
        for i in 0..smsg_len { status_msg.push_byte(*ptr.add(SHMO_SMSG + i)); }

        let status_col = decode_status_color(shm_read_u32(ptr, SHMO_SCOL));
        let is_err = shm_read_u32(ptr, SHMO_STATUS) != 1;
        if is_err {
            // The lines hold the full error message.
            shm_read_lines(ptr, page);
            return FetchedPage { status_msg, status_col, is_err, final_url: None, secure: false };
        }

        let url_len = (shm_read_u32(ptr, SHMO_URL_LEN) as usize).min(SHM_URL_MAX).min(URL_CAP);
        let final_url = if url_len > 0 {
            let mut u: FixStr<URL_CAP> = FixStr::new();
            for i in 0..url_len { u.push_byte(*ptr.add(SHMO_URL + i)); }
            Some(u)
        } else { None };
        let secure = shm_read_u32(ptr, SHMO_FLAGS) & 1 != 0;

        let title_len = (shm_read_u32(ptr, SHMO_TITLE_LEN) as usize).min(128);
        page.title.clear();
        for i in 0..title_len { page.title.push_byte(*ptr.add(SHMO_TITLE + i)); }

        shm_read_lines(ptr, page);

        let link_count = (shm_read_u32(ptr, SHMO_LINK_CNT) as usize).min(MAX_LINKS_SHM);
        page.links.clear();
        for i in 0..link_count {
            let off = SHMO_LINKS + i * LINK_BYTES;
            let ll = (shm_read_u32(ptr, off) as usize).min(512);
            let mut link: FixStr<512> = FixStr::new();
            for j in 0..ll { link.push_byte(*ptr.add(off + 4 + j)); }
            page.links.push(link);
        }

        FetchedPage { status_msg, status_col, is_err, final_url, secure }
    }
}

unsafe fn shm_read_lines(ptr: *const u8, page: &mut PageContent) {
    unsafe {
        let line_count = (shm_read_u32(ptr, SHMO_LINE_CNT) as usize).min(MAX_LINES_SHM);
        page.lines.clear();
        for i in 0..line_count {
            let off = SHMO_LINES + i * LINE_BYTES;
            let mut line = RenderLine::empty();
            core::ptr::copy_nonoverlapping(ptr.add(off), line.text.as_mut_ptr(), LINE_BUF);
            line.len      = (shm_read_u32(ptr, off + LINE_BUF) as usize).min(LINE_BUF);
            line.color    = shm_read_u32(ptr, off + LINE_BUF + 4);
            line.link_idx = shm_read_u16(ptr, off + LINE_BUF + 8);
            page.lines.push(line);
        }
    }
}

// ── Draw helpers ───────────────────────────────────────────────────────────────

/// Filled rectangle with 1 px rounded corners.
fn rrect(win: GuiWindow, x: u32, y: u32, w: u32, h: u32, color: u32) {
    if w < 2 || h < 2 { return; }
    gui_fill_rect(win, x + 1, y, w - 2, h, color);
    gui_fill_rect(win, x, y + 1, w, h - 2, color);
}

/// Rounded box with a 1 px border.
fn rbox(win: GuiWindow, x: u32, y: u32, w: u32, h: u32, fill: u32, border: u32) {
    rrect(win, x, y, w, h, border);
    rrect(win, x + 1, y + 1, w - 2, h - 2, fill);
}

fn draw_button(win: GuiWindow, x: u32, y: u32, w: u32, h: u32, label: &str, enabled: bool) {
    let (bg, fg) = if enabled { (C_BTN_BG, C_BTN_FG) } else { (0xFF161B22, C_DIM) };
    rbox(win, x, y, w, h, bg, C_BTN_BORD);
    let text_w = label.len() as u32 * CHAR_W;
    let tx = x + w.saturating_sub(text_w) / 2;
    let ty = y + h.saturating_sub(16) / 2;
    gui_draw_text(win, tx, ty, fg, label);
}

/// Small padlock drawn from rectangles (the system font is ASCII-only).
fn draw_padlock(win: GuiWindow, x: u32, y: u32, color: u32) {
    gui_fill_rect(win, x + 2, y,     6, 2, color); // shackle top
    gui_fill_rect(win, x + 1, y + 1, 2, 5, color); // shackle sides
    gui_fill_rect(win, x + 7, y + 1, 2, 5, color);
    gui_fill_rect(win, x,     y + 5, 10, 8, color); // body
    gui_fill_rect(win, x + 4, y + 7, 2, 3, C_INPUT_BG); // keyhole
}

fn draw_toolbar(
    win: GuiWindow,
    url: &str,
    cursor: usize,
    url_focused: bool,
    select_all: bool,
    can_back: bool,
    can_fwd: bool,
    loading: bool,
    secure: bool,
) {
    let url_input_w = win.width.saturating_sub(BTN_URL_X + BTN_GO_W + 16);

    gui_fill_rect(win, 0, 0, win.width, TOOLBAR_H, C_PANEL);
    gui_fill_rect(win, 0, TOOLBAR_H, win.width, 1, C_BORDER);

    draw_button(win, BTN_BACK_X, BTN_Y, BTN_BACK_W, BTN_H, "<", can_back);
    draw_button(win, BTN_FWD_X,  BTN_Y, BTN_FWD_W,  BTN_H, ">", can_fwd);

    // URL bar
    let border_col = if url_focused { C_CURSOR } else { C_BTN_BORD };
    rbox(win, BTN_URL_X, BTN_Y, url_input_w, BTN_H, C_INPUT_BG, border_col);

    let mut text_x = BTN_URL_X + 10;
    if secure && !url_focused {
        draw_padlock(win, text_x, BTN_Y + 7, C_SECURE);
        text_x += 18;
    }
    let max_url_chars = (url_input_w.saturating_sub(text_x - BTN_URL_X + 10) / CHAR_W) as usize;
    let disp_start = if url.len() > max_url_chars { url.len() - max_url_chars } else { 0 };
    let disp = url.get(disp_start..).unwrap_or(url);
    let ty = BTN_Y + (BTN_H - 16) / 2;
    if url.is_empty() && !url_focused {
        gui_draw_text(win, text_x, ty, C_DIM, "Search or enter address");
    } else if !url_focused {
        // Dim the scheme, highlight host and path.
        let split = disp.find("://").map(|i| i + 3).unwrap_or(0);
        gui_draw_text(win, text_x, ty, C_DIM, &disp[..split]);
        gui_draw_text(win, text_x + split as u32 * CHAR_W, ty, C_INPUT_FG, &disp[split..]);
    } else if select_all {
        gui_fill_rect(win, text_x - 1, BTN_Y + 5, disp.len() as u32 * CHAR_W + 2, BTN_H - 10, 0xFF1F6FEB);
        gui_draw_text(win, text_x, ty, 0xFFFFFFFF, disp);
    } else {
        gui_draw_text(win, text_x, ty, C_INPUT_FG, disp);
        let cur_x = text_x + cursor.min(url.len()).saturating_sub(disp_start) as u32 * CHAR_W;
        gui_fill_rect(win, cur_x, BTN_Y + 6, 2, BTN_H - 12, C_CURSOR);
    }

    // Go / Stop button
    let go_x = BTN_URL_X + url_input_w + 8;
    if loading {
        rbox(win, go_x, BTN_Y, BTN_GO_W, BTN_H, 0xFF5A1D1D, 0xFFB62324);
        gui_draw_text(win, go_x + (BTN_GO_W - 4 * CHAR_W) / 2, ty, 0xFFFFC1C0, "Stop");
    } else {
        rbox(win, go_x, BTN_Y, BTN_GO_W, BTN_H, 0xFF1F6FEB, 0xFF388BFD);
        gui_draw_text(win, go_x + (BTN_GO_W - 2 * CHAR_W) / 2, ty, 0xFFFFFFFF, "Go");
    }
}

/// Indeterminate progress bar along the bottom edge of the toolbar.
fn draw_progress(win: GuiWindow, anim_tick: u32) {
    let seg = (win.width / 4).max(40);
    let span = win.width + seg;
    let pos = (anim_tick * 12) % span;
    let x0 = pos.saturating_sub(seg);
    let x1 = pos.min(win.width);
    gui_fill_rect(win, 0, TOOLBAR_H - 1, win.width, 2, C_BORDER);
    if x1 > x0 { gui_fill_rect(win, x0, TOOLBAR_H - 1, x1 - x0, 2, C_LINK); }
}

fn draw_content(win: GuiWindow, lines: &[RenderLine], scroll: usize, hover_line: Option<usize>) {
    let ch = content_h(win);
    gui_fill_rect(win, 0, CONTENT_Y, win.width, ch, C_BG);
    let vis = visible_lines(win);

    for row in 0..vis {
        let line_idx = scroll + row;
        if line_idx >= lines.len() { break; }
        let line = &lines[line_idx];
        let y = CONTENT_Y + 8 + row as u32 * LINE_H;

        let hovered = hover_line == Some(line_idx) && line.link_idx != 0xFFFF;
        let color = if hovered { C_LINK_HOV } else { line.color };

        if line.len > 0 {
            let text = line.as_str();
            gui_draw_text(win, PAD_X, y + 1, color, text);
            if line.color == C_H1 || line.color == C_H2 {
                // Faux bold for headings: overdraw one pixel to the right.
                gui_draw_text(win, PAD_X + 1, y + 1, color, text);
            }
            if line.link_idx != 0xFFFF {
                // Underline the link text (brighter when hovered), not the
                // indentation or list bullet in front of it.
                let ul = if hovered { C_LINK_HOV } else { 0xFF1F4A7A };
                let lead = text.len() - text.trim_start_matches(|c| c == ' ' || c == '*').len();
                let w = text.trim_end().len().saturating_sub(lead) as u32 * CHAR_W;
                gui_fill_rect(win, PAD_X + lead as u32 * CHAR_W, y + 16, w, 1, ul);
            }
        }
    }

    // Scrollbar
    if lines.len() > vis && vis > 0 {
        let track_x = win.width - 8;
        let track_h = ch.saturating_sub(8);
        let thumb_h = ((track_h as usize * vis / lines.len()) as u32).max(24).min(track_h);
        let max_scroll = lines.len() - vis;
        let thumb_y = CONTENT_Y + 4 + ((track_h - thumb_h) as usize * scroll.min(max_scroll) / max_scroll.max(1)) as u32;
        rrect(win, track_x, thumb_y, 5, thumb_h, C_SCROLL);
    }
}

fn draw_status(win: GuiWindow, status: &str, status_color: u32) {
    let sy = status_y(win);
    gui_fill_rect(win, 0, sy - 1, win.width, 1, C_BORDER);
    gui_fill_rect(win, 0, sy, win.width, STATUSBAR_H, C_PANEL);
    gui_draw_text(win, 12, sy + (STATUSBAR_H - 16) / 2, status_color, status);
}

// ── Number formatting ──────────────────────────────────────────────────────────

fn fmt_size(bytes: usize, buf: &mut [u8; 32]) -> &str {
    let mut len = 0usize;
    let (val, unit) = if bytes >= 1024 * 1024 {
        (bytes / 1024 / 1024, " MB")
    } else if bytes >= 1024 {
        (bytes / 1024, " KB")
    } else {
        (bytes, " B")
    };
    let mut tmp = [0u8; 16];
    let mut i = tmp.len();
    let mut v = val;
    if v == 0 { i -= 1; tmp[i] = b'0'; }
    while v > 0 { i -= 1; tmp[i] = b'0' + (v % 10) as u8; v /= 10; }
    for &b in &tmp[i..] { buf[len] = b; len += 1; }
    for &b in unit.as_bytes() { buf[len] = b; len += 1; }
    core::str::from_utf8(&buf[..len]).unwrap_or("?")
}

// ── Navigation history ─────────────────────────────────────────────────────────

const HIST_CAP: usize = 16;
const URL_CAP:  usize = 256;

struct NavHistory {
    entries: [[u8; URL_CAP]; HIST_CAP],
    lens:    [usize; HIST_CAP],
    count:   usize,
    pos:     usize,
}

impl NavHistory {
    fn new() -> Self {
        Self { entries: [[0u8; URL_CAP]; HIST_CAP], lens: [0usize; HIST_CAP], count: 0, pos: 0 }
    }

    fn push(&mut self, url: &str) {
        if self.pos + 1 < self.count { self.count = self.pos + 1; }
        if self.count >= HIST_CAP {
            for i in 0..HIST_CAP - 1 {
                self.entries[i] = self.entries[i + 1];
                self.lens[i] = self.lens[i + 1];
            }
            self.count = HIST_CAP - 1;
            if self.pos > 0 { self.pos -= 1; }
        }
        let idx = self.count;
        let n = url.len().min(URL_CAP);
        self.entries[idx][..n].copy_from_slice(&url.as_bytes()[..n]);
        self.lens[idx] = n;
        self.count += 1;
        self.pos = idx;
    }

    fn current(&self) -> &str {
        if self.count == 0 { return ""; }
        core::str::from_utf8(&self.entries[self.pos][..self.lens[self.pos]]).unwrap_or("")
    }

    fn can_back(&self) -> bool { self.pos > 0 }
    fn can_fwd(&self)  -> bool { self.pos + 1 < self.count }

    fn go_back(&mut self) -> &str {
        if self.can_back() { self.pos -= 1; }
        self.current()
    }

    fn go_fwd(&mut self) -> &str {
        if self.can_fwd() { self.pos += 1; }
        self.current()
    }
}

// ── Async fetch state ──────────────────────────────────────────────────────────

enum FetchState {
    Idle,
    Loading {
        pipe_r:   i32,   // read end; non-blocking EAGAIN until child done
        shm_id:   i32,   // SHM segment id (for detach)
        shm_ptr:  usize, // parent's virtual address of SHM
        anim_tick: u32,
    },
}

// ── Browser state ──────────────────────────────────────────────────────────────

struct Browser {
    win:         GuiWindow,
    url_bar:     FixStr<URL_CAP>,
    url_cursor:  usize,
    url_focused: bool,
    /// Whole URL selected: the next keystroke replaces it (Ctrl+L / click).
    url_select_all: bool,
    history:     NavHistory,
    page:        Option<PageContent>,
    scroll:      usize,
    hover_line:  Option<usize>,
    status:      FixStr<120>,
    status_col:  u32,
    dirty:       bool,
    fetch_state: FetchState,
    shm_key:     u32, // fixed SHM key for this browser instance
    /// Current page was fetched over HTTPS.
    secure:      bool,
}

impl Browser {
    fn new(win: GuiWindow) -> Self {
        let mut s = Self {
            win,
            url_bar:     FixStr::new(),
            url_cursor:  0,
            url_focused: true,
            url_select_all: false,
            history:     NavHistory::new(),
            page:        None,
            scroll:      0,
            hover_line:  None,
            status:      FixStr::new(),
            status_col:  C_STATUS_FG,
            dirty:       true,
            fetch_state: FetchState::Idle,
            shm_key:     getpid() ^ 0x4242_0000,
            secure:      false,
        };
        s.set_status("Type an address and press Enter  (http:// and https:// supported)", C_DIM);
        s
    }

    fn set_status(&mut self, msg: &str, color: u32) {
        self.status.clear();
        self.status.push_str(msg);
        self.status_col = color;
    }

    fn is_loading(&self) -> bool {
        matches!(self.fetch_state, FetchState::Loading { .. })
    }

    // Cancel an in-progress fetch (e.g. user clicked Stop).
    fn cancel_fetch(&mut self) {
        if let FetchState::Loading { pipe_r, shm_id: _, shm_ptr, .. } = self.fetch_state {
            fd_close(pipe_r);
            unsafe { shmdt(shm_ptr); }
            self.fetch_state = FetchState::Idle;
            self.set_status("Cancelled", C_WARN);
            self.dirty = true;
        }
    }

    // Start an async navigation to `url`.  If already loading, cancel first.
    fn start_navigate(&mut self, url: &str) {
        let url = url.trim();
        if url.is_empty() { return; }

        if self.is_loading() {
            self.cancel_fetch();
        }

        // Build full URL. Bare words without a dot become a search.
        let mut full: FixStr<512> = FixStr::new();
        let lower_has_scheme = url.len() >= 8 && (url[..7].eq_ignore_ascii_case("http://") || url[..8].eq_ignore_ascii_case("https://"));
        if lower_has_scheme {
            full.push_str(url);
        } else if !url.contains('.') && !url.contains(':') && !url.starts_with("localhost") || url.contains(' ') {
            full.push_str("https://lite.duckduckgo.com/lite/?q=");
            for b in url.bytes() {
                match b {
                    b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' => full.push_byte(b),
                    b' ' => full.push_byte(b'+'),
                    _ => {
                        const HEX: &[u8; 16] = b"0123456789ABCDEF";
                        full.push_byte(b'%'); full.push_byte(HEX[(b >> 4) as usize]); full.push_byte(HEX[(b & 15) as usize]);
                    }
                }
            }
        } else {
            full.push_str("http://");
            full.push_str(url);
        }
        let full_str = full.as_str();

        // Update URL bar
        self.url_bar.clear();
        self.url_bar.push_str(full_str);
        self.url_cursor = self.url_bar.len();
        self.url_focused = false;

        // Create / reuse SHM
        let shm_id = shmget(self.shm_key, SHM_SIZE as usize);
        if shm_id < 0 {
            self.set_status("Error: could not allocate shared memory", C_ERR);
            self.dirty = true;
            return;
        }

        let shm_ptr = unsafe { shmat(shm_id as u32) } as usize;
        if shm_ptr == 0 || shm_ptr as i64 == -1 {
            self.set_status("Error: could not map shared memory", C_ERR);
            self.dirty = true;
            return;
        }

        // Create pipe for done-signal
        let mut pipe_r: i32 = -1;
        let mut pipe_w: i32 = -1;
        if unsafe { os_pipe(&mut pipe_r as *mut i32, &mut pipe_w as *mut i32) } < 0 {
            unsafe { shmdt(shm_ptr); }
            self.set_status("Error: could not create pipe", C_ERR);
            self.dirty = true;
            return;
        }

        // Copy URL to a stack buffer before fork (so child has a self-contained copy)
        let mut url_buf = [0u8; 512];
        let ulen = full_str.len().min(511);
        url_buf[..ulen].copy_from_slice(&full_str.as_bytes()[..ulen]);

        // ── FORK ──────────────────────────────────────────────────────────────
        let child_pid = fork();

        if child_pid == 0 {
            // ── CHILD ────────────────────────────────────────────────────────
            fd_close(pipe_r);  // child doesn't read

            let child_url = core::str::from_utf8(&url_buf[..ulen]).unwrap_or("");
            let child_shm = unsafe { shmat(shm_id as u32) } as *mut u8;

            if child_shm.is_null() || child_shm as i64 == -1 {
                fd_write(pipe_w, &[2u8]);
                fd_close(pipe_w);
                exit(1);
            }

            load_into_shm(child_url, cols(self.win), child_shm);

            fd_write(pipe_w, &[1u8]);
            fd_close(pipe_w);
            unsafe { shmdt(child_shm as usize); }
            exit(0);
        }

        // ── PARENT ────────────────────────────────────────────────────────────
        if child_pid < 0 {
            fd_close(pipe_r);
            fd_close(pipe_w);
            unsafe { shmdt(shm_ptr); }
            self.set_status("Error: fork failed", C_ERR);
            self.dirty = true;
            return;
        }

        fd_close(pipe_w); // parent only reads
        set_nonblocking(pipe_r); // poll_fetch must not hold up the UI
        self.set_status("Loading...", C_WARN);
        self.fetch_state = FetchState::Loading {
            pipe_r,
            shm_id: shm_id as i32,
            shm_ptr,
            anim_tick: 0,
        };
        self.dirty = true;
    }

    // Called each frame.  Polls the pipe non-blocking; when child signals done,
    // reads the page from SHM and updates the browser display.
    fn poll_fetch(&mut self) {
        let (pipe_r, shm_id, shm_ptr) = match self.fetch_state {
            FetchState::Loading { pipe_r, shm_id, shm_ptr, ref mut anim_tick } => {
                *anim_tick += 1;
                if *anim_tick % 15 == 0 { self.dirty = true; } // animate status dots
                (pipe_r, shm_id, shm_ptr)
            }
            FetchState::Idle => return,
        };

        let mut sig = [0u8; 1];
        let n = fd_read(pipe_r, &mut sig);

        if n == -6 { return; } // EAGAIN: still loading

        // EOF (0) or received byte (1+): child finished or died
        fd_close(pipe_r);

        // Reuse the current page's buffers (see shm_read_page).
        let mut page = self.page.take().unwrap_or_else(|| PageContent {
            lines: Vec::new(), links: Vec::new(), title: FixStr::new(),
        });
        let fetched = unsafe { shm_read_page(shm_ptr as *const u8, &mut page) };
        unsafe { shmdt(shm_ptr); }

        let _ = shm_id; // SHM stays in kernel table; reused next fetch via same key

        if fetched.is_err {
            // Error page: the child left the full message in the lines.
            let cert_err = fetched.status_msg.as_str().starts_with(net::CERT_ERROR_PREFIX);
            let mut msg_lines: Vec<RenderLine> = Vec::new();
            for l in page.lines.drain(..) { msg_lines.push(l); }
            let clock_hint = msg_lines.iter().any(|l| l.as_str().contains("clock says"));
            if msg_lines.is_empty() {
                let mut l = RenderLine::empty();
                let m = fetched.status_msg.as_str();
                l.text[..m.len()].copy_from_slice(m.as_bytes());
                l.len = m.len();
                l.color = C_ERR;
                msg_lines.push(l);
            }
            page.links.clear();
            page.title.clear();
            let lines = &mut page.lines;
            let add = |lines: &mut Vec<RenderLine>, text: &str, color: u32| {
                let mut line = RenderLine::empty();
                let b = text.as_bytes();
                let n = b.len().min(LINE_BUF);
                line.text[..n].copy_from_slice(&b[..n]);
                line.len = n;
                line.color = color;
                lines.push(line);
            };
            add(lines, "", C_TEXT);
            add(lines, if cert_err { "Your connection is not secure" } else { "Cannot load page" }, C_H1);
            add(lines, "", C_TEXT);
            lines.extend(msg_lines);
            add(lines, "", C_TEXT);
            if cert_err {
                add(lines, "OxideBrowser checks every HTTPS site's certificate against a built-in list of", C_TEXT);
                add(lines, "trusted authorities. This one failed, so someone could be impersonating the site,", C_TEXT);
                add(lines, "and the page was not loaded.", C_TEXT);
                if clock_hint {
                    add(lines, "", C_TEXT);
                    add(lines, "If the clock date above is wrong, correct the computer's clock (CMOS/RTC).", C_WARN);
                }
            } else {
                add(lines, "Check the address, or try the http:// version of the site.", C_DIM);
            }
            self.secure = false;
        } else {
            if let Some(u) = &fetched.final_url {
                self.url_bar.clear();
                self.url_bar.push_str(u.as_str());
                self.url_cursor = self.url_bar.len();
            }
            let url_str = self.url_bar.as_str().to_owned();
            if self.history.current() != url_str { self.history.push(&url_str); }
            self.secure = fetched.secure;
        }
        self.page = Some(page);

        self.status = fetched.status_msg;
        self.status_col = fetched.status_col;
        self.scroll = 0;
        self.hover_line = None;
        self.fetch_state = FetchState::Idle;
        self.dirty = true;
    }

    fn redraw(&mut self) {
        let (lines, _links) = self.page.as_ref()
            .map(|p| (p.lines.as_slice(), p.links.as_slice()))
            .unwrap_or((&[], &[]));

        let (loading, anim_tick) = match &self.fetch_state {
            FetchState::Loading { anim_tick, .. } => (true, *anim_tick),
            FetchState::Idle => (false, 0),
        };

        // Animate status dots while loading
        let status_str: FixStr<120> = if loading {
            let dots = match (anim_tick / 15) % 4 { 0 => "   ", 1 => ".  ", 2 => ".. ", _ => "..." };
            let mut s: FixStr<120> = FixStr::new();
            s.push_str("Loading");
            s.push_str(dots);
            s.push_str("  ");
            s.push_str(&self.url_bar.as_str()[..self.url_bar.len().min(60)]);
            s
        } else {
            self.status
        };

        draw_toolbar(self.win, self.url_bar.as_str(), self.url_cursor,
                     self.url_focused, self.url_select_all, self.history.can_back(), self.history.can_fwd(),
                     loading, self.secure && !loading);
        draw_content(self.win, lines, self.scroll, self.hover_line);
        if loading { draw_progress(self.win, anim_tick); }
        draw_status(self.win, status_str.as_str(), if loading { C_WARN } else { self.status_col });
        gui_present(self.win);
    }

    fn scroll_down(&mut self) {
        if let Some(p) = &self.page {
            let max_scroll = p.lines.len().saturating_sub(visible_lines(self.win));
            if self.scroll < max_scroll {
                self.scroll = (self.scroll + 3).min(max_scroll);
                self.dirty = true;
            }
        }
    }

    fn scroll_up(&mut self) {
        if self.scroll > 0 {
            self.scroll = self.scroll.saturating_sub(3);
            self.dirty = true;
        }
    }

    fn page_down(&mut self) {
        if let Some(p) = &self.page {
            let max_scroll = p.lines.len().saturating_sub(visible_lines(self.win));
            self.scroll = (self.scroll + visible_lines(self.win)).min(max_scroll);
            self.dirty = true;
        }
    }

    fn page_up(&mut self) {
        self.scroll = self.scroll.saturating_sub(visible_lines(self.win));
        self.dirty = true;
    }

    fn handle_key(&mut self, k: u8) {
        if self.url_focused {
            if self.url_select_all {
                self.url_select_all = false;
                match k {
                    8 | 127 => { self.url_bar.clear(); self.url_cursor = 0; self.dirty = true; return; }
                    // Typing or pasting over a selected address replaces it.
                    c if (c >= 32 && c < 127) || c == 0x16 => { self.url_bar.clear(); self.url_cursor = 0; }
                    _ => {}
                }
            }
            match k {
                b'\r' | b'\n' => {
                    let url = self.url_bar.as_str().to_owned();
                    self.start_navigate(&url);
                }
                b'\x1b' => { self.url_focused = false; self.dirty = true; }
                8 | 127 => {
                    if self.url_cursor > 0 {
                        self.url_cursor -= 1;
                        self.url_bar.remove(self.url_cursor);
                        self.dirty = true;
                    }
                }
                // Ctrl+C / Ctrl+X: copy the address (cut clears it too).
                3 | 0x18 => {
                    clipboard_set(self.url_bar.as_str().as_bytes());
                    if k == 0x18 { self.url_bar.clear(); self.url_cursor = 0; self.dirty = true; }
                }
                // Ctrl+V: paste from the system clipboard (first line only).
                0x16 => {
                    let mut buf = [0u8; URL_CAP];
                    let n = clipboard_get(&mut buf);
                    for &c in buf[..n].iter().take_while(|&&c| c != b'\n' && c != b'\r') {
                        if c >= 32 && c < 127 && self.url_bar.len() < URL_CAP {
                            self.url_bar.insert(self.url_cursor, c);
                            self.url_cursor += 1;
                        }
                    }
                    self.dirty = true;
                }
                12 => { self.focus_url(); }
                c if c >= 32 && c < 127 => {
                    self.url_bar.insert(self.url_cursor, c);
                    self.url_cursor += 1;
                    self.dirty = true;
                }
                _ => {}
            }
        } else {
            match k {
                b'\x1b' => {}
                12 => { self.focus_url(); } // Ctrl-L
                8 | 127 => self.go_back(),
                b' ' => self.page_down(),
                _ => {}
            }
        }
    }

    fn handle_escape_seq(&mut self, seq: u8) {
        match seq {
            b'A' => self.scroll_up(),
            b'B' => self.scroll_down(),
            b'5' => self.page_up(),
            b'6' => self.page_down(),
            b'C' | b'D' if self.url_select_all => { self.url_select_all = false; self.dirty = true; }
            b'C' => {
                if self.url_focused && self.url_cursor < self.url_bar.len() {
                    self.url_cursor += 1; self.dirty = true;
                }
            }
            b'D' => {
                if self.url_focused && self.url_cursor > 0 {
                    self.url_cursor -= 1; self.dirty = true;
                }
            }
            _ => {}
        }
    }

    fn handle_mouse_click(&mut self, mx: u16, my: u16) {
        let x = mx as u32;
        let y = my as u32;

        let url_input_w = self.win.width.saturating_sub(BTN_URL_X + BTN_GO_W + 16);

        // URL bar
        if x >= BTN_URL_X && x < BTN_URL_X + url_input_w && y >= BTN_Y && y < BTN_Y + BTN_H {
            if self.url_focused {
                self.url_select_all = false;
            } else {
                self.focus_url();
            }
            return;
        }
        self.url_focused = false;
        self.url_select_all = false;

        // Back
        if x >= BTN_BACK_X && x < BTN_BACK_X + BTN_BACK_W && y >= BTN_Y && y < BTN_Y + BTN_H {
            if self.history.can_back() && !self.is_loading() {
                let url = self.history.go_back().to_owned();
                self.url_bar.clear(); self.url_bar.push_str(&url);
                self.url_cursor = self.url_bar.len();
                self.start_navigate(&url);
            }
            return;
        }

        // Forward
        if x >= BTN_FWD_X && x < BTN_FWD_X + BTN_FWD_W && y >= BTN_Y && y < BTN_Y + BTN_H {
            if self.history.can_fwd() && !self.is_loading() {
                let url = self.history.go_fwd().to_owned();
                self.url_bar.clear(); self.url_bar.push_str(&url);
                self.url_cursor = self.url_bar.len();
                self.start_navigate(&url);
            }
            return;
        }

        // Go / Stop button
        let go_x = BTN_URL_X + url_input_w + 8;
        if x >= go_x && x < go_x + BTN_GO_W && y >= BTN_Y && y < BTN_Y + BTN_H {
            if self.is_loading() {
                self.cancel_fetch();
            } else {
                let url = self.url_bar.as_str().to_owned();
                self.start_navigate(&url);
            }
            return;
        }

        // Click content area → follow link
        if let Some(row) = self.content_row(y).filter(|_| !self.is_loading()) {
            let line_idx = self.scroll + row as usize;
            if let Some(page) = &self.page {
                if line_idx < page.lines.len() {
                    let link_idx = page.lines[line_idx].link_idx;
                    if link_idx != 0xFFFF && (link_idx as usize) < page.links.len() {
                        let link_url = page.links[link_idx as usize].as_str().to_owned();
                        self.url_bar.clear();
                        self.url_bar.push_str(&link_url);
                        self.url_cursor = self.url_bar.len();
                        self.start_navigate(&link_url);
                        return;
                    }
                }
            }
        }

        self.dirty = true;
    }

    fn go_back(&mut self) {
        if self.history.can_back() && !self.is_loading() {
            let url = self.history.go_back().to_owned();
            self.url_bar.clear(); self.url_bar.push_str(&url);
            self.url_cursor = self.url_bar.len();
            self.start_navigate(&url);
        }
    }

    /// Focus the address bar with the whole URL selected.
    fn focus_url(&mut self) {
        self.url_focused = true;
        self.url_select_all = !self.url_bar.is_empty();
        self.url_cursor = self.url_bar.len();
        self.dirty = true;
    }

    /// Content row under window y-coordinate `y`, if inside the text area.
    fn content_row(&self, y: u32) -> Option<u32> {
        let top = CONTENT_Y + 8;
        if y < top || y >= CONTENT_Y + content_h(self.win) { return None; }
        let row = (y - top) / LINE_H;
        if (row as usize) < visible_lines(self.win) { Some(row) } else { None }
    }

    fn handle_mouse_move(&mut self, _mx: u16, my: u16) {
        let y = my as u32;
        if let Some(row) = self.content_row(y) {
            let line_idx = self.scroll + row as usize;
            let has_link = self.page.as_ref()
                .and_then(|p| p.lines.get(line_idx))
                .map(|l| l.link_idx != 0xFFFF)
                .unwrap_or(false);
            let new_hover = if has_link { Some(line_idx) } else { None };
            if new_hover != self.hover_line { self.hover_line = new_hover; self.dirty = true; }
        } else if self.hover_line.is_some() {
            self.hover_line = None; self.dirty = true;
        }
    }
}

// ── Home page ──────────────────────────────────────────────────────────────────

fn make_home_page() -> PageContent {
    let mut lines: Vec<RenderLine> = Vec::new();
    let mut links: Vec<FixStr<512>> = Vec::new();

    let mut add = |text: &str, color: u32, link: Option<&str>| {
        let mut line = RenderLine::empty();
        let n = text.len().min(LINE_BUF);
        line.text[..n].copy_from_slice(&text.as_bytes()[..n]);
        line.len = n;
        line.color = color;
        if let Some(url) = link {
            let mut u: FixStr<512> = FixStr::new();
            u.push_str(url);
            line.link_idx = links.len() as u16;
            links.push(u);
        }
        lines.push(line);
    };

    add("", C_TEXT, None);
    add("OxideBrowser", C_H1, None);
    add("A text-mode web browser for OxideOS - HTTP/1.1 and HTTPS (TLS 1.3)", C_H3, None);
    add("", C_TEXT, None);
    add("Try these text-friendly sites", C_H2, None);
    add("", C_TEXT, None);
    add("https://example.com", C_LINK, Some("https://example.com"));
    add("https://text.npr.org            NPR news, text only", C_LINK, Some("https://text.npr.org"));
    add("https://lite.cnn.com            CNN lite", C_LINK, Some("https://lite.cnn.com"));
    add("https://en.wikipedia.org/wiki/Operating_system", C_LINK, Some("https://en.wikipedia.org/wiki/Operating_system"));
    add("https://news.ycombinator.com    Hacker News", C_LINK, Some("https://news.ycombinator.com"));
    add("http://info.cern.ch             The first website (plain HTTP)", C_LINK, Some("http://info.cern.ch"));
    add("", C_TEXT, None);
    add("Typing words without a dot searches DuckDuckGo Lite.", C_TEXT, None);
    add("", C_TEXT, None);
    add("Keyboard", C_H2, None);
    add("", C_TEXT, None);
    add("Ctrl+L        Focus the address bar", C_TEXT, None);
    add("Up / Down     Scroll          PgUp / PgDn   Page", C_TEXT, None);
    add("Space         Page down       Backspace     Back", C_TEXT, None);
    add("", C_TEXT, None);
    add("Limitations", C_H2, None);
    add("", C_TEXT, None);
    add("* Text only: no images, CSS or JavaScript", C_TEXT, None);
    add("* HTTPS needs TLS 1.3; certificates are checked against built-in trusted roots", C_TEXT, None);
    add("* No compression, cookies or forms", C_TEXT, None);

    PageContent { lines, links, title: FixStr::new() }
}

// ── Entry point ────────────────────────────────────────────────────────────────

#[unsafe(no_mangle)]
pub extern "C" fn oxide_main() {
    let win = match gui_create("OxideBrowser", WIN_W, WIN_H) {
        Some(w) => w,
        None    => exit(1),
    };

    let mut browser = Browser::new(win);
    browser.page = Some(make_home_page());
    browser.dirty = true;

    browser.redraw();
    browser.dirty = false;

    loop {
        // Poll async fetch first (non-blocking).
        browser.poll_fetch();

        let Some(ev) = gui_poll_event(win) else {
            if browser.dirty {
                browser.redraw();
                browser.dirty = false;
            }
            sleep_ms(16);
            continue;
        };

        match ev.kind {
            GuiEvent::CLOSE => {
                if browser.is_loading() { browser.cancel_fetch(); }
                exit(0);
            }

            GuiEvent::KEY => {
                let k = ev.data[0];
                match k {
                    0x1B => {
                        sleep_ms(5);
                        if let Some(ev2) = gui_poll_event(win) {
                            if ev2.kind == GuiEvent::KEY && ev2.data[0] == b'[' {
                                sleep_ms(5);
                                if let Some(ev3) = gui_poll_event(win) {
                                    if ev3.kind == GuiEvent::KEY {
                                        let code = ev3.data[0];
                                        browser.handle_escape_seq(code);
                                        // `ESC [ 5 ~` / `ESC [ 6 ~`: drop the '~'.
                                        if matches!(code, b'0'..=b'9') {
                                            let _ = gui_poll_event(win);
                                        }
                                    }
                                }
                            } else if ev2.kind == GuiEvent::KEY {
                                match ev2.data[0] {
                                    b'b' | b'B' => {
                                        if browser.history.can_back() && !browser.is_loading() {
                                            let url = browser.history.go_back().to_owned();
                                            browser.url_bar.clear();
                                            browser.url_bar.push_str(&url);
                                            browser.url_cursor = browser.url_bar.len();
                                            browser.start_navigate(&url);
                                        }
                                    }
                                    b'f' | b'F' => {
                                        if browser.history.can_fwd() && !browser.is_loading() {
                                            let url = browser.history.go_fwd().to_owned();
                                            browser.url_bar.clear();
                                            browser.url_bar.push_str(&url);
                                            browser.url_cursor = browser.url_bar.len();
                                            browser.start_navigate(&url);
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        } else {
                            browser.handle_key(k);
                        }
                    }
                    _ => browser.handle_key(k),
                }
            }

            GuiEvent::MOUSE_BTN => {
                let x = u16::from_le_bytes([ev.data[0], ev.data[1]]);
                let y = u16::from_le_bytes([ev.data[2], ev.data[3]]);
                let pressed = ev.data[5] != 0;
                if pressed { browser.handle_mouse_click(x, y); }
            }

            GuiEvent::MOUSE_MOVE => {
                let x = u16::from_le_bytes([ev.data[0], ev.data[1]]);
                let y = u16::from_le_bytes([ev.data[2], ev.data[3]]);
                browser.handle_mouse_move(x, y);
            }

            _ => {}
        }

        if browser.dirty {
            browser.redraw();
            browser.dirty = false;
        }
    }
}
