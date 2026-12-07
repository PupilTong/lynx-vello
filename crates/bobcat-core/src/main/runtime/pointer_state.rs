//! The pointer state changes the painter decides, applied to the document and
//! delivered to script: `:active` and `:hover`, and the pointer boundary
//! events with their compatibility mouse events.
//!
//! `terminus` decides all of it and dispatches none of it; this module routes
//! those changes and delivers them.
//!
//! A change crosses threads only while a published route name asks for it:
//! the style data selects on `:active` or `:hover`, or a listener hears a
//! boundary name. A page with no such rule and no such listener pays nothing.
//! The `leave` and `enter` expansion is likewise asked for only while
//! someone hears that name, so a deep tree costs nothing for names nobody
//! hears.
//!
//! There is one hover chain per document: the last change wins, whichever
//! pointer made it. For a mouse the compatibility mouse events follow the
//! pointer boundary events at the same nodes, all before the pointer event
//! the change preceded, the order Pointer Events Level 3 §11.2 gives. No
//! `relatedTarget` is carried.

use terminus::link::event::{BoundaryKind, EventDetail};
use terminus::link::input::PointerKind;
use terminus::link::{ElementState, NodeId};

use super::{DocumentSlot, MainThreadError, MainThreadRuntime, RouteAccount, ScriptRuntime};
use crate::link::InputEventPayload;

impl MainThreadRuntime {
    pub(crate) fn set_active_target(&mut self, target: Option<NodeId>) {
        let mut slot = self.slot.borrow_mut();
        if !slot.account_open(RouteAccount::Active) {
            return;
        }
        if let Some(document) = slot.document.as_mut() {
            document.set_active_target(target);
        }
    }

    pub(crate) fn deliver_boundary(
        &mut self,
        js_runtime: &mut ScriptRuntime,
        from: Option<NodeId>,
        to: Option<NodeId>,
        payload: &InputEventPayload,
    ) -> Vec<MainThreadError> {
        let mut failures = Vec::new();
        let mouse = matches!(
            payload.detail,
            EventDetail::Pointer {
                device: PointerKind::Mouse,
                ..
            }
        );
        let events = {
            let mut slot = self.slot.borrow_mut();
            let hears = |kind: BoundaryKind| {
                slot.listens(kind.pointer_name()) || (mouse && slot.listens(kind.mouse_name()))
            };
            let leave = hears(BoundaryKind::Leave);
            let enter = hears(BoundaryKind::Enter);
            let hover = slot.account_open(RouteAccount::Hover);
            let Some(document) = slot.document.as_mut() else {
                return failures;
            };
            if hover {
                document.set_hover_target(to);
            }
            document.boundary_events(from, to, leave, enter)
        };
        let names: &[fn(BoundaryKind) -> &'static str] = if mouse {
            &[BoundaryKind::pointer_name, BoundaryKind::mouse_name]
        } else {
            &[BoundaryKind::pointer_name]
        };
        for name in names {
            for event in &events {
                self.dispatch(
                    js_runtime,
                    event.target,
                    name(event.kind),
                    event.kind.bubbles(),
                    event.kind.composed(),
                    payload.timestamp,
                    &payload.detail,
                    &[],
                    &mut failures,
                );
            }
        }
        failures
    }
}

impl DocumentSlot {
    pub(super) fn sync_state_routes(&mut self) {
        let (active, hover) = self.document.as_ref().map_or((false, false), |document| {
            (
                document.depends_on_element_state(ElementState::ACTIVE),
                document.depends_on_element_state(ElementState::HOVER),
            )
        });
        self.set_route_account(RouteAccount::Active, active);
        self.set_route_account(RouteAccount::Hover, hover);
    }
}
