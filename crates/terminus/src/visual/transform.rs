//! Matrix construction for stacking-context roots.
//!
//! Every matrix here is in euclid's row-vector convention (`a.then(&b)`
//! applies `a` first), matching how stylo composes transform lists. A
//! stacking context's local matrix is composed unflattened
//! ([`ContextMatrix::with_list_unflattened`]) and flattened once
//! ([`flatten`]) before descendants compose onto it, so world matrices stay
//! 2D-projective (z fully decoupled) even when 3D functions (`matrix3d`,
//! `translateZ`, `rotateX`…) appear in a list. Inside a 3D rendering context
//! (`transform-style: preserve-3d`) the builder composes the unflattened
//! matrices of the context's members instead and flattens their product once,
//! into the plane the context is drawn in. `perspective-origin` places the
//! vanishing point of a parent's `perspective` in its border box.

use euclid::default::{Point2D, Rect, Size2D, Transform3D};
use stylo::properties::ComputedValues;
use stylo::values::computed::CSSPixelLength;
use stylo::values::computed::transform::{
    Rotate, Scale, Transform as ComputedTransform, Translate,
};
use stylo::values::generics::transform::{
    create_perspective_matrix, get_normalized_vector_and_angle,
};

use crate::kurbo::Affine;

#[derive(Debug, Clone, Copy)]
pub(crate) struct ParentPerspective {
    pub depth: f32,
    pub center: Point2D<f32>,
}

impl ParentPerspective {
    pub(crate) fn of(style: &ComputedValues, border_box: Size2D<f32>) -> Option<Self> {
        let box_style = style.get_box();
        match box_style.perspective {
            stylo::values::generics::box_::Perspective::None => None,
            stylo::values::generics::box_::Perspective::Length(ref depth) => {
                let origin = &box_style.perspective_origin;
                Some(Self {
                    depth: depth.0.px(),
                    center: Point2D::new(
                        origin
                            .horizontal
                            .resolve(CSSPixelLength::new(border_box.width))
                            .px(),
                        origin
                            .vertical
                            .resolve(CSSPixelLength::new(border_box.height))
                            .px(),
                    ),
                })
            }
        }
    }

    fn matrix(&self) -> Transform3D<f32> {
        Transform3D::translation(-self.center.x, -self.center.y, 0.0)
            .then(&create_perspective_matrix(self.depth))
            .then(&Transform3D::translation(self.center.x, self.center.y, 0.0))
    }
}

pub(crate) fn as_translation(matrix: &Transform3D<f32>) -> Option<euclid::default::Vector2D<f32>> {
    let translation = Transform3D::translation(matrix.m41, matrix.m42, 0.0);
    same_bits(matrix, &translation).then(|| euclid::vec2(matrix.m41, matrix.m42))
}

pub(crate) fn same_bits(a: &Transform3D<f32>, b: &Transform3D<f32>) -> bool {
    a.to_array().map(f32::to_bits) == b.to_array().map(f32::to_bits)
}

pub(crate) fn flatten(mut matrix: Transform3D<f32>) -> Transform3D<f32> {
    matrix.m13 = 0.0;
    matrix.m23 = 0.0;
    matrix.m43 = 0.0;
    matrix.m31 = 0.0;
    matrix.m32 = 0.0;
    matrix.m34 = 0.0;
    matrix.m33 = 1.0;
    matrix
}

#[derive(Debug, Clone)]
pub(crate) struct ContextMatrix {
    reference: Rect<CSSPixelLength>,
    origin: Point2D<f32>,
    after: [Transform3D<f32>; 6],
    perspective: Option<Transform3D<f32>>,
    origin_z: f32,
}

impl ContextMatrix {
    pub(crate) fn of(
        style: &ComputedValues,
        border_box: Size2D<f32>,
        offset_in_parent: Point2D<f32>,
        parent_perspective: Option<ParentPerspective>,
    ) -> Self {
        let box_style = style.get_box();
        let origin = &box_style.transform_origin;
        let origin_x = origin
            .horizontal
            .resolve(CSSPixelLength::new(border_box.width))
            .px();
        let origin_y = origin
            .vertical
            .resolve(CSSPixelLength::new(border_box.height))
            .px();
        let origin_z = origin.depth.px();

        let offset = super::motion::offset_sample(style, border_box).map_or_else(
            Transform3D::identity,
            |sample| {
                Transform3D::rotation(0.0, 0.0, 1.0, euclid::Angle::radians(sample.angle)).then(
                    &Transform3D::translation(
                        sample.position.x - origin_x,
                        sample.position.y - origin_y,
                        0.0,
                    ),
                )
            },
        );
        Self {
            reference: Rect::new(
                Point2D::origin(),
                Size2D::new(
                    CSSPixelLength::new(border_box.width),
                    CSSPixelLength::new(border_box.height),
                ),
            ),
            origin: Point2D::new(origin_x, origin_y),
            after: [
                offset,
                individual_scale(&box_style.scale),
                individual_rotate(&box_style.rotate),
                individual_translate(&box_style.translate, border_box),
                Transform3D::translation(origin_x, origin_y, origin_z),
                Transform3D::translation(offset_in_parent.x, offset_in_parent.y, 0.0),
            ],
            perspective: parent_perspective.map(|perspective| perspective.matrix()),
            origin_z,
        }
    }

    pub(crate) fn with_list(&self, list: &ComputedTransform) -> Transform3D<f32> {
        flatten(self.with_list_unflattened(list))
    }

    pub(crate) fn with_list_unflattened(&self, list: &ComputedTransform) -> Transform3D<f32> {
        let mut matrix = Transform3D::translation(-self.origin.x, -self.origin.y, -self.origin_z)
            .then(&self.list_matrix(list).0);
        for factor in &self.after {
            matrix = matrix.then(factor);
        }
        if let Some(perspective) = &self.perspective {
            matrix = matrix.then(perspective);
        }
        matrix
    }

    pub(crate) fn list_matrix(&self, list: &ComputedTransform) -> (Transform3D<f32>, bool) {
        list.to_transform_3d_matrix(Some(&self.reference))
            .expect("computed transform lists with a reference box always convert")
    }

    #[expect(
        clippy::float_cmp,
        reason = "exactly the entries `Transform3D::is_2d` requires of a 2D matrix"
    )]
    pub(crate) fn projective(&self, list: &ComputedTransform) -> bool {
        let (matrix, has_3d) = self.list_matrix(list);
        (self.perspective.is_some() && has_3d)
            || matrix.m14 != 0.0
            || matrix.m24 != 0.0
            || matrix.m34 != 0.0
            || matrix.m44 != 1.0
    }

    pub(crate) fn reference_size(&self) -> Size2D<f32> {
        Size2D::new(
            self.reference.size.width.px(),
            self.reference.size.height.px(),
        )
    }

    pub(crate) fn origin(&self) -> Affine {
        Affine::translate((f64::from(self.origin.x), f64::from(self.origin.y)))
    }
}

#[cfg(test)]
impl ContextMatrix {
    pub(crate) fn identity() -> Self {
        Self {
            reference: Rect::zero(),
            origin: Point2D::origin(),
            after: [Transform3D::identity(); 6],
            perspective: None,
            origin_z: 0.0,
        }
    }
}

pub(crate) fn planar<T: Copy + Into<f64>>(matrix: &Transform3D<T>) -> Affine {
    Affine::new([
        matrix.m11.into(),
        matrix.m12.into(),
        matrix.m21.into(),
        matrix.m22.into(),
        matrix.m41.into(),
        matrix.m42.into(),
    ])
}

pub(crate) fn is_projective(matrix: &Transform3D<f32>) -> bool {
    matrix.m14 != 0.0 || matrix.m24 != 0.0
}

pub(crate) fn leaves_plane(matrix: &Transform3D<f32>) -> bool {
    matrix.m13 != 0.0
        || matrix.m23 != 0.0
        || matrix.m43 != 0.0
        || matrix.m14 != 0.0
        || matrix.m24 != 0.0
}

fn individual_translate(translate: &Translate, border_box: Size2D<f32>) -> Transform3D<f32> {
    match translate {
        Translate::None => Transform3D::identity(),
        Translate::Translate(x, y, z) => Transform3D::translation(
            x.resolve(CSSPixelLength::new(border_box.width)).px(),
            y.resolve(CSSPixelLength::new(border_box.height)).px(),
            z.px(),
        ),
    }
}

fn individual_rotate(rotate: &Rotate) -> Transform3D<f32> {
    match *rotate {
        Rotate::None => Transform3D::identity(),
        Rotate::Rotate(angle) => {
            Transform3D::rotation(0.0, 0.0, 1.0, euclid::Angle::radians(angle.radians()))
        }
        Rotate::Rotate3D(x, y, z, angle) => {
            let (x, y, z, radians) = get_normalized_vector_and_angle(x, y, z, angle.radians());
            Transform3D::rotation(x, y, z, euclid::Angle::radians(radians))
        }
    }
}

fn individual_scale(scale: &Scale) -> Transform3D<f32> {
    match *scale {
        Scale::None => Transform3D::identity(),
        Scale::Scale(x, y, z) => Transform3D::scale(x, y, z),
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use euclid::default::Transform3D;

    use super::as_translation;

    #[test]
    fn only_an_exact_translation_is_stored_inline() {
        let moved = Transform3D::translation(3.5, -0.0, 0.0);
        let offset = as_translation(&moved).expect("a pure translation");
        assert_eq!(
            Transform3D::translation(offset.x, offset.y, 0.0)
                .to_array()
                .map(f32::to_bits),
            moved.to_array().map(f32::to_bits),
        );
        let mut signed = Transform3D::translation(1.0, 2.0, 0.0);
        signed.m12 = -0.0;
        assert_eq!(as_translation(&signed), None, "a signed zero is kept");
        assert_eq!(
            as_translation(&Transform3D::translation(1.0, 2.0, 4.0)),
            None,
            "a z translation is kept",
        );
        assert_eq!(
            as_translation(&Transform3D::scale(2.0, 1.0, 1.0)),
            None,
            "a scale is kept",
        );
    }
}
