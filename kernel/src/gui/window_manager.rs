//! The windows on the desktop: where they are, which is in front, their frames,
//! and what the mouse does to those.

use super::graphics::{corner_hole, Graphics};
use super::icons::{self, Sign};
use super::theme::{self, BAR_H, TITLE_H, WINDOW_R};
use super::widgets::Window;
use super::{apps, fonts, file_view::{fit_bold, Rect}};
use crate::kernel::serial::SERIAL_PORT;

const MAX_WINDOWS: usize = 16;
/// How far outside and inside of a window its edge can be taken, and how close to a corner
/// both edges move.
const EDGE_OUT:    u64 = 6;
const EDGE_IN:     u64 = 4;
const EDGE_CORNER: u64 = 16;
pub const EDGE_RIGHT: u8 = 1;
pub const EDGE_BOTTOM: u8 = 2;
pub const EDGE_LEFT: u8 = 4;
pub const EDGE_TOP: u8 = 8;
const MIN_WIN_W:   u64 = 200;
const MIN_WIN_H:   u64 = 100;
/// The pointer this close to the screen's edge offers to fill half of it.
const SNAP_EDGE:   u64 = 6;
const DOUBLE_CLICK_TICKS: u64 = 50;

/// What was behind the corners of each window when it was last drawn.
static mut BEHIND: [[u32; CORNERS]; MAX_WINDOWS] = [[0; CORNERS]; MAX_WINDOWS];
/// The largest `Graphics::scale`.
const MAX_SCALE: usize = 2;
const R: usize = WINDOW_R as usize * MAX_SCALE;
const CORNERS: usize = 4 * R * R;

/// The buttons in a title bar.
#[derive(Clone, Copy, PartialEq)]
enum Button { Close, Maximize, Minimize }

#[derive(Clone, Copy, PartialEq)]
pub enum WindowState {
    Normal,
    Minimized,
    Maximized,
    SnappedLeft,   // drag-to-left-edge: fills left half of screen
    SnappedRight,  // drag-to-right-edge: fills right half of screen
}

pub struct WindowManager {
    windows: [Option<Window>; MAX_WINDOWS],
    window_states: [WindowState; MAX_WINDOWS],
    saved_positions: [(u64, u64, u64, u64); MAX_WINDOWS], // x, y, width, height before maximize
    z_order: [usize; MAX_WINDOWS],
    window_count: usize,
    focused_window: Option<usize>,
    dragging_window: Option<usize>,
    drag_offset_x: i64,
    drag_offset_y: i64,
    screen_width: u64,
    screen_height: u64,
    // ID of the last window closed via the × button (cleared by take_closed_window).
    last_closed_window: Option<usize>,
    // Windows with unsaved work: their owner is asked before they close.
    ask_before_close: [bool; MAX_WINDOWS],
    close_request: Option<usize>,
    /// Dialogs: the window that each of them stays above.
    above: [Option<usize>; MAX_WINDOWS],
    /// The button under the pointer.
    hover: Option<(usize, Button)>,
    pointer: (u64, u64),
    /// The last press on a title bar: which window's, and when.
    title_press: (usize, u64),
    // Window resize state
    resizing_window:   Option<usize>,
    resize_edge:       u8,           // EDGE_…
    resize_start_mx:   i64,
    resize_start_my:   i64,
    /// The window as it was.
    resize_start:      Rect,
}

impl WindowManager {
    pub const fn new() -> Self {
        Self {
            windows: [None; MAX_WINDOWS],
            window_states: [WindowState::Normal; MAX_WINDOWS],
            saved_positions: [(0, 0, 0, 0); MAX_WINDOWS],
            z_order: [0; MAX_WINDOWS],
            window_count: 0,
            focused_window: None,
            dragging_window: None,
            drag_offset_x: 0,
            drag_offset_y: 0,
            screen_width: 1280,
            screen_height: 800,
            last_closed_window: None,
            ask_before_close: [false; MAX_WINDOWS],
            close_request: None,
            above: [None; MAX_WINDOWS],
            hover: None,
            pointer: (0, 0),
            title_press: (MAX_WINDOWS, 0),
            resizing_window: None,
            resize_edge: 0,
            resize_start_mx: 0,
            resize_start_my: 0,
            resize_start: Rect { x: 0, y: 0, w: 0, h: 0 },
        }
    }

    /// Returns the WM window id of the most recently × -closed window, then
    /// clears it.  Called from the main loop to propagate close to gui_proc.
    pub fn take_closed_window(&mut self) -> Option<usize> {
        self.last_closed_window.take()
    }

    pub fn set_ask_before_close(&mut self, window_id: usize, ask: bool) {
        if window_id < MAX_WINDOWS { self.ask_before_close[window_id] = ask; }
    }

    /// The window the user tried to close but whose owner must be asked first.
    pub fn take_close_request(&mut self) -> Option<usize> {
        self.close_request.take()
    }

    /// Close a window for the user. Returns false if its owner has to be asked
    /// first; the window is then brought up so the question can be seen.
    pub fn close_window(&mut self, window_id: usize) -> bool {
        if window_id < MAX_WINDOWS && self.ask_before_close[window_id] {
            if self.window_states[window_id] == WindowState::Minimized { self.restore_window(window_id); }
            self.bring_to_front(window_id);
            self.close_request = Some(window_id);
            return false;
        }
        self.remove_window(window_id);
        true
    }

    pub fn set_screen_dimensions(&mut self, width: u64, height: u64) {
        self.screen_width = width;
        self.screen_height = height;
    }

    pub fn add_window(&mut self, window: Window) -> Option<usize> {
        if self.window_count >= MAX_WINDOWS {
            unsafe {
                SERIAL_PORT.write_str("WindowManager: Maximum windows reached\n");
            }
            return None;
        }

        for i in 0..MAX_WINDOWS {
            if self.windows[i].is_none() {
                self.windows[i] = Some(window);
                self.window_states[i] = WindowState::Normal;
                self.z_order[self.window_count] = i;
                self.window_count += 1;
                self.focused_window = Some(i);
                
                unsafe {
                    SERIAL_PORT.write_str("WindowManager: Added window ID ");
                    SERIAL_PORT.write_decimal(i as u32);
                    SERIAL_PORT.write_str("\n");
                }
                
                return Some(i);
            }
        }
        
        None
    }

    pub fn remove_window(&mut self, window_id: usize) {
        if window_id >= MAX_WINDOWS || self.windows[window_id].is_none() {
            return;
        }

        self.windows[window_id] = None;
        self.ask_before_close[window_id] = false;
        self.above[window_id] = None;
        for a in &mut self.above { if *a == Some(window_id) { *a = None; } }
        
        let mut found_idx = None;
        for i in 0..self.window_count {
            if self.z_order[i] == window_id {
                found_idx = Some(i);
                break;
            }
        }
        
        if let Some(idx) = found_idx {
            for i in idx..self.window_count - 1 {
                self.z_order[i] = self.z_order[i + 1];
            }
            self.window_count -= 1;
        }
        
        if self.focused_window == Some(window_id) {
            self.focused_window = self.front();
        }
        
        if self.dragging_window == Some(window_id) { self.dragging_window = None; }
        if self.resizing_window == Some(window_id) { self.resizing_window = None; }
        self.hover = None;
    }

    /// The topmost window that can be seen.
    pub fn front(&self) -> Option<usize> {
        self.z_order_slice().iter().rev().copied().find(|&id| self.is_window_visible(id))
    }

    pub fn minimize_window(&mut self, window_id: usize) {
        if window_id >= MAX_WINDOWS || self.windows[window_id].is_none() {
            return;
        }

        self.window_states[window_id] = WindowState::Minimized;
        
        if self.focused_window == Some(window_id) { self.focused_window = self.front(); }

        unsafe {
            SERIAL_PORT.write_str("WindowManager: Minimized window ");
            SERIAL_PORT.write_decimal(window_id as u32);
            SERIAL_PORT.write_str("\n");
        }
    }

    pub fn maximize_window(&mut self, window_id: usize) {
        if window_id >= MAX_WINDOWS { return; }

        if let Some(ref mut window) = self.windows[window_id] {
            match self.window_states[window_id] {
                WindowState::Maximized
                | WindowState::SnappedLeft
                | WindowState::SnappedRight => {
                    // Restore to saved pre-snap/pre-maximize position
                    let (x, y, w, h) = self.saved_positions[window_id];
                    window.x = x; window.y = y; window.width = w; window.height = h;
                    self.window_states[window_id] = WindowState::Normal;
                },
                _ => {
                    self.saved_positions[window_id] = (window.x, window.y, window.width, window.height);
                    window.x = 0;
                    window.y = BAR_H;
                    window.width  = self.screen_width;
                    window.height = self.screen_height.saturating_sub(BAR_H);
                    self.window_states[window_id] = WindowState::Maximized;
                }
            }
        }
    }

    pub fn restore_window(&mut self, window_id: usize) {
        if window_id >= MAX_WINDOWS { return; }
        match self.window_states[window_id] {
            WindowState::Minimized => {
                self.window_states[window_id] = WindowState::Normal;
                self.bring_to_front(window_id);
            },
            WindowState::Maximized
            | WindowState::SnappedLeft
            | WindowState::SnappedRight => {
                self.maximize_window(window_id); // toggles back to Normal
            },
            WindowState::Normal => {}
        }
    }

    /// Snap `window_id` to the left half of the screen (saves current position).
    pub fn snap_left(&mut self, window_id: usize) {
        if window_id >= MAX_WINDOWS { return; }
        if let Some(ref mut win) = self.windows[window_id] {
            self.saved_positions[window_id] = (win.x, win.y, win.width, win.height);
            win.x = 0;
            win.y = BAR_H;
            win.width  = self.screen_width / 2;
            win.height = self.screen_height.saturating_sub(BAR_H);
            self.window_states[window_id] = WindowState::SnappedLeft;
        }
    }

    /// Snap `window_id` to the right half of the screen (saves current position).
    pub fn snap_right(&mut self, window_id: usize) {
        if window_id >= MAX_WINDOWS { return; }
        if let Some(ref mut win) = self.windows[window_id] {
            self.saved_positions[window_id] = (win.x, win.y, win.width, win.height);
            win.x = self.screen_width / 2;
            win.y = BAR_H;
            win.width  = self.screen_width / 2;
            win.height = self.screen_height.saturating_sub(BAR_H);
            self.window_states[window_id] = WindowState::SnappedRight;
        }
    }

    pub fn bring_to_front(&mut self, window_id: usize) {
        if window_id >= MAX_WINDOWS || self.windows[window_id].is_none() {
            return;
        }

        self.focused_window = Some(window_id);
        self.raise(window_id);
    }

    /// Put a window on top, and its dialogs on top of it.
    fn raise(&mut self, window_id: usize) {
        let order = &mut self.z_order[..self.window_count];
        let Some(pos) = order.iter().position(|&id| id == window_id) else { return };
        order[pos..].rotate_left(1);
        for id in self.z_order { if self.above[id] == Some(window_id) && id != window_id { self.raise(id); } }
    }

    /// `window_id` is a dialog of `other` from now on.
    pub fn keep_above(&mut self, window_id: usize, other: Option<usize>) {
        // Not in a circle.
        let mut next = other;
        while let Some(id) = next {
            if id == window_id { return; }
            next = self.above[id];
        }
        self.above[window_id] = other;
        if other.is_some() { self.raise(window_id); }
    }

    /// The edges of a window that a press here would move, as bits.
    fn edges_at(window: &Window, mx: u64, my: u64) -> u8 {
        let (right, bottom) = (window.x + window.width, window.y + window.height);
        if mx + EDGE_OUT < window.x || mx >= right + EDGE_OUT || my + EDGE_OUT < window.y || my >= bottom + EDGE_OUT { return 0; }
        // Near a corner both edges move, which is easier to hit than the corner itself.
        let side = mx < window.x + EDGE_IN || mx + EDGE_IN >= right || my < window.y + EDGE_IN || my + EDGE_IN >= bottom;
        if !side { return 0; }
        let mut edges = 0;
        if mx + EDGE_CORNER >= right { edges |= EDGE_RIGHT; }
        else if mx < window.x + EDGE_CORNER { edges |= EDGE_LEFT; }
        if my + EDGE_CORNER >= bottom { edges |= EDGE_BOTTOM; }
        else if my < window.y + EDGE_CORNER { edges |= EDGE_TOP; }
        edges
    }

    /// The same for all windows, and while an edge is being moved: what the pointer shows.
    pub fn resize_edges(&self, mx: u64, my: u64) -> u8 {
        if self.resizing_window.is_some() { return self.resize_edge; }
        if self.dragging_window.is_some() { return 0; }
        for &id in self.z_order[..self.window_count].iter().rev() {
            let Some(w) = self.windows[id].as_ref().filter(|w| w.visible && self.window_states[id] != WindowState::Minimized) else { continue };
            if Self::button_at(w, mx, my).is_some() { return 0; }
            let edges = if self.window_states[id] == WindowState::Normal { Self::edges_at(w, mx, my) } else { 0 };
            if edges != 0 { return edges; }
            if Rect::new(w.x, w.y, w.width, w.height).has(mx, my) { return 0; }
        }
        0
    }

    pub fn handle_click(&mut self, mouse_x: u64, mouse_y: u64) -> bool {
        // Check windows from top to bottom
        let mut clicked_window: Option<usize> = None;
        let mut clicked_button = None;
        let mut clicked_titlebar = false;
        let mut clicked_resize_edge: u8 = 0;
        let mut drag_offset_x = 0i64;
        let mut drag_offset_y = 0i64;

        for i in (0..self.window_count).rev() {
            let window_id = self.z_order[i];

            if self.window_states[window_id] == WindowState::Minimized {
                continue;
            }

            if let Some(ref window) = self.windows[window_id] {
                if !window.visible {
                    continue;
                }

                // Check window control buttons
                if let Some(b) = Self::button_at(window, mouse_x, mouse_y) {
                    clicked_window = Some(window_id);
                    clicked_button = Some(b);
                    break;
                }

                // Check resize edges (only Normal windows)
                if self.window_states[window_id] == WindowState::Normal {
                    let edge = Self::edges_at(window, mouse_x, mouse_y);
                    if edge > 0 {
                        clicked_window = Some(window_id);
                        clicked_resize_edge = edge;
                        break;
                    }
                }

                if window.is_titlebar_clicked(mouse_x, mouse_y) {
                    clicked_window = Some(window_id);
                    clicked_titlebar = true;
                    drag_offset_x = mouse_x as i64 - window.x as i64;
                    drag_offset_y = mouse_y as i64 - window.y as i64;
                    break;
                }

                if mouse_x >= window.x && mouse_x < window.x + window.width &&
                   mouse_y >= window.y && mouse_y < window.y + window.height {
                    clicked_window = Some(window_id);
                    break;
                }
            }
        }

        if let Some(window_id) = clicked_window {
            if let Some(button) = clicked_button {
                match button {
                    Button::Close => if self.close_window(window_id) { self.last_closed_window = Some(window_id); },
                    Button::Maximize => { self.bring_to_front(window_id); self.maximize_window(window_id); }
                    Button::Minimize => self.minimize_window(window_id),
                }
                self.hover = None;
            } else if clicked_resize_edge > 0 {
                self.bring_to_front(window_id);
                if let Some(ref w) = self.windows[window_id] {
                    self.resizing_window  = Some(window_id);
                    self.resize_edge      = clicked_resize_edge;
                    self.resize_start_mx  = mouse_x as i64;
                    self.resize_start_my  = mouse_y as i64;
                    self.resize_start     = Rect::new(w.x, w.y, w.width, w.height);
                }
            } else if clicked_titlebar {
                self.bring_to_front(window_id);
                let now = unsafe { crate::kernel::timer::get_ticks() };
                let (last, when) = core::mem::replace(&mut self.title_press, (window_id, now));
                if last == window_id && now.saturating_sub(when) < DOUBLE_CLICK_TICKS {
                    self.title_press.0 = MAX_WINDOWS;
                    self.maximize_window(window_id);
                    return true;
                }
                let state = self.window_states[window_id];
                if state != WindowState::Maximized {
                    // Dragging a snapped window restores it to its saved size first
                    if matches!(state, WindowState::SnappedLeft | WindowState::SnappedRight) {
                        self.restore_window(window_id);
                        // Keep it under the pointer at its old size.
                        if let Some(w) = &mut self.windows[window_id] {
                            drag_offset_x = drag_offset_x.min(w.width as i64 / 2);
                            w.x = (mouse_x as i64 - drag_offset_x).max(0) as u64;
                            w.y = window_top(mouse_y, drag_offset_y);
                        }
                    }
                    self.dragging_window = Some(window_id);
                    self.drag_offset_x = drag_offset_x;
                    self.drag_offset_y = drag_offset_y;
                }
            } else {
                self.bring_to_front(window_id);
            }

            return true;
        }

        // The desktop itself: no window has the keyboard then.
        self.focused_window = None;
        false
    }

    fn button_rect(window: &Window, button: Button) -> Rect {
        let n = match button { Button::Close => 0, Button::Maximize => 1, Button::Minimize => 2 };
        Rect::new((window.x + window.width).saturating_sub(34 + n * 30), window.y + 5, 28, 24)
    }

    fn button_at(window: &Window, mx: u64, my: u64) -> Option<Button> {
        [Button::Close, Button::Maximize, Button::Minimize].into_iter().find(|&b| Self::button_rect(window, b).has(mx, my))
    }

    /// Returns whether something looks different now.
    pub fn handle_mouse_move(&mut self, mx: u64, my: u64) -> bool {
        self.pointer = (mx, my);
        let hover = self.window_at(mx, my)
            .and_then(|id| Some((id, Self::button_at(self.windows[id].as_ref()?, mx, my)?)));
        core::mem::replace(&mut self.hover, hover) != hover
    }

    pub fn handle_drag(&mut self, mouse_x: u64, mouse_y: u64) {
        // Resize takes priority over move
        if let Some(window_id) = self.resizing_window {
            let dx = mouse_x as i64 - self.resize_start_mx;
            let dy = mouse_y as i64 - self.resize_start_my;
            let edge = self.resize_edge;
            if let Some(ref mut win) = self.windows[window_id] {
                let was = self.resize_start;
                if edge & EDGE_RIGHT != 0 { win.width = (was.w as i64 + dx).max(MIN_WIN_W as i64) as u64; }
                if edge & EDGE_BOTTOM != 0 { win.height = (was.h as i64 + dy).max(MIN_WIN_H as i64) as u64; }
                // The opposite edge stays where it is.
                let (right, bottom) = (was.x + was.w, was.y + was.h);
                if edge & EDGE_LEFT != 0 {
                    win.x = (was.x as i64 + dx).clamp(0, right.saturating_sub(MIN_WIN_W) as i64) as u64;
                    win.width = right - win.x;
                }
                if edge & EDGE_TOP != 0 {
                    win.y = (was.y as i64 + dy).clamp(BAR_H as i64, bottom.saturating_sub(MIN_WIN_H).max(BAR_H) as i64) as u64;
                    win.height = bottom - win.y;
                }
            }
            return;
        }
        if let Some(window_id) = self.dragging_window {
            if let Some(ref mut window) = self.windows[window_id] {
                window.x = (mouse_x as i64 - self.drag_offset_x).clamp(0, self.screen_width as i64 - 60) as u64;
                window.y = window_top(mouse_y, self.drag_offset_y);
            }
        }
    }

    pub fn release_drag(&mut self) {
        if self.resizing_window.is_some() {
            self.resizing_window = None;
            return;
        }
        if let Some(window_id) = self.dragging_window {
            match self.snap_offer() {
                Some(WindowState::SnappedLeft)  => self.snap_left(window_id),
                Some(WindowState::SnappedRight) => self.snap_right(window_id),
                Some(WindowState::Maximized)    => self.maximize_window(window_id),
                _ => {}
            }
            self.dragging_window = None;
        }
    }

    /// What letting go of a dragged window here would do to it.
    fn snap_offer(&self) -> Option<WindowState> {
        let id = self.dragging_window?;
        if self.window_states[id] != WindowState::Normal { return None; }
        let (mx, my) = self.pointer;
        if mx < SNAP_EDGE { Some(WindowState::SnappedLeft) }
        else if mx + SNAP_EDGE >= self.screen_width { Some(WindowState::SnappedRight) }
        else if my < BAR_H { Some(WindowState::Maximized) }
        else { None }
    }

    /// Show where the window would go.
    pub fn draw_snap_offer(&self, g: &Graphics) {
        let Some(offer) = self.snap_offer() else { return };
        let half = self.screen_width / 2;
        let (x, w) = match offer {
            WindowState::SnappedLeft  => (0, half),
            WindowState::SnappedRight => (half, half),
            _ => (0, self.screen_width),
        };
        let (y, h) = (BAR_H, self.screen_height - BAR_H);
        g.shade_smooth_rect(x + 8, y + 8, w - 16, h - 16, 14, theme::accent(), 70);
        g.stroke_smooth_rect(x + 8, y + 8, w - 16, h - 16, 14, theme::accent_light(), 220);
    }

    /// Whether a window fills the screen, or half of it.
    pub fn any_filling(&self) -> bool {
        self.z_order_slice().iter().any(|&id| self.is_window_visible(id) && self.window_states[id] != WindowState::Normal)
    }

    /// The topmost visible window containing screen point (x, y).
    pub fn window_at(&self, x: u64, y: u64) -> Option<usize> {
        self.z_order_slice().iter().rev().copied().find(|&id| {
            self.is_window_visible(id) && self.get_window(id).is_some_and(|w| {
                x >= w.x && x < w.x + w.width && y >= w.y && y < w.y + w.height
            })
        })
    }

    pub fn z_order_slice(&self) -> &[usize] {
        &self.z_order[..self.window_count]
    }

    /// Everything of a window but its content. `finish_window` must follow once
    /// that is drawn too.
    pub fn draw_window(&self, g: &Graphics, id: usize) {
        if !self.is_window_visible(id) { return; }
        let Some(w) = self.get_window(id) else { return };
        if self.window_states[id] == WindowState::Normal {
            let (blur, strength) = if self.focused_window == Some(id) { (40, 0x70) } else { (24, 0x48) };
            g.draw_soft_shadow(w.x, w.y, w.width, w.height, blur, strength);
            if w.x > 0 { g.stroke_smooth_rect(w.x - 1, w.y - 1, w.width + 2, w.height + 2, WINDOW_R + 1, 0xFF08080A, 200); }
            for (n, (x, y, ..)) in corner_pixels(w, g.scale()) { unsafe { BEHIND[id][n] = g.get_px(x, y); } }
        }
        self.draw_title(g, id);
        g.fill_rect(w.x, w.y + TITLE_H, w.width, w.height.saturating_sub(TITLE_H), theme::BG);
    }

    /// The title bar alone, over itself.
    pub fn draw_title(&self, g: &Graphics, id: usize) {
        let Some(w) = self.get_window(id) else { return };
        let front = self.focused_window == Some(id);
        g.fill_rect(w.x, w.y, w.width, TITLE_H, if front { theme::BAR } else { theme::BAR_BLUR });
        g.fill_rect(w.x, w.y, w.width, 1, if front { 0xFF4C4C52 } else { 0xFF38383C });
        g.fill_rect(w.x, w.y + TITLE_H - 1, w.width, 1, 0xFF222225);

        let icon = apps::index(w.app).map(|i| apps::APPS[i].icon);
        match icon {
            Some(icon) => icons::draw(g, w.x + 9, w.y + 7, 20, icon),
            None       => icons::letter(g, w.x + 9, w.y + 7, 20, w.title),
        }
        let title = fit_bold(w.title, w.width.saturating_sub(38 + 104));
        let color = if front { theme::TEXT } else { theme::FAINT };
        fonts::draw_string_bold(g, w.x + 38, w.y + 9, &title, color);

        for button in [Button::Close, Button::Maximize, Button::Minimize] {
            let r = Self::button_rect(w, button);
            let hot = self.hover == Some((id, button));
            if hot { g.fill_smooth_rect(r.x, r.y, r.w, r.h, 7, if button == Button::Close { theme::DANGER } else { theme::BUTTON_ON }); }
            let sign = match button {
                Button::Close => Sign::Close,
                Button::Minimize => Sign::Minimize,
                Button::Maximize if self.window_states[id] == WindowState::Normal => Sign::Maximize,
                Button::Maximize => Sign::Restore,
            };
            let color = if hot { 0xFFFFFFFF } else if front { theme::DIM } else { theme::FAINT };
            icons::sign(g, r.x + 7, r.y + 5, 14, sign, color);
        }
    }

    /// Round the corners: put back what is behind them. With `only`, where
    /// something was drawn since they were last rounded.
    pub fn finish_window(&self, g: &Graphics, id: usize, only: Option<(u64, u64, u64, u64)>) {
        if !self.is_window_visible(id) || self.window_states[id] != WindowState::Normal { return; }
        let Some(w) = self.get_window(id) else { return };
        let k = g.scale();
        for (n, (x, y, hole)) in corner_pixels(w, k) {
            if only.is_some_and(|(ox, oy, ow, oh)| x < ox * k || y < oy * k || x >= (ox + ow) * k || y >= (oy + oh) * k) { continue; }
            g.blend_px(x, y, unsafe { BEHIND[id][n] }, hole);
        }
    }

    pub fn get_window(&self, window_id: usize) -> Option<&Window> {
        if window_id < MAX_WINDOWS {
            self.windows[window_id].as_ref()
        } else {
            None
        }
    }

    pub fn get_window_mut(&mut self, window_id: usize) -> Option<&mut Window> {
        if window_id < MAX_WINDOWS {
            self.windows[window_id].as_mut()
        } else {
            None
        }
    }

    pub fn get_focused(&self) -> Option<usize> {
        self.focused_window
    }

    pub fn set_focused(&mut self, id: Option<usize>) {
        self.focused_window = id;
    }

    pub fn is_window_visible(&self, window_id: usize) -> bool {
        if window_id >= MAX_WINDOWS { return false; }
        self.windows[window_id]
            .as_ref()
            .map(|window| window.visible && self.window_states[window_id] != WindowState::Minimized)
            .unwrap_or(false)
    }

    /// As in `gui_proc::STATE_*`.
    pub fn state_code(&self, window_id: usize) -> u8 {
        match self.window_states.get(window_id) {
            Some(WindowState::Maximized) => 1,
            Some(WindowState::Minimized) => 2,
            Some(WindowState::SnappedLeft | WindowState::SnappedRight) => 3,
            _ => 0,
        }
    }

    pub fn is_resizing(&self, window_id: usize) -> bool { self.resizing_window == Some(window_id) }

    pub fn is_dragging(&self) -> bool {
        self.dragging_window.is_some() || self.resizing_window.is_some()
    }

    pub fn get_screen_dimensions(&self) -> (u64, u64) {
        (self.screen_width, self.screen_height)
    }
}

/// The device pixels, `k` for each unit, of a window's four corners: a number for each,
/// where it is, and how much of what is behind the window shows there.
fn corner_pixels(w: &Window, k: u64) -> impl Iterator<Item = (usize, (u64, u64, u8))> + use<> {
    let (x, y, right, bottom) = (w.x * k, w.y * k, (w.x + w.width) * k, (w.y + w.height) * k);
    let r = R / MAX_SCALE * k as usize;
    (0..4 * r * r).filter_map(move |n| {
        let (corner, j, i) = (n / (r * r), (n / r % r) as u64, (n % r) as u64);
        let hole = corner_hole(WINDOW_R * k, i, j);
        let px = if corner % 2 == 0 { x + i } else { right - 1 - i };
        let py = if corner < 2 { y + j } else { bottom - 1 - j };
        (hole > 0).then_some((n, (px, py, hole)))
    })
}

/// Where a window's top goes when it is dragged by a point `grab` below it.
fn window_top(pointer: u64, grab: i64) -> u64 { (pointer as i64 - grab).max(BAR_H as i64) as u64 }

/// Where a new window goes: the middle, a little further for each `nth`, clear
/// of the bar and if possible of the dock.
pub fn place(screen_w: u64, screen_h: u64, w: u64, h: u64, nth: u64) -> (u64, u64) {
    let off = nth % 6 * 26;
    let room = screen_h.saturating_sub(BAR_H + super::dock::height());
    let x = (screen_w.saturating_sub(w) / 2 + off).min(screen_w.saturating_sub(w));
    let y = BAR_H + (room.saturating_sub(h) / 2 + off).min(room.saturating_sub(h)).max(8);
    (x, y)
}
