//! Where a menu goes (xdg_positioner).

use crate::paint::Rect;

const SLIDE: u32 = 1;
const FLIP: u32 = 4;
const RESIZE: u32 = 16;

#[derive(Clone, Copy, Default)]
pub struct Positioner {
    pub size: (i32, i32),
    pub anchor_rect: Rect,
    pub anchor: u32,
    pub gravity: u32,
    /// Bits for x; those for y are one further up.
    pub adjust: u32,
    pub offset: (i32, i32),
}

/// -1, 0 or 1 for an edge or corner of the protocol, in x and y.
fn direction(edge: u32) -> (i32, i32) {
    match edge {
        1 => (0, -1), 2 => (0, 1), 3 => (-1, 0), 4 => (1, 0),
        5 => (-1, -1), 6 => (-1, 1), 7 => (1, -1), 8 => (1, 1),
        _ => (0, 0),
    }
}

/// One dimension: start and length of the menu inside `room` (start, length).
fn fit(size: i32, rect: (i32, i32), anchor: i32, gravity: i32, offset: i32, adjust: u32, room: (i32, i32)) -> (i32, i32) {
    let at = |anchor: i32, gravity: i32, offset: i32| {
        let point = rect.0 + match anchor { -1 => 0, 0 => rect.1 / 2, _ => rect.1 };
        point + offset - match gravity { -1 => size, 0 => size / 2, _ => 0 }
    };
    let end = room.0 + room.1;
    let fits = |start: i32| start >= room.0 && start + size <= end;
    let start = at(anchor, gravity, offset);
    if fits(start) { return (start, size); }
    if adjust & FLIP != 0 {
        let flipped = at(-anchor, -gravity, -offset);
        if fits(flipped) { return (flipped, size); }
    }
    if adjust & SLIDE != 0 {
        let slid = start.min(end - size).max(room.0);
        if fits(slid) || adjust & RESIZE == 0 { return (slid, size); }
        return (room.0, room.1.max(1));
    }
    if adjust & RESIZE != 0 {
        let (from, to) = (start.max(room.0), (start + size).min(end));
        if to > from { return (from, to - from); }
    }
    (start, size)
}

impl Positioner {
    /// The menu's place in the coordinates of its parent; `room` is the window's.
    pub fn place(&self, room: Rect) -> Rect {
        let (ax, ay) = direction(self.anchor);
        let (gx, gy) = direction(self.gravity);
        let r = self.anchor_rect;
        let (x, w) = fit(self.size.0, (r.x, r.w), ax, gx, self.offset.0, self.adjust, (room.x, room.w));
        let (y, h) = fit(self.size.1, (r.y, r.h), ay, gy, self.offset.1, self.adjust >> 1, (room.y, room.h));
        Rect { x, y, w, h }
    }
}
