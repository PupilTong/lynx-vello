//! The pointer state changes the painter decides, applied to the document and
//! delivered to script: `:active` and `:hover`, and the pointer boundary
//! events with their compatibility mouse events.
//!
//! `terminus` decides all of it and dispatches none of it. Its router decides
//! that the pressed node or a pointer's node changed
//! (`terminus::link::painter::Emission`), its document sets the element state
//! chains (`Document::set_active_target`, `Document::set_hover_target`) and
//! expands a boundary change into its events (`Document::boundary_events`);
//! this module routes those changes and delivers them.
//!
//! - **Routing.** The painter sends a change only while the published name set holds its name
//!   (`crate::link::ACTIVE_ROUTE`, `crate::link::BOUNDARY_ROUTE`), and the slot routes those names
//!   on two accounts beside the editing ones ([`RouteAccount::Active`], [`RouteAccount::Hover`]),
//!   opened from the page's epilogue while the document's style data selects on `:active`
//!   (`:hover`) anywhere, its own or a shadow tree's (`Document::depends_on_element_state`,
//!   [`DocumentSlot::sync_state_routes`]). A boundary change is also routed while any of the eight
//!   boundary names is wanted, `pointerover` standing for all eight in the published set as `click`
//!   stands for `dblclick`. A page with no such rule and no such listener has none of these names
//!   published, and no change crosses threads.
//! - **`:active`.** [`ToMain::Active`](crate::link::ToMain::Active) sets the document's active
//!   chain while the account is open; closing the account clears the chain.
//! - **Boundary changes.** [`MainThreadRuntime::deliver_boundary`] sets the document's hover chain
//!   to the node entered while the `Hover` account is open (one hover chain per document: the last
//!   change wins, whichever pointer made it), then dispatches `pointerout`, `pointerleave`,
//!   `pointerover` and `pointerenter` at the nodes the document names, with the pointer payload of
//!   the event that moved the pointer, through [`MainThreadRuntime::dispatch`]. For a mouse it then
//!   dispatches `mouseout`, `mouseleave`, `mouseover` and `mouseenter` at the same nodes in the
//!   same order, all before the pointer event the change preceded, which is the order Pointer
//!   Events Level 3 §11.2 gives a hovering primary pointer (the transition events, then the pointer
//!   event, then its mouse event) and the §11.3 note gives a touch activation. The `leave`
//!   (`enter`) expansion is asked for only while a listener or a component hears that name, so a
//!   deep tree costs nothing for names nobody hears. No `relatedTarget` is carried.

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
