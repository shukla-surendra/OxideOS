//! All programs, over the whole screen, with a field to search them.

extern crate alloc;
use alloc::vec::Vec;

use super::file_view::{self as fv, Rect, TextField};
use super::graphics::Graphics;
use super::terminal::{EVENT_ARROW_DOWN, EVENT_ARROW_LEFT, EVENT_ARROW_RIGHT, EVENT_ARROW_UP};
use super::theme::{self, BAR_H};
use super::{apps, fonts, icons};

pub struct Launcher {
    pub open: bool,
    search:   TextField,
    chosen:   usize, // place in `found`
    found:    Vec<usize>,
    screen:   (u64, u64),
}

pub enum Outcome { None, Redraw, Close, Launch(usize) }

const TILE_W: u64 = 148;
const SMALL_H: u64 = 44;

impl Launcher {
    pub fn new(screen: (u64, u64)) -> Self {
        Self { open: false, search: TextField::default(), chosen: 0, found: Vec::new(), screen }
    }

    pub fn show(&mut self) {
        self.open = true;
        self.search.set("", false);
        self.look();
    }

    /// Programs first, then the examples.
    fn look(&mut self) {
        let want = self.search.text.trim().to_ascii_lowercase();
        let fits = |&i: &usize| {
            let a = &apps::APPS[i];
            a.name.to_ascii_lowercase().contains(&want) || a.id.contains(&*want) || a.desc.to_ascii_lowercase().contains(&want)
        };
        let (mut first, examples): (Vec<usize>, Vec<usize>) = apps::all().into_iter().filter(fits).partition(|&i| !apps::APPS[i].example);
        // "edit" finds Edit before Notepad, which only edits.
        if !want.is_empty() { first.sort_by_key(|&i| !apps::APPS[i].name.to_ascii_lowercase().starts_with(&want)); }
        first.extend(examples);
        self.found = first;
        self.chosen = 0;
    }

    fn columns(&self) -> usize { ((self.screen.0 - 40) / TILE_W).clamp(1, 7) as usize }

    fn field(&self) -> Rect { Rect::new((self.screen.0 - 420) / 2, BAR_H + self.screen.1 / 14, 420, 44) }

    /// Where each program is, and where the heading above the examples is. Those are
    /// smaller, with their names beside the icons.
    fn places(&self) -> (Vec<Rect>, Option<(u64, u64)>) {
        let columns = self.columns();
        let split = self.examples();
        let (rows, small) = (split.div_ceil(columns) as u64, (self.found.len() - split).div_ceil(columns) as u64);
        let top = self.field().y + 76;
        let room = (self.screen.1 - top).saturating_sub(70 + if small > 0 { 40 + small * SMALL_H } else { 0 });
        let tile_h = (room / rows.max(1)).clamp(70, 134);
        let left = (self.screen.0 - columns as u64 * TILE_W) / 2;
        let second = top + rows * tile_h + 44;
        let places = (0..self.found.len()).map(|n| {
            let (n, y, h) = if n < split { (n, top, tile_h) } else { (n - split, second, SMALL_H) };
            Rect::new(left + (n % columns) as u64 * TILE_W, y + (n / columns) as u64 * h, TILE_W, h)
        }).collect();
        (places, (split < self.found.len()).then_some((left + 14, second - 28)))
    }

    /// The place of the first example in `found`.
    fn examples(&self) -> usize { self.found.iter().position(|&i| apps::APPS[i].example).unwrap_or(self.found.len()) }

    /// To the nearest program in the next row above or below.
    fn go(&mut self, up: bool) {
        let places = self.places().0;
        let Some(&from) = places.get(self.chosen) else { return };
        let next = places.iter().enumerate().filter(|(_, r)| if up { r.y < from.y } else { r.y > from.y })
            .min_by_key(|(_, r)| (r.y.abs_diff(from.y), r.x.abs_diff(from.x)));
        if let Some((n, _)) = next { self.chosen = n; }
    }

    pub fn key(&mut self, ev: u16) -> Outcome {
        let last = self.found.len().saturating_sub(1);
        match ev {
            0x1B    => return Outcome::Close,
            10 | 13 => return self.found.get(self.chosen).map_or(Outcome::None, |&i| Outcome::Launch(i)),
            EVENT_ARROW_LEFT  => self.chosen = self.chosen.saturating_sub(1),
            EVENT_ARROW_RIGHT => self.chosen = (self.chosen + 1).min(last),
            EVENT_ARROW_UP    => self.go(true),
            EVENT_ARROW_DOWN  => self.go(false),
            _ => { if !self.search.key(ev) { return Outcome::None; } self.look(); }
        }
        Outcome::Redraw
    }

    pub fn mouse_move(&mut self, mx: u64, my: u64) -> bool {
        match self.places().0.iter().position(|r| r.has(mx, my)) {
            Some(n) => core::mem::replace(&mut self.chosen, n) != n,
            None => false,
        }
    }

    pub fn click(&self, mx: u64, my: u64) -> Outcome {
        if self.field().has(mx, my) { return Outcome::None; }
        match self.places().0.iter().position(|r| r.has(mx, my)) {
            Some(n) => Outcome::Launch(self.found[n]),
            None    => Outcome::Close,
        }
    }

    pub fn draw(&self, g: &Graphics) {
        let f = self.field();
        g.shade_smooth_rect(f.x, f.y, f.w, f.h, f.h / 2, 0xFF000000, 90);
        g.stroke_smooth_rect(f.x, f.y, f.w, f.h, f.h / 2, 0xFFFFFFFF, 60);
        icons::sign(g, f.x + 16, f.y + (f.h - 18) / 2, 18, icons::Sign::Search, theme::DIM);
        self.search.draw_text(g, Rect::new(f.x + 46, f.y, f.w - 66, f.h), "Search programs", true);
        let (places, examples) = self.places();
        if let Some((x, y)) = examples { fonts::draw_string_bold(g, x, y, "Examples", theme::DIM); }
        for (n, r) in places.iter().enumerate() {
            let app = &apps::APPS[self.found[n]];
            if n == self.chosen { g.shade_smooth_rect(r.x + 6, r.y + 2, r.w - 12, r.h - 4, 14, 0xFFFFFFFF, 36); }
            if app.example {
                icons::draw(g, r.x + 14, r.y + (r.h - 24) / 2, 24, app.icon);
                fv::text(g, Rect::new(r.x + 46, r.y, r.w - 54, r.h), app.name, theme::TEXT);
                continue;
            }
            let size = r.h.saturating_sub(62).clamp(32, 68);
            let top = r.y + (r.h - size - 24) / 2;
            icons::draw(g, r.x + (r.w - size) / 2, top, size, app.icon);
            fv::text_centered(g, Rect::new(r.x + 4, top + size + 6, r.w - 8, 18), app.name, theme::TEXT);
        }
        let middle = Rect::new(0, self.screen.1 - 50, self.screen.0, 20);
        match self.found.get(self.chosen) {
            Some(&i) => fv::text_centered(g, middle, apps::APPS[i].desc, theme::DIM),
            None     => fv::text_centered(g, Rect::new(0, self.field().y + 90, self.screen.0, 20), "No program matches", theme::DIM),
        }
    }
}
