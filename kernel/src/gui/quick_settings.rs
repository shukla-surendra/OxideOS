//! The panel behind the signs at the right of the bar: what is changed often,
//! and the way out.

extern crate alloc;
use alloc::{format, string::String, vec::Vec};

use super::file_view::{self as fv, Look, Rect};
use super::graphics::Graphics;
use super::icons::{self, Sign};
use super::prefs::{self, Key};
use super::settings::Page;
use super::theme::{self, BAR_H};
use super::fonts;
use crate::kernel::{accounts, net, shutdown};

#[derive(Clone, Copy, PartialEq)]
enum Part { Network, Toggle(Key), Slider(Key), Person, Lock, LogOut, Settings, Restart, Off }

pub enum Outcome { Redraw, Close, Settings(Page), Lock, LogOut }

pub struct QuickSettings {
    pub open: bool,
    screen_w: u64,
    hover:    Option<Part>,
    /// Pressed once; the second time does it.
    sure:     Option<Part>,
    /// What the pointer holds.
    sliding:  Option<(Key, Rect)>,
}

const W: u64 = 348;
const H: u64 = 360;

impl QuickSettings {
    pub fn new(screen_w: u64) -> Self { Self { open: false, screen_w, hover: None, sure: None, sliding: None } }

    pub fn toggle(&mut self) { self.open = !self.open; self.sure = None; self.sliding = None; }

    fn area(&self) -> Rect { Rect::new(self.screen_w - W - 8, BAR_H + 8, W, H) }

    fn parts(&self) -> [(Part, Rect); 11] {
        let a = self.area();
        let (x, w) = (a.x + 14, W - 28);
        let third = (w - 16) / 3;
        // Without a password there is nothing to lock.
        let small = if accounts::needed() { 40 } else { 0 };
        [
            (Part::Network, Rect::new(x, a.y + 14, w, 56)),
            (Part::Toggle(Key::DockHides), Rect::new(x, a.y + 78, (w - 8) / 2, 52)),
            (Part::Toggle(Key::Clock24), Rect::new(x + (w + 8) / 2, a.y + 78, (w - 8) / 2, 52)),
            (Part::Slider(Key::Volume), Rect::new(x + 34, a.y + 146, w - 84, 26)),
            (Part::Slider(Key::Brightness), Rect::new(x + 34, a.y + 184, w - 84, 26)),
            (Part::Person, Rect::new(x, a.y + 222, w - 2 * (small + if small > 0 { 8 } else { 0 }), 56)),
            (Part::Lock, Rect::new(x + w - 2 * small - 8, a.y + 230, small, 40)),
            (Part::LogOut, Rect::new(x + w - small, a.y + 230, small, 40)),
            (Part::Settings, Rect::new(x, a.y + H - 48, third, 34)),
            (Part::Restart, Rect::new(x + third + 8, a.y + H - 48, third, 34)),
            (Part::Off, Rect::new(x + 2 * (third + 8), a.y + H - 48, third, 34)),
        ]
    }

    fn part_at(&self, mx: u64, my: u64) -> Option<(Part, Rect)> { self.parts().into_iter().find(|p| p.1.has(mx, my)) }

    fn slide(&self, key: Key, r: Rect, mx: u64) {
        let (min, max) = prefs::range(key);
        prefs::set(key, min + (fv::slider_at(r, mx) as i32 * (max - min) + 500) / 1000);
    }

    pub fn mouse_move(&mut self, mx: u64, my: u64, held: bool) -> bool {
        if !held { self.sliding = None; }
        if let Some((key, r)) = self.sliding { self.slide(key, r, mx); return true; }
        let hover = self.part_at(mx, my).map(|p| p.0);
        core::mem::replace(&mut self.hover, hover) != hover
    }

    pub fn click(&mut self, mx: u64, my: u64) -> Outcome {
        if !self.area().has(mx, my) { return Outcome::Close; }
        let sure = self.sure.take();
        let Some((part, r)) = self.part_at(mx, my) else { return Outcome::Redraw };
        match part {
            Part::Network     => return Outcome::Settings(Page::Network),
            Part::Settings    => return Outcome::Settings(Page::System),
            Part::Person      => return Outcome::Settings(Page::Accounts),
            Part::Lock        => return Outcome::Lock,
            Part::LogOut      => return Outcome::LogOut,
            Part::Toggle(key) => prefs::set(key, !prefs::on(key) as i32),
            Part::Slider(key) => { self.sliding = Some((key, r)); self.slide(key, r, mx); }
            Part::Restart | Part::Off if sure != Some(part) => self.sure = Some(part),
            Part::Restart     => { prefs::save(); shutdown::request(true) }
            Part::Off         => { prefs::save(); shutdown::request(false) }
        }
        Outcome::Redraw
    }

    pub fn draw(&self, g: &Graphics) {
        if !self.open { return; }
        fv::panel(g, self.area(), 14);
        for (part, r) in self.parts() {
            let hot = self.hover == Some(part);
            let card = |on: bool| fv::smooth(g, r, 10, match (on, hot) {
                (true, _) => theme::selected(), (_, true) => theme::BUTTON, _ => theme::RAISED });
            match part {
                Part::Network => {
                    card(false);
                    let up = net::is_present();
                    g.fill_smooth_rect(r.x + 12, r.y + 12, 32, 32, 16, if up { theme::accent() } else { theme::BUTTON_ON });
                    icons::sign(g, r.x + 19, r.y + 19, 18, Sign::Globe, 0xFFFFFFFF);
                    fonts::draw_string_bold(g, r.x + 56, r.y + 10, "Network", theme::TEXT);
                    let state = if up { address(net::get_ip()) } else { String::from("No network card found") };
                    fonts::draw_string(g, r.x + 56, r.y + 30, &state, theme::DIM);
                    icons::sign(g, r.x + r.w - 28, r.y + 20, 16, Sign::Right, theme::DIM);
                }
                Part::Toggle(key) => {
                    let on = prefs::on(key);
                    card(on);
                    let (label, sign) = if key == Key::Clock24 { ("24 hours", Sign::Clock) } else { ("Hide dock", Sign::Dock) };
                    icons::sign(g, r.x + 14, r.y + 16, 20, sign, if on { theme::accent_light() } else { theme::DIM });
                    fonts::draw_string_bold(g, r.x + 46, r.y + 10, label, theme::TEXT);
                    fonts::draw_string(g, r.x + 46, r.y + 28, if on { "On" } else { "Off" }, theme::DIM);
                }
                Part::Slider(key) => {
                    let (v, (min, max)) = (prefs::get(key), prefs::range(key));
                    let sign = if key == Key::Volume { icons::speaker(v) } else { Sign::Sun };
                    icons::sign(g, r.x - 32, r.y + 3, 20, sign, theme::DIM);
                    fv::slider(g, r, ((v - min) * 1000 / (max - min)) as u64);
                    let label = format!("{}%", v);
                    fonts::draw_string(g, r.x + r.w + 48 - fonts::get_text_width(&label), r.y + 5, &label, theme::DIM);
                }
                Part::Person => {
                    card(false);
                    let Some(who) = accounts::session() else { continue };
                    super::login::face(g, r.x + 12, r.y + 12, 32, who);
                    fonts::draw_string_bold(g, r.x + 56, r.y + 10, &fv::fit_bold(who.title(), r.w.saturating_sub(66)), theme::TEXT);
                    fonts::draw_string(g, r.x + 56, r.y + 30, if accounts::needed() { &who.name } else { "No password is set" }, theme::DIM);
                }
                Part::Lock | Part::LogOut => if r.w > 0 {
                    fv::button(g, r, "", Look::Plain, hot);
                    icons::sign(g, r.x + 11, r.y + 11, 18, if part == Part::Lock { Sign::Lock } else { Sign::Leave }, theme::TEXT);
                },
                Part::Settings => fv::button(g, r, "Settings", Look::Plain, hot),
                Part::Restart | Part::Off => {
                    let sure = self.sure == Some(part);
                    let label = if sure { "Sure?" } else if part == Part::Off { "Shut down" } else { "Restart" };
                    fv::button(g, r, label, if sure { Look::Danger } else { Look::Plain }, hot);
                }
            }
        }
        let a = self.area();
        g.fill_rect(a.x + 14, a.y + H - 64, W - 28, 1, theme::LINE);
    }
}

/// "10.0.2.15"
pub fn address(ip: [u8; 4]) -> String {
    let parts: Vec<String> = ip.iter().map(|b| format!("{}", b)).collect();
    parts.join(".")
}
