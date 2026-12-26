//! Main GUI event loop and all of its immediate helpers.
//!
//! Entry point: `run_gui_with_mouse` — called once from `kmain` after the
//! framebuffer and boot screen are ready.  Runs forever (halts between frames).
//!
//! Helper functions:
//!   create_boot_screen       — set up the initial windows and compositor
//!   init_demo_windows        — place terminal + sysinfo windows on screen
//!   spawn_program            — open a new terminal/notepad or background-spawn
//!   handle_window_close      — clean up kernel state for a closed window
//!   refresh_compositor_geometry — sync compositor clip rect to window position

extern crate alloc;
use alloc::vec::Vec;
use core::ptr;

use crate::gui::graphics::{Graphics, BackgroundStyle};
use crate::gui::window_manager::WindowManager;
use crate::gui::{colors, terminal, notepad, widgets, mouse, clipboard, fileops};
use crate::gui::file_manager::{Action as FileAction, FileManager};
use crate::gui::launcher::LauncherApp;
use crate::gui::start_menu::StartMenu;
use crate::gui::overview::Overview;
use crate::gui::quick_settings::{QuickSettings, QsAction};
use crate::gui::notifications::NotificationManager;
use crate::gui::calendar::CalendarPanel;
use crate::gui::menu::MenuAction;

use crate::kernel::{compositor, gui_proc, scheduler, timer, keyboard, programs, shutdown, interrupts};
use crate::net_probe::{NetProbe, NetProbePhase};
use crate::sysinfo::draw_sysinfo_panel;

/// Programs that get their own terminal window when launched.
const TERMINAL_PROGRAMS: &[&str] = &["sh", "terminal", "input"];

// ── Boot screen setup ─────────────────────────────────────────────────────────

pub unsafe fn create_boot_screen(graphics: &Graphics) -> (usize, usize) {
    let (width, height) = graphics.get_dimensions();
    crate::kernel::serial::SERIAL_PORT.write_str("Creating boot screen...\n");

    graphics.draw_background(BackgroundStyle::Default);

    let wm = ptr::addr_of_mut!(crate::WINDOW_MANAGER);
    unsafe { (*wm).set_screen_dimensions(width, height); }
    unsafe { (*wm).draw_taskbar(graphics); }

    let (terminal_id, sysinfo_id) = unsafe { init_demo_windows(width, height) };

    const TITLE_BAR_H: u64 = 34;
    if let Some(win) = unsafe { (*wm).get_window(terminal_id) } {
        unsafe {
            compositor::init(
                graphics,
                win.x, win.y + TITLE_BAR_H, win.width,
                win.height.saturating_sub(TITLE_BAR_H),
                colors::dark_theme::SURFACE,
            );
        }
    }

    crate::kernel::serial::SERIAL_PORT.write_str("Boot screen created\n");
    (terminal_id, sysinfo_id)
}

unsafe fn init_demo_windows(screen_width: u64, screen_height: u64) -> (usize, usize) {
    let wm = ptr::addr_of_mut!(crate::WINDOW_MANAGER);
    // Scale with the screen: ~45% wide / 60% tall on 1080p, never smaller
    // than the original 540×260 layout on small framebuffers.
    let term_w = (screen_width * 45 / 100).clamp(540, 900).min(screen_width.saturating_sub(340));
    let term_h = (screen_height * 6 / 10).min(screen_height.saturating_sub(80 + 50)).max(260);
    let win1 = widgets::Window::new(24, 64, term_w, term_h, "Terminal");
    let terminal_id = unsafe { (*wm).add_window(win1).unwrap_or(0) };
    let win2 = widgets::Window::new(screen_width - 334, 64, 310, 360, "System Info");
    let sysinfo_id = unsafe { (*wm).add_window(win2).unwrap_or(1) };
    crate::kernel::serial::SERIAL_PORT.write_str("Demo windows initialized\n");
    (terminal_id, sysinfo_id)
}

// ── Main GUI loop ─────────────────────────────────────────────────────────────

pub unsafe fn run_gui_with_mouse(
    graphics: &Graphics,
    terminal_window_id: usize,
    sysinfo_window_id:  usize,
) {
    crate::kernel::serial::SERIAL_PORT.write_str("Starting GUI with enhanced window manager...\n");

    let mut last_cursor_pos   = (-1i64, -1i64);
    let mut saved_pixels      = [[0u32; 11]; 19];
    let mut last_left_button  = false;
    let mut pressed_again     = false;
    let mut last_right_button = false;
    let mut needs_redraw      = true;
    let mut terminal_dirty    = false;
    let mut clock_dirty       = false;
    let mut net_probe         = NetProbe::new();

    let mut terminals: Vec<terminal::TerminalApp> = Vec::new();
    terminals.push(terminal::TerminalApp::new(terminal_window_id));
    let mut notepads:      Vec<notepad::NotepadApp> = Vec::new();
    let mut file_managers: Vec<FileManager> = Vec::new();
    let mut launcher_app   = LauncherApp::new();
    let mut start_menu     = StartMenu::new();
    let mut overview       = Overview::new();
    let mut quick_settings = QuickSettings::new();
    let mut notifications  = NotificationManager::new();
    let mut calendar       = CalendarPanel::new();
    let mut last_clock_sec: u64 = u64::MAX;

    let wm = ptr::addr_of_mut!(crate::WINDOW_MANAGER);
    terminal::install_input_hooks();

    let (screen_w, screen_h) = unsafe { &*wm }.get_screen_dimensions();

    notifications.push(crate::version::NAME, "System ready. Click Activities to open apps.", 0xFF5294E2);
    unsafe { gui_proc::init(wm, graphics); }

    #[cfg(has_bash)]
    { let _ = unsafe { scheduler::spawn(programs::BASH, "bash") }; }

    // Linux programs draw their windows through this one.
    let mut wayland: Option<scheduler::Pid> = None;
    let mut wayland_start = unsafe { timer::get_ticks() };
    let mut raw_pointer = gui_proc::Pointer::new();

    let mut last_focused_id: Option<usize> = None;

    loop {
        // Again if it ends, but not all the time if it can't even start.
        let now = unsafe { timer::get_ticks() };
        if wayland.is_none() && now >= wayland_start {
            wayland = programs::find("wayland").and_then(|code| unsafe { scheduler::spawn(code, "wayland") }.ok());
            wayland_start = now + 500;
        }

        keyboard::poll();
        interrupts::poll_mouse_data();

        // Update clock once per second.
        let current_sec = unsafe { timer::get_ticks() } / 100;
        if current_sec != last_clock_sec { last_clock_sec = current_sec; clock_dirty = true; }

        let cursor_pos   = mouse::get_mouse_position();
        // A press latched since the last frame counts even if the button is
        // already up again, so a click is never lost to a slow frame.
        // Released and pressed again since the last frame, as in a double click
        // while drawing is slow: show the release now and the press next frame.
        let new_press    = mouse::take_left_press();
        let press_again  = new_press && last_left_button;
        let left_button  = !press_again && (new_press || pressed_again
            || mouse::is_mouse_button_pressed(mouse::MouseButton::Left));
        pressed_again = press_again;
        let right_button = mouse::is_mouse_button_pressed(mouse::MouseButton::Right);

        let focused_id = unsafe { (*wm).get_focused() };
        crate::kernel::stdin::set_open(terminals.iter().any(|t| Some(t.window_id()) == focused_id));

        for np in notepads.iter_mut() {
            let focused = Some(np.window_id()) == focused_id;
            if np.process_input(focused) { terminal_dirty = true; }
        }
        let mut file_action = FileAction::None;
        for fm in file_managers.iter_mut() {
            match fm.process_input(Some(fm.window_id()) == focused_id) {
                FileAction::None => {}
                action => { needs_redraw = true; file_action = action; }
            }
        }
        match terminals.iter_mut().find(|t| Some(t.window_id()) == focused_id) {
            Some(term) => terminal_dirty |= term.process_pending_input(),
            // Typed into another window: that has its own way to get keys.
            None => while crate::gui::terminal::pop_key_event().is_some() {},
        }

        // Route keys to focused GUI-proc window.
        {
            let focused_now = unsafe { (*wm).get_focused() };
            // Keys go to the window that had the focus when they were pressed.
            unsafe { gui_proc::route_raw_keys(last_focused_id); }
            unsafe {
                while let Some(ch) = gui_proc::pop_pending_key() {
                    if let Some(wid) = focused_now {
                        if gui_proc::is_proc_window(wid as u32) {
                            gui_proc::push_key_event(wid as u32, ch);
                        }
                    }
                }
            }
            if focused_now != last_focused_id {
                unsafe {
                    if let Some(old) = last_focused_id {
                        if gui_proc::is_proc_window(old as u32) {
                            gui_proc::push_focus_event(old as u32, false);
                        }
                    }
                    if let Some(new_id) = focused_now {
                        if gui_proc::is_proc_window(new_id as u32) {
                            gui_proc::push_focus_event(new_id as u32, true);
                        }
                    }
                }
                last_focused_id = focused_now;
            }
        }

        let prev_cursor_pos = last_cursor_pos;
        if last_cursor_pos.0 >= 0 {
            graphics.restore_cursor_area(last_cursor_pos.0, last_cursor_pos.1, &saved_pixels);
        }

        if let Some((mx, my)) = cursor_pos {
            if (mx, my) != last_cursor_pos {
                if unsafe { (*wm).is_dragging() } {
                    unsafe { (*wm).handle_drag(mx as u64, my as u64); }
                    needs_redraw = true;
                }
                if start_menu.handle_mouse_move(mx as u64, my as u64) { needs_redraw = true; }
                if launcher_app.handle_mouse_move(mx as u64, my as u64, screen_h) { needs_redraw = true; }
                for np in notepads.iter_mut() {
                    if np.handle_mouse_move(mx as u64, my as u64, left_button, unsafe { &*wm }) { needs_redraw = true; }
                }
                for fm in file_managers.iter_mut() {
                    if fm.mouse_move(mx as u64, my as u64, left_button, unsafe { &*wm }) { needs_redraw = true; }
                }
                // Extend a terminal text selection while the button is held.
                if left_button {
                    for term in terminals.iter_mut() {
                        if term.mouse_drag(unsafe { &*wm }, mx as u64, my as u64) { terminal_dirty = true; }
                    }
                }
                quick_settings.handle_mouse_move(mx as u64, my as u64, screen_w, left_button);
                if quick_settings.visible { needs_redraw = true; }
                last_cursor_pos = (mx, my);

                // Forward mouse-move to focused GUI-proc window.
                unsafe {
                    if let Some(wid) = (*wm).get_focused() {
                        if gui_proc::is_proc_window(wid as u32) && !gui_proc::is_raw(wid) {
                            const TB: u64 = 34;
                            if let Some(win) = (*wm).get_window(wid) {
                                let mx64 = mx as u64; let my64 = my as u64;
                                let content_y = win.y + TB;
                                if mx64 >= win.x && mx64 < win.x + win.width
                                    && my64 >= content_y && my64 < win.y + win.height
                                {
                                    gui_proc::push_mouse_move(wid as u32,
                                        (mx64 - win.x).min(0xFFFF) as u16,
                                        (my64 - content_y).min(0xFFFF) as u16);
                                }
                            }
                        }
                    }
                }
            }

            let overlay = start_menu.open || launcher_app.visible || overview.is_visible()
                || quick_settings.visible || calendar.visible
                || unsafe { (*wm).is_context_menu_visible() };
            if left_button && !last_left_button {
                let mx64 = mx as u64; let my64 = my as u64;
                if notifications.handle_click(mx64, my64, screen_w) {
                    needs_redraw = true;
                } else if calendar.visible {
                    calendar.handle_click(mx64, my64, screen_w);
                    needs_redraw = true;
                } else if overview.is_visible() {
                    let (_, _) = overview.handle_click(mx64, my64, unsafe { &mut *wm }, screen_w, screen_h);
                    if let Some(closed_id) = overview.take_last_closed() {
                        handle_window_close(closed_id, &mut terminals, &mut notepads, &mut file_managers, terminal_window_id);
                    }
                    needs_redraw = true;
                } else if quick_settings.visible {
                    match quick_settings.handle_click(mx64, my64, screen_w) {
                        QsAction::Shutdown => shutdown::poweroff(),
                        QsAction::Reboot   => shutdown::reboot(),
                        _                  => {}
                    }
                    needs_redraw = true;
                } else if QuickSettings::is_toggle_area(mx64, my64, screen_w) {
                    quick_settings.toggle(); start_menu.close(); calendar.close();
                    needs_redraw = true;
                } else {
                    let (prog_name, sm_action, sm_consumed) = start_menu.handle_click(mx64, my64);
                    if start_menu.take_activities_request() {
                        launcher_app.toggle(); overview.toggle();
                        quick_settings.close(); start_menu.close();
                        needs_redraw = true;
                    } else if let Some(name) = prog_name {
                        match spawn_program(name, &mut terminals, &mut notepads, &mut file_managers, graphics, unsafe { &mut *wm }) {
                            Ok(()) => notifications.push(name, "Application started", 0xFF26A269),
                            Err(e) => notifications.push(name, &alloc::format!("Could not start: {e}"), 0xFFE01B24),
                        }
                        needs_redraw = true;
                    } else if sm_action == 1 { shutdown::poweroff();
                    } else if sm_action == 2 { shutdown::reboot();
                    } else if sm_consumed { needs_redraw = true;
                    } else if launcher_app.visible {
                        if let Some(prog) = launcher_app.handle_click(mx64, my64, screen_h) {
                            match spawn_program(prog, &mut terminals, &mut notepads, &mut file_managers, graphics, unsafe { &mut *wm }) {
                                Ok(()) => notifications.push(prog, "Application started", 0xFF26A269),
                                Err(e) => notifications.push(prog, &alloc::format!("Could not start: {e}"), 0xFFE01B24),
                            }
                        }
                        needs_redraw = true;
                    } else if net_probe.is_button_hit(unsafe { &*wm }, sysinfo_window_id, mx64, my64) {
                        if crate::kernel::net::is_present() { net_probe.start(); needs_redraw = true; }
                    } else {
                        // Notepad menu clicks
                        let mut np_consumed = false;
                        for np in notepads.iter_mut() {
                            let action = np.handle_click(mx64, my64, unsafe { &*wm });
                            if action != MenuAction::None {
                                np_consumed = true; needs_redraw = true;
                                break;
                            }
                        }
                        if !np_consumed {
                            let consumed = unsafe { (*wm).handle_context_menu_click(mx64, my64) };
                            if !consumed {
                                // Looked up first: the click may move or resize windows.
                                let pressed = content_window_at(unsafe { &*wm }, mx64, my64);
                                unsafe { (*wm).handle_click(mx64, my64); }
                                if !unsafe { (*wm).is_dragging() } {
                                    if let Some(fm) = file_managers.iter_mut().find(|f| Some(f.window_id()) == pressed) {
                                        file_action = fm.click(mx64, my64);
                                    }
                                }
                                // A press on a terminal's text starts a selection
                                // (the click above has already focused it).
                                if !unsafe { (*wm).is_dragging() } {
                                    let focused = unsafe { (*wm).get_focused() };
                                    for term in terminals.iter_mut() {
                                        let hit = Some(term.window_id()) == focused
                                            && term.mouse_down(unsafe { &*wm }, mx64, my64);
                                        if !hit { term.mouse_down(unsafe { &*wm }, u64::MAX, u64::MAX); }
                                    }
                                }
                                if unsafe { (*wm).take_clock_click() } {
                                    calendar.toggle(); quick_settings.close(); start_menu.close();
                                }
                                if let Some(closed) = unsafe { (*wm).take_closed_window() } {
                                    handle_window_close(closed, &mut terminals, &mut notepads, &mut file_managers, terminal_window_id);
                                }
                            }
                            needs_redraw = true;
                        }
                    }
                }
            }

            // The wheel scrolls the window under the pointer.
            let wheel = mouse::take_wheel();
            if wheel != 0 {
                if let Some(wid) = content_window_at(unsafe { &*wm }, mx as u64, my as u64) {
                    if gui_proc::is_proc_window(wid as u32) {
                        for _ in 0..wheel.unsigned_abs().min(8) {
                            unsafe { gui_proc::push_wheel(wid as u32, wheel.signum() as i8); }
                        }
                    } else if let Some(term) = terminals.iter_mut().find(|t| t.window_id() == wid) {
                        term.scroll_lines(wheel * 3);
                        terminal_dirty = true;
                    } else if let Some(fm) = file_managers.iter_mut().find(|f| f.window_id() == wid) {
                        fm.scroll_rows(wheel);
                        needs_redraw = true;
                    }
                }
            }

            let under = if overlay || unsafe { (*wm).is_dragging() } { None }
                        else { content_window_at(unsafe { &*wm }, mx as u64, my as u64) };
            unsafe {
                raw_pointer.update(under, (mx, my),
                    [left_button, right_button, mouse::is_mouse_button_pressed(mouse::MouseButton::Middle)]);
            }

            // Forward mouse-button events to focused GUI-proc window.
            if left_button != last_left_button {
                unsafe {
                    if let Some(wid) = (*wm).get_focused() {
                        if gui_proc::is_proc_window(wid as u32) && !gui_proc::is_raw(wid) {
                            const TB: u64 = 34;
                            if let Some(win) = (*wm).get_window(wid) {
                                let mx64 = mx as u64; let my64 = my as u64;
                                let cy = win.y + TB;
                                let inside = mx64 >= win.x && mx64 < win.x + win.width && my64 >= cy && my64 < win.y + win.height;
                                // A release outside still ends a drag begun inside.
                                if inside || !left_button {
                                    gui_proc::push_mouse_btn(wid as u32,
                                        mx64.saturating_sub(win.x).min(win.width.saturating_sub(1)) as u16,
                                        my64.saturating_sub(cy).min(win.height.saturating_sub(TB + 1)) as u16, 0, left_button);
                                }
                            }
                        }
                    }
                }
            }

            if !left_button && last_left_button {
                unsafe { (*wm).release_drag(); }
                for term in terminals.iter_mut() {
                    if term.mouse_up() { terminal_dirty = true; }
                }
            }
            if right_button && !last_right_button {
                let (mx64, my64) = (mx as u64, my as u64);
                unsafe { (*wm).handle_right_click(mx64, my64); }
                let pressed = content_window_at(unsafe { &*wm }, mx64, my64);
                if let Some(fm) = file_managers.iter_mut().find(|f| Some(f.window_id()) == pressed) {
                    unsafe { (*wm).bring_to_front(fm.window_id()); }
                    fm.right_click(mx64, my64);
                }
                needs_redraw = true;
            }
            last_left_button  = left_button;
            last_right_button = right_button;
        }

        if let Some(id) = unsafe { (*wm).take_close_request() } {
            launcher_app.visible = false; // it would cover the question
            if let Some(np) = notepads.iter_mut().find(|n| n.window_id() == id) { np.request_exit(); }
            unsafe { gui_proc::ask_to_close(id as u32); }
            needs_redraw = true;
        }
        while let Some(id) = notepads.iter().find(|n| n.wants_exit()).map(|n| n.window_id()) {
            unsafe { (*wm).remove_window(id); }
            handle_window_close(id, &mut terminals, &mut notepads, &mut file_managers, terminal_window_id);
            needs_redraw = true;
        }
        for np in notepads.iter() {
            unsafe { (*wm).set_ask_before_close(np.window_id(), np.has_unsaved_work()); }
        }

        if let FileAction::OpenFile(path) = file_action {
            // Check first, so a file Notepad can't edit doesn't leave an empty window.
            let opened = fileops::read(&path).ok_or("The file can't be read")
                .and_then(|data| notepad::NotepadApp::check(&data))
                .and_then(|()| {
                    let before = notepads.len();
                    let _ = spawn_program("notepad", &mut terminals, &mut notepads, &mut file_managers, graphics, unsafe { &mut *wm });
                    if notepads.len() == before { return Err("Too many windows are open"); }
                    notepads.last_mut().map_or(Ok(()), |np| np.open_path(&path))
                });
            if let Err(e) = opened {
                let focused = unsafe { (*wm).get_focused() };
                if let Some(fm) = file_managers.iter_mut().find(|f| Some(f.window_id()) == focused) { fm.show_error(e); }
            }
            needs_redraw = true;
        }

        if let Some(n) = clipboard::take_copy_notice() {
            let body = if n == 1 { alloc::string::String::from("Copied 1 character") }
                       else { alloc::format!("Copied {} characters", n) };
            notifications.push("Clipboard", &body, 0xFF5294E2);
            needs_redraw = true;
        }
        if launcher_app.tick() { needs_redraw = true; }
        if notifications.tick() { needs_redraw = true; }
        if net_probe.tick() { needs_redraw = true; }
        if matches!(net_probe.phase, NetProbePhase::Connecting { .. }) { needs_redraw = true; }

        // The terminal/notepad-only partial redraw path can't preserve z-order
        // when userspace (GUI-proc) windows are present, since it doesn't repaint
        // the background or windows beneath them. Escalate to a full redraw so the
        // interleaved z-order compositing runs.
        if terminal_dirty && (!file_managers.is_empty() || unsafe { gui_proc::has_active_windows() }) {
            needs_redraw = true;
        }

        // A userspace window presented a frame. Copy it straight to the
        // screen when nothing covers it; otherwise (another window or an
        // overlay is on top) fall back to a full z-ordered redraw.
        let mut proc_drawn: Vec<(u64, u64, u64, u64)> = Vec::new();
        if unsafe { gui_proc::take_layout_changed() } { needs_redraw = true; }
        if unsafe { gui_proc::take_present_flag() } && !needs_redraw {
            let overlay = start_menu.open || launcher_app.visible || overview.is_visible()
                || quick_settings.visible || calendar.visible
                || unsafe { (*wm).is_context_menu_visible() };
            let places = if overlay { None } else { unsafe { gui_proc::composite_dirty(graphics) } };
            match places {
                Some(p) => proc_drawn = p,
                None => needs_redraw = true,
            }
        }

        unsafe { gui_proc::tell_sizes(); }

        // ── Draw ──────────────────────────────────────────────────────────────
        let mut did_draw = false;

        if needs_redraw {
            unsafe { refresh_compositor_geometry(graphics, &*wm, terminal_window_id); }
            let bg = unsafe { (*wm).get_background_style() };
            graphics.draw_background(bg);
            unsafe { (*wm).draw_taskbar(graphics); }
            start_menu.draw_button(graphics);
            let z: Vec<usize> = unsafe { (*wm).z_order_slice().to_vec() };
            for &wid in z.iter() {
                unsafe { (*wm).draw_window(graphics, wid); }
                for term in terminals.iter() {
                    if term.window_id() == wid { term.draw(graphics, unsafe { &*wm }); break; }
                }
                for np in notepads.iter_mut() {
                    if np.window_id() == wid { np.draw(graphics, unsafe { &*wm }); break; }
                }
                for fm in file_managers.iter_mut() {
                    if fm.window_id() == wid { fm.draw(graphics, unsafe { &*wm }); break; }
                }
                if wid == sysinfo_window_id {
                    unsafe { draw_sysinfo_panel(graphics, &*wm, sysinfo_window_id, &net_probe); }
                }
                // Composite this window's GUI-proc content (if any) right here,
                // so userspace windows stack in the same z-order as native ones
                // instead of always painting on top in a later batch pass.
                unsafe { gui_proc::composite_window(graphics, wid as u32); }
            }
            launcher_app.draw(graphics, screen_h);
            unsafe { (*wm).draw_context_menu(graphics); }
            start_menu.draw_menu(graphics);
            for np in notepads.iter() { np.draw_dropdown_overlay(graphics, unsafe { &*wm }); }
            overview.draw(graphics, unsafe { &*wm }, screen_w, screen_h);
            quick_settings.draw(graphics, screen_w);
            calendar.draw(graphics, screen_w);
            notifications.draw(graphics, screen_w);
            needs_redraw = false; terminal_dirty = false; clock_dirty = false;
            did_draw = true;
        } else if terminal_dirty {
            for term in terminals.iter() {
                if !term.is_compositor_mode() {
                    unsafe { (*wm).draw_window(graphics, term.window_id()); }
                    term.draw(graphics, unsafe { &*wm });
                }
            }
            for np in notepads.iter_mut() {
                unsafe { (*wm).draw_window(graphics, np.window_id()); }
                np.draw(graphics, unsafe { &*wm });
            }
            unsafe { gui_proc::composite_all(graphics); }
            for np in notepads.iter() { np.draw_dropdown_overlay(graphics, unsafe { &*wm }); }
            overview.draw(graphics, unsafe { &*wm }, screen_w, screen_h);
            quick_settings.draw(graphics, screen_w);
            calendar.draw(graphics, screen_w);
            notifications.draw(graphics, screen_w);
            terminal_dirty = false; clock_dirty = false; did_draw = true;
        } else if clock_dirty {
            unsafe { (*wm).draw_taskbar(graphics); }
            start_menu.draw_button(graphics);
            calendar.draw(graphics, screen_w);
            notifications.draw(graphics, screen_w);
            clock_dirty = false; did_draw = true;
        }

        if unsafe { compositor::process_messages() } { did_draw = true; }

        if let Some(pid) = unsafe { gui_proc::overdue_close() } {
            unsafe { scheduler::kill(pid as scheduler::Pid); }
        }
        if let Some((pid, exit_code)) = unsafe { scheduler::tick() } {
            for term in terminals.iter_mut() { term.on_task_exit(pid, exit_code); }
            unsafe { gui_proc::on_process_exit(pid as u32); }
            if wayland == Some(pid) { wayland = None; }
            terminal_dirty = true; needs_redraw = true;
        }
        for term in terminals.iter_mut() {
            if term.poll_task_outputs() { terminal_dirty = true; }
        }
        if !proc_drawn.is_empty() {
            notifications.draw(graphics, screen_w); // toasts stay on top
        }

        // Present — full blit if drew, or cursor-only blit if only cursor moved.
        let cursor_moved = cursor_pos.map(|(mx, my)| (mx, my) != prev_cursor_pos).unwrap_or(false);
        if let Some((mx, my)) = cursor_pos {
            saved_pixels = graphics.save_cursor_area(mx, my);
            graphics.draw_cursor(mx, my, 0xFFFFFFFF);
        }
        if did_draw {
            graphics.present();
        } else {
            for &(x, y, w, h) in &proc_drawn {
                graphics.present_region(x as i64, y as i64, w as usize, h as usize);
            }
        }
        if !did_draw && cursor_moved {
            const CW: usize = 11; const CH: usize = 19;
            if prev_cursor_pos.0 >= 0 {
                graphics.present_region(prev_cursor_pos.0, prev_cursor_pos.1, CW, CH);
            }
            if let Some((mx, my)) = cursor_pos {
                graphics.present_region(mx, my, CW, CH);
            }
        }

        unsafe { crate::kernel::net::poll(); }
        if !scheduler::has_more_to_run() { crate::kernel::cpu::wait_for_interrupt(); }
    }
}

// ── Window lifecycle helpers ──────────────────────────────────────────────────

fn handle_window_close(
    closed_id: usize,
    terminals: &mut Vec<terminal::TerminalApp>,
    notepads:  &mut Vec<notepad::NotepadApp>,
    file_managers: &mut Vec<FileManager>,
    terminal_window_id: usize,
) {
    if unsafe { gui_proc::is_proc_window(closed_id as u32) } {
        unsafe { gui_proc::on_window_closed(closed_id as u32); }
    }
    terminals.retain(|t| t.window_id() != closed_id);
    notepads.retain(|n| n.window_id() != closed_id);
    file_managers.retain(|f| f.window_id() != closed_id);
    if closed_id == terminal_window_id { unsafe { compositor::disable(); } }
}

fn spawn_program(
    name: &str,
    terminals: &mut Vec<terminal::TerminalApp>,
    notepads:  &mut Vec<notepad::NotepadApp>,
    file_managers: &mut Vec<FileManager>,
    graphics: &Graphics,
    wm: &mut WindowManager,
) -> Result<(), &'static str> {
    if name == "notepad" {
        let (w, h) = graphics.get_dimensions();
        let offset  = (notepads.len() as u64).min(4) * 24;
        let win_w   = (w * 40 / 100).max(580).min(w.saturating_sub(160 + offset + 20));
        let win_h   = (h * 55 / 100).max(420).min(h.saturating_sub(70  + offset + 60));
        if let Some(wid) = wm.add_window(widgets::Window::new(160 + offset, 70 + offset, win_w, win_h, "Notepad")) {
            wm.set_focused(Some(wid));
            notepads.push(notepad::NotepadApp::new(wid));
        }
        return Ok(());
    }

    if name == "filemanager" {
        let (w, h) = graphics.get_dimensions();
        let offset = (file_managers.len() as u64).min(4) * 24;
        let win_w  = (w * 76 / 100).min(1440);
        let win_h  = (h * 74 / 100).min(860);
        let (x, y) = ((w - win_w) / 2 + offset, 64 + (h - 64 - win_h) / 3 + offset);
        if let Some(wid) = wm.add_window(widgets::Window::new(x, y, win_w, win_h, "Files")) {
            wm.set_focused(Some(wid));
            file_managers.push(FileManager::new(wid));
        }
        return Ok(());
    }

    let code = match programs::find(name) { Some(c) => c, None => return Err("not in this build") };

    if TERMINAL_PROGRAMS.contains(&name) {
        let (w, h) = graphics.get_dimensions();
        let offset  = (terminals.len() as u64).min(4) * 28;
        let win_w   = (w * 42 / 100).max(540).min(w.saturating_sub(30 + offset + 10));
        let win_h   = (h * 55 / 100).max(380).min(h.saturating_sub(60 + offset + 50));
        let title   = if name == "sh" { "Shell" } else { "Terminal" };
        if let Some(wid) = wm.add_window(widgets::Window::new(30 + offset, 60 + offset, win_w, win_h, title)) {
            wm.set_focused(Some(wid));
            let mut term = terminal::TerminalApp::new(wid);
            let started = unsafe { scheduler::spawn(code, name) };
            if let Ok(pid) = started { term.attach_foreground(pid); }
            terminals.push(term);
            started?;
        }
    } else {
        unsafe { scheduler::spawn(code, name) }?;
    }
    Ok(())
}

/// The topmost window at a point, if the point is in its content rather than
/// its title bar.
fn content_window_at(wm: &WindowManager, mx: u64, my: u64) -> Option<usize> {
    let id = wm.window_at(mx, my)?;
    (my >= wm.get_window(id)?.y + 34).then_some(id)
}

/// Sync the compositor clip rect to the terminal window's content area.
pub unsafe fn refresh_compositor_geometry(
    _graphics: &Graphics,
    wm: &WindowManager,
    terminal_id: usize,
) {
    const TITLE_BAR_H: u64 = 34;
    if let Some(win) = wm.get_window(terminal_id) {
        unsafe {
            compositor::update_geometry(
                win.x, win.y + TITLE_BAR_H, win.width,
                win.height.saturating_sub(TITLE_BAR_H),
            );
        }
    }
}
