//! Kimojio network I/O for the native ntex scheduler.
//!
//! On Linux, select [`Runtime`] with `#[ntex::main(rt = kimojio_ntex::Runtime)]`
//! or `ntex::rt::System::build().build(kimojio_ntex::Runtime)`. Keep ntex's
//! native scheduler. Do not enable its `tokio` or `compio` features.

#![cfg(target_os = "linux")]

mod reactor;
mod runtime;
mod stream;

pub use runtime::Runtime;
