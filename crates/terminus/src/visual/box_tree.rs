//! The flattened box tree a paint-order build walked, recorded beside the
//! paint order while a consumer on another thread asks for it
//! (`docs/observer-design.md`, "Frame part: the box tree").
//!
//! The build visits each box once, where `Builder::collect_child` resolves
//! a flattened child of its box parent, plus the document element and each
//! rendered top-layer element as roots. Those visits run in paint order:
//! a child that establishes a stacking context is built after its siblings
//! and sorted by `z-index`, and in-flow children are ranked by `order`. So a
//! visit records only the box parent and the child's index among the parent's
//! flattened children, and [`Visits::finish`] sorts the siblings by that index
//! and lays the boxes out in pre-order. The result is the flat tree of rendered
//! boxes: slots resolved, `display: contents` dissolved into the nearest box,
//! `display: none` and skipped contents absent, anonymous block boxes present.
//!
//! A paragraph's layout hides the slots of the inline boxes and nested Lynx
//! text elements that carry no atomic box, so the walk does not descend into
//! them. Where it meets such a hidden child of its box parent, the record
//! visits that inline content and its inline descendants itself, except one
//! below a `display: contents` ancestor whose `content` strings replace it in
//! the paragraph. A text box carries the visibility of the element its text
//! inherits from, which can be a dissolved `display: contents` element.
//!
//! Text nodes are recorded as boxes without an item under the box that lays
//! them out, so a consumer reads a paragraph's text from the record and its
//! own copy of the DOM. The text of a box whose CSS `content` strings replace
//! its children is not in that copy. A `display: contents` element whose
//! `content` strings take its place in a paragraph has no box of its own: it
//! is recorded as a text box in its flat-tree position. On a Lynx page these
//! boxes are the common case, not the exception: every `raw-text` carries its
//! text through `content: attr(text)`, and so does a `<text>` with a `text`
//! attribute. A side list sorted by box index holds, for each such box, the
//! element's computed style, and a reader visits the `content` strings in
//! place. The style is immutable and shared behind an `Arc`, so the record
//! costs one reference count per such box, where a copy would copy every
//! string of the page at each build although at most a few of them changed;
//! a restyle replaces the `Arc` instead of changing the style, so the frame
//! keeps the strings it was built from. The list stays apart from `RenderedBox` so
//! every other box keeps its size.
//!
//! `Builder` is generic over [`BoxVisits`]; with the record off it is `()`,
//! whose visits are empty, so the build tests the switch once and does
//! nothing per box.
//!
//! A box's rectangle is its `ElementBox` item's border box through the item's
//! committed matrix and then its compose space's map at the consumer's scroll
//! offsets and timeline reading: the forward direction of the map hit testing
//! inverts, from the same corner mapping and the same samples. Inline content
//! is given no item here, because its geometry is the paragraph's fragments.

use std::sync::Arc;

use euclid::default::{Point2D, Rect, Size2D};
use rustc_hash::FxHashMap;
use seldon::style::{CoreStyle, visibility};
use seldon::tree::LayoutTree;
use stylo::properties::ComputedValues;
use stylo::servo_arc::Arc as StyleArc;

use super::build::clipped_axes;
use super::frame::wrapped_offsets;
use super::hit::{OffsetSource, item_corners};
use super::{OptIndex, PaintItemKind, PaintOrder, SampledSpaces};
use crate::kurbo::Point;
use crate::layout::inline_flow::is_inline_box;
use crate::layout::paragraph::{
    content_strings, generated_content, replaces_children, string_pieces,
};
use crate::layout::text_block::out_of_flow;
use crate::layout::{DisplayMode, StyleView, box_parent, skips_contents};
use crate::tree::document::NodeId;
use crate::tree::node::Node;

const ANONYMOUS: u8 = 1;
const INLINE: u8 = 2;
const TEXT: u8 = 4;
const INVISIBLE: u8 = 8;
const CLIPS_CHILDREN: u8 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderedBox {
    node: NodeId,
    parent: OptIndex,
    pub(crate) item: OptIndex,
    scroll: OptIndex,
    flags: u8,
}

impl RenderedBox {
    #[must_use]
    pub const fn node(&self) -> NodeId {
        self.node
    }

    #[must_use]
    pub const fn parent(&self) -> Option<usize> {
        self.parent.get()
    }

    #[must_use]
    pub const fn is_anonymous(&self) -> bool {
        self.flags & ANONYMOUS != 0
    }

    #[must_use]
    pub const fn is_inline(&self) -> bool {
        self.flags & INLINE != 0
    }

    #[must_use]
    pub const fn is_text(&self) -> bool {
        self.flags & TEXT != 0
    }

    #[must_use]
    pub const fn is_invisible(&self) -> bool {
        self.flags & INVISIBLE != 0
    }

    #[must_use]
    pub const fn clips_children(&self) -> bool {
        self.flags & CLIPS_CHILDREN != 0
    }

    #[must_use]
    pub fn scroll_slot(&self) -> Option<u32> {
        self.scroll
            .get()
            .map(|slot| u32::try_from(slot).expect("bounded by the slot table"))
    }
}

#[derive(Debug, Default)]
pub struct BoxTree {
    boxes: Vec<RenderedBox>,
    generated: Vec<(u32, StyleArc<ComputedValues>)>,
}

impl BoxTree {
    #[must_use]
    pub fn boxes(&self) -> &[RenderedBox] {
        &self.boxes
    }

    #[must_use]
    pub fn generated_pieces(&self, index: usize) -> Option<impl Iterator<Item = &str>> {
        let index = u32::try_from(index).ok()?;
        let at = self
            .generated
            .binary_search_by_key(&index, |&(at, _)| at)
            .ok()?;
        let items =
            content_strings(&self.generated[at].1).expect("recorded for its content strings");
        Some(string_pieces(items))
    }
}

pub(super) trait BoxVisits {
    fn visit<T>(&mut self, node: &Node<T>, parent: Option<NodeId>, sibling: u32);

    fn visit_laid_out_by_parent<T>(&mut self, node: &Node<T>, parent: NodeId, sibling: u32);
}

impl BoxVisits for () {
    #[inline(always)]
    fn visit<T>(&mut self, _: &Node<T>, _: Option<NodeId>, _: u32) {}

    #[inline(always)]
    fn visit_laid_out_by_parent<T>(&mut self, _: &Node<T>, _: NodeId, _: u32) {}
}

fn is_inline_content<T>(node: &Node<T>) -> bool {
    if is_inline_box(node) {
        return true;
    }
    node.is_lynx_text()
        && StyleView::try_of(node).is_some_and(|view| {
            !out_of_flow(CoreStyle::position(&view))
                && !matches!(
                    view.display_mode(),
                    DisplayMode::None | DisplayMode::Contents
                )
        })
        && box_parent(node).is_some_and(Node::is_lynx_text)
}

#[derive(Debug)]
struct Visit {
    node: NodeId,
    parent: Option<u32>,
    sibling: u32,
    text: u32,
    flags: u8,
}

#[derive(Debug, Default)]
pub(super) struct Visits {
    entries: Vec<Visit>,
    index: FxHashMap<NodeId, u32>,
    generated: Vec<(u32, StyleArc<ComputedValues>)>,
}

fn generated_style<T>(node: &Node<T>) -> Option<StyleArc<ComputedValues>> {
    generated_content(node)?;
    node.layout_computed_style_arc().cloned()
}

impl Visits {
    fn push(&mut self, node: NodeId, parent: Option<u32>, (sibling, text): (u32, u32), flags: u8) {
        let at = u32::try_from(self.entries.len()).expect("a frame cannot hold 2^32 boxes");
        self.index.insert(node, at);
        self.entries.push(Visit {
            node,
            parent,
            sibling,
            text,
            flags,
        });
    }

    fn push_text<T>(&mut self, node: &Node<T>, at: u32, own: u8) {
        let tree = node.arenas();
        let mut elements = 0;
        let mut texts = 0;
        tree.for_each_flattened_child_with_text(tree.live_slot(node.id()), &mut |child| {
            let child = tree.at(child);
            if child.is_text_node() {
                let flags = if child.flat_parent_id() == Some(node.id()) {
                    own
                } else {
                    child
                        .flat_parent()
                        .and_then(Node::layout_computed_style)
                        .map_or(0, visibility_flag)
                };
                self.push(child.id(), Some(at), (elements, texts), TEXT | flags);
                texts += 1;
            } else if StyleView::try_of(child)
                .is_some_and(|view| view.display_mode() == DisplayMode::Contents)
                && let Some(style) = generated_style(child)
            {
                let text_at =
                    u32::try_from(self.entries.len()).expect("a frame cannot hold 2^32 boxes");
                let flags = TEXT | visibility_flag(&style);
                self.push(child.id(), Some(at), (elements, texts), flags);
                self.generated.push((text_at, style));
                texts += 1;
            } else {
                elements += 1;
            }
        });
    }
}

fn visibility_flag(style: &ComputedValues) -> u8 {
    if matches!(*style.get_visibility(), visibility::T::Visible) {
        0
    } else {
        INVISIBLE
    }
}

fn replaced_by_ancestor<T>(node: &Node<T>, parent: NodeId) -> bool {
    let mut ancestor = node.flat_parent();
    while let Some(here) = ancestor {
        if generated_content(here).is_some() {
            return true;
        }
        if here.id() == parent
            || StyleView::try_of(here)
                .is_none_or(|view| view.display_mode() != DisplayMode::Contents)
        {
            return false;
        }
        ancestor = here.flat_parent();
    }
    false
}

fn lays_out_text<T>(node: &Node<T>) -> bool {
    StyleView::try_of(node).is_some_and(|view| {
        view.display_mode() != DisplayMode::Leaf && !skips_contents(node, view.values())
    }) && generated_content(node).is_none()
}

impl BoxVisits for Visits {
    fn visit<T>(&mut self, node: &Node<T>, parent: Option<NodeId>, sibling: u32) {
        let parent = match parent {
            Some(parent) => {
                let Some(&visit) = self.index.get(&parent) else {
                    debug_assert!(false, "a box parent is visited before its children");
                    return;
                };
                Some(visit)
            }
            None => None,
        };
        let mut flags = 0;
        if node.is_anonymous_box() {
            flags |= ANONYMOUS;
        }
        let inline = is_inline_content(node);
        if inline {
            flags |= INLINE;
        }
        if let Some(style) = node.layout_computed_style() {
            flags |= visibility_flag(style);
            let clipped = clipped_axes(node, style);
            if clipped.x && clipped.y {
                flags |= CLIPS_CHILDREN;
            }
        }
        let at = u32::try_from(self.entries.len()).expect("a frame cannot hold 2^32 boxes");
        self.push(node.id(), parent, (sibling, u32::MAX), flags);
        if (inline || replaces_children(node))
            && let Some(style) = generated_style(node)
        {
            self.generated.push((at, style));
        }
        if lays_out_text(node) {
            self.push_text(node, at, flags & INVISIBLE);
        }
    }

    fn visit_laid_out_by_parent<T>(&mut self, node: &Node<T>, parent: NodeId, sibling: u32) {
        let tree = node.arenas();
        if !node.is_element() || !is_inline_content(node) || replaced_by_ancestor(node, parent) {
            return;
        }
        self.visit(node, Some(parent), sibling);
        if generated_content(node).is_some() {
            return;
        }
        for (index, (child, ..)) in tree
            .flattened_children(tree.live_slot(node.id()))
            .enumerate()
        {
            let index = u32::try_from(index).expect("a box cannot hold 2^32 flattened children");
            self.visit_laid_out_by_parent(tree.at(child), node.id(), index);
        }
    }
}

impl Visits {
    pub(super) fn finish(self, order: &PaintOrder) -> Arc<BoxTree> {
        let Self {
            entries,
            index,
            mut generated,
        } = self;
        let count = entries.len();
        let to_u32 = |value: usize| u32::try_from(value).expect("bounded by the visit table");
        let mut keys: Vec<(u32, u32, u32, u32)> = (0..count)
            .map(|at| {
                let visit = &entries[at];
                (
                    visit.parent.map_or(0, |p| p + 1),
                    visit.sibling,
                    visit.text,
                    to_u32(at),
                )
            })
            .collect();
        keys.sort_unstable();
        let mut starts = vec![0_u32; count + 2];
        for &(parent, ..) in &keys {
            starts[parent as usize + 1] += 1;
        }
        for group in 1..starts.len() {
            starts[group] += starts[group - 1];
        }
        let children = |parent_key: usize| (starts[parent_key], starts[parent_key + 1]);
        let mut record_of = vec![0_u32; count];
        let mut boxes = Vec::with_capacity(count);
        let mut stack = vec![children(0)];
        while let Some(top) = stack.last_mut() {
            if top.0 == top.1 {
                stack.pop();
                continue;
            }
            let at = keys[top.0 as usize].3 as usize;
            top.0 += 1;
            let visit = &entries[at];
            record_of[at] = to_u32(boxes.len());
            boxes.push(RenderedBox {
                node: visit.node,
                parent: OptIndex::from_option(
                    visit
                        .parent
                        .map(|parent| record_of[parent as usize] as usize),
                ),
                item: OptIndex::NONE,
                scroll: OptIndex::NONE,
                flags: visit.flags,
            });
            stack.push(children(at + 1));
        }
        for (at, item) in order.items().iter().enumerate() {
            if item.kind == PaintItemKind::ElementBox
                && let Some(&visit) = index.get(&item.node)
            {
                let entry = &mut boxes[record_of[visit as usize] as usize];
                if !entry.is_inline() {
                    entry.item = OptIndex::from_index(at);
                }
            }
        }
        for (at, slot) in order.slots().iter().enumerate() {
            if let Some(&visit) = index.get(&slot.node) {
                boxes[record_of[visit as usize] as usize].scroll = OptIndex::from_index(at);
            }
        }
        for (at, _) in &mut generated {
            *at = record_of[*at as usize];
        }
        generated.sort_unstable_by_key(|&(at, _)| at);
        Arc::new(BoxTree { boxes, generated })
    }
}

pub struct BoxRects<'a> {
    order: &'a PaintOrder,
    ratio: f32,
    offset_of: &'a OffsetSource<'a>,
    sampled: SampledSpaces,
}

impl std::fmt::Debug for BoxRects<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("BoxRects").finish_non_exhaustive()
    }
}

impl<'a> BoxRects<'a> {
    pub(super) fn new(
        order: &'a PaintOrder,
        ratio: f32,
        offset_of: &'a OffsetSource<'a>,
        animation_now: Option<f64>,
    ) -> Self {
        let wrapped = wrapped_offsets(offset_of);
        let sampled = order.sample_spaces(animation_now, ratio, &wrapped);
        Self {
            order,
            ratio,
            offset_of,
            sampled,
        }
    }

    #[must_use]
    pub fn rect(&self, index: usize) -> Option<Rect<f32>> {
        let tree = self.order.box_tree.as_ref()?;
        let item = &self.order.items()[tree.boxes.get(index)?.item.get()?];
        let corners = item_corners(item.transform, item.size, &self.order.matrices)?;
        let wrapped = wrapped_offsets(self.offset_of);
        let map = self
            .sampled
            .spaces(self.order, self.ratio, &wrapped)
            .css(item.space.get_u32());
        let (mut min, mut max) = (
            Point::new(f64::INFINITY, f64::INFINITY),
            Point::new(f64::NEG_INFINITY, f64::NEG_INFINITY),
        );
        for corner in corners {
            let mapped = map * Point::new(f64::from(corner.x), f64::from(corner.y));
            min = Point::new(min.x.min(mapped.x), min.y.min(mapped.y));
            max = Point::new(max.x.max(mapped.x), max.y.max(mapped.y));
        }
        #[allow(clippy::cast_possible_truncation, reason = "CSS px fit f32")]
        let rect = Rect::new(
            Point2D::new(min.x as f32, min.y as f32),
            Size2D::new((max.x - min.x) as f32, (max.y - min.y) as f32),
        );
        (rect.origin.x.is_finite()
            && rect.origin.y.is_finite()
            && rect.size.width.is_finite()
            && rect.size.height.is_finite())
        .then_some(rect)
    }
}
