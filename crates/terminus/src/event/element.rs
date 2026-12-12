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

use smallvec::SmallVec;

use super::{EventDetail, EventSteps, ListenerKey};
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
    cancelable: bool,
    default_prevented: bool,
    stop: ComponentStop,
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

    #[must_use]
    pub fn cancelable(&self) -> bool {
        self.cancelable
    }

    #[must_use]
    pub fn default_prevented(&self) -> bool {
        self.default_prevented
    }

    pub fn prevent_default(&mut self) {
        if self.cancelable {
            self.default_prevented = true;
        }
    }

    pub fn stop_propagation(&mut self) {
        if self.stop == ComponentStop::None {
            self.stop = ComponentStop::Propagate;
        }
    }

    pub fn stop_immediate_propagation(&mut self) {
        self.stop = ComponentStop::Immediate;
    }

    #[must_use]
    pub fn propagation_stopped(&self) -> bool {
        self.stop != ComponentStop::None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HostStep {
    pub node: NodeId,
    pub target: NodeId,
    pub capture: bool,
    pub step_index: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostSegment {
    pub key: ListenerKey,
    pub steps: SmallVec<[HostStep; 8]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WalkStop {
    None,
    AfterStep,
    Stopped,
}

#[derive(Debug)]
pub struct EventWalk<'a> {
    steps: &'a EventSteps,
    at: usize,
    key_cursor: usize,
    component_ran_at: Option<usize>,
    type_name: Option<&'static str>,
    listener_type_name: &'a str,
    detail: &'a EventDetail,
    timestamp: f64,
    cancelable: bool,
    default_prevented: bool,
    stop: WalkStop,
}

impl EventWalk<'_> {
    #[must_use]
    pub fn with_cancelable(mut self, cancelable: bool) -> Self {
        self.cancelable = cancelable;
        self
    }

    #[must_use]
    pub fn cancelable(&self) -> bool {
        self.cancelable
    }

    #[must_use]
    pub fn default_prevented(&self) -> bool {
        self.default_prevented
    }

    pub fn prevent_default(&mut self) {
        if self.cancelable {
            self.default_prevented = true;
        }
    }

    pub fn stop_propagation(&mut self) {
        if self.stop == WalkStop::Stopped {
            return;
        }
        self.stop = if self.key_cursor > 0 {
            WalkStop::AfterStep
        } else {
            WalkStop::Stopped
        };
    }

    pub fn stop_immediate_propagation(&mut self) {
        self.stop = WalkStop::Stopped;
    }

    #[must_use]
    pub fn propagation_stopped(&self) -> bool {
        self.stop != WalkStop::None
    }

    #[must_use]
    pub fn is_exhausted(&self) -> bool {
        self.stop == WalkStop::Stopped || self.at >= self.steps.steps().len()
    }

    pub fn rewind_after(&mut self, step_index: usize) {
        self.at = step_index.saturating_add(1);
        self.key_cursor = 0;
        self.component_ran_at = None;
        if self.stop == WalkStop::AfterStep {
            self.stop = WalkStop::Stopped;
        }
    }

    fn finish_step(&mut self) {
        self.at += 1;
        self.key_cursor = 0;
        if self.stop == WalkStop::AfterStep {
            self.stop = WalkStop::Stopped;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StepOutcome {
    pub node: NodeId,
    pub target: NodeId,
    pub capture: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ComponentStop {
    None,
    Propagate,
    Immediate,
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

    pub fn dispatch_cancelable_element_event(
        &mut self,
        target: NodeId,
        type_name: &'static str,
        detail: &EventDetail,
        bubbles: bool,
        composed: bool,
        timestamp: f64,
    ) -> bool {
        if !self.observes_event(type_name) || self.get(target).is_none() {
            return true;
        }
        let steps = self.event_steps(target, bubbles, composed);
        let mut walk = self
            .event_walk(&steps, type_name, detail, timestamp)
            .with_cancelable(true);
        while self.advance(&mut walk).is_some() {}
        !walk.default_prevented()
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
        type_name: &'a str,
        detail: &'a EventDetail,
        timestamp: f64,
    ) -> EventWalk<'a> {
        EventWalk {
            steps,
            at: 0,
            key_cursor: 0,
            component_ran_at: None,
            type_name: self.custom_elements_observed_event(type_name).copied(),
            listener_type_name: type_name,
            detail,
            timestamp,
            cancelable: false,
            default_prevented: false,
            stop: WalkStop::None,
        }
    }

    pub fn advance(&mut self, walk: &mut EventWalk<'_>) -> Option<StepOutcome> {
        while walk.stop != WalkStop::Stopped {
            let step = *walk.steps.steps().get(walk.at)?;
            let step_index = walk.at;
            walk.at += 1;
            walk.key_cursor = 0;
            if self.get(step.node).is_none() {
                continue;
            }
            if let Some(type_name) = walk.type_name {
                walk.component_ran_at = Some(step_index);
                match self.deliver_to_component(
                    walk,
                    type_name,
                    step.node,
                    step.target,
                    step.capture,
                ) {
                    ComponentStop::Immediate => {
                        walk.stop = WalkStop::Stopped;
                        return None;
                    }
                    ComponentStop::Propagate => {
                        walk.stop = WalkStop::Stopped;
                    }
                    ComponentStop::None => {}
                }
            }
            return Some(StepOutcome {
                node: step.node,
                target: step.target,
                capture: step.capture,
            });
        }
        None
    }

    pub fn advance_segment(&mut self, walk: &mut EventWalk<'_>) -> Option<HostSegment> {
        let mut segment_key: Option<ListenerKey> = None;
        let mut segment_steps: SmallVec<[HostStep; 8]> = SmallVec::new();
        let mut cached_name_id = self.listeners.id(walk.listener_type_name);

        while walk.stop != WalkStop::Stopped {
            let Some(&step) = walk.steps.steps().get(walk.at) else {
                break;
            };
            let step_index = walk.at;
            let Some(live_node) = self.get(step.node) else {
                walk.finish_step();
                continue;
            };
            if self.get(step.target).is_none() {
                walk.finish_step();
                continue;
            }
            let is_shadow_root = live_node.is_shadow_root();
            let has_listeners = live_node.has_listeners();

            if walk.component_ran_at != Some(step_index)
                && let Some(type_name) = walk.type_name
            {
                let has_component = self.step_has_hearing_component(
                    walk.steps.boundary,
                    type_name,
                    step.node,
                    step.target,
                    step.capture,
                );
                if has_component {
                    if segment_key.is_some() {
                        break;
                    }
                    walk.component_ran_at = Some(step_index);
                    match self.deliver_to_component(
                        walk,
                        type_name,
                        step.node,
                        step.target,
                        step.capture,
                    ) {
                        ComponentStop::Immediate => {
                            walk.stop = WalkStop::Stopped;
                            break;
                        }
                        ComponentStop::Propagate => walk.stop = WalkStop::AfterStep,
                        ComponentStop::None => {}
                    }
                    cached_name_id = self.listeners.id(walk.listener_type_name);
                    continue;
                }
                walk.component_ran_at = Some(step_index);
            }

            if !is_shadow_root
                && has_listeners
                && let Some(name_id) = cached_name_id
            {
                let counts = self.listeners.counts(name_id);
                if counts.path > 0 && (!step.capture || counts.capture > 0) {
                    let keys = self
                        .listeners
                        .path_keys_for_step(name_id, step.node, step.capture);
                    if let Some(&key) = keys.get(walk.key_cursor) {
                        if let Some(active) = segment_key
                            && active != key
                        {
                            break;
                        }
                        segment_key = Some(key);
                        segment_steps.push(HostStep {
                            node: step.node,
                            target: step.target,
                            capture: step.capture,
                            step_index,
                        });
                        walk.key_cursor += 1;
                        if walk.key_cursor >= keys.len() {
                            walk.finish_step();
                        }
                        continue;
                    }
                }
            }

            walk.finish_step();
        }

        segment_key.map(|key| HostSegment {
            key,
            steps: segment_steps,
        })
    }

    fn step_has_hearing_component(
        &self,
        boundary: Option<NodeId>,
        type_name: &'static str,
        node: NodeId,
        target: NodeId,
        capture: bool,
    ) -> bool {
        if node == target && capture {
            return false;
        }
        if self.custom_element_hearing(node, type_name).is_some() {
            return true;
        }
        boundary == Some(node)
            && self
                .shadow_host(node)
                .is_some_and(|host| self.custom_element_hearing(host, type_name).is_some())
    }

    fn deliver_to_component(
        &mut self,
        walk: &mut EventWalk<'_>,
        type_name: &'static str,
        node: NodeId,
        target: NodeId,
        capture: bool,
    ) -> ComponentStop {
        let at_target = node == target;
        if at_target && capture {
            return ComponentStop::None;
        }
        let (element, handler) = match self.custom_element_hearing(node, type_name) {
            Some(handler) => (node, handler),
            None if walk.steps.boundary == Some(node) => {
                let Some((host, handler)) = self.shadow_host(node).and_then(|host| {
                    self.custom_element_hearing(host, type_name)
                        .map(|handler| (host, handler))
                }) else {
                    return ComponentStop::None;
                };
                (host, handler)
            }
            None => return ComponentStop::None,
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
            cancelable: walk.cancelable,
            default_prevented: walk.default_prevented,
            stop: ComponentStop::None,
        };
        let base = self.begin_reactions();
        handler.handle_event(self, element, &mut event);
        self.drain_reactions(base);
        walk.default_prevented |= event.default_prevented;
        event.stop
    }
}
