//! Browser WebAssembly embedder for Bobcat.
//!
//! The browser UI thread only transfers an `OffscreenCanvas` and host events
//! to a dedicated embedder Worker. That Worker initializes this module and
//! permanently owns the opaque Lynx view, `vello_gpu`/`wgpu` stack, and canvas. Core
//! owns its nested main-thread VM Worker and Stylo workers; no document or
//! element-tree handle crosses the embedder boundary.

#![warn(clippy::undocumented_unsafe_blocks)]

#[cfg(target_arch = "wasm32")]
mod allocator;
#[cfg(target_arch = "wasm32")]
mod browser;
#[cfg(any(all(target_arch = "wasm32", feature = "explorer-module"), test))]
mod explorer;
#[cfg(any(target_arch = "wasm32", test))]
mod image_frames;
#[cfg(target_arch = "wasm32")]
pub mod platform;
#[cfg(any(target_arch = "wasm32", test))]
mod text_input;

#[cfg(target_arch = "wasm32")]
pub use browser::*;
