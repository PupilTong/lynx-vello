//! The `content-visibility: auto` rendering update
//! ([css-contain-2 §4.1](https://drafts.csswg.org/css-contain-2/#relevant-to-the-user)):
//! which `auto` boxes are relevant to the user, decided inside the commit
//! that draws them.
//!
//! The spec's margin around the viewport is implementation-defined. Here it
//! starts at the painter's encode window, the region the walk's culling
//! admits and the compositor may scroll to without a new commit. Choosing the
//! same region twice makes "an `auto` box is relevant wherever its contents
//! could reach the scene" true by construction rather than by agreement: the
//! test is [`CullPlan::admits_auto_box`], the call the walk makes for its own
//! first cull test. The region is then stretched toward where each container
//! is going (a pending programmatic scroll, a fling's remaining travel). The
//! stretch only grows the region, so the sentence above still holds, and a
//! fling's landing is decided relevant early enough that the boxes it is
//! about to show have their real sizes before it gets there.
//!
//! The element's own border box is the right box to ask about, because
//! `content-visibility: auto` implies `contain: paint`. Anything the test
//! cannot decide counts as relevant: skipping needs a proof; painting does
//! not.
//!
//! Every `auto` element the build reached is asked, deliberately not every
//! one with a paint item: a `visibility: hidden` element emits no item, yet
//! relevance is a geometric fact that decides whether its contents, which may
//! be visible, are skipped. So the builder records an
//! [`AutoBox`](crate::visual::AutoBox) before it decides whether to emit an
//! item.
//!
//! Of the spec's other conditions only the top layer and the focused editing
//! host exist here, and their clauses sit beside the geometric test.
//! Non-editing focus, selection and view transitions do not exist in
//! `terminus`; when one arrives it belongs beside the geometric test in
//! [`Document::determine_relevance`], never instead of it.
//!
//! A pass that flips nothing ends the render, so an idle document builds once, and so does a
//! pass whose flips are all of boxes skipping cannot change (sized by their own containment,
//! empty, clipped: `skipping_moves_nothing`), which queue their changes and invalidate nothing.
//! A reveal moves every box after it, so a later pass asks the skipped boxes again, but nothing
//! this render revealed or newly skipped is asked again ([`Freshness`]): each bit moves at most
//! once per commit and the loop ends. [`RELEVANCE_PASSES`] caps the builds; a frame published at
//! the cap says so ([`Document::relevance_pending`]) and the next frame tick continues, as HTML's
//! rendering update lets a determination "take[s] effect at the next rendering opportunity".
//!
//! The `contentvisibilityautostatechange` event (§4.4) reports a change in
//! skipping, not in relevance, which makes the spec's initial state fall out
//! rather than need a rule of its own: an undetermined box skips. The changes
//! are queued for the host and never delivered inside the commit that
//! produced them, because the spec dispatches the event "by posting a task".

use seldon::style::containment::effective_containment;
use seldon::style::{Contain, MaxSize, Overflow, StyleSize};
use smallvec::SmallVec;

use crate::layout::relevance::{Freshness, Relevance};
use crate::layout::{DisplayMode, StyleView, lays_out_as_empty_leaf};
use crate::paint::walker::CullPlan;
use crate::tree::document::{Document, NodeId, NodeSlot, TreeArenas};
use crate::visual::{AutoBox, PaintOrder};

pub(crate) const RELEVANCE_PASSES: u32 = 4;

const CONTENT_VISIBILITY_AUTO_STATE_CHANGE: &str = "contentvisibilityautostatechange";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentVisibilityChange {
    pub node: NodeId,
    pub skipped: bool,
}

#[derive(Debug, Default)]
pub(crate) struct RelevanceScratch {
    plan: CullPlan,
    flips: Vec<NodeId>,
    focused_ancestors: SmallVec<[NodeId; 16]>,
}

impl<T: Sync> Document<T> {
    pub(crate) fn determine_relevance(
        &mut self,
        scratch: &mut RelevanceScratch,
        frame: &PaintOrder,
    ) -> bool {
        if frame.auto_boxes().is_empty() {
            return false;
        }
        scratch.plan.resolve_for_relevance(self, frame);
        self.populate_focused_ancestors(scratch);
        scratch.flips.clear();
        for auto in frame.auto_boxes() {
            let Some(slot) = self.slot(auto.node) else {
                continue;
            };
            let freshness = self.arenas().relevance_freshness(slot);
            if freshness == Freshness::Final {
                continue;
            }
            let relevant = self.is_relevant(&scratch.plan, frame, auto, &scratch.focused_ancestors);
            if freshness == Freshness::Revealable && !relevant {
                continue;
            }
            let state = Relevance::of(relevant);
            if self.arenas_mut().determine_relevance(slot, state) {
                if !skipping_moves_nothing(self.arenas(), slot) {
                    scratch.flips.push(auto.node);
                }
                self.content_visibility_changes
                    .push(ContentVisibilityChange {
                        node: auto.node,
                        skipped: state.skips(),
                    });
            }
        }
        if scratch.flips.is_empty() {
            return false;
        }
        for &node in &scratch.flips {
            self.invalidate_layout(node);
        }
        true
    }

    pub(crate) fn relevance_pending(
        &mut self,
        scratch: &mut RelevanceScratch,
        frame: &PaintOrder,
    ) -> bool {
        if frame.auto_boxes().is_empty() {
            return false;
        }
        scratch.plan.resolve_for_relevance(self, frame);
        self.populate_focused_ancestors(scratch);
        frame.auto_boxes().iter().any(|auto| {
            self.slot(auto.node).is_some_and(|slot| {
                self.arenas().relevance_freshness(slot) != Freshness::Final
                    && self.arenas().relevance(slot).skips()
                    && self.is_relevant(&scratch.plan, frame, auto, &scratch.focused_ancestors)
            })
        })
    }

    fn populate_focused_ancestors(&self, scratch: &mut RelevanceScratch) {
        scratch.focused_ancestors.clear();
        let mut current = self.focused().and_then(|focused| self.get(focused));
        while let Some(node) = current {
            scratch.focused_ancestors.push(node.id());
            current = node.flat_parent();
        }
    }

    fn is_relevant(
        &self,
        plan: &CullPlan,
        frame: &PaintOrder,
        auto: &AutoBox,
        focused_ancestors: &[NodeId],
    ) -> bool {
        plan.admits_auto_box(frame, auto)
            || self.anchor_keeps_relevant(auto.node)
            || self.in_top_layer(auto.node)
            || focused_ancestors.contains(&auto.node)
    }

    pub(crate) fn settle_relevance(&mut self) {
        self.arenas_mut().settle_relevance();
    }
}

fn skipping_moves_nothing<T>(tree: &TreeArenas<T>, slot: NodeSlot) -> bool {
    let node = tree.at(slot);
    let Some(view) = StyleView::try_of(node) else {
        return false;
    };
    let style = view.values();
    let position = style.get_position();
    let auto = |size: &StyleSize| matches!(size, StyleSize::Auto);
    let floorless = |size: &StyleSize| match size {
        StyleSize::Auto => true,
        StyleSize::LengthPercentage(length) => length
            .0
            .to_length()
            .is_some_and(|length| length.px() == 0.0),
        _ => false,
    };
    !node.is_replaced()
        && !node.animates_transform()
        && matches!(
            view.display_mode(),
            DisplayMode::Flex | DisplayMode::Linear | DisplayMode::Relative
        )
        && lays_out_as_empty_leaf(tree, slot)
        && auto(&position.width)
        && auto(&position.height)
        && floorless(&position.min_width)
        && floorless(&position.min_height)
        && matches!(position.max_width, MaxSize::None)
        && matches!(position.max_height, MaxSize::None)
        && *style.get_overflow_x() == Overflow::Clip
        && *style.get_overflow_y() == Overflow::Clip
        && effective_containment(
            *style.get_contain(),
            *style.get_content_visibility(),
            false,
            *style.get_container_type(),
        )
        .contains(Contain::SIZE)
        && tree.committed_box(slot).remembered.is_empty()
}

impl<T> Document<T> {
    #[must_use]
    pub fn take_content_visibility_changes(&mut self) -> Vec<ContentVisibilityChange> {
        if self.content_visibility_changes.is_empty() {
            return Vec::new();
        }
        std::mem::take(&mut self.content_visibility_changes)
    }

    #[must_use]
    pub fn has_pending_content_visibility_changes(&self) -> bool {
        !self.content_visibility_changes.is_empty()
    }

    pub fn dispatch_content_visibility_changes(&mut self, timestamp: f64) {
        for change in self.take_content_visibility_changes() {
            self.dispatch_element_event(
                change.node,
                CONTENT_VISIBILITY_AUTO_STATE_CHANGE,
                &crate::event::EventDetail::ContentVisibility {
                    skipped: change.skipped,
                },
                true,
                false,
                timestamp,
            );
        }
    }
}
