//! Every open window at once, small, to switch between them.

extern crate alloc;
use alloc::vec::Vec;

use super::file_view::{self as fv, Rect};
use super::graphics::Graphics;
use super::icons::{self, Sign};
use super::theme::{self, BAR_H};
use super::window_manager::WindowManager;
use super::{apps, fonts};

/// A window's picture, in device pixels. A minimized one has none.
pub struct Picture { pub window: usize, pub size: (u64, u64), pub pixels: Vec<u32> }

pub enum Outcome { Close, Show(usize), CloseWindow(usize) }

pub struct Overview {
    pub open: bool,
    pictures: Vec<Picture>,
    hover:    Option<usize>,
    screen:   (u64, u64),
}

const GAP: u64 = 28;
const LABEL: u64 = 34;

impl Overview {
    pub fn new(screen: (u64, u64)) -> Self { Self { open: false, pictures: Vec::new(), hover: None, screen } }

    /// How large the pictures of `count` windows may be.
    fn cell(&self, count: usize) -> (u64, u64, u64) {
        let n = count.max(1) as u64;
        let columns = (1..=n).find(|c| c * c >= n).unwrap_or(1);
        let rows = n.div_ceil(columns);
        let (w, h) = (self.screen.0 - 120, self.screen.1 - BAR_H - 80);
        (columns, (w / columns - GAP).min(self.screen.0 / 2), (h / rows).saturating_sub(GAP + LABEL).min(self.screen.1 / 2))
    }

    /// The size of a window's picture.
    pub fn picture_size(&self, count: usize, w: u64, h: u64) -> (u64, u64) {
        let (_, cw, ch) = self.cell(count);
        let (w, h) = (w.max(1), h.max(1));
        if w <= cw && h <= ch { (w, h) } else if w * ch > h * cw { (cw, (h * cw / w).max(1)) } else { ((w * ch / h).max(1), ch) }
    }

    pub fn show(&mut self, pictures: Vec<Picture>) {
        self.pictures = pictures;
        self.hover = None;
        self.open = true;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.pictures = Vec::new();
    }

    /// The window is gone.
    pub fn forget(&mut self, window: usize) { self.pictures.retain(|p| p.window != window); self.hover = None; }

    fn places(&self) -> Vec<Rect> {
        let count = self.pictures.len();
        let (columns, cw, ch) = self.cell(count);
        let rows = (count as u64).div_ceil(columns);
        let top = BAR_H + (self.screen.1 - BAR_H).saturating_sub(rows * (ch + GAP + LABEL)) / 2;
        self.pictures.iter().enumerate().map(|(i, p)| {
            let (row, col) = (i as u64 / columns, i as u64 % columns);
            let in_row = columns.min(count as u64 - row * columns);
            let left = (self.screen.0 - (in_row * (cw + GAP) - GAP)) / 2;
            Rect::new(left + col * (cw + GAP), top + row * (ch + GAP + LABEL), cw, ch).centered(p.size.0, p.size.1)
        }).collect()
    }

    fn cross(r: Rect) -> Rect { Rect::new(r.x + r.w - 14, r.y - 12, 26, 26) }

    pub fn mouse_move(&mut self, mx: u64, my: u64) -> bool {
        let hover = self.places().iter().position(|r| r.has(mx, my) || Self::cross(*r).has(mx, my));
        core::mem::replace(&mut self.hover, hover) != hover
    }

    pub fn click(&self, mx: u64, my: u64) -> Outcome {
        for (r, p) in self.places().iter().zip(&self.pictures) {
            if Self::cross(*r).has(mx, my) { return Outcome::CloseWindow(p.window); }
            if r.has(mx, my) { return Outcome::Show(p.window); }
        }
        Outcome::Close
    }

    pub fn draw(&self, g: &Graphics, wm: &WindowManager) {
        if self.pictures.is_empty() {
            fv::text_centered(g, Rect::new(0, self.screen.1 / 2 - 10, self.screen.0, 20), "No window is open", theme::DIM);
        }
        for (i, (r, p)) in self.places().iter().zip(&self.pictures).enumerate() {
            let Some(w) = wm.get_window(p.window) else { continue };
            let hot = self.hover == Some(i);
            g.draw_soft_shadow(r.x, r.y, r.w, r.h, 18, 0x60);
            if hot { g.fill_smooth_rect(r.x - 4, r.y - 4, r.w + 8, r.h + 8, 8, theme::accent()); }
            let icon = |x, y, size| match apps::index(w.app) {
                Some(a) => icons::draw(g, x, y, size, apps::APPS[a].icon),
                None    => icons::letter(g, x, y, size, w.title),
            };
            if p.pixels.is_empty() {
                g.fill_rect(r.x, r.y, r.w, r.h, theme::PANEL);
                let size = 64.min(r.h / 2);
                icon(r.x + (r.w - size) / 2, r.y + (r.h - size) / 2, size);
            } else {
                g.blit(r.x, r.y, r.w, r.h, r.w * g.scale(), &p.pixels);
            }
            let title = fv::fit_bold(w.title, self.cell(self.pictures.len()).1.saturating_sub(40));
            let x = r.x + r.w / 2 - (fonts::bold_width(&title) + 28).min(r.x * 2 + r.w) / 2;
            icon(x, r.y + r.h + 12, 20);
            fonts::draw_string_bold(g, x + 28, r.y + r.h + 14, &title, theme::TEXT);
            if hot {
                let c = Self::cross(*r);
                g.fill_smooth_rect(c.x, c.y, c.w, c.h, 13, theme::DANGER);
                icons::sign(g, c.x + 6, c.y + 6, 14, Sign::Close, 0xFFFFFFFF);
            }
        }
    }
}

/// Make a picture smaller: each new pixel is the mean of those it stands for.
pub fn shrink(from: &[u32], stride: u64, at: (u64, u64), size: (u64, u64), to: (u64, u64)) -> Vec<u32> {
    let mut out = Vec::with_capacity((to.0 * to.1) as usize);
    for y in 0..to.1 {
        let (y0, y1) = (y * size.1 / to.1, ((y + 1) * size.1 / to.1).max(y * size.1 / to.1 + 1));
        for x in 0..to.0 {
            let (x0, x1) = (x * size.0 / to.0, ((x + 1) * size.0 / to.0).max(x * size.0 / to.0 + 1));
            let mut sum = [0u64; 3];
            for sy in y0..y1 {
                for sx in x0..x1 {
                    let p = from.get(((at.1 + sy) * stride + at.0 + sx) as usize).copied().unwrap_or(0);
                    sum[0] += (p >> 16 & 0xFF) as u64; sum[1] += (p >> 8 & 0xFF) as u64; sum[2] += (p & 0xFF) as u64;
                }
            }
            let n = (x1 - x0) * (y1 - y0);
            out.push(0xFF00_0000 | ((sum[0] / n) << 16 | (sum[1] / n) << 8 | sum[2] / n) as u32);
        }
    }
    out
}
