//! wayland — shows the windows of graphical Linux programs.
//!
//! Programs connect to `/tmp/wayland-0` and share pictures of their windows.
//! Each becomes a window of the desktop, which draws the frame, moves it about
//! and sends back keys and the mouse. Menus are drawn inside their window.
//! See docs/wayland.md.
#![no_std]
#![no_main]

extern crate alloc;

mod client;
mod keymap;
mod paint;
mod place;
mod surface;
mod sys;
mod wire;

use alloc::vec::Vec;
use client::Client;
use oxide_rt as rt;
use sys::{Fd, IN, OUT, Poll};

const SOCKET: &str = "/tmp/wayland-0";
const MAX_CLIENTS: usize = 32;
/// The desktop's clipboard holds no more.
const CLIPBOARD: usize = 64 * 1024;
/// Between two pictures of a program, in ms.
const FRAME: u32 = 16;

/// What all programs have in common.
pub struct Shared {
    serial: u32,
    /// Counted up when one of our windows has an event.
    pub events: Fd,
    pub keymap: Fd,
    pub keymap_len: u32,
    pub screen: (u32, u32),
    /// The screen's pixels for each unit of `screen`, across and down.
    pub scale: i32,
    /// The program (and its object) that copied last.
    source: Option<(u32, u32)>,
    replaced: Vec<(u32, u32)>,
    /// Text on its way from a program to the clipboard, and the reverse.
    fetching: Option<(Fd, Vec<u8>)>,
    pasting: Vec<(Fd, Vec<u8>)>,
}

impl Shared {
    pub fn serial(&mut self) -> u32 {
        self.serial = self.serial.wrapping_add(1).max(1);
        self.serial
    }

    pub fn new_source(&mut self, client: u32, source: u32) {
        let new = (client, source);
        if let Some(old) = self.source.replace(new).filter(|&o| o != new) { self.replaced.push(old); }
    }

    pub fn source_gone(&mut self, client: u32, source: u32) {
        if self.source == Some((client, source)) { self.source = None; }
    }

    pub fn fetch_from(&mut self, fd: Fd) { self.fetching = Some((fd, Vec::new())); }

    pub fn paste_into(&mut self, fd: Fd) {
        let mut text = alloc::vec![0; CLIPBOARD];
        let len = rt::clipboard_get(&mut text);
        text.truncate(len);
        fd.set_nonblock();
        self.pasting.push((fd, text));
    }

    /// True when the clipboard has new text.
    fn move_text(&mut self) -> bool {
        self.pasting.retain_mut(|(fd, text)| {
            let n = fd.write(text);
            if n > 0 { text.drain(..n as usize); }
            (n > 0 || n == sys::EAGAIN) && !text.is_empty()
        });
        let Some((fd, text)) = &mut self.fetching else { return false };
        let mut buf = [0u8; 4096];
        loop {
            let n = fd.read(&mut buf);
            if n == sys::EAGAIN { return false; }
            if n > 0 && text.len() < CLIPBOARD { text.extend_from_slice(&buf[..n as usize]); continue; }
            break;
        }
        text.truncate(CLIPBOARD);
        let new = !text.is_empty() && rt::clipboard_set(text);
        self.fetching = None;
        new
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn oxide_main() {
    let keymap = keymap::text() + "\0";
    let (Some(listener), Some(events), Some(keys)) = (sys::listen(SOCKET), sys::event_fd(), sys::memory_file(keymap.as_bytes())) else {
        rt::println!("wayland: cannot start: is there a desktop and a writable /tmp?");
        rt::exit(1);
    };
    let mut shared = Shared {
        serial: 0, events, keymap: keys, keymap_len: keymap.len() as u32, screen: rt::gui_screen(), scale: rt::gui_scale() as i32,
        source: None, replaced: Vec::new(), fetching: None, pasting: Vec::new(),
    };
    let sh = &mut shared;
    let mut clients: Vec<Client> = Vec::new();
    let mut next_uid = 1;
    let mut last_frame = 0;
    let mut fds: Vec<Poll> = Vec::new();

    loop {
        fds.clear();
        let watch = |fd: &Fd, events| Poll { fd: fd.0, events, ready: 0 };
        fds.push(watch(&listener, if clients.len() < MAX_CLIENTS { IN } else { 0 }));
        fds.push(watch(&sh.events, IN));
        for c in &clients { fds.push(watch(&c.socket, if c.wants_to_send() { IN | OUT } else { IN })); }
        fds.extend(sh.fetching.iter().map(|f| watch(&f.0, IN)));
        fds.extend(sh.pasting.iter().map(|p| watch(&p.0, OUT)));
        let since = sys::now_ms().wrapping_sub(last_frame);
        let timeout = if clients.iter().any(|c| c.wants_frames()) { FRAME.saturating_sub(since) as i32 } else { -1 };
        sys::poll(&mut fds, timeout);

        for (i, c) in clients.iter_mut().enumerate() {
            if fds[i + 2].ready & !OUT != 0 && !c.receive(sh) { c.over = true; c.hang_up(); }
        }
        if fds[1].ready != 0 {
            sh.events.read(&mut [0; 8]);
            for c in clients.iter_mut() {
                for (root, window) in c.windows() {
                    while let Some(event) = rt::gui_poll_event(rt::GuiWindow { id: window, width: 0, height: 0 }) { c.input(sh, root, event); }
                }
            }
        }
        if fds[0].ready != 0 && let Some(socket) = sys::accept(&listener) {
            clients.push(Client::new(next_uid, socket));
            next_uid += 1;
        }
        if sh.move_text() { for c in clients.iter_mut() { c.renew_clipboard(); } }
        for (client, source) in core::mem::take(&mut sh.replaced) {
            if let Some(c) = clients.iter_mut().find(|c| c.uid == client) { c.cancel_source(source); }
        }

        let now = sys::now_ms();
        let frame = now.wrapping_sub(last_frame) >= FRAME;
        if frame { last_frame = now; }
        clients.retain_mut(|c| {
            c.draw(sh.scale);
            if frame { c.next_frame(now); }
            let connected = c.flush() && !c.over;
            if !connected {
                c.hang_up();
                if sh.source.is_some_and(|s| s.0 == c.uid) { sh.source = None; }
            }
            connected
        });
    }
}
