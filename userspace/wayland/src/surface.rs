//! Surfaces: a picture, and the roles that put it on the screen.

use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::Cell;

use crate::paint::Rect;
use crate::place::Positioner;
use crate::sys::{Fd, Pixels};

/// Memory a program shares with us.
pub struct Pool { pub fd: Fd, pub size: Cell<i32> }

/// A picture in a pool.
#[derive(Clone)]
pub struct Buffer {
    pub pool: Rc<Pool>,
    pub offset: i32,
    pub w: i32,
    pub h: i32,
    pub stride: i32,
    pub opaque: bool,
    /// Tells buffers apart that had the same id one after the other.
    pub serial: u32,
}

impl Buffer {
    /// Copy the part inside `area` to the same place in `to`.
    pub fn copy(&self, to: &mut Pixels, area: Rect) {
        let area = area.intersect(Rect::new(0, 0, self.w.min(to.w), self.h.min(to.h)));
        if area.is_empty() { return; }
        let width = to.w as usize;
        let at = |y: i32| self.offset as u64 + y as u64 * self.stride as u64 + area.x as u64 * 4;
        let pixels = to.get_mut();
        if area.w as usize == width && self.stride == area.w * 4 {
            let from = area.y as usize * width;
            self.pool.fd.read_pixels(at(area.y), &mut pixels[from..from + area.h as usize * width]);
            return;
        }
        for y in area.y..area.bottom() {
            let from = y as usize * width + area.x as usize;
            self.pool.fd.read_pixels(at(y), &mut pixels[from..from + area.w as usize]);
        }
    }
}

/// Added (true) and taken away again, in this order.
pub type Region = Vec<(bool, Rect)>;

/// Changes that take effect together. Each is `None` if nothing was said about it.
#[derive(Default)]
pub struct Changes {
    /// The new picture and the id of its buffer, or none.
    pub buffer: Option<Option<(u32, Buffer)>>,
    /// The same, copied: what waits for a parent must not keep the buffer.
    pub picture: Option<Option<Pixels>>,
    /// In the surface's coordinates, and in the buffer's.
    pub damage: Rect,
    pub buffer_damage: Rect,
    pub frames: Vec<u32>,
    pub scale: Option<i32>,
    pub source: Option<Option<[i32; 4]>>,
    pub target: Option<Option<(i32, i32)>>,
    /// Where the surface takes input; `None` inside: everywhere.
    pub input: Option<Option<Region>>,
    pub geometry: Option<Rect>,
}

impl Changes {
    /// Add what was said later.
    pub fn merge(&mut self, o: Changes) {
        if o.buffer.is_some() { self.buffer = o.buffer; }
        if o.picture.is_some() { self.picture = o.picture; }
        self.damage = self.damage.union(o.damage);
        self.buffer_damage = self.buffer_damage.union(o.buffer_damage);
        self.frames.extend(o.frames);
        self.scale = o.scale.or(self.scale);
        self.source = o.source.or(self.source);
        self.target = o.target.or(self.target);
        if o.input.is_some() { self.input = o.input; }
        self.geometry = o.geometry.or(self.geometry);
    }
}

pub struct Toplevel {
    pub id: u32,
    /// The desktop's window, once there is a picture to show.
    pub window: Option<i32>,
    pub title: String,
    /// The name of the program, as its .desktop file has it.
    pub app: String,
    /// The window whose dialog this is, as a toplevel's number, or 0.
    pub above: u32,
    /// Size of that window's content.
    pub size: (i32, i32),
    /// As in the kernel's `gui_proc::STATE_*`.
    pub state: u8,
    /// The user is changing the size right now.
    pub resizing: bool,
    pub active: bool,
    /// The size the program was last asked to have.
    pub asked: (i32, i32),
    /// The question it has not answered yet, and whether it promised to.
    pub waiting: Option<(u32, bool)>,
    /// Ask again even if the size is right.
    pub ask: bool,
    /// When the program was last asked to close, until it shows it is alive.
    pub closing: Option<u32>,
    pub decoration: Option<u32>,
    pub canvas: Option<Pixels>,
    /// What to draw again, in the window's coordinates.
    pub dirty: Rect,
}

pub struct Popup {
    pub id: u32,
    pub parent: u32,
    pub place: Rect,
    /// Gets the keyboard, and closes when the user turns to something else.
    pub grab: bool,
}

pub enum Shell { None, Toplevel(Toplevel), Popup(Popup) }

/// xdg_surface: a surface that is a window or a menu.
pub struct Xdg {
    pub id: u32,
    pub shell: Shell,
    /// What of the surface counts as the window, without its shadow.
    pub geometry: Option<Rect>,
    pub configured: bool,
    pub acknowledged: bool,
}

pub struct Sub {
    pub id: u32,
    pub parent: u32,
    pub at: (i32, i32),
    pub next: Option<(i32, i32)>,
    pub sync: bool,
}

pub enum Role { None, Cursor, Sub(Sub), Xdg(Xdg) }

pub struct Surface {
    pub role: Role,
    pub pending: Changes,
    /// Committed, but waiting for the parent's commit.
    pub cached: Changes,
    pub picture: Option<Pixels>,
    pub scale: i32,
    pub source: Option<[i32; 4]>,
    pub target: Option<(i32, i32)>,
    pub input: Option<Region>,
    pub frames: Vec<u32>,
    /// Subsurfaces from bottom to top; 0 is the surface itself.
    pub stack: Vec<u32>,
    pub viewport: bool,
}

impl Surface {
    pub fn new() -> Self {
        Self {
            role: Role::None, pending: Changes::default(), cached: Changes::default(), picture: None, scale: 1,
            source: None, target: None, input: None, frames: Vec::new(), stack: alloc::vec![0], viewport: false,
        }
    }

    pub fn size(&self) -> (i32, i32) {
        let Some(p) = &self.picture else { return (0, 0) };
        self.target.or(self.source.map(|s| (s[2] / 256, s[3] / 256))).unwrap_or((p.w / self.scale, p.h / self.scale))
    }

    /// The picture as it is, without a part cut out or another size.
    pub fn is_plain(&self) -> bool {
        self.source.is_none() && self.picture.as_ref().is_some_and(|p| self.target.is_none_or(|(w, h)| (p.w, p.h) == (w * self.scale, h * self.scale)))
    }

    /// The part to show, in 1/256 of the picture's pixels. Programs say it in units of `scale`.
    pub fn part(&self) -> Option<[i32; 4]> { self.source.map(|s| s.map(|v| v.saturating_mul(self.scale))) }

    pub fn takes_input(&self, x: i32, y: i32) -> bool {
        let (w, h) = self.size();
        if !Rect::new(0, 0, w, h).contains(x, y) { return false; }
        let Some(region) = &self.input else { return true };
        region.iter().rev().find(|(_, r)| r.contains(x, y)).is_some_and(|(add, _)| *add)
    }

    pub fn geometry(&self) -> Rect {
        let (w, h) = self.size();
        let own = match &self.role { Role::Xdg(x) => x.geometry, _ => None };
        // The protocol cuts it down to the surface.
        own.map(|g| g.intersect(Rect::new(0, 0, w, h))).filter(|g| !g.is_empty()).unwrap_or(Rect::new(0, 0, w, h))
    }

    pub fn toplevel(&mut self) -> Option<&mut Toplevel> {
        match &mut self.role { Role::Xdg(Xdg { shell: Shell::Toplevel(t), .. }) => Some(t), _ => None }
    }

    pub fn popup(&mut self) -> Option<&mut Popup> {
        match &mut self.role { Role::Xdg(Xdg { shell: Shell::Popup(p), .. }) => Some(p), _ => None }
    }
}

pub enum Object {
    Display, Registry, Callback, Compositor, Subcompositor, Shm, Seat, Pointer, Keyboard, Touch, Output,
    WmBase, DecorationManager, KdeDecorationManager, KdeDecoration, Viewporter, DataManager, DataDevice, DataOffer,
    Pool(Rc<Pool>),
    Buffer(Buffer),
    Region(Region),
    Positioner(Positioner),
    DataSource(Vec<String>),
    /// These name their surface.
    Surface,
    Subsurface(u32),
    XdgSurface(u32),
    Toplevel(u32),
    Popup(u32),
    Decoration(u32),
    Viewport(u32),
}
