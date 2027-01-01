//! The screen that asks who is there: before the desktop begins, and when it is locked.
//! At the first start from a disk it asks the computer's owner for a name and a password.

extern crate alloc;
use alloc::{format, string::String, vec::Vec};

use super::file_view::{self as fv, Answer, Look, Rect, TextField};
use super::form::Form;
use super::graphics::Graphics;
use super::icons::{self, Sign};
use super::terminal::{EVENT_ARROW_DOWN, EVENT_ARROW_UP};
use super::theme;
use super::{calendar, fonts, prefs, settings, wallpapers};
use crate::kernel::accounts::{self, Account};
use crate::kernel::fs::{ext2, rootfs};
use crate::kernel::proc::hostname;
use crate::kernel::{proc::ids, shutdown, timer};

#[derive(Clone, Copy, PartialEq)]
enum Part { Person(usize), Enter, Restart, Off }

pub enum Outcome { None, Redraw, In(Account) }

pub struct Login {
    screen: (u64, u64),
    people: Vec<Account>,
    at:     usize,
    field:  TextField,
    error:  &'static str,
    /// The desktop is locked, and only the one who is logged in gets back to it.
    pub locked: bool,
    /// Somebody just logged out: until when their programs may take to end.
    pub leaving: Option<u64>,
    hover:  Option<Part>,
    sure:   Option<Part>,
    /// The questions of the first start, and whether the name to log in with was typed
    /// there. Until then it follows the full name.
    setup:  Option<(Form, bool)>,
}

/// Is there once the questions of the first start were answered or put off.
use crate::kernel::accounts::ASKED as DONE;

const CARD: (u64, u64) = (380, 252);

/// The round sign of a person: the first letter of their name.
pub fn face(g: &Graphics, x: u64, y: u64, size: u64, who: &Account) {
    g.fill_smooth_rect(x, y, size, size, size / 2, theme::accent());
    let letter: String = who.title().chars().next().into_iter().flat_map(char::to_uppercase).collect();
    if size >= 60 {
        fonts::draw_string_large(g, x + (size - fonts::large_width(&letter)) / 2, y + size / 2 - 16, &letter, 0xFFFFFFFF, 32, true);
    } else {
        fonts::draw_string_bold(g, x + (size - fonts::bold_width(&letter)) / 2, y + size / 2 - 8, &letter, 0xFFFFFFFF);
    }
}

/// Give the computer's owner and the computer the names and the password of the form.
fn set_up(form: &Form) -> Result<(), &'static str> {
    let [full, name, password, again, host] = core::array::from_fn(|i| form.text(i).trim_matches(if i == 2 || i == 3 { '\0' } else { ' ' }));
    if name.is_empty() { return Err("Enter a name to log in with"); }
    if !accounts::good_name(name) { return Err("The name to log in with needs small letters a to z"); }
    if password != again { return Err("The two passwords are not the same"); }
    if !hostname::good(host) { return Err("The computer's name can have letters, digits and -"); }
    // Programs learn it too. Websites that find a clock from elsewhere may take a browser for a robot.
    let place = form.text(5).trim();
    let zone = settings::zone_named(place);
    if zone.is_none() && !place.is_empty() { return Err("That place isn't known. Try a larger city, or +5:30"); }
    let said = |r: Result<(), i64>| r.map_err(|e| if e == -17 { "That name is taken by the system" } else { "That could not be saved" });
    let owner = accounts::owner();
    said(accounts::set_full_name(&owner.name, full))?;
    said(accounts::rename(&owner.name, name))?;
    if !password.is_empty() { said(accounts::set_password(name, password))?; }
    if let Some(zone) = zone { prefs::set(prefs::Key::Zone, zone); prefs::save(); }
    said(hostname::set(host))
}

impl Login {
    fn of(screen: (u64, u64), people: Vec<Account>, locked: bool) -> Self {
        let field = TextField::new(true);
        Self { screen, people, at: 0, field, error: "", locked, leaving: None, hover: None, sure: None, setup: None }
    }
    pub fn new(screen: (u64, u64)) -> Self { Self::of(screen, accounts::people(), false) }
    pub fn lock(screen: (u64, u64), who: &Account) -> Self { Self::of(screen, alloc::vec![who.clone()], true) }

    /// Whether this is the first start from this disk, and its owner was not asked yet.
    pub fn first_start() -> bool { ext2::usage().is_some() && rootfs::stat(DONE).is_none() }

    pub fn setup(screen: (u64, u64)) -> Self {
        let mut form = Form::new(String::from("A few questions before you start"), &[("Your name", false),
            ("Name to log in with: also that of your home folder", false), ("Password, or nothing to start without one", true),
            ("The same again", true), ("Name of this computer", false),
            ("A large city near you, for the clock, or a time such as +5:30", false)], "Start");
        form.cancel = "Later";
        form.set(4, hostname::get());
        Self { setup: Some((form, false)), ..Self::of(screen, alloc::vec![accounts::owner()], false) }
    }

    /// Go on with the questions after a key or a click.
    fn answer(&mut self, answer: Answer) -> Outcome {
        let Some((form, typed)) = &mut self.setup else { return Outcome::None };
        if !*typed {
            let first: String = form.text(0).split_whitespace().next().unwrap_or("").chars()
                .filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_lowercase()).skip_while(char::is_ascii_digit).take(31).collect();
            if form.text(1) != first { form.set(1, &first); }
        }
        match answer {
            Answer::Ok => match set_up(form) { Ok(()) => {} Err(e) => { form.error = e; return Outcome::Redraw } },
            Answer::Cancel => {}
            _ => return Outcome::Redraw,
        }
        let _ = rootfs::write(DONE, b"");
        self.setup = None;
        Outcome::In(accounts::owner())
    }

    fn choose(&mut self, i: usize) {
        self.at = i;
        self.field.set("", false);
        self.error = "";
    }

    fn enter(&mut self) -> Outcome {
        if self.leaving.is_some() { return Outcome::None; }
        let Some(who) = self.people.get(self.at) else { return Outcome::None };
        if who.is_owner() && !accounts::needed() { return Outcome::In(who.clone()); }
        // This part of the kernel asks, and no user: others can't make it wait.
        let before = ids::act_as(Some(accounts::owner().ids()));
        let result = accounts::check(&who.name, &self.field.text);
        ids::act_as(before);
        self.field.set("", false);
        match result {
            Ok(who) => return Outcome::In(who),
            Err(-11) => self.error = "Wait a moment before you try again",
            Err(_) => self.error = "That is not the right password",
        }
        Outcome::Redraw
    }

    pub fn key(&mut self, ev: u16) -> Outcome {
        if let Some((form, typed)) = &mut self.setup {
            let answer = form.key(ev);
            *typed |= form.at() == 1 && !matches!(ev, 9 | 10 | 13);
            return self.answer(answer);
        }
        let count = self.people.len();
        match ev {
            10 | 13 => return self.enter(),
            9 | EVENT_ARROW_DOWN if count > 1 => self.choose((self.at + 1) % count),
            EVENT_ARROW_UP if count > 1 => self.choose((self.at + count - 1) % count),
            0x1B => { self.field.set("", false); self.sure = None; }
            _ => if self.field.key(ev) { self.error = ""; },
        }
        Outcome::Redraw
    }

    fn card(&self) -> Rect { Rect::new((self.screen.0 - CARD.0) / 2, (self.screen.1 * 2 / 5).max(150), CARD.0, CARD.1) }

    fn parts(&self) -> Vec<(Part, Rect)> {
        let (c, (w, h)) = (self.card(), self.screen);
        let mut parts = alloc::vec![
            (Part::Enter, Rect::new(c.x + c.w - 74, c.y + 172, 40, 40)),
            (Part::Restart, Rect::new(w - 240, h - 52, 104, 34)),
            (Part::Off, Rect::new(w - 126, h - 52, 104, 34)),
        ];
        // The others, in rows below.
        if self.people.len() > 1 {
            const W: u64 = 180;
            let columns = ((w - 40) / (W + 10)).min(4).min(self.people.len() as u64).max(1);
            let left = (w - columns * (W + 10) + 10) / 2;
            for i in 0..self.people.len() as u64 {
                let r = Rect::new(left + i % columns * (W + 10), c.y + c.h + 24 + i / columns * 54, W, 46);
                if r.y + r.h < h - 60 { parts.push((Part::Person(i as usize), r)); }
            }
        }
        parts
    }

    pub fn mouse_move(&mut self, mx: u64, my: u64) -> bool {
        if let Some((form, _)) = &mut self.setup { return form.mouse_move(mx, my); }
        let hover = self.parts().into_iter().find(|p| p.1.has(mx, my)).map(|p| p.0);
        core::mem::replace(&mut self.hover, hover) != hover
    }

    pub fn click(&mut self, mx: u64, my: u64) -> Outcome {
        if let Some((form, _)) = &mut self.setup { let answer = form.click(mx, my); return self.answer(answer); }
        let sure = self.sure.take();
        match self.parts().into_iter().find(|p| p.1.has(mx, my)).map(|p| p.0) {
            Some(Part::Person(i)) => self.choose(i),
            Some(Part::Enter) => return self.enter(),
            Some(p) if sure != Some(p) => self.sure = Some(p),
            Some(p) => shutdown::request(p == Part::Restart),
            None => {}
        }
        Outcome::Redraw
    }

    /// Whether those who left are gone, and somebody else can come.
    pub fn is_ready(&mut self) -> bool {
        use crate::kernel::scheduler::{signal_seat, SIGKILL};
        let Some(until) = self.leaving else { return true };
        if signal_seat(if unsafe { timer::get_ticks() } < until { 0 } else { SIGKILL }) { return false; }
        self.leaving = None;
        true
    }

    pub fn draw(&mut self, g: &Graphics) {
        let (w, h) = self.screen;
        wallpapers::glass(g, Rect::new(0, 0, w, h), 0, 0xFF0C0C0E, 90);
        if let Some((form, _)) = &mut self.setup {
            let (fw, fh) = form.size();
            let top = (h.saturating_sub(fh + 90)) / 2;
            let title = "Welcome to OxideOS";
            fonts::draw_string_large(g, (w - fonts::large_width(title).min(w)) / 2, top, title, theme::TEXT, 32, true);
            let below = "You can change all of this later, in Settings";
            fonts::draw_string(g, (w - fonts::get_text_width(below).min(w)) / 2, top + 44, below, theme::DIM);
            return form.draw_at(g, Rect::new((w - fw.min(w)) / 2, top + 84, fw, fh));
        }
        let c = self.card();
        let middle = |text: &str, y: u64, width: u64| Rect::new((w - width.min(w)) / 2, y, 0, 0).x.min(w - fonts::get_text_width(text).min(w));
        let (clock, date) = (calendar::now_text(), calendar::date_text());
        fonts::draw_string_large(g, middle(&clock, 0, fonts::large_width(&clock)), c.y - 104, &clock, theme::TEXT, 32, true);
        fonts::draw_string(g, middle(&date, 0, fonts::get_text_width(&date)), c.y - 64, &date, theme::DIM);

        fv::panel(g, c, 18);
        let Some(who) = self.people.get(self.at) else { return };
        face(g, w / 2 - 36, c.y + 24, 72, who);
        let title = fv::fit_bold(who.title(), c.w - 40);
        fonts::draw_string_bold(g, (w - fonts::bold_width(&title)) / 2, c.y + 110, &title, theme::TEXT);
        let below = if self.leaving.is_some() { "Logging out" } else if self.locked { "Locked" } else { &who.name };
        fonts::draw_string(g, (w - fonts::get_text_width(below)) / 2, c.y + 132, below, theme::DIM);
        self.field.draw(g, Rect::new(c.x + 34, c.y + 172, c.w - 116, 40), "Password", self.leaving.is_none());
        fv::text_centered(g, Rect::new(c.x, c.y + 218, c.w, 24), self.error, theme::WARN_TEXT);

        for (part, r) in self.parts() {
            let hot = self.hover == Some(part);
            match part {
                Part::Enter => {
                    fv::button(g, r, "", Look::Primary, hot);
                    icons::sign(g, r.x + 12, r.y + 12, 16, Sign::Right, 0xFFFFFFFF);
                }
                Part::Person(i) => {
                    let here = i == self.at;
                    g.shade_smooth_rect(r.x, r.y, r.w, r.h, 10, 0xFFFFFFFF, if here { 48 } else if hot { 32 } else { 14 });
                    face(g, r.x + 8, r.y + 8, 30, &self.people[i]);
                    fv::text(g, Rect::new(r.x + 48, r.y, r.w - 54, r.h), self.people[i].title(), if here { theme::TEXT } else { theme::DIM });
                }
                Part::Restart | Part::Off => {
                    let sure = self.sure == Some(part);
                    let label = if sure { "Sure?" } else if part == Part::Off { "Shut down" } else { "Restart" };
                    fv::button(g, r, label, if sure { Look::Danger } else { Look::Plain }, hot);
                }
            }
        }
        let name = format!("{} {}", crate::version::NAME, crate::version::VERSION);
        fonts::draw_string(g, 24, h - 43, &name, theme::DIM);
    }
}
