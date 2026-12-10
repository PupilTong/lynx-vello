//! web-animations-1's keyframe effect: the timing model (§4) and the effect
//! value of a keyframe effect (§5), over property tracks whose keyframe
//! values are already computed.
//!
//! [`KeyframeEffect::sample`] is the one function that turns a local time
//! into animated values. The driver writes its results into the table the
//! cascade's animations origin reads, and an exported compositor curve calls
//! it at compose time, so the painter and the cascade cannot drift apart.
//!
//! Interpolation and easing are stylo's (`Animate`, `calculate_output`); what
//! is written here is the part stylo keeps for CSS animations alone: the
//! timing model with fill, direction, iterations, a zero or an infinite
//! duration and an easing over the whole iteration, and the choice of the
//! keyframe interval, where keyframes at one offset stay apart and a
//! transformed progress outside `[0, 1]` extrapolates from the first or the
//! last interval. Only `replace` composition exists, so a track's implicit
//! first and last keyframes hold the value the element had without
//! animations when the effect was built.

use stylo::properties::animated_properties::{AnimationValue, AnimationValueMap};
use stylo::properties::{LonghandId, OwnedPropertyDeclarationId};
use stylo::values::animated::{Animate, Procedure};
use stylo::values::computed::easing::TimingFunction;
use stylo::values::generics::easing::BeforeFlag;

use crate::style::script_animation::{FillMode, PlaybackDirection};

#[derive(Clone, Debug)]
pub(crate) struct Timing {
    pub(crate) delay: f64,
    pub(crate) duration: f64,
    pub(crate) iterations: f64,
    pub(crate) direction: PlaybackDirection,
    pub(crate) fill: FillMode,
    pub(crate) easing: TimingFunction,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Before,
    Active,
    After,
}

impl Timing {
    pub(crate) fn active_duration(&self) -> f64 {
        if self.duration == 0.0 || self.iterations == 0.0 {
            0.0
        } else {
            self.duration * self.iterations
        }
    }

    pub(crate) fn end_time(&self) -> f64 {
        (self.delay + self.active_duration()).max(0.0)
    }

    pub(crate) const fn fills_forwards(&self) -> bool {
        matches!(self.fill, FillMode::Forwards | FillMode::Both)
    }

    const fn fills_backwards(&self) -> bool {
        matches!(self.fill, FillMode::Backwards | FillMode::Both)
    }

    fn epsilon(&self) -> f64 {
        if self.duration > 0.0 && self.duration.is_finite() {
            1.0 / (200.0 * self.duration)
        } else {
            1e-6
        }
    }

    pub(crate) fn in_effect(&self, local_time: f64) -> bool {
        self.transformed_progress(local_time).is_some()
    }

    #[expect(
        clippy::float_cmp,
        reason = "web-animations-1 compares the active time and the progress exactly"
    )]
    pub(crate) fn transformed_progress(&self, local_time: f64) -> Option<f64> {
        let active = self.active_duration();
        let end = self.end_time();
        let before = self.delay.min(end).max(0.0);
        let after = (self.delay + active).min(end).max(0.0);
        let phase = if local_time < before {
            Phase::Before
        } else if local_time >= after {
            Phase::After
        } else {
            Phase::Active
        };
        let active_time = match phase {
            Phase::Before if self.fills_backwards() => (local_time - self.delay).max(0.0),
            Phase::Active => local_time - self.delay,
            Phase::After if self.fills_forwards() => (local_time - self.delay).min(active).max(0.0),
            Phase::Before | Phase::After => return None,
        };
        let overall = if self.duration == 0.0 {
            if phase == Phase::Before {
                0.0
            } else {
                self.iterations
            }
        } else {
            active_time / self.duration
        };
        let mut simple = if overall.is_infinite() {
            0.0
        } else {
            overall % 1.0
        };
        if simple == 0.0
            && phase != Phase::Before
            && active_time == active
            && self.iterations != 0.0
        {
            simple = 1.0;
        }
        let current = if phase == Phase::After && self.iterations.is_infinite() {
            f64::INFINITY
        } else if simple == 1.0 {
            overall.floor() - 1.0
        } else {
            overall.floor()
        };
        let odd = current.is_finite() && current % 2.0 != 0.0;
        let forwards = match self.direction {
            PlaybackDirection::Normal => true,
            PlaybackDirection::Reverse => false,
            PlaybackDirection::Alternate => !odd,
            PlaybackDirection::AlternateReverse => odd,
        };
        let directed = if forwards { simple } else { 1.0 - simple };
        let flag = if (phase == Phase::Before && forwards) || (phase == Phase::After && !forwards) {
            BeforeFlag::Set
        } else {
            BeforeFlag::Unset
        };
        Some(self.easing.calculate_output(directed, flag, self.epsilon()))
    }
}

#[derive(Clone, Debug)]
pub(crate) struct TrackKeyframe {
    pub(crate) offset: f64,
    pub(crate) easing: TimingFunction,
    pub(crate) value: AnimationValue,
}

#[derive(Clone, Debug)]
pub(crate) struct Track {
    pub(crate) property: LonghandId,
    pub(crate) keyframes: Box<[TrackKeyframe]>,
}

impl Track {
    #[expect(
        clippy::float_cmp,
        reason = "web-animations-1 compares keyframe offsets exactly"
    )]
    fn value_at(&self, progress: f64, epsilon: f64) -> Option<AnimationValue> {
        let keyframes = &*self.keyframes;
        let at = |offset: f64| {
            keyframes
                .iter()
                .filter(|keyframe| keyframe.offset == offset)
                .count()
        };
        if progress < 0.0 && at(0.0) > 1 {
            return keyframes.first().map(|keyframe| keyframe.value.clone());
        }
        if progress >= 1.0 && at(1.0) > 1 {
            return keyframes.last().map(|keyframe| keyframe.value.clone());
        }
        let start = keyframes
            .iter()
            .rposition(|keyframe| keyframe.offset <= progress && keyframe.offset < 1.0)
            .or_else(|| {
                keyframes
                    .iter()
                    .rposition(|keyframe| keyframe.offset == 0.0)
            })?;
        let from = &keyframes[start];
        let Some(to) = keyframes.get(start + 1) else {
            return Some(from.value.clone());
        };
        let distance = (progress - from.offset) / (to.offset - from.offset);
        let eased = from
            .easing
            .calculate_output(distance, BeforeFlag::Unset, epsilon);
        Some(
            from.value
                .animate(&to.value, Procedure::Interpolate { progress: eased })
                .unwrap_or_else(|()| {
                    if eased < 0.5 {
                        from.value.clone()
                    } else {
                        to.value.clone()
                    }
                }),
        )
    }
}

#[derive(Clone, Debug)]
pub(crate) struct KeyframeEffect {
    pub(crate) timing: Timing,
    pub(crate) tracks: Box<[Track]>,
}

impl KeyframeEffect {
    pub(crate) fn sample(&self, local_time: f64, values: &mut AnimationValueMap) {
        let Some(progress) = self.timing.transformed_progress(local_time) else {
            return;
        };
        let epsilon = self.timing.epsilon();
        for track in &self.tracks {
            if let Some(value) = track.value_at(progress, epsilon) {
                values.insert(OwnedPropertyDeclarationId::Longhand(track.property), value);
            }
        }
    }

    pub(crate) fn properties(&self) -> impl Iterator<Item = LonghandId> + '_ {
        self.tracks.iter().map(|track| track.property)
    }

    pub(crate) fn track(&self, property: LonghandId) -> Option<&Track> {
        self.tracks.iter().find(|track| track.property == property)
    }
}
