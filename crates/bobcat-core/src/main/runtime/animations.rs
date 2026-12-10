//! The host members `bobcat:element`'s element animations are written over:
//! web-animations-1's `Element.animate()` and the `play()`, `pause()`,
//! `cancel()` and `finish()` of the animation it answers, each forwarded to
//! `terminus`'s script animations, which own the algorithm. A browser keeps
//! an animation while script holds it; `releaseAnimation` is the realm saying
//! it no longer holds an id, since the realm's id is a number and its loss is
//! not observable here.
//!
//! JavaScript converts the timing dictionary and each keyframe object, as
//! `WebIDL` would, and the keyframes cross as primitives: per keyframe its
//! offset (a number, or null), its easing (a string, or null), the count of
//! its property pairs, and the pairs as strings. A refusal the standard
//! throws for is answered with its message rather than thrown here, so the
//! realm throws it as the error the standard names (`TypeError`, or the
//! `InvalidStateError` of a `finish()` that cannot end); a malformed call
//! from the realm's own module is an engine error and throws at once.

use std::cell::RefCell;
use std::rc::Rc;

use quickjs_rust_bridge::{HostArgument, HostValue};
use terminus::link::{
    EffectTiming, FillMode, PlaybackDirection, ScriptAnimationId, ScriptKeyframe,
};

use super::{
    DocumentSlot, MAX_EXACT_INTEGER, MainThreadError, ScriptEngine, argument, borrow_slot, install,
    node_id_argument, validate_live_element,
};
use crate::realm::string_argument;

pub(super) fn install_animation_members(
    engine: &mut ScriptEngine,
    handle: &Rc<RefCell<DocumentSlot>>,
) -> Result<(), MainThreadError> {
    let tree = Rc::clone(handle);
    install(engine, "animateElement", 7, move |arguments| {
        const NAME: &str = "bobcat-internal:host.animateElement";
        let node = node_id_argument(NAME, arguments, 0)?;
        let duration = number_argument(NAME, arguments, 1)?;
        let delay = number_argument(NAME, arguments, 2)?;
        let iterations = number_argument(NAME, arguments, 3)?;
        let direction = string_argument(NAME, arguments, 4)?;
        let fill = string_argument(NAME, arguments, 5)?;
        let easing = string_argument(NAME, arguments, 6)?;
        let keyframes = keyframes_argument(NAME, arguments.get(7..).unwrap_or_default())?;
        let Some(direction) = PlaybackDirection::from_idl(direction) else {
            return Ok(HostValue::String(format!(
                "'{direction}' is not a valid PlaybackDirection"
            )));
        };
        let Some(fill) = FillMode::from_idl(fill) else {
            return Ok(HostValue::String(format!(
                "'{fill}' is not a valid FillMode"
            )));
        };
        let timing = EffectTiming {
            delay,
            fill,
            iterations,
            duration,
            direction,
            easing,
        };
        let mut slot = borrow_slot(NAME, &tree)?;
        let document = slot.document_mut();
        validate_live_element(document, NAME, node)?;
        Ok(match document.animate(node, &keyframes, &timing) {
            #[expect(
                clippy::cast_precision_loss,
                reason = "animation ids count up from 1, far inside an f64's integers"
            )]
            Ok(id) => HostValue::Number(id.raw() as f64),
            Err(error) => HostValue::String(error.to_string()),
        })
    })?;

    let tree = Rc::clone(handle);
    install(engine, "playAnimation", 1, move |arguments| {
        const NAME: &str = "bobcat-internal:host.playAnimation";
        let id = animation_id_argument(NAME, arguments)?;
        borrow_slot(NAME, &tree)?.document_mut().play_animation(id);
        Ok(HostValue::Undefined)
    })?;

    let tree = Rc::clone(handle);
    install(engine, "pauseAnimation", 1, move |arguments| {
        const NAME: &str = "bobcat-internal:host.pauseAnimation";
        let id = animation_id_argument(NAME, arguments)?;
        borrow_slot(NAME, &tree)?.document_mut().pause_animation(id);
        Ok(HostValue::Undefined)
    })?;

    let tree = Rc::clone(handle);
    install(engine, "cancelAnimation", 1, move |arguments| {
        const NAME: &str = "bobcat-internal:host.cancelAnimation";
        let id = animation_id_argument(NAME, arguments)?;
        borrow_slot(NAME, &tree)?
            .document_mut()
            .cancel_animation(id);
        Ok(HostValue::Undefined)
    })?;

    let tree = Rc::clone(handle);
    install(engine, "finishAnimation", 1, move |arguments| {
        const NAME: &str = "bobcat-internal:host.finishAnimation";
        let id = animation_id_argument(NAME, arguments)?;
        Ok(
            match borrow_slot(NAME, &tree)?
                .document_mut()
                .finish_animation(id)
            {
                Ok(()) => HostValue::Undefined,
                Err(error) => HostValue::String(error.to_string()),
            },
        )
    })?;

    let tree = Rc::clone(handle);
    install(engine, "releaseAnimation", 1, move |arguments| {
        const NAME: &str = "bobcat-internal:host.releaseAnimation";
        let id = animation_id_argument(NAME, arguments)?;
        borrow_slot(NAME, &tree)?
            .document_mut()
            .release_animation(id);
        Ok(HostValue::Undefined)
    })
}

fn number_argument(
    function: &str,
    arguments: &[HostArgument<'_>],
    index: usize,
) -> Result<f64, String> {
    match argument(arguments, index) {
        HostArgument::Number(value) => Ok(value),
        _ => Err(format!("{function} expects a number for argument {index}")),
    }
}

fn animation_id_argument(
    function: &str,
    arguments: &[HostArgument<'_>],
) -> Result<ScriptAnimationId, String> {
    match argument(arguments, 0) {
        HostArgument::Number(value)
            if value >= 1.0 && value.fract() == 0.0 && value < MAX_EXACT_INTEGER =>
        {
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "a positive integer below 2^53"
            )]
            Ok(ScriptAnimationId::from_raw(value as u64))
        }
        _ => Err(format!("{function} expects an animation id")),
    }
}

fn keyframes_argument<'a>(
    function: &str,
    mut rest: &'a [HostArgument<'a>],
) -> Result<Vec<ScriptKeyframe<'a>>, String> {
    let malformed = || format!("{function} expects offset, easing, count and pairs per keyframe");
    let mut keyframes = Vec::new();
    while let [offset, easing, HostArgument::Number(count), tail @ ..] = rest {
        let offset = match *offset {
            HostArgument::Null => None,
            HostArgument::Number(offset) => Some(offset),
            _ => return Err(malformed()),
        };
        let easing = match *easing {
            HostArgument::Null => None,
            HostArgument::String(easing) => Some(easing),
            _ => return Err(malformed()),
        };
        let pairs = if count.fract() == 0.0 && *count >= 0.0 {
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "a non-negative integer; the split below bounds it"
            )]
            let pairs = *count as usize;
            pairs
        } else {
            return Err(malformed());
        };
        let Some((pairs, after)) = pairs
            .checked_mul(2)
            .and_then(|length| tail.split_at_checked(length))
        else {
            return Err(malformed());
        };
        let properties = pairs
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| match pair {
                [HostArgument::String(name), HostArgument::String(value)] => Ok((*name, *value)),
                _ => Err(malformed()),
            })
            .collect::<Result<_, _>>()?;
        keyframes.push(ScriptKeyframe {
            offset,
            easing,
            properties,
        });
        rest = after;
    }
    if rest.is_empty() {
        Ok(keyframes)
    } else {
        Err(malformed())
    }
}
