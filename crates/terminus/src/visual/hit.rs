//! Hit testing: reverse paint order over the built [`PaintOrder`], with
//! spatial AABB chunk culling, cached space/transform inverses, and CSS
//! `clip-path` containment (W3C CSS Masking Level 1 §6.1).
//!
//! Every query here is a pure read of the frame's self-contained geometry
//! snapshot — no style flush, no layout, no rebuild. Freshness policy lives
//! with the callers: painting demands [`PaintOrder::assert_visually_fresh`],
//! while the document-level hit queries answer from whatever frame is
//! retained and simply skip items whose node is no longer live, because
//! "input arrived between a removal and its repaint" is a normal transient
//! state, not a bug.
//!
//! Skipping per item is enough because a [`NodeId`] is never reissued: an id
//! the frame still names either resolves to the node it was drawn for, or to
//! nothing at all. It can never resolve to a stranger, so a removal anywhere
//! in the tree no longer has to blank every query in it.

use std::ops::ControlFlow;

use euclid::default::{Point2D, Rect, Transform3D, Vector2D};
use smallvec::SmallVec;

use super::{
    HitChunk, HitTarget, ItemTransform, PaintItem, PaintItemKind, PaintOrder, ScrollSlot,
    SpaceSamples, geometry,
};
use crate::kurbo::{Affine, Point};
use crate::tree::document::{Document, NodeId};

pub(crate) type OffsetSource<'a> = dyn Fn(&ScrollSlot) -> Option<Vector2D<f32>> + 'a;

const HIT_CHUNK_ITEMS: usize = 32;
const MAX_CHUNK_GAP: usize = 4;

impl HitChunk {
    #[inline]
    pub(crate) fn contains(&self, point: Point2D<f32>) -> bool {
        point.x >= self.min_x
            && point.x <= self.max_x
            && point.y >= self.min_y
            && point.y <= self.max_y
    }
}

#[derive(Clone, Copy)]
enum CachedInverse<T> {
    Uncomputed,
    Singular,
    Invertible(T),
}

pub(crate) struct HitContext<'a> {
    samples: &'a SpaceSamples<'a>,
    space_inverses: SmallVec<[CachedInverse<Affine>; 16]>,
    matrix_inverses: SmallVec<[CachedInverse<Transform3D<f32>>; 16]>,
}

impl<'a> HitContext<'a> {
    pub(crate) fn new(samples: &'a SpaceSamples<'a>) -> Self {
        Self {
            samples,
            space_inverses: SmallVec::new(),
            matrix_inverses: SmallVec::new(),
        }
    }

    pub(crate) fn unmap_space(
        &mut self,
        space: Option<u32>,
        point: Point2D<f32>,
    ) -> Option<Point2D<f32>> {
        let Some(index) = space else {
            return Some(point);
        };
        let idx = index as usize;
        if idx >= self.space_inverses.len() {
            self.space_inverses
                .resize(idx + 1, CachedInverse::Uncomputed);
        }
        let inverse = match self.space_inverses[idx] {
            CachedInverse::Invertible(inv) => inv,
            CachedInverse::Singular => return None,
            CachedInverse::Uncomputed => {
                let map = self.samples.css(Some(index));
                let Some(inv) = invert_affine(map) else {
                    self.space_inverses[idx] = CachedInverse::Singular;
                    return None;
                };
                self.space_inverses[idx] = CachedInverse::Invertible(inv);
                inv
            }
        };
        let unmoved = inverse * Point::new(f64::from(point.x), f64::from(point.y));
        #[allow(clippy::cast_possible_truncation, reason = "CSS px fit f32")]
        Some(Point2D::new(unmoved.x as f32, unmoved.y as f32))
    }

    fn unmap_transform(
        &mut self,
        transform: ItemTransform,
        matrices: &[Transform3D<f32>],
        unmoved: Point2D<f32>,
    ) -> Option<Point2D<f32>> {
        match transform {
            ItemTransform::Translate(offset) => {
                if offset.x == 0.0 && offset.y == 0.0 {
                    return Some(unmoved);
                }
                if offset.x.is_finite() && offset.y.is_finite() {
                    Some(Point2D::new(unmoved.x - offset.x, unmoved.y - offset.y))
                } else {
                    None
                }
            }
            ItemTransform::Matrix(index) => {
                let idx = index as usize;
                if idx >= self.matrix_inverses.len() {
                    self.matrix_inverses
                        .resize(idx + 1, CachedInverse::Uncomputed);
                }
                let inverse = match self.matrix_inverses[idx] {
                    CachedInverse::Invertible(inv) => inv,
                    CachedInverse::Singular => return None,
                    CachedInverse::Uncomputed => {
                        let Some(inv) = matrices[idx].inverse() else {
                            self.matrix_inverses[idx] = CachedInverse::Singular;
                            return None;
                        };
                        self.matrix_inverses[idx] = CachedInverse::Invertible(inv);
                        inv
                    }
                };
                inverse.transform_point2d(unmoved)
            }
        }
    }
}

#[derive(Clone, Copy)]
enum ItemSpaceBounds {
    Empty,
    Bounded {
        min_x: f32,
        min_y: f32,
        max_x: f32,
        max_y: f32,
    },
    Unbounded,
}

fn item_space_bounds(item: &PaintItem, matrices: &[Transform3D<f32>]) -> ItemSpaceBounds {
    if !item.hit_testable || item.size.width <= 0.0 || item.size.height <= 0.0 {
        return ItemSpaceBounds::Empty;
    }
    if !item.size.width.is_finite() || !item.size.height.is_finite() {
        return ItemSpaceBounds::Unbounded;
    }
    match item.transform {
        ItemTransform::Translate(offset) => {
            if !offset.x.is_finite() || !offset.y.is_finite() {
                return ItemSpaceBounds::Unbounded;
            }
            let max_x = offset.x + item.size.width;
            let max_y = offset.y + item.size.height;
            if !max_x.is_finite() || !max_y.is_finite() {
                return ItemSpaceBounds::Unbounded;
            }
            ItemSpaceBounds::Bounded {
                min_x: offset.x,
                min_y: offset.y,
                max_x,
                max_y,
            }
        }
        ItemTransform::Matrix(index) => {
            let m = matrices[index as usize];
            let corners = [
                (0.0, 0.0),
                (item.size.width, 0.0),
                (0.0, item.size.height),
                (item.size.width, item.size.height),
            ];
            let mut min_x = f32::INFINITY;
            let mut min_y = f32::INFINITY;
            let mut max_x = f32::NEG_INFINITY;
            let mut max_y = f32::NEG_INFINITY;
            for (cx, cy) in corners {
                // If homogeneous w <= 0 at any corner, the projected quad crosses
                // the camera plane and is not bounded by the 4 projected corners.
                let hw = cx * m.m14 + cy * m.m24 + m.m44;
                if !hw.is_finite() || hw <= 1e-5 {
                    return ItemSpaceBounds::Unbounded;
                }
                let Some(mapped) = m.transform_point2d(Point2D::new(cx, cy)) else {
                    return ItemSpaceBounds::Unbounded;
                };
                if !mapped.x.is_finite() || !mapped.y.is_finite() {
                    return ItemSpaceBounds::Unbounded;
                }
                min_x = min_x.min(mapped.x);
                min_y = min_y.min(mapped.y);
                max_x = max_x.max(mapped.x);
                max_y = max_y.max(mapped.y);
            }
            ItemSpaceBounds::Bounded {
                min_x,
                min_y,
                max_x,
                max_y,
            }
        }
    }
}

fn finalize_chunk(mut chunk: HitChunk) -> HitChunk {
    if !chunk.unbounded {
        let pad_x = 1e-3_f32.max(chunk.min_x.abs().max(chunk.max_x.abs()) * 1e-5);
        let pad_y = 1e-3_f32.max(chunk.min_y.abs().max(chunk.max_y.abs()) * 1e-5);
        chunk.min_x -= pad_x;
        chunk.max_x += pad_x;
        chunk.min_y -= pad_y;
        chunk.max_y += pad_y;
        if !(chunk.min_x.is_finite()
            && chunk.max_x.is_finite()
            && chunk.min_y.is_finite()
            && chunk.max_y.is_finite())
        {
            chunk.unbounded = true;
        }
    }
    chunk
}

impl PaintOrder {
    pub(crate) fn assert_visually_fresh<T>(&self, document: &Document<T>) {
        assert!(
            self.commit_id == document.commit_id() && !document.visual_dirty(),
            "visually stale PaintOrder: the document mutated after this frame was built; \
             rebuild it through the document visual pipeline before painting",
        );
    }

    pub(crate) fn build_hit_chunks(&mut self) {
        self.hit_chunks.clear();
        self.chunks_built = true;
        let floor = self.inert_floor.unwrap_or(0);
        let items = &self.items[floor..];
        let mut active: Option<(HitChunk, usize)> = None;

        for (idx, item) in items.iter().enumerate() {
            let bounds = item_space_bounds(item, &self.matrices);
            if matches!(bounds, ItemSpaceBounds::Empty) {
                continue;
            }
            let idx_u32 = u32::try_from(idx).expect("a frame cannot hold 2^32 items");
            let end_u32 = idx_u32 + 1;
            let can_extend = active.as_ref().is_some_and(|(chunk, count)| {
                chunk.space == item.space
                    && *count < HIT_CHUNK_ITEMS
                    && idx - chunk.end as usize <= MAX_CHUNK_GAP
            });
            if can_extend {
                let (chunk, count) = active.as_mut().expect("checked above");
                chunk.end = end_u32;
                *count += 1;
                match bounds {
                    ItemSpaceBounds::Empty => unreachable!(),
                    ItemSpaceBounds::Unbounded => chunk.unbounded = true,
                    ItemSpaceBounds::Bounded {
                        min_x,
                        min_y,
                        max_x,
                        max_y,
                    } => {
                        chunk.min_x = chunk.min_x.min(min_x);
                        chunk.min_y = chunk.min_y.min(min_y);
                        chunk.max_x = chunk.max_x.max(max_x);
                        chunk.max_y = chunk.max_y.max(max_y);
                    }
                }
            } else {
                if let Some((chunk, _)) = active.take() {
                    self.hit_chunks.push(finalize_chunk(chunk));
                }
                let (min_x, min_y, max_x, max_y, unbounded) = match bounds {
                    ItemSpaceBounds::Empty => unreachable!(),
                    ItemSpaceBounds::Unbounded => (0.0, 0.0, 0.0, 0.0, true),
                    ItemSpaceBounds::Bounded {
                        min_x,
                        min_y,
                        max_x,
                        max_y,
                    } => (min_x, min_y, max_x, max_y, false),
                };
                active = Some((
                    HitChunk {
                        start: idx_u32,
                        end: end_u32,
                        space: item.space,
                        min_x,
                        min_y,
                        max_x,
                        max_y,
                        unbounded,
                    },
                    1,
                ));
            }
        }
        if let Some((chunk, _)) = active.take() {
            self.hit_chunks.push(finalize_chunk(chunk));
        }
    }

    #[must_use]
    pub(crate) fn elements_at<T>(
        &self,
        document: &Document<T>,
        point: Point2D<f32>,
        offsets: &OffsetSource<'_>,
        ratio: f32,
    ) -> Vec<NodeId> {
        let animations = self.sample_animations(None, offsets);
        let stickies = self.sample_stickies(ratio, offsets);
        let anchored = self.sample_anchored(&animations, &stickies, ratio, offsets);
        let samples = self.space_samples(&animations, &stickies, &anchored, ratio, offsets);
        let mut ctx = HitContext::new(&samples);
        self.elements_at_with_ctx(document, point, &mut ctx)
    }

    #[must_use]
    pub(crate) fn elements_at_points<T>(
        &self,
        document: &Document<T>,
        points: &[Point2D<f32>],
        offsets: &OffsetSource<'_>,
        ratio: f32,
    ) -> Vec<Vec<NodeId>> {
        if points.is_empty() {
            return Vec::new();
        }
        let animations = self.sample_animations(None, offsets);
        let stickies = self.sample_stickies(ratio, offsets);
        let anchored = self.sample_anchored(&animations, &stickies, ratio, offsets);
        let samples = self.space_samples(&animations, &stickies, &anchored, ratio, offsets);
        let mut ctx = HitContext::new(&samples);
        points
            .iter()
            .map(|&point| self.elements_at_with_ctx(document, point, &mut ctx))
            .collect()
    }

    fn elements_at_with_ctx<T>(
        &self,
        document: &Document<T>,
        point: Point2D<f32>,
        ctx: &mut HitContext<'_>,
    ) -> Vec<NodeId> {
        let mut elements = Vec::new();
        self.for_each_hit(point, ctx, |_, node| {
            if document.contains_node(node) {
                let target = document.hit_target(node);
                if !elements.contains(&target) {
                    elements.push(target);
                }
            }
            ControlFlow::Continue(())
        });
        elements
    }

    #[must_use]
    pub(crate) fn first_element_at<T>(
        &self,
        document: &Document<T>,
        point: Point2D<f32>,
        offsets: &OffsetSource<'_>,
        ratio: f32,
    ) -> Option<NodeId> {
        let animations = self.sample_animations(None, offsets);
        let stickies = self.sample_stickies(ratio, offsets);
        let anchored = self.sample_anchored(&animations, &stickies, ratio, offsets);
        let samples = self.space_samples(&animations, &stickies, &anchored, ratio, offsets);
        let mut ctx = HitContext::new(&samples);
        let mut hit = None;
        self.for_each_hit(point, &mut ctx, |_, node| {
            if document.contains_node(node) {
                hit = Some(document.hit_target(node));
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        });
        hit
    }

    pub(crate) fn first_raw_hit_at(
        &self,
        point: Point2D<f32>,
        samples: &SpaceSamples<'_>,
    ) -> Option<HitTarget> {
        let mut ctx = HitContext::new(samples);
        let mut hit = None;
        self.for_each_hit(point, &mut ctx, |item, node| {
            hit = Some(HitTarget {
                node,
                scroll: item.slot,
            });
            ControlFlow::Break(())
        });
        hit
    }

    pub(crate) fn first_raw_hit_with_seams(
        &self,
        point: Point2D<f32>,
        samples: &SpaceSamples<'_>,
        seams: &[(u32, SpaceSamples<'_>)],
    ) -> Option<HitTarget> {
        let mut base_ctx = HitContext::new(samples);
        let mut seam_ctxs: SmallVec<[(u32, HitContext<'_>); 2]> = seams
            .iter()
            .map(|(slot, seam)| (*slot, HitContext::new(seam)))
            .collect();
        let items = self.hit_testable_items();
        if !self.chunks_built {
            return items.iter().rev().find_map(|item| {
                let node = self
                    .item_hit_in_ctx(item, point, &mut base_ctx)
                    .or_else(|| {
                        seam_ctxs
                            .iter_mut()
                            .filter(|(slot, _)| {
                                super::space::rides(&self.spaces, item.space, *slot)
                            })
                            .find_map(|(_, seam)| self.item_hit_in_ctx(item, point, seam))
                    })?;
                Some(HitTarget {
                    node,
                    scroll: item.slot,
                })
            });
        }
        for chunk in self.hit_chunks.iter().rev() {
            let base_point = base_ctx
                .unmap_space(chunk.space, point)
                .filter(|&p| chunk.unbounded || chunk.contains(p));
            let mut matching_seams: SmallVec<[usize; 2]> = SmallVec::new();
            for (seam_idx, (slot, seam_ctx)) in seam_ctxs.iter_mut().enumerate() {
                if super::space::rides(&self.spaces, chunk.space, *slot)
                    && seam_ctx
                        .unmap_space(chunk.space, point)
                        .is_some_and(|p| chunk.unbounded || chunk.contains(p))
                {
                    matching_seams.push(seam_idx);
                }
            }
            if base_point.is_none() && matching_seams.is_empty() {
                continue;
            }
            for item in items[chunk.start as usize..chunk.end as usize].iter().rev() {
                let mut node = base_point.and_then(|space_point| {
                    self.item_hit_in_space(item, point, space_point, &mut base_ctx)
                });
                if node.is_none() {
                    for &seam_idx in &matching_seams {
                        let (_, seam_ctx) = &mut seam_ctxs[seam_idx];
                        if let Some(hit) = self.item_hit_in_ctx(item, point, seam_ctx) {
                            node = Some(hit);
                            break;
                        }
                    }
                }
                if let Some(node) = node {
                    return Some(HitTarget {
                        node,
                        scroll: item.slot,
                    });
                }
            }
        }
        None
    }

    fn for_each_hit(
        &self,
        point: Point2D<f32>,
        ctx: &mut HitContext<'_>,
        mut visit: impl FnMut(&PaintItem, NodeId) -> ControlFlow<()>,
    ) {
        let items = self.hit_testable_items();
        if !self.chunks_built {
            for item in items.iter().rev() {
                if let Some(node) = self.item_hit_in_ctx(item, point, ctx)
                    && visit(item, node).is_break()
                {
                    return;
                }
            }
            return;
        }
        for chunk in self.hit_chunks.iter().rev() {
            let Some(space_point) = ctx.unmap_space(chunk.space, point) else {
                continue;
            };
            if !chunk.unbounded && !chunk.contains(space_point) {
                continue;
            }
            for item in items[chunk.start as usize..chunk.end as usize].iter().rev() {
                if let Some(node) = self.item_hit_in_space(item, point, space_point, ctx)
                    && visit(item, node).is_break()
                {
                    return;
                }
            }
        }
    }

    #[cfg(test)]
    pub(super) fn item_hit(
        &self,
        item: &PaintItem,
        point: Point2D<f32>,
        samples: &SpaceSamples<'_>,
    ) -> Option<NodeId> {
        let mut ctx = HitContext::new(samples);
        self.item_hit_in_ctx(item, point, &mut ctx)
    }

    fn item_hit_in_ctx(
        &self,
        item: &PaintItem,
        point: Point2D<f32>,
        ctx: &mut HitContext<'_>,
    ) -> Option<NodeId> {
        if !item.hit_testable {
            return None;
        }
        let space_point = ctx.unmap_space(item.space, point)?;
        self.item_hit_in_space(item, point, space_point, ctx)
    }

    fn item_hit_in_space(
        &self,
        item: &PaintItem,
        point: Point2D<f32>,
        space_point: Point2D<f32>,
        ctx: &mut HitContext<'_>,
    ) -> Option<NodeId> {
        if !item.hit_testable {
            return None;
        }
        let local = ctx.unmap_transform(item.transform, &self.matrices, space_point)?;
        if !(local.x >= 0.0
            && local.y >= 0.0
            && local.x < item.size.width
            && local.y < item.size.height)
        {
            return None;
        }
        if !item.radii.is_zero()
            && !geometry::rounded_rect_contains(Rect::from_size(item.size), &item.radii, local)
        {
            return None;
        }
        if !self.point_passes_clips(item.clip, point, ctx) {
            return None;
        }
        if !self.point_passes_clip_paths(item.clip_path, point, ctx) {
            return None;
        }
        Some(match item.kind {
            PaintItemKind::ElementBox | PaintItemKind::InlineFragment { .. } => item.node,
            PaintItemKind::TextRun { element } | PaintItemKind::Backdrop { element } => element,
            PaintItemKind::Svg { root, .. } => root,
        })
    }

    fn point_passes_clips(
        &self,
        mut clip: Option<usize>,
        point: Point2D<f32>,
        ctx: &mut HitContext<'_>,
    ) -> bool {
        while let Some(index) = clip {
            let node = &self.clips[index];
            let Some(unmoved) = ctx.unmap_space(node.space, point) else {
                return false;
            };
            let Some(local) = ctx.unmap_transform(node.transform, &self.matrices, unmoved) else {
                return false;
            };
            if !geometry::rounded_rect_contains(node.rect, &node.radii, local) {
                return false;
            }
            clip = node.parent;
        }
        true
    }

    fn point_passes_clip_paths(
        &self,
        mut clip_path: Option<u32>,
        point: Point2D<f32>,
        ctx: &mut HitContext<'_>,
    ) -> bool {
        while let Some(index) = clip_path {
            let node = &self.clip_paths[index as usize];
            let Some(unmoved) = ctx.unmap_space(node.space, point) else {
                return false;
            };
            let Some(local) = ctx.unmap_transform(node.transform, &self.matrices, unmoved) else {
                return false;
            };
            let pt = Point::new(f64::from(local.x), f64::from(local.y));
            let margin = 1e-4;
            if !(pt.x >= node.bounds.x0 - margin
                && pt.x <= node.bounds.x1 + margin
                && pt.y >= node.bounds.y0 - margin
                && pt.y <= node.bounds.y1 + margin)
            {
                return false;
            }
            if !node.shape.contains(pt, node.fill) {
                return false;
            }
            clip_path = node.parent;
        }
        true
    }
}

fn invert_affine(map: Affine) -> Option<Affine> {
    if map.determinant().abs() < f64::EPSILON {
        return None;
    }
    Some(map.inverse())
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use euclid::default::{Point2D, Size2D, Transform3D, Vector2D};

    use super::*;
    use crate::kurbo::{BezPath, Rect, Shape as _};
    use crate::paint::shape::BoxShape;
    use crate::peniko::Fill;
    use crate::scroll::{CaptureAxes, ScrollAxes};
    use crate::tree::document::DOCUMENT_ELEMENT_NODE_ID;
    use crate::visual::{
        AnimationSamples, ClipPathNode, CornerRadii, PaintItem, PaintItemKind, PaintOrder,
        ScrollSlot, SnapSlot, Space, SpaceKind, StickySamples,
    };

    fn make_item(x: f32, y: f32, space: Option<u32>, hit_testable: bool) -> PaintItem {
        PaintItem {
            node: DOCUMENT_ELEMENT_NODE_ID,
            kind: PaintItemKind::ElementBox,
            transform: ItemTransform::Translate(Vector2D::new(x, y)),
            clip: None,
            clip_path: None,
            size: Size2D::new(20.0, 20.0),
            radii: CornerRadii::ZERO,
            hit_testable,
            slot: None,
            space,
        }
    }

    #[test]
    fn spatial_chunks_split_at_32_items_space_changes_and_large_dead_gaps() {
        let mut order = PaintOrder::empty();
        // 70 hit-testable items in space None -> 3 chunks (32, 32, 6)
        for i in 0_u16..70 {
            order
                .items
                .push(make_item(f32::from(i) * 25.0, 0.0, None, true));
        }
        // Large gap of 10 non-hit-testable items -> closes chunk and skips them
        for _ in 0..10 {
            order.items.push(make_item(0.0, 0.0, None, false));
        }
        // 2 items in space None (after gap) + 2 items in space Some(0)
        order.items.push(make_item(0.0, 50.0, None, true));
        order.items.push(make_item(25.0, 50.0, None, true));
        order.items.push(make_item(0.0, 100.0, Some(0), true));
        order.items.push(make_item(25.0, 100.0, Some(0), true));
        order.build_hit_chunks();

        assert_eq!(order.hit_chunks.len(), 5);
        assert_eq!(
            (order.hit_chunks[0].start, order.hit_chunks[0].end),
            (0, 32)
        );
        assert_eq!(
            (order.hit_chunks[1].start, order.hit_chunks[1].end),
            (32, 64)
        );
        assert_eq!(
            (order.hit_chunks[2].start, order.hit_chunks[2].end),
            (64, 70)
        );
        assert_eq!(
            (order.hit_chunks[3].start, order.hit_chunks[3].end),
            (80, 82)
        );
        assert_eq!(
            (order.hit_chunks[4].start, order.hit_chunks[4].end),
            (82, 84)
        );
        assert_eq!(order.hit_chunks[3].space, None);
        assert_eq!(order.hit_chunks[4].space, Some(0));
    }

    #[test]
    fn projective_w_crossing_zero_marks_chunk_unbounded_without_false_cull() {
        let mut order = PaintOrder::empty();
        // Perspective matrix where corner (100, 0) has w <= 0 while (0, 0) has w = 1.
        let m = Transform3D::new(
            1.0, 0.0, 0.0, -0.02, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
        );
        order.matrices.push(m);
        order.items.push(PaintItem {
            node: DOCUMENT_ELEMENT_NODE_ID,
            kind: PaintItemKind::ElementBox,
            transform: ItemTransform::Matrix(0),
            clip: None,
            clip_path: None,
            size: Size2D::new(100.0, 40.0),
            radii: CornerRadii::ZERO,
            hit_testable: true,
            slot: None,
            space: None,
        });
        order.build_hit_chunks();
        assert_eq!(order.hit_chunks.len(), 1);
        assert!(order.hit_chunks[0].unbounded);

        let animations = AnimationSamples::default();
        let stickies = StickySamples::default();
        let anchored = smallvec::SmallVec::new_const();
        let samples = order.space_samples(&animations, &stickies, &anchored, 1.0, &|_| None);
        let hit = order.first_raw_hit_at(Point2D::new(10.0, 10.0), &samples);
        assert!(hit.is_some());
    }

    #[test]
    fn clip_path_node_enforces_polygon_evenodd_hole_and_space_cache() {
        let mut order = PaintOrder::empty();
        order.spaces.push(Space {
            parent: None,
            kind: SpaceKind::Scroll(0),
        });
        order.slots.push(ScrollSlot {
            node: DOCUMENT_ELEMENT_NODE_ID,
            parent: None,
            user_scrollable: ScrollAxes::default(),
            chains: ScrollAxes::default(),
            bounce: ScrollAxes::default(),
            circular: ScrollAxes::default(),
            capture: CaptureAxes::default(),
            snap: SnapSlot::default(),
            offset: Vector2D::new(0.0, 20.0),
            max_offset: Vector2D::new(0.0, 200.0),
            scrollport: Size2D::new(100.0, 100.0),
            viewport_axes: [Vector2D::new(1.0, 0.0), Vector2D::new(0.0, 1.0)],
            request: None,
            anchor_shift: Vector2D::zero(),
            reach: Vector2D::zero(),
        });

        let mut star = BezPath::new();
        star.move_to((50.0, 5.0));
        star.line_to((20.0, 95.0));
        star.line_to((95.0, 35.0));
        star.line_to((5.0, 35.0));
        star.line_to((80.0, 95.0));
        star.close_path();

        order.clip_paths.push(ClipPathNode {
            parent: None,
            transform: ItemTransform::Translate(Vector2D::zero()),
            space: Some(0),
            bounds: star.bounding_box(),
            shape: BoxShape::Path(star),
            fill: Fill::EvenOdd,
        });
        order.items.push(PaintItem {
            node: DOCUMENT_ELEMENT_NODE_ID,
            kind: PaintItemKind::ElementBox,
            transform: ItemTransform::Translate(Vector2D::zero()),
            clip: None,
            clip_path: Some(0),
            size: Size2D::new(100.0, 100.0),
            radii: CornerRadii::ZERO,
            hit_testable: true,
            slot: Some(0),
            space: Some(0),
        });
        order.build_hit_chunks();

        let animations = AnimationSamples::default();
        let stickies = StickySamples::default();
        let anchored = smallvec::SmallVec::new_const();
        let samples = order.space_samples(&animations, &stickies, &anchored, 1.0, &|_| None);

        // With scroll y=20, local (50, 50) maps to screen (50, 30) -> inside evenodd hole -> miss!
        assert!(
            order
                .first_raw_hit_at(Point2D::new(50.0, 30.0), &samples)
                .is_none()
        );
        // Local (50, 18) maps to screen (50, -2) -> inside top star tip -> hit!
        assert!(
            order
                .first_raw_hit_at(Point2D::new(50.0, -2.0), &samples)
                .is_some()
        );
        // Verify Rect helper coverage too.
        let _ = Rect::ZERO;
    }
}
