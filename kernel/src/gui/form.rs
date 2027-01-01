//! A box over a window with a few fields to fill in: for accounts and passwords.

extern crate alloc;
use alloc::{string::String, vec::Vec};

use super::file_view::{self as fv, Answer, Look, Rect, TextField};
use super::graphics::Graphics;
use super::{fonts, theme};

pub struct Form {
    title:   String,
    fields:  Vec<(&'static str, TextField, Rect)>,
    ok:      &'static str,
    pub cancel: &'static str,
    at:      usize,
    pub error: &'static str,
    buttons: [Rect; 2], // cancel, ok
    hover:   Option<usize>,
}

impl Form {
    /// The fields: their names, and whether what is typed there stays hidden.
    pub fn new(title: String, fields: &[(&'static str, bool)], ok: &'static str) -> Self {
        let fields = fields.iter().map(|&(label, secret)| (label, TextField::new(secret), Rect::default())).collect();
        Self { title, fields, ok, cancel: "Cancel", at: 0, error: "", buttons: [Rect::default(); 2], hover: None }
    }

    pub fn set(&mut self, field: usize, text: &str) { self.fields[field].1.set(text, true); }
    /// The field that is being filled in.
    pub fn at(&self) -> usize { self.at }
    pub fn text(&self, field: usize) -> &str { &self.fields[field].1.text }

    pub fn key(&mut self, ev: u16) -> Answer {
        match ev {
            0x1B => return Answer::Cancel,
            10 | 13 if self.at + 1 == self.fields.len() => return Answer::Ok,
            9 | 10 | 13 => self.at = (self.at + 1) % self.fields.len(),
            _ => if self.fields[self.at].1.key(ev) { self.error = ""; },
        }
        Answer::None
    }

    pub fn click(&mut self, mx: u64, my: u64) -> Answer {
        if let Some(i) = self.fields.iter().position(|f| f.2.has(mx, my)) { self.at = i; }
        if self.buttons[0].has(mx, my) { Answer::Cancel } else if self.buttons[1].has(mx, my) { Answer::Ok } else { Answer::None }
    }

    pub fn mouse_move(&mut self, mx: u64, my: u64) -> bool {
        let h = self.buttons.iter().position(|b| b.has(mx, my));
        core::mem::replace(&mut self.hover, h) != h
    }

    pub fn draw(&mut self, g: &Graphics, area: Rect) {
        g.shade_rect(area.x, area.y, area.w, area.h, 0, 130);
        let (w, h) = self.size();
        self.draw_at(g, area.centered(w, h));
    }

    pub fn size(&self) -> (u64, u64) { (440, 128 + self.fields.len() as u64 * 62) }

    pub fn draw_at(&mut self, g: &Graphics, r: Rect) {
        g.draw_soft_shadow(r.x, r.y, r.w, r.h, 14, 0x60);
        fv::boxed(g, r, 12, theme::LINE, theme::PANEL);
        fonts::draw_string_bold(g, r.x + 22, r.y + 18, &fv::fit_bold(&self.title, r.w - 44), theme::TEXT);
        for (i, (label, field, place)) in self.fields.iter_mut().enumerate() {
            let y = r.y + 48 + i as u64 * 62;
            fonts::draw_string(g, r.x + 22, y, label, theme::DIM);
            *place = Rect::new(r.x + 22, y + 20, r.w - 44, 34);
            field.draw(g, *place, "", i == self.at);
        }
        let y = r.y + r.h - 48;
        fv::text(g, Rect::new(r.x + 22, y - 28, r.w - 44, 22), self.error, theme::WARN_TEXT);
        self.buttons = [Rect::new(r.x + r.w - 232, y, 100, 32), Rect::new(r.x + r.w - 122, y, 100, 32)];
        fv::button(g, self.buttons[0], self.cancel, Look::Plain, self.hover == Some(0));
        fv::button(g, self.buttons[1], self.ok, Look::Primary, self.hover == Some(1));
    }
}
