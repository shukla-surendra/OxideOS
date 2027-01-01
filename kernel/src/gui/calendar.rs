//! The clock's text, and the month it opens.

extern crate alloc;
use alloc::{format, string::String};

use super::file_view::{self as fv, civil, Rect, MONTHS};
use super::graphics::Graphics;
use super::icons::{self, Sign};
use super::prefs::{self, Key};
use super::theme::{self, BAR_H};
use super::fonts;
use crate::kernel::rtc;

pub const DAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];

/// Seconds since 1970 by the clock on the wall here.
fn local_seconds() -> u64 { (rtc::unix_time() as i64 + rtc::get_tz_offset() as i64 * 60).max(0) as u64 }

pub fn time_text(seconds: u64) -> String {
    let (h, m) = (seconds / 3600 % 24, seconds / 60 % 60);
    if prefs::on(Key::Clock24) { return format!("{:02}:{:02}", h, m); }
    format!("{}:{:02} {}", if h % 12 == 0 { 12 } else { h % 12 }, m, if h < 12 { "AM" } else { "PM" })
}

/// "Sat 26 Dec  4:32 PM"
pub fn clock_text() -> String {
    let now = local_seconds();
    let (_, month, day) = civil(now / 86_400);
    format!("{} {} {}  {}", &DAYS[weekday(now / 86_400)][..3], day, &MONTHS[month as usize - 1][..3], time_text(now))
}

/// "Saturday, 26 December 2026"
pub fn date_text() -> String {
    let days = local_seconds() / 86_400;
    let (year, month, day) = civil(days);
    format!("{}, {} {} {}", DAYS[weekday(days)], day, MONTHS[month as usize - 1], year)
}

/// "2027-01-31 16.32.05", for the name of a file.
pub fn stamp() -> String {
    let now = local_seconds();
    let (year, month, day) = civil(now / 86_400);
    format!("{year}-{month:02}-{day:02} {:02}.{:02}.{:02}", now / 3600 % 24, now / 60 % 60, now % 60)
}

pub fn now_text() -> String { time_text(local_seconds()) }

/// 0 for Sunday. 1 January 1970 was a Thursday.
fn weekday(days: u64) -> usize { ((days + 4) % 7) as usize }

pub struct Calendar {
    pub open: bool,
    screen_w: u64,
    /// Any day in the month shown, counted from 1970.
    shown:    u64,
    hover:    Option<usize>,
}

const W: u64 = 324;
const H: u64 = 356;
const CELL: (u64, u64) = (42, 34);

impl Calendar {
    pub fn new(screen_w: u64) -> Self { Self { open: false, screen_w, shown: 0, hover: None } }

    pub fn toggle(&mut self) {
        self.open = !self.open;
        self.shown = local_seconds() / 86_400;
    }

    fn area(&self) -> Rect { Rect::new((self.screen_w - W) / 2, BAR_H + 8, W, H) }

    /// The month before, today, and the month after.
    fn buttons(&self) -> [Rect; 3] {
        let a = self.area();
        [Rect::new(a.x + W - 112, a.y + 78, 30, 28), Rect::new(a.x + W - 79, a.y + 78, 30, 28), Rect::new(a.x + W - 46, a.y + 78, 30, 28)]
    }

    pub fn mouse_move(&mut self, mx: u64, my: u64) -> bool {
        let hover = self.buttons().iter().position(|b| b.has(mx, my));
        core::mem::replace(&mut self.hover, hover) != hover
    }

    /// Whether it stays open.
    pub fn click(&mut self, mx: u64, my: u64) -> bool {
        let day = civil(self.shown).2;
        match self.buttons().iter().position(|b| b.has(mx, my)) {
            Some(0) => self.shown = self.shown.saturating_sub(day),        // the last day of the month before
            Some(1) => self.shown = local_seconds() / 86_400,
            Some(_) => self.shown = self.shown - day + 1 + self.length(), // the first of the next
            None => return self.area().has(mx, my),
        }
        true
    }

    /// How many days the month shown has.
    fn length(&self) -> u64 {
        let first = self.shown + 1 - civil(self.shown).2;
        (28..=31).find(|&n| civil(first + n).2 == 1).unwrap_or(31)
    }

    pub fn draw(&self, g: &Graphics) {
        if !self.open { return; }
        let a = self.area();
        fv::panel(g, a, 14);
        let today = local_seconds() / 86_400;
        fonts::draw_string_large(g, a.x + 18, a.y + 12, &now_text(), theme::TEXT, 32, true);
        fonts::draw_string(g, a.x + 19, a.y + 48, &date_text(), theme::DIM);
        g.fill_rect(a.x + 16, a.y + 72, W - 32, 1, theme::LINE);

        let (year, month, day) = civil(self.shown);
        fonts::draw_string_bold(g, a.x + 19, a.y + 84, &format!("{} {}", MONTHS[month as usize - 1], year), theme::TEXT);
        for (i, b) in self.buttons().iter().enumerate() {
            if self.hover == Some(i) { fv::smooth(g, *b, 8, theme::BUTTON); }
            if i == 1 { g.fill_smooth_rect(b.x + 11, b.y + 10, 8, 8, 4, theme::accent()); continue; }
            icons::sign(g, b.x + 8, b.y + 7, 14, if i == 0 { Sign::Left } else { Sign::Right }, theme::DIM);
        }

        let cell = |column: u64, row: u64| Rect::new(a.x + 15 + column * CELL.0, a.y + 114 + row * CELL.1, CELL.0, CELL.1);
        // Weeks begin on Monday.
        for i in 0..7 { fv::text_centered(g, cell(i, 0), &DAYS[(i as usize + 1) % 7][..2], theme::FAINT); }
        let first = self.shown + 1 - day;
        let start = first.saturating_sub((weekday(first) as u64 + 6) % 7);
        for i in 0..42 {
            let d = start + i;
            let r = cell(i % 7, 1 + i / 7);
            let color = if d == today {
                fv::smooth(g, r.centered(30, 30), 15, theme::accent());
                0xFFFFFFFF
            } else if d < first || d >= first + self.length() { 0xFF5A5A61 }
            else if i % 7 >= 5 { theme::DIM } else { theme::TEXT };
            fv::text_centered(g, r, &format!("{}", civil(d).2), color);
        }
    }
}
