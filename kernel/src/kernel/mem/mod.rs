//! Memory management: frame allocator and paging.
pub mod paging_allocator;
#[cfg(target_arch = "x86_64")]
pub mod page_cache;
// pub mod allocator; // alternative bump allocator (unused)
