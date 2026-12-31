//! The Open / Save As dialog, drawn over the window that asked for it.

extern crate alloc;
use alloc::{format, string::String};

use super::file_view::{self as fv, Answer, DirView, Glyph, Look, Prompt, Rect, TextField, ViewEvent, PLACES};
use super::fileops;
use super::graphics::Graphics;
use super::terminal::{EVENT_ARROW_DOWN, EVENT_ARROW_UP, EVENT_PAGE_DOWN, EVENT_PAGE_UP};

#[derive(Clone, Copy, PartialEq)]
pub enum Mode { Open, Save }

pub enum Outcome { Pending, Cancelled, Chosen(String) }

#[derive(Clone, Copy, PartialEq)]
enum Cmd { Up, NewFolder, Cancel, Accept, Place(usize), Path(usize) }

#[derive(Clone, PartialEq)]
enum Asking { NewFolder, Replace(String) }

pub struct FileDialog {
    pub mode: Mode,
    view:   DirView,
    name:   TextField,
    prompt: Option<(Prompt, Asking)>,
    error:  Option<&'static str>,
    zones:  alloc::vec::Vec<(Rect, Cmd)>,
    hover:  Option<Cmd>,
    fat:    bool,
}

impl FileDialog {
    pub fn new(mode: Mode, dir: &str, name: &str) -> Self {
        let dir = if fileops::is_dir(dir) { dir } else { "/" };
        let mut field = TextField::default();
        field.set(name, true);
        Self {
            mode, view: DirView::new(dir, false), name: field, prompt: None, error: None,
            zones: alloc::vec::Vec::new(), hover: None, fat: fileops::fat_ready(),
        }
    }

    fn go(&mut self, path: &str) {
        self.error = None;
        self.view.go(path);
    }

    /// Act on the name field: enter a folder, or finish with a file.
    fn accept(&mut self) -> Outcome {
        let typed = String::from(self.name.text.trim());
        if typed.is_empty() {
            self.error = Some(if self.mode == Mode::Save { "Enter a file name" } else { "Choose a file" });
            return Outcome::Pending;
        }
        let path = fileops::resolve(&self.view.path, &typed);
        match fileops::stat(&path) {
            Some((true, ..)) => {
                self.go(&path);
                self.name.set("", false);
                Outcome::Pending
            }
            Some(_) if self.mode == Mode::Save && !fileops::can_write_in(fileops::parent(&path)) => {
                self.error = Some("Files can't be saved in this folder");
                Outcome::Pending
            }
            Some(_) if self.mode == Mode::Save => {
                let msg = format!("\"{}\" already exists. Replacing it overwrites its contents.",
                                  fv::fit(fileops::file_name(&path), 24 * 8));
                self.prompt = Some((Prompt::confirm("Replace this file?", msg, "Replace"), Asking::Replace(path)));
                Outcome::Pending
            }
            Some(_) => Outcome::Chosen(path),
            None if self.mode == Mode::Open => { self.error = Some("There is no file with that name"); Outcome::Pending }
            None => {
                let dir = fileops::parent(&path);
                self.error = if !fileops::is_dir(dir) { Some("That folder doesn't exist") }
                    else if !fileops::can_write_in(dir) { Some("Files can't be saved in this folder") }
                    else { fileops::bad_name(fileops::file_name(&path)) };
                if self.error.is_some() { Outcome::Pending } else { Outcome::Chosen(path) }
            }
        }
    }

    fn run(&mut self, cmd: Cmd) -> Outcome {
        match cmd {
            Cmd::Up        => { let p = String::from(fileops::parent(&self.view.path)); self.go(&p); }
            Cmd::Place(i)  => self.go(PLACES[i].1),
            Cmd::Path(d)   => { let p = fv::path_prefix(&self.view.path, d); self.go(&p); }
            Cmd::NewFolder => {
                self.prompt = Some((Prompt::name("New folder", "New folder", "Create"), Asking::NewFolder));
            }
            Cmd::Cancel    => return Outcome::Cancelled,
            Cmd::Accept    => return self.accept(),
        }
        Outcome::Pending
    }

    fn answer(&mut self, a: Answer) -> Outcome {
        if a == Answer::None { return Outcome::Pending; }
        let Some((mut prompt, asking)) = self.prompt.take() else { return Outcome::Pending };
        if a == Answer::Cancel { return Outcome::Pending; }
        match asking {
            Asking::Replace(ref path) => return Outcome::Chosen(path.clone()),
            Asking::NewFolder => {
                let name = String::from(prompt.text());
                let r = match fileops::bad_name(&name) {
                    Some(e) => Err(e),
                    None if !fileops::can_write_in(&self.view.path) => Err("Folders can't be created here"),
                    None => fileops::mkdir(&fileops::join(&self.view.path, &name)).map_err(fileops::describe),
                };
                match r {
                    Ok(())  => { let p = fileops::join(&self.view.path, &name); self.go(&p); }
                    Err(e)  => { prompt.error = Some(e); self.prompt = Some((prompt, asking)); }
                }
            }
        }
        Outcome::Pending
    }

    /// Follow what happened in the folder view.
    fn view_event(&mut self, ev: ViewEvent) -> Outcome {
        self.error = None;
        let Some(e) = self.view.selection() else { return Outcome::Pending };
        let (name, is_dir) = (e.name.clone(), e.is_dir);
        if is_dir {
            if ev == ViewEvent::Activated { let p = fileops::join(&self.view.path, &name); self.go(&p); }
            return Outcome::Pending;
        }
        self.name.set(&name, false);
        if ev == ViewEvent::Activated { self.accept() } else { Outcome::Pending }
    }

    pub fn key(&mut self, ev: u16) -> Outcome {
        if let Some((p, _)) = &mut self.prompt { let a = p.key(ev); return self.answer(a); }
        match ev {
            0x1B => return Outcome::Cancelled,
            10 | 13 => {
                // Enter opens the folder picked with the arrow keys.
                if self.view.selection().is_some_and(|e| e.is_dir) { return self.view_event(ViewEvent::Activated); }
                return self.accept();
            }
            EVENT_ARROW_UP | EVENT_ARROW_DOWN | EVENT_PAGE_UP | EVENT_PAGE_DOWN => {
                let e = self.view.key(ev);
                return self.view_event(e);
            }
            _ => if self.name.key(ev) { self.error = None; self.view.deselect(); },
        }
        Outcome::Pending
    }

    pub fn click(&mut self, mx: u64, my: u64) -> Outcome {
        if let Some((p, _)) = &self.prompt { let a = p.click(mx, my); return self.answer(a); }
        if let Some(&(_, cmd)) = self.zones.iter().find(|(r, _)| r.has(mx, my)) { return self.run(cmd); }
        match self.view.click(mx, my) {
            ViewEvent::None => Outcome::Pending,
            e => self.view_event(e),
        }
    }

    pub fn mouse_move(&mut self, mx: u64, my: u64, held: bool) -> bool {
        if let Some((p, _)) = &mut self.prompt { return p.mouse_move(mx, my); }
        let h = self.zones.iter().find(|(r, _)| r.has(mx, my)).map(|z| z.1);
        let changed = core::mem::replace(&mut self.hover, h) != h;
        self.view.mouse_move(mx, my, held) || changed
    }

    pub fn draw(&mut self, g: &Graphics, area: Rect, focused: bool) {
        self.view.refresh_if_stale();
        self.zones.clear();
        g.shade_rect(area.x, area.y, area.w, area.h, 0, 130);
        let r = area.centered(area.w.saturating_sub(24).min(760), area.h.saturating_sub(20).min(500));
        if r.w < 380 || r.h < 240 {
            fv::text_centered(g, area, "Make this window bigger, or press Esc", fv::TEXT);
            return;
        }
        g.draw_soft_shadow(r.x, r.y, r.w, r.h, 12, 0x60);
        fv::boxed(g, r, 10, fv::LINE, fv::BAR);

        // Title row: heading, up, path, new folder.
        let row = r.y + 8;
        let title = if self.mode == Mode::Save { "Save As" } else { "Open" };
        super::fonts::draw_string_bold(g, r.x + 14, row + 7, title, fv::TEXT);
        let up = Rect::new(r.x + 82, row, 30, 30);
        if self.hover == Some(Cmd::Up) { fv::smooth(g, up, 6, fv::BUTTON_ON); }
        fv::glyph(g, up.x + 7, up.y + 7, Glyph::Up, if self.view.path == "/" { fv::FAINT } else { fv::TEXT });
        self.zones.push((up, Cmd::Up));
        let new = Rect::new(r.x + r.w - 116, row, 104, 30);
        fv::button(g, new, "New folder", Look::Plain, self.hover == Some(Cmd::NewFolder));
        self.zones.push((new, Cmd::NewFolder));
        let path = Rect::new(up.x + 36, row, new.x.saturating_sub(up.x + 44), 30);
        let hover = match self.hover { Some(Cmd::Path(d)) => Some(d), _ => None };
        self.zones.extend(fv::draw_path(g, path, &self.view.path, hover).into_iter().map(|(z, d)| (z, Cmd::Path(d))));

        // Places and the folder.
        let foot = 52;
        let body = Rect::new(r.x + 1, r.y + 46, r.w - 2, r.h - 46 - foot);
        let side = if r.w >= 520 { 132 } else { 0 };
        if side > 0 {
            let hover = match self.hover { Some(Cmd::Place(i)) => Some(i), _ => None };
            self.zones.extend(fv::draw_places(g, Rect::new(body.x, body.y, side, body.h), &self.view.path, hover, self.fat)
                .into_iter().map(|(z, i)| (z, Cmd::Place(i))));
        }
        self.view.draw(g, Rect::new(body.x + side, body.y, body.w - side, body.h), focused);

        // Name and buttons.
        let y = body.y + body.h;
        g.fill_rect(body.x, y, body.w, 1, fv::LINE);
        let ok     = Rect::new(r.x + r.w - 92,  y + 11, 80, 30);
        let cancel = Rect::new(r.x + r.w - 180, y + 11, 80, 30);
        let field  = Rect::new(r.x + 62, y + 11, cancel.x.saturating_sub(r.x + 72), 30);
        fv::text(g, Rect::new(r.x + 14, y + 11, 44, 30), "Name", fv::DIM);
        self.name.draw(g, field, "File name", focused && self.prompt.is_none());
        fv::button(g, cancel, "Cancel", Look::Plain, self.hover == Some(Cmd::Cancel));
        fv::button(g, ok, if self.mode == Mode::Save { "Save" } else { "Open" }, Look::Primary, self.hover == Some(Cmd::Accept));
        self.zones.push((cancel, Cmd::Cancel));
        self.zones.push((ok, Cmd::Accept));

        if let Some(e) = self.error {
            let w = super::fonts::get_text_width(e) + 24;
            let tip = Rect::new(field.x, field.y - 38, w, 28);
            fv::boxed(g, tip, 6, fv::DANGER, 0xFF3A1E22);
            fv::text_centered(g, tip, e, fv::WARN_TEXT);
        }
        if let Some((p, _)) = &mut self.prompt { p.draw(g, r); }
    }
}
