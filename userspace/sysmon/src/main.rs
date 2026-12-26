//! OxideOS System Monitor
//!
//! A GUI application showing real-time memory, uptime, and process stats.
//! Demonstrates the oxide-widgets UI library.
#![no_std]
#![no_main]

use oxide_rt::{exit, sleep_ms, gui_create, GuiEvent};
use oxide_widgets::{Canvas, Theme, Rect, ProgressBar, Button, fmt_u32, fmt_percent};

const WIN_W: u32 = 480;
const WIN_H: u32 = 340;

const PAD:    u32 = 16;
const ROW_H:  u32 = 36;
const BAR_H:  u32 = 12;
const CHAR_W: u32 = 8;

// ── SystemInfo (must match kernel layout) ──────────────────────────────────────
#[repr(C)]
struct SystemInfo {
    total_memory:  u64,
    free_memory:   u64,
    uptime_ms:     u64,
    process_count: u32,
}

fn get_system_info() -> SystemInfo {
    let mut info = SystemInfo {
        total_memory: 0, free_memory: 0, uptime_ms: 0, process_count: 0,
    };
    unsafe {
        core::arch::asm!(
            "int 0x80",
            inlateout("rax") 402u64 => _,
            in("rdi") &mut info as *mut SystemInfo as u64,
            options(nostack)
        );
    }
    info
}

// ── Tiny fixed-capacity string for dynamic content ─────────────────────────────
#[derive(Copy, Clone)]
struct Str<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> Str<N> {
    const fn new() -> Self { Self { buf: [0u8; N], len: 0 } }

    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("?")
    }
}

fn append_str<const N: usize>(s: &mut Str<N>, text: &str) {
    let src = text.as_bytes();
    let avail = N - s.len;
    let n = src.len().min(avail);
    s.buf[s.len..s.len + n].copy_from_slice(&src[..n]);
    s.len += n;
}

fn append_u32<const N: usize>(s: &mut Str<N>, n: u32) {
    let mut tmp = [0u8; 20];
    let num_str = fmt_u32(n, &mut tmp);
    append_str(s, num_str);
}

fn format_bytes<const N: usize>(s: &mut Str<N>, bytes: u64) {
    s.len = 0;
    if bytes >= 1024 * 1024 * 1024 {
        append_u32(s, (bytes / (1024 * 1024 * 1024)) as u32);
        append_str(s, ".");
        append_u32(s, ((bytes % (1024 * 1024 * 1024)) * 10 / (1024 * 1024 * 1024)) as u32);
        append_str(s, " GB");
    } else if bytes >= 1024 * 1024 {
        append_u32(s, (bytes / (1024 * 1024)) as u32);
        append_str(s, " MB");
    } else if bytes >= 1024 {
        append_u32(s, (bytes / 1024) as u32);
        append_str(s, " KB");
    } else {
        append_u32(s, bytes as u32);
        append_str(s, " B");
    }
}

fn format_uptime<const N: usize>(s: &mut Str<N>, ms: u64) {
    s.len = 0;
    let secs  = ms / 1000;
    let mins  = secs / 60;
    let hours = mins / 60;
    let days  = hours / 24;

    if days > 0 {
        append_u32(s, days as u32);
        append_str(s, "d ");
    }
    if hours > 0 || days > 0 {
        append_u32(s, (hours % 24) as u32);
        append_str(s, "h ");
    }
    append_u32(s, (mins % 60) as u32);
    append_str(s, "m ");
    append_u32(s, (secs % 60) as u32);
    append_str(s, "s");
}

// ── Main ──────────────────────────────────────────────────────────────────────

#[unsafe(no_mangle)]
pub extern "C" fn oxide_main() {
    let win = match gui_create("System Monitor", WIN_W, WIN_H) {
        Some(w) => w,
        None    => exit(1),
    };

    let mut canvas   = Canvas::new(win);
    let theme        = Theme::DARK;
    let mut mem_bar  = ProgressBar::new(Rect::new(0, 0, 0, BAR_H));
    let mut quit_btn = Button::new(Rect::new(0, 0, 90, 30), "Quit");

    let mut tick: u32 = 0;
    let mut info = get_system_info();

    loop {
        // New figures every 20 rounds, which is about a second.
        if tick % 20 == 0 { info = get_system_info(); }
        tick = tick.wrapping_add(1);

        canvas.sync_size();
        let (w, h) = (canvas.width(), canvas.height());
        let wide = w.saturating_sub(PAD * 2);
        canvas.clear(theme.bg);

        // ── Memory ───────────────────────────────────────────────────────────
        let card = Rect::new(PAD, PAD, wide, 84);
        canvas.fill_rect(card, theme.panel);
        canvas.draw_text(card.x + PAD, card.y + 14, theme.text, "Memory");

        let used = info.total_memory.saturating_sub(info.free_memory);
        let mut tmp = [0u8; 24];
        // In megabytes: a thousand times as much has to fit 32 bits.
        let percent = fmt_percent((used / 1024 / 1024) as u32, (info.total_memory / 1024 / 1024) as u32, &mut tmp);
        let mut line: Str<48> = Str::new();
        let mut size: Str<16> = Str::new();
        format_bytes(&mut size, used);
        append_str(&mut line, size.as_str());
        append_str(&mut line, " of ");
        format_bytes(&mut size, info.total_memory);
        append_str(&mut line, size.as_str());
        append_str(&mut line, " (");
        append_str(&mut line, percent);
        append_str(&mut line, ")");
        right(&canvas, card, card.y + 14, theme.text_dim, line.as_str());

        mem_bar.set(if info.total_memory > 0 { (used * 100 / info.total_memory) as u32 } else { 0 });
        mem_bar.rect = Rect::new(card.x + PAD, card.y + 48, card.w.saturating_sub(PAD * 2), BAR_H);
        mem_bar.draw(&canvas, &theme);

        // ── The rest, a line each ────────────────────────────────────────────
        let card = Rect::new(PAD, card.bottom() + 12, wide, ROW_H * 3);
        canvas.fill_rect(card, theme.panel);
        let mut free: Str<32> = Str::new();
        format_bytes(&mut free, info.free_memory);
        let mut up: Str<32> = Str::new();
        format_uptime(&mut up, info.uptime_ms);
        let mut programs: Str<32> = Str::new();
        append_u32(&mut programs, info.process_count);
        for (i, (name, value)) in [("Free memory", &free), ("Running programs", &programs), ("On for", &up)].iter().enumerate() {
            let y = card.y + i as u32 * ROW_H;
            if i > 0 { canvas.fill_rect(Rect::new(card.x + PAD, y, card.w.saturating_sub(PAD * 2), 1), theme.border); }
            canvas.draw_text(card.x + PAD, y + 10, theme.text_dim, name);
            right(&canvas, card, y + 10, theme.text, value.as_str());
        }

        quit_btn.rect = Rect::new(w.saturating_sub(PAD + 90), h.saturating_sub(PAD + 30), 90, 30);
        canvas.draw_text(PAD, quit_btn.rect.y + 7, theme.text_dim, "New figures every second");
        quit_btn.draw(&canvas, &theme);
        canvas.present();

        while let Some(ev) = canvas.poll_event() {
            if ev.is_close() { exit(0); }
            if ev.kind == GuiEvent::KEY && ev.data[0] == b'q' { exit(0); }
            if quit_btn.handle_event(&ev) { exit(0); }
        }

        sleep_ms(50);
    }
}

/// `text` at the right-hand side of `card`.
fn right(canvas: &Canvas, card: Rect, y: u32, color: u32, text: &str) {
    canvas.draw_text(card.right().saturating_sub(PAD + text.len() as u32 * CHAR_W), y, color, text);
}
