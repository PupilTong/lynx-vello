//! The frame's native element record: one entry per box of the frame's box
//! tree, with the same indices, order and parents, built by one pass over
//! `BoxTree::boxes` after the build's visits finished.
//!
//! An entry holds what a host is sent. A style is the `Arc` the node already
//! holds, so the record costs one reference count per element and "unchanged"
//! is pointer equality. Generated `content` strings are read from that style
//! when sent. A DOM text node stores its data as a `Box<str>` the record
//! cannot share, so the record copies it into an `Arc<str>` once per commit;
//! the painter keeps that `Arc` as what it sent. A replaced image element's
//! source is the `Arc<str>` of its picture key, shared.
//!
//! A box's rectangle is its rounded layout: the location layout reports
//! relative to the box parent's border-box origin, which is the offset the
//! paint-order build adds to its parent's origin to place an `ElementBox`
//! item, so it is unscrolled and untransformed. A root (the document element,
//! a top-layer element) is placed at its viewport origin, the same sum of
//! flat-tree locations the build places a top-layer root at. A fixed or
//! sticky box is placed where layout put it relative to its box parent at
//! the committed scroll offsets; the re-anchoring compose applies to it is not
//! sent.

use std::sync::Arc;

use euclid::default::{Point2D, Rect, Size2D, Vector2D};
use stylo::properties::ComputedValues;
use stylo::servo_arc::Arc as StyleArc;

use super::{ElementKind, Frame};
use crate::layout::paragraph::{content_strings, string_pieces};
use crate::render::picture::PictureKey;
use crate::tree::document::{Document, NodeId};
use crate::visual::BoxTree;

#[derive(Debug)]
pub(crate) struct NativeElements {
    pub(super) entries: Vec<Entry>,
    pub(super) scrollers: Vec<u32>,
}

#[derive(Debug)]
pub(super) struct Entry {
    pub(super) node: NodeId,
    pub(super) parent: Option<u32>,
    pub(super) kind: ElementKind,
    pub(super) style: Option<StyleArc<ComputedValues>>,
    pub(super) frame: Option<Frame>,
    pub(super) text: Text,
    pub(super) image: Option<Arc<str>>,
    pub(super) scroll: Option<u32>,
}

#[derive(Debug, Clone)]
pub(super) enum Text {
    None,
    Generated,
    Data(Arc<str>),
}

impl Text {
    pub(super) fn write(&self, style: Option<&ComputedValues>, out: &mut String) -> bool {
        out.clear();
        match self {
            Self::None => false,
            Self::Data(data) => {
                out.push_str(data);
                true
            }
            Self::Generated => {
                if let Some(items) = style.and_then(content_strings) {
                    string_pieces(items).for_each(|piece| out.push_str(piece));
                }
                true
            }
        }
    }
}

impl NativeElements {
    pub(crate) fn build<T>(document: &Document<T>, tree: &BoxTree) -> Self {
        let boxes = tree.boxes();
        let mut entries = Vec::with_capacity(boxes.len());
        let mut scrollers = Vec::new();
        for (index, rendered) in boxes.iter().enumerate() {
            let node = rendered.node();
            let parent = rendered
                .parent()
                .map(|parent| u32::try_from(parent).expect("bounded by the box tree"));
            let kind = if rendered.is_text() {
                ElementKind::Text
            } else if rendered.is_inline() {
                ElementKind::Inline
            } else {
                ElementKind::Box
            };
            let element = document.get(node);
            let (style, text) = match kind {
                ElementKind::Text => match element.and_then(|element| element.text()) {
                    Some(data) => (None, Text::Data(Arc::from(data))),
                    None => (
                        element
                            .and_then(|element| element.layout_computed_style_arc())
                            .cloned(),
                        Text::Generated,
                    ),
                },
                ElementKind::Box | ElementKind::Inline => (
                    element
                        .and_then(|element| element.layout_computed_style_arc())
                        .cloned(),
                    if tree.generated_pieces(index).is_some() {
                        Text::Generated
                    } else {
                        Text::None
                    },
                ),
            };
            let frame = (kind == ElementKind::Box)
                .then(|| {
                    frame_of(
                        document,
                        node,
                        parent.map(|parent| boxes[parent as usize].node()),
                    )
                })
                .flatten();
            let image = match document.picture(node) {
                Some(PictureKey::Url(url)) => Some(Arc::clone(url)),
                _ => None,
            };
            let scroll = rendered.scroll_slot();
            if scroll.is_some() {
                scrollers.push(u32::try_from(index).expect("bounded by the box tree"));
            }
            entries.push(Entry {
                node,
                parent,
                kind,
                style,
                frame,
                text,
                image,
                scroll,
            });
        }
        Self { entries, scrollers }
    }
}

fn frame_of<T>(document: &Document<T>, node: NodeId, parent: Option<NodeId>) -> Option<Frame> {
    let layout = document.rounded_layout(node)?;
    let size = Size2D::new(layout.size.width, layout.size.height);
    let Some(parent) = parent else {
        let (tree, state) = document.visual_parts();
        let origin = crate::visual::viewport_origin(tree, state, node);
        return Some(Frame {
            rect: Rect::new(origin, size),
            parent_border: Vector2D::zero(),
        });
    };
    let parent_border = document
        .rounded_layout(parent)
        .map_or_else(Vector2D::zero, |layout| {
            Vector2D::new(layout.border.left, layout.border.top)
        });
    Some(Frame {
        rect: Rect::new(Point2D::new(layout.location.x, layout.location.y), size),
        parent_border,
    })
}
