//! Hit testing: reverse paint order over the built [`PaintOrder`], with
//! CSS `clip-path` containment (W3C CSS Masking Level 1 §6.1).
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

use euclid::default::{Point2D, Rect, Vector2D};

use super::{
    ItemTransform, OptIndex, PaintItem, PaintItemKind, PaintOrder, ScrollSlot, SpaceSamples,
    geometry,
};
use crate::kurbo::{Affine, Point};
use crate::tree::document::{Document, NodeId};

pub(crate) type OffsetSource<'a> = dyn Fn(&ScrollSlot) -> Option<Vector2D<f32>> + 'a;

impl PaintOrder {
    pub(crate) fn assert_visually_fresh<T>(&self, document: &Document<T>) {
        assert!(
            self.commit_id == document.commit_id() && !document.visual_dirty(),
            "visually stale PaintOrder: the document mutated after this frame was built; \
             rebuild it through the document visual pipeline before painting",
        );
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
        let mut elements = Vec::new();
        for node in self.hits_at(document, point, &samples) {
            if !elements.contains(&node) {
                elements.push(node);
            }
        }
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
        self.hits_at(document, point, &samples).next()
    }

    fn hits_at<'frame, T>(
        &'frame self,
        document: &'frame Document<T>,
        point: Point2D<f32>,
        samples: &'frame SpaceSamples<'frame>,
    ) -> impl Iterator<Item = NodeId> + 'frame {
        self.hit_testable_items()
            .iter()
            .rev()
            .filter_map(move |item| self.item_hit(item, point, samples))
            .filter(move |&node| document.contains_node(node))
            .map(move |node| document.hit_target(node))
    }

    pub(super) fn item_hit(
        &self,
        item: &PaintItem,
        point: Point2D<f32>,
        samples: &SpaceSamples<'_>,
    ) -> Option<NodeId> {
        if !item.hit_testable {
            return None;
        }
        let local = self.unmap_node(item.space, item.transform, point, samples)?;
        if local.x >= item.size.width || local.y >= item.size.height {
            return None;
        }
        if !geometry::rounded_rect_contains(Rect::from_size(item.size), &item.radii, local) {
            return None;
        }
        if !self.point_passes_clips(item.clip.get(), point, samples) {
            return None;
        }
        if !self.point_passes_clip_paths(item.clip_path, point, samples) {
            return None;
        }
        Some(match item.kind {
            PaintItemKind::ElementBox | PaintItemKind::InlineFragment { .. } => item.node,
            PaintItemKind::TextRun { element } | PaintItemKind::Backdrop { element } => element,
            PaintItemKind::Svg { root, .. } => root,
        })
    }

    fn unmap_node(
        &self,
        space: Option<u32>,
        transform: ItemTransform,
        point: Point2D<f32>,
        samples: &SpaceSamples<'_>,
    ) -> Option<Point2D<f32>> {
        let unmoved = unmap(samples.css(space), point)?;
        self.matrix(transform).inverse()?.transform_point2d(unmoved)
    }

    fn point_passes_clips(
        &self,
        mut clip: Option<usize>,
        point: Point2D<f32>,
        samples: &SpaceSamples<'_>,
    ) -> bool {
        while let Some(index) = clip {
            let node = &self.clips[index];
            let Some(local) = self.unmap_node(node.space, node.transform, point, samples) else {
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
        mut clip_path: OptIndex,
        point: Point2D<f32>,
        samples: &SpaceSamples<'_>,
    ) -> bool {
        while let Some(index) = clip_path.get() {
            let node = &self.clip_paths[index];
            let Some(local) = self.unmap_node(node.space, node.transform, point, samples) else {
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

fn unmap(map: Affine, point: Point2D<f32>) -> Option<Point2D<f32>> {
    if map.determinant().abs() < f64::EPSILON {
        return None;
    }
    let unmoved = map.inverse() * Point::new(f64::from(point.x), f64::from(point.y));
    #[allow(clippy::cast_possible_truncation, reason = "CSS px fit f32")]
    Some(Point2D::new(unmoved.x as f32, unmoved.y as f32))
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use euclid::default::{Point2D, Size2D, Vector2D};

    use super::*;
    use crate::kurbo::{BezPath, Shape as _};
    use crate::paint::shape::BoxShape;
    use crate::peniko::Fill;
    use crate::scroll::{CaptureAxes, ScrollAxes};
    use crate::tree::document::DOCUMENT_ELEMENT_NODE_ID;
    use crate::visual::{
        AnimationSamples, ClipPathNode, CornerRadii, PaintItem, PaintItemKind, PaintOrder,
        ScrollSlot, SnapSlot, Space, SpaceKind, StickySamples,
    };

    #[test]
    fn paint_item_size_does_not_grow_past_112_bytes() {
        assert_eq!(std::mem::size_of::<OptIndex>(), 4);
        assert!(
            std::mem::size_of::<PaintItem>() <= 112,
            "PaintItem grew to {} bytes",
            std::mem::size_of::<PaintItem>(),
        );
        assert_eq!(OptIndex::NONE.get(), None);
        assert_eq!(OptIndex::from_option(None), OptIndex::NONE);
        assert_eq!(OptIndex::from_index(0).get(), Some(0));
        assert_eq!(OptIndex::from_option(Some(42)).get(), Some(42));
    }

    #[test]
    fn clip_path_node_enforces_polygon_evenodd_hole_and_space_unmap() {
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
            parent: OptIndex::NONE,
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
            clip: OptIndex::NONE,
            clip_path: OptIndex::from_index(0),
            size: Size2D::new(100.0, 100.0),
            radii: CornerRadii::ZERO,
            hit_testable: true,
            slot: Some(0),
            space: Some(0),
        });

        let animations = AnimationSamples::default();
        let stickies = StickySamples::default();
        let anchored = smallvec::SmallVec::new_const();
        let samples = order.space_samples(&animations, &stickies, &anchored, 1.0, &|_| None);

        assert!(
            order
                .item_hit(&order.items[0], Point2D::new(50.0, 30.0), &samples)
                .is_none()
        );
        assert!(
            order
                .item_hit(&order.items[0], Point2D::new(50.0, -2.0), &samples)
                .is_some()
        );
    }
}
