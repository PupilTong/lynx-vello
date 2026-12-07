//! The loop of `bobcat-observer`. It blocks until a message arrives, then
//! takes everything already queued before it derives anything, so a burst of
//! entries on the document thread costs one derivation per view and not one
//! per entry: each batch is applied to the view's mirror and marked in its
//! accessibility tree in order, only the newest frame and offsets are kept,
//! and each view that received something is updated once.
//!
//! The views' state is held outside the unwinding boundary, so a panic can
//! still be reported to every view that was attached when it happened.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;

use rustc_hash::FxHashMap;
use terminus::link::accessibility::AccessibilityTree;
use terminus::link::observe::{Mirror, Operations};
use terminus::link::{CommittedFrame, NodeId, Vector2D};

use super::{Commit, ToObserver, ViewKey};
use crate::link::{HostOutbox, ViewNotice};
use crate::main::tree::accessibility::LynxAccessibility;
use crate::realm::policy;

struct View {
    outbox: HostOutbox,
    mirror: Mirror,
    accessibility: AccessibilityTree,
    frame: Option<Arc<CommittedFrame>>,
    offsets: FxHashMap<NodeId, Vector2D<f32>>,
}

impl View {
    fn new(outbox: HostOutbox) -> Self {
        Self {
            outbox,
            mirror: Mirror::new(),
            accessibility: AccessibilityTree::new(),
            frame: None,
            offsets: FxHashMap::default(),
        }
    }

    fn apply(
        &mut self,
        operations: Operations,
        frame: Option<Arc<CommittedFrame>>,
        offsets: Option<Vec<(NodeId, Vector2D<f32>)>>,
    ) {
        self.mirror.apply(operations);
        self.accessibility.mark(self.mirror.touched());
        if frame.is_some() {
            self.frame = frame;
        }
        if let Some(offsets) = offsets {
            self.offsets = offsets.into_iter().collect();
        }
    }

    fn update(&mut self) {
        let Some(frame) = &self.frame else {
            return;
        };
        let offsets = &self.offsets;
        if let Some(update) = self.accessibility.update(
            &self.mirror,
            frame,
            &|slot| offsets.get(&slot.node).copied(),
            &LynxAccessibility,
        ) {
            self.outbox
                .notify(ViewNotice::AccessibilityUpdate(Box::new(update)));
        }
    }
}

pub(super) fn run(messages: &Receiver<ToObserver>, trapped: &AtomicBool) {
    let mut views = FxHashMap::default();
    let served = std::panic::catch_unwind(AssertUnwindSafe(|| serve(messages, &mut views)));
    if let Err(payload) = served {
        trapped.store(true, Ordering::Release);
        for view in views.values() {
            view.outbox
                .engine_event(policy::observer_panic().event_for_panic(payload.as_ref()));
        }
        std::panic::resume_unwind(payload);
    }
}

fn serve(messages: &Receiver<ToObserver>, views: &mut FxHashMap<ViewKey, View>) {
    let mut changed: Vec<ViewKey> = Vec::new();
    #[cfg(test)]
    let mut syncs = Vec::new();
    while let Ok(first) = messages.recv() {
        let mut next = Some(first);
        while let Some(message) = next {
            match message {
                ToObserver::Attach { view, outbox } => {
                    views.insert(view, View::new(outbox));
                }
                ToObserver::Commit(commit) => {
                    let Commit {
                        view,
                        operations,
                        frame,
                        offsets,
                    } = *commit;
                    if let Some(state) = views.get_mut(&view) {
                        state.apply(operations, frame, offsets);
                        if !changed.contains(&view) {
                            changed.push(view);
                        }
                    }
                }
                ToObserver::Detach { view } => {
                    views.remove(&view);
                }
                #[cfg(test)]
                ToObserver::Sync(reply) => syncs.push(reply),
                #[cfg(test)]
                ToObserver::Panic => panic!("the test asked the observer thread to trap"),
            }
            next = messages.try_recv().ok();
        }
        for view in changed.drain(..) {
            if let Some(state) = views.get_mut(&view) {
                state.update();
            }
        }
        #[cfg(test)]
        for reply in syncs.drain(..) {
            let _ = reply.send(true);
        }
    }
}
