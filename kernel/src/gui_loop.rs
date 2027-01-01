//! The desktop: takes the mouse and the keyboard to where they belong, and
//! draws. `run_gui_with_mouse` is called once and never returns.

extern crate alloc;
use alloc::{format, string::String, vec::Vec};
use core::ptr;

use crate::gui::bar::{Bar, Part};
use crate::gui::calendar::{self, Calendar};
use crate::gui::dock::{self, Dock, Item};
use crate::gui::file_view::Rect;
use crate::gui::file_manager::{Action as FileAction, FileManager};
use crate::gui::graphics::{Graphics, CURSOR};
use crate::gui::launcher::{self, Launcher};
use crate::gui::login::{self, Login};
use crate::gui::menu::MenuAction;
use crate::gui::notepad::NotepadApp;
use crate::gui::notifications::Notifications;
use crate::gui::overview::{self, Overview, Picture};
use crate::gui::popup::{Cmd, Popup};
use crate::gui::prefs::{self, Key};
use crate::gui::quick_settings::{self, QuickSettings};
use crate::gui::settings::{self, Page, Settings};
use crate::gui::terminal::{self, TerminalApp};
use crate::gui::theme::{self, BAR_H, TITLE_H};
use crate::gui::widgets::Window;
use crate::gui::window_manager::{place, WindowManager, EDGE_BOTTOM, EDGE_LEFT, EDGE_RIGHT, EDGE_TOP};
use crate::gui::{apps, clipboard, fileops, mouse, previews, wallpapers};
use crate::kernel::keyboard::{self, DesktopKey};
use crate::kernel::accounts::{self, Account};
use crate::kernel::proc::ids;
use crate::kernel::{compositor, gui_proc, interrupts, programs, scheduler, timer};

/// Programs that need a terminal window to talk through.
const TERMINAL_PROGRAMS: &[&str] = &["sh", "input"];

type Area = (u64, u64, u64, u64);

fn wm() -> &'static mut WindowManager {
    // Only the GUI loop and what it calls get here.
    unsafe { &mut *ptr::addr_of_mut!(crate::WINDOW_MANAGER) }
}

fn overlap(a: Area, b: Area) -> bool { a.0 < b.0 + b.2 && b.0 < a.0 + a.2 && a.1 < b.1 + b.3 && b.1 < a.1 + a.3 }

struct Desktop<'a> {
    g:      &'a Graphics,
    screen: (u64, u64),

    terminals: Vec<TerminalApp>,
    notepads:  Vec<NotepadApp>,
    files:     Vec<FileManager>,
    settings:  Vec<Settings>,

    bar:      Bar,
    dock:     Dock,
    launcher: Launcher,
    overview: Overview,
    quick:    QuickSettings,
    calendar: Calendar,
    popup:    Option<Popup>,
    toasts:   Notifications,

    /// The window whose content the compositor may take over.
    first_terminal: usize,
    /// The windows opened so far, to place the next.
    opened: u64,
    /// Everything has to be drawn again,
    redraw: bool,
    /// or only the content of these windows,
    stale: Vec<usize>,
    /// or only the clock.
    clock: String,
    switching: Option<(Vec<usize>, usize)>,

    /// The desktop is locked, or nobody is logged in: only this is on the screen.
    login: Option<Login>,
    /// A picture of the screen, or of the window in front, is to be taken;
    take_shot: Option<bool>,
    /// and this program is writing it to that file.
    shot: Option<(scheduler::Pid, String)>,

    /// The server for the windows of Linux programs, and when to start it again.
    wayland: Option<scheduler::Pid>,
    wayland_start: u64,
}

pub unsafe fn run_gui_with_mouse(g: &Graphics) {
    let screen = g.get_dimensions();
    prefs::load();
    wm().set_screen_dimensions(screen.0, screen.1);
    unsafe { terminal::install_input_hooks(); }

    let mut d = Desktop {
        g, screen,
        terminals: Vec::new(), notepads: Vec::new(), files: Vec::new(), settings: Vec::new(),
        bar: Bar::new(screen.0), dock: Dock::new(screen), launcher: Launcher::new(screen),
        overview: Overview::new(screen), quick: QuickSettings::new(screen.0), calendar: Calendar::new(screen.0),
        popup: None, toasts: Notifications::new(screen.0),
        first_terminal: 0, opened: 0, redraw: true, stale: Vec::new(), clock: String::new(), switching: None,
        login: None, take_shot: None, shot: None, wayland: None, wayland_start: 0,
    };
    unsafe { gui_proc::init(wm(), g); }
    if accounts::needed() { d.login = Some(Login::new(screen)); } else { d.begin(accounts::owner()); }
    unsafe { crate::kernel::serial::SERIAL_PORT.write_str("Desktop ready\n"); }

    #[cfg(all(has_bash, target_arch = "x86_64"))]
    if d.login.is_none() { let _ = unsafe { scheduler::spawn(programs::BASH, "bash") }; }

    #[cfg(all(target_arch = "aarch64", feature = "program-tests"))]
    {
        let (text, bad) = ids::as_system(|| unsafe { crate::kernel::arch::aarch64::program_tests::run() });
        d.toasts.push("Test programs", &text, bad);
    }

    d.run()
}

impl Desktop<'_> {
    fn run(&mut self) -> ! {
        let mut pointer = gui_proc::Pointer::new();
        ids::as_system(crate::kernel::proc::container::start_at_boot);

        let mut cursor_drawn: Option<(i64, i64)> = None;
        let mut under_cursor = Vec::new();
        let mut last_pos = (-1i64, -1i64);
        let (mut left_before, mut right_before, mut pressed_again) = (false, false, false);
        let mut focus_before: Option<usize> = None;
        let mut last_second = u64::MAX;
        let mut said_ending = false;

        loop {
            // Again if it ends, but not all the time if it can't even start.
            let now = unsafe { timer::get_ticks() };
            if self.wayland.is_none() && now >= self.wayland_start && !said_ending && accounts::session().is_some() {
                self.wayland = programs::find("wayland").and_then(|code| unsafe { scheduler::spawn(code, "wayland") }.ok());
                self.wayland_start = now + 500;
            }
            self.after_leaving();

            unsafe { keyboard::poll(); }
            unsafe { interrupts::poll_mouse_data(); }

            let pos = mouse::get_mouse_position();
            // A press latched since the last frame counts even if the button is
            // already up again, so a click is never lost to a slow frame.
            // Released and pressed again since the last frame, as in a double click
            // while drawing is slow: show the release now and the press next frame.
            let new_press   = mouse::take_left_press();
            let press_again = new_press && left_before;
            let left = !press_again && (new_press || pressed_again || mouse::is_mouse_button_pressed(mouse::MouseButton::Left));
            pressed_again = press_again;
            let right = mouse::is_mouse_button_pressed(mouse::MouseButton::Right);

            // ── Keys ─────────────────────────────────────────────────────────
            self.desktop_keys();
            let focus = if self.modal() { None } else { wm().get_focused() };
            crate::kernel::stdin::set_open(self.terminals.iter().any(|t| Some(t.window_id()) == focus));
            let mut open_file = None;
            self.keys(focus, &mut open_file);
            // Keys go to the window that had the focus when they were pressed.
            unsafe {
                gui_proc::route_raw_keys(focus_before);
                let program = |id: Option<usize>| id.filter(|&id| gui_proc::is_proc_window(id as u32));
                while let Some(ch) = gui_proc::pop_pending_key() {
                    if let Some(id) = program(focus) { gui_proc::push_key_event(id as u32, ch); }
                }
                if focus != focus_before {
                    if let Some(id) = program(focus_before) { gui_proc::push_focus_event(id as u32, false); }
                    if let Some(id) = program(focus) { gui_proc::push_focus_event(id as u32, true); }
                    focus_before = focus;
                }
            }

            // Take the pointer off the picture before drawing below it.
            if let Some((x, y)) = cursor_drawn { self.g.restore_cursor_area(x, y, &under_cursor); }

            // ── Mouse ────────────────────────────────────────────────────────
            if let Some((x, y)) = pos {
                let (mx, my) = (x.max(0) as u64, y.max(0) as u64);
                if (x, y) != last_pos {
                    last_pos = (x, y);
                    self.mouse_moved(mx, my, left);
                }
                if left && !left_before { self.pressed(mx, my, &mut open_file); }
                let wheel = mouse::take_wheel();
                if wheel != 0 && !self.modal() { self.wheel(mx, my, wheel); }

                let under = if wm().is_dragging() { None } else { self.content_at(mx, my) };
                unsafe { pointer.update(under, (x, y), [left, right, mouse::is_mouse_button_pressed(mouse::MouseButton::Middle)]); }
                if left != left_before { self.button_to_program(mx, my, left); }

                if !left && left_before {
                    if wm().is_dragging() { self.redraw = true; }
                    wm().release_drag();
                    for t in &mut self.terminals { if t.mouse_up() { self.stale.push(t.window_id()); } }
                }
                if right && !right_before { self.right_pressed(mx, my); }
                left_before = left;
                right_before = right;
            }

            // ── What happened meanwhile ──────────────────────────────────────
            if crate::kernel::shutdown::is_ending() && !said_ending {
                said_ending = true;
                self.toasts.push("Switching off", "Programs are saving their work", false);
                self.redraw = true;
            }
            ids::as_system(|| { crate::kernel::ext2::tick(); crate::kernel::shutdown::poll(); });
            self.closing();
            if let Some(path) = open_file { self.open_file(&path); }
            if !left { prefs::save(); }
            settings::disk_changed(&mut self.settings);
            if let Some(n) = clipboard::take_copy_notice() {
                self.toasts.push("Copied", &format!("{} character{}", n, if n == 1 { "" } else { "s" }), false);
                self.redraw = true;
            }
            if self.toasts.tick() { self.redraw = true; }
            previews::poll();
            for s in &mut self.settings { if s.tick() { self.stale.push(s.window_id()); } }
            let mut new_clock = false;
            if now / 100 != last_second {
                last_second = now / 100;
                if ids::as_system(apps::reload) { self.redraw = true; self.launcher.open = false; }
                let clock = calendar::clock_text();
                new_clock = clock != self.clock;
                self.clock = clock;
                if self.login.is_some() && new_clock { self.redraw = true; }
                for s in &self.settings { if s.is_live() { self.stale.push(s.window_id()); } }
            }

            // ── Draw ─────────────────────────────────────────────────────────
            // What changed on the screen, if not all of it.
            let mut parts: Vec<Area> = Vec::new();
            if unsafe { gui_proc::take_layout_changed() } { self.redraw = true; }
            if unsafe { gui_proc::take_present_flag() } && !self.redraw && !self.hides_windows() {
                match unsafe { gui_proc::composite_dirty(self.g) } {
                    Some(places) => for p in places { self.finish_part(p); parts.push(p); },
                    None => self.redraw = true,
                }
            }
            unsafe { gui_proc::tell_sizes(); }
            if !self.redraw { self.draw_stale(&mut parts); }
            if new_clock && !self.redraw {
                if self.panel_open() { self.redraw = true; }
                else { self.bar.draw(self.g, wm(), None); parts.push((0, 0, self.screen.0, BAR_H)); }
            }
            let mut all = self.redraw;
            if self.redraw { self.draw(); }
            if self.login.is_none() && unsafe { compositor::process_messages() } { all = true; }

            // ── Tasks ────────────────────────────────────────────────────────
            if let Some(pid) = unsafe { gui_proc::overdue_close() } { unsafe { scheduler::kill(pid as scheduler::Pid); } }
            // Programs have users of their own.
            if let Some((pid, code)) = ids::as_system(|| unsafe { scheduler::tick() }) {
                for t in &mut self.terminals { t.on_task_exit(pid, code); }
                unsafe { gui_proc::on_process_exit(pid as u32); }
                if self.wayland == Some(pid) { self.wayland = None; }
                previews::ended(pid);
                if let Some((_, path)) = self.shot.take_if(|s| s.0 == pid) { self.shot_done(path, code == 0); }
                self.redraw = true;
            }
            // What was typed comes before the answer to it.
            let front = if self.login.is_some() || self.modal() { None } else { wm().get_focused() };
            for t in &mut self.terminals { if (Some(t.window_id()) == front && t.process_pending_input()) | t.poll_task_outputs() { self.stale.push(t.window_id()); } }

            if let Some(window) = self.take_shot.take() { self.screenshot(window); }

            // ── Show it ──────────────────────────────────────────────────────
            let was = cursor_drawn;
            if let Some((x, y)) = pos {
                let way = self.resize_way(x, y);
                let at = if way.is_some() { (x - 9, y - 9) } else { (x, y) };
                under_cursor = self.g.save_cursor_area(at.0, at.1);
                match way { Some(way) => self.g.draw_resize_cursor(at.0, at.1, way), None => self.g.draw_cursor(x, y, 0xFFFFFFFF) }
                cursor_drawn = Some(at);
            }
            if all { self.g.present(); }
            else {
                for &(x, y, w, h) in &parts { self.g.present_region(x as i64, y as i64, w as usize, h as usize); }
                if was != cursor_drawn {
                    for (x, y) in [was, cursor_drawn].into_iter().flatten() { self.g.present_region(x.max(0), y.max(0), CURSOR.0, CURSOR.1); }
                }
            }

            ids::as_system(|| unsafe { crate::kernel::net::poll() });
            if !scheduler::has_more_to_run() { crate::kernel::cpu::wait_for_interrupt(); }
        }
    }

    // ── What is open ─────────────────────────────────────────────────────────

    fn panel_open(&self) -> bool { self.quick.open || self.calendar.open || self.popup.is_some() }

    /// The windows aren't on the screen at all.
    fn hides_windows(&self) -> bool { self.launcher.open || self.overview.open || self.login.is_some() }

    /// Keys and the wheel don't go to the windows now.
    fn modal(&self) -> bool { self.panel_open() || self.hides_windows() }

    fn close_panels(&mut self) {
        self.launcher.open = false;
        self.overview.close();
        self.quick.open = false;
        self.calendar.open = false;
        self.popup = None;
        self.redraw = true;
    }

    /// What a click on this part of the bar does.
    fn bar_part(&mut self, part: Part) {
        let was = [self.launcher.open, self.overview.open, self.calendar.open, self.quick.open];
        self.close_panels();
        match part {
            Part::Launcher => if !was[0] { self.toasts.clear(); self.launcher.show(); },
            Part::Overview => if !was[1] { self.show_overview(); },
            Part::Clock    => if !was[2] { self.calendar.toggle(); },
            Part::Tray     => if !was[3] { self.toasts.clear(); self.quick.toggle(); }, // same place
        }
    }

    // ── Who is here ──────────────────────────────────────────────────────────

    /// Somebody logged in. From now on the desktop does everything as this user, until
    /// `log_out`; see `ids::act_as`.
    fn begin(&mut self, who: Account) {
        self.login = None;
        let welcome = if accounts::needed() { format!("Welcome, {}", who.title()) } else { String::from("Welcome to OxideOS") };
        ids::act_as(Some(who.ids()));
        accounts::set_session(Some(who));
        prefs::load();
        self.wayland_start = 0;
        self.redraw = true;
        if self.launch("terminal").is_ok() {
            self.first_terminal = self.terminals[0].window_id();
            if let Some(w) = wm().get_window(self.first_terminal) {
                unsafe { compositor::init(self.g, w.x, w.y + TITLE_H, w.width, w.height.saturating_sub(TITLE_H), theme::BG); }
            }
        }
        self.toasts.push(&welcome, "Windows key: all programs", false);
    }

    fn lock(&mut self) {
        let Some(who) = accounts::session().filter(|_| self.login.is_none()) else { return };
        if !accounts::has_password(&who.name) {
            return self.toasts.push("There is no password", "Settings, Accounts: set one to lock the screen", true);
        }
        self.close_panels();
        unsafe { compositor::disable(); }
        self.login = Some(Login::lock(self.screen, who));
    }

    fn log_out(&mut self) {
        self.close_panels();
        if let Some(id) = self.notepads.iter().find(|n| n.has_unsaved_work()).map(|n| n.window_id()) {
            self.toasts.push("Notepad", "Save your text or close it, then log out", true);
            return self.bring_up(id);
        }
        prefs::save();
        for id in wm().z_order_slice().to_vec() {
            wm().remove_window(id);
            self.window_closed(id);
        }
        self.toasts.clear();
        previews::forget();
        self.opened = 0;
        for signum in [scheduler::SIGTERM, scheduler::SIGHUP] { scheduler::signal_seat(signum); }
        accounts::set_session(None);
        ids::act_as(None);
        clipboard::clear();
        let mut login = Login::new(self.screen);
        login.leaving = Some(unsafe { timer::get_ticks() } + 300);
        self.login = Some(login);
    }

    /// The next one can come once the programs of the last one are gone.
    fn after_leaving(&mut self) {
        let Some(login) = self.login.as_mut().filter(|l| l.leaving.is_some()) else { return };
        if !login.is_ready() { return; }
        self.redraw = true;
        crate::kernel::stdin::clear();
        // What belongs to one user can't be made anew by another.
        for file in ["/tmp/wayland-0", "/tmp/wayland-0.lock"] {
            if crate::kernel::fs::rootfs::remove(file).is_ok() { crate::kernel::kobj::on_unlink(file); }
        }
        prefs::load();
        if !accounts::needed() { self.begin(accounts::owner()); }
    }

    fn login_did(&mut self, outcome: login::Outcome) {
        self.redraw |= !matches!(outcome, login::Outcome::None);
        let login::Outcome::In(who) = outcome else { return };
        if accounts::session().is_some() { self.login = None; } else { self.begin(who); }
    }

    // ── Keys ─────────────────────────────────────────────────────────────────

    fn desktop_keys(&mut self) {
        match keyboard::take_desktop_key() {
            DesktopKey::None => {}
            _ if self.login.is_some() => {}
            DesktopKey::Lock => self.lock(),
            key @ (DesktopKey::Copy | DesktopKey::Paste) => if let Some(id) = wm().get_focused() {
                let copy = key == DesktopKey::Copy;
                if self.terminals.iter().any(|t| t.window_id() == id) {
                    terminal::press(if copy { terminal::EVENT_COPY } else { terminal::EVENT_PASTE });
                } else if gui_proc::is_proc_window(id as u32) {
                    unsafe { gui_proc::push_key_event(id as u32, if copy { 3 } else { 0x16 }); }
                } else {
                    terminal::press(if copy { 3 } else { 0x16 });
                }
            },
            DesktopKey::Launcher => self.bar_part(Part::Launcher),
            DesktopKey::Screenshot => self.take_shot = Some(false),
            DesktopKey::WindowShot => self.take_shot = Some(true),
            DesktopKey::NextWindow => {
                self.close_panels();
                // The order from before Alt went down: every window has its turn.
                let (order, at) = self.switching.take()
                    .unwrap_or_else(|| (wm().z_order_slice().iter().rev().copied().collect(), 0));
                // With no window in front, the first is the next.
                let at = if wm().get_focused().is_none() && at == 0 { 0 } else { (at + 1) % order.len().max(1) };
                if let Some(&id) = order.get(at) { self.bring_up(id); }
                self.switching = Some((order, at));
            }
        }
        if self.switching.is_some() && !unsafe { keyboard::is_alt_pressed() } { self.switching = None; }
    }

    fn keys(&mut self, focus: Option<usize>, open_file: &mut Option<String>) {
        if self.login.is_some() {
            while let Some(ev) = terminal::pop_key_event() {
                let Some(login) = &mut self.login else { continue }; // typed after the password
                let outcome = login.key(ev);
                self.login_did(outcome);
            }
            return;
        }
        if self.modal() {
            while let Some(ev) = terminal::pop_key_event() {
                if self.launcher.open {
                    match self.launcher.key(ev) {
                        launcher::Outcome::None => {}
                        launcher::Outcome::Redraw => self.redraw = true,
                        launcher::Outcome::Close => self.close_panels(),
                        launcher::Outcome::Launch(i) => { self.close_panels(); self.launch_app(i); }
                    }
                } else if ev == 0x1B { self.close_panels(); }
            }
            return;
        }
        for n in &mut self.notepads { if n.process_input(Some(n.window_id()) == focus) { self.stale.push(n.window_id()); } }
        for f in &mut self.files {
            match f.process_input(Some(f.window_id()) == focus) {
                FileAction::None => {}
                FileAction::Redraw => self.stale.push(f.window_id()),
                FileAction::OpenFile(path) => { self.redraw = true; *open_file = Some(path); }
            }
        }
        for s in &mut self.settings { if s.process_input(Some(s.window_id()) == focus) { self.stale.push(s.window_id()); } }
        match self.terminals.iter_mut().find(|t| Some(t.window_id()) == focus) {
            Some(t) => if t.process_pending_input() { self.stale.push(t.window_id()); },
            // Typed into another window: that has its own way to get keys.
            None => while terminal::pop_key_event().is_some() {},
        }
    }

    // ── Mouse ────────────────────────────────────────────────────────────────

    /// Which way the edge of a window under the pointer can be moved.
    fn resize_way(&self, x: i64, y: i64) -> Option<(i64, i64)> {
        let (mx, my) = (x.max(0) as u64, y.max(0) as u64);
        if !wm().is_dragging() && (self.modal() || my < BAR_H || self.dock.has(mx, my) || self.toasts.has(mx, my)) { return None; }
        let edges = wm().resize_edges(mx, my);
        let (across, down) = (edges & (EDGE_LEFT | EDGE_RIGHT) != 0, edges & (EDGE_TOP | EDGE_BOTTOM) != 0);
        match (across, down) {
            (false, false) => None,
            (true, true) => Some((1, if (edges & EDGE_LEFT != 0) == (edges & EDGE_TOP != 0) { 1 } else { -1 })),
            _ => Some((across as i64, down as i64)),
        }
    }

    /// The window whose content is at this point.
    fn content_at(&self, mx: u64, my: u64) -> Option<usize> {
        if self.modal() || my < BAR_H || self.dock.has(mx, my) || self.toasts.has(mx, my) { return None; }
        content_window_at(wm(), mx, my)
    }

    fn mouse_moved(&mut self, mx: u64, my: u64, held: bool) {
        if let Some(l) = &mut self.login { self.redraw |= l.mouse_move(mx, my); return; }
        if wm().is_dragging() {
            wm().handle_mouse_move(mx, my);
            wm().handle_drag(mx, my);
            self.redraw = true;
            return;
        }
        self.redraw |= self.bar.mouse_move(mx, my);
        if self.launcher.open { self.redraw |= self.launcher.mouse_move(mx, my); return; }
        if self.overview.open { self.redraw |= self.overview.mouse_move(mx, my); return; }
        if self.quick.open    { self.redraw |= self.quick.mouse_move(mx, my, held); }
        if self.calendar.open { self.redraw |= self.calendar.mouse_move(mx, my); }
        if let Some(p) = &mut self.popup { self.redraw |= p.mouse_move(mx, my); }
        self.redraw |= self.dock.mouse_move(mx, my);
        if self.modal() { return; }

        self.redraw |= wm().handle_mouse_move(mx, my);
        for n in &mut self.notepads { if n.handle_mouse_move(mx, my, held, wm()) { self.redraw = true; } }
        for f in &mut self.files { if f.mouse_move(mx, my, held, wm()) { self.stale.push(f.window_id()); } }
        for s in &mut self.settings {
            // Dragging a slider changes more than the window.
            if s.mouse_move(mx, my, held, wm()) { if held { self.redraw = true; } else { self.stale.push(s.window_id()); } }
        }
        if held { for t in &mut self.terminals { if t.mouse_drag(wm(), mx, my) { self.stale.push(t.window_id()); } } }

        if let Some((id, x, y, _)) = self.program_in_front(mx, my).filter(|p| p.3) {
            unsafe { gui_proc::push_mouse_move(id, x, y); }
        }
    }

    /// The program's window that has the focus, the point in its content, and
    /// whether that is inside.
    fn program_in_front(&self, mx: u64, my: u64) -> Option<(u32, u16, u16, bool)> {
        if self.modal() { return None; }
        let id = wm().get_focused().filter(|&id| gui_proc::is_proc_window(id as u32) && !gui_proc::is_raw(id))?;
        let w = wm().get_window(id)?;
        let top = w.y + TITLE_H;
        let inside = mx >= w.x && mx < w.x + w.width && my >= top && my < w.y + w.height
            && self.content_at(mx, my) == Some(id);
        Some((id as u32, mx.saturating_sub(w.x).min(w.width.saturating_sub(1)) as u16,
              my.saturating_sub(top).min(w.height.saturating_sub(TITLE_H + 1)) as u16, inside))
    }

    fn button_to_program(&mut self, mx: u64, my: u64, down: bool) {
        // A release outside still ends a drag begun inside.
        if let Some((id, x, y, _)) = self.program_in_front(mx, my).filter(|p| p.3 || !down) {
            unsafe { gui_proc::push_mouse_btn(id, x, y, 0, down); }
        }
    }

    fn wheel(&mut self, mx: u64, my: u64, notches: i32) {
        let Some(id) = self.content_at(mx, my) else { return };
        if gui_proc::is_proc_window(id as u32) {
            for _ in 0..notches.unsigned_abs().min(8) { unsafe { gui_proc::push_wheel(id as u32, notches.signum() as i8); } }
            return;
        }
        if let Some(t) = self.terminals.iter_mut().find(|t| t.window_id() == id) { t.scroll_lines(notches * 3); }
        if let Some(f) = self.files.iter_mut().find(|f| f.window_id() == id) { f.scroll_rows(notches); }
        if let Some(s) = self.settings.iter_mut().find(|s| s.window_id() == id) { s.scroll_by(notches); }
        self.stale.push(id);
    }

    fn pressed(&mut self, mx: u64, my: u64, open_file: &mut Option<String>) {
        self.redraw = true;
        if let Some(l) = &mut self.login {
            let outcome = l.click(mx, my);
            return self.login_did(outcome);
        }
        if let Some(file) = self.toasts.click(mx, my) {
            if file.is_some() { self.close_panels(); *open_file = file; }
            return;
        }
        if let Some(p) = self.popup.take() {
            if let Some(cmd) = p.click(mx, my) { self.command(cmd); }
            return;
        }
        if my < BAR_H {
            match self.bar.part_at(mx, my) { Some(part) => self.bar_part(part), None => self.close_panels() }
            return;
        }
        if self.calendar.open { self.calendar.open = self.calendar.click(mx, my); return; }
        if self.quick.open {
            match self.quick.click(mx, my) {
                quick_settings::Outcome::Redraw => {}
                quick_settings::Outcome::Close => self.quick.open = false,
                quick_settings::Outcome::Settings(page) => self.show_settings(page),
                quick_settings::Outcome::Lock => self.lock(),
                quick_settings::Outcome::LogOut => self.log_out(),
            }
            return;
        }
        if self.launcher.open {
            match self.launcher.click(mx, my) {
                launcher::Outcome::Launch(i) => { self.close_panels(); self.launch_app(i); }
                launcher::Outcome::Close => self.close_panels(),
                _ => {}
            }
            return;
        }
        if self.overview.open {
            match self.overview.click(mx, my) {
                overview::Outcome::Show(id) => { self.close_panels(); self.bring_up(id); }
                // One with unsaved work asks first, which has to be seen.
                overview::Outcome::CloseWindow(id) => if self.close_window(id) { self.overview.forget(id); } else { self.close_panels(); },
                overview::Outcome::Close => self.close_panels(),
            }
            return;
        }
        if let Some(item) = self.dock.item_at(mx, my) { self.dock_clicked(item); return; }
        if self.dock.has(mx, my) { return; }

        for n in &mut self.notepads { if n.handle_click(mx, my, wm()) != MenuAction::None { return; } }
        // Looked up first: the click may move or resize windows.
        let content = content_window_at(wm(), mx, my);
        wm().handle_click(mx, my);
        if let Some(id) = wm().take_closed_window() { self.window_closed(id); }
        if wm().is_dragging() { return; }
        if let Some(f) = self.files.iter_mut().find(|f| Some(f.window_id()) == content) {
            if let FileAction::OpenFile(path) = f.click(mx, my) { *open_file = Some(path); }
        }
        if let Some(s) = self.settings.iter_mut().find(|s| Some(s.window_id()) == content) {
            if let settings::Action::Launch(i) = s.click(mx, my) { self.launch_app(i); }
        }
        // A press on a terminal's text starts a selection.
        let focus = wm().get_focused();
        for t in &mut self.terminals {
            let hit = Some(t.window_id()) == focus && t.mouse_down(wm(), mx, my);
            if !hit { t.mouse_down(wm(), u64::MAX, u64::MAX); }
        }
    }

    fn right_pressed(&mut self, mx: u64, my: u64) {
        self.redraw = true;
        self.popup = None;
        if self.hides_windows() || my < BAR_H { return; }
        self.quick.open = false;
        self.calendar.open = false;
        let line = || (String::new(), None);
        if let Some(item) = self.dock.item_at(mx, my) {
            let items = match item {
                Item::Launcher => return,
                Item::App(i) => {
                    let mut items = alloc::vec![(String::from("New window"), Some(Cmd::Launch(i)))];
                    let open = dock::windows_of(wm(), i);
                    if open.len() == 1 { items.push((String::from("Close"), Some(Cmd::CloseAll(i)))); }
                    if open.len() > 1 { items.push((format!("Close {} windows", open.len()), Some(Cmd::CloseAll(i)))); }
                    items.extend([line(), (String::from("Remove from dock"), Some(Cmd::Pin(i)))]);
                    items
                }
                Item::Window(id) => {
                    let mut items = alloc::vec![(String::from("Show"), Some(Cmd::Show(id))), (String::from("Close"), Some(Cmd::Close(id)))];
                    if let Some(i) = wm().get_window(id).and_then(|w| apps::index(w.app)) {
                        items.extend([line(), (String::from("Keep in dock"), Some(Cmd::Pin(i)))]);
                    }
                    items
                }
            };
            self.popup = Some(Popup::new(items, (mx, my), self.screen));
        } else if self.dock.has(mx, my) {
            self.popup = Some(Popup::new(alloc::vec![(String::from("Dock settings"), Some(Cmd::Settings(Page::Dock)))], (mx, my), self.screen));
        } else if wm().window_at(mx, my).is_none() {
            let app = |id| Some(Cmd::Launch(apps::index(id).unwrap_or(0)));
            self.popup = Some(Popup::new(alloc::vec![
                (String::from("Open Files"), app("filemanager")), (String::from("Open Terminal"), app("terminal")), line(),
                (String::from("Next wallpaper"), Some(Cmd::NextWallpaper)),
                (String::from("Choose wallpaper"), Some(Cmd::Settings(Page::Wallpaper))), line(),
                (String::from("Show all windows"), Some(Cmd::Overview)), (String::from("Take a screenshot"), Some(Cmd::Screenshot)), (String::from("Settings"), Some(Cmd::Settings(Page::System))),
            ], (mx, my), self.screen));
        } else if let Some(id) = content_window_at(wm(), mx, my) {
            if let Some(f) = self.files.iter_mut().find(|f| f.window_id() == id) {
                wm().bring_to_front(id);
                f.right_click(mx, my);
                return;
            }
            let t = self.terminals.iter().find(|t| t.window_id() == id);
            if t.is_none() && !self.notepads.iter().any(|n| n.window_id() == id) { return; }
            wm().bring_to_front(id);
            let (copy, paste, all) = if t.is_some() { (terminal::EVENT_COPY, terminal::EVENT_PASTE, terminal::EVENT_SELECT_ALL) } else { (3, 0x16, 1) };
            let mut items = Vec::new();
            if t.is_none_or(|t| t.has_selection()) { items.push((String::from("Copy"), Some(Cmd::Key(id, copy)))); }
            if !clipboard::is_empty() { items.push((String::from("Paste"), Some(Cmd::Key(id, paste)))); }
            items.push((String::from("Select all"), Some(Cmd::Key(id, all))));
            self.popup = Some(Popup::new(items, (mx, my), self.screen));
        }
    }

    fn command(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Launch(i) => self.launch_app(i),
            Cmd::Pin(i) => prefs::set(Key::Pins, prefs::get(Key::Pins) ^ 1 << i),
            Cmd::Show(id) => self.bring_up(id),
            Cmd::Close(id) => { self.close_window(id); }
            Cmd::CloseAll(i) => for id in dock::windows_of(wm(), i) { self.close_window(id); },
            Cmd::NextWallpaper => prefs::set(Key::Wallpaper, (prefs::get(Key::Wallpaper) + 1) % wallpapers::count() as i32),
            Cmd::Settings(page) => self.show_settings(page),
            Cmd::Overview => self.show_overview(),
            Cmd::Screenshot => self.take_shot = Some(false),
            Cmd::Key(id, key) => { self.bring_up(id); terminal::press(key); }
        }
    }

    fn dock_clicked(&mut self, item: Item) {
        match item {
            Item::Launcher => self.launcher.show(),
            Item::Window(id) => if wm().get_focused() == Some(id) { wm().minimize_window(id) } else { self.bring_up(id) },
            Item::App(i) => {
                let open = dock::windows_of(wm(), i);
                match (open.first(), open.last()) {
                    (Some(&back), Some(&front)) =>
                        if wm().get_focused() != Some(front) { self.bring_up(front) }
                        else if back != front { self.bring_up(back) } // the others in turn
                        else { wm().minimize_window(front) },
                    _ => self.launch_app(i),
                }
            }
        }
    }

    // ── Windows ──────────────────────────────────────────────────────────────

    fn bring_up(&mut self, id: usize) {
        if !wm().is_window_visible(id) { wm().restore_window(id); }
        wm().bring_to_front(id);
        self.redraw = true;
    }

    /// Returns whether it is gone; its owner may ask the user first.
    fn close_window(&mut self, id: usize) -> bool {
        let gone = wm().close_window(id);
        if gone { self.window_closed(id); }
        gone
    }

    fn window_closed(&mut self, id: usize) {
        if gui_proc::is_proc_window(id as u32) { unsafe { gui_proc::on_window_closed(id as u32); } }
        self.terminals.retain(|t| t.window_id() != id);
        self.notepads.retain(|n| n.window_id() != id);
        self.files.retain(|f| f.window_id() != id);
        self.settings.retain(|s| s.window_id() != id);
        if id == self.first_terminal {
            unsafe { compositor::disable(); }
            self.first_terminal = usize::MAX; // the number is used again
        }
        self.redraw = true;
    }

    /// Windows that were asked to close, and those that may now.
    fn closing(&mut self) {
        if let Some(id) = wm().take_close_request() {
            self.close_panels(); // they would cover the question
            if let Some(n) = self.notepads.iter_mut().find(|n| n.window_id() == id) { n.request_exit(); }
            unsafe { gui_proc::ask_to_close(id as u32); }
        }
        while let Some(id) = self.notepads.iter().find(|n| n.wants_exit()).map(|n| n.window_id()) {
            wm().remove_window(id);
            self.window_closed(id);
        }
        for n in &self.notepads { wm().set_ask_before_close(n.window_id(), n.has_unsaved_work()); }
    }

    fn open_file(&mut self, path: &str) {
        self.redraw = true;
        if let Some(photos) = programs::find("photos").filter(|_| apps::is_picture(path)) {
            if let Err(e) = unsafe { scheduler::spawn_with(photos, "photos", &[path.as_bytes()]) } { self.toasts.push("Photos", &format!("Could not start: {e}"), true); }
            return;
        }
        match apps::opener(path) {
            Some(Ok((name, command))) => return self.start(name, &command),
            Some(Err(missing)) => return self.toasts.push(fileops::file_name(path), missing, true),
            None => {}
        }
        // Check first, so a file Notepad can't edit doesn't leave an empty window.
        let from = wm().get_focused();
        let opened = fileops::read(path).ok_or("The file can't be read")
            .and_then(|data| NotepadApp::check(&data))
            .and_then(|()| self.launch("notepad"))
            .and_then(|()| self.notepads.last_mut().map_or(Ok(()), |n| n.open_path(path)));
        if let Err(e) = opened {
            if let Some(f) = self.files.iter_mut().find(|f| Some(f.window_id()) == from) { f.show_error(e); }
        }
    }

    /// Write down what is on the screen, without the pointer. Photos makes a PNG file of it.
    fn screenshot(&mut self, window: bool) {
        if self.shot.is_some() { return; }
        let front = wm().get_focused().filter(|_| window && !self.hides_windows()).and_then(|id| wm().get_window(id));
        let (x, y, w, h) = front.map_or((0, 0, self.screen.0, self.screen.1), |w| (w.x, w.y, w.width.min(self.screen.0 - w.x), w.height.min(self.screen.1 - w.y)));
        let k = self.g.scale();
        let (x, y, w, h, stride) = ((x * k) as usize, (y * k) as usize, (w * k) as usize, (h * k) as usize, (self.screen.0 * k) as usize);
        let mut data = Vec::with_capacity(8 + w * h * 4);
        for side in [w, h] { data.extend_from_slice(&(side as u32).to_le_bytes()); }
        for row in self.g.pixels().chunks_exact(stride).skip(y).take(h) { for p in &row[x..x + w] { data.extend_from_slice(&p.to_le_bytes()); } }

        let own = fileops::own();
        let (cache, pictures) = (format!("{own}/.cache"), format!("{}/Pictures", fileops::home()));
        for dir in [&cache, &pictures] { if !fileops::is_dir(dir) { let _ = fileops::mkdir(dir); } }
        let raw = format!("{cache}/screenshot");
        let path = fileops::unused_path(&pictures, &format!("Screenshot {}.png", calendar::stamp()));
        let started = fileops::write(&raw, &data).map_err(fileops::describe)
            .and_then(|()| programs::find("photos").ok_or("Photos is not in this build"))
            .and_then(|code| unsafe { scheduler::spawn_with(code, "photos", &[b"--png", raw.as_bytes(), path.as_bytes()]) });
        match started {
            Ok(pid) => self.shot = Some((pid, path)),
            Err(e) => { self.toasts.push("Screenshot", e, true); self.redraw = true; }
        }
    }

    fn shot_done(&mut self, path: String, good: bool) {
        fileops::note_change();
        if good { self.toasts.push_file("Screenshot", "It is in Pictures. Click to see it", path); }
        else { self.toasts.push("Screenshot", "It could not be saved", true); }
        for f in &self.files { self.stale.push(f.window_id()); }
    }

    fn show_settings(&mut self, page: Page) {
        self.close_panels();
        // One window is enough.
        if let Some(s) = self.settings.first_mut() {
            s.go(page);
            let id = s.window_id();
            self.bring_up(id);
        } else if self.launch("settings").is_ok() {
            if let Some(s) = self.settings.last_mut() { s.go(page); }
        }
    }

    fn launch_app(&mut self, i: usize) {
        self.redraw = true;
        let app = &apps::APPS[i];
        if app.id == "settings" { return self.show_settings(Page::System); }
        if let Some(command) = app.command {
            return self.start(app.name, command);
        }
        if let Err(e) = self.launch(app.id) { self.toasts.push(app.name, &format!("Could not start: {e}"), true); }
    }

    /// Start a program of a package.
    fn start(&mut self, name: &str, command: &str) {
        // It takes a while until there is a window.
        self.toasts.push(name, "Starting", false);
        let started = programs::find("sh").ok_or("there is no shell")
            .and_then(|sh| unsafe { scheduler::spawn_with(sh, "sh", &[b"-c", command.as_bytes()]) });
        if let Err(e) = started { self.toasts.push(name, &format!("Could not start: {e}"), true); }
    }

    fn launch(&mut self, name: &'static str) -> Result<(), &'static str> {
        let (w, h) = self.screen;
        let room = h - BAR_H - dock::height();
        let title = apps::index(name).map_or(name, |i| apps::APPS[i].name);
        let nth = self.opened;
        let window = |ww: u64, wh: u64| {
            let (ww, wh) = (ww.min(w - 16), wh.min(room.saturating_sub(16)));
            let (x, y) = place(w, h, ww, wh, nth);
            wm().add_window(Window::new(x, y, ww, wh, title, name)).ok_or("Too many windows are open")
        };
        match name {
            "notepad" => { let id = window((w * 44 / 100).max(620), room * 72 / 100)?; self.notepads.push(NotepadApp::new(id)); }
            "filemanager" => { let id = window((w * 70 / 100).min(1360), (room * 84 / 100).min(860))?; self.files.push(FileManager::new(id)); }
            "settings" => { let id = window(1010, (room * 84 / 100).min(760))?; self.settings.push(Settings::new(id, Page::System)); }
            // The terminal is part of the desktop; the shells run inside one.
            _ if name == "terminal" || TERMINAL_PROGRAMS.contains(&name) => {
                let code = if name == "terminal" { None } else { Some(programs::find(name).ok_or("not in this build")?) };
                let id = window((w * 46 / 100).max(660), room * 66 / 100)?;
                self.terminals.push(TerminalApp::new(id));
                if let (Some(code), Some(t)) = (code, self.terminals.last_mut()) { t.attach_foreground(unsafe { scheduler::spawn(code, name) }?); }
            }
            _ => {
                let code = programs::find(name).ok_or("not in this build")?;
                unsafe { scheduler::spawn(code, name) }?;
                return Ok(());
            }
        }
        self.opened += 1;
        self.redraw = true;
        Ok(())
    }

    // ── Drawing ──────────────────────────────────────────────────────────────

    fn draw_content(&mut self, id: usize) {
        let g = self.g;
        if let Some(t) = self.terminals.iter().find(|t| t.window_id() == id) { t.draw(g, wm()); }
        else if let Some(n) = self.notepads.iter_mut().find(|n| n.window_id() == id) { n.draw(g, wm()); }
        else if let Some(f) = self.files.iter_mut().find(|f| f.window_id() == id) { f.draw(g, wm()); }
        else if let Some(s) = self.settings.iter_mut().find(|s| s.window_id() == id) { s.draw(g, wm()); }
        else { unsafe { gui_proc::composite_window(g, id as u32); } }
    }

    /// The bar, dock and panels, from the back to the front.
    fn draw_over_windows(&self) {
        let g = self.g;
        for n in &self.notepads { n.draw_dropdown_overlay(g, wm()); }
        self.dock.draw(g, wm(), self.popup.is_none());
        self.quick.draw(g);
        self.calendar.draw(g);
        if let Some(p) = &self.popup { p.draw(g); }
        self.toasts.draw(g);
    }

    fn draw(&mut self) {
        self.redraw = false;
        self.stale.clear();
        let g = self.g;
        g.unclip();
        if let Some(l) = &self.login { return l.draw(g); }
        self.dock.arrange(wm());
        if self.hides_windows() {
            wallpapers::glass(g, Rect::new(0, 0, self.screen.0, self.screen.1), 0, 0xFF0B0B10, 150);
            if self.launcher.open { self.launcher.draw(g); } else { self.overview.draw(g, wm()); }
            self.bar.draw(g, wm(), Some(if self.launcher.open { Part::Launcher } else { Part::Overview }));
            self.toasts.draw(g);
            return;
        }
        wallpapers::draw(g);
        if let Some(w) = wm().get_window(self.first_terminal) {
            unsafe { compositor::update_geometry(w.x, w.y + TITLE_H, w.width, w.height.saturating_sub(TITLE_H)); }
        }
        let order: Vec<usize> = wm().z_order_slice().to_vec();
        for id in order {
            wm().draw_window(g, id);
            self.draw_content(id);
            wm().finish_window(g, id, None);
        }
        wm().draw_snap_offer(g);
        let open = if self.calendar.open { Some(Part::Clock) } else if self.quick.open { Some(Part::Tray) } else { None };
        self.bar.draw(g, wm(), open);
        self.draw_over_windows();
    }

    /// Something was drawn over this part of a window: round the window's
    /// corners again and put back what is in front of it.
    fn finish_part(&self, part: Area) {
        let (x, y, w, h) = part;
        // Only a window that nothing covers is drawn in part.
        let owner = wm().z_order_slice().iter().rev().copied().filter(|&id| wm().is_window_visible(id))
            .find(|&id| wm().get_window(id).is_some_and(|o| x >= o.x && y >= o.y && x + w <= o.x + o.width && y + h <= o.y + o.height));
        if let Some(id) = owner { wm().finish_window(self.g, id, Some(part)); }
        self.g.clip(x, y, w, h);
        self.draw_over_windows();
        self.g.unclip();
    }

    /// Draw windows whose content changed, without drawing everything.
    fn draw_stale(&mut self, parts: &mut Vec<Area>) {
        let mut stale = core::mem::take(&mut self.stale);
        stale.sort();
        stale.dedup();
        if self.hides_windows() { return; } // drawn when they come back
        for id in stale {
            if !wm().is_window_visible(id) { continue; }
            let Some(w) = wm().get_window(id) else { continue };
            let part = (w.x, w.y + TITLE_H, w.width.min(self.screen.0.saturating_sub(w.x)),
                        w.height.saturating_sub(TITLE_H).min(self.screen.1.saturating_sub(w.y + TITLE_H)));
            let covered = wm().z_order_slice().iter().skip_while(|&&o| o != id).skip(1).filter(|&&o| wm().is_window_visible(o))
                .filter_map(|&o| wm().get_window(o)).any(|o| overlap(part, (o.x, o.y, o.width, o.height)));
            if covered { self.redraw = true; return; }
            self.draw_content(id);
            self.finish_part(part);
            parts.push(part);
        }
    }

    /// Draw every window by itself to take its picture.
    fn show_overview(&mut self) {
        let order: Vec<usize> = wm().z_order_slice().iter().rev().copied().collect();
        let count = order.len();
        let g = self.g;
        let mut pictures = Vec::new();
        for id in order {
            let Some(w) = wm().get_window(id).copied() else { continue };
            let size = self.overview.picture_size(count, w.width, w.height);
            let mut pixels = Vec::new();
            if wm().is_window_visible(id) {
                wm().draw_window(g, id);
                self.draw_content(id);
                // Black where it is off the screen.
                let seen = (w.width.min(self.screen.0.saturating_sub(w.x)), w.height.min(self.screen.1.saturating_sub(w.y)));
                let k = g.scale();
                let times = |p: (u64, u64)| (p.0 * k, p.1 * k);
                let (stride, at, all, part, small) = (self.screen.0 * k, times((w.x, w.y)), times((w.width, w.height)), times(seen), times(size));
                pixels = if part == all { overview::shrink(g.pixels(), stride, at, all, small) }
                         else {
                             let mut whole = alloc::vec![0xFF000000; (all.0 * all.1) as usize];
                             for y in 0..part.1 {
                                 let (to, from) = ((y * all.0) as usize, ((at.1 + y) * stride + at.0) as usize);
                                 whole[to..to + part.0 as usize].copy_from_slice(&g.pixels()[from..from + part.0 as usize]);
                             }
                             overview::shrink(&whole, all.0, (0, 0), all, small)
                         };
            }
            pictures.push(Picture { window: id, size, pixels });
        }
        self.overview.show(pictures);
        self.redraw = true;
    }
}

/// The topmost window at a point, if the point is in its content rather than
/// its title bar.
fn content_window_at(wm: &WindowManager, mx: u64, my: u64) -> Option<usize> {
    let id = wm.window_at(mx, my)?;
    (my >= wm.get_window(id)?.y + TITLE_H).then_some(id)
}
