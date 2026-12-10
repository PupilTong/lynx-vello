//! Script-created animations: web-animations-1's `Element.animate()` and the
//! `play()`, `pause()`, `cancel()` and `finish()` of the `Animation` it
//! answers, built as browsers build them. Each call makes a terminus
//! `Animation` (start time, hold time, a pending play) over a
//! [`KeyframeEffect`]; no `@keyframes` rule and no stylo `Animation` is
//! involved. Stylo's own animations stay the CSS animations they are.
//!
//! The effect's keyframe values are computed the way stylo computes a CSS
//! animation's: each keyframe's declarations are cascaded at the animations
//! level over the element's rules, with the element's own animations and
//! transitions taken out, at the first style flush after the call, when the
//! element has a style. Those base rules also give the value of a track's
//! implicit first and last keyframes, which is the underlying value under
//! `replace` composition when no CSS animation drives the property; the
//! values are not computed again when the element's style changes later.
//!
//! The cascade reads script effects through one table on the document node,
//! from each element to the values its script effects have at the driver's
//! clock, which [`Document::refresh_script_samples`] writes whenever that
//! clock or an animation changes. `TElement::animation_rule` places them on
//! top of the CSS animations' values, which is web-animations-1's composite
//! order, and the traversal never sees an `Animation`. The driver steps the
//! animations with its clock, re-cascades the elements whose effects move on
//! every tick, and keeps an element's animations when it is removed from the
//! tree or given `display: none`, as browsers do; they go only when the
//! element is freed.
//!
//! A play waits for the next tick for its start time, as web-animations-1's
//! pending play task waits for the next frame; a pause takes the current time
//! at the driver's clock when it is asked. An animation that finished without
//! a fill, or that later finished animations on its element replace (§5.5,
//! its replace state becomes removed), leaves the set the driver steps and
//! samples for a set nothing walks, so it costs nothing per frame and keeps
//! its playback state: a play rewinds a finished one and runs it again, and,
//! as in Blink, a removed one stays removed. Each animation lives until it is
//! cancelled, until its element is freed, or until the caller releases it;
//! a released animation that still runs or fills lives on until it stops
//! contributing, as a browser keeps an unreferenced animation in effect.

use std::borrow::Cow;
use std::sync::{Arc as StdArc, PoisonError, RwLock};

use rustc_hash::FxHashMap;
use stylo::context::{
    CascadeInputs, SharedStyleContext, StyleContext, StyleSystemOptions, ThreadLocalStyleContext,
};
use stylo::dom::{OpaqueNode, TNode};
use stylo::properties::animated_properties::{AnimationValue, AnimationValueMap};
use stylo::properties::{
    ComputedValues, LonghandId, PropertyDeclarationBlock, PropertyDeclarationId,
};
use stylo::rule_tree::{CascadeLevel, CascadeOrigin, RuleCascadeFlags, StrongRuleNode};
use stylo::selector_parser::SnapshotMap;
use stylo::servo::animation::AnimationSetKey;
use stylo::servo_arc::Arc;
use stylo::shared_lock::Locked;
use stylo::style_resolver::{PseudoElementResolution, StyleResolverForElement};
use stylo::stylesheets::layer_rule::LayerOrder;
use stylo::stylist::RuleInclusion;
use stylo::traversal_flags::TraversalFlags;
use stylo::values::computed::easing::TimingFunction;
use stylo::values::generics::easing::TimingKeyword;

use crate::style::animation::composite_bit;
use crate::style::engine::CssDeclaration;
use crate::style::flush::{LayoutThreadStateGuard, NO_PAINTERS};
use crate::style::keyframe_effect::{KeyframeEffect, Timing, Track, TrackKeyframe};
use crate::tree::document::{Document, NodeId};
use crate::tree::node::Node;

pub(crate) type ScriptSamples = RwLock<FxHashMap<NodeId, AnimationValueMap>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ScriptAnimationId(u64);

impl ScriptAnimationId {
    #[must_use]
    pub const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    #[must_use]
    pub const fn raw(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlaybackDirection {
    #[default]
    Normal,
    Reverse,
    Alternate,
    AlternateReverse,
}

impl PlaybackDirection {
    #[must_use]
    pub fn from_idl(value: &str) -> Option<Self> {
        Some(match value {
            "normal" => Self::Normal,
            "reverse" => Self::Reverse,
            "alternate" => Self::Alternate,
            "alternate-reverse" => Self::AlternateReverse,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FillMode {
    None,
    Forwards,
    Backwards,
    Both,
    #[default]
    Auto,
}

impl FillMode {
    #[must_use]
    pub fn from_idl(value: &str) -> Option<Self> {
        Some(match value {
            "none" => Self::None,
            "forwards" => Self::Forwards,
            "backwards" => Self::Backwards,
            "both" => Self::Both,
            "auto" => Self::Auto,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EffectTiming<'a> {
    pub delay: f64,
    pub fill: FillMode,
    pub iterations: f64,
    pub duration: f64,
    pub direction: PlaybackDirection,
    pub easing: &'a str,
}

impl Default for EffectTiming<'_> {
    fn default() -> Self {
        Self {
            delay: 0.0,
            fill: FillMode::Auto,
            iterations: 1.0,
            duration: 0.0,
            direction: PlaybackDirection::Normal,
            easing: "linear",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScriptKeyframe<'a> {
    pub offset: Option<f64>,
    pub easing: Option<&'a str>,
    pub properties: Vec<(&'a str, &'a str)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnimationError {
    InvalidTiming,
    InvalidEasing,
    InvalidOffsets,
    InvalidState,
}

impl AnimationError {
    #[must_use]
    pub const fn is_type_error(self) -> bool {
        !matches!(self, Self::InvalidState)
    }
}

impl std::fmt::Display for AnimationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::InvalidTiming => {
                "a duration must be a non-negative number, iterations a non-negative number and \
                 delay a finite number"
            }
            Self::InvalidEasing => "an easing is not a valid <easing-function>",
            Self::InvalidOffsets => {
                "keyframe offsets must lie between 0 and 1 and must not decrease"
            }
            Self::InvalidState => "an animation that repeats forever cannot be finished",
        })
    }
}

impl std::error::Error for AnimationError {}

struct DeclaredKeyframe {
    offset: f64,
    easing: TimingFunction,
    block: Arc<Locked<PropertyDeclarationBlock>>,
}

enum Effect {
    Declared(Box<[DeclaredKeyframe]>),
    Built(StdArc<KeyframeEffect>),
}

struct ScriptAnimation {
    id: ScriptAnimationId,
    node: NodeId,
    timing: Timing,
    effect: Effect,
    start_time: Option<f64>,
    hold_time: Option<f64>,
    pending_play: bool,
    finished: bool,
    released: bool,
}

struct Completed {
    animation: ScriptAnimation,
    removed: bool,
}

impl ScriptAnimation {
    fn current_time(&self, now: f64) -> Option<f64> {
        self.hold_time
            .or_else(|| self.start_time.map(|start| now - start))
    }

    const fn needs_ticks(&self) -> bool {
        self.pending_play || (self.start_time.is_some() && !self.finished)
    }

    fn built(&self) -> Option<&StdArc<KeyframeEffect>> {
        match &self.effect {
            Effect::Built(effect) => Some(effect),
            Effect::Declared(_) => None,
        }
    }

    fn reached_end(&self, now: f64) -> bool {
        let end = self.timing.end_time();
        end.is_finite()
            && self.start_time.is_some()
            && self.current_time(now).is_some_and(|time| time >= end)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ScriptCurve {
    pub(crate) effect: StdArc<KeyframeEffect>,
    pub(crate) start_time: Option<f64>,
    pub(crate) hold_time: Option<f64>,
}

impl ScriptCurve {
    pub(crate) fn sample(&self, now: f64, values: &mut AnimationValueMap) {
        let time = self
            .hold_time
            .or_else(|| self.start_time.map(|start| now - start));
        if let Some(time) = time {
            self.effect.sample(time, values);
        }
    }

    pub(crate) const fn reads_clock(&self) -> bool {
        self.hold_time.is_none()
    }
}

#[derive(Default)]
pub(crate) struct ScriptExport {
    pub(crate) curves: Vec<ScriptCurve>,
    pub(crate) animated: [bool; 2],
    pub(crate) contributes: [bool; 2],
    pub(crate) expires_at: Option<f64>,
}

pub(crate) struct ScriptStep {
    pub(crate) hinted: Vec<NodeId>,
    pub(crate) moved: bool,
    pub(crate) finished: bool,
}

#[derive(Default)]
pub(crate) struct ScriptAnimations {
    next: u64,
    animations: Vec<ScriptAnimation>,
    completed: FxHashMap<ScriptAnimationId, Completed>,
    owed: Vec<NodeId>,
}

impl ScriptAnimations {
    pub(crate) fn is_empty(&self) -> bool {
        self.animations.is_empty() && self.owed.is_empty()
    }

    pub(crate) fn holds_nothing(&self) -> bool {
        self.is_empty() && self.completed.is_empty()
    }

    fn insert(&mut self, animation: ScriptAnimation) {
        let position = self
            .animations
            .partition_point(|active| active.id.0 < animation.id.0);
        self.animations.insert(position, animation);
    }

    fn complete(&mut self, animation: ScriptAnimation, removed: bool) {
        if animation.released {
            return;
        }
        self.completed
            .insert(animation.id, Completed { animation, removed });
    }

    pub(crate) fn needs_steps(&self) -> bool {
        self.animations.iter().any(ScriptAnimation::needs_ticks)
    }

    pub(crate) fn forget(&mut self, ids: &[NodeId]) {
        if self.holds_nothing() {
            return;
        }
        self.animations
            .retain(|animation| !ids.contains(&animation.node));
        self.completed
            .retain(|_, completed| !ids.contains(&completed.animation.node));
        self.owed.retain(|node| !ids.contains(node));
    }

    pub(crate) fn nodes(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.animations.iter().map(|animation| animation.node)
    }

    pub(crate) fn ticking_nodes(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.animations
            .iter()
            .filter(|animation| animation.needs_ticks())
            .map(|animation| animation.node)
    }

    pub(crate) fn animates_bits(&self) -> FxHashMap<NodeId, u8> {
        let mut bits = FxHashMap::default();
        for animation in &self.animations {
            let Some(effect) = animation.built() else {
                continue;
            };
            let entry = bits.entry(animation.node).or_insert(0);
            *entry |= effect.properties().fold(0, |bits, property| {
                bits | composite_bit(PropertyDeclarationId::Longhand(property))
            });
        }
        bits
    }

    fn index(&self, id: ScriptAnimationId) -> Option<usize> {
        self.animations
            .binary_search_by_key(&id.0, |animation| animation.id.0)
            .ok()
    }

    pub(crate) fn export(&self, node: NodeId, now: f64) -> Option<ScriptExport> {
        let mut export = ScriptExport::default();
        for animation in self
            .animations
            .iter()
            .filter(|animation| animation.node == node)
        {
            let effect = animation.built()?;
            if animation.pending_play {
                return None;
            }
            let mut properties = [false; 2];
            for property in effect.properties() {
                match property {
                    LonghandId::Opacity => properties[0] = true,
                    LonghandId::Transform => properties[1] = true,
                    _ => return None,
                }
            }
            if properties[1]
                && crate::visual::reach::eased_range(&effect.timing.easing)
                    .is_none_or(|range| range.low < 0.0 || range.high > 1.0)
            {
                return None;
            }
            let contributes = animation
                .current_time(now)
                .is_some_and(|time| effect.timing.in_effect(time));
            for (property, animates) in properties.into_iter().enumerate() {
                export.animated[property] |= animates;
                export.contributes[property] |= animates && contributes;
            }
            if let Some(start) = animation.start_time
                && !animation.finished
                && effect.timing.end_time().is_finite()
            {
                let end = start + effect.timing.end_time();
                export.expires_at = Some(export.expires_at.map_or(end, |at: f64| at.min(end)));
            }
            export.curves.push(ScriptCurve {
                effect: StdArc::clone(effect),
                start_time: animation.start_time,
                hold_time: animation.hold_time,
            });
        }
        Some(export)
    }
}

fn computed_offsets(keyframes: &[ScriptKeyframe<'_>]) -> Result<Vec<f64>, AnimationError> {
    let mut previous = 0.0;
    for offset in keyframes.iter().filter_map(|keyframe| keyframe.offset) {
        if !(0.0..=1.0).contains(&offset) || offset < previous {
            return Err(AnimationError::InvalidOffsets);
        }
        previous = offset;
    }
    let mut offsets: Vec<Option<f64>> = keyframes.iter().map(|keyframe| keyframe.offset).collect();
    if let Some(last) = offsets.last_mut() {
        last.get_or_insert(1.0);
    }
    if offsets.len() > 1 {
        offsets[0].get_or_insert(0.0);
    }
    let mut start = 0;
    for index in 1..offsets.len() {
        let Some(end) = offsets[index] else {
            continue;
        };
        let from = offsets[start].unwrap_or(0.0);
        #[expect(
            clippy::cast_precision_loss,
            reason = "keyframe counts are far inside an f64's integers"
        )]
        let gap = (index - start) as f64;
        for (step, between) in (start + 1..index).enumerate() {
            #[expect(
                clippy::cast_precision_loss,
                reason = "keyframe counts are far inside an f64's integers"
            )]
            let fraction = (step + 1) as f64 / gap;
            offsets[between] = Some((end - from).mul_add(fraction, from));
        }
        start = index;
    }
    Ok(offsets
        .into_iter()
        .map(|offset| offset.unwrap_or(0.0))
        .collect())
}

fn keyframe_property(name: &str) -> Option<Cow<'_, str>> {
    if name.starts_with("--") {
        return None;
    }
    match name {
        "cssFloat" => return Some(Cow::Borrowed("float")),
        "cssOffset" => return Some(Cow::Borrowed("offset")),
        "float" | "offset" | "easing" | "composite" => return None,
        _ => {}
    }
    if name.contains('-') {
        return None;
    }
    if !name.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return Some(Cow::Borrowed(name));
    }
    let mut property = String::with_capacity(name.len() + 4);
    for character in name.chars() {
        if character.is_ascii_uppercase() {
            property.push('-');
            property.push(character.to_ascii_lowercase());
        } else {
            property.push(character);
        }
    }
    Some(Cow::Owned(property))
}

const fn linear() -> TimingFunction {
    TimingFunction::Keyword(TimingKeyword::Linear)
}

#[expect(
    clippy::float_cmp,
    reason = "web-animations-1 adds an implicit keyframe where no offset is exactly 0 or 1"
)]
fn track(
    property: LonghandId,
    mut keyframes: Vec<TrackKeyframe>,
    base: &ComputedValues,
) -> Option<Track> {
    let underlying =
        AnimationValue::from_computed_values(PropertyDeclarationId::Longhand(property), base)?;
    if keyframes
        .first()
        .is_none_or(|keyframe| keyframe.offset != 0.0)
    {
        keyframes.insert(
            0,
            TrackKeyframe {
                offset: 0.0,
                easing: linear(),
                value: underlying.clone(),
            },
        );
    }
    if keyframes
        .last()
        .is_none_or(|keyframe| keyframe.offset != 1.0)
    {
        keyframes.push(TrackKeyframe {
            offset: 1.0,
            easing: linear(),
            value: underlying,
        });
    }
    Some(Track {
        property,
        keyframes: keyframes.into_boxed_slice(),
    })
}

fn build_effect<'e, T: Sync>(
    element: &'e Node<T>,
    shared: &SharedStyleContext<'_>,
    thread_local: &mut ThreadLocalStyleContext<&'e Node<T>>,
    primary: &Arc<ComputedValues>,
    timing: &Timing,
    keyframes: &[DeclaredKeyframe],
) -> KeyframeEffect {
    thread_local.current_dom_depth = element.depth();
    let mut context = StyleContext {
        shared,
        thread_local,
    };
    let mut resolver = StyleResolverForElement::new(
        element,
        &mut context,
        RuleInclusion::All,
        PseudoElementResolution::IfApplicable,
    );
    let rule_tree = shared.stylist.rule_tree();
    let flags = primary.flags.for_cascade_inputs();
    let mut important_rules_changed = false;
    let mut base_rules = primary.rules().clone();
    for origin in [CascadeOrigin::Animations, CascadeOrigin::Transitions] {
        if let Some(rules) = rule_tree.update_rule_at_level(
            CascadeLevel::new(origin),
            LayerOrder::root(),
            None,
            &base_rules,
            &shared.guards,
            &mut important_rules_changed,
        ) {
            base_rules = rules;
        }
    }
    let mut cascade = |rules: StrongRuleNode| {
        resolver
            .cascade_style_and_visited_with_default_parents(CascadeInputs {
                rules: Some(rules),
                visited_rules: None,
                flags,
                included_cascade_flags: RuleCascadeFlags::empty(),
            })
            .0
    };
    let base = cascade(base_rules.clone());
    let mut tracks: Vec<(LonghandId, Vec<TrackKeyframe>)> = Vec::new();
    for keyframe in keyframes {
        let declared: Vec<LonghandId> = keyframe
            .block
            .read_with(shared.guards.author)
            .declarations()
            .iter()
            .filter_map(|declaration| declaration.id().as_longhand())
            .map(|longhand| longhand.to_physical(base.writing_mode))
            .filter(|longhand| longhand.is_animatable() && *longhand != LonghandId::Display)
            .collect();
        if declared.is_empty() {
            continue;
        }
        let rules = rule_tree
            .update_rule_at_level(
                CascadeLevel::new(CascadeOrigin::Animations),
                LayerOrder::root(),
                Some(keyframe.block.borrow_arc()),
                &base_rules,
                &shared.guards,
                &mut important_rules_changed,
            )
            .unwrap_or_else(|| base_rules.clone());
        let style = cascade(rules);
        for longhand in declared {
            let Some(value) = AnimationValue::from_computed_values(
                PropertyDeclarationId::Longhand(longhand),
                &style,
            ) else {
                continue;
            };
            let keyframe = TrackKeyframe {
                offset: keyframe.offset,
                easing: keyframe.easing.clone(),
                value,
            };
            match tracks
                .iter_mut()
                .find(|(property, _)| *property == longhand)
            {
                Some((_, track)) => track.push(keyframe),
                None => tracks.push((longhand, vec![keyframe])),
            }
        }
    }
    let tracks = tracks
        .into_iter()
        .filter_map(|(property, keyframes)| track(property, keyframes, &base))
        .collect();
    KeyframeEffect {
        timing: timing.clone(),
        tracks,
    }
}

impl<T: Sync> Document<T> {
    pub fn animate(
        &mut self,
        element: NodeId,
        keyframes: &[ScriptKeyframe<'_>],
        timing: &EffectTiming<'_>,
    ) -> Result<ScriptAnimationId, AnimationError> {
        if !timing.delay.is_finite()
            || timing.duration.is_nan()
            || timing.duration < 0.0
            || timing.iterations.is_nan()
            || timing.iterations < 0.0
        {
            return Err(AnimationError::InvalidTiming);
        }
        let offsets = computed_offsets(keyframes)?;
        let engine = self.style_engine();
        let easing = engine
            .parse_easing(timing.easing)
            .ok_or(AnimationError::InvalidEasing)?;
        let mut declared = Vec::with_capacity(keyframes.len());
        for (keyframe, offset) in keyframes.iter().zip(offsets) {
            let easing = match keyframe.easing {
                Some(text) => engine
                    .parse_easing(text)
                    .ok_or(AnimationError::InvalidEasing)?,
                None => linear(),
            };
            let properties: Vec<(Cow<'_, str>, &str)> = keyframe
                .properties
                .iter()
                .filter_map(|&(name, value)| Some((keyframe_property(name)?, value)))
                .filter(|(property, _)| engine.is_animatable_property(property))
                .collect();
            let block =
                engine.keyframe_block(properties.iter().map(|(property, value)| CssDeclaration {
                    property,
                    value: Cow::Borrowed(value),
                    important: false,
                }));
            declared.push(DeclaredKeyframe {
                offset,
                easing,
                block,
            });
        }
        let script = &mut self.animations_mut().script;
        script.next += 1;
        let id = ScriptAnimationId(script.next);
        script.animations.push(ScriptAnimation {
            id,
            node: element,
            timing: Timing {
                delay: timing.delay / 1000.0,
                duration: timing.duration / 1000.0,
                iterations: timing.iterations,
                direction: timing.direction,
                fill: timing.fill,
                easing,
            },
            effect: Effect::Declared(declared.into_boxed_slice()),
            start_time: None,
            hold_time: Some(0.0),
            pending_play: true,
            finished: false,
            released: false,
        });
        script.owed.push(element);
        self.note_visual_mutation();
        Ok(id)
    }

    pub fn play_animation(&mut self, id: ScriptAnimationId) {
        let now = self.animations().now();
        let script = &mut self.animations_mut().script;
        let Some(index) = script.index(id) else {
            if script
                .completed
                .get(&id)
                .is_none_or(|completed| completed.removed)
            {
                return;
            }
            let Some(Completed { mut animation, .. }) = script.completed.remove(&id) else {
                return;
            };
            animation.hold_time = Some(0.0);
            animation.start_time = None;
            animation.pending_play = true;
            animation.finished = false;
            script.owed.push(animation.node);
            script.insert(animation);
            self.note_visual_mutation();
            return;
        };
        let animation = &mut script.animations[index];
        let end = animation.timing.end_time();
        let current = animation.current_time(now);
        if animation.pending_play
            || (animation.start_time.is_some() && current.is_some_and(|time| time < end))
        {
            return;
        }
        animation.hold_time = match current {
            Some(time) if time < end => Some(time),
            _ => Some(0.0),
        };
        animation.start_time = None;
        animation.pending_play = true;
        animation.finished = false;
        script.owed.push(animation.node);
        self.note_visual_mutation();
    }

    pub fn pause_animation(&mut self, id: ScriptAnimationId) {
        let now = self.animations().now();
        let script = &mut self.animations_mut().script;
        let Some(index) = script.index(id) else {
            return;
        };
        let animation = &mut script.animations[index];
        if animation.start_time.is_none() && !animation.pending_play {
            return;
        }
        animation.hold_time = Some(animation.current_time(now).unwrap_or(0.0));
        animation.start_time = None;
        animation.pending_play = false;
        animation.finished = false;
        script.owed.push(animation.node);
        self.note_visual_mutation();
    }

    pub fn finish_animation(&mut self, id: ScriptAnimationId) -> Result<(), AnimationError> {
        let now = self.animations().now();
        let script = &mut self.animations_mut().script;
        let Some(index) = script.index(id) else {
            return Ok(());
        };
        let animation = &mut script.animations[index];
        let end = animation.timing.end_time();
        if !end.is_finite() {
            return Err(AnimationError::InvalidState);
        }
        animation.start_time = Some(now - end);
        animation.hold_time = None;
        animation.pending_play = false;
        animation.finished = true;
        let node = animation.node;
        if animation.timing.fills_forwards() {
            for replaced in remove_replaced(&mut script.animations) {
                script.complete(replaced, true);
            }
        } else {
            let animation = script.animations.remove(index);
            script.complete(animation, false);
        }
        script.owed.push(node);
        self.note_visual_mutation();
        Ok(())
    }

    pub fn cancel_animation(&mut self, id: ScriptAnimationId) {
        let script = &mut self.animations_mut().script;
        let Some(index) = script.index(id) else {
            script.completed.remove(&id);
            return;
        };
        let animation = script.animations.remove(index);
        script.owed.push(animation.node);
        self.note_visual_mutation();
    }

    pub fn release_animation(&mut self, id: ScriptAnimationId) {
        let script = &mut self.animations_mut().script;
        if script.completed.remove(&id).is_some() {
            return;
        }
        if let Some(index) = script.index(id) {
            script.animations[index].released = true;
        }
    }

    pub(crate) fn refresh_script_samples(&self) {
        let now = self.animations().now();
        let mut table = self
            .root_node()
            .script_samples()
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        table.clear();
        for animation in &self.animations().script.animations {
            let (Some(effect), Some(time)) = (animation.built(), animation.current_time(now))
            else {
                continue;
            };
            effect.sample(time, table.entry(animation.node).or_default());
        }
        table.retain(|_, values| !values.is_empty());
    }

    pub(crate) fn step_script_animations(
        &mut self,
        now: f64,
        shift: f64,
        tick: bool,
    ) -> ScriptStep {
        let mut step = ScriptStep {
            hinted: Vec::new(),
            moved: false,
            finished: false,
        };
        if self.animations().script.animations.is_empty() {
            return step;
        }
        let mut animations = std::mem::take(&mut self.animations_mut().script.animations);
        let mut ended = Vec::new();
        for animation in &mut animations {
            if !animation.needs_ticks() {
                continue;
            }
            let skipped = self.in_skipped_subtree(animation.node);
            if animation.pending_play {
                if tick && !skipped {
                    animation.start_time = Some(now - animation.hold_time.take().unwrap_or(0.0));
                    animation.pending_play = false;
                    step.moved = true;
                    step.hinted.push(animation.node);
                }
                continue;
            }
            if skipped {
                if let Some(start) = &mut animation.start_time {
                    *start += shift;
                }
                continue;
            }
            if animation.reached_end(now) {
                animation.finished = true;
                step.finished = true;
                step.moved = true;
                step.hinted.push(animation.node);
                ended.push(animation.id);
            } else if tick {
                step.hinted.push(animation.node);
            }
        }
        let mut completed = Vec::new();
        if !ended.is_empty() {
            let mut index = 0;
            while index < animations.len() {
                if animations[index].finished && !animations[index].timing.fills_forwards() {
                    completed.push((animations.remove(index), false));
                } else {
                    index += 1;
                }
            }
            completed.extend(
                remove_replaced(&mut animations)
                    .into_iter()
                    .map(|animation| (animation, true)),
            );
        }
        let script = &mut self.animations_mut().script;
        script.animations = animations;
        for (animation, replaced) in completed {
            script.complete(animation, replaced);
        }
        step.hinted.retain(|&node| self.is_connected(node));
        step.hinted.sort_unstable_by_key(|node| node.arena_key());
        step.hinted.dedup();
        step
    }

    pub(crate) fn settle_script_animations(&mut self, traversed: bool) -> bool {
        if self.animations().script.is_empty() {
            return false;
        }
        let mut owed = std::mem::take(&mut self.animations_mut().script.owed);
        owed.extend(self.build_script_effects());
        let handle = self.animations().context_handle();
        {
            let sets = handle.sets.read();
            for node in self.animations().script.nodes() {
                let Some(live) = self.get(node).filter(|_| self.is_connected(node)) else {
                    continue;
                };
                let css = traversed
                    && sets.contains_key(&AnimationSetKey::new_for_non_pseudo(OpaqueNode(
                        node.arena_key(),
                    )));
                if !live.may_have_animations() || css {
                    live.set_may_have_animations(true);
                    owed.push(node);
                }
            }
        }
        self.refresh_script_samples();
        owed.retain(|&node| self.get(node).is_some() && self.is_connected(node));
        if owed.is_empty() {
            return false;
        }
        owed.sort_unstable_by_key(|node| node.arena_key());
        owed.dedup();
        let root = self.hint_animated_elements(&owed);
        let _ = self.recascade_animated_elements(root);
        true
    }

    fn build_script_effects(&mut self) -> Vec<NodeId> {
        let pending: Vec<usize> = self
            .animations()
            .script
            .animations
            .iter()
            .enumerate()
            .filter(|(_, animation)| matches!(animation.effect, Effect::Declared(_)))
            .filter(|(_, animation)| {
                self.get(animation.node).is_some_and(|node| {
                    node.is_element()
                        && self.is_connected(animation.node)
                        && node.computed_style().is_some()
                })
            })
            .map(|(index, _)| index)
            .collect();
        if pending.is_empty() {
            return Vec::new();
        }
        let built: Vec<(usize, KeyframeEffect)> = {
            let script = &self.animations().script;
            let guards = self.style_engine().rule_guards();
            let snapshots = SnapshotMap::new();
            let shared = SharedStyleContext {
                stylist: self.style_engine().stylist(),
                visited_styles_enabled: false,
                options: StyleSystemOptions::default(),
                guards: guards.guards(),
                current_time_for_animations: self.animations().now(),
                traversal_flags: TraversalFlags::empty(),
                snapshot_map: &snapshots,
                animations: self.animations().context_handle(),
                registered_speculative_painters: &NO_PAINTERS,
            };
            let _thread_state = LayoutThreadStateGuard::enter();
            let mut thread_local = ThreadLocalStyleContext::new();
            pending
                .iter()
                .filter_map(|&index| {
                    let animation = &script.animations[index];
                    let Effect::Declared(keyframes) = &animation.effect else {
                        return None;
                    };
                    let element = self.get(animation.node)?;
                    let primary = element.computed_style()?;
                    Some((
                        index,
                        build_effect(
                            element,
                            &shared,
                            &mut thread_local,
                            &primary,
                            &animation.timing,
                            keyframes,
                        ),
                    ))
                })
                .collect()
        };
        let script = &mut self.animations_mut().script;
        let mut finished = false;
        let nodes = built
            .into_iter()
            .map(|(index, effect)| {
                let animation = &mut script.animations[index];
                animation.effect = Effect::Built(StdArc::new(effect));
                finished |= animation.finished;
                animation.node
            })
            .collect();
        if finished {
            for replaced in remove_replaced(&mut script.animations) {
                script.complete(replaced, true);
            }
        }
        nodes
    }
}

impl<T> Document<T> {
    pub(crate) fn forget_script_animations(&mut self, ids: &[NodeId]) {
        if self.animations().script.holds_nothing() {
            return;
        }
        self.animations_mut().script.forget(ids);
        let mut table = self
            .root_node()
            .script_samples()
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        table.retain(|node, _| !ids.contains(node));
    }
}

fn remove_replaced(animations: &mut Vec<ScriptAnimation>) -> Vec<ScriptAnimation> {
    let replaceable = |animation: &ScriptAnimation| {
        animation.finished && animation.timing.fills_forwards() && animation.built().is_some()
    };
    let mut replaced = Vec::new();
    for (index, animation) in animations.iter().enumerate() {
        if !replaceable(animation) {
            continue;
        }
        let Some(effect) = animation.built() else {
            continue;
        };
        let covered = effect.properties().all(|property| {
            animations[index + 1..].iter().any(|later| {
                later.node == animation.node
                    && replaceable(later)
                    && later
                        .built()
                        .is_some_and(|later| later.track(property).is_some())
            })
        });
        if covered {
            replaced.push(animation.id);
        }
    }
    let mut removed = Vec::new();
    let mut index = 0;
    while index < animations.len() {
        if replaced.contains(&animations[index].id) {
            removed.push(animations.remove(index));
        } else {
            index += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use stylo::properties::animated_properties::AnimationValueMap;

    use super::{AnimationError, EffectTiming, FillMode, PlaybackDirection, ScriptKeyframe};
    use crate::test_common::Doc;
    use crate::tree::document::NodeId;

    const PAGE: &str = "
        page { display: flex; width: 800px; height: 600px; }
        .card { width: 100px; height: 100px; }
        @keyframes fade { from { opacity: 1; } to { opacity: 0.5; } }
        @keyframes nudge { from { transform: translateX(0px); }
                           to { transform: translateX(10px); } }";

    fn card() -> (Doc, NodeId) {
        let mut doc = Doc::with_css(PAGE);
        let root = doc.root;
        let card = doc.el(root, "view.card");
        doc.flush();
        doc.dom.advance_animations(0.0);
        (doc, card)
    }

    fn keyframe<'a>(properties: &[(&'a str, &'a str)]) -> ScriptKeyframe<'a> {
        ScriptKeyframe {
            properties: properties.to_vec(),
            ..ScriptKeyframe::default()
        }
    }

    fn slide() -> [ScriptKeyframe<'static>; 2] {
        [
            keyframe(&[("transform", "translateX(0px)")]),
            keyframe(&[("transform", "translateX(100px)")]),
        ]
    }

    fn timing(duration: f64) -> EffectTiming<'static> {
        EffectTiming {
            duration,
            ..EffectTiming::default()
        }
    }

    fn endless(duration: f64) -> EffectTiming<'static> {
        EffectTiming {
            iterations: f64::INFINITY,
            ..timing(duration)
        }
    }

    fn at(doc: &mut Doc, now: f64) {
        doc.dom.advance_animations(now);
        doc.flush();
    }

    fn running(
        doc: &mut Doc,
        card: NodeId,
        keyframes: &[ScriptKeyframe<'_>],
        timing: &EffectTiming<'_>,
    ) {
        doc.dom.animate(card, keyframes, timing).expect("valid");
        doc.flush();
        at(doc, 0.0);
    }

    #[test]
    fn an_animation_shows_its_first_keyframe_at_the_flush_and_starts_at_the_next_tick() {
        let (mut doc, card) = card();
        doc.dom
            .animate(card, &slide(), &timing(1000.0))
            .expect("valid keyframes and timing");
        assert_eq!(
            doc.value(card, "transform"),
            "none",
            "nothing until a flush"
        );
        doc.flush();
        assert_eq!(doc.value(card, "transform"), "translateX(0px)");
        assert!(doc.dom.get(card).unwrap().animates_transform());
        at(&mut doc, 0.25);
        assert_eq!(
            doc.value(card, "transform"),
            "translateX(0px)",
            "it starts here"
        );
        at(&mut doc, 0.75);
        assert_eq!(doc.value(card, "transform"), "translateX(50px)");
        at(&mut doc, 1.5);
        assert_eq!(doc.value(card, "transform"), "none", "fill none ends it");
        assert!(!doc.dom.get(card).unwrap().animates_transform());
        assert!(
            doc.dom.animations().script.is_empty(),
            "it leaves the set the driver steps"
        );
        assert!(
            !doc.dom.animations().script.holds_nothing(),
            "the id keeps it"
        );
    }

    #[test]
    fn pause_holds_the_current_time_and_play_resumes_at_the_next_tick() {
        let (mut doc, card) = card();
        let id = doc.dom.animate(card, &slide(), &timing(1000.0)).unwrap();
        doc.flush();
        at(&mut doc, 0.0);
        at(&mut doc, 0.25);
        doc.dom.pause_animation(id);
        doc.flush();
        at(&mut doc, 0.75);
        assert_eq!(doc.value(card, "transform"), "translateX(25px)", "paused");
        assert!(
            !doc.dom.has_active_animations(),
            "a paused animation asks for no frame"
        );
        doc.dom.play_animation(id);
        doc.flush();
        assert!(doc.dom.has_active_animations());
        at(&mut doc, 1.0);
        assert_eq!(
            doc.value(card, "transform"),
            "translateX(25px)",
            "resolved here"
        );
        at(&mut doc, 1.25);
        assert_eq!(doc.value(card, "transform"), "translateX(50px)", "resumed");
    }

    #[test]
    fn a_pause_before_the_flush_holds_the_first_keyframe() {
        let (mut doc, card) = card();
        let id = doc.dom.animate(card, &slide(), &timing(1000.0)).unwrap();
        doc.dom.pause_animation(id);
        doc.flush();
        at(&mut doc, 0.5);
        assert_eq!(doc.value(card, "transform"), "translateX(0px)");
    }

    #[test]
    fn cancel_removes_the_effect_and_the_id() {
        let (mut doc, card) = card();
        let id = doc.dom.animate(card, &slide(), &timing(1000.0)).unwrap();
        doc.flush();
        at(&mut doc, 0.0);
        at(&mut doc, 0.5);
        doc.dom.cancel_animation(id);
        doc.flush();
        assert_eq!(doc.value(card, "transform"), "none");
        assert!(!doc.dom.has_active_animations());
        doc.dom.play_animation(id);
        doc.flush();
        assert_eq!(
            doc.value(card, "transform"),
            "none",
            "a cancelled id names nothing"
        );
    }

    #[test]
    fn finish_jumps_to_the_end_and_refuses_an_endless_animation() {
        let (mut doc, card) = card();
        let filling = EffectTiming {
            fill: FillMode::Forwards,
            iterations: 2.0,
            ..timing(1000.0)
        };
        let id = doc.dom.animate(card, &slide(), &filling).unwrap();
        doc.flush();
        at(&mut doc, 0.0);
        at(&mut doc, 0.25);
        doc.dom
            .finish_animation(id)
            .expect("a finite animation finishes");
        doc.flush();
        assert_eq!(doc.value(card, "transform"), "translateX(100px)");
        at(&mut doc, 5.0);
        assert_eq!(
            doc.value(card, "transform"),
            "translateX(100px)",
            "it fills"
        );
        let id = doc.dom.animate(card, &slide(), &endless(1000.0)).unwrap();
        assert_eq!(
            doc.dom.finish_animation(id),
            Err(AnimationError::InvalidState),
            "before its flush"
        );
        doc.flush();
        assert_eq!(
            doc.dom.finish_animation(id),
            Err(AnimationError::InvalidState),
            "after its flush"
        );
    }

    #[test]
    fn script_animations_compose_over_css_animations_in_creation_order() {
        let (mut doc, card) = card();
        doc.set_inline(card, "animation: nudge 1s linear infinite");
        doc.flush();
        doc.dom.animate(card, &slide(), &timing(1000.0)).unwrap();
        let later = [
            keyframe(&[("transform", "translateY(0px)")]),
            keyframe(&[("transform", "translateY(100px)")]),
        ];
        doc.dom.animate(card, &later, &timing(1000.0)).unwrap();
        doc.flush();
        at(&mut doc, 0.0);
        at(&mut doc, 0.5);
        assert_eq!(doc.value(card, "transform"), "translateY(50px)");
    }

    #[test]
    fn the_element_style_changing_or_display_none_leaves_it_running() {
        let (mut doc, card) = card();
        running(&mut doc, card, &slide(), &timing(1000.0));
        at(&mut doc, 0.25);
        doc.set_inline(card, "animation: fade 1s linear infinite");
        doc.flush();
        at(&mut doc, 0.5);
        assert_eq!(doc.value(card, "transform"), "translateX(50px)");
        doc.set_inline(card, "display: none");
        doc.flush();
        at(&mut doc, 0.6);
        assert_eq!(
            doc.value(card, "transform"),
            "translateX(60px)",
            "display: none"
        );
        doc.set_inline(card, "");
        doc.flush();
        at(&mut doc, 0.75);
        assert_eq!(doc.value(card, "transform"), "translateX(75px)");
    }

    #[test]
    fn keyframes_read_idl_attribute_names_offsets_and_per_keyframe_easings() {
        let (mut doc, card) = card();
        let keyframes = [
            keyframe(&[
                ("opacity", "0"),
                ("backgroundColor", "rgb(0, 0, 0)"),
                ("background-color", "rgb(255, 0, 0)"),
                ("animationTimingFunction", "steps(1)"),
            ]),
            ScriptKeyframe {
                offset: Some(0.25),
                easing: Some("steps(1, end)"),
                properties: vec![("opacity", "0.5"), ("backgroundColor", "rgb(0, 0, 200)")],
            },
            keyframe(&[("opacity", "1"), ("backgroundColor", "rgb(0, 0, 200)")]),
        ];
        running(&mut doc, card, &keyframes, &timing(1000.0));
        at(&mut doc, 0.125);
        assert_eq!(doc.value(card, "opacity"), "0.25");
        assert_eq!(doc.value(card, "background-color"), "rgb(0, 0, 100)");
        at(&mut doc, 0.5);
        assert_eq!(
            doc.value(card, "opacity"),
            "0.5",
            "the keyframe's own easing"
        );
    }

    #[test]
    fn the_effect_easing_applies_to_the_whole_iteration() {
        let (mut doc, card) = card();
        let keyframes = [
            keyframe(&[("opacity", "0")]),
            keyframe(&[("opacity", "0.5")]),
            keyframe(&[("opacity", "1")]),
        ];
        let stepped = EffectTiming {
            easing: "steps(2, end)",
            ..timing(1000.0)
        };
        running(&mut doc, card, &keyframes, &stepped);
        at(&mut doc, 0.3);
        assert_eq!(doc.value(card, "opacity"), "0");
        at(&mut doc, 0.6);
        assert_eq!(doc.value(card, "opacity"), "0.5");
    }

    #[test]
    fn keyframes_at_one_offset_stay_apart() {
        let (mut doc, card) = card();
        let keyframes = [
            keyframe(&[("opacity", "0")]),
            ScriptKeyframe {
                offset: Some(0.5),
                ..keyframe(&[("opacity", "0.2")])
            },
            ScriptKeyframe {
                offset: Some(0.5),
                ..keyframe(&[("opacity", "0.8")])
            },
            keyframe(&[("opacity", "1")]),
        ];
        running(&mut doc, card, &keyframes, &timing(1000.0));
        at(&mut doc, 0.25);
        assert_eq!(doc.value(card, "opacity"), "0.1");
        at(&mut doc, 0.75);
        assert_eq!(doc.value(card, "opacity"), "0.9");
    }

    #[test]
    fn a_missing_first_keyframe_takes_the_element_value_without_animations() {
        let (mut doc, card) = card();
        doc.set_inline(card, "opacity: 0.2");
        doc.flush();
        running(
            &mut doc,
            card,
            &[keyframe(&[("opacity", "1")])],
            &timing(1000.0),
        );
        at(&mut doc, 0.5);
        assert_eq!(doc.value(card, "opacity"), "0.6");
    }

    #[test]
    fn zero_and_infinite_durations_follow_the_timing_model() {
        let (mut doc, instant) = card();
        let zero = EffectTiming {
            fill: FillMode::Forwards,
            ..timing(0.0)
        };
        running(&mut doc, instant, &slide(), &zero);
        assert_eq!(doc.value(instant, "transform"), "translateX(100px)");
        let (mut doc, endless_card) = card();
        running(&mut doc, endless_card, &slide(), &timing(f64::INFINITY));
        at(&mut doc, 50.0);
        assert_eq!(doc.value(endless_card, "transform"), "translateX(0px)");
        assert!(doc.dom.has_active_animations());
    }

    #[test]
    fn alternate_iterations_run_backwards_every_second_time() {
        let (mut doc, card) = card();
        let alternate = EffectTiming {
            direction: PlaybackDirection::Alternate,
            iterations: 2.0,
            ..timing(1000.0)
        };
        running(&mut doc, card, &slide(), &alternate);
        at(&mut doc, 0.25);
        assert_eq!(doc.value(card, "transform"), "translateX(25px)");
        at(&mut doc, 1.25);
        assert_eq!(doc.value(card, "transform"), "translateX(75px)");
    }

    fn filling(duration: f64) -> EffectTiming<'static> {
        EffectTiming {
            fill: FillMode::Forwards,
            ..timing(duration)
        }
    }

    fn sampled(doc: &Doc, card: NodeId) -> bool {
        doc.dom
            .root_node()
            .script_samples()
            .read()
            .unwrap()
            .contains_key(&card)
    }

    #[test]
    fn a_finished_animation_that_later_fills_cover_is_removed_and_kept() {
        let (mut doc, card) = card();
        let first = doc.dom.animate(card, &slide(), &filling(100.0)).unwrap();
        let second = doc.dom.animate(card, &slide(), &filling(100.0)).unwrap();
        doc.flush();
        at(&mut doc, 0.0);
        at(&mut doc, 1.0);
        assert_eq!(doc.value(card, "transform"), "translateX(100px)");
        let script = &doc.dom.animations().script;
        assert_eq!(script.nodes().count(), 1, "the removed one is not stepped");
        assert!(
            script.completed[&first].removed,
            "its replace state is removed"
        );
        doc.dom.play_animation(first);
        doc.flush();
        assert!(
            !doc.dom.has_active_animations(),
            "a play leaves a removed animation removed"
        );
        assert_eq!(doc.dom.animations().script.nodes().count(), 1);
        doc.dom.release_animation(first);
        assert!(doc.dom.animations().script.completed.is_empty());
        doc.dom.cancel_animation(second);
        doc.flush();
        assert_eq!(doc.value(card, "transform"), "none");
        assert!(doc.dom.animations().script.holds_nothing());
    }

    #[test]
    fn a_completed_animation_is_neither_stepped_nor_sampled() {
        let (mut doc, card) = card();
        doc.dom.animate(card, &slide(), &timing(100.0)).unwrap();
        doc.flush();
        at(&mut doc, 0.0);
        assert!(sampled(&doc, card));
        at(&mut doc, 1.0);
        let script = &doc.dom.animations().script;
        assert!(
            script.animations.is_empty(),
            "outside the set every step walks"
        );
        assert_eq!(script.completed.len(), 1);
        assert!(!script.needs_steps());
        assert!(!sampled(&doc, card), "nothing in the cascade's table");
        assert!(!doc.dom.has_active_animations());
        assert!(!doc.dom.get(card).unwrap().animates_transform());
        doc.dom.remove_element(card);
        doc.dom.drop_element(card);
        assert!(
            doc.dom.animations().script.holds_nothing(),
            "freeing the element forgets it"
        );
    }

    #[test]
    fn play_after_a_natural_finish_runs_it_again_from_the_start() {
        let (mut doc, card) = card();
        let id = doc.dom.animate(card, &slide(), &timing(1000.0)).unwrap();
        doc.flush();
        at(&mut doc, 0.0);
        at(&mut doc, 1.5);
        assert_eq!(doc.value(card, "transform"), "none");
        doc.dom.play_animation(id);
        doc.flush();
        assert_eq!(doc.value(card, "transform"), "translateX(0px)");
        assert!(doc.dom.has_active_animations());
        at(&mut doc, 2.0);
        at(&mut doc, 2.5);
        assert_eq!(doc.value(card, "transform"), "translateX(50px)", "rewound");
        at(&mut doc, 3.5);
        assert_eq!(doc.value(card, "transform"), "none", "and finished again");
        assert!(doc.dom.animations().script.is_empty());
    }

    #[test]
    fn play_after_finish_runs_it_again_with_or_without_a_fill() {
        for fill in [FillMode::None, FillMode::Forwards] {
            let (mut doc, card) = card();
            let timing = EffectTiming {
                fill,
                ..timing(1000.0)
            };
            let id = doc.dom.animate(card, &slide(), &timing).unwrap();
            doc.flush();
            at(&mut doc, 0.0);
            at(&mut doc, 0.25);
            doc.dom.finish_animation(id).unwrap();
            doc.flush();
            doc.dom.play_animation(id);
            doc.flush();
            at(&mut doc, 0.5);
            at(&mut doc, 0.75);
            assert_eq!(
                doc.value(card, "transform"),
                "translateX(25px)",
                "{fill:?} rewinds"
            );
        }
    }

    #[test]
    fn a_released_animation_lives_while_it_contributes() {
        let (mut doc, card) = card();
        let running = doc.dom.animate(card, &slide(), &timing(1000.0)).unwrap();
        doc.flush();
        at(&mut doc, 0.0);
        doc.dom.release_animation(running);
        at(&mut doc, 0.5);
        assert_eq!(doc.value(card, "transform"), "translateX(50px)", "it runs");
        at(&mut doc, 1.5);
        assert!(
            doc.dom.animations().script.holds_nothing(),
            "its end drops it"
        );

        let filled = doc.dom.animate(card, &slide(), &filling(100.0)).unwrap();
        doc.flush();
        at(&mut doc, 2.0);
        at(&mut doc, 3.0);
        doc.dom.release_animation(filled);
        doc.flush();
        assert_eq!(
            doc.value(card, "transform"),
            "translateX(100px)",
            "it fills"
        );
        assert_eq!(doc.dom.animations().script.nodes().count(), 1);
        let later = doc.dom.animate(card, &slide(), &filling(100.0)).unwrap();
        doc.flush();
        at(&mut doc, 4.0);
        at(&mut doc, 5.0);
        let script = &doc.dom.animations().script;
        assert_eq!(script.nodes().count(), 1, "its replacement drops it");
        assert!(script.completed.is_empty());
        assert!(script.index(later).is_some());

        let finished = doc.dom.animate(card, &slide(), &timing(100.0)).unwrap();
        doc.flush();
        at(&mut doc, 6.0);
        at(&mut doc, 7.0);
        assert_eq!(doc.dom.animations().script.completed.len(), 1);
        doc.dom.release_animation(finished);
        assert!(doc.dom.animations().script.completed.is_empty());
        doc.dom.play_animation(finished);
        assert_eq!(doc.dom.animations().script.nodes().count(), 1);
    }

    #[test]
    fn invalid_timing_easing_and_offsets_throw() {
        let (mut doc, card) = card();
        let backwards = vec![
            ScriptKeyframe {
                offset: Some(0.5),
                ..ScriptKeyframe::default()
            },
            ScriptKeyframe {
                offset: Some(0.25),
                ..ScriptKeyframe::default()
            },
        ];
        for (keyframes, timing, error) in [
            (
                slide().to_vec(),
                timing(-1.0),
                AnimationError::InvalidTiming,
            ),
            (
                slide().to_vec(),
                EffectTiming {
                    iterations: f64::NAN,
                    ..timing(1.0)
                },
                AnimationError::InvalidTiming,
            ),
            (
                slide().to_vec(),
                EffectTiming {
                    easing: "linear, ease",
                    ..timing(1.0)
                },
                AnimationError::InvalidEasing,
            ),
            (backwards, timing(1.0), AnimationError::InvalidOffsets),
        ] {
            assert_eq!(doc.dom.animate(card, &keyframes, &timing), Err(error));
        }
        assert!(
            doc.dom.animations().script.is_empty(),
            "a refused call records nothing"
        );
    }

    #[test]
    fn missing_offsets_are_spaced_evenly() {
        let keyframe = |offset| ScriptKeyframe {
            offset,
            ..ScriptKeyframe::default()
        };
        assert_eq!(
            super::computed_offsets(&[keyframe(None), keyframe(None), keyframe(None)]),
            Ok(vec![0.0, 0.5, 1.0])
        );
        assert_eq!(
            super::computed_offsets(&[
                keyframe(None),
                keyframe(Some(0.5)),
                keyframe(None),
                keyframe(None),
            ]),
            Ok(vec![0.0, 0.5, 0.75, 1.0])
        );
        assert_eq!(super::computed_offsets(&[keyframe(None)]), Ok(vec![1.0]));
    }

    fn curve_delta(doc: &Doc, at: f64) -> String {
        let frame = doc.dom.committed_frame().expect("a committed frame");
        let slot = &frame.animation_slots()[0];
        let mut values = AnimationValueMap::default();
        format!(
            "{:?}",
            slot.sample(Some(at), &frame.committed_offsets(), &mut values)
                .delta
        )
    }

    #[test]
    fn a_transform_animation_exports_a_curve_the_painter_samples_with_the_effect() {
        let (mut doc, card) = card();
        doc.dom.animate(card, &slide(), &endless(1000.0)).unwrap();
        doc.dom.render();
        assert!(
            doc.dom
                .committed_frame()
                .unwrap()
                .animation_slots()
                .is_empty(),
            "a pending play does not export"
        );
        doc.dom.advance_animations(0.25);
        doc.dom.render();
        let frame = doc.dom.committed_frame().unwrap();
        assert_eq!(frame.animation_slots().len(), 1);
        assert_eq!(frame.animation_slots()[0].node, card);
        assert_eq!(doc.value(card, "transform"), "translateX(0px)");
        assert_eq!(
            curve_delta(&doc, 0.75),
            "Affine([1.0, 0.0, 0.0, 1.0, 50.0, 0.0])",
            "the curve moves what the cascade would at 0.75"
        );
        doc.dom.advance_animations(0.75);
        assert_eq!(doc.value(card, "transform"), "translateX(50px)");
    }

    #[test]
    fn a_pause_commits_a_curve_that_holds() {
        let (mut doc, card) = card();
        let id = doc.dom.animate(card, &slide(), &endless(1000.0)).unwrap();
        doc.dom.render();
        doc.dom.advance_animations(0.25);
        doc.dom.render();
        assert_ne!(
            curve_delta(&doc, 0.5),
            curve_delta(&doc, 0.75),
            "the curve runs"
        );
        doc.dom.advance_animations(0.5);
        doc.dom.render();
        doc.dom.pause_animation(id);
        doc.dom.render();
        assert_eq!(
            curve_delta(&doc, 0.75),
            curve_delta(&doc, 1.5),
            "the curve holds"
        );
        assert_eq!(
            doc.value(card, "transform"),
            "translateX(25px)",
            "started at the tick at 0.25, paused at 0.5"
        );
    }

    #[test]
    fn an_element_in_a_shadow_tree_animates_too() {
        let (mut doc, card) = card();
        let shadow = doc
            .dom
            .attach_shadow(card, crate::tree::shadow::ShadowRootMode::Open);
        let inner = doc.dom.create_element("view", ());
        doc.dom.append_child(shadow, inner);
        doc.flush();
        running(&mut doc, inner, &slide(), &timing(1000.0));
        at(&mut doc, 0.5);
        assert_eq!(doc.value(inner, "transform"), "translateX(50px)");
    }

    #[test]
    fn removal_keeps_the_animation_and_freeing_forgets_it() {
        let (mut doc, card) = card();
        let id = doc.dom.animate(card, &slide(), &endless(1000.0)).unwrap();
        doc.flush();
        at(&mut doc, 0.0);
        doc.dom.remove_element(card);
        doc.dom.render();
        assert!(!doc.dom.animations().script.is_empty(), "removal keeps it");
        assert!(
            !doc.dom.has_active_animations(),
            "a detached element asks for no frame"
        );
        let root = doc.root;
        doc.dom.append_child(root, card);
        doc.flush();
        at(&mut doc, 0.5);
        assert_eq!(doc.value(card, "transform"), "translateX(50px)");
        doc.dom.remove_element(card);
        doc.dom.drop_element(card);
        assert!(doc.dom.animations().script.is_empty(), "freeing forgets it");
        doc.dom.pause_animation(id);
    }
}
