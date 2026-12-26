//! HTTP and HTTPS for OxideOS programs, with server certificates verified
//! against the roots in `certs/`. Used by the text browser and `pkg`.
#![no_std]

mod certs;
mod net;

pub use net::*;
