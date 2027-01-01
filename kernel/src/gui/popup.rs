//! The small menu a right click brings up on the desktop and in the dock.

extern crate alloc;
use alloc::{string::String, vec::Vec};

use super::file_view::{self as fv, Rect};
use super::fonts;
use super::graphics::Graphics;
use super::settings::Page;

#[derive(Clone, Copy, PartialEq)]
pub enum Cmd { Launch(usize), Pin(usize), Close(usize), Show(usize), CloseAll(usize), NextWallpaper, Settings(Page), Overview, Screenshot, /// A key for this window.
    Key(usize, u16) }

pub struct Popup {
    area:  Rect,
    items: Vec<(String, Option<Cmd>)>, // without a command: a line
    hover: Option<usize>,
}

const ROW: u64 = 32;
const SEP: u64 = 9;

impl Popup {
    /// At the pointer, or above it if there is no room below.
    pub fn new(items: Vec<(String, Option<Cmd>)>, (x, y): (u64, u64), screen: (u64, u64)) -> Self {
        let w = items.iter().map(|i| fonts::get_text_width(&i.0)).max().unwrap_or(0).max(150) + 36;
        let h = items.iter().map(|i| if i.1.is_some() { ROW } else { SEP }).sum::<u64>() + 12;
        let y = if y + h + 8 > screen.1 { y.saturating_sub(h) } else { y };
        Self { area: Rect::new(x.min(screen.0.saturating_sub(w + 8)), y, w, h), items, hover: None }
    }

    fn rows(&self) -> impl Iterator<Item = (usize, Rect)> + '_ {
        let mut y = self.area.y + 6;
        self.items.iter().enumerate().map(move |(i, item)| {
            let h = if item.1.is_some() { ROW } else { SEP };
            y += h;
            (i, Rect::new(self.area.x + 6, y - h, self.area.w - 12, h))
        })
    }

    pub fn mouse_move(&mut self, mx: u64, my: u64) -> bool {
        let hover = self.rows().find(|(i, r)| r.has(mx, my) && self.items[*i].1.is_some()).map(|r| r.0);
        core::mem::replace(&mut self.hover, hover) != hover
    }

    pub fn click(&self, mx: u64, my: u64) -> Option<Cmd> {
        self.rows().find(|(_, r)| r.has(mx, my)).and_then(|(i, _)| self.items[i].1)
    }

    pub fn draw(&self, g: &Graphics) {
        fv::panel(g, self.area, 10);
        for (i, r) in self.rows() {
            if self.items[i].1.is_none() { g.fill_rect(r.x + 8, r.y + SEP / 2, r.w - 16, 1, fv::LINE); continue; }
            if self.hover == Some(i) { fv::smooth(g, r, 7, fv::accent()); }
            fv::text(g, Rect::new(r.x + 12, r.y, r.w - 16, r.h), &self.items[i].0, fv::TEXT);
        }
    }
}
