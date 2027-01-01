//! System Monitor — how busy the processor is, how full the memory, and which
//! programs do that. One of them can be ended.
#![no_std]
#![no_main]

extern crate alloc;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use oxide_rt::{self as rt, GuiControl, GuiEvent};
use oxide_widgets::{mix, BtnState, Button, Canvas, Rect, Theme};

const PAD: u32 = 16;
const CARD_H: u32 = 168;
const ROW_H: u32 = 30;
const HEAD_H: u32 = 32;
const FOOT_H: u32 = 52;
/// Seconds that the graphs show.
const SECONDS: usize = 60;
const BLUE: u32 = 0xFF4C9BE8;

#[repr(C)]
struct SystemInfo { total_memory: u64, free_memory: u64, uptime_ms: u64, process_count: u32 }

struct Program { pid: u32, name: String, /// In 1/10 percent of one core.
    busy: u64, memory: u64, stopped: bool }

#[derive(Clone, Copy, PartialEq)]
enum Order { Name, Pid, Busy, Memory }

struct Monitor {
    canvas: Canvas,
    theme: Theme,
    scale: u32,
    info: SystemInfo,
    /// Busy and all ticks, for all cores together and then for each.
    cores: Vec<(u64, u64)>,
    /// Of each core now, in percent.
    each: Vec<u32>,
    /// In 1/10 percent, the newest last.
    processor: Vec<u32>,
    memory: Vec<u32>,
    programs: Vec<Program>,
    /// Ticks of each program when they were last read, and when that was.
    ticks: Vec<(u32, u64)>,
    read_at: u64,
    order: Order,
    chosen: Option<u32>,
    /// It was asked to end and didn't.
    asked: Option<u32>,
    first: usize,
    hover: Option<usize>,
    end: Button,
    note: String,
}

/// A whole small file, like those in /proc.
fn read(path: &str) -> String {
    let fd = rt::open(path, 0);
    if fd < 0 { return String::new(); }
    let (mut all, mut part) = (Vec::new(), [0u8; 2048]);
    loop {
        let n = rt::read(fd, &mut part);
        if n <= 0 { break; }
        all.extend_from_slice(&part[..n as usize]);
    }
    rt::close(fd);
    String::from_utf8_lossy(&all).into_owned()
}

fn size(bytes: u64) -> String {
    let mb = bytes as f64 / 1_048_576.0;
    if mb >= 1024.0 { format!("{:.1} GB", mb / 1024.0) } else if mb >= 10.0 { format!("{mb:.0} MB") } else if mb >= 0.1 { format!("{mb:.1} MB") } else { format!("{} KB", bytes / 1024) }
}

fn since(ms: u64) -> String {
    let minutes = ms / 60_000;
    match (minutes / 1440, minutes / 60 % 24, minutes % 60) {
        (0, 0, m) => format!("{m} min"),
        (0, h, m) => format!("{h} h {m} min"),
        (d, h, _) => format!("{d} d {h} h"),
    }
}

impl Monitor {
    fn read(&mut self) {
        unsafe { rt::raw::syscall1(402, &mut self.info as *mut SystemInfo as u64); }
        let now = rt::get_time();

        let stat = read("/proc/stat");
        let cores: Vec<(u64, u64)> = stat.lines().filter(|l| l.starts_with("cpu")).map(|l| {
            let n: Vec<u64> = l.split_whitespace().skip(1).filter_map(|n| n.parse().ok()).collect();
            let all: u64 = n.iter().sum();
            (all - n.get(3).copied().unwrap_or(0), all)
        }).collect();
        if self.cores.len() == cores.len() {
            let shares: Vec<u32> = cores.iter().zip(&self.cores).map(|(new, old)| {
                let all = new.1.saturating_sub(old.1).max(1);
                (new.0.saturating_sub(old.0) * 1000 / all).min(1000) as u32
            }).collect();
            self.processor.push(shares.first().copied().unwrap_or(0));
            self.each = shares.iter().skip(1).map(|s| s / 10).collect();
        }
        self.cores = cores;
        let total = self.info.total_memory.max(1);
        self.memory.push((total.saturating_sub(self.info.free_memory) * 1000 / total) as u32);
        for list in [&mut self.processor, &mut self.memory] { while list.len() > SECONDS + 1 { list.remove(0); } }

        let mut names = alloc::vec![0u8; 16 * 1024];
        let n = rt::readdir("/proc", &mut names).clamp(0, names.len() as i64) as usize;
        let passed = now.saturating_sub(self.read_at).max(1);
        let mut ticks = Vec::new();
        let old = core::mem::take(&mut self.ticks);
        self.programs = core::str::from_utf8(&names[..n]).unwrap_or("").lines().filter_map(|l| {
            let pid = l.trim_end_matches('/').parse::<u32>().ok()?;
            let stat = read(&format!("/proc/{pid}/stat"));
            // The name may have blanks and brackets in it.
            let (front, rest) = stat.rsplit_once(") ")?;
            let name = String::from(front.split_once('(')?.1);
            let rest: Vec<&str> = rest.split_whitespace().collect();
            let used = rest.get(11)?.parse::<u64>().ok()? + rest.get(12)?.parse::<u64>().ok()?;
            let pages = rest.get(21)?.parse::<u64>().ok()?;
            ticks.push((pid, used));
            let before = old.iter().find(|t| t.0 == pid).map_or(used, |t| t.1);
            Some(Program { pid, name, busy: used.saturating_sub(before) * 1000 / passed, memory: pages * 4096, stopped: rest[0] == "T" })
        }).collect();
        (self.ticks, self.read_at) = (ticks, now);
        self.sort();
        if self.chosen.is_some_and(|c| !self.programs.iter().any(|p| p.pid == c)) { (self.chosen, self.asked) = (None, None); self.note.clear(); }
    }

    fn sort(&mut self) {
        let order = self.order;
        self.programs.sort_by(|a, b| match order {
            Order::Name => a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()),
            Order::Pid => a.pid.cmp(&b.pid),
            Order::Busy => b.busy.cmp(&a.busy).then(b.memory.cmp(&a.memory)),
            Order::Memory => b.memory.cmp(&a.memory),
        }.then(a.pid.cmp(&b.pid)));
    }

    // ── Places ───────────────────────────────────────────────────────────────

    fn list(&self) -> Rect {
        let top = PAD * 2 + CARD_H;
        Rect::new(PAD, top, self.canvas.width().saturating_sub(PAD * 2), self.canvas.height().saturating_sub(top + FOOT_H).max(HEAD_H + ROW_H))
    }
    fn rows(&self) -> usize { ((self.list().h - HEAD_H - 6) / ROW_H).max(1) as usize }

    /// Where the columns end that are right-aligned: number, processor and memory.
    fn columns(&self) -> [u32; 3] { let r = self.list().right() - 16; [r.saturating_sub(210), r.saturating_sub(105), r] }

    fn scroll(&mut self, rows: i64) {
        let last = self.programs.len().saturating_sub(self.rows());
        self.first = (self.first as i64 + rows).clamp(0, last as i64) as usize;
    }

    /// The program in the list at this place.
    fn at(&self, x: u32, y: u32) -> Option<usize> {
        let r = self.list();
        if !r.contains(x, y) || y < r.y + HEAD_H { return None; }
        let row = ((y - r.y - HEAD_H) / ROW_H) as usize;
        (row < self.rows() && self.first + row < self.programs.len()).then_some(self.first + row)
    }

    // ── Input ────────────────────────────────────────────────────────────────

    /// True if there is something new to draw.
    fn event(&mut self, ev: &GuiEvent) -> bool {
        let before = self.end.state;
        if self.end.handle_event(ev) { self.end_it(); return true; }
        let mut new = self.end.state != before;
        if let Some((x, y)) = ev.as_mouse_move() {
            let hover = self.at(x as u32, y as u32);
            new |= hover != self.hover;
            self.hover = hover;
        } else if let Some((x, y, _, true)) = ev.as_mouse_btn() {
            let (x, y, r) = (x as u32, y as u32, self.list());
            if let Some(i) = self.at(x, y) {
                self.chosen = Some(self.programs[i].pid);
                self.asked = None;
                self.note.clear();
            } else if r.contains(x, y) && y < r.y + HEAD_H {
                let [pid, busy, memory] = self.columns();
                self.order = if x > busy { Order::Memory } else if x > pid { Order::Busy } else if x + 90 > pid { Order::Pid } else { Order::Name };
                let _ = memory;
                self.sort();
            }
            new = true;
        } else if ev.kind == GuiEvent::WHEEL {
            self.scroll(if (ev.data[0] as i8) > 0 { -3 } else { 3 });
            new = true;
        }
        new
    }

    /// First it is asked; a second time it has no choice.
    fn end_it(&mut self) {
        let Some(p) = self.programs.iter().find(|p| Some(p.pid) == self.chosen) else { return };
        let force = self.asked == Some(p.pid);
        let done = if force { rt::kill_signal(p.pid, 9) } else { rt::kill_signal(p.pid, 15) };
        self.note = if done < 0 { format!("{} can't be ended by you", p.name) } else { format!("{} was asked to end", p.name) };
        if done >= 0 { self.asked = Some(p.pid); }
    }

    // ── Drawing ──────────────────────────────────────────────────────────────

    fn draw(&mut self) {
        let (c, t) = (self.canvas, self.theme);
        c.clear(t.bg);
        let half = (c.width().saturating_sub(PAD * 3)) / 2;
        let used = self.info.total_memory.saturating_sub(self.info.free_memory);
        let now = self.processor.last().copied().unwrap_or(0);
        let about = match self.each.len() {
            0 | 1 => String::from("1 core"),
            n if n <= 4 => self.each.iter().map(|e| format!("{e}%")).collect::<Vec<_>>().join("  "),
            n => format!("{n} cores"),
        };
        self.card(Rect::new(PAD, PAD, half, CARD_H), "Processor", &format!("{}%", (now + 5) / 10), &about, &self.processor, t.accent);
        self.card(Rect::new(PAD * 2 + half, PAD, half, CARD_H), "Memory", &size(used), &format!("of {}", size(self.info.total_memory)), &self.memory, BLUE);

        // ── The programs ─────────────────────────────────────────────────────
        self.scroll(0);
        let (r, ends) = (self.list(), self.columns());
        c.round(r, 12, t.panel);
        let y = r.y + 9;
        let head = |on: bool| if on { t.text } else { t.text_dim };
        c.text(r.x + 16, y, head(self.order == Order::Name), "Program");
        c.text_right(ends[0], y, head(self.order == Order::Pid), "Number");
        c.text_right(ends[1], y, head(self.order == Order::Busy), "Processor");
        c.text_right(ends[2], y, head(self.order == Order::Memory), "Memory");
        c.fill_rect(Rect::new(r.x + 16, r.y + HEAD_H - 1, r.w - 32, 1), t.border);
        for (row, i) in (self.first..self.programs.len()).take(self.rows()).enumerate() {
            let p = &self.programs[i];
            let line = Rect::new(r.x + 6, r.y + HEAD_H + 2 + row as u32 * ROW_H, r.w - 12, ROW_H - 2);
            if self.chosen == Some(p.pid) { c.round(line, 7, t.selection); } else if self.hover == Some(i) { c.round(line, 7, t.btn_normal); }
            let y = line.y + 6;
            c.text(r.x + 16, y, t.text, &if p.stopped { format!("{} (stopped)", p.name) } else { p.name.clone() });
            c.text_right(ends[0], y, t.text_dim, &format!("{}", p.pid));
            c.text_right(ends[1], y, if p.busy >= 10 { t.text } else { t.text_dim }, &format!("{}.{}%", p.busy / 10, p.busy % 10));
            c.text_right(ends[2], y, t.text_dim, &size(p.memory));
        }

        // ── Below ────────────────────────────────────────────────────────────
        let y = c.height().saturating_sub(FOOT_H);
        let force = self.asked.is_some() && self.asked == self.chosen;
        self.end.label = if force { "Force it to end" } else { "End program" };
        self.end.rect = Rect::new(c.width().saturating_sub(PAD + 136), y + 10, 136, 32);
        let text = if self.note.is_empty() { format!("{} programs, on for {}", self.programs.len(), since(self.info.uptime_ms)) } else { self.note.clone() };
        c.text(PAD + 2, y + 18, t.text_dim, &text);
        if self.chosen.is_some() { self.end.draw(&c, &t); } else {
            self.end.state = BtnState::Normal;
            self.end.draw(&c, &Theme { btn_normal: t.panel, btn_text: 0xFF5E616F, ..t });
        }
        c.present();
    }

    fn card(&self, r: Rect, name: &str, value: &str, about: &str, history: &[u32], color: u32) {
        let (c, t) = (self.canvas, self.theme);
        c.round(r, 12, t.panel);
        c.text(r.x + 16, r.y + 12, t.text_dim, name);
        c.large(r.x + 16, r.y + 30, t.text, value);
        c.text_right(r.right() - 16, r.y + 41, t.text_dim, about);
        self.graph(Rect::new(r.x + 16, r.y + 72, r.w.saturating_sub(32), r.h - 86), history, color);
    }

    /// A line over a lighter area, the newest at the right. In the screen's own pixels.
    fn graph(&self, r: Rect, history: &[u32], color: u32) {
        let k = self.scale as usize;
        let (w, h) = (r.w as usize * k, r.h as usize * k);
        if w < 2 || h < 8 { return; }
        let panel = self.theme.panel;
        let mut out = alloc::vec![panel; w * h];
        for quarter in 0..=4 { let y = quarter * (h - 1) / 4; out[y * w..][..w].fill(mix(panel, 0xFFFFFFFF, 18)); }
        let thick = (k * 2 * 256) as i64;
        // The height of the line at column `x`, from the top, in 1/256 of a pixel.
        let at = |x: usize| -> Option<i64> {
            let from_end = (w - 1 - x) * SECONDS * 256 / (w - 1);
            let (i, part) = (from_end / 256, (from_end % 256) as i64);
            let value = |back: usize| history.len().checked_sub(back + 1).map(|i| history[i] as i64);
            let here = value(i)?;
            let v = (here * (256 - part) + value(i + 1).unwrap_or(here) * part) / 256;
            Some((1000 - v) * ((h * 256) as i64 - thick) / 1000)
        };
        for x in 0..w {
            let Some(top) = at(x) else { continue };
            // Steep parts are as thick as flat ones if the line reaches to its neighbour.
            let next = at((x + 1).min(w - 1)).unwrap_or(top);
            let (from, to) = (top.min(next), top.max(next) + thick);
            for y in 0..h {
                let (a, b) = ((y * 256) as i64, (y * 256) as i64 + 256);
                let p = &mut out[y * w + x];
                if b > top { *p = mix(*p, color, 56 * (b - top).min(256) as u32 / 256); }
                let cover = (b.min(to) - a.max(from)).clamp(0, 256) as u32;
                if cover > 0 { *p = mix(*p, color, cover); }
            }
        }
        rt::gui_blit(self.canvas.win.id, &out, w as u32, r.x * k as u32, r.y * k as u32, w as u32, h as u32);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn oxide_main() {
    let Some(win) = rt::gui_create("System Monitor", 680, 560) else { rt::exit(1) };
    rt::gui_control(win.id, GuiControl::Fine);
    let mut m = Monitor {
        canvas: Canvas::new(win), theme: Theme::of_desktop(), scale: rt::gui_scale(),
        info: SystemInfo { total_memory: 0, free_memory: 0, uptime_ms: 0, process_count: 0 },
        cores: Vec::new(), each: Vec::new(), processor: Vec::new(), memory: Vec::new(), programs: Vec::new(), ticks: Vec::new(), read_at: 0,
        order: Order::Busy, chosen: None, asked: None, first: 0, hover: None, end: Button::new(Rect::new(0, 0, 0, 0), ""), note: String::new(),
    };
    m.read();
    let (mut next, mut dirty) = (rt::get_time() + 100, true);
    loop {
        let before = (m.canvas.width(), m.canvas.height());
        m.canvas.sync_size();
        dirty |= before != (m.canvas.width(), m.canvas.height());
        if rt::get_time() >= next { next = rt::get_time() + 100; m.read(); dirty = true; }
        if core::mem::take(&mut dirty) { m.draw(); }
        while let Some(ev) = m.canvas.poll_event() {
            if ev.is_close() { rt::exit(0); }
            dirty |= m.event(&ev);
        }
        if !dirty { rt::sleep_ms(20); }
    }
}
