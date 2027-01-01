//! Photos — shows pictures, and the others of the same folder.
//!
//! `photos [FILE]`. For the desktop it also works without a window: see `jobs`.
#![no_std]
#![no_main]

extern crate alloc;
mod decode;
mod jobs;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use oxide_archive::files;
use oxide_rt::{self as rt, GuiControl, GuiEvent};
use oxide_widgets::{BtnState, Button, Canvas, Rect, Sign, Theme};

use decode::{Frames, Image};

/// Behind the picture.
const BACK: u32 = 0xFF121317;
const BAR: u32 = 56;
/// One, for `zoom`: pixels of the screen for each of the picture.
const ONE: i64 = 1 << 16;

#[unsafe(no_mangle)]
pub extern "C" fn oxide_main() {
    let args: Vec<&str> = (1..rt::argc()).filter_map(rt::arg).collect();
    let done = match args[..] {
        ["--png", from, to] => jobs::png(from, to),
        ["--small", side, ref files @ ..] => {
            for pair in files.as_chunks::<2>().0 {
                // An empty file says that there is no picture in it.
                if jobs::small(pair[0], pair[1], side.parse().unwrap_or(128)).is_err() { let _ = files::File::open(pair[1], files::CREATE); }
            }
            Ok(())
        }
        [file, ..] => return Viewer::new(Some(file)).run(),
        [] => return Viewer::new(None).run(),
    };
    if let Err(e) = done { rt::println!("photos: {e}"); rt::exit(1); }
    rt::exit(0);
}

#[derive(Clone, Copy, PartialEq)]
enum Do { Before, Next, Out, In, Whole, Turn, Wallpaper }

const TOOLS: [(Do, Sign); 7] = [
    (Do::Before, Sign::Left), (Do::Next, Sign::Right), (Do::Out, Sign::Minus), (Do::In, Sign::Plus),
    (Do::Whole, Sign::Whole), (Do::Turn, Sign::Turn), (Do::Wallpaper, Sign::Picture),
];

struct Viewer {
    canvas: Canvas,
    theme: Theme,
    /// Of the screen for each unit of the window.
    scale: u32,
    folder: String,
    names: Vec<String>,
    at: usize,
    /// What is shown, each with smaller ones after it, each half as large.
    frames: Vec<(Vec<Image>, u32)>,
    frame: usize,
    /// When the next one of a moving picture is due.
    due: u64,
    /// What to say in place of a picture.
    says: String,
    /// None: as large as fits.
    zoom: Option<i64>,
    /// The point of the picture that is in the middle, in 1/256 of its pixels.
    middle: (i64, i64),
    drag: Option<(i32, i32)>,
    pointer: (i32, i32),
    clicked: u64,
    buttons: [Button; 7],
    /// A message in the bar, and when it goes.
    note: Option<(String, u64)>,
    dirty: bool,
}

/// Since the start.
fn millis() -> u64 { rt::get_time() * 10 }

/// The folder of the user's pictures: as the desktop has it.
fn own_pictures() -> String {
    let mut b = [0u8; 256];
    let n = rt::getenv_bytes("HOME", &mut b).clamp(0, 256) as usize;
    match core::str::from_utf8(&b[..n]).unwrap_or("").trim_end_matches('/') { "" => "/home/Pictures".into(), home => format!("{home}/Pictures") }
}

fn is_picture(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, e)| ["png", "jpg", "jpeg", "gif", "bmp"].iter().any(|k| e.eq_ignore_ascii_case(k)))
}

fn pictures(folder: &str) -> Vec<String> {
    let mut buf = alloc::vec![0u8; 256 * 1024];
    let n = rt::readdir(if folder.is_empty() { "/" } else { folder }, &mut buf).clamp(0, buf.len() as i64) as usize;
    let mut names: Vec<String> = String::from_utf8_lossy(&buf[..n]).lines().filter(|l| is_picture(l)).map(String::from).collect();
    names.sort_by_key(|n| n.to_ascii_lowercase());
    names
}

fn with_smaller(image: Image) -> Vec<Image> {
    let mut all = Vec::from([image]);
    while let Some(last) = all.last().filter(|i| i.w.max(i.h) > 256) { let half = last.half(); all.push(half); }
    all
}

impl Viewer {
    fn new(file: Option<&str>) -> Self {
        let (sw, sh) = rt::gui_screen();
        let Some(win) = rt::gui_create("Photos", 960.min(sw * 4 / 5), 680.min(sh * 3 / 4)) else {
            rt::println!("photos: there is no desktop to show a window on");
            rt::exit(1)
        };
        rt::gui_control(win.id, GuiControl::Fine);
        let (folder, name) = match file {
            Some(f) if f.starts_with('/') => f.rsplit_once('/').map(|(d, n)| (String::from(d), n)).unwrap(),
            Some(f) => {
                let mut b = [0u8; 512];
                let n = rt::getcwd(&mut b).clamp(0, 512) as usize;
                let cwd = core::str::from_utf8(&b[..n]).unwrap_or("").trim_end_matches(['/', '\0']);
                match f.rsplit_once('/') { Some((d, n)) => (format!("{cwd}/{d}"), n), None => (String::from(cwd), f) }
            }
            None => (own_pictures(), ""),
        };
        let mut names = pictures(&folder);
        let at = match names.iter().position(|n| n == name) {
            Some(at) => at,
            None if name.is_empty() => 0,
            // Its name doesn't say that it is one.
            None => { names.insert(0, String::from(name)); 0 }
        };
        Self {
            canvas: Canvas::new(win), theme: Theme::of_desktop(), scale: rt::gui_scale(), folder, names, at,
            frames: Vec::new(), frame: 0, due: 0, says: String::new(), zoom: None, middle: (0, 0),
            drag: None, pointer: (0, 0), clicked: 0, buttons: core::array::from_fn(|_| Button::new(Rect::new(0, 0, 0, 0), "")),
            note: None, dirty: true,
        }
    }

    fn run(mut self) {
        self.load();
        let mut escape = 0;
        loop {
            let before = (self.canvas.width(), self.canvas.height());
            self.canvas.sync_size();
            if before != (self.canvas.width(), self.canvas.height()) { self.dirty = true; }
            let now = millis();
            if self.frames.len() > 1 && now >= self.due {
                self.frame = (self.frame + 1) % self.frames.len();
                self.due = now + self.frames[self.frame].1 as u64;
                self.dirty = true;
            }
            if self.note.as_ref().is_some_and(|n| now >= n.1) { self.note = None; self.dirty = true; }
            if core::mem::take(&mut self.dirty) { self.draw(); }
            let mut any = false;
            while let Some(ev) = self.canvas.poll_event() {
                any = true;
                if ev.is_close() { rt::exit(0); }
                match ev.kind {
                    // Arrows come as three bytes: escape, [ and a letter.
                    GuiEvent::KEY => match (escape, ev.data[0]) {
                        (_, 0x1B) => escape = 1,
                        (1, b'[') => escape = 2,
                        (2, c) => { escape = 0; match c { b'C' | b'B' => self.act(Do::Next), b'D' | b'A' => self.act(Do::Before), _ => {} } }
                        (_, c) => { escape = 0; self.key(c); }
                    },
                    _ => self.mouse(&ev),
                }
            }
            if !any { rt::sleep_ms(12); }
        }
    }

    fn key(&mut self, c: u8) {
        match c {
            b' ' | b'n' => self.act(Do::Next),
            8 | b'p' => self.act(Do::Before),
            b'+' | b'=' => self.act(Do::In),
            b'-' => self.act(Do::Out),
            b'0' | b'f' => self.act(Do::Whole),
            b'1' => self.zoom_to(ONE, None),
            b'r' => self.act(Do::Turn),
            _ => {}
        }
    }

    fn act(&mut self, what: Do) {
        self.dirty = true;
        match what {
            Do::Next | Do::Before if self.names.len() > 1 => {
                let n = self.names.len();
                self.at = (self.at + if what == Do::Next { 1 } else { n - 1 }) % n;
                self.load();
            }
            Do::In => self.zoom_to(self.zoom_now() * 5 / 4, None),
            Do::Out => self.zoom_to(self.zoom_now() * 4 / 5, None),
            Do::Whole => { self.zoom = None; self.center(); }
            Do::Turn => {
                for f in &mut self.frames { let image = f.0.swap_remove(0); f.0 = with_smaller(image.turned()); }
                self.zoom = None;
                self.center();
            }
            Do::Wallpaper => if let Some((image, _)) = self.frames.get(self.frame) {
                let (sw, sh) = rt::gui_screen();
                let text = match jobs::wallpaper(&image[0], ((sw * self.scale) as usize, (sh * self.scale) as usize)) {
                    Ok(()) => String::from("This is your wallpaper now"),
                    Err(e) => format!("That did not work: {e}"),
                };
                self.note = Some((text, millis() + 4000));
            },
            _ => {}
        }
    }

    fn mouse(&mut self, ev: &GuiEvent) {
        for i in 0..TOOLS.len() {
            let before = self.buttons[i].state;
            if self.buttons[i].handle_event(ev) { self.act(TOOLS[i].0); }
            if self.buttons[i].state != before { self.dirty = true; }
        }
        if let Some((x, y)) = ev.as_mouse_move() {
            self.pointer = (x as i32, y as i32);
            if let Some((fx, fy)) = self.drag.filter(|_| !self.frames.is_empty()) {
                let z = self.zoom_now();
                let moved = |d: i32| d as i64 * self.scale as i64 * 256 * ONE / z;
                self.middle = (self.middle.0 - moved(self.pointer.0 - fx), self.middle.1 - moved(self.pointer.1 - fy));
                self.drag = Some(self.pointer);
                self.keep_inside();
                self.dirty = true;
            }
        } else if let Some((x, y, button, pressed)) = ev.as_mouse_btn() {
            self.pointer = (x as i32, y as i32);
            self.drag = (pressed && y as u32 + BAR < self.canvas.height()).then_some(self.pointer);
            if self.drag.is_some() && button == 0 {
                // Twice: each pixel as it is, or all of it again.
                let now = millis();
                if now - self.clicked < 400 { self.clicked = 0; if self.zoom.is_some() { self.act(Do::Whole) } else { self.zoom_to(ONE, Some(self.pointer)) } } else { self.clicked = now; }
            }
        } else if ev.kind == GuiEvent::WHEEL {
            let up = (ev.data[0] as i8) > 0;
            self.zoom_to(if up { self.zoom_now() * 6 / 5 } else { self.zoom_now() * 5 / 6 }, Some(self.pointer));
        }
    }

    fn load(&mut self) {
        self.frames.clear();
        (self.frame, self.zoom) = (0, None);
        let Some(name) = self.names.get(self.at) else {
            self.says = String::from("There are no pictures in Pictures. Open one from Files.");
            return;
        };
        rt::gui_control(self.canvas.win.id, GuiControl::Title(&format!("{name} - Photos")));
        let path = format!("{}/{name}", self.folder);
        self.says = String::from("Loading\u{2026}");
        self.draw();
        let found: Result<Frames, String> = files::read(&path).and_then(|d| decode::decode(&d).map_err(String::from));
        match found {
            Ok(frames) => {
                let still = frames.len() == 1;
                // Of a moving one, no smaller ones: there are enough pictures already.
                self.frames = frames.into_iter().map(|(i, t)| (if still { with_smaller(i) } else { Vec::from([i]) }, t)).collect();
                self.due = millis() + self.frames[0].1 as u64;
                self.center();
            }
            Err(e) => self.says = e,
        }
        self.dirty = true;
    }

    // ── Where the picture is ─────────────────────────────────────────────────

    /// The room for the picture, in pixels of the screen.
    fn room(&self) -> (i64, i64) {
        let k = self.scale as i64;
        ((self.canvas.width() as i64 * k).max(1), (self.canvas.height().saturating_sub(BAR) as i64 * k).max(1))
    }

    fn size(&self) -> (i64, i64) { self.frames.get(self.frame).map_or((1, 1), |f| (f.0[0].w as i64, f.0[0].h as i64)) }

    /// As large as fits, but small ones not larger than they are.
    fn fits(&self) -> i64 {
        let ((rw, rh), (w, h)) = (self.room(), self.size());
        (rw * ONE / w).min(rh * ONE / h).min(ONE * self.scale as i64).max(1)
    }

    fn zoom_now(&self) -> i64 { self.zoom.unwrap_or_else(|| self.fits()) }

    fn center(&mut self) { let (w, h) = self.size(); self.middle = (w * 128, h * 128); }

    /// What is under `around` stays where it is.
    fn zoom_to(&mut self, zoom: i64, around: Option<(i32, i32)>) {
        if self.frames.is_empty() { return; }
        let (old, new) = (self.zoom_now(), zoom.clamp(self.fits().min(ONE / 20), 32 * ONE));
        if let Some((x, y)) = around {
            let (rw, rh) = self.room();
            let k = self.scale as i64;
            let shift = |d: i64| d * 256 * ONE / old - d * 256 * ONE / new;
            self.middle = (self.middle.0 + shift(x as i64 * k - rw / 2), self.middle.1 + shift(y as i64 * k - rh / 2));
        }
        self.zoom = Some(new);
        self.keep_inside();
        self.dirty = true;
    }

    /// No empty room on one side while there is more picture on the other.
    fn keep_inside(&mut self) {
        let (z, (rw, rh), (w, h)) = (self.zoom_now(), self.room(), self.size());
        let kept = |middle: i64, size: i64, room: i64| {
            let half = room * 128 * ONE / z;
            if half * 2 >= size * 256 { size * 128 } else { middle.clamp(half, size * 256 - half) }
        };
        self.middle = (kept(self.middle.0, w, rw), kept(self.middle.1, h, rh));
    }

    // ── Drawing ──────────────────────────────────────────────────────────────

    fn draw(&mut self) {
        let (w, h) = (self.canvas.width(), self.canvas.height());
        let top = h.saturating_sub(BAR);
        if self.frames.is_empty() {
            self.canvas.fill_rect(Rect::new(0, 0, w, top), BACK);
            self.canvas.text_centered(Rect::new(0, 0, w, top), self.theme.text_dim, &self.says);
        } else {
            self.keep_inside();
            self.draw_picture();
        }
        self.draw_bar(Rect::new(0, top, w, BAR));
        self.canvas.present();
    }

    fn draw_picture(&self) {
        let ((rw, rh), (w, h), zoom) = (self.room(), self.size(), self.zoom_now());
        // From a smaller one if it gets much smaller, or it would flicker with detail.
        let images = &self.frames[self.frame].0;
        let mut level = 0;
        while level + 1 < images.len() && zoom << level < ONE / 2 { level += 1; }
        let image = &images[level];
        // Where each column and row comes from, in 1/256 of a pixel; none outside.
        let from = |room: i64, middle: i64, full: i64, size: usize| -> Vec<Option<usize>> {
            (0..room).map(|i| {
                let at = middle + (2 * i + 1 - room) * 128 * ONE / zoom;
                if at < 0 || at >= full * 256 { return None; }
                let at = at * size as i64 / full;
                // Much enlarged, one sees the pixels themselves.
                Some(if zoom >= 4 * ONE { at as usize & !255 } else { (at - 128).clamp(0, (size as i64 - 1) << 8) as usize })
            }).collect()
        };
        let (columns, rows) = (from(rw, self.middle.0, w, image.w), from(rh, self.middle.1, h, image.h));
        let mut out = Vec::with_capacity((rw * rh) as usize);
        for (y, row) in rows.iter().enumerate() {
            let Some(row) = *row else { out.extend(core::iter::repeat_n(BACK, rw as usize)); continue };
            for (x, column) in columns.iter().enumerate() {
                let Some(column) = *column else { out.push(BACK); continue };
                let p = image.between(column, row);
                out.push(match p >> 24 {
                    255 => p,
                    // Squares show where it is transparent.
                    a => decode::mix(if (x / 12 + y / 12) % 2 == 0 { 0xFF2A2C34 } else { 0xFF363843 }, p | 0xFF00_0000, a + (a >> 7)),
                });
            }
        }
        rt::gui_blit(self.canvas.win.id, &out, rw as u32, 0, 0, rw as u32, rh as u32);
    }

    fn draw_bar(&mut self, r: Rect) {
        let (c, t) = (self.canvas, self.theme);
        c.fill_rect(r, t.panel);
        c.fill_rect(Rect { h: 1, ..r }, t.border);
        // In the middle, with the zoom between minus and plus.
        const SIDE: u32 = 36;
        const ZOOM: u32 = 58;
        let wide = SIDE * 7 + ZOOM + 4 * 2 + 18 * 2;
        let mut x = r.w.saturating_sub(wide) / 2;
        for (i, (what, sign)) in TOOLS.into_iter().enumerate() {
            if matches!(what, Do::Out | Do::Whole) { x += 18; }
            if what == Do::In {
                let text = if self.frames.is_empty() { String::new() } else { format!("{}%", (self.zoom_now() * 100 + ONE / 2) / ONE) };
                c.text_centered(Rect::new(x, r.y, ZOOM, r.h), t.text, &text);
                x += ZOOM;
            }
            let b = &mut self.buttons[i];
            b.rect = Rect::new(x, r.y + (r.h - SIDE) / 2, SIDE, SIDE);
            let useful = if matches!(what, Do::Before | Do::Next) { self.names.len() > 1 } else { !self.frames.is_empty() };
            if useful && b.state != BtnState::Normal { c.round(b.rect, 8, if b.state == BtnState::Pressed { t.btn_press } else { t.btn_hover }); }
            c.sign_centered(b.rect, 18, if useful { t.text } else { t.border }, sign);
            x += SIDE + if matches!(what, Do::Before | Do::Whole) { 4 } else { 0 };
        }
        let y = r.y + (r.h - 17) / 2;
        let left = match &self.note {
            Some((n, _)) => n.clone(),
            None if self.names.len() > 1 => format!("{} of {}", self.at + 1, self.names.len()),
            None => String::new(),
        };
        let room = (r.w.saturating_sub(wide) / 2).saturating_sub(28);
        if c.text_width(&left) <= room { c.text(r.x + 16, y, t.text_dim, &left); }
        if let Some((images, _)) = self.frames.get(self.frame) {
            let size = format!("{} x {}", images[0].w, images[0].h);
            if c.text_width(&size) <= room { c.text_right(r.right() - 16, y, t.text_dim, &size); }
        }
    }
}
