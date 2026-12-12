//! The DOM-free render floor: the embedder's image contract, the rasterizer
//! ([`raster`] over [`sparse`]) and wgpu submission/readback.
//!
//! Nothing here knows about nodes, computed styles, layout, or paint order:
//! the document-aware painter builds a display list and this floor turns
//! lists into pixels.
//!
//! [`blur`] and [`vector_textures`] are the two narrow exceptions: a
//! `filter: blur()` bake, and a projective plane's bake that [`warp`] draws
//! through its homography, have to replay part of a committed frame's compose
//! program, and a vector image's bake reads the frame's vector-draw table.
//! Both still receive only device-pixel geometry and an opaque op range or
//! scene.

pub(crate) mod blur;
pub(crate) mod canvas;
pub(crate) mod fragment_textures;
pub(crate) mod gpu;
pub(crate) mod image;
pub(crate) mod picture;
pub(crate) mod raster;
pub(crate) mod sparse;
pub(crate) mod vector_textures;
pub(crate) mod warp;
