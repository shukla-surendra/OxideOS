//! GUI terminal for OxideOS.
//!
//! In-kernel command console with RamFS integration.
//! Supports file commands: ls, cat, mkdir, touch, write, rm, pwd.

extern crate alloc;

use alloc::borrow::Cow;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::kernel::{keyboard, syscall, timer};
use crate::kernel::scheduler::{self, Pid};
use crate::kernel::fs::rootfs;

use super::fonts;
use super::graphics::Graphics;
use super::theme::{self, TITLE_H};
use super::window_manager::WindowManager;

// ── Layout constants ───────────────────────────────────────────────────────
const HISTORY_LIMIT:        usize = 160;
const COMMAND_HISTORY_LIMIT: usize = 32;
const INPUT_QUEUE_SIZE:     usize = 256;
const CHAR_WIDTH:   u64 = fonts::CHAR_W;
const LINE_HEIGHT:  u64 = 18;

// ── Special key events ─────────────────────────────────────────────────────
pub const EVENT_ARROW_UP:    u16 = 0x100;
pub const EVENT_ARROW_DOWN:  u16 = 0x101;
pub const EVENT_ARROW_LEFT:  u16 = 0x102;
pub const EVENT_ARROW_RIGHT: u16 = 0x103;
pub const EVENT_PAGE_UP:     u16 = 0x104;
pub const EVENT_PAGE_DOWN:   u16 = 0x105;
pub const EVENT_DELETE:      u16 = 0x106;
// Shift+arrow variants (used by notepad for selection)
pub const EVENT_SHIFT_UP:    u16 = 0x108;
pub const EVENT_SHIFT_DOWN:  u16 = 0x109;
pub const EVENT_SHIFT_LEFT:  u16 = 0x10A;
pub const EVENT_SHIFT_RIGHT: u16 = 0x10B;
// Clipboard shortcuts that don't collide with Ctrl+C (interrupt) — Ctrl+Shift+C/V.
pub const EVENT_COPY:  u16 = 0x110;
pub const EVENT_PASTE: u16 = 0x111;
pub const EVENT_SELECT_ALL: u16 = 0x112;

/// As if this key was pressed, for the window in front.
pub fn press(event: u16) { with_interrupts_disabled(|| unsafe { queue_event(event) }) }

const SCROLL_AMOUNT: usize = 5;

// ── Tab-completion word list ───────────────────────────────────────────────
const COMMANDS: &[&str] = &[
    "about", "bg", "cat", "cd", "clear", "cls", "diskinfo", "echo", "fg",
    "help", "history", "jobs", "kill", "ls", "mkdir", "pid",
    "ps", "pwd", "reboot", "record", "rm", "run", "sh", "shutdown", "sysinfo",
    "terminal", "ticks", "touch", "uptime", "version", "write",
];

/// Whether the shell would find a program of this name.
fn is_program(name: &str) -> bool {
    if name.is_empty() || crate::kernel::programs::find("sh").is_none() { return false; }
    let is_file = |path: &str| matches!(crate::kernel::fs::rootfs::stat(path), Some((false, ..)));
    if name.contains('/') { return name.starts_with('/') && is_file(name); }
    crate::kernel::programs::find(name).is_some()
        || ["/bin", "/usr/bin", "/sbin", "/usr/sbin", "/usr/local/bin"].iter().any(|d| is_file(&format!("{d}/{name}")))
}

// ── Input queue (interrupt-safe ring buffer) ───────────────────────────────
static mut INPUT_QUEUE: [u16; INPUT_QUEUE_SIZE] = [0; INPUT_QUEUE_SIZE];
static mut INPUT_HEAD: usize = 0;
static mut INPUT_TAIL: usize = 0;

fn with_interrupts_disabled<T>(f: impl FnOnce() -> T) -> T {
    let was_enabled = crate::kernel::cpu::irq_save();
    let result = f();
    crate::kernel::cpu::irq_restore(was_enabled);
    result
}

unsafe fn queue_event(event: u16) {
    let next_tail = (INPUT_TAIL + 1) % INPUT_QUEUE_SIZE;
    if next_tail != INPUT_HEAD {
        INPUT_QUEUE[INPUT_TAIL] = event;
        INPUT_TAIL = next_tail;
    }
}

fn dequeue_event() -> Option<u16> {
    with_interrupts_disabled(|| unsafe {
        if INPUT_HEAD == INPUT_TAIL { return None; }
        let event = INPUT_QUEUE[INPUT_HEAD];
        INPUT_HEAD = (INPUT_HEAD + 1) % INPUT_QUEUE_SIZE;
        Some(event)
    })
}

/// Push a VT100 cursor-key escape sequence (\x1B [ X) into the stdin ring
/// so a running user program (e.g. the shell) can handle arrow keys.
fn push_vt100(suffix: u8) {
    crate::kernel::stdin::push(0x1B);
    crate::kernel::stdin::push(b'[');
    crate::kernel::stdin::push(suffix);
}

/// The start of `text`, at most `most` bytes and never half a character.
fn cut(text: &str, most: usize) -> &str {
    let mut end = most.min(text.len());
    while !text.is_char_boundary(end) { end -= 1; }
    // Always something, so that wrapping gets on.
    if end == 0 { text.char_indices().nth(1).map_or(text, |(i, _)| &text[..i]) } else { &text[..end] }
}

/// Pick a colour for a terminal history line based on its prefix/content.
fn line_color(line: &str) -> u32 {
    if line.starts_with("[info]") || line.starts_with("[ok]") {
        0xFF4EC9B0  // teal
    } else if line.starts_with("[error]") || line.starts_with("error:") {
        0xFFF14C4C  // red
    } else if line.starts_with("[warn]") {
        0xFFDDBB00  // amber
    } else if line.starts_with("> ") {
        0xFF7FA08A  // dim green — echoed command
    } else if line.starts_with("  ") && !line.trim().is_empty() {
        0xFF888888  // medium gray — indented output / ls entries
    } else if line.starts_with("exited") || line.starts_with("spawned") {
        0xFF4EC9B0  // teal — process lifecycle
    } else if line.starts_with('[') && line.contains("] exited") {
        0xFF888888  // dim — background exit
    } else if line.starts_with("  ___") || line.starts_with(" / _")
           || line.starts_with("| |")  || line.starts_with(" \\___")
           || line.starts_with(" \\___")|| line.starts_with("| (_)")
           || line.starts_with(" \\___"){
        0xFF4EC9B0  // teal — ASCII art banner
    } else if line.is_empty() {
        0xFF0C0C0C  // background — blank lines
    } else {
        0xFFCCCCCC  // default: light gray
    }
}

unsafe fn terminal_key_callback(ch: u8) {
    let ctrl_shift = unsafe { keyboard::is_ctrl_pressed() && keyboard::is_shift_pressed() };
    let event = match ch {
        0x03 if ctrl_shift => EVENT_COPY,   // Ctrl+Shift+C
        0x16 if ctrl_shift => EVENT_PASTE,  // Ctrl+Shift+V
        _ => ch as u16,
    };
    unsafe { queue_event(event); }
}

/// Where the text area and visible history rows sit for a window, shared by
/// draw() and the mouse-selection hit test so both agree to the pixel.
struct TextLayout {
    text_x:     u64,
    text_top:   u64,
    text_right: u64,
    text_h:     u64,
    max_cols:   usize,
    /// First screen row holding history (1 while the scroll-back banner shows).
    banner_row: usize,
    /// Index into `history` of the first visible line.
    start_idx:  usize,
    /// Number of history rows on screen.
    avail_rows: usize,
}

const TOP:    u64 = 8;  // free above and below the text
const SB_W:   u64 = 6;  // scrollbar width
const MARGIN: u64 = 12; // left of the text

unsafe fn terminal_arrow_callback(key: keyboard::ArrowKey) {
    let shift = unsafe { keyboard::is_shift_pressed() };
    let event = match key {
        keyboard::ArrowKey::Up    => if shift { EVENT_SHIFT_UP    } else { EVENT_ARROW_UP    },
        keyboard::ArrowKey::Down  => if shift { EVENT_SHIFT_DOWN  } else { EVENT_ARROW_DOWN  },
        keyboard::ArrowKey::Left  => if shift { EVENT_SHIFT_LEFT  } else { EVENT_ARROW_LEFT  },
        keyboard::ArrowKey::Right => if shift { EVENT_SHIFT_RIGHT } else { EVENT_ARROW_RIGHT },
        keyboard::ArrowKey::PageUp   => EVENT_PAGE_UP,
        keyboard::ArrowKey::PageDown => EVENT_PAGE_DOWN,
        keyboard::ArrowKey::Delete   => EVENT_DELETE,
    };
    unsafe { queue_event(event); }
}

pub unsafe fn install_input_hooks() {
    keyboard::register_key_callback(terminal_key_callback);
    keyboard::register_arrow_key_callback(terminal_arrow_callback);
}

/// Pop one raw key event from the shared keyboard ring.
/// Returns the encoded event: plain chars as u16, arrow keys as 0x100+.
/// Other kernel GUI widgets (Notepad, etc.) call this when they are focused.
pub fn pop_key_event() -> Option<u16> {
    dequeue_event()
}

// ============================================================================
// TERMINAL APPLICATION
// ============================================================================

pub struct TerminalApp {
    window_id:        usize,
    history:          Vec<String>,
    /// Characters in a line, as last drawn.
    columns: core::cell::Cell<usize>,
    input:            String,
    /// Byte-index of the cursor within `input` (0 = before first char).
    cursor_pos:       usize,
    command_history:  Vec<String>,
    history_cursor:   Option<usize>,
    cwd:              String,
    /// True while a user program owns the terminal (fork/exec).
    passthrough_mode: bool,
    /// PID of the currently-running foreground program, if any.
    fg_pid:           Option<Pid>,
    /// Programs that Ctrl+Z stopped here.
    stopped:          Vec<Pid>,
    /// Characters typed while a program is running (for visual echo only).
    passthrough_input: String,
    /// The last line of the history is output that may go on.
    line_open:         bool,
    /// The start of a character or escape sequence whose rest is yet to come.
    unfinished:        Vec<u8>,
    /// Lines scrolled back from the bottom (0 = follow tail).
    scroll_offset:    usize,
    /// When true the compositor (userspace terminal) owns this window's content
    /// area. draw() becomes a no-op so it never overwrites compositor output.
    /// The kernel terminal stays as a fallback — if the userspace process exits
    /// this is cleared and the kernel terminal takes over automatically.
    compositor_mode:  bool,
    /// Lines dropped from the front of `history`; a line's sequence number is
    /// `trimmed + index`, which keeps the selection pinned as history scrolls.
    trimmed:          usize,
    /// Mouse selection as (line seq, column) anchor and moving end.
    sel_anchor:       Option<(usize, usize)>,
    sel_end:          Option<(usize, usize)>,
    /// True while the left button is held after pressing in the text area.
    selecting:        bool,
}

impl TerminalApp {
    pub fn new(window_id: usize) -> Self {
        let mut t = Self {
            window_id,
            history:          Vec::new(),
            columns:          core::cell::Cell::new(80),
            input:            String::new(),
            cursor_pos:       0,
            command_history:  Vec::new(),
            history_cursor:   None,
            cwd:              crate::kernel::accounts::session().map_or("/".into(), |s| s.home.clone()),
            passthrough_mode: false,
            fg_pid:           None,
            stopped:          Vec::new(),
            passthrough_input: String::new(),
            line_open:         false,
            unfinished:        Vec::new(),
            scroll_offset:    0,
            compositor_mode:  false,
            trimmed:          0,
            sel_anchor:       None,
            sel_end:          None,
            selecting:        false,
        };
        t.print_banner();
        t
    }

    /// Hand this window's content area over to the compositor.
    /// While enabled, draw() is suppressed so the compositor output is never
    /// overwritten. If the userspace process exits, on_task_exit() clears this
    /// automatically and the kernel terminal fallback takes over.
    pub fn set_compositor_mode(&mut self, enabled: bool) {
        self.compositor_mode = enabled;
    }

    pub fn is_compositor_mode(&self) -> bool {
        self.compositor_mode
    }

    /// Resolve a path relative to cwd.  Handles `..` and leading `/`.
    fn resolve_path(&self, input: &str) -> String {
        let base = if input.starts_with('/') {
            String::from(input)
        } else if self.cwd == "/" {
            format!("/{}", input)
        } else {
            format!("{}/{}", self.cwd.trim_end_matches('/'), input)
        };

        // Normalise `.` and `..` segments
        let mut parts: Vec<&str> = Vec::new();
        for seg in base.split('/') {
            match seg {
                "" | "." => {}
                ".." => { parts.pop(); }
                s    => parts.push(s),
            }
        }
        if parts.is_empty() {
            String::from("/")
        } else {
            format!("/{}", parts.join("/"))
        }
    }

    /// Returns `true` when path lives on the FAT disk (`/disk` or `/disk/…`).
    fn is_disk_path(path: &str) -> bool {
        path == "/disk" || path.starts_with("/disk/")
    }

    /// Read a FAT file and push its lines into the history buffer.
    fn cat_fat(&mut self, path: &str) {
        // fat::open expects raw bytes; strip "/disk" prefix for the driver
        let fat_path = if path.starts_with("/disk/") { &path[6..] }
                       else if path == "/disk"        { "" }
                       else                           { path };
        let fat_path_bytes = fat_path.as_bytes();

        let fd = unsafe { crate::kernel::fat::open(fat_path_bytes, 0) };
        if fd < 0 {
            self.push_line(&format!("cat: {}: no such file", path));
            return;
        }
        let fd = fd as i32;

        let mut all_data: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 512];
        loop {
            let n = unsafe { crate::kernel::fat::read_fd(fd, &mut chunk) };
            if n <= 0 { break; }
            all_data.extend_from_slice(&chunk[..n as usize]);
            if all_data.len() > 65536 { self.push_line("(truncated at 64 KB)"); break; }
        }
        unsafe { crate::kernel::fat::close(fd); }

        if all_data.is_empty() {
            self.push_line("(empty file)");
        } else {
            match core::str::from_utf8(&all_data) {
                Ok(text) => { for line in text.lines() { self.push_line(line); } }
                Err(_)   => { self.push_line(&format!("(binary, {} bytes)", all_data.len())); }
            }
        }
    }

    pub fn window_id(&self) -> usize { self.window_id }

    /// Called by the main loop when a task exits.
    /// Drains any remaining stdout and shows the exit status.
    pub fn on_task_exit(&mut self, pid: Pid, exit_code: i64) {
        let was_compositor_fg = self.compositor_mode && self.fg_pid == Some(pid);

        // Final drain of any buffered output
        self.poll_task_outputs();

        // Children of the program in front are its own business.
        let tell = !self.passthrough_mode || self.fg_pid == Some(pid);
        if self.fg_pid == Some(pid) {
            self.exit_passthrough();
        }
        if exit_code != 0 && tell {
            self.push_line(&format!("[pid {}] exited: {}", pid, exit_code));
        }

        // If the userspace terminal process died, hand the window back to the
        // kernel terminal so the user still has a working shell.
        if was_compositor_fg {
            self.compositor_mode = false;
            self.push_line("[info] Userspace terminal exited — kernel terminal active.");
            self.push_line("[info] Type 'run terminal' to relaunch, or use built-in commands.");
        }
    }

    /// Drain stdout from all running tasks into history. Returns true if any
    /// new output was flushed (so the caller can trigger a redraw).
    pub fn poll_task_outputs(&mut self) -> bool {
        let mut any = false;
        crate::kernel::scheduler::output_drain(|bytes| {
            self.push_output(bytes);
            any = true;
        });
        any
    }

    /// Attach a spawned process as the foreground program for this terminal.
    pub fn attach_foreground(&mut self, pid: Pid) { self.enter_passthrough(pid); }

    fn enter_passthrough(&mut self, pid: Pid) {
        // Every key typed at our own prompt also went to stdin. Without this the
        // program would read the command that started it as its first input.
        crate::kernel::stdin::clear();
        crate::kernel::tty::reset(); // the one before may have been stopped in the middle
        self.passthrough_mode  = true;
        self.fg_pid            = Some(pid);
        crate::kernel::tty::set_foreground(pid); // it is the first of a group of its own
        self.passthrough_input.clear();
    }

    fn exit_passthrough(&mut self) {
        self.passthrough_mode = false;
        self.fg_pid           = None;
        self.passthrough_input.clear();
    }

    /// Handle what was typed; to be called for the terminal in front only.
    pub fn process_pending_input(&mut self) -> bool {
        let mut changed = false;
        if let Some(pid) = self.fg_pid && self.passthrough_mode && scheduler::is_stopped_pid(pid) {
            self.exit_passthrough();
            self.stopped.push(pid);
            self.push_line(&format!("[pid {pid}] stopped; fg lets it go on, bg does so in the background"));
            changed = true;
        }
        while let Some(event) = dequeue_event() {
            if self.passthrough_mode {
                match event {
                    // Ctrl+C — kill foreground process
                    3 => {
                        if let Some(pid) = self.fg_pid {
                            crate::kernel::scheduler::kill_tree(pid);
                            self.push_line(&format!("[pid {}] killed (Ctrl+C)", pid));
                            self.exit_passthrough();
                            changed = true;
                        }
                    }
                    EVENT_COPY  => { self.copy_selection(); }
                    EVENT_SELECT_ALL => { self.select_all(); changed = true; }
                    // Paste goes to the running program's stdin.
                    EVENT_PASTE => { changed |= self.paste_to_program(); }
                    // Scroll history while program is running
                    EVENT_PAGE_UP => {
                        let max = self.history.len().saturating_sub(1);
                        self.scroll_offset = (self.scroll_offset + SCROLL_AMOUNT).min(max);
                        changed = true;
                    }
                    EVENT_PAGE_DOWN => {
                        self.scroll_offset = self.scroll_offset.saturating_sub(SCROLL_AMOUNT);
                        changed = true;
                    }
                    // Arrow keys → push VT100 escape sequence into stdin for the running program
                    EVENT_ARROW_UP    => { push_vt100(b'A'); }
                    EVENT_ARROW_DOWN  => { push_vt100(b'B'); }
                    EVENT_ARROW_RIGHT => { push_vt100(b'C'); }
                    EVENT_ARROW_LEFT  => { push_vt100(b'D'); }
                    // Backspace: remove last char from echo buffer (key already in stdin)
                    8 => {
                        self.passthrough_input.pop();
                        changed = true;
                    }
                    // Enter: the line becomes part of the output, as on any terminal
                    10 | 13 => {
                        let mut line = core::mem::take(&mut self.passthrough_input);
                        line.push('\n');
                        if crate::kernel::tty::shows_typing() { self.push_output(line.as_bytes()); }
                        changed = true;
                    }
                    // Printable chars: append to echo buffer for display
                    32..=126 => {
                        self.passthrough_input.push(event as u8 as char);
                        changed = true;
                    }
                    _ => {}
                }
            } else {
                changed |= self.handle_event(event);
            }
        }
        changed
    }

    // ── Drawing ─────────────────────────────────────────────────────────────
    //
    // Layout (top → bottom inside the WM window):
    //   [Title bar — drawn by WindowManager]
    //   [Status bar  18px] — brand name left, uptime right
    //   [1px separator]
    //   [History lines …] — scrollable, newest at bottom
    //   [Prompt + input  ]  — last row, no box
    //
    // A 6px scrollbar track lives on the right edge of the text area.
    // A 2px focus accent runs on the left edge.

    pub fn draw(&self, graphics: &Graphics, wm: &WindowManager) {
        // Compositor owns this window's content — never overwrite it.
        if self.compositor_mode { return; }
        if !wm.is_window_visible(self.window_id) { return; }
        let Some(window) = wm.get_window(self.window_id) else { return; };

        let is_focused = wm.get_focused() == Some(self.window_id);
        let (cx, cw) = (window.x, window.width);

        const BG:        u32 = 0xFF14151A;
        const C_USER:    u32 = 0xFF6FD08C; // user@host
        const C_CWD_COL: u32 = 0xFF6FB6E8; // path
        const C_DIM:     u32 = theme::FAINT;
        const C_INPUT:   u32 = theme::TEXT; // typed text
        let c_cursor = theme::accent_light();

        let lay      = self.layout(window.x, window.y, window.width, window.height);
        self.columns.set(lay.max_cols);
        let text_top = lay.text_top;
        let text_h   = lay.text_h;
        graphics.fill_rect(cx, window.y + TITLE_H, cw, window.height.saturating_sub(TITLE_H), BG);

        // Usable text column metrics
        let text_x   = lay.text_x;
        let max_cols = lay.max_cols;

        let total_rows   = (text_h / LINE_HEIGHT).max(2) as usize;
        let history_rows = total_rows.saturating_sub(1); // last row = prompt

        // ── Scroll-back banner ────────────────────────────────────────────
        let banner_row = lay.banner_row;
        if self.scroll_offset > 0 {
            let above = self.history.len()
                .saturating_sub(history_rows + self.scroll_offset);
            let msg = format!(" \u{2191} {} lines above  (PgDn to scroll down) ",
                              above + self.scroll_offset);
            graphics.fill_rect(cx, text_top, cw.saturating_sub(SB_W), LINE_HEIGHT, theme::PANEL);
            let d = if msg.len() > max_cols { cut(&msg, max_cols) } else { msg.as_str() };
            fonts::mono(graphics, text_x, text_top + 2, d, theme::DIM);
        }

        // ── History ───────────────────────────────────────────────────────
        let avail_rows = lay.avail_rows;
        let start_idx  = lay.start_idx;
        let selection  = self.selection_range();

        for (i, line) in self.history.iter().skip(start_idx).take(avail_rows).enumerate() {
            let row = banner_row + i;
            let y   = text_top + row as u64 * LINE_HEIGHT + 2;
            // Selection highlight behind the text.
            if let Some(((sl, sc), (el, ec))) = selection {
                let seq = self.trimmed + start_idx + i;
                if seq >= sl && seq <= el {
                    let from = if seq == sl { sc } else { 0 };
                    // Lines fully inside a multi-line selection show one extra
                    // cell for the newline, as most terminals do.
                    let to = if seq == el { ec } else { line.len() + 1 };
                    let to = to.min(max_cols);
                    if to > from {
                        graphics.fill_rect(text_x + from as u64 * CHAR_WIDTH, y - 1,
                                           (to - from) as u64 * CHAR_WIDTH, LINE_HEIGHT,
                                           theme::selected());
                    }
                }
            }
            let col = line_color(line);
            let d   = if line.len() > max_cols { cut(line, max_cols) } else { line.as_str() };
            fonts::mono(graphics, text_x, y, d, col);
        }

        // ── Scrollbar thumb ───────────────────────────────────────────────
        if self.history.len() > history_rows {
            let total      = self.history.len() as u64;
            let vis        = history_rows as u64;
            let thumb_h    = (text_h * vis / total).max(12).min(text_h);
            let scroll_max = total.saturating_sub(vis);
            let at_bottom  = scroll_max.saturating_sub(self.scroll_offset as u64);
            let thumb_top  = if scroll_max > 0 {
                text_top + (text_h - thumb_h) * at_bottom / scroll_max
            } else {
                text_top + text_h - thumb_h
            };
            graphics.fill_rect(cx + cw - SB_W - 2, thumb_top, SB_W - 2, thumb_h, theme::BUTTON_ON);
        }

        // ── Prompt / input: right after the output ────────────────────────
        let shown = (self.history.len() - start_idx).min(avail_rows);
        let prompt_row_y = text_top + (banner_row + shown) as u64 * LINE_HEIGHT + 2;

        if self.passthrough_mode {
            // A program owns stdin. What is typed goes on where its output ends, unless
            // the program shows that itself or wants it hidden, as for a password.
            let open = self.history.last().filter(|l| self.line_open && shown > 0 && l.len() < max_cols);
            let label_len = open.map_or(0, |l| l.len());
            let prompt_row_y = if open.is_some() { prompt_row_y - LINE_HEIGHT } else { prompt_row_y };

            let echo_x    = text_x + label_len as u64 * CHAR_WIDTH;
            let avail     = max_cols.saturating_sub(label_len);
            let raw       = if crate::kernel::tty::shows_typing() { self.passthrough_input.as_str() } else { "" };
            let eo        = raw.len().saturating_sub(avail);
            let vis_echo  = &raw[eo..];
            fonts::mono(graphics, echo_x, prompt_row_y, vis_echo, C_INPUT);

            // Thin I-beam cursor at end of echo
            if is_focused {
                let cur_x = echo_x + vis_echo.len() as u64 * CHAR_WIDTH;
                graphics.fill_rect(cur_x, prompt_row_y - 1, 2, LINE_HEIGHT, C_USER);
            }
        } else {
            // ── Bash-style multi-colour prompt: oxide : path $ ─────────────
            let who = crate::kernel::accounts::session();
            let short_cwd = if self.cwd.is_empty() || who.is_some_and(|w| self.cwd == w.home) {
                "~"
            } else if self.cwd == "/" {
                "/"
            } else {
                self.cwd.trim_end_matches('/')
            };

            let mut px = text_x;

            // "oxide@os" in green (Ubuntu-style user@host)
            let user = format!("{}@os", who.map_or("oxide", |w| &w.name));
            fonts::mono(graphics, px, prompt_row_y, &user, C_USER);
            px += user.len() as u64 * CHAR_WIDTH;

            // ":" in dim
            fonts::mono(graphics, px, prompt_row_y, ":", C_DIM);
            px += CHAR_WIDTH;

            // path in cyan
            fonts::mono(graphics, px, prompt_row_y, short_cwd, C_CWD_COL);
            px += short_cwd.len() as u64 * CHAR_WIDTH;

            // "$ " in white
            fonts::mono(graphics, px, prompt_row_y, "$ ", 0xFFFFFFFF);
            px += 2 * CHAR_WIDTH;

            let prompt_cols = user.len() + 1 + short_cwd.len() + 2;
            let avail_input = max_cols.saturating_sub(prompt_cols);

            // Scroll window so cursor stays visible
            let win_start = if self.cursor_pos > avail_input {
                self.cursor_pos - avail_input
            } else {
                0
            };
            let win_start = {
                let mut s = win_start;
                while s > 0 && !self.input.is_char_boundary(s) { s -= 1; }
                s
            };
            let vis_slice: &str = &self.input[win_start..];
            let display: &str = if vis_slice.len() > avail_input {
                &vis_slice[..avail_input]
            } else {
                vis_slice
            };

            fonts::mono(graphics, px, prompt_row_y, display, C_INPUT);

            // Block cursor
            if is_focused {
                let chars_before = self.cursor_pos.saturating_sub(win_start);
                let cur_x        = px + chars_before as u64 * CHAR_WIDTH;
                graphics.fill_rect(cur_x, prompt_row_y - 1, CHAR_WIDTH, LINE_HEIGHT, c_cursor);
                // Char under cursor in BG so it stays readable
                if let Some(ch) = self.input[self.cursor_pos..].chars().next() {
                    let mut buf = [0u8; 4];
                    let s = ch.encode_utf8(&mut buf);
                    fonts::mono(graphics, cur_x, prompt_row_y, s, BG);
                }
            }
        }
    }

    // ── Input handling ───────────────────────────────────────────────────────

    fn handle_event(&mut self, event: u16) -> bool {
        match event {
            EVENT_ARROW_UP    => self.history_up(),
            EVENT_ARROW_DOWN  => self.history_down(),
            EVENT_ARROW_LEFT  => {
                if self.cursor_pos > 0 {
                    // Step back one UTF-8 character boundary
                    self.cursor_pos -= 1;
                    while self.cursor_pos > 0
                        && !self.input.is_char_boundary(self.cursor_pos)
                    {
                        self.cursor_pos -= 1;
                    }
                    true
                } else {
                    false
                }
            }
            EVENT_ARROW_RIGHT => {
                if self.cursor_pos < self.input.len() {
                    self.cursor_pos += 1;
                    while self.cursor_pos < self.input.len()
                        && !self.input.is_char_boundary(self.cursor_pos)
                    {
                        self.cursor_pos += 1;
                    }
                    true
                } else {
                    false
                }
            }
            EVENT_PAGE_UP     => {
                let max_scroll = self.history.len().saturating_sub(1);
                self.scroll_offset = (self.scroll_offset + SCROLL_AMOUNT).min(max_scroll);
                true
            }
            EVENT_PAGE_DOWN   => {
                self.scroll_offset = self.scroll_offset.saturating_sub(SCROLL_AMOUNT);
                true
            }
            EVENT_COPY        => { self.copy_selection(); false }
            EVENT_SELECT_ALL  => { self.select_all(); true }
            EVENT_PASTE       => self.paste_to_input(),
            // Plain Ctrl+V also pastes in the built-in shell (there is no
            // program here that would want a literal ^V).
            0x16              => self.paste_to_input(),
            EVENT_DELETE      => false,
            _                 => self.handle_key(event as u8),
        }
    }

    fn handle_key(&mut self, ch: u8) -> bool {
        match ch {
            8 => {
                // Backspace: delete char before cursor
                if self.cursor_pos > 0 {
                    self.history_cursor = None;
                    // Find the start of the char just before cursor_pos
                    let mut start = self.cursor_pos - 1;
                    while start > 0 && !self.input.is_char_boundary(start) {
                        start -= 1;
                    }
                    self.input.drain(start..self.cursor_pos);
                    self.cursor_pos = start;
                }
                true
            }
            b'\n' | b'\r' => { self.submit_command(); true }
            b'\t'         => self.autocomplete(),
            32..=126      => {
                self.history_cursor = None;
                self.input.insert(self.cursor_pos, ch as char);
                self.cursor_pos += 1;
                true
            }
            _ => false,
        }
    }

    fn print_banner(&mut self) {
        self.push_line("");
        self.push_line("[info] Type 'help' for commands  |  Tab to complete  |  PgUp/PgDn to scroll");
        self.push_line("[info] Run programs with: run <name>   List programs: run");
        self.push_line("");
    }

    fn submit_command(&mut self) {
        let command = String::from(self.input.trim());
        self.push_line(&format!("> {}", self.input));
        self.input.clear();
        self.cursor_pos    = 0;
        self.history_cursor = None;
        if command.is_empty() { return; }
        self.record_command(&command);
        self.execute_command(&command);
    }

    // ── Command dispatcher ────────────────────────────────────────────────────

    fn execute_command(&mut self, command: &str) {
        let mut parts = command.split_whitespace();
        let Some(name) = parts.next() else { return; };

        match name {
            // ── Filesystem commands ──────────────────────────────────────────

            "cd" => {
                let home = crate::kernel::accounts::session().map_or("/", |s| &s.home[..]);
                let target = parts.next().unwrap_or(home);
                let resolved = self.resolve_path(target);

                if resolved == "/" {
                    self.cwd = String::from("/");
                } else if Self::is_disk_path(&resolved) {
                    if !crate::kernel::ata::is_present() {
                        self.push_line("cd: no disk attached");
                    } else {
                        // Check if the resolved path is a real FAT directory.
                        let path_bytes = resolved.as_bytes();
                        let ok = if resolved == "/disk" || resolved == "/disk/" {
                            true
                        } else {
                            unsafe { crate::kernel::fat::resolve_dir(path_bytes).is_some() }
                        };
                        if ok {
                            let mut cwd = resolved;
                            if !cwd.ends_with('/') { cwd.push('/'); }
                            self.cwd = cwd;
                        } else {
                            self.push_line(&format!("cd: {}: no such directory", target));
                        }
                    }
                } else {
                    let found = rootfs::is_dir(&resolved);
                    if found {
                        self.cwd = resolved;
                    } else {
                        self.push_line(&format!("cd: {}: no such directory", target));
                    }
                }
            }

            "ls" => {
                let arg = parts.next();
                let path = match arg {
                    Some(p) => self.resolve_path(p),
                    None    => self.cwd.clone(),
                };

                if Self::is_disk_path(&path) {
                    if !crate::kernel::ata::is_present() {
                        self.push_line("ls: no disk attached");
                    } else {
                        // Resolve to a DirLoc (root or subdir).
                        let dir_loc = unsafe {
                            crate::kernel::fat::resolve_dir(path.as_bytes())
                        };
                        match dir_loc {
                            None => self.push_line("ls: no such directory"),
                            Some(loc) => {
                                let entries = unsafe { crate::kernel::fat::list_dir(loc) };
                                if entries.is_empty() {
                                    self.push_line("(empty directory)");
                                } else {
                                    for (name, is_dir) in &entries {
                                        let suffix = if *is_dir { "/" } else { "" };
                                        self.push_line(&format!("  {}{}", name, suffix));
                                    }
                                    self.push_line(&format!("  ({} entries)", entries.len()));
                                }
                            }
                        }
                    }
                } else {
                    match rootfs::list(&path) {
                        Some(entries) if entries.is_empty() => self.push_line("(empty directory)"),
                        Some(entries) => {
                            for (name, is_dir) in &entries {
                                let suffix = if *is_dir { "/" } else { "" };
                                self.push_line(&format!("  {}{}", name, suffix));
                            }
                            self.push_line(&format!("  ({} entries)", entries.len()));
                        }
                        None => self.push_line("ls: no such directory"),
                    }
                }
            }

            "cat" => {
                match parts.next() {
                    None => self.push_line("usage: cat <path>"),
                    Some(arg) => {
                        let path = self.resolve_path(arg);

                        if Self::is_disk_path(&path) {
                            self.cat_fat(&path);
                        } else {
                            let result = rootfs::read(&path);
                            match result {
                                None => self.push_line("cat: no such file, or not yours to read"),
                                Some(data) => {
                                    if data.is_empty() {
                                        self.push_line("(empty file)");
                                    } else {
                                        match core::str::from_utf8(&data) {
                                            Ok(text) => { for line in text.lines() { self.push_line(line); } }
                                            Err(_)   => { self.push_line(&format!("(binary, {} bytes)", data.len())); }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            "mkdir" => {
                match parts.next() {
                    None     => self.push_line("usage: mkdir <path>"),
                    Some(arg) => {
                        let path = self.resolve_path(arg);
                        if Self::is_disk_path(&path) {
                            if !crate::kernel::proc::ids::is_owner() {
                                self.push_line("mkdir: only the computer's owner may do that");
                            } else if !crate::kernel::ata::is_present() {
                                self.push_line("mkdir: no disk attached");
                            } else {
                                let r = unsafe { crate::kernel::fat::mkdir(path.as_bytes()) };
                                match r {
                                    0  => self.push_line("directory created"),
                                    -28 => self.push_line("mkdir: disk full"),
                                    _  => self.push_line("mkdir: failed"),
                                }
                            }
                        } else {
                            match rootfs::mkdir(&path) {
                                Ok(())   => self.push_line("directory created"),
                                Err(-17) => self.push_line("mkdir: already exists"),
                                Err(-28) => self.push_line("mkdir: disk full"),
                                Err(_)   => self.push_line("mkdir: failed (bad path, or not allowed?)"),
                            }
                        }
                    }
                }
            }

            "touch" => {
                match parts.next() {
                    None      => self.push_line("usage: touch <path>"),
                    Some(arg) => {
                        let path = self.resolve_path(arg);
                        match rootfs::touch(&path) {
                            Ok(())   => self.push_line("file created"),
                            Err(-28) => self.push_line("touch: disk full"),
                            Err(_)   => self.push_line("touch: failed (bad path, or not allowed?)"),
                        }
                    }
                }
            }

            "write" => {
                // write <path> <content...>
                let rest = command.strip_prefix("write").unwrap_or("").trim_start();
                let (raw_path, content) = if let Some(sp) = rest.find(' ') {
                    (&rest[..sp], rest[sp + 1..].trim_start())
                } else {
                    (rest, "")
                };
                if raw_path.is_empty() {
                    self.push_line("usage: write <path> <content>");
                } else {
                    let path = self.resolve_path(raw_path);
                    let mut data: Vec<u8> = Vec::from(content.as_bytes());
                    data.push(b'\n');
                    match rootfs::write(&path, &data) {
                        Ok(())   => self.push_line(&format!("wrote {} bytes to {}", data.len(), path)),
                        Err(-28) => self.push_line("write: disk full"),
                        Err(_)   => self.push_line("write: failed"),
                    }
                }
            }

            "rm" => {
                match parts.next() {
                    None      => self.push_line("usage: rm <path>"),
                    Some(arg) => {
                        let path = self.resolve_path(arg);
                        match rootfs::remove(&path) {
                            Ok(())   => self.push_line("removed"),
                            Err(-21) => self.push_line("rm: is a directory"),
                            Err(-2)  => self.push_line("rm: no such file"),
                            Err(_)   => self.push_line("rm: failed"),
                        }
                    }
                }
            }

            "pwd" => self.push_line(&self.cwd.clone()),

            // ── System commands ──────────────────────────────────────────────
            "help" => {
                self.push_line("Filesystem:");
                self.push_line("  ls [path]          - list directory");
                self.push_line("  cd <path>          - change directory");
                self.push_line("  cat <path>         - print file");
                self.push_line("  mkdir <path>       - create directory");
                self.push_line("  touch <path>       - create empty file");
                self.push_line("  write <path> <txt> - write text to file");
                self.push_line("  rm <path>          - remove file");
                self.push_line("  pwd                - print working dir");
                self.push_line("Disk:");
                self.push_line("  ls /disk/          - list FAT16 contents");
                self.push_line("  ls /store/         - list persistent records");
                self.push_line("  cat /store/42      - read record 42");
                self.push_line("  diskinfo           - show all disk/mount info");
                self.push_line("  record list        - list record IDs");
                self.push_line("  record read <id>   - read record");
                self.push_line("  record write <id> <data>");
                self.push_line("  record delete <id>");
                self.push_line("System:");
                self.push_line("  ticks   - timer ticks");
                self.push_line("  uptime  - uptime in ms");
                self.push_line("  pid     - kernel PID");
                self.push_line("  sysinfo - memory & uptime");
                self.push_line("  echo <text>");
                self.push_line("  clear | cls | history | version | about");
                self.push_line("Programs:");
                self.push_line("  pkg install <name> - install a program, such as firefox");
                self.push_line("  <name> <arguments> - run a program, also installed ones");
                self.push_line("  run <name>         - spawn (foreground)");
                self.push_line("  run <name> &       - spawn (background)");
                self.push_line("  run                - list programs");
                self.push_line("  sh                 - launch userspace shell");
                self.push_line("  sh &               - shell in background");
                self.push_line("  ps                 - show all tasks");
                self.push_line("  kill <pid>         - terminate a task");
                self.push_line("  jobs | fg | bg     - programs stopped with Ctrl+Z");
                self.push_line("Navigation:");
                self.push_line("  Left/Right         - move cursor in input");
                self.push_line("  PgUp/PgDn          - scroll history");
                self.push_line("  Ctrl+C             - kill foreground program");
                self.push_line("  Ctrl+Z             - stop it for now");
            }

            "clear" | "cls" => self.history.clear(),

            "echo" => {
                let text = command.strip_prefix("echo").unwrap_or("").trim_start();
                self.push_line(text);
            }

            "ticks" => {
                let t = unsafe { timer::get_ticks() };
                self.push_line(&format!("ticks: {}", t));
            }

            "uptime" => {
                let t = unsafe { timer::get_ticks() };
                self.push_line(&format!("uptime: {} ms", t * 10));
            }

            "pid" => {
                let r = unsafe {
                    syscall::handle_syscall(syscall::Syscall::GetPid as u64, 0, 0, 0, 0, 0)
                };
                self.push_line(&format!("pid: {}", r.value));
            }

            "sysinfo" => {
                let info = syscall::snapshot_system_info();
                self.push_line("system:");
                self.push_line(&format!("  uptime:  {} ms",   info.uptime_ms));
                self.push_line(&format!("  total:   {} MB",   info.total_memory / 1024 / 1024));
                self.push_line(&format!("  free:    {} MB",   info.free_memory  / 1024 / 1024));
                self.push_line(&format!("  procs:   {}",      info.process_count));
            }

            "history" => {
                if self.command_history.is_empty() {
                    self.push_line("history: empty");
                } else {
                    let start = self.command_history.len().saturating_sub(10);
                    // Collect first to avoid simultaneous immutable + mutable borrow of self
                    let lines: Vec<String> = self.command_history.iter()
                        .enumerate()
                        .skip(start)
                        .map(|(i, entry)| format!("  {:02}: {}", i + 1, entry))
                        .collect();
                    for line in &lines {
                        self.push_line(line);
                    }
                }
            }

            "version" => {
                self.push_line("OxideOS v0.1.0-dev");
                self.push_line("Built with Rust (no_std), Limine bootloader");
            }

            "about" => {
                self.push_line("OxideOS — a Rust operating system");
                self.push_line("Features: VFS, RamFS, FAT16, pipes, IPC, GUI");
                self.push_line("Type 'help' for available commands.");
            }

            "shutdown" | "poweroff" => {
                self.push_line("Shutting down...");
                crate::kernel::shutdown::request(false);
            }

            "reboot" => {
                self.push_line("Rebooting...");
                crate::kernel::shutdown::request(true);
            }

            "run" => {
                let name = parts.next().unwrap_or("");
                if name.is_empty() {
                    self.push_line("usage: run <program or /path> [&]");
                    self.push_line("programs:");
                    for n in crate::kernel::programs::NAMES {
                        self.push_line(&format!("  {}", n));
                    }
                    return;
                }
                // Check for background `&` token
                let background = parts.next().map(|t| t.trim()) == Some("&");
                // One of the kernel's, or a file.
                let file = || name.contains('/').then(|| crate::kernel::fs::rootfs::read(name)).flatten().map(Cow::from);
                match crate::kernel::programs::find(name).map(Cow::from).or_else(file) {
                    None => self.push_line(&format!("run: unknown program '{}'", name)),
                    Some(code) => {
                        match unsafe { crate::kernel::scheduler::spawn(&code, name) } {
                            Ok(pid) => {
                                if background {
                                    self.push_line(&format!("spawned '{}' (pid {}) [background]", name, pid));
                                } else {
                                    self.push_line(&format!("spawned '{}' (pid {})", name, pid));
                                    self.enter_passthrough(pid);
                                }
                            }
                            Err(e)  => self.push_line(&format!("run: {}", e)),
                        }
                    }
                }
            }

            "sh" => {
                // `sh &` runs the shell in background (output drains to history)
                let background = parts.next().map(|t| t.trim()) == Some("&");
                match crate::kernel::programs::find("sh") {
                    None => self.push_line("sh: not available"),
                    Some(code) => {
                        match unsafe { crate::kernel::scheduler::spawn(code, "sh") } {
                            Ok(pid) => {
                                if background {
                                    self.push_line(&format!("spawned 'sh' (pid {}) [background]", pid));
                                } else {
                                    self.push_line(&format!("spawned 'sh' (pid {})", pid));
                                    self.enter_passthrough(pid);
                                }
                            }
                            Err(e) => self.push_line(&format!("sh: {}", e)),
                        }
                    }
                }
            }

            "ps" => {
                use crate::kernel::scheduler::TaskState;
                let infos = crate::kernel::scheduler::task_infos();
                let mut any = false;
                for info in &infos {
                    if matches!(info.state, TaskState::Empty) { continue; }
                    let name = core::str::from_utf8(&info.name[..info.name_len]).unwrap_or("?");
                    let state_str = match info.state {
                        TaskState::Empty              => continue,
                        TaskState::Ready              => "ready",
                        TaskState::Running            => "running",
                        TaskState::Sleeping(_)        => "sleeping",
                        TaskState::Waiting(_)         => "waiting",
                        TaskState::WaitingForMsg(_,_) => "ipc-wait",
                        TaskState::Dead(_)            => "dead",
                        TaskState::Futex(..) | TaskState::Event(_) | TaskState::ThreadDone(_) => "waiting",
                    };
                    self.push_line(&format!("  [{}] {} ({})", info.pid, name, state_str));
                    any = true;
                }
                if !any { self.push_line("no tasks"); }
            }

            "jobs" | "fg" | "bg" => {
                self.stopped.retain(|&pid| scheduler::is_stopped_pid(pid));
                let list: Vec<String> = self.stopped.iter().map(|pid| format!("[pid {pid}] stopped")).collect();
                let pid = match parts.next().map(|s| s.parse::<Pid>()) {
                    Some(Ok(pid)) => self.stopped.iter().copied().find(|&p| p == pid),
                    Some(Err(_)) => None,
                    None => self.stopped.last().copied(),
                };
                match pid {
                    _ if name == "jobs" => for line in &list { self.push_line(line); },
                    None => self.push_line(&format!("{name}: no such stopped program")),
                    Some(pid) => {
                        self.stopped.retain(|&p| p != pid);
                        if name == "fg" { self.enter_passthrough(pid); }
                        unsafe { scheduler::signal_group(pid, scheduler::SIGCONT); }
                    }
                }
            }

            "kill" => {
                match parts.next().and_then(|s| s.parse::<Pid>().ok()) {
                    None      => self.push_line("usage: kill <pid>"),
                    Some(pid) => {
                        if !crate::kernel::scheduler::may_signal_pid(pid) {
                            self.push_line("kill: that is somebody else's");
                        } else if unsafe { crate::kernel::scheduler::kill(pid) } {
                            self.push_line(&format!("killed pid {}", pid));
                        } else {
                            self.push_line(&format!("kill: no such task (pid {})", pid));
                        }
                    }
                }
            }

            "diskinfo" => {
                use crate::kernel::ata;
                use crate::kernel::disk_store;
                let labels = ["disk0 (primary master)",  "disk1 (primary slave)",
                              "disk2 (secondary master)","disk3 (secondary slave)"];
                let ext2 = crate::kernel::ext2::is_ready();
                let root = crate::kernel::ext2::mounted_disk();
                let mount = |i| match i {
                    _ if root == Some(i) => "/ (ext2)",
                    0 => "/disk (FAT16)",
                    _ => "(unmounted)",
                };
                self.push_line("ATA Disks:");
                for i in 0..4usize {
                    if ata::is_present_at(i) {
                        if let Some((secs, _slave, lba48)) = ata::disk_info(i) {
                            let mb = secs / 2048;
                            let mode = if lba48 { "LBA48" } else { "LBA28" };
                            self.push_line(&format!("  {} : {} MB  {}  mount={}",
                                labels[i], mb, mode, mount(i)));
                        }
                    } else {
                        self.push_line(&format!("  {} : not present", labels[i]));
                    }
                }
                self.push_line("Disk Record Store (/store):");
                for i in [0usize, 2usize] {
                    if disk_store::is_mounted(i) {
                        let mut ids = [0u32; 255];
                        let n = unsafe { disk_store::list_records(i, &mut ids) };
                        self.push_line(&format!("  disk{}: mounted, {} record(s)", i, n));
                    } else {
                        self.push_line(&format!("  disk{}: not mounted", i));
                    }
                }
                self.push_line("Mount Points:");
                if ext2 {
                    self.push_line("  /       ext2    (persistent)");
                    self.push_line("  /tmp    ramfs   (volatile)");
                } else {
                    self.push_line("  /       ramfs   (volatile, no ext2 disk)");
                }
                if unsafe { crate::kernel::fat::is_directory(b"/disk") } {
                    self.push_line("  /disk   fat16   (persistent, disk0)");
                }
                if disk_store::is_mounted(0) {
                    self.push_line("  /store  oxds    (record store, disk0)");
                }
                self.push_line("  /proc   procfs  (runtime info)");
                self.push_line("  /dev    devfs   (devices)");
            }

            "record" => {
                use crate::kernel::disk_store;
                use crate::kernel::diskfs;
                let sub = parts.next().unwrap_or("");
                match sub {
                    // The records know no users.
                    _ if !crate::kernel::proc::ids::is_owner() => self.push_line("record: only the computer's owner may do that"),
                    "list" => {
                        if !disk_store::is_mounted(0) {
                            self.push_line("record: disk store not mounted");
                        } else {
                            let mut ids = [0u32; 255];
                            let n = unsafe { disk_store::list_records(0, &mut ids) };
                            if n == 0 {
                                self.push_line("record: no records");
                            } else {
                                self.push_line(&format!("record: {} record(s):", n));
                                for &id in &ids[..n] {
                                    self.push_line(&format!("  id={}", id));
                                }
                            }
                        }
                    }
                    "read" => {
                        let id_str = parts.next().unwrap_or("");
                        match id_str.parse::<u32>() {
                            Err(_) => self.push_line("usage: record read <id>"),
                            Ok(id) => {
                                let mut buf = [0u8; crate::kernel::disk_store::RECORD_DATA_MAX];
                                match unsafe { disk_store::read_record(0, id, &mut buf) } {
                                    None => self.push_line(&format!("record {}: not found", id)),
                                    Some(len) => {
                                        let text = core::str::from_utf8(&buf[..len]).unwrap_or("(binary)");
                                        self.push_line(&format!("record {}: {}", id, text));
                                    }
                                }
                            }
                        }
                    }
                    "write" => {
                        let id_str = parts.next().unwrap_or("");
                        match id_str.parse::<u32>() {
                            Err(_) => self.push_line("usage: record write <id> <data>"),
                            Ok(id) => {
                                let data = parts.collect::<alloc::vec::Vec<_>>().join(" ");
                                if data.is_empty() {
                                    self.push_line("usage: record write <id> <data>");
                                } else if diskfs::write_record(id, data.as_bytes()) {
                                    self.push_line(&format!("record {}: written ({} bytes)", id, data.len()));
                                } else {
                                    self.push_line(&format!("record {}: write failed (disk not mounted or full)", id));
                                }
                            }
                        }
                    }
                    "delete" => {
                        let id_str = parts.next().unwrap_or("");
                        match id_str.parse::<u32>() {
                            Err(_) => self.push_line("usage: record delete <id>"),
                            Ok(id) => {
                                if unsafe { disk_store::delete_record(0, id) } {
                                    self.push_line(&format!("record {}: deleted", id));
                                } else {
                                    self.push_line(&format!("record {}: not found or disk not mounted", id));
                                }
                            }
                        }
                    }
                    _ => {
                        self.push_line("usage: record <list|read|write|delete> [args]");
                        self.push_line("  record list              - list all record IDs");
                        self.push_line("  record read <id>         - read record by ID");
                        self.push_line("  record write <id> <data> - write record");
                        self.push_line("  record delete <id>       - delete record");
                    }
                }
            }

            // A program: the shell runs the line, with its arguments.
            name if is_program(name) => {
                let code = crate::kernel::programs::find("sh").unwrap_or(&[]);
                match unsafe { crate::kernel::scheduler::spawn_with(code, "sh", &[b"-c", command.as_bytes()]) } {
                    Ok(pid) => self.enter_passthrough(pid),
                    Err(e)  => self.push_line(&format!("{}: {}", name, e)),
                }
            }

            _ => {
                self.push_line(&format!("unknown: {}", command));
                if let "firefox" | "netsurf" = command.split(' ').next().unwrap_or("") {
                    self.push_line(&format!("To get it: pkg install {}", command.split(' ').next().unwrap_or("")));
                    return;
                }
                self.push_line("Try 'help', or 'sh' for the shell.");
            }
        }
    }

    // ── Command history ───────────────────────────────────────────────────────

    fn record_command(&mut self, command: &str) {
        if self.command_history.last().map(|s| s.as_str()) != Some(command) {
            self.command_history.push(String::from(command));
            while self.command_history.len() > COMMAND_HISTORY_LIMIT {
                self.command_history.remove(0);
            }
        }
    }

    fn history_up(&mut self) -> bool {
        if self.command_history.is_empty() { return false; }
        let next = match self.history_cursor {
            Some(i) if i > 0 => i - 1,
            Some(0)           => 0,
            None              => self.command_history.len() - 1,
            _                 => return false,
        };
        self.history_cursor = Some(next);
        self.input      = self.command_history[next].clone();
        self.cursor_pos = self.input.len();
        true
    }

    fn history_down(&mut self) -> bool {
        match self.history_cursor {
            Some(i) if i + 1 < self.command_history.len() => {
                self.history_cursor = Some(i + 1);
                self.input      = self.command_history[i + 1].clone();
                self.cursor_pos = self.input.len();
                true
            }
            Some(_) => {
                self.history_cursor = None;
                self.input.clear();
                self.cursor_pos = 0;
                true
            }
            None => false,
        }
    }

    // ── Tab completion ────────────────────────────────────────────────────────

    fn autocomplete(&mut self) -> bool {
        let prefix = String::from(self.input.trim());
        if prefix.is_empty() || prefix.contains(' ') { return false; }

        let matches: Vec<&str> = COMMANDS.iter()
            .copied()
            .filter(|c| c.starts_with(prefix.as_str()))
            .collect();

        let Some(first) = matches.first().copied() else {
            self.push_line("no completions");
            return true;
        };

        if matches.len() > 1 {
            self.push_line("matches:");
            for m in &matches { self.push_line(&format!("  {}", m)); }
            return true;
        }

        self.input = String::from(first);
        if matches!(first, "echo" | "cat" | "cd" | "mkdir" | "touch" | "write" | "rm" | "ls" | "run") {
            self.input.push(' ');
        }
        self.cursor_pos = self.input.len();
        true
    }

    // ── Line buffer ───────────────────────────────────────────────────────────

    /// Strip ANSI escape sequences (e.g. `\x1b[31m`) from `text`.
    fn strip_ansi(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let bytes   = text.as_bytes();
        let mut i   = 0;
        while i < bytes.len() {
            if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
                // Skip CSI sequence: ESC [ ... <letter>
                i += 2;
                while i < bytes.len() && !bytes[i].is_ascii_alphabetic() { i += 1; }
                if i < bytes.len() { i += 1; }
            } else {
                // The history is ASCII only, so it can be cut anywhere.
                out.push(if bytes[i].is_ascii() { bytes[i] as char } else { '?' });
                i += 1;
            }
        }
        out
    }

    /// Output of a program, in whatever pieces it comes.
    fn push_output(&mut self, bytes: &[u8]) {
        let mut data = core::mem::take(&mut self.unfinished);
        data.extend_from_slice(bytes);
        self.scroll_offset = 0;
        let mut at = 0;
        while at < data.len() {
            let rest = &data[at..];
            let len = match rest[0] {
                0x1b => match rest.get(1) {
                    None => None,
                    Some(b'[') => rest[2..].iter().position(|b| (0x40..=0x7e).contains(b)).map(|n| n + 3),
                    // Window titles and the like, up to BEL or ESC \
                    Some(b']') => rest.iter().position(|b| *b == 7).map(|n| n + 1)
                        .or(rest.windows(2).position(|w| w == b"\x1b\\").map(|n| n + 2)),
                    Some(_) => Some(2),
                },
                0xc0..=0xdf => Some(2),
                0xe0..=0xef => Some(3),
                0xf0..=0xf7 => Some(4),
                _ => Some(1),
            }.filter(|n| *n <= rest.len());
            let Some(len) = len else {
                // One that never ends is not worth waiting for.
                if rest.len() < 256 { self.unfinished = rest.to_vec(); }
                break;
            };
            match rest[0] {
                0x1b => {}
                b'\n' => {
                    if !self.line_open { self.history.push(String::new()); }
                    self.line_open = false;
                }
                // What follows writes over the line.
                b'\r' => if self.line_open && !matches!(rest.get(1), None | Some(b'\n')) {
                    if let Some(line) = self.history.last_mut() { line.clear(); }
                },
                8 => if self.line_open { if let Some(line) = self.history.last_mut() { line.pop(); } },
                b'\t' => {
                    let column = if self.line_open { self.history.last().map_or(0, |l| l.len()) } else { 0 };
                    for _ in 0..8 - column % 8 { self.push_char(' '); }
                }
                0..=0x1f | 0x7f => {}
                _ => {
                    let c = core::str::from_utf8(&rest[..len]).ok().and_then(|s| s.chars().next());
                    self.push_char(match c.unwrap_or('?') {
                        c if c.is_ascii() => c,
                        '─' | '━' | '═' | '╌' | '–' | '—' => '-',
                        '│' | '┃' | '║' => '|',
                        '\u{2500}'..='\u{257f}' => '+',
                        '\u{a0}' => ' ',
                        '‘' | '’' => '\'',
                        '“' | '”' => '"',
                        '•' | '·' => '*',
                        _ => '?',
                    });
                }
            }
            at += len;
        }
        self.trim_history();
    }

    fn push_char(&mut self, c: char) {
        if !self.line_open || self.history.last().is_none_or(|l| l.len() >= self.columns.get()) {
            self.history.push(String::new());
            self.line_open = true;
        }
        if let Some(line) = self.history.last_mut() { line.push(c); }
    }

    fn push_line(&mut self, raw: &str) {
        self.line_open = false;

        // 1. Strip ANSI escape codes
        let cleaned = Self::strip_ansi(raw);

        // 2. Handle carriage return: keep only the last segment after \r
        //    e.g. "Loading...\rDone!" → "Done!"
        let text = if let Some(pos) = cleaned.rfind('\r') {
            &cleaned[pos + 1..]
        } else {
            cleaned.as_str()
        };

        // 3. Auto-scroll to bottom on new output
        self.scroll_offset = 0;

        if text.is_empty() {
            self.history.push(String::new());
            self.trim_history();
            return;
        }

        // 4. Wrap at the window's width
        let mut start = 0;
        while start < text.len() {
            let end = start + cut(&text[start..], self.columns.get()).len();
            self.history.push(String::from(&text[start..end]));
            start = end;
        }
        self.trim_history();
    }

    fn trim_history(&mut self) {
        if self.history.len() > HISTORY_LIMIT {
            let excess = self.history.len() - HISTORY_LIMIT;
            self.history.drain(..excess);
            self.trimmed += excess;
            // Drop a selection whose start scrolled out of history.
            if let Some(((sl, _), _)) = self.selection_range() {
                if sl < self.trimmed { self.clear_selection(); }
            }
        }
    }

    // ── Geometry ─────────────────────────────────────────────────────────────

    fn layout(&self, wx: u64, wy: u64, ww: u64, wh: u64) -> TextLayout {
        let (cx, cw) = (wx, ww);
        let text_top = wy + TITLE_H + TOP;
        let text_h   = wh.saturating_sub(TITLE_H + 2 * TOP);
        let text_x   = cx + MARGIN;
        let usable_w = cw.saturating_sub(MARGIN + SB_W + 2);
        let max_cols = (usable_w / CHAR_WIDTH).max(4) as usize;
        let total_rows   = (text_h / LINE_HEIGHT).max(2) as usize;
        let history_rows = total_rows.saturating_sub(1); // last row = prompt
        let banner_row   = if self.scroll_offset > 0 { 1 } else { 0 };
        let end_idx      = self.history.len().saturating_sub(self.scroll_offset);
        let avail_rows   = history_rows.saturating_sub(banner_row);
        let start_idx    = end_idx.saturating_sub(avail_rows);
        TextLayout {
            text_x, text_top, text_right: cx + cw.saturating_sub(SB_W), text_h,
            max_cols, banner_row, start_idx, avail_rows,
        }
    }

    // ── Mouse selection + clipboard ──────────────────────────────────────────

    /// Map a screen point to (line seq, column) in the visible history.
    /// `clamp` snaps points outside the history rows to the nearest line, for
    /// drags that leave the text area.
    fn hit_test(&self, wm: &WindowManager, mx: u64, my: u64, clamp: bool) -> Option<(usize, usize)> {
        let win = wm.get_window(self.window_id)?;
        let lay = self.layout(win.x, win.y, win.width, win.height);
        if lay.avail_rows == 0 || self.history.is_empty() { return None; }
        let rows_top = lay.text_top + lay.banner_row as u64 * LINE_HEIGHT;
        let rows_bot = rows_top + lay.avail_rows as u64 * LINE_HEIGHT;
        if !clamp && (mx < lay.text_x.saturating_sub(MARGIN) || mx >= lay.text_right
                      || my < rows_top || my >= rows_bot) {
            return None;
        }
        let visible = (self.history.len() - lay.start_idx).min(lay.avail_rows);
        if visible == 0 { return None; }
        let row = if my < rows_top { 0 } else { ((my - rows_top) / LINE_HEIGHT) as usize };
        let past_end = row >= visible;
        let idx = lay.start_idx + row.min(visible - 1);
        let line_len = self.history[idx].len().min(lay.max_cols);
        let col = if past_end {
            line_len
        } else if mx <= lay.text_x {
            0
        } else {
            (((mx - lay.text_x) + CHAR_WIDTH / 2) / CHAR_WIDTH) as usize
        };
        Some((self.trimmed + idx, col.min(line_len)))
    }

    /// Left button pressed at (mx, my). Starts a selection and returns true
    /// when the press landed on this terminal's history text.
    pub fn mouse_down(&mut self, wm: &WindowManager, mx: u64, my: u64) -> bool {
        if self.compositor_mode { return false; }
        let had = self.sel_anchor.is_some();
        match self.hit_test(wm, mx, my, false) {
            Some(pos) => {
                self.sel_anchor = Some(pos);
                self.sel_end    = Some(pos);
                self.selecting  = true;
                true
            }
            None => { self.clear_selection(); had }
        }
    }

    /// Mouse moved with the button held. Returns true when the selection changed.
    pub fn mouse_drag(&mut self, wm: &WindowManager, mx: u64, my: u64) -> bool {
        if !self.selecting { return false; }
        let pos = self.hit_test(wm, mx, my, true);
        if pos.is_some() && pos != self.sel_end { self.sel_end = pos; true } else { false }
    }

    /// Left button released: a non-empty selection is copied to the clipboard
    /// (select-to-copy); a plain click clears it. Returns true to redraw.
    /// Scroll the history; positive `lines` go towards the newest output.
    pub fn scroll_lines(&mut self, lines: i32) {
        let max = self.history.len().saturating_sub(1);
        self.scroll_offset = if lines < 0 {
            (self.scroll_offset + lines.unsigned_abs() as usize).min(max)
        } else {
            self.scroll_offset.saturating_sub(lines as usize)
        };
    }

    pub fn mouse_up(&mut self) -> bool {
        if !self.selecting { return false; }
        self.selecting = false;
        if self.selection_range().is_some() {
            self.copy_selection();
        } else {
            self.clear_selection();
        }
        true
    }

    fn clear_selection(&mut self) {
        self.sel_anchor = None;
        self.sel_end    = None;
        self.selecting  = false;
    }

    /// Normalised (start, end) of a non-empty selection.
    fn selection_range(&self) -> Option<((usize, usize), (usize, usize))> {
        let (a, b) = (self.sel_anchor?, self.sel_end?);
        if a == b { return None; }
        Some(if a <= b { (a, b) } else { (b, a) })
    }

    fn selected_text(&self) -> Option<String> {
        let ((sl, sc), (el, ec)) = self.selection_range()?;
        let mut out = String::new();
        for seq in sl..=el {
            let Some(line) = seq.checked_sub(self.trimmed).and_then(|i| self.history.get(i)) else { continue };
            let from = if seq == sl { sc } else { 0 }.min(line.len());
            let to   = if seq == el { ec } else { line.len() }.min(line.len());
            if let Some(part) = line.get(from..to.max(from)) { out.push_str(part); }
            if seq != el { out.push('\n'); }
        }
        Some(out)
    }

    pub fn has_selection(&self) -> bool { self.selection_range().is_some() }

    fn select_all(&mut self) {
        let Some(last) = self.history.last() else { return };
        self.sel_anchor = Some((self.trimmed, 0));
        self.sel_end = Some((self.trimmed + self.history.len() - 1, last.len()));
    }

    fn copy_selection(&mut self) {
        if let Some(text) = self.selected_text() {
            super::clipboard::set(text.as_bytes());
        }
    }

    /// Paste into the built-in shell's input line. Each newline in the
    /// clipboard runs the line typed so far, like pasting into a real shell.
    fn paste_to_input(&mut self) -> bool {
        let data = super::clipboard::get();
        if data.is_empty() { return false; }
        for &b in data.iter() {
            match b {
                b'\n' => self.submit_command(),
                b'\r' => {}
                b'\t' | 32..=126 => {
                    let c = if b == b'\t' { ' ' } else { b as char };
                    self.history_cursor = None;
                    self.input.insert(self.cursor_pos, c);
                    self.cursor_pos += 1;
                }
                _ => {}
            }
        }
        true
    }

    /// Paste into the foreground program's stdin, echoing printable text.
    fn paste_to_program(&mut self) -> bool {
        let data = super::clipboard::get();
        if data.is_empty() { return false; }
        for &b in data.iter() {
            if b == b'\r' { continue; }
            if b == b'\n' || b == b'\t' || (32..=126).contains(&b) {
                crate::kernel::stdin::push(b);
            }
            if b == b'\n' { self.passthrough_input.clear(); }
            else if (32..=126).contains(&b) { self.passthrough_input.push(b as char); }
        }
        true
    }
}
