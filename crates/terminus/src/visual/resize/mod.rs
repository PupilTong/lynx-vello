//! W3C [Resize Observer](https://drafts.csswg.org/resize-observer-1/) as an
//! engine primitive: the observers a document holds, the spec's gather step
//! over them, and the broadcast loop that hands each observer's entries to
//! its handler.
//!
//! The rulings this primitive is built on (`docs/layout-observer-design.md`
//! §5):
//! - **Rust only.** The Lynx `layoutchange` adapter and a W3C-shaped MTS constructor are adapters
//!   over this primitive, not part of it.
//! - **Delivery is a posted entry, not the spec's in-rendering loop** (ruling 2). Entries are
//!   queued after the commit's layout and the host delivers them from a task of its own, so a
//!   handler's writes land in the next commit, which lays out and gathers again. No observation is
//!   ever held back for being shallower than one already delivered, so the depth filter, the
//!   skipped list and the loop error do not exist.
//! - **A handler per observer, as a trait object**, as the intersection primitive has (the user's
//!   `dyn` ruling of 2026-10-10): one document holds observers of any number of handler types and
//!   no host type is threaded through `Document<T>`.
//! - **Horizontal writing mode only**, because every box is laid out horizontally.
//!
//! A target under an ancestor that skips its contents is left alone: no
//! compare, no entry, `lastReportedSizes` unchanged, so a target that comes
//! back at the size it last reported queues nothing. This is Chromium's
//! (`ResizeObservation::ObservationSizeOutOfSync` returns false in a
//! display-locked subtree), so web-core on Chrome fires no `layoutchange` for
//! an item of a `content-visibility: auto` list while it is skipped.
//!
//! `lastReportedSizes` starts at `-1 × -1`, the spec's initial value, as in
//! Chromium and `WebKit`: no box has a negative size, so the first update
//! after `observe` reports every target once. It is set at gather rather than
//! at broadcast because the entry is built there.
//!
//! The stale bit is narrower than the intersection primitive's: it is set by
//! layout passes, not by every frame or scroll, because a scroll resizes no
//! box and a frame built without a layout pass has the same boxes as the
//! last one. No update runs before the first completed layout: a target read
//! before any pass has no box yet, and reporting that `0 × 0` would be an
//! entry the first layout immediately contradicts.
//!
//! Not in the primitive: SVG elements without a CSS box, scrollbar gutters
//! (no box here has a scrollbar that takes layout space) and vertical writing
//! modes. [`Document::take_resize_records`] is an engine addition; the spec's
//! IDL has no `takeRecords()`.

use std::num::NonZeroU32;

use euclid::default::{Point2D, Rect, Size2D};

use crate::layout::{DisplayMode, Layout, Size, StyleView, box_parent, skips_contents};
use crate::tree::document::{DOCUMENT_ELEMENT_NODE_ID, Document, NodeId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ResizeObserverId(NonZeroU32);

impl ResizeObserverId {
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ObservedBox {
    #[default]
    ContentBox,
    BorderBox,
    DevicePixelContentBox,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ResizeObserverEntry {
    pub target: NodeId,
    pub content_rect: Rect<f32>,
    pub border_box_size: Size<f32>,
    pub content_box_size: Size<f32>,
    pub device_pixel_content_box_size: Size<f32>,
}

pub trait ResizeEventHandler<T> {
    fn notify(
        &mut self,
        document: &mut Document<T>,
        observer: ResizeObserverId,
        entries: Vec<ResizeObserverEntry>,
    );

    fn bound_to(&self) -> Option<NodeId> {
        None
    }
}

const INITIAL_REPORTED: Size<f32> = Size::new(-1.0, -1.0);

#[derive(Debug)]
struct Registration {
    target: NodeId,
    box_kind: ObservedBox,
    last_reported: Size<f32>,
}

pub struct ResizeObserver<T> {
    id: ResizeObserverId,
    targets: Vec<Registration>,
    queue: Vec<ResizeObserverEntry>,
    bound_to: Option<NodeId>,
    handler: Option<Box<dyn ResizeEventHandler<T>>>,
}

impl<T> ResizeObserver<T> {
    #[must_use]
    pub const fn id(&self) -> ResizeObserverId {
        self.id
    }

    #[must_use]
    pub fn observed_box(&self, target: NodeId) -> Option<ObservedBox> {
        self.targets
            .iter()
            .find(|registration| registration.target == target)
            .map(|registration| registration.box_kind)
    }

    #[must_use]
    pub fn queued(&self) -> &[ResizeObserverEntry] {
        &self.queue
    }

    #[must_use]
    pub const fn bound_to(&self) -> Option<NodeId> {
        self.bound_to
    }

    #[must_use]
    pub fn handler(&self) -> Option<&dyn ResizeEventHandler<T>> {
        self.handler.as_deref()
    }

    #[must_use]
    pub fn handler_mut(&mut self) -> Option<&mut dyn ResizeEventHandler<T>> {
        match &mut self.handler {
            Some(handler) => Some(&mut **handler),
            None => None,
        }
    }
}

impl<T> std::fmt::Debug for ResizeObserver<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResizeObserver")
            .field("id", &self.id)
            .field("targets", &self.targets)
            .field("queue", &self.queue)
            .field("bound_to", &self.bound_to)
            .field("notifying", &self.handler.is_none())
            .finish_non_exhaustive()
    }
}

pub(crate) struct ResizeObservers<T> {
    observers: Vec<ResizeObserver<T>>,
    next: NonZeroU32,
    stale: bool,
}

impl<T> Default for ResizeObservers<T> {
    fn default() -> Self {
        Self {
            observers: Vec::new(),
            next: NonZeroU32::MIN,
            stale: false,
        }
    }
}

impl<T> ResizeObservers<T> {
    pub(crate) fn is_empty(&self) -> bool {
        self.observers.is_empty()
    }

    pub(crate) fn note_layout(&mut self) {
        self.stale = true;
    }

    fn position(&self, id: ResizeObserverId) -> Option<usize> {
        self.observers
            .binary_search_by_key(&id, |observer| observer.id)
            .ok()
    }

    fn index(&self, id: ResizeObserverId) -> usize {
        self.position(id)
            .unwrap_or_else(|| panic!("{id:?} names no live resize observer"))
    }

    fn get_mut(&mut self, id: ResizeObserverId) -> &mut ResizeObserver<T> {
        let index = self.index(id);
        &mut self.observers[index]
    }

    pub(crate) fn forget_node(&mut self, node: NodeId) {
        self.observers
            .retain(|observer| observer.bound_to != Some(node));
        for observer in &mut self.observers {
            let observed = observer.targets.len();
            observer
                .targets
                .retain(|registration| registration.target != node);
            if observer.targets.len() != observed {
                self.stale = true;
            }
            observer.queue.retain(|entry| entry.target != node);
        }
    }
}

fn round_half_up(value: f32) -> f32 {
    let lower = value.floor();
    if value - lower < 0.5 {
        lower
    } else {
        lower + 1.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct BoxSizes {
    content_rect: Rect<f32>,
    border_box: Size<f32>,
    content_box: Size<f32>,
    device_pixel_content_box: Size<f32>,
}

impl BoxSizes {
    const UNRENDERED: Self = Self {
        content_rect: Rect::new(Point2D::new(0.0, 0.0), Size2D::new(0.0, 0.0)),
        border_box: Size::new(0.0, 0.0),
        content_box: Size::new(0.0, 0.0),
        device_pixel_content_box: Size::new(0.0, 0.0),
    };

    fn of(layout: &Layout, device_pixel_ratio: f32) -> Self {
        let Layout {
            size,
            border,
            padding,
            ..
        } = layout;
        let content_box = Size::new(
            size.width - padding.left - padding.right - border.left - border.right,
            size.height - padding.top - padding.bottom - border.top - border.bottom,
        );
        Self {
            content_rect: Rect::new(
                Point2D::new(padding.left, padding.top),
                Size2D::new(content_box.width, content_box.height),
            ),
            border_box: *size,
            content_box,
            device_pixel_content_box: content_box
                .map(|length| round_half_up(length * device_pixel_ratio)),
        }
    }

    const fn observed(&self, box_kind: ObservedBox) -> Size<f32> {
        match box_kind {
            ObservedBox::ContentBox => self.content_box,
            ObservedBox::BorderBox => self.border_box,
            ObservedBox::DevicePixelContentBox => self.device_pixel_content_box,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum BoxState<'a> {
    Rendered(&'a Layout),
    Skipped,
    NotRendered,
}

impl<T> Document<T> {
    pub(crate) fn observed_box_state(&self, id: NodeId) -> BoxState<'_> {
        let Some(node) = self.get(id) else {
            return BoxState::NotRendered;
        };
        let mut skipped = false;
        let mut boxed = true;
        let mut top = node;
        while let Some(ancestor) = box_parent(top) {
            let style = StyleView::of(ancestor);
            if style.display_mode() == DisplayMode::None
                || self.rounded_layout(ancestor.id()).is_none()
            {
                skipped = false;
                boxed = false;
            } else if skips_contents(ancestor, style.values()) {
                skipped = true;
            }
            top = ancestor;
        }
        if top.id() != DOCUMENT_ELEMENT_NODE_ID {
            return BoxState::NotRendered;
        }
        if skipped {
            return BoxState::Skipped;
        }
        if !boxed {
            return BoxState::NotRendered;
        }
        self.own_box(id)
            .map_or(BoxState::NotRendered, |(_, _, layout)| {
                BoxState::Rendered(layout)
            })
    }

    pub fn create_resize_observer(
        &mut self,
        handler: Box<dyn ResizeEventHandler<T>>,
    ) -> ResizeObserverId {
        let bound_to = handler.bound_to();
        if let Some(node) = bound_to {
            assert!(
                self.get(node).is_some(),
                "a resize observer's handler is bound to {node:?}, which must be a live node"
            );
        }
        let resizes = &mut self.resizes;
        let id = ResizeObserverId(resizes.next);
        resizes.next = resizes
            .next
            .checked_add(1)
            .expect("a document cannot create u32::MAX resize observers");
        resizes.observers.push(ResizeObserver {
            id,
            targets: Vec::new(),
            queue: Vec::new(),
            bound_to,
            handler: Some(handler),
        });
        id
    }

    #[must_use]
    pub fn resize_observer(&self, observer: ResizeObserverId) -> Option<&ResizeObserver<T>> {
        let index = self.resizes.position(observer)?;
        Some(&self.resizes.observers[index])
    }

    #[must_use]
    pub fn resize_observer_mut(
        &mut self,
        observer: ResizeObserverId,
    ) -> Option<&mut ResizeObserver<T>> {
        let index = self.resizes.position(observer)?;
        Some(&mut self.resizes.observers[index])
    }

    pub fn observe_resize(
        &mut self,
        observer: ResizeObserverId,
        target: NodeId,
        box_kind: ObservedBox,
    ) {
        assert!(
            self.get(target)
                .is_some_and(crate::tree::node::Node::is_element),
            "a resize observer's target {target:?} must be a live element"
        );
        let resizes = &mut self.resizes;
        let observer = resizes.get_mut(observer);
        if let Some(index) = observer
            .targets
            .iter()
            .position(|registration| registration.target == target)
        {
            if observer.targets[index].box_kind == box_kind {
                return;
            }
            observer.targets.remove(index);
        }
        observer.targets.push(Registration {
            target,
            box_kind,
            last_reported: INITIAL_REPORTED,
        });
        resizes.stale = true;
    }

    pub fn unobserve_resize(&mut self, observer: ResizeObserverId, target: NodeId) {
        self.resizes
            .get_mut(observer)
            .targets
            .retain(|registration| registration.target != target);
    }

    pub fn disconnect_resize_observer(&mut self, observer: ResizeObserverId) {
        let observer = self.resizes.get_mut(observer);
        observer.targets.clear();
        observer.queue.clear();
    }

    #[must_use]
    pub fn take_resize_records(&mut self, observer: ResizeObserverId) -> Vec<ResizeObserverEntry> {
        std::mem::take(&mut self.resizes.get_mut(observer).queue)
    }

    pub fn drop_resize_observer(&mut self, observer: ResizeObserverId) {
        let index = self.resizes.index(observer);
        self.resizes.observers.remove(index);
    }

    /// Gather sizes changed by an earlier callback in the same rendering
    /// update. Do not flush layout solely for an empty observer list.
    pub fn refresh_resize_observations(&mut self) -> bool
    where
        T: Sync,
    {
        if self.resizes.is_empty() {
            return false;
        }
        self.layout();
        self.update_resize_observations()
    }

    pub fn update_resize_observations(&mut self) -> bool {
        if self.resizes.observers.is_empty() || !self.resizes.stale || !self.has_laid_out() {
            return false;
        }
        self.resizes.stale = false;
        let device_pixel_ratio = self.device_pixel_ratio();
        let mut observers = std::mem::take(&mut self.resizes.observers);
        let mut queued = false;
        for observer in &mut observers {
            for registration in &mut observer.targets {
                let sizes = match self.observed_box_state(registration.target) {
                    BoxState::Rendered(layout) => BoxSizes::of(layout, device_pixel_ratio),
                    BoxState::NotRendered => BoxSizes::UNRENDERED,
                    BoxState::Skipped => continue,
                };
                let size = sizes.observed(registration.box_kind);
                if size == registration.last_reported {
                    continue;
                }
                registration.last_reported = size;
                observer.queue.push(ResizeObserverEntry {
                    target: registration.target,
                    content_rect: sizes.content_rect,
                    border_box_size: sizes.border_box,
                    content_box_size: sizes.content_box,
                    device_pixel_content_box_size: sizes.device_pixel_content_box,
                });
                queued = true;
            }
        }
        debug_assert!(
            self.resizes.observers.is_empty(),
            "nothing creates an observer during an update"
        );
        self.resizes.observers = observers;
        queued
    }

    #[must_use]
    pub fn has_pending_resize_notifications(&self) -> bool {
        self.resizes
            .observers
            .iter()
            .any(|observer| !observer.queue.is_empty())
    }

    pub fn notify_resize_observers(&mut self) {
        let notify_list: Vec<ResizeObserverId> = self
            .resizes
            .observers
            .iter()
            .filter(|observer| !observer.queue.is_empty())
            .map(|observer| observer.id)
            .collect();
        for id in notify_list {
            let Some(index) = self.resizes.position(id) else {
                continue;
            };
            let observer = &mut self.resizes.observers[index];
            if observer.queue.is_empty() {
                continue;
            }
            let Some(mut handler) = observer.handler.take() else {
                continue;
            };
            let entries = std::mem::take(&mut observer.queue);
            handler.notify(self, id, entries);
            if let Some(index) = self.resizes.position(id) {
                self.resizes.observers[index].handler = Some(handler);
            }
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[allow(clippy::float_cmp)]
mod tests;
