//! Exports one element's animation state as a curve the painter samples.
//!
//! The export is the element's whole stylo set and all its script
//! animations, all or nothing, each sampled with the code the main thread's
//! cascade reads (stylo's for the CSS animations and transitions, the
//! keyframe effect's for the script animations), so the painter cannot drift
//! from the main thread's cascade. A script animation whose play waits for
//! its start time is refused as an unanchored CSS animation is, and one whose
//! easing leaves `[0, 1]` with a transform track is refused because the
//! transform reach bounds only interpolation inside each keyframe interval.
//!
//! The curve is exact whenever, per exported property, either nothing
//! contributed at the commit instant and offsets (the committed value is then
//! the base value), or every instant and offset inside its domain keeps a
//! contribution. On the document timeline that holds by construction, since
//! the frame hands the element back to the main thread at `expires_at`. A
//! scroll timeline has no hand-back, since its offsets move both ways, so a
//! property contributed at the commit must keep a contributor over the whole
//! scroll range; the specification's examples use `both` fill for that
//! reason.
//!
//! A transition is exportable because every main-thread job starts with
//! [`Document::sync_animation_clock`] at the painter's clock: a restyle that
//! retargets one reads its progress at the current instant.
//!
//! The export refuses, and the element keeps animating through main-thread
//! ticks, whenever the painter could not reproduce the main thread's cascade
//! over the domain: an animated property other than `opacity` or `transform`,
//! author `!important` on a property only animations drive, a pending start
//! the driver has not anchored yet, an element that was frozen at the last
//! tick (its next tick moves its start times), or a scroll range with a gap
//! in contribution.

use stylo::dom::OpaqueNode;
use stylo::properties::{LonghandId, PropertyDeclarationId};
use stylo::servo::animation::{Animation, AnimationSetKey, AnimationState, Transition};

use crate::style::animation::{AnimationDriver, animation_has_side_effects};
use crate::style::timeline::Binding;
use crate::tree::document::{Document, NodeId};
use crate::tree::node::Node;
use crate::visual::curves::{CompositeCurve, ScrollTimeline, Timeline};

pub(crate) struct ExportedComposite {
    pub(crate) curve: CompositeCurve,
    pub(crate) opacity: bool,
    pub(crate) transform: bool,
}

impl<T: Sync> Document<T> {
    pub(crate) fn composite_export(&self, node: &Node<T>) -> Option<ExportedComposite> {
        if !node.may_have_animations() {
            return None;
        }
        let style = self.paint_style(node.id())?;
        let driver = self.animations();
        let handle = driver.context_handle();
        let sets = handle.sets.read();
        let key = AnimationSetKey::new_for_non_pseudo(OpaqueNode(node.id().arena_key()));
        let set = sets.get(&key);
        let live = |state: &AnimationState| {
            matches!(state, AnimationState::Pending | AnimationState::Running)
        };
        let now = driver.now();
        let scripts = driver.script.export(node.id(), now)?;
        if driver.carries(node.id())
            && (!scripts.curves.is_empty()
                || set.is_some_and(|set| {
                    set.animations
                        .iter()
                        .any(|animation| live(&animation.state))
                        || set
                            .transitions
                            .iter()
                            .any(|transition| live(&transition.state))
                }))
        {
            return None;
        }

        let Animations {
            entries: animations,
            animated: [mut opacity, mut transform],
            mut committed,
            mut steady,
        } = match set {
            Some(set) => exported_animations(driver, &key, node.id(), &set.animations, now)?,
            None => Animations::default(),
        };
        let transitions = match set {
            Some(set) => exported_transitions(driver, &key, &set.transitions)?,
            None => Vec::new(),
        };
        opacity |= scripts.animated[0];
        transform |= scripts.animated[1];
        for property in 0..2 {
            committed[property] |= scripts.contributes[property];
            steady[property] |= scripts.contributes[property];
        }
        let transitioned = |longhand: LonghandId| {
            transitions.iter().any(|transition| {
                transition.property_animation.property_id()
                    == PropertyDeclarationId::Longhand(longhand)
            })
        };
        let (animated_opacity, animated_transform) = (opacity, transform);
        opacity |= transitioned(LonghandId::Opacity);
        transform |= transitioned(LonghandId::Transform);
        if !opacity && !transform {
            return None;
        }
        steady[0] |= transitioned(LonghandId::Opacity);
        steady[1] |= transitioned(LonghandId::Transform);
        if committed
            .into_iter()
            .zip(steady)
            .any(|(committed, steady)| committed && !steady)
        {
            return None;
        }

        let guards = self.style_engine().rule_guards();
        let (overriding, _) = style
            .rules()
            .get_properties_overriding_animations(&guards.guards());
        let held = |animated: bool, longhand: LonghandId| {
            animated && overriding.contains(longhand) && !transitioned(longhand)
        };
        if held(animated_opacity, LonghandId::Opacity)
            || held(animated_transform, LonghandId::Transform)
        {
            return None;
        }

        let expires_at = animations
            .iter()
            .filter_map(|(animation, _)| animation.expires_at())
            .chain(transitions.iter().map(transition_end))
            .chain(scripts.expires_at)
            .reduce(f64::min);
        Some(ExportedComposite {
            curve: CompositeCurve {
                animations: animations.into_boxed_slice(),
                scripts: scripts.curves.into_boxed_slice(),
                transitions: transitions.into_boxed_slice(),
                committed_at: now,
                expires_at,
                transform: None,
            },
            opacity,
            transform,
        })
    }
}

#[derive(Default)]
struct Animations {
    entries: Vec<(Animation, Timeline)>,
    animated: [bool; 2],
    committed: [bool; 2],
    steady: [bool; 2],
}

fn exported_animations(
    driver: &AnimationDriver,
    key: &AnimationSetKey,
    id: NodeId,
    animations: &[Animation],
    now: f64,
) -> Option<Animations> {
    let mut exported = Animations {
        entries: Vec::with_capacity(animations.len()),
        animated: [false; 2],
        committed: [false; 2],
        steady: [false; 2],
    };
    for animation in animations {
        let progress_driven = animation.is_progress_driven();
        match animation.state {
            AnimationState::Canceled => continue,
            AnimationState::Pending
                if !progress_driven && !driver.keyframes_anchored(key, &animation.name) =>
            {
                return None;
            }
            _ => {}
        }
        let mut properties = [false; 2];
        for (_, property) in animation.animating_properties() {
            match property {
                PropertyDeclarationId::Longhand(LonghandId::Opacity) => properties[0] = true,
                PropertyDeclarationId::Longhand(LonghandId::Transform) => properties[1] = true,
                _ => return None,
            }
        }
        let current = animation_has_side_effects(animation, || {
            driver.timelines.is_current(id, &animation.name)
        });
        let mut animation = animation.clone();
        if animation.state == AnimationState::Pending {
            animation.state = AnimationState::Running;
        }
        let timeline = match driver.timelines.binding_of(id, &animation.name) {
            Some(&Binding::Active {
                source,
                axis,
                timing,
                kind,
            }) if progress_driven && animation.state == AnimationState::Running => {
                Timeline::Scroll(ScrollTimeline {
                    source,
                    slot: None,
                    axis,
                    timing,
                    kind,
                })
            }
            _ => Timeline::Clock,
        };
        let contributes = animation.progress_at(now).is_some();
        let keeps = match &timeline {
            Timeline::Scroll(scroll) => scroll.timing.contributes_throughout(),
            Timeline::Clock => contributes,
        };
        for (property, animates) in properties.into_iter().enumerate() {
            exported.animated[property] |= animates && current;
            exported.committed[property] |= animates && contributes;
            exported.steady[property] |= animates && keeps;
        }
        exported.entries.push((animation, timeline));
    }
    Some(exported)
}

fn exported_transitions(
    driver: &AnimationDriver,
    key: &AnimationSetKey,
    transitions: &[Transition],
) -> Option<Vec<Transition>> {
    let mut exported = Vec::new();
    for transition in transitions {
        let pending = match transition.state {
            AnimationState::Pending => true,
            AnimationState::Running => false,
            _ => continue,
        };
        let property = transition.property_animation.property_id();
        if pending && !driver.transition_anchored(key, property) {
            return None;
        }
        if !matches!(
            property,
            PropertyDeclarationId::Longhand(LonghandId::Opacity | LonghandId::Transform)
        ) {
            return None;
        }
        exported.push(transition.clone());
    }
    Some(exported)
}

fn transition_end(transition: &Transition) -> f64 {
    transition.start_time + transition.property_animation.duration
}
