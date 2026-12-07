//! Dispatch to the engine's own components: the walk this crate runs
//! itself, one step at a time, over the same path a script dispatch uses.
//!
//! A [`CustomElement`](crate::tree::custom::CustomElement) handler is Rust, it is owned by
//! this document, and it is already called from inside mutations this crate
//! runs. Handing the path up so the layer above can call back down per step
//! would buy nothing and cost a crossing per node. A script listener is the
//! other case: its callback lives in a realm, and the host must release the
//! document before it calls one. So the walk is here and the host drives it;
//! the host's per-step work and the components share one path, one order and
//! one stop flag, the one a component sets. Script has no channel to set it.
//!
//! Whether an element's component hears an event is its definition's answer
//! alone (`observed_events`, the analogue of `observed_attributes`); a script
//! registration on the element changes nothing about it.
//!
//! The target hears an event once. The standard visits it in both passes
//! because each pass runs a different registration set; a component has one
//! `handle_event`, so the at-target capture step is skipped.
//!
//! The path is taken once, up front, and every hook runs with `&mut
//! Document`, so a handler may free nodes the rest of the path names:
//! liveness is re-checked per step, not per dispatch.
//!
//! A shadow root has no handler, yet a component listens there for its own
//! shadow tree's non-composed events, such as `slotchange`. So the step at
//! which such a path ends, its target's own shadow root, calls the host's
//! handler, with `element` and `currentTarget` both the host. Only that step,
//! so a host never hears one event twice. When the event also does not
//! bubble, the host's one delivery is [`EventPhase::Capturing`]: a handler
//! that filters on [`EventPhase::Bubbling`] never sees it.
//!
//! Each hook call is its own `[CEReactions]` scope, as a browser wraps every
//! listener invocation in one, so lifecycle callbacks run between listeners.
//! The scope is empty today, because every public mutation drains its own; it
//! makes "nothing a handler raised outlives its step" true by construction
//! rather than by inspecting every mutation method.

use super::{EventDetail, EventSteps};
use crate::tree::document::{Document, NodeId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EventPhase {
    Capturing = 1,
    AtTarget = 2,
    Bubbling = 3,
}

impl EventPhase {
    #[must_use]
    pub fn value(self) -> u16 {
        self as u16
    }
}

#[derive(Debug)]
pub struct ElementEvent<'a> {
    type_name: &'static str,
    detail: &'a EventDetail,
    timestamp: f64,
    target: NodeId,
    current_target: NodeId,
    phase: EventPhase,
    stopped: bool,
    immediate: bool,
}

impl ElementEvent<'_> {
    #[must_use]
    pub fn type_name(&self) -> &'static str {
        self.type_name
    }

    #[must_use]
    pub fn detail(&self) -> &EventDetail {
        self.detail
    }

    #[must_use]
    pub fn timestamp(&self) -> f64 {
        self.timestamp
    }

    #[must_use]
    pub fn target(&self) -> NodeId {
        self.target
    }

    #[must_use]
    pub fn current_target(&self) -> NodeId {
        self.current_target
    }

    #[must_use]
    pub fn phase(&self) -> EventPhase {
        self.phase
    }

    pub fn stop_propagation(&mut self) {
        self.stopped = true;
    }

    pub fn stop_immediate_propagation(&mut self) {
        self.stopped = true;
        self.immediate = true;
    }

    #[must_use]
    pub fn propagation_stopped(&self) -> bool {
        self.stopped
    }
}

#[derive(Debug)]
pub struct EventWalk<'a> {
    steps: &'a EventSteps,
    at: usize,
    type_name: Option<&'static str>,
    detail: &'a EventDetail,
    timestamp: f64,
    stopped: bool,
}

impl EventWalk<'_> {
    #[must_use]
    pub fn propagation_stopped(&self) -> bool {
        self.stopped
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StepOutcome {
    pub node: NodeId,
    pub target: NodeId,
    pub capture: bool,
}

impl<T> Document<T> {
    pub fn dispatch_element_event(
        &mut self,
        target: NodeId,
        type_name: &'static str,
        detail: &EventDetail,
        bubbles: bool,
        composed: bool,
        timestamp: f64,
    ) {
        if !self.observes_event(type_name) || self.get(target).is_none() {
            return;
        }
        let steps = self.event_steps(target, bubbles, composed);
        self.dispatch_element_event_over(&steps, type_name, detail, timestamp);
    }

    pub fn dispatch_element_event_over(
        &mut self,
        steps: &EventSteps,
        type_name: &str,
        detail: &EventDetail,
        timestamp: f64,
    ) {
        if !self.observes_event(type_name) {
            return;
        }
        let mut walk = self.event_walk(steps, type_name, detail, timestamp);
        while self.advance(&mut walk).is_some() {}
    }

    #[must_use]
    pub fn event_walk<'a>(
        &self,
        steps: &'a EventSteps,
        type_name: &str,
        detail: &'a EventDetail,
        timestamp: f64,
    ) -> EventWalk<'a> {
        EventWalk {
            steps,
            at: 0,
            type_name: self.custom_elements_observed_event(type_name).copied(),
            detail,
            timestamp,
            stopped: false,
        }
    }

    pub fn advance(&mut self, walk: &mut EventWalk<'_>) -> Option<StepOutcome> {
        while !walk.stopped {
            let step = *walk.steps.steps().get(walk.at)?;
            walk.at += 1;
            if self.get(step.node).is_none() {
                continue;
            }
            if let Some(type_name) = walk.type_name
                && self.deliver_to_component(walk, type_name, step.node, step.target, step.capture)
            {
                return None;
            }
            return Some(StepOutcome {
                node: step.node,
                target: step.target,
                capture: step.capture,
            });
        }
        None
    }

    fn deliver_to_component(
        &mut self,
        walk: &mut EventWalk<'_>,
        type_name: &'static str,
        node: NodeId,
        target: NodeId,
        capture: bool,
    ) -> bool {
        let at_target = node == target;
        if at_target && capture {
            return false;
        }
        let (element, handler) = match self.custom_element_hearing(node, type_name) {
            Some(handler) => (node, handler),
            None if walk.steps.boundary == Some(node) => {
                let Some((host, handler)) = self.shadow_host(node).and_then(|host| {
                    self.custom_element_hearing(host, type_name)
                        .map(|handler| (host, handler))
                }) else {
                    return false;
                };
                (host, handler)
            }
            None => return false,
        };
        let mut event = ElementEvent {
            type_name,
            detail: walk.detail,
            timestamp: walk.timestamp,
            target,
            current_target: element,
            phase: if at_target {
                EventPhase::AtTarget
            } else if capture {
                EventPhase::Capturing
            } else {
                EventPhase::Bubbling
            },
            stopped: false,
            immediate: false,
        };
        let base = self.begin_reactions();
        handler.handle_event(self, element, &mut event);
        self.drain_reactions(base);
        walk.stopped |= event.stopped;
        event.immediate
    }
}
