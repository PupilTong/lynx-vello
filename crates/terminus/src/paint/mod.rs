#![allow(
    clippy::cast_lossless,
    clippy::cast_possible_truncation,
    reason = "CSS/style geometry is f32 while Kurbo geometry is f64"
)]

//! Per-fragment CSS painters. The walker owns traversal, clipping, and
//! group compositing; each submodule paints exactly one fragment family
//! into the scene in the item's local coordinate space, `svg` the recorded
//! paths and text of an `svg` element.

mod background;
mod border;
pub(crate) mod compose;
pub(crate) mod convert;
pub(crate) mod display_list;
#[cfg(test)]
pub(crate) mod equivalence;
pub(crate) mod filters;
#[cfg(feature = "devtools")]
pub(crate) mod highlight;
pub(crate) mod mask;
pub(crate) mod painter;
pub(crate) mod plane;
mod shadow;
pub(crate) mod shape;
pub(crate) mod svg;
mod text;
pub(crate) mod walker;

pub(crate) use background::{FillPlan, content_radii, fill_plan, replaced_destination};

use crate::kurbo::{Affine, BezPath, Rect, Vec2};
use crate::layout::{Edges, Layout, TextBrush};
use crate::paint::shape::ReferenceBoxes;
use crate::visual::CornerRadii;

#[derive(Debug, Default)]
pub(crate) struct TextClip<'doc> {
    pub runs: Vec<(Vec2, &'doc parley::Layout<TextBrush>)>,
}

impl TextClip<'_> {
    pub(crate) fn is_empty(&self) -> bool {
        self.runs.is_empty()
    }
}

#[derive(Debug, Default)]
pub(crate) struct PathScratch {
    pub ring: BezPath,
    pub quad: BezPath,
}

#[derive(Debug, Clone)]
pub(crate) struct BoxFragment {
    pub transform: Affine,
    pub border_box: Rect,
    pub padding_box: Rect,
    pub content_box: Rect,
    pub radii: CornerRadii,
    pub border_widths: Edges<f32>,
    pub padding_widths: Edges<f32>,
}

impl BoxFragment {
    pub(crate) fn new(
        transform: Affine,
        size: euclid::default::Size2D<f32>,
        radii: CornerRadii,
        layout: &Layout,
    ) -> Self {
        let (border_box, padding_box, content_box) =
            crate::paint::shape::reference_rects(size, layout);
        let border = layout.border;
        let padding = layout.padding;
        Self {
            transform,
            border_box,
            padding_box,
            content_box,
            radii,
            border_widths: border,
            padding_widths: padding,
        }
    }

    pub(crate) fn reference_boxes(&self) -> ReferenceBoxes<'_> {
        ReferenceBoxes {
            border: self.border_box,
            padding: self.padding_box,
            content: self.content_box,
            radii: &self.radii,
            border_widths: &self.border_widths,
            padding_widths: &self.padding_widths,
        }
    }
}
