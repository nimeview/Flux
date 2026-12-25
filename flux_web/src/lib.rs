//! Runs a compiled Flux program in a browser: the VM on `wasm32`, without
//! the compiler. `js/flux.js` loads it and gives it its clocks and output
//! (`flux_std::platform`).
//!
//! [`Page`] is what it does, on any platform; `abi` is how JavaScript calls
//! it.

#[cfg(target_arch = "wasm32")]
mod abi;
mod dom;
mod page;

pub use page::Page;
