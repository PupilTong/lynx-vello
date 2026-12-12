//! Behavior tests for CSS Transforms 2 3D rendering contexts
//! (`transform-style: preserve-3d`), `backface-visibility` and
//! `perspective-origin` in the paint-order builder and hit testing.

#![allow(clippy::float_cmp)]

use euclid::default::{Point2D, Transform3D};

use super::stacking;
use super::transform::flatten;
use crate::test_common::Doc;
use crate::tree::document::NodeId;
use crate::visual::{LayerKind, PaintItemKind, PaintOrder};

const STAGE: &str = "page { display: flex; position: relative; width: 800px; height: 600px; }
     .stage { display: flex; position: absolute; left: 100px; top: 100px;
              width: 200px; height: 200px; perspective: 400px; }
     .cube { display: flex; position: absolute; left: 50px; top: 50px;
             width: 100px; height: 100px; transform-style: preserve-3d; }
     .face { display: flex; position: absolute; left: 0px; top: 0px;
             width: 100px; height: 100px; background-color: teal; }
     .label { display: flex; width: 20px; height: 20px; background-color: red; }";

const TURNED_30: &str =
    "matrix3d(0.8660254, 0, -0.5, 0, 0, 1, 0, 0, 0.5, 0, 0.8660254, 0, 0, 0, 0, 1)";

fn turned_30() -> Transform3D<f32> {
    let (cos, sin) = (0.866_025_4, 0.5);
    Transform3D::new(
        cos, 0.0, -sin, 0.0, 0.0, 1.0, 0.0, 0.0, sin, 0.0, cos, 0.0, 0.0, 0.0, 0.0, 1.0,
    )
}

fn translation(x: f32, y: f32, z: f32) -> Transform3D<f32> {
    Transform3D::translation(x, y, z)
}

fn stage_perspective(origin: (f32, f32)) -> Transform3D<f32> {
    translation(-origin.0, -origin.1, 0.0)
        .then(&Transform3D::perspective(400.0))
        .then(&translation(origin.0, origin.1, 0.0))
}

fn boxes(order: &PaintOrder) -> Vec<NodeId> {
    order
        .items()
        .iter()
        .filter(|item| item.kind == PaintItemKind::ElementBox)
        .map(|item| item.node)
        .collect()
}

fn box_index(order: &PaintOrder, node: NodeId) -> usize {
    order
        .items()
        .iter()
        .position(|item| item.node == node && item.kind == PaintItemKind::ElementBox)
        .unwrap_or_else(|| panic!("{node:?} paints its box"))
}

fn world(order: &PaintOrder, node: NodeId) -> Transform3D<f32> {
    order.matrix(order.items()[box_index(order, node)].transform)
}

fn assert_maps_like(actual: &Transform3D<f32>, expected: &Transform3D<f32>, what: &str) {
    for (x, y) in [
        (0.0, 0.0),
        (100.0, 0.0),
        (0.0, 100.0),
        (100.0, 100.0),
        (37.0, 61.0),
    ] {
        let point = Point2D::new(x, y);
        let a = actual
            .transform_point2d(point)
            .expect("in front of the eye");
        let b = expected
            .transform_point2d(point)
            .expect("in front of the eye");
        assert!(
            (a.x - b.x).abs() < 1e-2 && (a.y - b.y).abs() < 1e-2,
            "{what}: ({x}, {y}) maps to {a:?}, expected {b:?}",
        );
    }
}

fn signed_area(matrix: &Transform3D<f32>) -> f32 {
    let corners = [(0.0, 0.0), (100.0, 0.0), (100.0, 100.0), (0.0, 100.0)].map(|(x, y)| {
        matrix
            .transform_point2d(Point2D::new(x, y))
            .expect("in front of the eye")
    });
    (0..4)
        .map(|at| {
            let (a, b) = (corners[at], corners[(at + 1) % 4]);
            a.x * b.y - b.x * a.y
        })
        .sum()
}

fn hit(doc: &mut Doc, x: f32, y: f32) -> Option<NodeId> {
    doc.dom.render();
    doc.dom
        .elements_from_point(Point2D::new(x, y))
        .first()
        .copied()
}

fn committed(doc: &mut Doc) -> std::sync::Arc<PaintOrder> {
    doc.dom.render();
    std::sync::Arc::clone(
        &doc.dom
            .committed_frame()
            .expect("render leaves a committed frame")
            .order,
    )
}

fn assert_layer_invariants(order: &PaintOrder) {
    let layers = order.layers();
    let items = order.items().len();
    for (index, layer) in layers.iter().enumerate() {
        assert!(
            !layer.items.is_empty() && layer.items.end <= items,
            "layer {index} has a non-empty range inside the items: {:?}",
            layer.items,
        );
        if index > 0 {
            assert!(
                layers[index - 1].items.start <= layer.items.start,
                "layers are ordered by their first item ({index})",
            );
        }
        if let Some(parent) = layer.parent {
            assert!(parent < index, "a parent precedes its child ({index})");
            let outer = &layers[parent].items;
            assert!(
                outer.start <= layer.items.start && layer.items.end <= outer.end,
                "layer {index} nests inside its parent {parent}",
            );
        }
    }
    for (a, first) in layers.iter().enumerate() {
        for (b, second) in layers.iter().enumerate().skip(a + 1) {
            let disjoint = first.items.end <= second.items.start;
            let nested = first.items.start <= second.items.start
                && second.items.end <= first.items.end
                && std::iter::successors(second.parent, |&up| layers[up].parent).any(|up| up == a);
            assert!(
                disjoint || nested,
                "layers {a} and {b} either nest along their parent links or do not meet",
            );
        }
    }
    for auto in order.auto_boxes() {
        assert!(auto.layer.is_none_or(|layer| layer < layers.len()));
    }
}

fn planes(order: &PaintOrder) -> Vec<(NodeId, Option<usize>)> {
    order
        .layers()
        .iter()
        .filter(|layer| matches!(layer.kind, LayerKind::Plane { .. }))
        .map(|layer| (layer.node, layer.parent))
        .collect()
}

#[test]
fn every_grouping_value_forces_a_flat_used_value() {
    let mut doc = Doc::with_css(STAGE);
    doc.add_ua_css(
        ".flow { display: block; width: 100px; }
         .inline { display: inline; transform-style: preserve-3d; }",
    );
    let root = doc.root;
    let stage = doc.el(root, "view.stage");
    let cube = doc.el(stage, "view.cube");
    doc.el(cube, "view.face");
    let flow = doc.el(root, "view.flow");
    let inline = doc.el(flow, "view.inline");
    doc.flush();
    let used = |doc: &Doc, node: NodeId| {
        stacking::used_preserve_3d(doc.dom.get(node).expect("live"), &doc.style(node))
    };
    assert!(used(&doc, cube), "nothing groups the cube");
    assert!(!used(&doc, inline), "an inline box is not transformable");
    for grouping in [
        "overflow: hidden",
        "overflow: clip",
        "overflow-x: clip",
        "overflow-y: scroll",
        "opacity: 0.5",
        "filter: blur(2px)",
        "backdrop-filter: blur(2px)",
        "clip-path: inset(2px)",
        "mask-image: linear-gradient(red, blue)",
        "contain: paint",
        "content-visibility: auto",
    ] {
        doc.set_inline(cube, grouping);
        doc.flush();
        assert_eq!(
            doc.value(cube, "transform-style"),
            "preserve-3d",
            "{grouping}: the computed value stays",
        );
        assert!(!used(&doc, cube), "{grouping} forces a flat used value");
    }
    doc.set_inline(cube, "");
    doc.flush();
    assert!(used(&doc, cube));
}

#[test]
fn an_animated_opacity_forces_a_flat_used_value() {
    let mut doc = Doc::with_css(&format!(
        "{STAGE} .cube {{ animation: fade 1s linear infinite; }}
         @keyframes fade {{ from {{ opacity: 1; }} to {{ opacity: 0.5; }} }}"
    ));
    let root = doc.root;
    let stage = doc.el(root, "view.stage");
    let cube = doc.el(stage, "view.cube");
    doc.el(cube, "view.face");
    doc.dom.render();
    doc.dom.advance_animations(0.0);
    assert!(doc.dom.advance_animations(0.25).needs_next_frame);
    doc.dom.render();
    let node = doc.dom.get(cube).expect("live");
    assert!(node.animates_opacity());
    assert!(!stacking::used_preserve_3d(node, &doc.style(cube)));
}

#[test]
fn a_computed_preserve_3d_contains_a_fixed_box_and_stacks_while_used_flat() {
    let mut doc = Doc::with_css(
        "page { display: flex; position: relative; width: 800px; height: 600px; }
         .holder { display: flex; position: absolute; left: 50px; top: 60px;
                   width: 100px; height: 100px; transform-style: preserve-3d;
                   overflow: hidden; }
         .fixed { display: flex; position: fixed; left: 10px; top: 10px;
                  width: 20px; height: 20px; }",
    );
    let root = doc.root;
    let holder = doc.el(root, "view.holder");
    let fixed = doc.el(holder, "view.fixed");
    let order = doc.dom.build_paint_order();
    let node = doc.dom.get(holder).expect("live");
    let style = doc.style(holder);
    assert!(
        !stacking::used_preserve_3d(node, &style),
        "overflow flattens it"
    );
    assert!(stacking::establishes_stacking_context(node, &style, true));
    let origin = world(&order, fixed)
        .transform_point2d(Point2D::new(0.0, 0.0))
        .expect("affine");
    assert_eq!(
        (origin.x, origin.y),
        (60.0, 70.0),
        "the fixed box is placed against the holder, not the viewport",
    );
}

#[test]
fn a_participant_composes_its_depth_and_a_flat_child_flattens_it() {
    let mut doc = Doc::with_css(&format!(
        "{STAGE} .mid {{ display: flex; position: absolute; left: 0px; top: 0px;
                         width: 100px; height: 100px; transform-style: preserve-3d; }}
         .deep {{ display: flex; position: absolute; left: 0px; top: 0px;
                  width: 100px; height: 100px; transform: translateZ(60px); }}
         .plain {{ display: flex; position: absolute; left: 0px; top: 0px;
                   width: 100px; height: 100px; }}"
    ));
    let root = doc.root;
    let stage = doc.el(root, "view.stage");
    let cube = doc.el(stage, "view.cube");
    doc.set_inline(cube, &format!("transform: {TURNED_30}"));
    let mid = doc.el(cube, "view.mid");
    let leaf = doc.el(mid, "view.deep");
    let plain = doc.el(cube, "view.plain");
    let grand = doc.el(plain, "view.deep");
    let order = doc.dom.build_paint_order();

    let cube_accumulated = translation(-50.0, -50.0, 0.0)
        .then(&turned_30())
        .then(&translation(50.0, 50.0, 0.0))
        .then(&translation(50.0, 50.0, 0.0))
        .then(&stage_perspective((100.0, 100.0)));
    let target = translation(100.0, 100.0, 0.0);
    let flat_world = flatten(cube_accumulated).then(&target);
    let deep_world = flatten(translation(0.0, 0.0, 60.0).then(&cube_accumulated)).then(&target);

    assert_maps_like(&world(&order, cube), &flat_world, "the establisher");
    assert_maps_like(&world(&order, mid), &flat_world, "the extender");
    assert_maps_like(
        &world(&order, leaf),
        &deep_world,
        "a child of an extender keeps its z",
    );
    assert_maps_like(&world(&order, plain), &flat_world, "a flat participant");
    assert_maps_like(
        &world(&order, grand),
        &flat_world,
        "a grandchild through a flat child is flattened into it",
    );
    let apart = |a: &Transform3D<f32>, b: &Transform3D<f32>| {
        let point = Point2D::new(0.0, 0.0);
        let (a, b) = (
            a.transform_point2d(point).expect("in front"),
            b.transform_point2d(point).expect("in front"),
        );
        (a.x - b.x).abs() + (a.y - b.y).abs()
    };
    assert!(
        apart(&deep_world, &flat_world) > 5.0,
        "the fixture tells the two compositions apart"
    );
    assert_eq!(
        boxes(&order).last(),
        Some(&leaf),
        "the leaf nearer the eye paints last"
    );
    assert_layer_invariants(&order);
}

#[test]
fn a_planar_participant_paints_in_its_parents_plane() {
    let mut doc = Doc::with_css(STAGE);
    let root = doc.root;
    let stage = doc.el(root, "view.stage");
    let cube = doc.el(stage, "view.cube");
    doc.set_inline(cube, "transform: rotateY(30deg)");
    let spun = doc.el(cube, "view.face");
    doc.set_inline(spun, "transform: rotate(20deg); width: 40px; height: 40px");
    let turned = doc.el(cube, "view.face");
    doc.set_inline(turned, "transform: rotateY(60deg); left: 60px");
    let order = doc.dom.build_paint_order();
    let found = planes(&order);
    assert_eq!(found.len(), 2, "the cube and the turned face: {found:?}");
    assert!(found.contains(&(cube, None)));
    assert!(
        found.contains(&(turned, None)),
        "a turned face is a plane of the context, not one nested in the cube's",
    );
    let cube_layer = order
        .layers()
        .iter()
        .find(|layer| layer.node == cube)
        .expect("the cube's plane");
    assert!(
        cube_layer.items.contains(&box_index(&order, spun)),
        "a planar participant paints inside its parent's plane",
    );
    assert!(!cube_layer.items.contains(&box_index(&order, turned)));
    assert_layer_invariants(&order);
}

fn cube_doc(spin: &str, extra: &str, reversed: bool) -> (Doc, NodeId, Vec<(NodeId, NodeId)>) {
    let mut doc = Doc::with_css(&format!("{STAGE} {extra}"));
    let root = doc.root;
    let stage = doc.el(root, "view.stage");
    let cube = doc.el(stage, "view.cube");
    doc.set_inline(cube, &format!("transform: {spin}"));
    let mut turns = [
        "",
        "rotateY(180deg)",
        "rotateY(90deg)",
        "rotateY(-90deg)",
        "rotateX(90deg)",
        "rotateX(-90deg)",
    ];
    if reversed {
        turns.reverse();
    }
    let mut faces = Vec::new();
    for turn in turns {
        let face = doc.el(cube, "view.face");
        doc.set_inline(face, &format!("transform: {turn} translateZ(50px)"));
        let label = doc.el(face, "view.label");
        faces.push((face, label));
    }
    (doc, cube, faces)
}

#[test]
fn the_faces_of_a_cube_paint_back_to_front_each_in_one_run() {
    let reference = {
        let mut doc = Doc::with_css(STAGE);
        let root = doc.root;
        let stage = doc.el(root, "view.stage");
        let face = doc.el(stage, "view.face");
        let order = doc.dom.build_paint_order();
        signed_area(&world(&order, face))
    };
    for extra in [
        "",
        ".stage { perspective: none; }",
        ".stage { perspective: none; } .cube { background-color: navy; }",
    ] {
        for spin in [
            "rotateX(-25deg) rotateY(-35deg)",
            "rotateX(30deg) rotateY(140deg)",
            "rotateY(200deg) rotateX(-60deg)",
        ] {
            for reversed in [false, true] {
                let (mut doc, _, faces) = cube_doc(spin, extra, reversed);
                let order = doc.dom.build_paint_order();
                assert_layer_invariants(&order);
                let mut back = Vec::new();
                let mut front = Vec::new();
                for &(face, label) in &faces {
                    let at = box_index(&order, face);
                    assert_eq!(
                        box_index(&order, label),
                        at + 1,
                        "{extra} {spin}: a face and its label are one run",
                    );
                    if signed_area(&world(&order, face)) * reference < 0.0 {
                        back.push(at);
                    } else {
                        front.push(at);
                    }
                }
                assert_eq!(back.len(), 3, "{extra} {spin}: three faces turn away");
                assert!(
                    back.iter().max() < front.iter().min(),
                    "{extra} {spin} reversed {reversed}: every back face paints before every \
                     front face ({back:?}, {front:?})",
                );
            }
        }
    }
}

#[test]
fn a_plane_that_holds_no_items_takes_no_part_in_the_order() {
    let css = format!(
        "{STAGE} .stage {{ perspective: none; }}
         .cube {{ visibility: hidden; }}
         .face {{ visibility: visible; }}
         .face.empty {{ visibility: hidden; }}"
    );
    let build = |with_empty: bool| {
        let mut doc = Doc::with_css(&css);
        let root = doc.root;
        let stage = doc.el(root, "view.stage");
        let cube = doc.el(stage, "view.cube");
        if with_empty {
            let empty = doc.el(cube, "view.face.empty");
            doc.set_inline(empty, "left: 10px; transform: rotateY(-80deg)");
        }
        let a = doc.el(cube, "view.face");
        doc.set_inline(a, "transform: rotateY(40deg)");
        let b = doc.el(cube, "view.face");
        doc.set_inline(b, "left: 20px; transform: rotateY(-40deg)");
        let order = doc.dom.build_paint_order();
        assert_layer_invariants(&order);
        (box_index(&order, a), box_index(&order, b))
    };
    let (a, b) = build(false);
    assert!(a < b, "the first of two crossing planes is the node");
    let (a, b) = build(true);
    assert!(
        a < b,
        "an empty plane before them, which as a node would put the second first, changes \
         nothing",
    );
}

#[test]
fn an_empty_extender_plane_leaves_no_layer_behind() {
    let mut doc = Doc::with_css(&format!(
        "{STAGE} .mid {{ display: flex; position: absolute; left: 0px; top: 0px;
                         width: 100px; height: 100px; transform-style: preserve-3d;
                         visibility: hidden; transform: rotateY(20deg); }}
         .mid .face {{ visibility: visible; }}"
    ));
    let root = doc.root;
    let stage = doc.el(root, "view.stage");
    let cube = doc.el(stage, "view.cube");
    doc.set_inline(cube, "transform: rotateX(20deg)");
    let mid = doc.el(cube, "view.mid");
    let near = doc.el(mid, "view.face");
    doc.set_inline(near, "transform: rotateY(40deg) translateZ(30px)");
    let far = doc.el(mid, "view.face");
    doc.set_inline(far, "transform: rotateY(-40deg) translateZ(-30px)");
    let order = doc.dom.build_paint_order();
    assert_layer_invariants(&order);
    assert!(
        !order.layers().iter().any(|layer| layer.node == mid),
        "the hidden extender's own plane holds nothing and is removed",
    );
    let found = planes(&order);
    assert!(found.contains(&(near, None)) && found.contains(&(far, None)));
    assert!(box_index(&order, far) < box_index(&order, near));
}

#[test]
fn a_context_inside_a_flat_plane_is_ordered_inside_that_plane() {
    let mut doc = Doc::with_css(&format!(
        "{STAGE} .flatface {{ display: flex; position: absolute; left: 0px; top: 0px;
                              width: 100px; height: 100px; background-color: navy; }}
         .inner {{ display: flex; position: absolute; left: 10px; top: 10px;
                   width: 60px; height: 60px; transform-style: preserve-3d;
                   transform: rotateY(25deg); }}
         .chip {{ display: flex; position: absolute; left: 0px; top: 0px;
                  width: 30px; height: 30px; background-color: gold; }}"
    ));
    let root = doc.root;
    let stage = doc.el(root, "view.stage");
    let cube = doc.el(stage, "view.cube");
    let back = doc.el(cube, "view.face");
    doc.set_inline(back, "transform: translateZ(-40px)");
    let holder = doc.el(cube, "view.flatface");
    doc.set_inline(holder, "transform: rotateY(-30deg) translateZ(20px)");
    let inner = doc.el(holder, "view.inner");
    let raised = doc.el(inner, "view.chip");
    doc.set_inline(raised, "transform: translateZ(20px)");
    let sunk = doc.el(inner, "view.chip");
    doc.set_inline(sunk, "transform: translateZ(-20px)");
    let order = doc.dom.build_paint_order();
    assert_layer_invariants(&order);
    let painted = boxes(&order);
    let at = |node: NodeId| {
        painted
            .iter()
            .position(|&entry| entry == node)
            .expect("painted")
    };
    assert!(
        at(back) < at(holder),
        "the outer context orders the far face first"
    );
    assert!(
        at(holder) < at(sunk) && at(sunk) < at(inner) && at(inner) < at(raised),
        "the inner context, far to near, stays in the holder's plane: {painted:?}",
    );
    let holder_plane = order
        .layers()
        .iter()
        .find(|layer| layer.node == holder)
        .expect("the holder is a plane");
    assert!(
        holder_plane.items.contains(&box_index(&order, raised)),
        "the nested context is flattened into the holder's plane",
    );
}

#[test]
fn a_page_without_preserve_3d_takes_no_plane_buffer_and_builds_the_same_order() {
    let pages = [
        "page { display: flex; position: relative; width: 800px; height: 600px; }
         .a { display: flex; position: absolute; left: 10px; top: 10px; width: 100px;
              height: 100px; opacity: 0.5; perspective: 200px; }
         .b { display: flex; width: 50px; height: 50px; transform: rotateY(30deg); }",
        STAGE,
    ];
    for css in pages {
        let build = |extra: &str| {
            let mut doc = Doc::with_css(&format!(
                "{css} .a, .b, .stage, .face {{ {extra} }} .cube {{ transform-style: flat; }}"
            ));
            let root = doc.root;
            let a = doc.el(root, "view.a");
            doc.el(a, "view.b");
            let stage = doc.el(root, "view.stage");
            let cube = doc.el(stage, "view.cube");
            let face = doc.el(cube, "view.face");
            doc.set_inline(face, "transform: rotateX(20deg)");
            doc.dom.render();
            assert_eq!(doc.dom.plane_buffers(), 0, "{extra}: no plane buffer");
            format!("{:?}", doc.dom.build_paint_order())
        };
        let plain = build("");
        assert_eq!(
            build("backface-visibility: hidden"),
            plain,
            "a front-facing hidden backface changes nothing",
        );
        assert_eq!(
            build("perspective-origin: 50% 50%"),
            plain,
            "the default perspective origin, written out, changes nothing",
        );
    }
}

fn card_doc(turn: &str) -> (Doc, NodeId, NodeId) {
    let mut doc = Doc::with_css(&format!(
        "{STAGE} .front, .back {{ position: absolute; left: 0px; top: 0px; width: 100px;
                                   height: 100px; backface-visibility: hidden; }}
         .front {{ display: flex; background-color: red; }}
         .back {{ display: flex; background-color: blue; transform: rotateY(180deg); }}"
    ));
    let root = doc.root;
    let stage = doc.el(root, "view.stage");
    let card = doc.el(stage, "view.cube");
    doc.set_inline(card, &format!("transform: rotateY({turn})"));
    let front = doc.el(card, "view.front");
    let back = doc.el(card, "view.back");
    (doc, front, back)
}

#[test]
fn a_flipped_card_paints_and_hits_the_face_toward_the_eye() {
    let (mut doc, front, back) = card_doc("0deg");
    let painted = boxes(&doc.dom.build_paint_order());
    assert!(painted.contains(&front) && !painted.contains(&back));
    assert_eq!(hit(&mut doc, 200.0, 200.0), Some(front));

    let (mut doc, front, back) = card_doc("180deg");
    let painted = boxes(&doc.dom.build_paint_order());
    assert!(
        !painted.contains(&front),
        "a box that is no stacking context is culled with its preserve-3d parent's face",
    );
    assert!(painted.contains(&back));
    assert_eq!(hit(&mut doc, 200.0, 200.0), Some(back));
}

#[test]
fn a_turned_away_box_in_a_flat_parent_is_culled_and_a_mirrored_one_is_not() {
    let css = "page { display: flex; position: relative; width: 800px; height: 600px; }
         .card { display: flex; position: absolute; left: 10px; top: 10px; width: 100px;
                 height: 100px; backface-visibility: hidden; }";
    let mut doc = Doc::with_css(css);
    let root = doc.root;
    let turned = doc.el(root, "view.card");
    doc.set_inline(turned, "transform: rotateY(180deg)");
    let painted = boxes(&doc.dom.build_paint_order());
    assert!(!painted.contains(&turned));
    assert_eq!(hit(&mut doc, 60.0, 60.0), Some(root));

    let mut doc = Doc::with_css(css);
    let root = doc.root;
    let mirrored = doc.el(root, "view.card");
    doc.set_inline(mirrored, "transform: scaleX(-1)");
    let painted = boxes(&doc.dom.build_paint_order());
    assert!(painted.contains(&mirrored), "a mirror shows the front face");
    assert_eq!(hit(&mut doc, 60.0, 60.0), Some(mirrored));
}

#[test]
fn perspective_origin_moves_the_vanishing_point() {
    for (origin, at) in [
        ("left top", (0.0, 0.0)),
        ("30px 70px", (30.0, 70.0)),
        ("right 25%", (200.0, 50.0)),
    ] {
        let mut doc = Doc::with_css(&format!(
            "{STAGE} .stage {{ perspective-origin: {origin}; }}
             .chip {{ display: flex; position: absolute; left: 20px; top: 40px;
                      width: 100px; height: 100px; transform: translateZ(100px); }}"
        ));
        let root = doc.root;
        let stage = doc.el(root, "view.stage");
        let chip = doc.el(stage, "view.chip");
        let order = doc.dom.build_paint_order();
        let expected = flatten(
            translation(0.0, 0.0, 100.0)
                .then(&translation(20.0, 40.0, 0.0))
                .then(&stage_perspective(at)),
        )
        .then(&translation(100.0, 100.0, 0.0));
        assert_maps_like(&world(&order, chip), &expected, origin);
    }
}

#[test]
fn a_plane_moved_toward_the_eye_is_hit_before_a_later_one() {
    let mut doc = Doc::with_css(STAGE);
    let root = doc.root;
    let stage = doc.el(root, "view.stage");
    let cube = doc.el(stage, "view.cube");
    let near = doc.el(cube, "view.face");
    doc.set_inline(near, "transform: translateZ(40px)");
    let far = doc.el(cube, "view.face");
    doc.set_inline(far, "transform: translateZ(-40px)");
    let order = doc.dom.build_paint_order();
    assert!(box_index(&order, far) < box_index(&order, near));
    assert_eq!(hit(&mut doc, 200.0, 200.0), Some(near));

    doc.set_inline(cube, "transform-style: flat");
    assert_eq!(
        hit(&mut doc, 200.0, 200.0),
        Some(far),
        "flat, the later sibling is on top"
    );
}

#[test]
fn toggling_each_property_rebuilds_the_committed_order() {
    let mut doc = Doc::with_css(&format!(
        "{STAGE} .holder {{ display: flex; position: absolute; left: 400px; top: 300px;
                            width: 100px; height: 100px; }}
         .fixed {{ display: flex; position: fixed; left: 10px; top: 10px;
                   width: 20px; height: 20px; }}"
    ));
    let root = doc.root;
    let stage = doc.el(root, "view.stage");
    let cube = doc.el(stage, "view.cube");
    let near = doc.el(cube, "view.face");
    doc.set_inline(near, "transform: translateZ(40px)");
    let far = doc.el(cube, "view.face");
    doc.set_inline(far, "transform: translateZ(-40px)");
    let holder = doc.el(root, "view.holder");
    let fixed = doc.el(holder, "view.fixed");

    let order = committed(&mut doc);
    assert!(box_index(&order, far) < box_index(&order, near));
    let origin = |order: &PaintOrder| {
        let point = world(order, fixed)
            .transform_point2d(Point2D::new(0.0, 0.0))
            .expect("affine");
        (point.x, point.y)
    };
    assert_eq!(origin(&order), (10.0, 10.0));

    doc.set_inline(cube, "transform-style: flat");
    let order = committed(&mut doc);
    assert!(box_index(&order, near) < box_index(&order, far));
    doc.set_inline(cube, "transform-style: preserve-3d");
    let order = committed(&mut doc);
    assert!(box_index(&order, far) < box_index(&order, near));

    doc.set_inline(holder, "transform-style: preserve-3d");
    let order = committed(&mut doc);
    assert_eq!(
        origin(&order),
        (410.0, 310.0),
        "the fixed box is laid out again against its new containing block",
    );

    doc.set_inline(
        near,
        "transform: translateZ(40px) rotateY(180deg); backface-visibility: hidden",
    );
    let order = committed(&mut doc);
    assert!(!boxes(&order).contains(&near));
    doc.set_inline(near, "transform: translateZ(40px) rotateY(180deg)");
    let order = committed(&mut doc);
    assert!(boxes(&order).contains(&near));

    let before = world(&committed(&mut doc), near);
    doc.set_inline(stage, "perspective-origin: left top");
    let after = world(&committed(&mut doc), near);
    let corner = Point2D::new(0.0, 0.0);
    assert_ne!(
        before.transform_point2d(corner),
        after.transform_point2d(corner),
        "a new perspective origin moves the projection",
    );
}
