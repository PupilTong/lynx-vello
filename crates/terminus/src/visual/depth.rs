//! The depth order of the planes of one 3D rendering context (CSS Transforms 2,
//! "3D Rendering Contexts"): back to front, with coplanar planes in painting
//! order.
//!
//! The ordering is Chromium's `viz::BspTree` (`bsp_tree.cc`,
//! `draw_polygon.cc`) without its polygon splitting. Each plane is the owner's
//! border box under its accumulated matrix, cut at `w = MIN_W` by the cut the
//! projective planes use ([`cut_in_front`]) and divided, so the eye is at
//! `+z` infinity. The builder passes only planes that hold items: a
//! `preserve-3d` wrapper that paints nothing would otherwise cut the scene by
//! a plane nothing is drawn on. A range of planes, kept in painting order, is
//! split at a node: every other plane is classed against the node's plane as
//! in front, behind, or coplanar when all of its vertices lie within
//! [`COPLANAR_TOLERANCE_PX`]; the node and its coplanar planes stay together in
//! painting order whichever way the node faces; the two sides are ordered the
//! same way, and a node whose normal points at the eye is placed after the side
//! behind it and before the side in front.
//!
//! Without splitting, a polygon with vertices on both sides of the node's plane
//! (beyond the tolerance) is classed whole: by the side its centroid lies on,
//! and on the eye side of the node when the centroid is within the tolerance,
//! never as coplanar, so a crossing polygon lands in a set that is ordered
//! among itself. To avoid guessing, the node is the first plane in painting
//! order whose plane no other plane of the range crosses; a floor that a card
//! stands on is such a plane, the card's is not. At most [`NODE_CANDIDATES`]
//! planes are tried per range, because each try is one classification pass
//! over the range; when all of them are crossed, the first is the node.
//! Deliberate limit: two planes whose interiors cross each other paint one
//! entirely over the other, where a browser shows each in front along its own
//! part of the intersection.
//!
//! A plane's equation comes from its accumulated matrix, not from its polygon:
//! a plane owner with an empty border box has a point or a segment for a
//! polygon. The equation is the plane through the images of the box origin and
//! the unit steps along x and y, taken in homogeneous coordinates (the third
//! column of the inverse), so no point needs a division. A plane with no
//! visible polygon (all of it behind the eye) or no equation (a singular
//! accumulated matrix) is ordered first, in painting order. Ranges are split
//! with an explicit stack and partitioned in place, so nothing recurses per
//! plane, and one plane or none takes no allocation.

use euclid::default::{Size2D, Transform3D};
use smallvec::SmallVec;

use crate::paint::plane::cut_in_front;

pub(crate) const COPLANAR_TOLERANCE_PX: f64 = 0.05;

pub(crate) const NODE_CANDIDATES: usize = 8;

const IDENTITY: [u32; 1] = [0];

#[derive(Debug, Clone, Copy)]
pub(crate) struct DepthPlane {
    pub(crate) accumulated: Transform3D<f32>,
    pub(crate) size: Size2D<f32>,
}

#[derive(Debug, Default)]
pub(crate) struct DepthScratch {
    solids: Vec<Solid>,
    arena: Vec<u32>,
    sides: Vec<(Side, u32)>,
    ranges: Vec<(usize, usize)>,
}

#[derive(Debug)]
struct Solid {
    polygon: SmallVec<[[f64; 3]; 8]>,
    equation: Option<Equation>,
}

#[derive(Debug, Clone, Copy)]
struct Equation {
    normal: [f64; 3],
    offset: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Front,
    Back,
    Coplanar,
}

impl Equation {
    fn of(matrix: &Transform3D<f32>) -> Option<Self> {
        if !matrix.is_invertible() {
            return None;
        }
        let inverse = matrix.cast::<f64>().inverse()?;
        let normal = [inverse.m13, inverse.m23, inverse.m33];
        let length = normal.iter().map(|value| value * value).sum::<f64>().sqrt();
        (length.is_finite() && length > 0.0 && inverse.m43.is_finite()).then(|| Self {
            normal: normal.map(|value| value / length),
            offset: inverse.m43 / length,
        })
    }

    fn distance(&self, point: [f64; 3]) -> f64 {
        self.normal[0] * point[0]
            + self.normal[1] * point[1]
            + self.normal[2] * point[2]
            + self.offset
    }

    fn faces_eye(&self) -> bool {
        self.normal[2] > 0.0
    }

    fn side(&self, polygon: &[[f64; 3]]) -> (Side, bool) {
        let (mut front, mut back) = (false, false);
        for &vertex in polygon {
            let distance = self.distance(vertex);
            if distance > COPLANAR_TOLERANCE_PX {
                front = true;
            } else if distance < -COPLANAR_TOLERANCE_PX {
                back = true;
            }
        }
        match (front, back) {
            (false, false) => (Side::Coplanar, false),
            (true, false) => (Side::Front, false),
            (false, true) => (Side::Back, false),
            (true, true) => {
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "a cut quad has at most eight vertices"
                )]
                let count = polygon.len() as f64;
                let mut centroid = [0.0; 3];
                for vertex in polygon {
                    for (sum, value) in centroid.iter_mut().zip(vertex) {
                        *sum += value / count;
                    }
                }
                let distance = self.distance(centroid);
                let side = if distance > COPLANAR_TOLERANCE_PX {
                    Side::Front
                } else if distance < -COPLANAR_TOLERANCE_PX || !self.faces_eye() {
                    Side::Back
                } else {
                    Side::Front
                };
                (side, true)
            }
        }
    }
}

impl Solid {
    fn of(plane: &DepthPlane) -> Self {
        let m = plane.accumulated.cast::<f64>();
        let (width, height) = (f64::from(plane.size.width), f64::from(plane.size.height));
        let lifted = [(0.0, 0.0), (width, 0.0), (width, height), (0.0, height)].map(|(x, y)| {
            [
                x * m.m11 + y * m.m21 + m.m41,
                x * m.m12 + y * m.m22 + m.m42,
                x * m.m13 + y * m.m23 + m.m43,
                x * m.m14 + y * m.m24 + m.m44,
            ]
        });
        let polygon = cut_in_front(&lifted)
            .into_iter()
            .map(|[x, y, z, w]| [x / w, y / w, z / w])
            .filter(|point| point.iter().all(|value| value.is_finite()))
            .collect();
        Self {
            polygon,
            equation: Equation::of(&plane.accumulated),
        }
    }

    fn sortable(&self) -> bool {
        self.equation.is_some() && !self.polygon.is_empty()
    }
}

fn classify(
    solids: &[Solid],
    range: &[u32],
    node: usize,
    sides: &mut Vec<(Side, u32)>,
) -> (Equation, bool) {
    let equation = solids[range[node] as usize]
        .equation
        .expect("only planes with an equation are sorted");
    sides.clear();
    let mut any_crossing = false;
    for (at, &plane) in range.iter().enumerate() {
        let side = if at == node {
            Side::Coplanar
        } else {
            let (side, crosses) = equation.side(&solids[plane as usize].polygon);
            any_crossing |= crosses;
            side
        };
        sides.push((side, plane));
    }
    (equation, any_crossing)
}

pub(crate) fn order<'a>(planes: &[DepthPlane], scratch: &'a mut DepthScratch) -> &'a [u32] {
    let count = planes.len();
    if count <= 1 {
        return &IDENTITY[..count];
    }
    let DepthScratch {
        solids,
        arena,
        sides,
        ranges,
    } = scratch;
    solids.clear();
    solids.extend(planes.iter().map(Solid::of));
    let index = |at: usize| u32::try_from(at).expect("a context holds fewer than 2^32 planes");
    arena.clear();
    arena.extend((0..count).filter(|&at| !solids[at].sortable()).map(index));
    let first = arena.len();
    arena.extend((0..count).filter(|&at| solids[at].sortable()).map(index));
    ranges.clear();
    if count - first >= 2 {
        ranges.push((first, count));
    }
    while let Some((start, end)) = ranges.pop() {
        let range = &arena[start..end];
        let mut chosen = None;
        for candidate in 0..NODE_CANDIDATES.min(range.len()) {
            let (equation, crossed) = classify(solids, range, candidate, sides);
            if !crossed {
                chosen = Some(equation);
                break;
            }
        }
        let equation = match chosen {
            Some(equation) => equation,
            None => classify(solids, range, 0, sides).0,
        };
        let (before, after) = if equation.faces_eye() {
            (Side::Back, Side::Front)
        } else {
            (Side::Front, Side::Back)
        };
        let mut at = start;
        for wanted in [before, Side::Coplanar, after] {
            let from = at;
            for &(side, plane) in sides.iter() {
                if side == wanted {
                    arena[at] = plane;
                    at += 1;
                }
            }
            if wanted != Side::Coplanar && at - from >= 2 {
                ranges.push((from, at));
            }
        }
        debug_assert_eq!(at, end, "every plane of the range is placed once");
    }
    arena
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use euclid::Angle;
    use euclid::default::{Size2D, Transform3D};

    use super::{DepthPlane, DepthScratch, order};

    const SIZE: Size2D<f32> = Size2D::new(100.0, 100.0);

    fn about_center(local: Transform3D<f32>) -> Transform3D<f32> {
        Transform3D::translation(-50.0, -50.0, 0.0)
            .then(&local)
            .then(&Transform3D::translation(50.0, 50.0, 0.0))
    }

    fn perspective(depth: f32) -> Transform3D<f32> {
        about_center(Transform3D::perspective(depth))
    }

    fn plane(accumulated: Transform3D<f32>) -> DepthPlane {
        DepthPlane {
            accumulated,
            size: SIZE,
        }
    }

    fn sorted(planes: &[DepthPlane]) -> Vec<u32> {
        let mut scratch = DepthScratch::default();
        order(planes, &mut scratch).to_vec()
    }

    #[test]
    fn one_plane_or_none_is_kept_with_no_allocation() {
        let mut scratch = DepthScratch::default();
        assert_eq!(order(&[], &mut scratch), [0_u32; 0]);
        assert_eq!(order(&[plane(Transform3D::identity())], &mut scratch), [0]);
        assert_eq!(scratch.arena.capacity(), 0, "no buffer was touched");
        assert_eq!(scratch.solids.capacity(), 0);
    }

    #[test]
    fn translate_z_layers_paint_far_to_near() {
        let eye = perspective(500.0);
        let at = |z: f32| plane(Transform3D::translation(0.0, 0.0, z).then(&eye));
        assert_eq!(
            sorted(&[at(0.0), at(40.0), at(-40.0), at(10.0)]),
            [2, 0, 3, 1]
        );
        let flat = |z: f32| plane(Transform3D::translation(0.0, 0.0, z));
        assert_eq!(
            sorted(&[flat(30.0), flat(-30.0)]),
            [1, 0],
            "with no perspective the depth still orders"
        );
    }

    fn spins() -> [Transform3D<f32>; 3] {
        [
            Transform3D::rotation(1.0, 0.0, 0.0, Angle::degrees(-20.0))
                .then(&Transform3D::rotation(0.0, 1.0, 0.0, Angle::degrees(30.0))),
            Transform3D::rotation(0.0, 1.0, 0.0, Angle::degrees(200.0))
                .then(&Transform3D::rotation(1.0, 0.0, 0.0, Angle::degrees(35.0))),
            Transform3D::rotation(0.0, 0.0, 1.0, Angle::degrees(10.0)).then(
                &Transform3D::rotation(
                    std::f32::consts::FRAC_1_SQRT_2,
                    std::f32::consts::FRAC_1_SQRT_2,
                    0.0,
                    Angle::degrees(120.0),
                ),
            ),
        ]
    }

    fn cube_faces(spin: Transform3D<f32>, eye: &Transform3D<f32>) -> Vec<DepthPlane> {
        let outward = Transform3D::translation(0.0, 0.0, 50.0);
        let faces = [
            Transform3D::identity(),
            Transform3D::rotation(0.0, 1.0, 0.0, Angle::degrees(180.0)),
            Transform3D::rotation(0.0, 1.0, 0.0, Angle::degrees(90.0)),
            Transform3D::rotation(0.0, 1.0, 0.0, Angle::degrees(-90.0)),
            Transform3D::rotation(1.0, 0.0, 0.0, Angle::degrees(90.0)),
            Transform3D::rotation(1.0, 0.0, 0.0, Angle::degrees(-90.0)),
        ];
        let cube = about_center(spin).then(eye);
        faces
            .into_iter()
            .map(|turn| plane(about_center(outward.then(&turn)).then(&cube)))
            .collect()
    }

    #[test]
    fn every_back_face_of_a_cube_paints_before_every_front_face() {
        for eye in [perspective(600.0), Transform3D::identity()] {
            for spin in spins() {
                let wrapper = plane(about_center(spin).then(&eye));
                for reversed in [false, true] {
                    let mut faces = cube_faces(spin, &eye);
                    if reversed {
                        faces.reverse();
                    }
                    let mut planes = vec![wrapper];
                    planes.extend(faces);
                    let sequence = sorted(&planes);
                    assert_eq!(sequence.len(), 7);
                    let back = |at: u32| planes[at as usize].accumulated.is_backface_visible();
                    let faces: Vec<u32> = sequence.into_iter().filter(|&at| at != 0).collect();
                    let first_front = faces
                        .iter()
                        .position(|&face| !back(face))
                        .expect("a cube shows a front face");
                    assert!(
                        faces[first_front..].iter().all(|&face| !back(face)),
                        "perspective {}, reversed {reversed}: {faces:?} puts a back face after \
                         a front one",
                        eye.m34 != 0.0,
                    );
                }
            }
        }
    }

    #[test]
    fn a_child_turned_in_its_parents_plane_paints_after_it() {
        let eye = perspective(400.0);
        let parent = Transform3D::rotation(0.0, 1.0, 0.0, Angle::degrees(35.0)).then(&eye);
        let child = about_center(Transform3D::rotation(0.0, 0.0, 1.0, Angle::degrees(25.0)))
            .then(&Transform3D::translation(10.0, 5.0, 0.0))
            .then(&parent);
        assert_eq!(sorted(&[plane(parent), plane(child)]), [0, 1]);
    }

    #[test]
    fn a_card_standing_on_a_floor_paints_over_it_wherever_it_stands() {
        let eye = perspective(400.0);
        let floor = plane(
            about_center(Transform3D::rotation(1.0, 0.0, 0.0, Angle::degrees(90.0)))
                .then(&Transform3D::translation(0.0, 80.0, 0.0))
                .then(&eye),
        );
        let card = |depth: f32| plane(Transform3D::translation(0.0, 30.0, depth).then(&eye));
        for depth in [40.0, 0.0, -40.0] {
            assert_eq!(
                sorted(&[floor, card(depth)]),
                [0, 1],
                "floor first, the card at depth {depth} paints after it",
            );
            assert_eq!(
                sorted(&[card(depth), floor]),
                [1, 0],
                "card first, the floor's plane, which nothing crosses, is the node, and the \
                 card at depth {depth} paints after it",
            );
        }
    }

    #[test]
    fn a_crossing_polygon_centred_on_the_nodes_plane_goes_to_the_eye_side() {
        let crossing = plane(about_center(Transform3D::rotation(
            0.0,
            1.0,
            0.0,
            Angle::degrees(-30.0),
        )));
        for (turn, facing) in [(30.0, true), (210.0, false)] {
            let node = about_center(Transform3D::rotation(0.0, 1.0, 0.0, Angle::degrees(turn)));
            let equation = super::Equation::of(&node).expect("invertible");
            assert_eq!(equation.faces_eye(), facing);
            let (side, crosses) = equation.side(&super::Solid::of(&crossing).polygon);
            assert!(crosses);
            assert_eq!(
                side,
                if facing {
                    super::Side::Front
                } else {
                    super::Side::Back
                },
                "turned {turn}: the eye side of the node",
            );
            assert_eq!(
                sorted(&[plane(node), crossing]),
                [0, 1],
                "turned {turn}: both are crossed, so the first is the node and the other \
                 paints after it",
            );
        }
    }

    #[test]
    fn more_mutually_crossing_planes_than_node_candidates_are_each_placed_once() {
        let eye = perspective(500.0);
        for eye in [eye, Transform3D::identity()] {
            let planes: Vec<DepthPlane> = (0..12_u8)
                .map(|step| {
                    plane(
                        about_center(Transform3D::rotation(
                            0.0,
                            1.0,
                            0.0,
                            Angle::degrees(f32::from(step) * 15.0),
                        ))
                        .then(&eye),
                    )
                })
                .collect();
            assert!(planes.len() > super::NODE_CANDIDATES);
            let mut sequence = sorted(&planes);
            sequence.sort_unstable();
            assert_eq!(sequence, (0..12).collect::<Vec<u32>>());
        }
    }

    #[test]
    fn coplanar_planes_keep_painting_order_from_either_side() {
        let eye = perspective(400.0);
        for turn in [20.0, 200.0] {
            let parent = Transform3D::rotation(0.0, 1.0, 0.0, Angle::degrees(turn)).then(&eye);
            let shifted = Transform3D::translation(30.0, 0.0, 0.0).then(&parent);
            let back = Transform3D::translation(0.0, 0.0, -60.0).then(&parent);
            let planes = [plane(parent), plane(shifted), plane(back)];
            let sequence = sorted(&planes);
            let facing = !parent.is_backface_visible();
            assert_eq!(
                sequence,
                if facing { [2, 0, 1] } else { [0, 1, 2] },
                "turned {turn}: the coplanar pair keeps painting order, the plane behind \
                 moves to the far side",
            );
        }
    }

    #[test]
    fn a_plane_behind_the_eye_or_singular_is_ordered_first() {
        let eye = perspective(100.0);
        let behind = plane(Transform3D::translation(0.0, 0.0, 300.0).then(&eye));
        let near = plane(Transform3D::translation(0.0, 0.0, 20.0).then(&eye));
        let far = plane(Transform3D::translation(0.0, 0.0, -20.0).then(&eye));
        let singular = plane(Transform3D::scale(0.0, 1.0, 1.0));
        assert_eq!(sorted(&[near, behind, far, singular]), [1, 3, 2, 0]);
    }
}
