//! The two Lynx layout events: every element's `layoutchange`
//! (`bindlayoutchange`) and `<text>`'s `layout` (`bindlayout`)
//! (`docs/layout-observer-design.md`).
//!
//! Neither has a standards counterpart with its event shape, so both live
//! here rather than in `terminus`, over two primitives `terminus` has: the W3C
//! `ResizeObserver` ([`terminus::link::ResizeEventHandler`]) for
//! `layoutchange`, and the per-pass text layout report list for `layout`.
//!
//! `layoutchange` follows the user's rulings of 2026-10-20:
//!
//! - **Size changes only**, plus once on the first observation, as web-core's `ResizeObserver` on
//!   the element does. A move without a size change hears nothing, where native fires;
//!   `docs/tracking/deviations.md` records it.
//! - **One observer for the document.** The entry names its target and there are no per-element
//!   options to keep apart, so nothing is gained from one observer per element.
//! - **Delivery is a posted entry after the frame**, so a handler's writes land in the next commit.
//! - **The detail's rect is [`terminus::link::Document::bounding_client_rect`]**, read at delivery:
//!   the transform-free walk `boundingClientRect` answers from, with nothing subtracted.
//!
//! An `overlay` generates no box, so its shadow `#dialog`'s box is observed
//! and the event is dispatched at the overlay, as web-core's
//! `layoutChangeTarget` does.
//!
//! Nothing here holds a node per registration. A freed element leaves the
//! observer through the primitive, and a forgotten realm takes its listener
//! rows with it without a `listenerClosed`: the delivery finds such an
//! element with no `layoutchange` row and unobserves it there. The handler
//! only records which targets resized; the realm half runs after `terminus`'s
//! loop with the document released, as the exposure handler's does.
//!
//! Turning the `<text>` report on lists nothing by itself: a listener filed
//! after the paragraph laid out hears nothing until it is laid out again,
//! which is native iOS's per-renderer latch (`LynxUIText.m:359-365`).
//!
//! A page with no registration of either kind pays at most one `is_empty`
//! test per commit.

use std::cell::RefCell;
use std::rc::Rc;

use rustc_hash::FxHashMap;
use terminus::link::{
    NodeId, ObservedBox, ResizeEventHandler, ResizeObserverEntry, ResizeObserverId,
};

use super::tree::{LynxDocument, layout_change_target};

pub(crate) const LAYOUT_CHANGE_EVENT: &str = "layoutchange";

pub(crate) const TEXT_LAYOUT_EVENT: &str = "layout";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LayoutEventRegistration {
    ResizeObservation,
    TextLayoutReport,
}

impl LayoutEventRegistration {
    pub(crate) fn of(name: &str) -> Option<Self> {
        match name {
            LAYOUT_CHANGE_EVENT => Some(Self::ResizeObservation),
            TEXT_LAYOUT_EVENT => Some(Self::TextLayoutReport),
            _ => None,
        }
    }

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::ResizeObservation => LAYOUT_CHANGE_EVENT,
            Self::TextLayoutReport => TEXT_LAYOUT_EVENT,
        }
    }
}

#[derive(Debug)]
struct LayoutChangeHandler {
    resized: Rc<RefCell<Vec<NodeId>>>,
}

impl ResizeEventHandler<()> for LayoutChangeHandler {
    fn notify(
        &mut self,
        _document: &mut LynxDocument,
        _observer: ResizeObserverId,
        entries: Vec<ResizeObserverEntry>,
    ) {
        self.resized
            .borrow_mut()
            .extend(entries.iter().map(|entry| entry.target));
    }
}

#[derive(Debug, Default)]
pub(crate) struct LayoutChangeObserver {
    observer: Option<ResizeObserverId>,
    resized: Rc<RefCell<Vec<NodeId>>>,
    hosts: FxHashMap<NodeId, NodeId>,
}

impl LayoutChangeObserver {
    pub(crate) fn observe(&mut self, document: &mut LynxDocument, node: NodeId) {
        let target = layout_change_target(document, node);
        self.hosts.retain(|target, host| {
            document.get(*target).is_some() && document.get(*host).is_some()
        });
        if target != node {
            self.hosts.insert(target, node);
        }
        let observer = *self.observer.get_or_insert_with(|| {
            document.create_resize_observer(Box::new(LayoutChangeHandler {
                resized: Rc::clone(&self.resized),
            }))
        });
        document.observe_resize(observer, target, ObservedBox::BorderBox);
    }

    pub(crate) fn unobserve(&mut self, document: &mut LynxDocument, node: NodeId) {
        let target = layout_change_target(document, node);
        self.hosts.remove(&target);
        if let Some(observer) = self.observer {
            document.unobserve_resize(observer, target);
        }
    }

    pub(crate) fn take_resized(&mut self, document: &LynxDocument) -> Vec<(NodeId, NodeId)> {
        let resized = std::mem::take(&mut *self.resized.borrow_mut());
        resized
            .into_iter()
            .filter_map(|target| {
                let host = self.hosts.get(&target).copied().unwrap_or(target);
                if document.get(target).is_some() && document.get(host).is_some() {
                    Some((target, host))
                } else {
                    self.hosts.remove(&target);
                    None
                }
            })
            .collect()
    }

    #[cfg(test)]
    pub(crate) const fn observer(&self) -> Option<ResizeObserverId> {
        self.observer
    }

    #[cfg(test)]
    pub(crate) fn is_observed(&self, document: &LynxDocument, node: NodeId) -> bool {
        let target = layout_change_target(document, node);
        self.observer
            .and_then(|observer| document.resize_observer(observer))
            .is_some_and(|observer| observer.observed_box(target).is_some())
    }
}
