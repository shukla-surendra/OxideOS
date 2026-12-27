//! For processors that have no driver for a network card yet: programs on this
//! machine can still talk to each other.

pub unsafe fn init() -> bool { false }
pub fn address() -> Option<[u8; 6]> { None }
pub fn name() -> &'static str { "None" }
pub unsafe fn receive(_buf: &mut [u8]) -> usize { 0 }
pub unsafe fn send(_frame: &[u8]) {}
