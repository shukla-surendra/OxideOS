//! The bar along the top of the screen: the launcher, the overview, the name
//! of the window in front, the clock, and the way to the quick settings.

use super::file_view::{fit, Rect};
use super::graphics::Graphics;
use super::icons::{self, Sign};
use super::theme::{self, BAR_H};
use super::window_manager::WindowManager;
use super::{calendar, fonts, prefs::{self, Key}, wallpapers};
use crate::kernel::net;

#[derive(Clone, Copy, PartialEq)]
pub enum Part { Launcher, Overview, Clock, Tray }

pub struct Bar { width: u64, hover: Option<Part> }

impl Bar {
    pub fn new(width: u64) -> Self { Self { width, hover: None } }

    fn rect(&self, part: Part) -> Rect {
        let (x, w) = match part {
            Part::Launcher => (6, 38),
            Part::Overview => (46, 34),
            Part::Clock    => (self.width / 2 - 100, 200),
            Part::Tray     => (self.width - 124, 118),
        };
        Rect::new(x, 3, w, BAR_H - 6)
    }

    pub fn part_at(&self, mx: u64, my: u64) -> Option<Part> {
        // The very edge of the screen counts too: it is easy to hit.
        [Part::Launcher, Part::Overview, Part::Clock, Part::Tray].into_iter()
            .find(|&p| my < BAR_H && self.rect(p).has(mx.max(6).min(self.width - 7), BAR_H / 2))
    }

    pub fn mouse_move(&mut self, mx: u64, my: u64) -> bool {
        let hover = self.part_at(mx, my);
        core::mem::replace(&mut self.hover, hover) != hover
    }

    /// `open` is the part whose panel is showing.
    pub fn draw(&self, g: &Graphics, wm: &WindowManager, open: Option<Part>) {
        wallpapers::restore(g, 0, 0, self.width, BAR_H);
        g.shade_rect(0, 0, self.width, BAR_H, 0xFF101116, 190);

        for part in [Part::Launcher, Part::Overview, Part::Clock, Part::Tray] {
            let r = self.rect(part);
            let light = if open == Some(part) { 56 } else if self.hover == Some(part) { 30 } else { continue };
            g.shade_smooth_rect(r.x, r.y, r.w, r.h, 8, 0xFFFFFFFF, light);
        }
        icons::sign(g, 16, 7, 18, Sign::Logo, theme::accent_light());
        icons::sign(g, 54, 7, 18, Sign::Windows, theme::TEXT);

        if let Some(w) = wm.get_focused().and_then(|id| wm.get_window(id)) {
            let title = fit(w.title, (self.width / 2 - 100).saturating_sub(110));
            fonts::draw_string_bold(g, 94, 8, &title, theme::TEXT);
        }

        let clock = calendar::clock_text();
        fonts::draw_string(g, (self.width - fonts::get_text_width(&clock)) / 2, 8, &clock, theme::TEXT);

        let x = self.rect(Part::Tray).x;
        let net_color = if net::is_present() { theme::TEXT } else { theme::FAINT };
        for (i, (sign, color)) in [(Sign::Globe, net_color), (icons::speaker(prefs::get(Key::Volume)), theme::TEXT), (Sign::Sun, theme::TEXT), (Sign::Power, theme::TEXT)].into_iter().enumerate() {
            icons::sign(g, x + 12 + i as u64 * 26, 8, 16, sign, color);
        }
    }
}
