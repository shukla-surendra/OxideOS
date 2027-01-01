//! The desktop's file manager. Built into the kernel GUI.

extern crate alloc;
use alloc::{format, string::String, vec::Vec};

use crate::kernel::keyboard;
use super::file_view::{self as fv, Answer, DirView, Glyph, Look, Prompt, Rect, TextField, ViewEvent};
use super::fileops::{self, Entry};
use super::graphics::Graphics;
use super::theme::TITLE_H;
use super::terminal::{pop_key_event, EVENT_ARROW_LEFT, EVENT_DELETE};
use super::window_manager::WindowManager;

const TOOLBAR_H: u64 = 46;
const STATUS_H:  u64 = 26;
/// Files up to this size get a text preview.
const PREVIEW_MAX: u64 = 256 * 1024;

#[derive(Clone, Copy, PartialEq)]
enum Cmd {
    Back, Forward, Up, Reload, ToggleView, Hidden, Search, NewFolder, NewFile,
    Open, Rename, Copy, Cut, Paste, Delete,
    Place(usize), Path(usize),
}

enum Asking { Rename(String), Delete(String), NewFolder, NewFile }

/// What the desktop should do after the file manager handled some input.
pub enum Action { None, Redraw, OpenFile(String) }

/// The copied or cut file, shared by every file manager window.
static mut PASTE: Option<(String, bool)> = None; // (path, cut)

fn pasteboard() -> &'static mut Option<(String, bool)> {
    // Only the GUI loop gets here, and it never holds on to the reference.
    unsafe { &mut *core::ptr::addr_of_mut!(PASTE) }
}

/// Details of the selected file, read once when the selection changes.
struct Details { path: String, entry: Entry, preview: Vec<String>, items: usize }

pub struct FileManager {
    window_id: usize,
    view:      DirView,
    back:      Vec<String>,
    forward:   Vec<String>,
    search:    TextField,
    searching: bool,
    prompt:    Option<(Prompt, Asking)>,
    menu:      Option<Vec<(Cmd, &'static str, &'static str)>>, // command, label, shortcut
    menu_at:   (u64, u64),
    zones:     Vec<(Rect, Cmd)>,
    hover:     Option<Cmd>,
    details:   Option<Details>,
    message:   Option<(String, bool)>, // text, is_error
    was_focused: bool,
    fat:       bool,
}

impl FileManager {
    pub fn new(window_id: usize) -> Self {
        let home = fileops::home();
        let start = if fileops::is_dir(&home) { &home[..] } else { "/" };
        Self {
            window_id, view: DirView::new(start, true), back: Vec::new(), forward: Vec::new(),
            search: TextField::default(), searching: false, prompt: None, menu: None, menu_at: (0, 0),
            zones: Vec::new(), hover: None, details: None, message: None, was_focused: true,
            fat: fileops::fat_ready(),
        }
    }

    pub fn window_id(&self) -> usize { self.window_id }

    pub fn show_error(&mut self, msg: &str) { self.message = Some((String::from(msg), true)); }

    fn content(&self, wm: &WindowManager) -> Option<Rect> {
        let w = wm.get_window(self.window_id)?;
        wm.is_window_visible(self.window_id)
            .then(|| Rect::new(w.x, w.y + TITLE_H, w.width, w.height.saturating_sub(TITLE_H)))
    }

    // ── Moving around ────────────────────────────────────────────────────────

    fn show(&mut self, path: &str) {
        self.search.set("", false);
        self.searching = false;
        self.message = None;
        self.view.go(path);
    }

    fn go(&mut self, path: &str) {
        if path == self.view.path { self.view.reload(); return; }
        self.back.push(self.view.path.clone());
        self.forward.clear();
        self.show(path);
    }

    fn up(&mut self) {
        if self.view.path == "/" { return; }
        let from = self.view.path.clone();
        self.go(fileops::parent(&from));
        self.view.select_name(fileops::file_name(&from));
    }

    fn open_selected(&mut self) -> Action {
        let Some(path) = self.view.selected_path() else { return Action::None };
        if fileops::is_dir(&path) { self.go(&path); return Action::Redraw; }
        Action::OpenFile(path)
    }

    // ── Commands ─────────────────────────────────────────────────────────────

    fn report(&mut self, r: Result<(), i64>, done: String) {
        self.message = Some(match r {
            Ok(())  => (done, false),
            Err(e)  => (String::from(fileops::describe(e)), true),
        });
        self.details = None;
        self.view.reload();
    }

    fn run(&mut self, cmd: Cmd) -> Action {
        self.menu = None;
        let writable = fileops::can_write_in(&self.view.path);
        match cmd {
            Cmd::Back => if let Some(p) = self.back.pop() {
                self.forward.push(self.view.path.clone());
                self.show(&p);
            },
            Cmd::Forward => if let Some(p) = self.forward.pop() {
                self.back.push(self.view.path.clone());
                self.show(&p);
            },
            Cmd::Up         => self.up(),
            Cmd::Reload     => { self.message = None; self.details = None; self.view.reload(); }
            Cmd::ToggleView => self.view.toggle_grid(),
            Cmd::Hidden     => self.view.toggle_hidden(),
            Cmd::Search     => self.searching = true,
            Cmd::Place(i)   => self.go(&fv::places()[i].1),
            Cmd::Path(d)    => { let p = fv::path_prefix(&self.view.path, d); self.go(&p); }
            Cmd::Open       => return self.open_selected(),
            Cmd::NewFolder | Cmd::NewFile | Cmd::Paste if !writable =>
                self.show_error("Files can't be created in this folder"),
            Cmd::NewFolder  => self.prompt = Some((Prompt::name("New folder", "New folder", "Create"), Asking::NewFolder)),
            Cmd::NewFile    => self.prompt = Some((Prompt::name("New file", "untitled.txt", "Create"), Asking::NewFile)),
            Cmd::Paste      => self.paste(),
            Cmd::Copy | Cmd::Cut | Cmd::Rename | Cmd::Delete => {
                let Some(path) = self.view.selected_path() else { return Action::Redraw };
                let name = String::from(fileops::file_name(&path));
                if cmd == Cmd::Copy {
                    *pasteboard() = Some((path, false));
                    self.message = Some((format!("Copied \"{}\". Open a folder and paste it there.", name), false));
                } else if !fileops::can_change(&path) {
                    self.show_error("OxideOS needs this, so it can't be changed");
                } else if cmd == Cmd::Cut {
                    *pasteboard() = Some((path, true));
                    self.message = Some((format!("Cut \"{}\". Open a folder and paste it there.", name), false));
                } else if cmd == Cmd::Rename {
                    self.prompt = Some((Prompt::name("Rename", &name, "Rename"), Asking::Rename(path)));
                } else {
                    let what = if fileops::is_dir(&path) { "and everything in it " } else { "" };
                    let msg = format!("\"{}\" {}will be deleted for good.", fv::fit(&name, 28 * 8), what);
                    self.prompt = Some((Prompt::confirm("Delete this?", msg, "Delete"), Asking::Delete(path)));
                }
            }
        }
        Action::Redraw
    }

    fn paste(&mut self) {
        let Some((from, cut)) = pasteboard().clone() else {
            self.message = Some((String::from("Copy or cut something first"), false));
            return;
        };
        let name = String::from(fileops::file_name(&from));
        if fileops::stat(&from).is_none() {
            *pasteboard() = None;
            return self.show_error("What you copied no longer exists");
        }
        if format!("{}/", self.view.path).starts_with(&format!("{}/", from)) {
            return self.show_error("A folder can't be put inside itself");
        }
        let (r, to) = if cut {
            let to = fileops::join(&self.view.path, &name);
            (fileops::rename(&from, &to), to)
        } else {
            let to = fileops::unused_path(&self.view.path, &name);
            (fileops::copy(&from, &to), to)
        };
        if cut && r.is_ok() { *pasteboard() = None; }
        let ok = r.is_ok();
        self.report(r, format!("{} \"{}\"", if cut { "Moved" } else { "Pasted" }, name));
        if ok { self.view.select_name(fileops::file_name(&to)); }
    }

    fn answer(&mut self, a: Answer) {
        if a == Answer::None { return; }
        let Some((mut prompt, asking)) = self.prompt.take() else { return };
        if a == Answer::Cancel { return; }
        if let Asking::Delete(path) = &asking {
            let r = fileops::delete(path);
            self.view.deselect();
            return self.report(r, format!("Deleted \"{}\"", fileops::file_name(path)));
        }
        let name = String::from(prompt.text());
        let to = fileops::join(&self.view.path, &name);
        let r = match (fileops::bad_name(&name), &asking) {
            (Some(e), _)                => Err(e),
            (_, Asking::NewFolder)      => fileops::mkdir(&to).map_err(fileops::describe),
            (_, Asking::NewFile)        => match fileops::stat(&to) {
                Some(_) => Err("Something with that name already exists"),
                None    => fileops::write(&to, b"").map_err(fileops::describe),
            },
            (_, Asking::Rename(from))   => fileops::rename(from, &to).map_err(fileops::describe),
            (_, Asking::Delete(_))      => return,
        };
        match r {
            Ok(()) => {
                let done = if matches!(asking, Asking::Rename(_)) { "Renamed to" } else { "Created" };
                self.report(Ok(()), format!("{} \"{}\"", done, name));
                self.view.select_name(&name);
            }
            Err(e) => { prompt.error = Some(e); self.prompt = Some((prompt, asking)); }
        }
    }

    // ── Input ────────────────────────────────────────────────────────────────

    /// Called every frame. Keys are only taken while the window has the focus.
    pub fn process_input(&mut self, focused: bool) -> Action {
        // Programs and the Terminal change files too, so look again on return.
        let returned = focused && !core::mem::replace(&mut self.was_focused, focused);
        let mut result = Action::None;
        if returned { self.view.reload(); self.details = None; result = Action::Redraw; }
        else if self.view.refresh_if_stale() { self.details = None; result = Action::Redraw; }
        if !focused { return result; }
        while let Some(ev) = pop_key_event() {
            match self.key(ev) {
                Action::None => result = Action::Redraw,
                Action::Redraw => result = Action::Redraw,
                open => return open,
            }
        }
        result
    }

    fn key(&mut self, ev: u16) -> Action {
        if let Some((p, _)) = &mut self.prompt { let a = p.key(ev); self.answer(a); return Action::Redraw; }
        if self.menu.is_some() { self.menu = None; if ev == 0x1B { return Action::Redraw; } }
        match ev {
            0x08 if unsafe { keyboard::is_ctrl_pressed() } => return self.run(Cmd::Hidden), // Ctrl+H, not Backspace
            0x03 => return self.run(Cmd::Copy),
            0x18 => return self.run(Cmd::Cut),
            0x16 => return self.run(Cmd::Paste),
            0x0E => return self.run(Cmd::NewFolder), // Ctrl+N
            0x12 => return self.run(Cmd::Rename),    // Ctrl+R
            0x06 => return self.run(Cmd::Search),    // Ctrl+F
            0x1B => {
                self.searching = false;
                self.search.set("", false);
                self.view.set_filter("");
                return Action::Redraw;
            }
            _ => {}
        }
        // Typing anywhere starts a search. While searching, the arrows still
        // move through the results.
        let typing = (0x21..=0x7E).contains(&ev) || (self.searching && matches!(ev, 0x20 | 8 | 127 | EVENT_ARROW_LEFT));
        if typing {
            self.message = None;
            self.searching = true;
            if self.search.key(ev) { let f = self.search.text.clone(); self.view.set_filter(&f); }
            return Action::Redraw;
        }
        match ev {
            8 | 127      => self.up(),
            EVENT_DELETE => return self.run(Cmd::Delete),
            _ => if self.view.key(ev) == ViewEvent::Activated { return self.open_selected(); },
        }
        Action::Redraw
    }

    /// A left press inside the window's content.
    pub fn click(&mut self, mx: u64, my: u64) -> Action {
        if let Some((p, _)) = &self.prompt { let a = p.click(mx, my); self.answer(a); return Action::Redraw; }
        let zone = self.zones.iter().rev().find(|(r, _)| r.has(mx, my)).map(|z| z.1);
        if self.menu.is_some() {
            return match zone.filter(|_| self.menu_rect().has(mx, my)) {
                Some(cmd) => self.run(cmd),
                None      => { self.menu = None; Action::Redraw }
            };
        }
        self.searching = false;
        if let Some(cmd) = zone { return self.run(cmd); }
        match self.view.click(mx, my) {
            ViewEvent::None      => {}
            ViewEvent::Changed   => self.message = None,
            ViewEvent::Activated => return self.open_selected(),
        }
        Action::Redraw
    }

    pub fn right_click(&mut self, mx: u64, my: u64) {
        if self.prompt.is_some() { return; }
        self.view.select_at(mx, my);
        self.menu = Some(if self.view.selection().is_some() {
            Vec::from([(Cmd::Open, "Open", "Enter"), (Cmd::Copy, "Copy", "Ctrl+C"), (Cmd::Cut, "Cut", "Ctrl+X"),
                       (Cmd::Rename, "Rename", "Ctrl+R"), (Cmd::Delete, "Delete", "Del")])
        } else {
            Vec::from([(Cmd::NewFolder, "New folder", "Ctrl+N"), (Cmd::NewFile, "New file", ""),
                       (Cmd::Paste, "Paste", "Ctrl+V"), (Cmd::Reload, "Refresh", ""),
                       (Cmd::Hidden, if self.view.hidden { "Hide hidden files" } else { "Show hidden files" }, "Ctrl+H")])
        });
        self.menu_at = (mx, my);
    }

    pub fn scroll_rows(&mut self, notches: i32) {
        self.view.scroll(if self.view.grid { notches } else { notches * 3 });
    }

    pub fn mouse_move(&mut self, mx: u64, my: u64, held: bool, wm: &WindowManager) -> bool {
        // Hover only where nothing covers this window.
        let over = wm.window_at(mx, my) == Some(self.window_id);
        let (mx, my) = if over || held { (mx, my) } else { (u64::MAX, u64::MAX) };
        if let Some((p, _)) = &mut self.prompt { return p.mouse_move(mx, my); }
        let h = self.zones.iter().rev().find(|(r, _)| r.has(mx, my)).map(|z| z.1);
        let changed = core::mem::replace(&mut self.hover, h) != h;
        if self.menu.is_some() { return changed; }
        self.view.mouse_move(mx, my, held) || changed
    }

    // ── Drawing ──────────────────────────────────────────────────────────────

    fn menu_rect(&self) -> Rect {
        let n = self.menu.as_ref().map_or(0, |m| m.len()) as u64;
        Rect::new(self.menu_at.0, self.menu_at.1, 220, n * 30 + 10)
    }

    fn load_details(&mut self) {
        let path = self.view.selected_path();
        if self.details.as_ref().map(|d| &d.path) == path.as_ref() { return; }
        self.details = path.and_then(|path| {
            let entry = self.view.selection()?.clone();
            let mut preview = Vec::new();
            if !entry.is_dir && entry.size <= PREVIEW_MAX {
                let data = fileops::read(&path).unwrap_or_default();
                let head = &data[..data.len().min(2048)];
                if !head.contains(&0) {
                    preview.extend(String::from_utf8_lossy(head).lines().take(40).map(|l| l.replace('\t', "    ")));
                }
            }
            let items = if entry.is_dir { fileops::list(&path).map_or(0, |l| l.len()) } else { 0 };
            Some(Details { path, entry, preview, items })
        });
    }

    fn icon_button(&mut self, g: &Graphics, r: Rect, icon: Glyph, cmd: Cmd, on: bool) {
        if on && self.hover == Some(cmd) { fv::smooth(g, r, 7, fv::BUTTON_ON); }
        fv::glyph(g, r.x + (r.w - 16) / 2, r.y + (r.h - 16) / 2, icon, if on { fv::TEXT } else { fv::FAINT });
        self.zones.push((r, cmd));
    }

    pub fn draw(&mut self, g: &Graphics, wm: &WindowManager) {
        let Some(area) = self.content(wm) else { return };
        let focused = wm.get_focused() == Some(self.window_id);
        self.zones.clear();
        if area.w < 360 || area.h < 200 {
            fv::fill(g, area, fv::BG);
            fv::text_centered(g, area, "Make this window bigger", fv::DIM);
            return;
        }

        let bottom = area.y + area.h - STATUS_H;
        g.fill_rect(area.x, bottom, area.w, STATUS_H, fv::PANEL);
        self.draw_toolbar(g, Rect::new(area.x, area.y, area.w, TOOLBAR_H), focused);

        let body = Rect::new(area.x, area.y + TOOLBAR_H, area.w, area.h - TOOLBAR_H - STATUS_H);
        let side = if area.w >= 560 { 160 } else { 0 };
        let info = if area.w >= 900 { 250 } else { 0 };
        if side > 0 {
            let hover = match self.hover { Some(Cmd::Place(i)) => Some(i), _ => None };
            let zones = fv::draw_places(g, Rect::new(body.x, body.y, side, body.h), &self.view.path, hover, self.fat);
            self.zones.extend(zones.into_iter().map(|(r, i)| (r, Cmd::Place(i))));
            g.fill_rect(body.x + side - 1, body.y, 1, body.h, fv::LINE);
        }
        self.view.draw(g, Rect::new(body.x + side, body.y, body.w - side - info, body.h), focused && !self.searching);
        if info > 0 { self.draw_details(g, Rect::new(body.x + body.w - info, body.y, info, body.h)); }

        g.fill_rect(area.x, bottom, area.w, 1, fv::LINE);
        let (msg, color) = match &self.message {
            Some((m, true))  => (m.clone(), fv::WARN_TEXT),
            Some((m, false)) => (m.clone(), fv::TEXT),
            None => {
                let n = self.view.count();
                let mut s = format!("{} item{}", n, if n == 1 { "" } else { "s" });
                if let Some(e) = self.view.selection() {
                    s = if e.is_dir { format!("{}  |  {}", s, e.name) }
                        else { format!("{}  |  {}, {}", s, e.name, fv::size_text(e.size)) };
                }
                (s, fv::DIM)
            }
        };
        fv::text(g, Rect::new(area.x + 14, bottom, area.w - 28, STATUS_H), &msg, color);

        if self.menu.is_some() { self.draw_menu(g, area); }
        if let Some((p, _)) = &mut self.prompt { p.draw(g, area); }
    }

    fn draw_toolbar(&mut self, g: &Graphics, bar: Rect, focused: bool) {
        fv::fill(g, bar, fv::BAR);
        g.fill_rect(bar.x, bar.y + bar.h - 1, bar.w, 1, fv::LINE);
        let y = bar.y + 8;
        let at = |i: u64| Rect::new(bar.x + 8 + i * 32, y, 30, 30);
        self.icon_button(g, at(0), Glyph::Left,  Cmd::Back,    !self.back.is_empty());
        self.icon_button(g, at(1), Glyph::Right, Cmd::Forward, !self.forward.is_empty());
        self.icon_button(g, at(2), Glyph::Up,    Cmd::Up,      self.view.path != "/");
        self.icon_button(g, at(3), Glyph::Reload, Cmd::Reload, true);

        let right = bar.x + bar.w - 10;
        let writable = fileops::can_write_in(&self.view.path);
        let grid = self.view.grid;
        self.icon_button(g, Rect::new(right - 30, y, 30, 30), if grid { Glyph::List } else { Glyph::Grid }, Cmd::ToggleView, true);
        self.icon_button(g, Rect::new(right - 62, y, 30, 30), Glyph::NewFolder, Cmd::NewFolder, writable);
        self.icon_button(g, Rect::new(right - 94, y, 30, 30), Glyph::NewFile, Cmd::NewFile, writable);

        let search_w = if bar.w >= 700 { 190 } else { 0 };
        let mut path_end = right - 102;
        if search_w > 0 {
            let r = Rect::new(path_end - search_w, y, search_w, 30);
            self.search.draw(g, r, "Search this folder", self.searching && focused);
            if self.search.text.is_empty() && !self.searching { fv::glyph(g, r.x + r.w - 24, r.y + 7, Glyph::Search, fv::FAINT); }
            self.zones.push((r, Cmd::Search));
            path_end = r.x - 8;
        }
        let x = bar.x + 8 + 4 * 32 + 4;
        let hover = match self.hover { Some(Cmd::Path(d)) => Some(d), _ => None };
        let zones = fv::draw_path(g, Rect::new(x, y, path_end.saturating_sub(x).max(60), 30), &self.view.path, hover);
        self.zones.extend(zones.into_iter().map(|(r, d)| (r, Cmd::Path(d))));
    }

    fn draw_details(&mut self, g: &Graphics, area: Rect) {
        self.load_details();
        fv::fill(g, area, fv::PANEL);
        g.fill_rect(area.x, area.y, 1, area.h, fv::LINE);
        let Some(d) = &self.details else {
            fv::text_centered(g, area, "Select a file to see it here", fv::FAINT);
            return;
        };
        let inner = Rect::new(area.x + 16, area.y, area.w - 32, area.h);
        // A picture gets more room, once it is there.
        let wide = Rect::new(inner.x, area.y + 16, inner.w, 150);
        let pictured = !d.entry.is_dir && super::apps::is_picture(&d.entry.name) && area.h > 500
            && super::previews::draw(g, wide, &d.path, d.entry.size, d.entry.mtime);
        if !pictured { fv::draw_icon(g, area.x + (area.w - 72) / 2, area.y + 18, 72, &self.view.path, &d.entry); }
        let more = if pictured { 78 } else { 0 };
        fv::text_centered(g, Rect::new(inner.x, area.y + 100 + more, inner.w, 20), &d.entry.name, fv::TEXT);
        let size = if d.entry.is_dir { format!("{} item{}", d.items, if d.items == 1 { "" } else { "s" }) }
                   else { fv::size_text(d.entry.size) };
        let facts = [("Type", String::from(fv::kind(&self.view.path, &d.entry).0)), ("Size", size),
                     ("Changed", fv::time_text(d.entry.mtime))];
        for (i, (label, value)) in facts.iter().enumerate() {
            let y = area.y + 130 + more + i as u64 * 20;
            fv::text(g, Rect::new(inner.x, y, 60, 20), label, fv::FAINT);
            fv::text(g, Rect::new(inner.x + 64, y, inner.w - 64, 20), value, fv::DIM);
        }
        // Buttons at the bottom, preview in whatever room is left.
        let by = area.y + area.h.saturating_sub(84);
        let top = area.y + 200;
        if !d.preview.is_empty() && by > top + 40 {
            let r = Rect::new(inner.x, top, inner.w, by - top - 12);
            fv::boxed(g, r, 6, fv::LINE, fv::FIELD);
            for (i, l) in d.preview.iter().take(((r.h - 10) / 16) as usize).enumerate() {
                {
                    let most = (r.w.saturating_sub(12) / super::fonts::CHAR_W) as usize;
                    super::fonts::mono(g, r.x + 8, r.y + 5 + i as u64 * 16, &l.chars().take(most).collect::<String>(), fv::DIM);
                }
            }
        }
        if by < area.y + 190 { return; }
        let can = fileops::can_change(&d.path);
        let half = (inner.w - 8) / 2;
        let edit = if can { Look::Plain } else { Look::Off };
        for (x, y, w, label, cmd, look) in [
            (inner.x,            by,      half, "Open",   Cmd::Open,   Look::Primary),
            (inner.x + half + 8, by,      half, "Rename", Cmd::Rename, edit),
            (inner.x,            by + 38, half, "Copy",   Cmd::Copy,   Look::Plain),
            (inner.x + half + 8, by + 38, half, "Delete", Cmd::Delete, edit),
        ] {
            let r = Rect::new(x, y, w, 30);
            fv::button(g, r, label, look, self.hover == Some(cmd));
            self.zones.push((r, cmd));
        }
    }

    fn draw_menu(&mut self, g: &Graphics, area: Rect) {
        // Keep the menu inside the window.
        let r = self.menu_rect();
        self.menu_at.0 = r.x.min((area.x + area.w).saturating_sub(r.w + 8)).max(area.x);
        self.menu_at.1 = r.y.min((area.y + area.h).saturating_sub(r.h + 8)).max(area.y);
        let r = self.menu_rect();
        g.draw_soft_shadow(r.x, r.y, r.w, r.h, 10, 0x60);
        fv::boxed(g, r, 8, fv::LINE, fv::PANEL);
        let Some(menu) = &self.menu else { return };
        // Only the menu reacts to the pointer while it is open.
        self.zones.clear();
        for (i, &(cmd, label, keys)) in menu.iter().enumerate() {
            let row = Rect::new(r.x + 5, r.y + 5 + i as u64 * 30, r.w - 10, 30);
            if self.hover == Some(cmd) { fv::smooth(g, row, 6, fv::selected()); }
            let color = if cmd == Cmd::Delete { fv::WARN_TEXT } else { fv::TEXT };
            fv::text(g, Rect::new(row.x + 10, row.y, 110, row.h), label, color);
            let w = super::fonts::get_text_width(keys);
            fv::text(g, Rect::new(row.x + row.w - w - 10, row.y, w, row.h), keys, fv::FAINT);
            self.zones.push((row, cmd));
        }
    }
}
