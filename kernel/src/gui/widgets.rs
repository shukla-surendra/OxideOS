//! A window as the window manager keeps it.

use super::theme::TITLE_H;

#[derive(Clone, Copy)]
pub struct Window {
    pub x: u64,
    pub y: u64,
    pub width: u64,
    pub height: u64,
    pub title: &'static str,
    /// Which of `apps::APPS` it belongs to, or "".
    pub app: &'static str,
    pub visible: bool,
}

impl Window {
    pub fn new(x: u64, y: u64, width: u64, height: u64, title: &'static str, app: &'static str) -> Self {
        Self { x, y, width, height, title, app, visible: true }
    }

    pub fn is_titlebar_clicked(&self, mouse_x: u64, mouse_y: u64) -> bool {
        self.visible && mouse_x >= self.x && mouse_x < self.x + self.width && mouse_y >= self.y && mouse_y < self.y + TITLE_H
    }
}
