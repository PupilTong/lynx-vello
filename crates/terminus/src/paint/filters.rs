//! CSS `filter` (filter-effects-1) and `backdrop-filter` (filter-effects-2):
//! the color adjustments as blend-mode composites, and `blur()` as an
//! offscreen bake the compose program carries.
//!
//! Both properties share this module because their value grammar is one
//! grammar; what differs is where the halves are drawn. A list splits at
//! its first `blur()`: the passes before it are drawn inside the bake, the
//! passes after it over the blurred result.
//!
//! Recorded approximations of `blur()`:
//!
//! - A second `blur()` folds into the first by variance addition. That is exact for consecutive
//!   blurs (a gaussian convolved with a gaussian is a gaussian), and an approximation when a color
//!   pass sits between them.
//! - The bake happens in device space, so σ is scaled by the mean of the two singular values of the
//!   group's local-to-viewport map: exact under rotation and uniform scale, isotropic where a
//!   non-uniform scale or a skew would make the spec's filter region anisotropic.
//!
//! A color adjustment composites a flat gray fill with `Compose::SrcAtop`
//! inside the group's innermost effect layer, so it changes color only
//! where the group has content and leaves alpha untouched. A clip open
//! around the passes is composited as an isolated layer, so they read only
//! the group's pixels. The mappings are behavioral, not colorimetric:
//! `grayscale` removes HSL saturation instead of applying the spec's
//! matrix; `brightness` below one leaks toward gray inside semi-transparent
//! pixels, and above one has the right endpoints and compressed midtones.
//! `saturate` above one is skipped because `Mix::Saturation` cannot
//! oversaturate, and `contrast` above one because no flat blend gives a
//! slope above one around the pivot.
//!
//! `backdrop-filter` applies the same split and passes to the Backdrop Root
//! Image. Both halves travel as [`Pass`] values on the frame's filter side
//! table rather than as a style the bake would re-read, because a bake runs
//! on the painter's thread with no document in reach.

use std::ops::Range;

use crate::kurbo::{Affine, Rect};
use crate::paint::display_list::DisplayList;
use crate::paint::shape::{BoxShape, with_shape};
use crate::peniko::{BlendMode, Color, Compose, Fill, Mix};

pub(crate) type Filter = stylo::values::computed::effects::Filter;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FilterPlan {
    pub(crate) before: Range<usize>,
    pub(crate) after: Range<usize>,
    pub(crate) sigma: Option<f32>,
}

pub(crate) fn plan(filters: &[Filter]) -> FilterPlan {
    let len = filters.len();
    let mut first_blur = None;
    let mut variance = 0.0_f32;
    for (index, filter) in filters.iter().enumerate() {
        if let Filter::Blur(radius) = filter {
            let sigma = radius.0.px();
            if sigma > 0.0 && sigma.is_finite() {
                variance += sigma * sigma;
                if first_blur.is_none() {
                    first_blur = Some(index);
                }
            }
        }
    }
    let Some(split) = first_blur else {
        return FilterPlan {
            before: 0..0,
            after: 0..len,
            sigma: None,
        };
    };
    FilterPlan {
        before: 0..split,
        after: (split + 1)..len,
        sigma: Some(variance.sqrt()),
    }
}

pub(crate) fn apply(
    scene: &mut DisplayList,
    filters: &[Filter],
    range: Range<usize>,
    bounds: Rect,
    transform: Affine,
) {
    for filter in &filters[clamp(range, filters.len())] {
        if let Some(pass) = adjustment_pass(filter) {
            draw_rect(scene, &pass, bounds, transform);
        }
    }
}

pub(crate) fn passes(filters: &[Filter], range: Range<usize>) -> Vec<Pass> {
    filters[clamp(range, filters.len())]
        .iter()
        .filter_map(adjustment_pass)
        .collect()
}

pub(crate) fn draw_passes_rect(
    scene: &mut DisplayList,
    passes: &[Pass],
    bounds: Rect,
    transform: Affine,
) {
    for pass in passes {
        draw_rect(scene, pass, bounds, transform);
    }
}

pub(crate) fn draw_passes_shape(
    scene: &mut DisplayList,
    passes: &[Pass],
    shape: &BoxShape,
    transform: Affine,
) {
    for pass in passes {
        with_shape!(shape, |s| scene.push_layer(
            Fill::NonZero,
            BlendMode::new(pass.mix, Compose::SrcAtop),
            pass.alpha,
            transform,
            s
        ));
        with_shape!(shape, |s| scene.fill(
            Fill::NonZero,
            transform,
            gray(pass.level),
            None,
            s
        ));
        scene.pop_layer();
    }
}

fn draw_rect(scene: &mut DisplayList, pass: &Pass, bounds: Rect, transform: Affine) {
    scene.push_layer(
        Fill::NonZero,
        BlendMode::new(pass.mix, Compose::SrcAtop),
        pass.alpha,
        transform,
        &bounds,
    );
    scene.fill(Fill::NonZero, transform, gray(pass.level), None, &bounds);
    scene.pop_layer();
}

fn clamp(range: Range<usize>, len: usize) -> Range<usize> {
    range.start.min(len)..range.end.min(len)
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Pass {
    mix: Mix,
    alpha: f32,
    level: f32,
}

fn adjustment_pass(filter: &Filter) -> Option<Pass> {
    match filter {
        Filter::Grayscale(amount) => {
            let f = amount.0.clamp(0.0, 1.0);
            (f > 0.0).then_some(Pass {
                mix: Mix::Saturation,
                alpha: f,
                level: 0.5,
            })
        }
        Filter::Saturate(amount) => {
            let f = amount.0.max(0.0);
            (f < 1.0).then_some(Pass {
                mix: Mix::Saturation,
                alpha: 1.0 - f,
                level: 0.5,
            })
        }
        Filter::Brightness(amount) => {
            let f = amount.0.max(0.0);
            if f < 1.0 {
                Some(Pass {
                    mix: Mix::Multiply,
                    alpha: 1.0,
                    level: f,
                })
            } else if f > 1.0 {
                Some(Pass {
                    mix: Mix::Screen,
                    alpha: 1.0,
                    level: 1.0 - 1.0 / f,
                })
            } else {
                None
            }
        }
        Filter::Contrast(amount) => {
            let f = amount.0.max(0.0);
            (f < 1.0).then_some(Pass {
                mix: Mix::Normal,
                alpha: 1.0 - f,
                level: 0.5,
            })
        }
        Filter::Blur(_)
        | Filter::HueRotate(_)
        | Filter::Invert(_)
        | Filter::Opacity(_)
        | Filter::Sepia(_)
        | Filter::DropShadow(_) => None,
        Filter::Url(url) => match *url {},
    }
}

fn gray(level: f32) -> Color {
    Color::new([level, level, level, 1.0])
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use stylo::values::computed::Length;
    use stylo::values::generics::{NonNegative, ZeroToOne};

    use super::*;

    #[test]
    fn grayscale_is_saturation_removal_at_alpha_f() {
        let pass = adjustment_pass(&Filter::Grayscale(ZeroToOne(0.6))).unwrap();
        assert_eq!(pass.mix, Mix::Saturation);
        assert!((pass.alpha - 0.6).abs() < 1e-6);
        assert!(adjustment_pass(&Filter::Grayscale(ZeroToOne(0.0))).is_none());
    }

    #[test]
    fn saturate_below_one_desaturates_and_above_skips() {
        let pass = adjustment_pass(&Filter::Saturate(NonNegative(0.25))).unwrap();
        assert_eq!(pass.mix, Mix::Saturation);
        assert!((pass.alpha - 0.75).abs() < 1e-6);
        assert!(adjustment_pass(&Filter::Saturate(NonNegative(1.0))).is_none());
        assert!(adjustment_pass(&Filter::Saturate(NonNegative(2.0))).is_none());
    }

    #[test]
    fn brightness_multiplies_down_and_screens_up() {
        let dim = adjustment_pass(&Filter::Brightness(NonNegative(0.5))).unwrap();
        assert_eq!(
            dim,
            Pass {
                mix: Mix::Multiply,
                alpha: 1.0,
                level: 0.5
            }
        );
        let boost = adjustment_pass(&Filter::Brightness(NonNegative(2.0))).unwrap();
        assert_eq!(boost.mix, Mix::Screen);
        assert!((boost.level - 0.5).abs() < 1e-6);
        assert!(adjustment_pass(&Filter::Brightness(NonNegative(1.0))).is_none());
    }

    #[test]
    fn contrast_below_one_mixes_toward_mid_gray() {
        let pass = adjustment_pass(&Filter::Contrast(NonNegative(0.25))).unwrap();
        assert_eq!(pass.mix, Mix::Normal);
        assert!((pass.alpha - 0.75).abs() < 1e-6);
        assert!((pass.level - 0.5).abs() < 1e-6);
        let mixed = pass.level * pass.alpha + 1.0 * (1.0 - pass.alpha);
        assert!((mixed - (1.0 * 0.25 + 0.5 * 0.75)).abs() < 1e-6);
    }

    #[test]
    fn contrast_at_or_above_one_is_skipped() {
        assert!(adjustment_pass(&Filter::Contrast(NonNegative(1.0))).is_none());
        assert!(adjustment_pass(&Filter::Contrast(NonNegative(1.5))).is_none());
    }

    #[test]
    fn blur_draws_no_adjustment_pass_of_its_own() {
        assert!(adjustment_pass(&Filter::Blur(NonNegative(Length::new(4.0)))).is_none());
    }

    fn blur(sigma: f32) -> Filter {
        Filter::Blur(NonNegative(Length::new(sigma)))
    }

    #[test]
    fn a_list_with_no_blur_applies_whole_at_scope_close() {
        let plan = plan(&[
            Filter::Grayscale(ZeroToOne(1.0)),
            Filter::Contrast(NonNegative(0.5)),
        ]);
        assert_eq!(plan.sigma, None);
        assert_eq!(plan.before, 0..0);
        assert_eq!(plan.after, 0..2);
    }

    #[test]
    fn the_split_puts_earlier_passes_inside_the_bake() {
        let plan = plan(&[
            Filter::Grayscale(ZeroToOne(1.0)),
            blur(4.0),
            Filter::Contrast(NonNegative(0.5)),
        ]);
        assert_eq!(plan.sigma, Some(4.0));
        assert_eq!(plan.before, 0..1, "grayscale is baked before the blur");
        assert_eq!(plan.after, 2..3, "contrast lands on the blurred result");
    }

    #[test]
    fn several_blurs_fold_by_variance_at_the_first_one() {
        let plan = plan(&[blur(3.0), Filter::Saturate(NonNegative(0.5)), blur(4.0)]);
        assert_eq!(plan.before, 0..0);
        assert_eq!(plan.after, 1..3);
        let sigma = plan.sigma.expect("the list holds two blurs");
        assert!((sigma - 5.0).abs() < 1e-5, "3² + 4² = 5² ({sigma})");
    }

    #[test]
    fn a_zero_or_non_finite_blur_is_no_blur_at_all() {
        assert_eq!(plan(&[blur(0.0)]).sigma, None);
        assert_eq!(plan(&[blur(f32::INFINITY)]).sigma, None);
        let plan = plan(&[blur(0.0), blur(2.0)]);
        assert_eq!(plan.sigma, Some(2.0));
        assert_eq!(plan.before, 0..1);
    }
}
