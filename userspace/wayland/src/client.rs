//! One connected program: its objects, and what it asks for.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::Cell;

use oxide_rt::{self as rt, GuiControl};

use crate::Shared;
use crate::paint::Rect;
use crate::surface::*;
use crate::sys::{self, Fd, Pixels};
use crate::wire::{self, Args, Event, Malformed};

/// What programs find when they connect: interface and version.
const GLOBALS: &[(&str, u32)] = &[
    ("wl_compositor", 5), ("wl_subcompositor", 1), ("wl_shm", 1), ("wl_seat", 7), ("wl_output", 4),
    ("xdg_wm_base", 5), ("wl_data_device_manager", 3), ("zxdg_decoration_manager_v1", 1),
    ("org_kde_kwin_server_decoration_manager", 1), ("wp_viewporter", 1),
];

/// Ids from here on are ours to give.
const SERVER_IDS: u32 = 0xFF00_0000;
const MAX_OBJECTS: usize = 20_000;
/// Unsent bytes at which a program that doesn't read is given up.
const MAX_UNSENT: usize = 1 << 20;
const MAX_SIDE: i32 = 16_384;
/// Surfaces on surfaces
const MAX_DEPTH: u32 = 64;

/// The program broke the rules: tell it which object and why, and hang up.
pub struct Fault { object: u32, code: u32, text: &'static str }

type Done = Result<(), Fault>;

fn fault(object: u32, code: u32, text: &'static str) -> Fault { Fault { object, code, text } }
fn no_memory() -> Fault { fault(1, 2, "out of memory") }

impl From<Malformed> for Fault {
    fn from(_: Malformed) -> Self { fault(1, 1, "malformed message") }
}

pub struct Client {
    pub uid: u32,
    pub socket: Fd,
    received: Vec<u8>,
    received_fds: VecDeque<Fd>,
    unsent: Vec<u8>,
    unsent_fds: Vec<Fd>,
    /// With the version the program chose.
    objects: BTreeMap<u32, (Object, u32)>,
    pub surfaces: BTreeMap<u32, Surface>,
    /// Hang up once everything is sent.
    pub over: bool,
    next_id: u32,
    /// The surface that has the keyboard, and the keys that are down on it.
    keyboard: Option<u32>,
    keys: Vec<u8>,
    modifiers: u8,
    /// The surface under the pointer, and where in its window that is.
    pointer: Option<u32>,
    pointer_window: Option<u32>,
    pointer_at: (i32, i32),
    buttons: u8,
}

const TITLE_BAR: i32 = 34;

/// The size of the picture in a window that fills the screen, below the bar of the desktop.
fn room(sh: &Shared) -> (i32, i32) { (sh.screen.0 as i32, sh.screen.1 as i32 - 32 - TITLE_BAR) }

impl Client {
    pub fn new(uid: u32, socket: Fd) -> Self {
        Self {
            uid, socket, received: Vec::new(), received_fds: VecDeque::new(), unsent: Vec::new(), unsent_fds: Vec::new(),
            objects: BTreeMap::from([(1, (Object::Display, 1))]), surfaces: BTreeMap::new(), over: false,
            next_id: SERVER_IDS, keyboard: None, keys: Vec::new(), modifiers: 0,
            pointer: None, pointer_window: None, pointer_at: (0, 0), buttons: 0,
        }
    }

    // ── Messages ────────────────────────────────────────────────────────────

    fn event(&mut self, object: u32, opcode: u16) -> Event<'_> { Event::new(&mut self.unsent, object, opcode) }

    /// Send what can be sent. False if the program is gone or stopped reading.
    pub fn flush(&mut self) -> bool {
        while !self.unsent.is_empty() {
            // All descriptors must be there by the time their message is.
            let some = self.unsent_fds.len().min(sys::MAX_FDS);
            let data = if some < self.unsent_fds.len() { &self.unsent[..4] } else { &self.unsent[..] };
            let n = sys::send(&self.socket, data, &self.unsent_fds[..some]);
            if n == sys::EAGAIN { return self.unsent.len() < MAX_UNSENT; }
            if n <= 0 { return false; }
            self.unsent.drain(..n as usize);
            self.unsent_fds.drain(..some);
        }
        true
    }

    pub fn wants_to_send(&self) -> bool { !self.unsent.is_empty() }

    /// Read and carry out requests. False if the program hung up.
    pub fn receive(&mut self, sh: &mut Shared) -> bool {
        let mut buf = [0u8; 16 * 1024];
        // Not for ever, or a busy program would keep the others waiting.
        for _ in 0..8 {
            let n = sys::receive(&self.socket, &mut buf, &mut self.received_fds);
            if n == sys::EAGAIN { break; }
            if n <= 0 { return false; }
            self.received.extend_from_slice(&buf[..n as usize]);
            let mut used = 0;
            while !self.over {
                let message = match wire::header(&self.received[used..]) {
                    Ok(Some((object, opcode, len))) => {
                        let body = self.received[used + 8..used + len].to_vec();
                        used += len;
                        self.request(sh, object, opcode, Args(&body))
                    }
                    Ok(None) => break,
                    Err(m) => Err(m.into()),
                };
                if let Err(f) = message {
                    rt::println!("wayland: a program was disconnected: {} (object {}, error {})", f.text, f.object, f.code);
                    self.event(1, 0).uint(f.object).uint(f.code).string(f.text);
                    self.over = true;
                }
            }
            self.received.drain(..used);
            if self.over { break; }
        }
        true
    }

    // ── Objects ─────────────────────────────────────────────────────────────

    fn add(&mut self, id: u32, object: Object, version: u32) -> Done {
        if id == 0 || id >= SERVER_IDS || self.objects.contains_key(&id) { return Err(fault(1, 0, "this id cannot be used")); }
        if self.objects.len() >= MAX_OBJECTS { return Err(no_memory()); }
        self.objects.insert(id, (object, version));
        Ok(())
    }

    fn remove(&mut self, id: u32) {
        if self.objects.remove(&id).is_some() && id < SERVER_IDS { self.event(1, 1).uint(id); }
    }

    /// An id of our own, for an object the program didn't ask for.
    fn give(&mut self, object: Object, version: u32) -> u32 {
        while self.objects.contains_key(&self.next_id) { self.next_id = self.next_id.checked_add(1).unwrap_or(SERVER_IDS); }
        self.objects.insert(self.next_id, (object, version));
        self.next_id
    }

    fn all(&self, which: fn(&Object) -> bool) -> Vec<(u32, u32)> {
        self.objects.iter().filter(|(_, (o, _))| which(o)).map(|(&id, &(_, v))| (id, v)).collect()
    }

    fn surface_arg(&self, args: &mut Args) -> Result<u32, Fault> {
        let id = args.uint()?;
        if self.surfaces.contains_key(&id) { Ok(id) } else { Err(fault(1, 0, "not a surface")) }
    }

    fn fd_arg(&mut self) -> Result<Fd, Fault> { self.received_fds.pop_front().ok_or(fault(1, 1, "a descriptor is missing")) }

    fn surface(&mut self, id: u32) -> Option<&mut Surface> { self.surfaces.get_mut(&id) }

    // ── Requests ────────────────────────────────────────────────────────────

    fn request(&mut self, sh: &mut Shared, id: u32, opcode: u16, mut a: Args) -> Done {
        let Some((object, version)) = self.objects.get_mut(&id) else { return Err(fault(1, 0, "no such object")) };
        let version = *version;
        let unknown = Err(fault(1, 1, "no such request"));
        match object {
            Object::Display => match opcode {
                0 => {
                    let new = a.uint()?;
                    self.add(new, Object::Callback, 1)?;
                    self.event(new, 0).uint(sh.serial());
                    self.remove(new);
                }
                1 => {
                    let new = a.uint()?;
                    self.add(new, Object::Registry, 1)?;
                    for (i, (name, version)) in GLOBALS.iter().enumerate() {
                        self.event(new, 0).uint(i as u32 + 1).string(name).uint(*version);
                    }
                }
                _ => return unknown,
            },
            Object::Registry => {
                if opcode != 0 { return unknown; }
                let (name, interface, version, new) = (a.uint()?, a.string()?, a.uint()?, a.uint()?);
                self.bind(sh, id, name, interface, version, new)?;
            }
            Object::Compositor => match opcode {
                0 => {
                    let new = a.uint()?;
                    self.add(new, Object::Surface, version)?;
                    self.surfaces.insert(new, Surface::new());
                }
                1 => self.add(a.uint()?, Object::Region(Vec::new()), version)?,
                _ => return unknown,
            },
            Object::Region(region) => match opcode {
                0 => self.remove(id),
                1 | 2 => {
                    if region.len() >= 4096 { return Err(no_memory()); }
                    region.push((opcode == 1, rect(&mut a)?));
                }
                _ => return unknown,
            },
            Object::Shm => match opcode {
                0 => {
                    let new = a.uint()?;
                    let fd = self.fd_arg()?;
                    let size = a.int()?;
                    if size <= 0 { return Err(fault(id, 1, "a pool needs a size")); }
                    self.add(new, Object::Pool(Rc::new(Pool { fd, size: Cell::new(size) })), version)?;
                }
                _ => return unknown,
            },
            Object::Pool(pool) => match opcode {
                0 => {
                    let pool = pool.clone();
                    let new = a.uint()?;
                    let [offset, w, h, stride] = [a.int()?, a.int()?, a.int()?, a.int()?];
                    let format = a.uint()?;
                    if format > 1 { return Err(fault(id, 0, "unknown pixel format")); }
                    let fits = offset >= 0 && w > 0 && h > 0 && w <= MAX_SIDE && h <= MAX_SIDE && stride >= w * 4
                        && offset as i64 + stride as i64 * h as i64 <= pool.size.get() as i64;
                    if !fits { return Err(fault(id, 1, "the buffer does not fit into the pool")); }
                    let serial = sh.serial();
                    self.add(new, Object::Buffer(Buffer { pool, offset, w, h, stride, opaque: format == 1, serial }), version)?;
                }
                1 => self.remove(id),
                2 => {
                    let size = a.int()?;
                    if size < pool.size.get() { return Err(fault(id, 1, "a pool can only grow")); }
                    pool.size.set(size);
                }
                _ => return unknown,
            },
            Object::Surface => return self.surface_request(sh, id, version, opcode, a),
            Object::Subcompositor => match opcode {
                0 => self.remove(id),
                1 => {
                    let new = a.uint()?;
                    let (surface, parent) = (self.surface_arg(&mut a)?, self.surface_arg(&mut a)?);
                    if !matches!(self.surfaces[&surface].role, Role::None) { return Err(fault(id, 0, "the surface has a role already")); }
                    // Neither itself nor below itself
                    let mut above = Some(parent);
                    for depth in 0.. {
                        let Some(s) = above else { break };
                        if s == surface || depth == MAX_DEPTH { return Err(fault(id, 0, "surfaces go round in a circle or too deep")); }
                        above = self.parent(s);
                    }
                    self.add(new, Object::Subsurface(surface), version)?;
                    self.surfaces.get_mut(&surface).unwrap().role = Role::Sub(Sub { id: new, parent, at: (0, 0), next: None, sync: true });
                    self.surfaces.get_mut(&parent).unwrap().stack.push(surface);
                }
                _ => return unknown,
            },
            Object::Subsurface(surface) => {
                let surface = *surface;
                return self.subsurface_request(id, surface, opcode, a);
            }
            Object::Seat => match opcode {
                0 => self.add(a.uint()?, Object::Pointer, version)?,
                1 => {
                    let new = a.uint()?;
                    self.add(new, Object::Keyboard, version)?;
                    let Some(fd) = sh.keymap.duplicate() else { return Err(no_memory()) };
                    self.unsent_fds.push(fd);
                    self.event(new, 0).uint(1).uint(sh.keymap_len);
                    if version >= 4 { self.event(new, 5).int(25).int(500); }
                    // It may have come after the window got the keyboard.
                    if let Some(surface) = self.keyboard {
                        self.event(new, 1).uint(sh.serial()).uint(surface).array(&[]);
                        self.tell_modifiers(sh, new);
                    }
                }
                2 => self.add(a.uint()?, Object::Touch, version)?,
                3 => self.remove(id),
                _ => return unknown,
            },
            Object::Pointer => match opcode {
                0 => {
                    let (_serial, surface) = (a.uint()?, a.uint()?);
                    // The desktop has one pointer shape; what the program would like is left out.
                    if surface != 0 {
                        let Some(s) = self.surfaces.get_mut(&surface) else { return Err(fault(1, 0, "not a surface")) };
                        if !matches!(s.role, Role::None | Role::Cursor) { return Err(fault(id, 0, "the surface has another role")); }
                        s.role = Role::Cursor;
                    }
                }
                1 => self.remove(id),
                _ => return unknown,
            },
            Object::Keyboard | Object::Touch | Object::Output => match opcode { 0 => self.remove(id), _ => return unknown },
            Object::WmBase => match opcode {
                0 => self.remove(id),
                1 => self.add(a.uint()?, Object::Positioner(Default::default()), version)?,
                2 => {
                    let new = a.uint()?;
                    let surface = self.surface_arg(&mut a)?;
                    let s = &self.surfaces[&surface];
                    if !matches!(s.role, Role::None) { return Err(fault(id, 0, "the surface has a role already")); }
                    if s.picture.is_some() { return Err(fault(id, 4, "the surface has a picture already")); }
                    self.add(new, Object::XdgSurface(surface), version)?;
                    self.surfaces.get_mut(&surface).unwrap().role =
                        Role::Xdg(Xdg { id: new, shell: Shell::None, geometry: None, configured: false, acknowledged: false });
                }
                3 => for s in self.surfaces.values_mut() { if let Some(t) = s.toplevel() { t.closing = None; } },
                _ => return unknown,
            },
            Object::Positioner(p) => match opcode {
                0 => self.remove(id),
                1 => {
                    p.size = (a.int()?, a.int()?);
                    if p.size.0 <= 0 || p.size.1 <= 0 || p.size.0 > MAX_SIDE || p.size.1 > MAX_SIDE { return Err(fault(id, 0, "bad size")); }
                }
                2 => {
                    p.anchor_rect = rect(&mut a)?;
                    let r = p.anchor_rect;
                    if [r.x, r.y, r.w, r.h].iter().any(|v| v.unsigned_abs() > 1 << 24) || r.w < 0 || r.h < 0 { return Err(fault(id, 0, "bad rectangle")); }
                }
                3 => p.anchor = a.uint()?,
                4 => p.gravity = a.uint()?,
                5 => p.adjust = a.uint()?,
                6 => p.offset = (a.int()?.clamp(-(1 << 24), 1 << 24), a.int()?.clamp(-(1 << 24), 1 << 24)),
                7..=9 => {}
                _ => return unknown,
            },
            Object::XdgSurface(surface) => {
                let surface = *surface;
                return self.xdg_request(id, surface, version, opcode, a);
            }
            Object::Toplevel(surface) => {
                let surface = *surface;
                return self.toplevel_request(sh, id, surface, opcode, a);
            }
            Object::Popup(surface) => {
                let surface = *surface;
                match opcode {
                    0 => { self.drop_shell(sh, surface); self.remove(id); }
                    1 => {
                        if let Some(p) = self.surface(surface).and_then(|s| s.popup()) { p.grab = true; }
                        self.update_keyboard(sh);
                    }
                    2 => {
                        let (positioner, token) = (a.uint()?, a.uint()?);
                        self.place_popup(surface, positioner)?;
                        self.event(id, 2).uint(token);
                        self.configure_popup(sh, surface);
                        self.redraw(surface);
                    }
                    _ => return unknown,
                }
            }
            Object::DecorationManager => match opcode {
                0 => self.remove(id),
                1 => {
                    let (new, toplevel) = (a.uint()?, a.uint()?);
                    let Some((Object::Toplevel(surface), _)) = self.objects.get(&toplevel) else { return Err(fault(1, 0, "not a toplevel")) };
                    let surface = *surface;
                    self.add(new, Object::Decoration(surface), version)?;
                    if let Some(t) = self.surface(surface).and_then(|s| s.toplevel()) { t.decoration = Some(new); }
                    self.decorate(sh, surface);
                }
                _ => return unknown,
            },
            Object::Decoration(surface) => {
                let surface = *surface;
                match opcode {
                    0 => {
                        if let Some(t) = self.surface(surface).and_then(|s| s.toplevel()) { t.decoration = None; }
                        self.remove(id);
                    }
                    // Whatever it wants, the desktop draws the title bar.
                    1 | 2 => self.decorate(sh, surface),
                    _ => return unknown,
                }
            }
            Object::KdeDecorationManager => match opcode {
                0 => {
                    let new = a.uint()?;
                    self.add(new, Object::KdeDecoration, version)?;
                    self.event(new, 0).uint(2);
                }
                _ => return unknown,
            },
            Object::KdeDecoration => match opcode {
                0 => self.remove(id),
                1 => { self.event(id, 0).uint(2); }
                _ => return unknown,
            },
            Object::Viewporter => match opcode {
                0 => self.remove(id),
                1 => {
                    let new = a.uint()?;
                    let surface = self.surface_arg(&mut a)?;
                    if self.surfaces[&surface].viewport { return Err(fault(id, 0, "the surface has a viewport already")); }
                    self.add(new, Object::Viewport(surface), version)?;
                    self.surfaces.get_mut(&surface).unwrap().viewport = true;
                }
                _ => return unknown,
            },
            Object::Viewport(surface) => {
                let surface = *surface;
                let changes = self.surfaces.get_mut(&surface).map(|s| &mut s.pending);
                match (opcode, changes) {
                    (0, changes) => {
                        if let Some(c) = changes { (c.source, c.target) = (Some(None), Some(None)); }
                        if let Some(s) = self.surface(surface) { s.viewport = false; }
                        self.remove(id);
                    }
                    (1 | 2, None) => return Err(fault(id, 3, "the surface is gone")),
                    (1, Some(c)) => {
                        let part = [a.int()?, a.int()?, a.int()?, a.int()?];
                        let unset = part == [-256; 4];
                        if !unset && (part[0] < 0 || part[1] < 0 || part[2] <= 0 || part[3] <= 0) { return Err(fault(id, 0, "bad source")); }
                        c.source = Some((!unset).then_some(part));
                    }
                    (2, Some(c)) => {
                        let size = (a.int()?, a.int()?);
                        let unset = size == (-1, -1);
                        if !unset && (size.0 <= 0 || size.1 <= 0 || size.0 > MAX_SIDE || size.1 > MAX_SIDE) { return Err(fault(id, 0, "bad size")); }
                        c.target = Some((!unset).then_some(size));
                    }
                    _ => return unknown,
                }
            }
            Object::DataManager => match opcode {
                0 => self.add(a.uint()?, Object::DataSource(Vec::new()), version)?,
                1 => {
                    let new = a.uint()?;
                    self.add(new, Object::DataDevice, version)?;
                    if self.keyboard.is_some() { self.offer_clipboard(new, version); }
                }
                _ => return unknown,
            },
            Object::DataSource(kinds) => match opcode {
                0 => {
                    let kind = a.string()?.unwrap_or_default();
                    if kinds.len() < 256 { kinds.push(kind); }
                }
                1 => { sh.source_gone(self.uid, id); self.remove(id); }
                2 => {}
                _ => return unknown,
            },
            Object::DataDevice => match opcode {
                // Dragging between windows is not supported: it ends at once.
                0 => { let source = a.uint()?; if source != 0 { self.event(source, 2); } }
                1 => { let source = a.uint()?; self.copy_text(sh, source)?; }
                2 => self.remove(id),
                _ => return unknown,
            },
            Object::DataOffer => match opcode {
                1 => {
                    let kind = a.string()?.unwrap_or_default();
                    let fd = self.fd_arg()?;
                    if is_text(&kind) { sh.paste_into(fd); }
                }
                2 => self.remove(id),
                0 | 3 | 4 => {}
                _ => return unknown,
            },
            Object::Buffer(_) => match opcode { 0 => self.remove(id), _ => return unknown },
            Object::Callback => return unknown,
        }
        Ok(())
    }

    fn bind(&mut self, sh: &mut Shared, registry: u32, name: u32, interface: Option<String>, version: u32, new: u32) -> Done {
        let global = (name as usize).checked_sub(1).and_then(|i| GLOBALS.get(i));
        let Some(&(known, _)) = global.filter(|g| Some(g.0) == interface.as_deref() && (1..=g.1).contains(&version)) else {
            return Err(fault(registry, 0, "no such interface or version"));
        };
        let object = match known {
            "wl_compositor" => Object::Compositor,
            "wl_subcompositor" => Object::Subcompositor,
            "wl_shm" => Object::Shm,
            "wl_seat" => Object::Seat,
            "wl_output" => Object::Output,
            "xdg_wm_base" => Object::WmBase,
            "wl_data_device_manager" => Object::DataManager,
            "zxdg_decoration_manager_v1" => Object::DecorationManager,
            "wp_viewporter" => Object::Viewporter,
            _ => Object::KdeDecorationManager,
        };
        self.add(new, object, version)?;
        match known {
            "wl_shm" => { self.event(new, 0).uint(0); self.event(new, 0).uint(1); }
            "wl_seat" => {
                self.event(new, 0).uint(3); // pointer and keyboard
                if version >= 2 { self.event(new, 1).string("seat0"); }
            }
            "wl_output" => {
                let (w, h) = (sh.screen.0 as i32, sh.screen.1 as i32);
                // The size in mm is unknown; 96 dots to an inch is the usual guess.
                self.event(new, 0).int(0).int(0).int(w * 254 / 960).int(h * 254 / 960).int(0).string("OxideOS").string("screen").int(0);
                self.event(new, 1).uint(3).int(w * sh.scale).int(h * sh.scale).int(60_000);
                if version >= 2 { self.event(new, 3).int(sh.scale); }
                if version >= 4 { self.event(new, 4).string("screen-0"); }
                if version >= 2 { self.event(new, 2); }
            }
            "org_kde_kwin_server_decoration_manager" => { self.event(new, 0).uint(2); }
            _ => {}
        }
        Ok(())
    }

    fn surface_request(&mut self, sh: &mut Shared, id: u32, version: u32, opcode: u16, mut a: Args) -> Done {
        let Some(s) = self.surfaces.get_mut(&id) else { return Err(fault(1, 0, "no such surface")) };
        match opcode {
            0 => {
                // Programs should destroy its role first, but not all do.
                if matches!(&s.role, Role::Xdg(_)) { self.drop_shell(sh, id); }
                self.drop_surface(sh, id);
                self.remove(id);
            }
            1 => {
                let (buffer, x, y) = (a.uint()?, a.int()?, a.int()?);
                if version >= 5 && (x, y) != (0, 0) { return Err(fault(id, 3, "use the offset request")); }
                s.pending.buffer = Some(if buffer == 0 { None } else {
                    let Some((Object::Buffer(b), _)) = self.objects.get(&buffer) else { return Err(fault(1, 0, "not a buffer")) };
                    Some((buffer, b.clone()))
                });
            }
            2 => s.pending.damage = s.pending.damage.union(rect(&mut a)?.intersect(Rect::ALL)),
            3 => {
                let new = a.uint()?;
                s.pending.frames.push(new);
                self.add(new, Object::Callback, 1)?;
            }
            4 => { a.uint()?; } // Which part is opaque only helps to draw less.
            5 => {
                s.pending.input = Some(match a.uint()? {
                    0 => None,
                    r => match self.objects.get(&r) {
                        Some((Object::Region(r), _)) => Some(r.clone()),
                        _ => return Err(fault(1, 0, "not a region")),
                    },
                });
            }
            6 => return self.commit(sh, id),
            7 => { if a.int()? != 0 { return Err(fault(id, 1, "turned pictures are not supported")); } }
            8 => {
                let scale = a.int()?;
                if !(1..=16).contains(&scale) { return Err(fault(id, 0, "bad scale")); }
                s.pending.scale = Some(scale);
            }
            9 => s.pending.buffer_damage = s.pending.buffer_damage.union(rect(&mut a)?.intersect(Rect::ALL)),
            10 => {}
            _ => return Err(fault(1, 1, "no such request")),
        }
        Ok(())
    }

    fn subsurface_request(&mut self, id: u32, surface: u32, opcode: u16, mut a: Args) -> Done {
        if opcode == 0 {
            if matches!(self.surfaces.get(&surface), Some(Surface { role: Role::Sub(sub), .. }) if sub.id == id) {
                self.redraw(surface);
                self.detach(surface);
                self.surfaces.get_mut(&surface).unwrap().role = Role::None;
            }
            self.remove(id);
            return Ok(());
        }
        // The surface or its parent may be gone; then there is nothing to do.
        let Some(Surface { role: Role::Sub(sub), .. }) = self.surfaces.get_mut(&surface) else { return Ok(()) };
        if sub.id != id { return Ok(()); }
        match opcode {
            1 => sub.next = Some((a.int()?.clamp(-(1 << 24), 1 << 24), a.int()?.clamp(-(1 << 24), 1 << 24))),
            2 | 3 => {
                let (parent, other) = (sub.parent, a.uint()?);
                let Some(p) = self.surfaces.get_mut(&parent) else { return Ok(()) };
                let other = if other == parent { 0 } else { other };
                if other == surface || !p.stack.contains(&other) { return Err(fault(id, 0, "not a sibling")); }
                p.stack.retain(|&s| s != surface);
                let at = p.stack.iter().position(|&s| s == other).unwrap_or(0);
                p.stack.insert(at + (opcode == 2) as usize, surface);
                self.redraw(surface);
            }
            4 => sub.sync = true,
            5 => {
                sub.sync = false;
                if !self.is_synchronized(surface) {
                    let cached = core::mem::take(&mut self.surfaces.get_mut(&surface).unwrap().cached);
                    self.apply(surface, cached)?;
                }
            }
            _ => return Err(fault(1, 1, "no such request")),
        }
        Ok(())
    }

    fn xdg_request(&mut self, id: u32, surface: u32, version: u32, opcode: u16, mut a: Args) -> Done {
        let s = self.surfaces.get_mut(&surface).filter(|s| matches!(&s.role, Role::Xdg(x) if x.id == id));
        // Its surface may be gone already.
        let Some(s) = s else { if opcode == 0 { self.remove(id); } return Ok(()) };
        let Role::Xdg(xdg) = &mut s.role else { return Ok(()) };
        match opcode {
            0 => {
                if !matches!(xdg.shell, Shell::None) { return Err(fault(id, 6, "destroy its role first")); }
                s.role = Role::None;
                self.remove(id);
            }
            1 | 2 if !matches!(xdg.shell, Shell::None) => return Err(fault(id, 2, "it has a role already")),
            1 => {
                let new = a.uint()?;
                xdg.shell = Shell::Toplevel(Toplevel {
                    id: new, window: None, title: String::new(), app: String::new(), above: 0, size: (0, 0), state: 0, resizing: false, active: false,
                    asked: (0, 0), waiting: None, ask: false, closing: None, decoration: None, canvas: None, dirty: Rect::EMPTY,
                });
                self.add(new, Object::Toplevel(surface), version)?;
            }
            2 => {
                let (new, parent, positioner) = (a.uint()?, a.uint()?, a.uint()?);
                let Some((Object::XdgSurface(parent), _)) = self.objects.get(&parent) else { return Err(fault(id, 3, "a popup needs a parent")) };
                xdg.shell = Shell::Popup(Popup { id: new, parent: *parent, place: Rect::EMPTY, grab: false });
                self.add(new, Object::Popup(surface), version)?;
                self.place_popup(surface, positioner)?;
            }
            3 => {
                let g = rect(&mut a)?;
                if g.is_empty() { return Err(fault(id, 5, "bad size")); }
                s.pending.geometry = Some(g);
            }
            4 => {
                let serial = a.uint()?;
                xdg.acknowledged = true;
                if let Shell::Toplevel(t) = &mut xdg.shell && let Some((asked, answered)) = &mut t.waiting && serial == *asked { *answered = true; }
            }
            _ => return Err(fault(1, 1, "no such request")),
        }
        Ok(())
    }

    fn toplevel_request(&mut self, sh: &mut Shared, id: u32, surface: u32, opcode: u16, mut a: Args) -> Done {
        if opcode == 0 {
            self.drop_shell(sh, surface);
            self.remove(id);
            return Ok(());
        }
        let Some(t) = self.surfaces.get_mut(&surface).and_then(|s| s.toplevel()) else { return Ok(()) };
        match opcode {
            2 => {
                t.title = a.string()?.unwrap_or_default();
                if let Some(w) = t.window { rt::gui_control(w, GuiControl::Title(&t.title)); }
            }
            3 => {
                t.app = a.string()?.unwrap_or_default();
                if let Some(w) = t.window { rt::gui_control(w, GuiControl::App(&t.app)); }
                if t.title.is_empty() { t.title = t.app.clone(); }
            }
            // Moving and resizing is done at the frame the desktop draws.
            4..=8 => {}
            1 => { t.above = a.uint()?; self.keep_above(surface); }
            9 | 10 | 11 | 12 => {
                let state = (opcode == 9 || opcode == 11) as u8;
                t.ask = true; // It must get an answer even if nothing changes.
                match t.window {
                    Some(w) => { rt::gui_control(w, GuiControl::State(state)); }
                    None => t.state = state,
                }
                self.fit(sh, surface);
            }
            13 => if let Some(w) = t.window { rt::gui_control(w, GuiControl::State(2)); },
            _ => return Err(fault(1, 1, "no such request")),
        }
        Ok(())
    }

    // ── Surfaces ────────────────────────────────────────────────────────────

    fn parent(&self, surface: u32) -> Option<u32> {
        match &self.surfaces.get(&surface)?.role {
            Role::Sub(s) => Some(s.parent),
            Role::Xdg(Xdg { shell: Shell::Popup(p), .. }) => Some(p.parent),
            _ => None,
        }
    }

    fn is_synchronized(&self, surface: u32) -> bool {
        let mut at = Some(surface);
        while let Some(s) = at {
            match self.surfaces.get(&s).map(|s| &s.role) {
                Some(Role::Sub(sub)) if sub.sync => return true,
                Some(Role::Sub(sub)) => at = Some(sub.parent),
                _ => return false,
            }
        }
        false
    }

    /// The window a surface is part of, and its place in it.
    fn position(&self, surface: u32) -> Option<(u32, i32, i32)> {
        let (mut at, mut x, mut y) = (surface, 0i32, 0i32);
        for _ in 0..MAX_DEPTH {
            let s = self.surfaces.get(&at)?;
            let (dx, dy, next) = match &s.role {
                Role::Sub(sub) => (sub.at.0, sub.at.1, sub.parent),
                Role::Xdg(xdg) => {
                    let g = s.geometry();
                    match &xdg.shell {
                        Shell::Toplevel(_) => return Some((at, x.saturating_sub(g.x), y.saturating_sub(g.y))),
                        Shell::Popup(p) => {
                            let o = self.surfaces.get(&p.parent)?.geometry();
                            (o.x + p.place.x - g.x, o.y + p.place.y - g.y, p.parent)
                        }
                        Shell::None => return None,
                    }
                }
                _ => return None,
            };
            (x, y, at) = (x.saturating_add(dx), y.saturating_add(dy), next);
        }
        None
    }

    /// Everything to be drawn in a window, from bottom to top.
    fn layers(&self, root: u32) -> Vec<(u32, i32, i32)> {
        let mut out = Vec::new();
        self.stack(root, 0, &mut out);
        // Menus are above everything, later ones above earlier ones.
        let mut popups: Vec<(u32, u32)> = self.surfaces.iter()
            .filter(|(_, s)| matches!(&s.role, Role::Xdg(Xdg { shell: Shell::Popup(_), .. })) && s.picture.is_some())
            .filter_map(|(&id, _)| self.position(id).filter(|p| p.0 == root).map(|_| (self.depth(id), id)))
            .collect();
        popups.sort();
        for (_, id) in popups { self.stack(id, 0, &mut out); }
        out.into_iter().filter_map(|id| self.position(id).map(|(_, x, y)| (id, x, y))).collect()
    }

    fn depth(&self, mut surface: u32) -> u32 {
        for depth in 0..MAX_DEPTH { match self.parent(surface) { Some(p) => surface = p, None => return depth } }
        MAX_DEPTH
    }

    fn stack(&self, surface: u32, depth: u32, out: &mut Vec<u32>) {
        let Some(s) = self.surfaces.get(&surface) else { return };
        if s.picture.is_none() || depth > MAX_DEPTH { return; }
        for &part in &s.stack {
            if part == 0 { out.push(surface) } else { self.stack(part, depth + 1, out) }
        }
    }

    /// Draw the whole window that `surface` is part of again.
    fn redraw(&mut self, surface: u32) { self.damage(surface, Rect::ALL); }

    fn damage(&mut self, surface: u32, area: Rect) {
        if let Some((root, x, y)) = self.position(surface)
            && let Some(t) = self.surface(root).and_then(|s| s.toplevel()) {
            t.dirty = t.dirty.union(area.moved(x, y));
        }
    }

    fn commit(&mut self, sh: &mut Shared, id: u32) -> Done {
        let synchronized = self.is_synchronized(id);
        let s = self.surfaces.get_mut(&id).unwrap();
        let mut changes = core::mem::take(&mut s.pending);
        if synchronized {
            if let Some(buffer) = changes.buffer.take() {
                changes.picture = Some(match buffer {
                    None => None,
                    Some((buffer, b)) => {
                        let picture = copy(&b).ok_or_else(no_memory)?;
                        self.release(buffer, &b);
                        Some(picture)
                    }
                });
            }
            self.surfaces.get_mut(&id).unwrap().cached.merge(changes);
            return Ok(());
        }
        if let Role::Xdg(xdg) = &s.role {
            if matches!(xdg.shell, Shell::None) { return Err(fault(xdg.id, 1, "it has no role yet")); }
            if matches!(changes.buffer, Some(Some(_))) && !xdg.acknowledged { return Err(fault(xdg.id, 3, "wait for configure first")); }
        }
        let cached = core::mem::take(&mut s.cached);
        self.apply(id, cached)?;
        self.apply(id, changes)?;
        self.after_commit(sh, id);
        Ok(())
    }

    fn release(&mut self, id: u32, buffer: &Buffer) {
        if matches!(self.objects.get(&id), Some((Object::Buffer(b), _)) if b.serial == buffer.serial) { self.event(id, 0); }
    }

    fn apply(&mut self, id: u32, c: Changes) -> Done {
        let Some(s) = self.surfaces.get_mut(&id) else { return Ok(()) };
        let before = (s.size(), s.geometry());
        s.frames.extend(c.frames);
        if let Some(input) = c.input { s.input = input; }
        if let Some(scale) = c.scale { s.scale = scale; }
        let mut everything = c.source.is_some_and(|v| v != s.source) || c.target.is_some_and(|v| v != s.target);
        s.source = c.source.unwrap_or(s.source);
        s.target = c.target.unwrap_or(s.target);
        if let (Role::Xdg(x), Some(g)) = (&mut s.role, c.geometry) { x.geometry = Some(g); }
        if let Some(picture) = c.picture { s.picture = picture; everything = true; }
        match c.buffer {
            None => {}
            Some(None) => { everything |= s.picture.is_some(); s.picture = None; }
            Some(Some((buffer, b))) => {
                let same = s.picture.as_ref().is_some_and(|p| (p.w, p.h) == (b.w, b.h));
                if same && s.is_plain() {
                    // Only what changed; the rest is still here from last time.
                    let k = s.scale;
                    let d = c.damage.intersect(Rect::new(0, 0, b.w, b.h));
                    let changed = Rect::new(d.x * k, d.y * k, d.w * k, d.h * k).union(c.buffer_damage);
                    let p = s.picture.as_mut().unwrap();
                    p.opaque = b.opaque;
                    b.copy(p, changed);
                } else {
                    s.picture = None; // Not both at once in memory
                    s.picture = Some(copy(&b).ok_or_else(no_memory)?);
                    everything = true;
                }
                self.release(buffer, &b);
            }
        }
        let s = self.surfaces.get_mut(&id).unwrap();
        if let Some(p) = &s.picture && let Some([x, y, w, h]) = s.part()
            && (x as i64 + w as i64 > p.w as i64 * 256 || y as i64 + h as i64 > p.h as i64 * 256) {
            return Err(fault(id, 2, "the viewport's source is outside the buffer"));
        }
        everything |= before != (s.size(), s.geometry());
        // Subsurfaces move with their parent's commit, and may have waited for it.
        let children = if self.depth(id) < MAX_DEPTH { self.surfaces[&id].stack.clone() } else { Vec::new() };
        for child in children {
            let Some(c) = self.surfaces.get_mut(&child) else { continue };
            let Role::Sub(sub) = &mut c.role else { continue };
            if let Some(next) = sub.next.take() { everything |= next != sub.at; sub.at = next; }
            if sub.sync {
                let cached = core::mem::take(&mut c.cached);
                self.apply(child, cached)?;
            }
        }
        let k = self.surfaces[&id].scale;
        let b = c.buffer_damage;
        let scaled = if b.is_empty() { b } else { Rect::new(b.x / k - 1, b.y / k - 1, b.w / k + 3, b.h / k + 3) };
        self.damage(id, if everything { Rect::ALL } else { c.damage.union(scaled) });
        Ok(())
    }

    /// Give a window or menu what it needs after its surface changed.
    fn after_commit(&mut self, sh: &mut Shared, id: u32) {
        let s = self.surfaces.get_mut(&id).unwrap();
        let (shown, g) = (s.picture.is_some(), s.geometry());
        let Role::Xdg(xdg) = &mut s.role else { return };
        match &mut xdg.shell {
            Shell::None => {}
            Shell::Popup(_) => {
                if !xdg.configured && !shown { self.configure_popup(sh, id); }
                self.update_keyboard(sh);
            }
            Shell::Toplevel(t) => {
                if t.waiting.is_some_and(|(_, answered)| answered) { t.waiting = None; }
                match (shown, t.window) {
                    (false, None) => { if !xdg.configured { self.configure(sh, id); } }
                    (false, Some(w)) => {
                        // Hidden by the program: it starts from the beginning.
                        rt::gui_control(w, GuiControl::State(0));
                        rt::gui_destroy(rt::GuiWindow { id: w, width: 0, height: 0 });
                        (t.window, t.active, t.canvas) = (None, false, None);
                        (xdg.configured, xdg.acknowledged) = (false, false);
                        self.forget_focus(sh);
                    }
                    (true, None) => self.open_window(sh, id, g),
                    (true, Some(_)) => self.fit(sh, id),
                }
            }
        }
    }

    // ── Windows ─────────────────────────────────────────────────────────────

    fn open_window(&mut self, sh: &mut Shared, id: u32, g: Rect) {
        let t = self.surfaces.get_mut(&id).unwrap().toplevel().unwrap();
        // LibreOffice's window to save files is higher than some screens, and its buttons
        // are at the bottom. `fit` asks for what there is room for, and if the program
        // cannot do with that, makes the window as large as it wants after all.
        let room = room(sh);
        let (width, height) = (g.w.min(room.0), g.h.min(room.1));
        let Some(w) = rt::gui_create(&t.title, width as u32, (height + TITLE_BAR) as u32) else {
            // No room for another window: as if the user had closed it at once.
            let toplevel = t.id;
            rt::println!("wayland: there is no room for another window");
            self.event(toplevel, 1);
            return;
        };
        t.window = Some(w.id);
        t.size = (w.width as i32, w.height as i32);
        t.asked = if (width, height) == (g.w, g.h) { t.size } else { (g.w, g.h) };
        t.dirty = Rect::ALL;
        rt::gui_control(w.id, GuiControl::Events(sh.events.0));
        rt::gui_control(w.id, GuiControl::Fine);
        rt::gui_control(w.id, GuiControl::App(&t.app));
        if t.state == 1 { rt::gui_control(w.id, GuiControl::State(1)); }
        self.keep_above(id);
        for (output, _) in self.all(|o| matches!(o, Object::Output)) { self.event(id, 0).uint(output); }
        self.fit(sh, id);
    }

    /// Tell the desktop that a window is the dialog of another.
    fn keep_above(&mut self, surface: u32) {
        let Some(t) = self.surfaces.get_mut(&surface).and_then(|s| s.toplevel()) else { return };
        let (Some(window), above) = (t.window, t.above) else { return };
        let other = match self.objects.get(&above) { Some((Object::Toplevel(s), _)) => *s, _ => 0 };
        let other = self.surfaces.get_mut(&other).and_then(|s| s.toplevel()).and_then(|t| t.window);
        rt::gui_control(window, GuiControl::Above(other.unwrap_or(-1)));
    }

    /// Make the window and what the program draws the same size: the user
    /// decides, and if the program can't follow, the window does.
    fn fit(&mut self, sh: &mut Shared, id: u32) {
        let Some(s) = self.surfaces.get_mut(&id) else { return };
        let g = s.geometry();
        let Some(t) = s.toplevel() else { return };
        let Some(window) = t.window else { return };
        if t.waiting.is_some() { return; }
        if t.ask || (t.size != (g.w, g.h) && t.asked != t.size) { return self.configure(sh, id); }
        if t.size != (g.w, g.h) && !t.resizing && t.state == 0
            && rt::gui_control(window, GuiControl::Resize(g.w as u32, g.h as u32)) >= 0 {
            let mut now = (0, 0);
            if let Some(size) = rt::gui_size(window) { now = (size.0 as i32, size.1 as i32); }
            (t.size, t.asked, t.dirty) = (now, now, Rect::ALL);
        }
    }

    fn configure(&mut self, sh: &mut Shared, id: u32) {
        let Some(s) = self.surfaces.get_mut(&id) else { return };
        let Role::Xdg(xdg) = &mut s.role else { return };
        let Shell::Toplevel(t) = &mut xdg.shell else { return };
        let first = !xdg.configured;
        xdg.configured = true;
        let serial = sh.serial();
        (t.waiting, t.ask, t.asked) = (Some((serial, false)), false, t.size);
        let mut states = Vec::new();
        if t.state == 1 { states.push(1); }
        if t.resizing { states.push(3); }
        if t.active { states.push(4); }
        let (toplevel, surface, size, version) = (t.id, xdg.id, t.size, self.objects[&t.id].1);
        // Before the first picture (0, 0) lets the program choose.
        let room = room(sh);
        let size = if t.window.is_none() && t.state == 1 { room } else { size };
        if first {
            if version >= 4 { self.event(toplevel, 2).int(room.0).int(room.1); }
            if version >= 5 { self.event(toplevel, 3).array(&[2, 4]); } // maximize, minimize
        }
        self.event(toplevel, 0).int(size.0).int(size.1).array(&states);
        self.event(surface, 0).uint(serial);
    }

    fn decorate(&mut self, sh: &mut Shared, surface: u32) {
        let Some(s) = self.surface(surface) else { return };
        let configured = matches!(&s.role, Role::Xdg(x) if x.configured);
        let Some(t) = s.toplevel() else { return };
        t.ask = true;
        if let Some(d) = t.decoration { self.event(d, 0).uint(2); }
        if configured { self.fit(sh, surface); }
    }

    fn place_popup(&mut self, surface: u32, positioner: u32) -> Done {
        let Some((Object::Positioner(p), _)) = self.objects.get(&positioner) else { return Err(fault(1, 0, "not a positioner")) };
        let p = *p;
        if p.size == (0, 0) { return Err(fault(positioner, 0, "the positioner has no size")); }
        let parent = self.parent(surface).unwrap_or(0);
        // The window, as seen from the parent
        let room = self.position(parent).and_then(|(root, x, y)| {
            let origin = self.surfaces[&parent].geometry();
            let g = self.surfaces[&root].geometry();
            Some(Rect::new(-(x + origin.x), -(y + origin.y), g.w, g.h)).filter(|r| !r.is_empty())
        });
        let place = p.place(room.unwrap_or(Rect::ALL));
        if let Some(popup) = self.surface(surface).and_then(|s| s.popup()) { popup.place = place; }
        Ok(())
    }

    fn configure_popup(&mut self, sh: &mut Shared, surface: u32) {
        let Some(Surface { role: Role::Xdg(xdg), .. }) = self.surfaces.get_mut(&surface) else { return };
        xdg.configured = true;
        let Shell::Popup(p) = &xdg.shell else { return };
        let (popup, id, r) = (p.id, xdg.id, p.place);
        self.event(popup, 0).int(r.x).int(r.y).int(r.w).int(r.h);
        self.event(id, 0).uint(sh.serial());
    }

    /// Bring what changed to the screen, which has `k` pixels for each unit.
    pub fn draw(&mut self, k: i32) {
        let dirty: Vec<u32> = self.surfaces.iter_mut()
            .filter_map(|(&id, s)| s.toplevel().is_some_and(|t| t.window.is_some() && !t.dirty.is_empty()).then_some(id)).collect();
        for root in dirty {
            let layers = self.layers(root);
            let t = self.surfaces.get_mut(&root).unwrap().toplevel().unwrap();
            let window = t.window.unwrap();
            // From here on in the screen's pixels
            let all = Rect::new(0, 0, t.size.0, t.size.1);
            let area = core::mem::take(&mut t.dirty).intersect(all).times(k);
            let all = all.times(k);
            if area.is_empty() { continue; }
            // Kept from last time if it still has the right size
            let canvas = t.canvas.take().filter(|c| (c.w, c.h) == (all.w, all.h));
            // A single picture that covers the window can be shown as it is.
            let direct = match layers[..] {
                [(id, x, y)] => {
                    let s = &self.surfaces[&id];
                    let (x, y) = (x * k, y * k);
                    s.picture.as_ref().filter(|p| s.scale == k && s.is_plain() && Rect::new(x, y, p.w, p.h).intersect(area) == area).map(|p| (p, x, y))
                }
                _ => None,
            };
            if let Some((p, x, y)) = direct {
                let start = (area.y - y) as usize * p.w as usize + (area.x - x) as usize;
                show(window, &p.get()[start..], p.w, area);
                continue;
            }
            let Some(mut c) = canvas.or_else(|| Pixels::new(all.w, all.h)) else { continue };
            for y in area.y..area.bottom() {
                let row = y as usize * all.w as usize;
                c.get_mut()[row + area.x as usize..row + area.right() as usize].fill(0xFF00_0000);
            }
            for (id, x, y) in layers {
                let s = &self.surfaces[&id];
                let Some(p) = &s.picture else { continue };
                let (w, h) = s.size();
                let image = crate::paint::Image { pixels: p.get(), w: p.w, h: p.h, opaque: p.opaque };
                crate::paint::draw(c.get_mut(), all.w, area, image, Rect::new(x, y, w, h).times(k), s.part());
            }
            show(window, &c.get()[area.y as usize * all.w as usize + area.x as usize..], all.w, area);
            self.surfaces.get_mut(&root).unwrap().toplevel().unwrap().canvas = Some(c);
        }
    }

    pub fn wants_frames(&self) -> bool { self.surfaces.values().any(|s| !s.frames.is_empty()) }

    /// Tell the program it may draw the next pictures.
    pub fn next_frame(&mut self, now: u32) {
        let frames: Vec<u32> = self.surfaces.values_mut().flat_map(|s| core::mem::take(&mut s.frames)).collect();
        for f in frames { self.event(f, 0).uint(now); self.remove(f); }
    }

    // ── Endings ─────────────────────────────────────────────────────────────

    fn detach(&mut self, surface: u32) {
        if let Some(parent) = self.parent(surface) && let Some(p) = self.surface(parent) { p.stack.retain(|&s| s != surface); }
    }

    fn drop_shell(&mut self, sh: &mut Shared, surface: u32) {
        self.redraw(surface);
        let Some(Surface { role: Role::Xdg(xdg), picture, .. }) = self.surfaces.get_mut(&surface) else { return };
        if let Shell::Toplevel(Toplevel { window: Some(w), .. }) = xdg.shell {
            rt::gui_destroy(rt::GuiWindow { id: w, width: 0, height: 0 });
        }
        xdg.shell = Shell::None;
        (xdg.configured, xdg.acknowledged) = (false, false);
        *picture = None;
        self.forget_focus(sh);
    }

    fn drop_surface(&mut self, sh: &mut Shared, id: u32) {
        self.redraw(id);
        self.detach(id);
        if let Some(s) = self.surfaces.remove(&id) {
            for f in s.frames.into_iter().chain(s.pending.frames).chain(s.cached.frames) { self.remove(f); }
        }
        self.forget_focus(sh);
    }

    /// Something disappeared: whoever pointed to it must not any more.
    fn forget_focus(&mut self, sh: &mut Shared) {
        if self.pointer.is_some_and(|s| self.position(s).is_none()) { self.pointer = None; self.buttons = 0; }
        if self.pointer_window.is_some_and(|w| self.surface(w).and_then(|s| s.toplevel()).is_none_or(|t| t.window.is_none())) {
            self.pointer_window = None;
        } else {
            self.point(sh);
        }
        self.update_keyboard(sh);
    }

    pub fn hang_up(&mut self) {
        for s in self.surfaces.values_mut() {
            if let Some(w) = s.toplevel().and_then(|t| t.window.take()) {
                rt::gui_destroy(rt::GuiWindow { id: w, width: 0, height: 0 });
            }
        }
    }

    // ── Input ───────────────────────────────────────────────────────────────

    pub fn windows(&mut self) -> Vec<(u32, i32)> {
        self.surfaces.iter_mut().filter_map(|(&id, s)| Some((id, s.toplevel()?.window?))).collect()
    }

    /// An event of the desktop for the window of toplevel `root`.
    pub fn input(&mut self, sh: &mut Shared, root: u32, event: rt::GuiEvent) {
        let d = event.data;
        let word = |i: usize| i16::from_le_bytes([d[i], d[i + 1]]) as i32;
        let Some(t) = self.surfaces.get_mut(&root).and_then(|s| s.toplevel()) else { return };
        match event.kind {
            rt::GuiEvent::RAW_KEY => self.key(sh, d[0], d[1] != 0, d[2]),
            rt::GuiEvent::MOUSE_MOVE => {
                (self.pointer_window, self.pointer_at) = (Some(root), (word(0), word(2)));
                self.point(sh);
            }
            rt::GuiEvent::MOUSE_BTN => {
                (self.pointer_window, self.pointer_at) = (Some(root), (word(0), word(2)));
                self.point(sh);
                self.button(sh, d[4], d[5] != 0);
            }
            rt::GuiEvent::LEAVE => {
                (self.pointer_window, self.buttons) = (None, 0);
                self.point(sh);
            }
            rt::GuiEvent::WHEEL => self.wheel(d[0] as i8 as i32),
            rt::GuiEvent::FOCUS => {
                t.active = d[0] != 0;
                t.ask = true;
                self.modifiers = d[1];
                self.keys.clear();
                if d[0] == 0 { self.dismiss_popups(root); }
                self.fit(sh, root);
                self.update_keyboard(sh);
            }
            rt::GuiEvent::RESIZE => {
                let size = (word(0) as u16 as i32, word(2) as u16 as i32);
                // Not when it is minimized or comes back from that.
                if d[4] != 2 && d[4] != t.state { t.ask = true; }
                if size != t.size { t.dirty = Rect::ALL; }
                if d[4] != 2 { t.state = d[4]; }
                if t.resizing && d[5] == 0 { t.ask = true; }
                (t.size, t.resizing) = (size, d[5] != 0);
                self.fit(sh, root);
            }
            rt::GuiEvent::CLOSE => {
                let now = sys::now_ms();
                if t.closing.is_some_and(|since| now.wrapping_sub(since) > 3000) {
                    rt::println!("wayland: '{}' does not answer and was disconnected", t.title);
                    self.over = true;
                    return;
                }
                t.closing.get_or_insert(now);
                let toplevel = t.id;
                self.event(toplevel, 1);
                if let Some(&(base, _)) = self.all(|o| matches!(o, Object::WmBase)).first() { self.event(base, 0).uint(sh.serial()); }
            }
            _ => {}
        }
    }

    fn dismiss_popups(&mut self, root: u32) {
        let mut open: Vec<(u32, u32)> = self.surfaces.keys().copied()
            .filter(|&id| matches!(&self.surfaces[&id].role, Role::Xdg(Xdg { shell: Shell::Popup(Popup { grab: true, .. }), .. })))
            .filter(|&id| self.position(id).is_some_and(|p| p.0 == root)).map(|id| (self.depth(id), id)).collect();
        open.sort();
        // The innermost menu first
        for (_, id) in open.into_iter().rev() {
            if let Some(p) = self.surface(id).and_then(|s| s.popup()) { let popup = p.id; self.event(popup, 1); }
        }
    }

    /// Find out which surface is under the pointer, and tell the program.
    fn point(&mut self, sh: &mut Shared) {
        let (x, y) = self.pointer_at;
        let local = |s: &(u32, i32, i32)| (s.0, x.saturating_sub(s.1), y.saturating_sub(s.2));
        let layers = self.pointer_window.map_or(Vec::new(), |w| self.layers(w));
        // While a button is held the pointer stays where it was pressed.
        let hit = match self.pointer.filter(|_| self.buttons != 0) {
            Some(held) => layers.iter().find(|l| l.0 == held).map(local),
            None => layers.iter().rev().map(local).find(|&(id, x, y)| self.surfaces[&id].takes_input(x, y)),
        };
        let pointers = self.all(|o| matches!(o, Object::Pointer));
        let old = core::mem::replace(&mut self.pointer, hit.map(|h| h.0));
        for (p, version) in pointers {
            if let Some(old) = old.filter(|&o| Some(o) != self.pointer && self.surfaces.contains_key(&o)) { self.event(p, 1).uint(sh.serial()).uint(old); }
            match hit {
                Some((id, x, y)) if old != Some(id) => { self.event(p, 0).uint(sh.serial()).uint(id).fixed(x).fixed(y); }
                Some((_, x, y)) => { self.event(p, 2).uint(sys::now_ms()).fixed(x).fixed(y); }
                None if old.is_none() => continue,
                None => {}
            }
            if version >= 5 { self.event(p, 5); }
        }
    }

    fn button(&mut self, sh: &mut Shared, button: u8, down: bool) {
        if self.pointer.is_some() {
            for (p, version) in self.all(|o| matches!(o, Object::Pointer)) {
                // Linux numbers left, right, middle from here.
                self.event(p, 3).uint(sh.serial()).uint(sys::now_ms()).uint(0x110 + button as u32).uint(down as u32);
                if version >= 5 { self.event(p, 5); }
            }
        }
        if down { self.buttons |= 1 << button } else { self.buttons &= !(1 << button) }
        if !down && self.buttons == 0 { self.point(sh); }
    }

    fn wheel(&mut self, notches: i32) {
        if self.pointer.is_none() { return; }
        for (p, version) in self.all(|o| matches!(o, Object::Pointer)) {
            if version >= 5 { self.event(p, 6).uint(0); self.event(p, 8).uint(0).int(notches); }
            self.event(p, 4).uint(sys::now_ms()).uint(0).fixed(notches * 10);
            if version >= 5 { self.event(p, 5); }
        }
    }

    /// The keyboard belongs to the innermost open menu, or else to the window in front.
    fn update_keyboard(&mut self, sh: &mut Shared) {
        let active = self.surfaces.iter_mut().find_map(|(&id, s)| s.toplevel().is_some_and(|t| t.active && t.window.is_some()).then_some(id));
        let target = active.map(|root| {
            self.layers(root).into_iter().rev().map(|l| l.0)
                .find(|id| matches!(&self.surfaces[id].role, Role::Xdg(Xdg { shell: Shell::Popup(Popup { grab: true, .. }), .. })))
                .unwrap_or(root)
        });
        if target == self.keyboard { return; }
        let old = core::mem::replace(&mut self.keyboard, target);
        if old.is_none() {
            for (device, version) in self.all(|o| matches!(o, Object::DataDevice)) { self.offer_clipboard(device, version); }
        }
        let keys: Vec<u32> = self.keys.iter().map(|&k| k as u32).collect();
        for (k, _) in self.all(|o| matches!(o, Object::Keyboard)) {
            if let Some(old) = old.filter(|o| self.surfaces.contains_key(o)) { self.event(k, 2).uint(sh.serial()).uint(old); }
            if let Some(new) = target {
                self.event(k, 1).uint(sh.serial()).uint(new).array(&keys);
                self.tell_modifiers(sh, k);
            }
        }
    }

    fn tell_modifiers(&mut self, sh: &mut Shared, keyboard: u32) {
        const LOCKS: u32 = 0b1_0010; // Caps Lock and Num Lock
        let m = self.modifiers as u32;
        self.event(keyboard, 4).uint(sh.serial()).uint(m & !LOCKS).uint(0).uint(m & LOCKS).uint(0);
    }

    fn key(&mut self, sh: &mut Shared, key: u8, down: bool, modifiers: u8) {
        // The keyboard repeats keys that are held; programs do that themselves.
        // A release without a press belongs to another window.
        if self.keys.contains(&key) == down { return; }
        if down { self.keys.push(key) } else { self.keys.retain(|&k| k != key) }
        let changed = core::mem::replace(&mut self.modifiers, modifiers) != modifiers;
        if self.keyboard.is_none() { return; }
        for (k, _) in self.all(|o| matches!(o, Object::Keyboard)) {
            self.event(k, 3).uint(sh.serial()).uint(sys::now_ms()).uint(key as u32).uint(down as u32);
            if changed { self.tell_modifiers(sh, k); }
        }
    }

    // ── Clipboard ───────────────────────────────────────────────────────────

    /// The program copied something: fetch it for the desktop's clipboard.
    fn copy_text(&mut self, sh: &mut Shared, source: u32) -> Done {
        if source == 0 { return Ok(()); }
        let Some((Object::DataSource(kinds), _)) = self.objects.get(&source) else { return Err(fault(1, 0, "not a data source")) };
        let kind = TEXT.iter().find(|t| kinds.iter().any(|k| k == *t)).copied();
        sh.new_source(self.uid, source);
        if let Some(kind) = kind && let Some((reader, writer)) = sys::pipe() {
            reader.set_nonblock();
            sh.fetch_from(reader);
            self.unsent_fds.push(writer);
            self.event(source, 1).string(kind);
        }
        Ok(())
    }

    pub fn cancel_source(&mut self, source: u32) {
        if matches!(self.objects.get(&source), Some((Object::DataSource(_), _))) { self.event(source, 2); }
    }

    /// The clipboard changed.
    pub fn renew_clipboard(&mut self) {
        if self.keyboard.is_none() { return; }
        for (device, version) in self.all(|o| matches!(o, Object::DataDevice)) { self.offer_clipboard(device, version); }
    }

    fn offer_clipboard(&mut self, device: u32, version: u32) {
        if rt::clipboard_get(&mut [0]) == 0 { self.event(device, 5).uint(0); return; }
        let offer = self.give(Object::DataOffer, version);
        self.event(device, 0).uint(offer);
        for kind in TEXT { self.event(offer, 0).string(kind); }
        self.event(device, 5).uint(offer);
    }
}

/// How programs call plain text, best first.
const TEXT: [&str; 5] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain", "TEXT", "STRING"];

fn is_text(kind: &str) -> bool { TEXT.iter().any(|t| *t == kind) }

fn rect(a: &mut Args) -> Result<Rect, Malformed> { Ok(Rect::new(a.int()?, a.int()?, a.int()?, a.int()?)) }

fn copy(b: &Buffer) -> Option<Pixels> {
    let mut p = Pixels::to_fill(b.w, b.h)?;
    p.opaque = b.opaque;
    b.copy(&mut p, Rect::new(0, 0, b.w, b.h));
    Some(p)
}

fn show(window: i32, pixels: &[u32], stride: i32, area: Rect) {
    if rt::gui_blit(window, pixels, stride as u32, area.x as u32, area.y as u32, area.w as u32, area.h as u32) {
        rt::gui_present(rt::GuiWindow { id: window, width: 0, height: 0 });
    }
}
