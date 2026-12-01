//! The accessibility tree on the main thread. An update is published only
//! after an entry's commit, so it never describes a layout the painter has
//! not drawn; an action runs as the input or UI method it stands for, so
//! listeners see what a touch or a script call would give them.

use terminus::link::Point2D;
use terminus::link::accesskit::{Action, ActionRequest};
use terminus::link::event::EventDetail;
use terminus::link::input::{PointerId, PointerKind};

use super::{CLICK_EVENT, DocumentSlot, MainThreadError, MainThreadRuntime, TAP_EVENT};
use crate::link::{InputEventPayload, ViewNotice};
use crate::main::quickjs::ScriptRuntime;
use crate::main::tree::accessibility::{self, LynxAccessibility};

const ACCESSIBILITY_POINTER: PointerId = PointerId::MAX;

impl MainThreadRuntime {
    pub(crate) fn set_accessibility_active(&mut self, active: bool) {
        let mut slot = self.slot.borrow_mut();
        slot.accessibility = active;
        if let Some(document) = slot.document.as_mut() {
            document.set_accessibility_active(active);
        }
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
    pub(super) fn publish_accessibility(&mut self) {
        if !self.accessibility || !self.sheets.is_empty() || self.failed_sheet.is_some() {
            return;
        }
        let Some(document) = self.document.as_mut() else {
            return;
        };
        if document.needs_render() {
            return;
        }
        if let Some(update) = document.accessibility_update(&LynxAccessibility) {
            self.outbox
                .notify(ViewNotice::AccessibilityUpdate(Box::new(update)));
        }
    }
}
