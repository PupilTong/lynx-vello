//! Projective planes: a stacking context whose transform is not affine
//! relative to the plane around it (a 3D rotation under `perspective`, a
//! `matrix3d` with perspective terms) is painted flat, in its own coordinates,
//! and drawn through its homography.
//!
//! The display list and the rasterizer take affine transforms only. Inside a
//! plane every transform is affine relative to the plane, so the walk records
//! the plane's content in the plane's local coordinates and brackets it as one
//! filter group, which the render floor bakes into a texture and warps
//! through the homography. Without a texture the bracket replays under one
//! affine map for the whole plane, the one that agrees with the homography at
//! three corners of the plane root's border box ([`PlaneWarp::fit`]), so the
//! content of a plane stays aligned with its root.
//!
//! The bake is taken at the largest magnification the homography reaches at
//! the baked rect's corners, clamped to [`MIN_MAGNIFICATION`]..
//! [`MAX_MAGNIFICATION`] and then reduced to the filter budget, so a warped
//! texel is never magnified past the clamp. Minification is softened by the
//! warp's four taps per output pixel and nothing else: there is no mip chain.
//! A rect is projected only after its outline is cut at `w = MIN_W`, so a
//! plane that crosses the eye plane keeps finite bounds; the part closer to
//! the eye than that is left out of them. The cut ([`cut_in_front`]) is the
//! one the depth order of a 3D rendering context ([`crate::visual::depth`])
//! takes its polygons from, with the depth carried as one more coordinate.

use euclid::default::{Point2D, Size2D, Transform3D};
use smallvec::SmallVec;

use crate::kurbo::{Affine, Rect};
use crate::render::blur::{MAX_FILTER_AREA, MAX_FILTER_DIMENSION};

pub(crate) const MIN_W: f64 = 1e-4;

pub(crate) const MIN_MAGNIFICATION: f64 = 0.25;

pub(crate) const MAX_MAGNIFICATION: f64 = 4.0;

pub(crate) const APRON_TEXELS: f64 = 1.0;

const PULL_BACK_SLACK_CSS_PX: f64 = 1.0;

#[derive(Debug, Clone)]
pub(crate) struct PlaneWarp {
    pub(crate) map: Transform3D<f64>,
    pub(crate) fit: Option<Affine>,
    pub(crate) zoom: f64,
    pub(crate) texels: Rect,
    pub(crate) inner_motion: bool,
}

impl PlaneWarp {
    pub(crate) fn new(
        homography: &Transform3D<f64>,
        root: Size2D<f32>,
        bake: Rect,
        output: Rect,
        ratio: f64,
    ) -> Self {
        let map = Transform3D::scale(1.0 / ratio, 1.0 / ratio, 1.0)
            .then(homography)
            .then(&Transform3D::scale(ratio, ratio, 1.0));
        let fit = crate::paint::convert::item_affine(&homography.cast::<f32>(), root)
            .map(|fit| Affine::scale(ratio) * fit * Affine::scale(1.0 / ratio));
        let zoom = bake_zoom(homography, bake, output.area(), ratio);
        Self {
            map,
            fit,
            zoom: zoom / ratio,
            texels: texel_rect(bake, zoom),
            inner_motion: false,
        }
    }

    pub(crate) fn bake_size(&self) -> (u32, u32) {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "the texel rect is integer-valued, non-negative and bounded by \
                      MAX_FILTER_DIMENSION"
        )]
        {
            (self.texels.width() as u32, self.texels.height() as u32)
        }
    }

    pub(crate) fn interior(&self) -> Rect {
        Rect::new(
            APRON_TEXELS,
            APRON_TEXELS,
            (self.texels.width() - APRON_TEXELS).max(APRON_TEXELS),
            (self.texels.height() - APRON_TEXELS).max(APRON_TEXELS),
        )
    }

    pub(crate) fn warp(&self, output: Rect) -> Option<Transform3D<f64>> {
        let back = self.map.inverse()?;
        Some(
            Transform3D::translation(output.x0, output.y0, 0.0)
                .then(&back)
                .then(&Transform3D::scale(self.zoom, self.zoom, 1.0))
                .then(&Transform3D::translation(
                    -self.texels.x0,
                    -self.texels.y0,
                    0.0,
                )),
        )
    }
}

fn bake_zoom(homography: &Transform3D<f64>, bake: Rect, output_area: f64, ratio: f64) -> f64 {
    if !(is_finite(bake) && bake.width() > 0.0 && bake.height() > 0.0) {
        return ratio;
    }
    let magnification = corners(bake)
        .into_iter()
        .filter_map(|corner| magnification(homography, corner))
        .reduce(f64::max)
        .unwrap_or(1.0);
    let side = f64::from(MAX_FILTER_DIMENSION) - 4.0 * APRON_TEXELS;
    let mut zoom = (ratio * magnification.clamp(MIN_MAGNIFICATION, MAX_MAGNIFICATION))
        .min(side / bake.width())
        .min(side / bake.height());
    #[expect(
        clippy::cast_precision_loss,
        reason = "the budget is far below 2^52 device pixels"
    )]
    let available = MAX_FILTER_AREA as f64 - output_area;
    let area = bake.area() * zoom * zoom;
    if available > 0.0 && area > available {
        zoom *= (available / area).sqrt();
    }
    zoom
}

fn texel_rect(bake: Rect, zoom: f64) -> Rect {
    if !(is_finite(bake) && bake.width() > 0.0 && bake.height() > 0.0 && zoom > 0.0) {
        return Rect::ZERO;
    }
    Rect::new(
        (bake.x0 * zoom).floor() - APRON_TEXELS,
        (bake.y0 * zoom).floor() - APRON_TEXELS,
        (bake.x1 * zoom).ceil() + APRON_TEXELS,
        (bake.y1 * zoom).ceil() + APRON_TEXELS,
    )
}

fn corners(rect: Rect) -> [Point2D<f64>; 4] {
    [
        Point2D::new(rect.x0, rect.y0),
        Point2D::new(rect.x1, rect.y0),
        Point2D::new(rect.x1, rect.y1),
        Point2D::new(rect.x0, rect.y1),
    ]
}

fn is_finite(rect: Rect) -> bool {
    rect.x0.is_finite() && rect.y0.is_finite() && rect.x1.is_finite() && rect.y1.is_finite()
}

pub(crate) fn magnification(homography: &Transform3D<f64>, at: Point2D<f64>) -> Option<f64> {
    let matrix = homography;
    let depth = at.x * matrix.m14 + at.y * matrix.m24 + matrix.m44;
    if depth.is_nan() || depth <= MIN_W {
        return None;
    }
    let across = (at.x * matrix.m11 + at.y * matrix.m21 + matrix.m41) / depth;
    let down = (at.x * matrix.m12 + at.y * matrix.m22 + matrix.m42) / depth;
    let jacobian = [
        (matrix.m11 - across * matrix.m14) / depth,
        (matrix.m21 - across * matrix.m24) / depth,
        (matrix.m12 - down * matrix.m14) / depth,
        (matrix.m22 - down * matrix.m24) / depth,
    ];
    let frobenius: f64 = jacobian.iter().map(|entry| entry * entry).sum();
    let determinant = jacobian[0] * jacobian[3] - jacobian[1] * jacobian[2];
    let spread = (frobenius * frobenius - 4.0 * determinant * determinant).max(0.0);
    let largest = f64::midpoint(frobenius, spread.sqrt()).sqrt();
    largest.is_finite().then_some(largest)
}

pub(crate) fn project(homography: &Transform3D<f64>, rect: Rect) -> Option<Rect> {
    if !is_finite(rect) {
        return None;
    }
    let m = homography;
    let lifted = corners(rect).map(|corner| {
        [
            corner.x * m.m11 + corner.y * m.m21 + m.m41,
            corner.x * m.m12 + corner.y * m.m22 + m.m42,
            corner.x * m.m14 + corner.y * m.m24 + m.m44,
        ]
    });
    let kept = cut_in_front(&lifted);
    let mut points = kept.iter().map(|[x, y, w]| (x / w, y / w));
    let (x, y) = points.next()?;
    let bounds = points.fold(Rect::new(x, y, x, y), |bounds, (x, y)| {
        Rect::new(
            bounds.x0.min(x),
            bounds.y0.min(y),
            bounds.x1.max(x),
            bounds.y1.max(y),
        )
    });
    is_finite(bounds).then_some(bounds)
}

pub(crate) fn cut_in_front<const N: usize>(lifted: &[[f64; N]; 4]) -> SmallVec<[[f64; N]; 8]> {
    let w = N - 1;
    let mut kept: SmallVec<[[f64; N]; 8]> = SmallVec::new();
    for (index, &from) in lifted.iter().enumerate() {
        let to = lifted[(index + 1) % lifted.len()];
        let (from_in, to_in) = (from[w] >= MIN_W, to[w] >= MIN_W);
        if from_in {
            kept.push(from);
        }
        if from_in != to_in {
            let t = (MIN_W - from[w]) / (to[w] - from[w]);
            let mut cut = [MIN_W; N];
            for (axis, value) in cut.iter_mut().enumerate().take(w) {
                *value = from[axis] + t * (to[axis] - from[axis]);
            }
            kept.push(cut);
        }
    }
    kept
}

pub(crate) fn pull_back(back: &Transform3D<f64>, region: Rect) -> Option<Rect> {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "an admitted region is CSS px, which fit an f32"
    )]
    let rect = euclid::default::Rect::new(
        Point2D::new(region.x0 as f32, region.y0 as f32),
        Size2D::new(region.width() as f32, region.height() as f32),
    );
    let mapped = crate::visual::intersection::geometry::map_rect(&back.cast::<f32>(), &rect)?;
    let pulled = Rect::new(
        f64::from(mapped.min_x()) - PULL_BACK_SLACK_CSS_PX,
        f64::from(mapped.min_y()) - PULL_BACK_SLACK_CSS_PX,
        f64::from(mapped.max_x()) + PULL_BACK_SLACK_CSS_PX,
        f64::from(mapped.max_y()) + PULL_BACK_SLACK_CSS_PX,
    );
    is_finite(pulled).then_some(pulled)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use euclid::default::{Point2D, Size2D, Transform3D};

    use super::{MIN_W, PlaneWarp, magnification, project, pull_back};
    use crate::kurbo::Rect;

    fn tilted() -> Transform3D<f64> {
        Transform3D::translation(-50.0, -50.0, 0.0)
            .then(&Transform3D::rotation(
                0.0,
                1.0,
                0.0,
                euclid::Angle::degrees(50.0),
            ))
            .then(&Transform3D::perspective(150.0))
            .then(&Transform3D::translation(100.0, 80.0, 0.0))
    }

    fn flattened(matrix: Transform3D<f64>) -> Transform3D<f64> {
        let mut matrix = matrix;
        matrix.m13 = 0.0;
        matrix.m23 = 0.0;
        matrix.m43 = 0.0;
        matrix.m31 = 0.0;
        matrix.m32 = 0.0;
        matrix.m34 = 0.0;
        matrix.m33 = 1.0;
        matrix
    }

    #[test]
    fn a_projected_rect_is_bounded_by_its_projected_corners() {
        let homography = flattened(tilted());
        let rect = Rect::new(0.0, 0.0, 100.0, 100.0);
        let bounds = project(&homography, rect).expect("in front of the eye");
        for (x, y) in [(0.0, 0.0), (100.0, 0.0), (100.0, 100.0), (0.0, 100.0)] {
            let point = homography
                .transform_point2d(Point2D::new(x, y))
                .expect("w > 0");
            assert!(
                point.x >= bounds.x0 - 1e-9
                    && point.x <= bounds.x1 + 1e-9
                    && point.y >= bounds.y0 - 1e-9
                    && point.y <= bounds.y1 + 1e-9,
                "({x}, {y}) projects to {point:?}, outside {bounds:?}",
            );
        }
    }

    #[test]
    fn a_rect_crossing_the_eye_plane_is_cut_before_it_is_divided() {
        let mut homography = Transform3D::identity();
        homography.m14 = -0.01;
        let rect = Rect::new(0.0, 0.0, 200.0, 50.0);
        assert!(
            homography
                .transform_point2d(Point2D::new(200.0, 0.0))
                .is_none(),
            "the far corner lies behind the eye",
        );
        let bounds = project(&homography, rect).expect("the near part is in front");
        assert!(
            bounds.x0.abs() < 1e-9,
            "the near edge stays put: {bounds:?}"
        );
        assert!(
            bounds.x1.is_finite() && bounds.x1 > 1000.0,
            "and the cut edge is finite but far: {bounds:?}",
        );
        let cut_x = (1.0 - MIN_W) / 0.01;
        assert!(
            (bounds.x1 - cut_x / MIN_W).abs() < 1e-3 * bounds.x1,
            "the cut lies at w = MIN_W: {bounds:?}",
        );
        let mut behind = Transform3D::identity();
        behind.m44 = -1.0;
        assert_eq!(
            project(&behind, rect),
            None,
            "wholly behind projects nothing"
        );
    }

    #[test]
    fn an_affine_map_magnifies_by_its_largest_singular_value() {
        let affine = Transform3D::scale(3.0, 0.5, 1.0);
        let at = Point2D::new(7.0, -4.0);
        assert!((magnification(&affine, at).expect("w = 1") - 3.0).abs() < 1e-12);
        let homography = flattened(tilted());
        let w = |x: f64| x * homography.m14 + 50.0 * homography.m24 + homography.m44;
        let (near, far) = if w(0.0) < w(100.0) {
            (0.0, 100.0)
        } else {
            (100.0, 0.0)
        };
        let near = magnification(&homography, Point2D::new(near, 50.0)).expect("near edge");
        let far = magnification(&homography, Point2D::new(far, 50.0)).expect("far edge");
        assert!(
            near > 1.2 * far,
            "the edge turned toward the eye is magnified more ({near} vs {far})",
        );
    }

    #[test]
    fn a_region_pulls_back_to_a_bound_of_its_preimage() {
        let homography = flattened(tilted());
        let back = homography.inverse().expect("invertible");
        let region = Rect::new(60.0, 40.0, 140.0, 120.0);
        let pulled = pull_back(&back, region).expect("every corner is in front");
        for (x, y) in [(60.0, 40.0), (140.0, 40.0), (140.0, 120.0), (60.0, 120.0)] {
            let local = back
                .transform_point2d(Point2D::new(x, y))
                .expect("in front");
            assert!(
                local.x >= pulled.x0 && local.x <= pulled.x1,
                "{local:?} in {pulled:?}"
            );
            assert!(
                local.y >= pulled.y0 && local.y <= pulled.y1,
                "{local:?} in {pulled:?}"
            );
        }
        let mut crossing = Transform3D::identity();
        crossing.m14 = -0.01;
        let back = crossing.inverse().expect("invertible");
        assert!(
            pull_back(&back, Rect::new(0.0, 0.0, 1000.0, 10.0)).is_some(),
            "the image of the half-plane in front of the eye pulls back bounded",
        );
        assert_eq!(
            pull_back(&back, Rect::new(-1000.0, 0.0, 0.0, 10.0)),
            None,
            "a region holding points no plane point projects to pulls back unbounded",
        );
    }

    #[test]
    fn a_warp_maps_each_output_pixel_back_to_its_bake_texel() {
        let homography = flattened(tilted());
        let ratio = 2.0;
        let bake = Rect::new(0.0, 0.0, 100.0, 100.0);
        let output = project(&homography, bake).expect("in front");
        let output = Rect::new(
            (output.x0 * ratio).floor(),
            (output.y0 * ratio).floor(),
            (output.x1 * ratio).ceil(),
            (output.y1 * ratio).ceil(),
        );
        let warp = PlaneWarp::new(&homography, Size2D::new(100.0, 100.0), bake, output, ratio);
        let matrix = warp.warp(output).expect("invertible");
        for (x, y) in [(10.0, 10.0), (90.0, 20.0), (50.0, 50.0), (30.0, 95.0)] {
            let device = homography
                .transform_point2d(Point2D::new(x, y))
                .expect("in front");
            let pixel = Point2D::new(device.x * ratio - output.x0, device.y * ratio - output.y0);
            let texel = matrix.transform_point2d(pixel).expect("in front");
            let expected = Point2D::new(
                x * ratio * warp.zoom - warp.texels.x0,
                y * ratio * warp.zoom - warp.texels.y0,
            );
            assert!(
                (texel.x - expected.x).abs() < 1e-6 && (texel.y - expected.y).abs() < 1e-6,
                "({x}, {y}): {texel:?} vs {expected:?}",
            );
        }
        assert!(
            warp.zoom * ratio >= ratio * super::MIN_MAGNIFICATION
                && warp.zoom * ratio <= ratio * super::MAX_MAGNIFICATION,
            "the bake scale stays in its clamp ({})",
            warp.zoom,
        );
        let (width, height) = warp.bake_size();
        assert!(width >= 2 && height >= 2, "the bake carries its apron");
    }
}
