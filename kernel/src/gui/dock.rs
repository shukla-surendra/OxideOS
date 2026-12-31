//! The dock at the bottom of the screen: programs to start, and the windows
//! that are open.

extern crate alloc;
use alloc::{string::String, vec::Vec};

use super::file_view::{fit, Rect};
use super::graphics::Graphics;
use super::icons::{self, Icon};
use super::prefs::{self, Key};
use super::window_manager::WindowManager;
use super::{apps, fonts, theme};

#[derive(Clone, Copy, PartialEq)]
pub enum Item {
    Launcher,
    App(usize),
    /// A window of a program that isn't in the dock.
    Window(usize),
}

pub struct Dock {
    screen: (u64, u64),
    area:   Rect,
    items:  Vec<(Rect, Item)>,
    line:   Option<u64>, // where the line before the windows is
    hover:  Option<Item>,
    shown:  bool,
    /// Brought up by the pointer at the edge of the screen.
    raised: bool,
}

const PAD: u64 = 8;
const GAP: u64 = 8; // to the edge of the screen

/// The windows of a program, from the back to the front.
pub fn windows_of(wm: &WindowManager, app: usize) -> Vec<usize> {
    wm.z_order_slice().iter().copied().filter(|&id| wm.get_window(id).is_some_and(|w| w.app == apps::APPS[app].id)).collect()
}

fn size() -> u64 { [36, 46, 58][prefs::get(Key::DockSize) as usize] }

/// How much of the screen's lower edge it takes.
pub fn height() -> u64 { if prefs::on(Key::DockHides) { 0 } else { size() + 2 * PAD + 2 * GAP } }

impl Dock {
    pub fn new(screen: (u64, u64)) -> Self {
        Self { screen, area: Rect::default(), items: Vec::new(), line: None, hover: None, shown: true, raised: false }
    }

    pub fn item_at(&self, mx: u64, my: u64) -> Option<Item> {
        self.items.iter().find(|(r, _)| self.shown && r.has(mx, my)).map(|&(_, i)| i)
    }

    pub fn has(&self, mx: u64, my: u64) -> bool { self.shown && self.area.has(mx, my) }

    pub fn mouse_move(&mut self, mx: u64, my: u64) -> bool {
        // From the edge of the screen to the top of the dock.
        let near = mx >= self.area.x && mx < self.area.x + self.area.w && my >= self.area.y;
        let raised = my + 2 >= self.screen.1 || self.raised && near;
        let hover = self.item_at(mx, my);
        core::mem::replace(&mut self.raised, raised) != raised
            || core::mem::replace(&mut self.hover, hover) != hover
    }

    /// Work out what is in it and where.
    pub fn arrange(&mut self, wm: &WindowManager) {
        self.shown = self.raised || !(prefs::on(Key::DockHides) || wm.any_filling());

        let pinned: Vec<usize> = apps::all().into_iter().filter(|&i| apps::pinned(i)).collect();
        let mut open: Vec<usize> = wm.z_order_slice().iter().copied()
            .filter(|&id| wm.get_window(id).is_some_and(|w| !pinned.iter().any(|&i| apps::APPS[i].id == w.app)))
            .collect();
        open.sort(); // they keep their places when another comes to the front

        // Smaller if it doesn't fit otherwise.
        let count = (1 + pinned.len() + open.len()) as u64;
        let line_w = if open.is_empty() { 0 } else { 13 };
        let size = size().min((self.screen.0.saturating_sub(2 * GAP + 2 * PAD + line_w) / count).saturating_sub(PAD)).max(16);
        let w = count * (size + PAD) + PAD + line_w;
        let h = size + 2 * PAD;
        self.area = Rect::new(self.screen.0.saturating_sub(w) / 2, self.screen.1 - h - GAP, w, h);

        self.items.clear();
        self.line = None;
        let mut x = self.area.x + PAD;
        let y = self.area.y + PAD;
        let fixed = core::iter::once(Item::Launcher).chain(pinned.iter().map(|&i| Item::App(i)));
        for item in fixed.chain(open.iter().map(|&id| Item::Window(id))) {
            if matches!(item, Item::Window(_)) && self.line.is_none() { self.line = Some(x + 2); x += line_w; }
            self.items.push((Rect::new(x, y, size, size), item));
            x += size + PAD;
        }
    }

    pub fn draw(&self, g: &Graphics, wm: &WindowManager, names: bool) {
        if !self.shown { return; }
        let a = self.area;
        g.draw_soft_shadow(a.x, a.y, a.w, a.h, 14, 0x48);
        super::wallpapers::glass(g, a, 18, 0xFF1C1D24, 130);
        g.stroke_smooth_rect(a.x, a.y, a.w, a.h, 18, 0xFFFFFFFF, 34);
        if let Some(x) = self.line { g.shade_rect(x, a.y + 14, 1, a.h - 28, 0xFFFFFFFF, 50); }

        let front = wm.get_focused().and_then(|id| wm.get_window(id).map(|w| (id, w.app)));
        for &(r, item) in &self.items {
            if self.hover == Some(item) { g.shade_smooth_rect(r.x - 4, r.y - 4, r.w + 8, r.h + 8, 12, 0xFFFFFFFF, 30); }
            let (open, in_front) = match item {
                Item::Launcher => { icons::draw(g, r.x, r.y, r.w, Icon::Launcher); (0, false) }
                Item::App(i) => {
                    icons::draw(g, r.x, r.y, r.w, apps::APPS[i].icon);
                    (windows_of(wm, i).len(), front.is_some_and(|f| f.1 == apps::APPS[i].id))
                }
                Item::Window(id) => {
                    let w = wm.get_window(id);
                    match w.and_then(|w| apps::index(w.app)) {
                        Some(i) => icons::draw(g, r.x, r.y, r.w, apps::APPS[i].icon),
                        None    => icons::letter(g, r.x, r.y, r.w, w.map_or("", |w| w.title)),
                    }
                    (1, front.is_some_and(|f| f.0 == id))
                }
            };
            // A dot for each window, or a line under the program in front.
            let (y, middle) = (a.y + a.h - 6, r.x + r.w / 2);
            if in_front { g.fill_smooth_rect(middle - 9, y, 18, 4, 2, theme::accent_light()); }
            else {
                let dots = open.min(3) as u64;
                for n in 0..dots { g.fill_smooth_rect(middle + n * 7 - (dots * 7 - 3) / 2, y, 4, 4, 2, 0xFFC8CAD4); }
            }
        }

        // What the pointer is on.
        if !names { return; }
        let Some(&(r, item)) = self.items.iter().find(|i| Some(i.1) == self.hover) else { return };
        let name = match item {
            Item::Launcher   => String::from("All programs"),
            Item::App(i)     => String::from(apps::APPS[i].name),
            Item::Window(id) => fit(wm.get_window(id).map_or("", |w| w.title), 320),
        };
        let w = fonts::get_text_width(&name) + 24;
        let x = (r.x + r.w / 2).saturating_sub(w / 2).min(self.screen.0.saturating_sub(w + 4));
        super::wallpapers::glass(g, Rect::new(x, a.y - 40, w, 28), 8, 0xFF0E0F13, 190);
        g.stroke_smooth_rect(x, a.y - 40, w, 28, 8, 0xFFFFFFFF, 40);
        fonts::draw_string(g, x + 12, a.y - 34, &name, theme::TEXT);
    }
}
