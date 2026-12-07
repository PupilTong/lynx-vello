//! The accessibility tree's part on the main thread. Activation observes the
//! document and attaches the view to the group's observer thread, which
//! derives the updates. What the document recorded is published only once
//! an entry has settled it, with the frame committed in that entry, so the
//! observer's mirror is never ahead of the frame it is read with. An action
//! runs here, as the input or UI method it stands for, so listeners see what
//! a touch or a script call would give them.

use terminus::link::Point2D;
use terminus::link::accesskit::{Action, ActionRequest};
use terminus::link::event::EventDetail;
use terminus::link::input::{PointerId, PointerKind};

use super::{CLICK_EVENT, DocumentSlot, MainThreadError, MainThreadRuntime, TAP_EVENT};
use crate::link::InputEventPayload;
use crate::main::quickjs::ScriptRuntime;
use crate::main::tree::accessibility;
use crate::observer::ObserverGroup;
use crate::threads::platform_script_error;
use crate::view::EngineEvent;

const ACCESSIBILITY_POINTER: PointerId = PointerId::MAX;

impl MainThreadRuntime {
    pub(crate) fn set_observer_group(&mut self, group: ObserverGroup) {
        self.slot.borrow_mut().observers = group;
    }

    pub(crate) fn set_accessibility_active(&mut self, active: bool) {
        self.slot.borrow_mut().set_accessibility_active(active);
    }

    #[cfg(test)]
    pub(crate) fn observer_sync(&mut self, reply: std::sync::mpsc::Sender<bool>) {
        self.slot.borrow_mut().observer_syncs.push(reply);
    }

    pub(crate) fn perform_accessibility_action(
        &mut self,
        js_runtime: &mut ScriptRuntime,
        request: &ActionRequest,
    ) -> Vec<MainThreadError> {
        let mut failures = Vec::new();
        let target = {
            let slot = self.slot.borrow();
            let Some(document) = slot.document.as_ref() else {
                return failures;
            };
            let Some(target) = terminus::link::NodeId::from_bits(request.target_node.0)
                .and_then(|node| document.accessibility_element(node))
            else {
                return failures;
            };
            target
        };
        match request.action {
            Action::Click => self.accessibility_click(js_runtime, target, &mut failures),
            Action::Focus => accessibility::focus(self.slot.borrow_mut().document_mut(), target),
            Action::ScrollIntoView => {
                accessibility::scroll_into_view(self.slot.borrow_mut().document_mut(), target);
            }
            _ => {}
        }
        failures
    }

    fn accessibility_click(
        &mut self,
        js_runtime: &mut ScriptRuntime,
        target: terminus::link::NodeId,
        failures: &mut Vec<MainThreadError>,
    ) {
        let (payload, click, tap) = {
            let slot = self.slot.borrow();
            let document = slot.document_ref();
            let position = document
                .bounding_client_rect(target)
                .map_or_else(Point2D::zero, |rect| rect.center());
            let payload = InputEventPayload {
                detail: EventDetail::Pointer {
                    position,
                    id: ACCESSIBILITY_POINTER,
                    device: PointerKind::Touch,
                    button: 0,
                    buttons: 0,
                },
                timestamp: document.animation_clock() * 1000.0,
            };
            (payload, slot.routes(CLICK_EVENT), slot.routes(TAP_EVENT))
        };
        if click {
            failures.extend(self.deliver_input_event(
                js_runtime,
                target,
                CLICK_EVENT,
                &payload,
                Some(target),
            ));
        }
        if tap {
            failures
                .extend(self.deliver_input_event(js_runtime, target, TAP_EVENT, &payload, None));
        }
    }
}

impl DocumentSlot {
    fn set_accessibility_active(&mut self, active: bool) {
        if active == self.observation.is_some() {
            return;
        }
        if !active {
            self.observation = None;
            if let Some(document) = self.document.as_mut() {
                document.unobserve();
                document.set_box_tree_recorded(false);
            }
            return;
        }
        let outbox = self.outbox.host_outbox(self.outbox.token().clone());
        match self.observers.attach(outbox) {
            Ok(mut observed) => {
                if let Some(document) = self.document.as_mut() {
                    observed.observe(document, accessibility_interest());
                }
                self.observation = Some(observed);
            }
            Err(message) => self
                .outbox
                .engine_event(EngineEvent::from_panic(platform_script_error(message))),
        }
    }

    pub(super) fn observe_new_document(&mut self) {
        if let (Some(observed), Some(document)) =
            (self.observation.as_mut(), self.document.as_mut())
        {
            observed.observe(document, accessibility_interest());
        }
    }

    pub(super) fn publish_observation(&mut self) {
        let Some(observed) = self.observation.as_mut() else {
            return;
        };
        if !self.sheets.is_empty() || self.failed_sheet.is_some() {
            return;
        }
        let Some(document) = self.document.as_mut() else {
            return;
        };
        if document.needs_render() {
            return;
        }
        observed.publish(document);
    }

    #[cfg(test)]
    pub(super) fn forward_observer_syncs(&mut self) {
        for reply in self.observer_syncs.drain(..) {
            match &self.observation {
                Some(observed) => observed.sync(reply),
                None => {
                    let _ = reply.send(self.observers.is_running());
                }
            }
        }
    }
}

fn accessibility_interest() -> terminus::link::observe::Interest {
    terminus::link::accessibility::AccessibilityTree::interest(accessibility::interest())
}
