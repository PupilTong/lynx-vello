//! Native element rendering: a painter whose output is a retained tree of
//! platform elements, one per rendered box, which the platform paints.
//!
//! The engine keeps style, layout, hit testing, gestures and scrolling. At
//! each commit, with `Document::set_native_elements_recorded` on, the
//! committed frame carries a [`NativeElements`] record built in one pass over
//! the frame's box tree. On the painting thread the painter compares that
//! record with what it last sent to its [`NativeElementHost`] and sends the
//! difference, then the scroll offsets of the frame's scroll containers.
//! Frames arrive on a latest-wins watch, so the comparison is against what was
//! sent, never against the previous frame.
//!
//! A host receives a computed style as [`Style`]: a borrow of the style the
//! frame holds, read through stylo's typed values or serialized by
//! [`Style::write_css`] into the paint longhands the platform needs. The
//! properties layout already resolved are sent as the box's [`Frame`] instead.
//!
//! Not built in this version: the platform lays out text inside the box the
//! engine sized, so its line breaks can differ from parley's; transform and
//! opacity curves the painter samples do not reach the host between commits;
//! `position: fixed` and `sticky` re-anchoring under scroll, canvas
//! placeholders, video frames, and filters or masks the platform cannot
//! express are not handled; the paint walk still records its display list.

mod css;
mod present;
mod record;
#[cfg(test)]
mod tests;

use euclid::default::{Rect, Vector2D};
use stylo::properties::ComputedValues;

pub(crate) use self::present::Shown;
pub(crate) use self::record::NativeElements;
use crate::tree::document::NodeId;

pub trait NativeElementHost {
    fn create(&mut self, element: NodeId, kind: ElementKind);
    fn insert(&mut self, parent: Option<NodeId>, element: NodeId, after: Option<NodeId>);
    fn remove(&mut self, element: NodeId);
    fn set_frame(&mut self, element: NodeId, frame: Frame);
    fn set_style(&mut self, element: NodeId, style: Style<'_>);
    fn set_text(&mut self, element: NodeId, text: &str);
    fn set_image(&mut self, element: NodeId, source: Option<&str>);
    fn set_scroll_offset(&mut self, element: NodeId, offset: Vector2D<f32>);
    fn clear(&mut self);
    fn flush(&mut self);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElementKind {
    Box,
    Inline,
    Text,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Frame {
    pub rect: Rect<f32>,
    pub parent_border: Vector2D<f32>,
}

#[derive(Clone, Copy)]
pub struct Style<'a> {
    values: &'a ComputedValues,
}

impl std::fmt::Debug for Style<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Style").finish_non_exhaustive()
    }
}

impl<'a> Style<'a> {
    pub(crate) const fn new(values: &'a ComputedValues) -> Self {
        Self { values }
    }

    #[must_use]
    pub const fn computed(self) -> &'a ComputedValues {
        self.values
    }

    pub fn write_css(self, css: &mut String) {
        css::write(self.values, css);
    }
}
