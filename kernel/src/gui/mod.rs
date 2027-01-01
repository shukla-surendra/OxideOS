//! The desktop.

// The PS/2 mouse is a driver, not a desktop component; re-exported so
// `crate::gui::mouse` keeps working for the desktop code.
pub use crate::kernel::drivers::mouse;
pub mod graphics;
pub mod fonts;
pub mod theme;
pub mod prefs;
pub mod icons;
pub mod wallpapers;
pub mod apps;
pub mod widgets;
pub mod window_manager;
pub mod bar;
pub mod dock;
pub mod popup;
pub mod launcher;
pub mod overview;
pub mod quick_settings;
pub mod calendar;
pub mod notifications;
pub mod screen;
pub mod terminal;
pub mod menu;
pub mod notepad;
pub mod clipboard;
pub mod fileops;
pub mod file_view;
pub mod previews;
pub mod file_dialog;
pub mod file_manager;
pub mod settings;
pub mod form;
pub mod login;
