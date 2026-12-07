//! HTML's `OffscreenCanvasRenderingContext2D` (canvas.html, "The 2D
//! rendering context") over one `OffscreenCanvas`'s bitmap, replayed on the
//! GPU.
//!
//! The canvas keeps the context's drawing state and owns the size, the
//! bitmap and its commit; a [`Context2d`] borrows it. There is no JavaScript
//! here: each method takes numbers, `&str`, small enums or the module's own
//! value types, and errors name the exception the standard throws. A canvas
//! needs no [`Document`](crate::tree::document::Document): a Worker's
//! `OffscreenCanvas` has none.
//!
//! The attributes that take a CSS string have HTML's setter steps here, with
//! the string parsed by stylo. Fonts are computed with no document and no
//! device, so relative sizes resolve against the default font's 10px. Text
//! is shaped by the same one-line shaper SVG `<text>` uses.
//!
//! Draw calls are recorded into a display list and replayed onto the
//! canvas's GPU texture at a read, at the owner's flush, or once the
//! recording grows past a bound (`docs/terminus-architecture.md`, "Canvas 2D
//! context").

#![allow(
    clippy::many_single_char_names,
    reason = "the IDL methods' argument names: x, y, w, h, a..f"
)]

mod context;
mod css;
mod image;
mod path;
mod pixels;
mod raster;
mod style;
mod text;

pub use context::Context2d;
pub(super) use context::Context2dData;
pub use image::Image;
pub(super) use image::Source;
pub use path::Path;
pub use pixels::ImageDataRead;
pub(super) use raster::Raster;
pub use seldon::text::{GenericFamily, ResolvedFamily, ResolvedFont, ResolvedFontStyle};
pub use style::{
    CompositeOp, Direction, FillRule, Gradient, LineCap, LineJoin, Pattern, Repetition,
    SmoothingQuality, Style, TextAlign, TextBaseline,
};
pub use text::TextMetrics;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CanvasError {
    IndexSize,
    InvalidState,
    Syntax,
    Type,
    Range,
}

impl CanvasError {
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::IndexSize => "IndexSizeError",
            Self::InvalidState => "InvalidStateError",
            Self::Syntax => "SyntaxError",
            Self::Type => "TypeError",
            Self::Range => "RangeError",
        }
    }

    #[must_use]
    pub fn is_dom_exception(self) -> bool {
        matches!(self, Self::IndexSize | Self::InvalidState | Self::Syntax)
    }
}

impl std::fmt::Display for CanvasError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

impl std::error::Error for CanvasError {}
