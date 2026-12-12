//! Private document-owned scene builder.
//!
//! It reads computed styles and rounded layouts directly from the same
//! document, so viewport, scale, geometry, resources and scene construction
//! cannot be assembled from divergent owners. What it produces is an
//! immutable [`CommittedFrame`] behind an `Arc`: retained here for the
//! document's own hit queries, and published as-is to whichever thread
//! composites and routes input without the document.
//!
//! Deliberate v1 limits (the compatibility bar is behavioral, not
//! pixel-perfect; `docs/tracking/deviations.md` records the set):
//!
//! - `filter` and `backdrop-filter` are never exported as composite curves, so an animated one
//!   recommits and re-bakes every tick. The bakes share a device-pixel area budget: a group past it
//!   renders unblurred, and an element past it draws no backdrop, leaving the unfiltered one
//!   showing.
//! - `backdrop-filter` does not honor `will-change` Backdrop Roots (ruled). Its mirror edge mode
//!   applies at the element's axis-aligned device bounding box, which is what Chromium does, and
//!   items the walk culled are absent from the crop of an element straddling the viewport.
//! - A perspective-projected stacking context is baked flat and warped through its homography
//!   (`paint/plane.rs`, `render/warp.rs`), at most 4× the device pixel ratio and with no mip chain.
//!   A constant depth (`translateZ` under `perspective`) only scales and is painted as vectors.
//!   Without a texture (no GPU, past the shared filter area budget) it draws under one affine map
//!   agreeing with the projection at three border-box corners of its root; with a sticky or
//!   anchored box, or a scroll container that can move (its content overflows, it bounces or wraps,
//!   or it carries an offset, a request or an anchoring shift), inside it, each item draws under
//!   its own such map in viewport space. A plane is a Backdrop Root, and its root's own
//!   `backdrop-filter` draws through that three-corner map. Hit testing remains projectively exact.
//! - The planes of a 3D rendering context are ordered by depth without splitting
//!   (`visual/depth.rs`): the node of a range is a plane nothing crosses when one of the first
//!   eight is, so only planes that cross each other through their interiors are guessed, one
//!   painting entirely over the other by the side of the node's plane its centroid is on. A
//!   transform animation inside such a context ticks on the main thread.
//! - `background-clip: text` excludes decorations and descendant transforms.
//! - `text-shadow` paints no blur.
//! - `outline` paints a flush ring with its element, where CSS2 Appendix E would batch outlines
//!   atop the whole stacking context.
//! - `mask-composite` is ignored and luminance mode is treated as alpha.
//! - The grammar has no `image-orientation`; the embedder's resource system is expected to apply
//!   EXIF orientation before it reports natural size.
//! - An SVG image is baked into a texture at the destination's device size, so it is resampled
//!   where drawn at another size. Within it, groups with a `mask` are skipped, `filter`s draw
//!   unfiltered, patterns and nested `<image>`s paint nothing, and a `clipPath` with several
//!   children clips with their concatenation rather than their union (`docs/svg-dom-design.md`).

use std::sync::Arc;

use euclid::default::Size2D;

use crate::paint::display_list::DisplayList;
use crate::tree::document::Document;
use crate::visual::{CommittedFrame, PaintOrder};

#[derive(Default)]
pub(crate) struct FramePainter {
    scratch: crate::paint::walker::Scratch,
    build_scratch: crate::visual::BuildScratch,
    relevance_scratch: crate::visual::relevance::RelevanceScratch,
    frame: Option<Arc<CommittedFrame>>,
    retiring: Option<Arc<CommittedFrame>>,
    spare: crate::visual::FrameBuffers,
    spare_scenes: Vec<DisplayList>,
    spare_fragments: Vec<DisplayList>,
    spare_program: Vec<crate::paint::compose::ComposeOp>,
    spare_image_draws: Vec<crate::paint::compose::ImageDraw>,
    spare_vector_draws: Vec<crate::paint::compose::VectorDraw>,
    spare_filter_groups: Vec<crate::paint::compose::FilterGroup>,
    spare_composed: crate::visual::ComposedSlots,
    composed_marks: crate::visual::ComposedMarks,
    records_box_tree: bool,
}

impl std::fmt::Debug for FramePainter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FramePainter")
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy)]
pub(crate) struct CommitMeta {
    pub(crate) commit_id: u64,
    pub(crate) animations_active: bool,
    pub(crate) needs_main_ticks: bool,
    pub(crate) viewport: Size2D<f32>,
    pub(crate) device_pixel_ratio: f32,
}

impl FramePainter {
    pub(crate) fn paint<T>(
        &mut self,
        document: &Document<T>,
        frame: Arc<PaintOrder>,
        meta: CommitMeta,
    ) {
        let CommitMeta {
            commit_id,
            animations_active,
            needs_main_ticks,
            viewport,
            device_pixel_ratio,
        } = meta;
        let mut assembly = crate::paint::compose::ComposeAssembly::with_storage(
            std::mem::take(&mut self.spare_fragments),
            std::mem::take(&mut self.spare_program),
            std::mem::take(&mut self.spare_image_draws),
            std::mem::take(&mut self.spare_vector_draws),
            std::mem::take(&mut self.spare_filter_groups),
            std::mem::take(&mut self.spare_scenes),
        );
        crate::paint::walker::walk_compose(
            &mut assembly,
            &mut self.scratch,
            document,
            &frame,
            document.images(),
        );
        let paints_content = self.scratch.paints_content();
        let container_rects = crate::paint::walker::container_rects(
            &self.scratch,
            &frame,
            viewport,
            device_pixel_ratio,
        );
        let crate::paint::compose::Finished {
            fragments,
            program,
            image_draws,
            vector_draws,
            filter_groups,
            pool,
        } = assembly.finish();
        self.spare_scenes = pool;
        let mut composed = std::mem::take(&mut self.spare_composed);
        frame.mark_composed_spaces(
            &program,
            &filter_groups,
            &mut self.composed_marks,
            &mut composed,
        );
        let images_run = document.note_drawn_images(&vector_draws);
        let animations_active = animations_active || images_run;
        let needs_main_ticks = needs_main_ticks || images_run;
        let earliest_expiry = frame.earliest_expiry();
        let committed = Arc::new(CommittedFrame {
            order: frame,
            commit_id,
            presentation: crate::visual::frame::Presentation {
                fragments,
                program,
                image_draws,
                vector_draws,
                filter_groups,
                composed,
            },
            animations_active,
            needs_main_ticks,
            earliest_expiry,
            viewport,
            device_pixel_ratio,
            paints_content,
            container_rects,
        });
        if let Some(waiting) = self.retiring.take()
            && let Ok(inner) = Arc::try_unwrap(waiting)
        {
            self.reclaim(inner);
        }
        if let Some(retired) = self.frame.replace(committed) {
            match Arc::try_unwrap(retired) {
                Ok(inner) => self.reclaim(inner),
                Err(shared) => self.retiring = Some(shared),
            }
        }
    }

    fn reclaim(&mut self, inner: CommittedFrame) {
        if let Ok(order) = Arc::try_unwrap(inner.order) {
            self.spare = order.into_buffers();
        }
        let crate::visual::frame::Presentation {
            mut fragments,
            mut program,
            mut image_draws,
            mut vector_draws,
            mut filter_groups,
            mut composed,
        } = inner.presentation;
        for mut scene in fragments.drain(..) {
            scene.reset();
            self.spare_scenes.push(scene);
        }
        self.spare_fragments = fragments;
        program.clear();
        self.spare_program = program;
        image_draws.clear();
        self.spare_image_draws = image_draws;
        vector_draws.clear();
        self.spare_vector_draws = vector_draws;
        filter_groups.clear();
        self.spare_filter_groups = filter_groups;
        composed.clear();
        self.spare_composed = composed;
    }

    #[cfg(test)]
    pub(crate) fn storage_capacities(&self) -> ([usize; 8], Vec<usize>) {
        (self.spare.capacities(), self.build_scratch.capacities())
    }

    #[cfg(test)]
    pub(crate) fn hit_storage_capacities(&self) -> usize {
        self.spare.hit_capacities()
    }

    #[cfg(test)]
    pub(crate) fn plane_buffers(&self) -> usize {
        self.build_scratch.plane_buffers()
    }

    pub(crate) const fn records_box_tree(&self) -> bool {
        self.records_box_tree
    }

    pub(crate) fn set_records_box_tree(&mut self, recorded: bool) {
        self.records_box_tree = recorded;
    }

    pub(crate) fn take_build_scratch(&mut self) -> crate::visual::BuildScratch {
        std::mem::take(&mut self.build_scratch)
    }

    pub(crate) fn restore_build_scratch(&mut self, scratch: crate::visual::BuildScratch) {
        self.build_scratch = scratch;
    }

    pub(crate) fn take_spare_buffers(&mut self) -> crate::visual::FrameBuffers {
        std::mem::take(&mut self.spare)
    }

    pub(crate) fn restore_spare_buffers(&mut self, discarded: PaintOrder) {
        self.spare = discarded.into_buffers();
    }

    pub(crate) fn take_relevance_scratch(&mut self) -> crate::visual::relevance::RelevanceScratch {
        std::mem::take(&mut self.relevance_scratch)
    }

    pub(crate) fn restore_relevance_scratch(
        &mut self,
        scratch: crate::visual::relevance::RelevanceScratch,
    ) {
        self.relevance_scratch = scratch;
    }

    pub(crate) const fn frame(&self) -> Option<&Arc<CommittedFrame>> {
        self.frame.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::Arc;

    use crate::style::engine::StylesheetOrigin;
    use crate::tree::document::Document;

    #[test]
    fn a_failed_paint_cannot_leave_a_partial_frame_committed() {
        let mut document = Document::new(crate::tree::document::tests::device(), "page", ());
        document.add_stylesheet(
            "page { width: 10px; height: 10px; background-color: teal; }",
            StylesheetOrigin::Author,
        );
        let root = document.document_element().id();
        assert!(document.render(), "the first frame commits");
        let first = document.committed_frame().expect("a frame is retained");
        let stale = document.build_paint_order();

        document.set_inline_style(root, "display: none");
        document.layout();

        let mut painter = document.painter.take();
        let result = catch_unwind(AssertUnwindSafe(|| {
            painter.paint(
                &document,
                Arc::new(stale),
                super::CommitMeta {
                    commit_id: document.commit_id(),
                    animations_active: false,
                    needs_main_ticks: false,
                    viewport: document.viewport_size(),
                    device_pixel_ratio: 1.0,
                },
            );
        }));

        assert!(result.is_err(), "the stale frame must fail closed");
        assert_eq!(
            painter
                .frame()
                .map(|frame| frame.commit_id())
                .expect("the retained frame survives the failed paint"),
            first.commit_id(),
            "the failed paint left the previous commit in place"
        );
    }
}
