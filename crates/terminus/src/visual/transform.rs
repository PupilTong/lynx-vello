//! Matrix construction for stacking-context roots.
//!
//! Every matrix here is in euclid's row-vector convention (`a.then(&b)`
//! applies `a` first), matching how stylo composes transform lists. Because
//! `transform-style` is always `Flat` in this build, each stacking context's
//! accumulated matrix is flattened before descendants compose onto it, so
//! world matrices stay 2D-projective (z fully decoupled) even when 3D
//! functions (`matrix3d`, `translateZ`, `rotateX`…) appear in a list.
//!
//! A context with no transform input (no `transform`, individual transform, offset path or parent
//! perspective) folds to the translation by its offset, so the builder takes that translation
//! without the fold. It keeps the fold's bits: the fold turns a `-0.0` offset into `+0.0`, which
//! `0.0 + offset` repeats, and a non-finite origin makes the fold NaN, so such an origin goes
//! through the fold.

use euclid::default::{Point2D, Rect, Size2D, Transform3D};
use stylo::properties::ComputedValues;
use stylo::properties::style_structs::Box as BoxStyle;
use stylo::values::computed::CSSPixelLength;
use stylo::values::computed::motion::OffsetPath;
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
        match style.get_box().perspective {
            stylo::values::generics::box_::Perspective::None => None,
            stylo::values::generics::box_::Perspective::Length(ref depth) => Some(Self {
                depth: depth.0.px(),
                center: Point2D::new(border_box.width / 2.0, border_box.height / 2.0),
            }),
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
        let (origin_x, origin_y, origin_z) = transform_origin(box_style, border_box);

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

    pub(crate) fn untransformed(
        style: &ComputedValues,
        border_box: Size2D<f32>,
        offset_in_parent: Point2D<f32>,
        parent_perspective: Option<ParentPerspective>,
    ) -> Option<Transform3D<f32>> {
        let box_style = style.get_box();
        if parent_perspective.is_some()
            || !box_style.transform.0.is_empty()
            || !matches!(box_style.translate, Translate::None)
            || !matches!(box_style.rotate, Rotate::None)
            || !matches!(box_style.scale, Scale::None)
            || !matches!(box_style.offset_path, OffsetPath::None)
        {
            return None;
        }
        let (x, y, z) = transform_origin(box_style, border_box);
        if !(x.is_finite() && y.is_finite() && z.is_finite()) {
            return None;
        }
        let local =
            Transform3D::translation(0.0 + offset_in_parent.x, 0.0 + offset_in_parent.y, 0.0);
        #[cfg(test)]
        assert!(
            same_bits(
                &local,
                &Self::of(style, border_box, offset_in_parent, None)
                    .with_list(&box_style.transform),
            ),
            "an untransformed context folds to its offset, bit for bit",
        );
        Some(local)
    }

    pub(crate) fn with_list(&self, list: &ComputedTransform) -> Transform3D<f32> {
        let mut matrix = Transform3D::translation(-self.origin.x, -self.origin.y, -self.origin_z)
            .then(&self.list_matrix(list).0);
        for factor in &self.after {
            matrix = matrix.then(factor);
        }
        if let Some(perspective) = &self.perspective {
            matrix = matrix.then(perspective);
        }
        flatten(matrix)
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

fn transform_origin(box_style: &BoxStyle, border_box: Size2D<f32>) -> (f32, f32, f32) {
    let origin = &box_style.transform_origin;
    (
        origin
            .horizontal
            .resolve(CSSPixelLength::new(border_box.width))
            .px(),
        origin
            .vertical
            .resolve(CSSPixelLength::new(border_box.height))
            .px(),
        origin.depth.px(),
    )
}

pub(crate) fn planar(matrix: &Transform3D<f32>) -> Affine {
    Affine::new([
        f64::from(matrix.m11),
        f64::from(matrix.m12),
        f64::from(matrix.m21),
        f64::from(matrix.m22),
        f64::from(matrix.m41),
        f64::from(matrix.m42),
    ])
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
    use euclid::default::{Point2D, Size2D, Transform3D};

    use super::{ContextMatrix, ParentPerspective, as_translation, same_bits};
    use crate::test_common::Doc;

    fn styled(declarations: &[&str]) -> (Doc, Vec<crate::tree::document::NodeId>) {
        let mut doc = Doc::new();
        let root = doc.root;
        let ids = declarations
            .iter()
            .map(|declaration| {
                let id = doc.el(root, "view");
                doc.set_inline(id, declaration);
                id
            })
            .collect();
        doc.flush();
        (doc, ids)
    }

    #[test]
    fn an_untransformed_context_keeps_the_bits_of_the_full_fold() {
        let (doc, ids) = styled(&[
            "",
            "transform-origin: 0 0",
            "transform-origin: 100% 100%",
            "transform-origin: left top",
            "transform-origin: right bottom 3px",
            "transform-origin: -7.25px 13.5px 4px",
            "transform-origin: 33.333% 66.667% -2px",
            "transform-origin: 1000000px -1000000px",
            "transform-origin: 0.1px 0.2px -0.3px",
            "transform-origin: calc(50% + 3px) calc(10% - 7px)",
            "transform-origin: -0px -0px -0px",
        ]);
        let sizes = [
            (0.0, 0.0),
            (1.0, 1.0),
            (0.5, 0.25),
            (390.0, 844.0),
            (13.37, 0.001),
            (1.0e7, 3.5),
        ];
        let offsets = [
            (0.0, 0.0),
            (-0.0, -0.0),
            (0.0, -0.0),
            (12.5, -3.25),
            (-1.0e-7, 1.0e-7),
            (1.0e6, -1.0e6),
            (f32::MIN_POSITIVE, -f32::MIN_POSITIVE),
            (0.1, 0.2),
            (-2.0e38, 3.0e38),
        ];
        let mut projective = Transform3D::translation(3.0, -4.0, 0.0);
        projective.m14 = 0.001;
        projective.m24 = -0.002;
        let parents = [
            Transform3D::identity(),
            Transform3D::translation(-0.0, 5.0, 0.0),
            Transform3D::scale(2.0, 0.5, 1.0),
            Transform3D::rotation(0.0, 0.0, 1.0, euclid::Angle::degrees(30.0)),
            projective,
        ];
        for id in ids {
            let style = doc.style(id);
            for (width, height) in sizes {
                for (x, y) in offsets {
                    let (size, offset) = (Size2D::new(width, height), Point2D::new(x, y));
                    let local = ContextMatrix::untransformed(&style, size, offset, None)
                        .expect("no transform input, so the fast path applies");
                    let full = ContextMatrix::of(&style, size, offset, None)
                        .with_list(&style.get_box().transform);
                    assert!(same_bits(&local, &full), "{size:?} {offset:?}");
                    for parent in &parents {
                        assert!(
                            same_bits(&local.then(parent), &full.then(parent)),
                            "{size:?} {offset:?} {parent:?}",
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn any_transform_input_takes_the_full_fold() {
        let declarations: Vec<_> = [
            ("transform", "translateX(1px)"),
            ("translate", "1px"),
            ("rotate", "1deg"),
            ("scale", "2"),
            ("offset-path", "path('M 0 0 L 10 10')"),
            ("transform-origin", "1e30% 0"),
        ]
        .into_iter()
        .filter(|(property, value)| crate::test_common::parses(property, value))
        .map(|(property, value)| format!("{property}: {value}"))
        .collect();
        assert!(
            declarations.len() >= 3,
            "the transform list, the offset path and the origin parse: {declarations:?}",
        );
        let (doc, ids) = styled(&declarations.iter().map(String::as_str).collect::<Vec<_>>());
        let (size, offset) = (Size2D::new(1.0e11, 10.0), Point2D::new(3.0, 4.0));
        for (id, declaration) in ids.into_iter().zip(declarations) {
            assert_eq!(
                ContextMatrix::untransformed(&doc.style(id), size, offset, None),
                None,
                "{declaration}",
            );
        }
        let (doc, ids) = styled(&[""]);
        let perspective = ParentPerspective {
            depth: 100.0,
            center: Point2D::new(5.0, 5.0),
        };
        assert_eq!(
            ContextMatrix::untransformed(&doc.style(ids[0]), size, offset, Some(perspective)),
            None,
        );
    }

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
