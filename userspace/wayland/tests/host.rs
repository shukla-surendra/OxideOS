//! Tests of the parts that need no OxideOS, run on the build machine:
//!   rustc --edition 2024 --test userspace/wayland/tests/host.rs -o /tmp/t && /tmp/t
#![allow(dead_code)]
extern crate alloc;

#[path = "../src/keymap.rs"]
mod keymap;
#[path = "../src/paint.rs"]
mod paint;
#[path = "../src/place.rs"]
mod place;
#[path = "../src/wire.rs"]
mod wire;

use paint::{Image, Rect, draw};
use place::Positioner;
use wire::{Args, Event, Malformed, header};

#[test]
fn messages() {
    let mut out = Vec::new();
    Event::new(&mut out, 7, 3).uint(5).string("abc").string("abcd").fixed(-2).array(&[1, 2]);
    let (object, opcode, len) = header(&out).unwrap().unwrap();
    assert_eq!((object, opcode, len), (7, 3, out.len()));
    let mut a = Args(&out[8..]);
    assert_eq!(a.uint(), Ok(5));
    assert_eq!(a.string(), Ok(Some("abc".into())));
    assert_eq!(a.string(), Ok(Some("abcd".into())));
    assert_eq!((a.int(), a.uint(), a.uint(), a.uint()), (Ok(-512), Ok(8), Ok(1), Ok(2)));
    assert_eq!(a.uint(), Err(Malformed));
    assert_eq!(header(&out[..9]), Ok(None));
    assert_eq!(header(&[0; 8]), Err(Malformed));
    // Lengths that lie
    for len in [100u32, u32::MAX, u32::MAX - 2] {
        let mut bad = len.to_ne_bytes().to_vec();
        bad.extend([b'a'; 8]);
        assert_eq!(Args(&bad).string(), Err(Malformed));
    }
}

#[test]
fn rectangles() {
    let a = Rect::new(0, 0, 10, 10);
    assert_eq!(a.intersect(Rect::new(5, 5, 10, 10)), Rect::new(5, 5, 5, 5));
    assert!(a.intersect(Rect::new(10, 0, 5, 5)).is_empty());
    assert_eq!(a.union(Rect::new(20, 0, 1, 1)), Rect::new(0, 0, 21, 10));
    assert_eq!(Rect::EMPTY.union(a), a);
    // What a program may send must not overflow.
    let huge = Rect::new(i32::MIN, i32::MIN, i32::MAX, i32::MAX);
    huge.union(Rect::new(i32::MAX, i32::MAX, i32::MAX, i32::MAX)).moved(i32::MIN, i32::MAX).intersect(Rect::ALL);
    assert_eq!(a.intersect(Rect::new(3, 3, i32::MAX, i32::MAX)), Rect::new(3, 3, 7, 7));
}

#[test]
fn painting() {
    let all = Rect::ALL;
    let mut c = [0xFF000000u32; 16];
    let red = [0xFFFF0000u32; 4];
    draw(&mut c, 4, all, Image { pixels: &red, w: 2, h: 2, opaque: true }, Rect::new(3, 3, 2, 2), None);
    assert_eq!(c.iter().filter(|&&p| p == 0xFFFF0000).count(), 1);
    draw(&mut c, 4, all, Image { pixels: &red, w: 2, h: 2, opaque: true }, Rect::new(-1, -1, 2, 2), None);
    assert_eq!((c[0], c[1]), (0xFFFF0000, 0xFF000000));
    // Half white over black, and nothing over it
    draw(&mut c, 4, all, Image { pixels: &[0x80808080], w: 1, h: 1, opaque: false }, Rect::new(1, 0, 1, 1), None);
    assert_eq!(c[1], 0xFF808080);
    draw(&mut c, 4, all, Image { pixels: &[0], w: 1, h: 1, opaque: false }, Rect::new(1, 0, 1, 1), None);
    assert_eq!(c[1], 0xFF808080);
    // Wrongly multiplied: stays in its channel
    draw(&mut c, 4, all, Image { pixels: &[0x00FFFFFF], w: 1, h: 1, opaque: false }, Rect::new(1, 0, 1, 1), None);
    assert_eq!(c[1], 0xFFFFFFFF);
    // Twice as large, and half as large
    let mut c = [0u32; 16];
    draw(&mut c, 4, all, Image { pixels: &[1, 2, 3, 4], w: 2, h: 2, opaque: true }, Rect::new(0, 0, 4, 4), None);
    assert_eq!(c, [1, 1, 2, 2, 1, 1, 2, 2, 3, 3, 4, 4, 3, 3, 4, 4]);
    let big: Vec<u32> = (0..16).collect();
    let mut c = [0u32; 4];
    draw(&mut c, 2, all, Image { pixels: &big, w: 4, h: 4, opaque: true }, Rect::new(0, 0, 2, 2), None);
    assert_eq!(c, [5, 7, 13, 15]);
    // Only a part of the picture
    draw(&mut c, 2, all, Image { pixels: &big, w: 4, h: 4, opaque: true }, Rect::new(0, 0, 2, 2), Some([256, 256, 512, 512]));
    assert_eq!(c, [5, 6, 9, 10]);
}

#[test]
fn menus() {
    let room = Rect::new(0, 0, 100, 100);
    // Below a button at 10,10: anchor bottom left, gravity bottom right
    let p = Positioner { size: (30, 40), anchor_rect: Rect::new(10, 10, 20, 10), anchor: 6, gravity: 8, ..Default::default() };
    assert_eq!(p.place(room), Rect::new(10, 20, 30, 40));
    let low = Positioner { anchor_rect: Rect::new(10, 80, 20, 10), ..p };
    assert_eq!(low.place(room), Rect::new(10, 90, 30, 40));
    assert_eq!(Positioner { adjust: 8, ..low }.place(room), Rect::new(10, 40, 30, 40)); // flip y
    assert_eq!(Positioner { adjust: 2, ..low }.place(room), Rect::new(10, 60, 30, 40)); // slide y
    assert_eq!(Positioner { adjust: 32, ..low }.place(room), Rect::new(10, 90, 30, 10)); // resize y
    // Taller than the window
    assert_eq!(Positioner { size: (30, 200), adjust: 8 | 2 | 32, ..low }.place(room), Rect::new(10, 0, 30, 100));
}

#[test]
fn keymap_is_complete() {
    let t = keymap::text();
    assert_eq!(t.matches('{').count(), t.matches('}').count());
    for part in ["<I38> = 38;", "key <I38> { [ a, A ] };", "modifier_map Mod1 { <I64> };"] { assert!(t.contains(part), "{part}"); }
}
