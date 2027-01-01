//! Short messages at the top right that go away by themselves.

extern crate alloc;
use alloc::{string::String, vec::Vec};

use super::file_view::{self as fv, Rect};
use super::fonts;
use super::graphics::Graphics;
use super::icons::{self, Sign};
use super::theme::{self, BAR_H, TITLE_H};
use crate::kernel::timer;

const W: u64 = 348;
const H: u64 = 70;
const MOST: usize = 4;
/// How long one stays, in hundredths of a second.
const STAY: u64 = 500;

struct Toast { title: String, body: String, bad: bool, until: u64, open: Option<String> }

pub struct Notifications { screen_w: u64, toasts: Vec<Toast> }

impl Notifications {
    pub fn new(screen_w: u64) -> Self { Self { screen_w, toasts: Vec::new() } }

    pub fn push(&mut self, title: &str, body: &str, bad: bool) {
        // The same again (copying twice, say) takes the older one's place.
        self.toasts.retain(|t| t.title != title);
        if self.toasts.len() == MOST { self.toasts.remove(0); }
        let until = unsafe { timer::get_ticks() } + STAY;
        self.toasts.push(Toast { title: String::from(title), body: String::from(body), bad, until, open: None });
    }

    /// One that opens a file when it is clicked.
    pub fn push_file(&mut self, title: &str, body: &str, path: String) {
        self.push(title, body, false);
        if let Some(t) = self.toasts.last_mut() { t.open = Some(path); }
    }

    pub fn clear(&mut self) { self.toasts.clear(); }

    /// Whether one just went away.
    pub fn tick(&mut self) -> bool {
        if self.toasts.is_empty() { return false; }
        let (now, before) = (unsafe { timer::get_ticks() }, self.toasts.len());
        self.toasts.retain(|t| now < t.until);
        self.toasts.len() != before
    }

    /// Below the title bar of a window that fills the screen, whose buttons
    /// are in that corner.
    fn place(&self, i: usize) -> Rect { Rect::new(self.screen_w - W - 12, BAR_H + TITLE_H + 10 + i as u64 * (H + 10), W, H) }

    fn at(&self, mx: u64, my: u64) -> Option<usize> { (0..self.toasts.len()).find(|&i| self.place(i).has(mx, my)) }

    pub fn has(&self, mx: u64, my: u64) -> bool { self.at(mx, my).is_some() }

    /// A click sends it away. Gives the file to open, if there is one.
    pub fn click(&mut self, mx: u64, my: u64) -> Option<Option<String>> { self.at(mx, my).map(|i| self.toasts.remove(i).open) }

    pub fn draw(&self, g: &Graphics) {
        for (i, t) in self.toasts.iter().enumerate() {
            let r = self.place(i);
            fv::panel(g, r, 12);
            g.fill_smooth_rect(r.x + 14, r.y + 17, 36, 36, 18, if t.bad { theme::DANGER } else { theme::accent() });
            icons::sign(g, r.x + 23, r.y + 26, 18, if t.bad { Sign::Close } else { Sign::Logo }, 0xFFFFFFFF);
            let w = r.w - 80;
            fonts::draw_string_bold(g, r.x + 64, r.y + 16, &fv::fit_bold(&t.title, w), theme::TEXT);
            fonts::draw_string(g, r.x + 64, r.y + 37, &fv::fit(&t.body, w), theme::DIM);
        }
    }
}
