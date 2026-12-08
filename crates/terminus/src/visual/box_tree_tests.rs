//! Tests for the box-tree record: its order and parents against the flat tree
//! of rendered boxes, and box rectangles at a consumer's scroll offsets.

#![allow(clippy::float_cmp, reason = "the expectations are exact CSS px")]

use std::sync::Arc;

use euclid::default::{Point2D, Rect, Size2D, Vector2D};
use seldon::style::Overflow;

use super::{BoxTree, CommittedFrame, PaintItem, RenderedBox, ScrollSlot};
use crate::test_common::Doc;
use crate::tree::document::NodeId;
use crate::tree::node::Node;
use crate::tree::shadow::ShadowRootMode;

fn recorded(css: &str) -> Doc {
    let mut doc = Doc::with_css(css);
    doc.dom.set_box_tree_recorded(true);
    doc
}

fn shape(frame: &CommittedFrame) -> Vec<(NodeId, Option<NodeId>)> {
    let tree = frame.box_tree().expect("the record is on");
    let boxes = tree.boxes();
    boxes
        .iter()
        .map(|entry| {
            (
                entry.node(),
                entry.parent().map(|parent| boxes[parent].node()),
            )
        })
        .collect()
}

fn generated_text(tree: &BoxTree, index: usize) -> Option<String> {
    tree.generated_pieces(index).map(Iterator::collect)
}

fn index_of(tree: &BoxTree, node: NodeId) -> usize {
    tree.boxes()
        .iter()
        .position(|entry| entry.node() == node)
        .expect("the node has a box")
}

fn entry(frame: &CommittedFrame, node: NodeId) -> RenderedBox {
    let tree = frame.box_tree().expect("the record is on");
    tree.boxes()[index_of(tree, node)]
}

fn rect_at(
    frame: &CommittedFrame,
    node: NodeId,
    offset_of: &dyn Fn(&ScrollSlot) -> Option<Vector2D<f32>>,
) -> Option<Rect<f32>> {
    let index = index_of(frame.box_tree().expect("the record is on"), node);
    frame.box_rects(offset_of, None).rect(index)
}

fn committed(_: &ScrollSlot) -> Option<Vector2D<f32>> {
    None
}

fn assert_close(actual: Rect<f32>, expected: Rect<f32>) {
    let close = |a: f32, b: f32| (a - b).abs() < 1.0e-3;
    assert!(
        close(actual.origin.x, expected.origin.x)
            && close(actual.origin.y, expected.origin.y)
            && close(actual.size.width, expected.size.width)
            && close(actual.size.height, expected.size.height),
        "{actual:?} != {expected:?}"
    );
}

#[test]
fn the_record_is_the_flat_tree_order_whatever_the_paint_order() {
    let mut doc = recorded(
        "page { display: flex; position: relative; width: 800px; height: 600px; }
         .a { position: relative; z-index: 1; width: 50px; height: 50px; }
         .b { width: 50px; height: 50px; }
         .c { order: -1; width: 50px; height: 50px; }
         .d { position: relative; z-index: -1; width: 50px; height: 50px; }",
    );
    let root = doc.root;
    let a = doc.el(root, ".a");
    let a1 = doc.el(a, "view");
    let b = doc.el(root, ".b");
    let c = doc.el(root, ".c");
    let d = doc.el(root, ".d");
    let frame = doc.dom.commit();
    assert_eq!(
        shape(&frame),
        [
            (root, None),
            (a, Some(root)),
            (a1, Some(a)),
            (b, Some(root)),
            (c, Some(root)),
            (d, Some(root)),
        ]
    );
}

#[test]
fn a_slotted_child_hangs_under_the_slots_nearest_box() {
    let mut doc = recorded("page { display: flex; width: 800px; height: 600px; }");
    let root = doc.root;
    let host = doc.el(root, "view");
    let shadow = doc.dom.attach_shadow(host, ShadowRootMode::Open);
    doc.dom.add_shadow_stylesheet(
        shadow,
        "slot { display: contents; } div { display: flex; } span { display: flex; }",
    );
    let outer = doc.dom.create_element("div", ());
    doc.dom.append_child(shadow, outer);
    let slot = doc.dom.create_element("slot", ());
    doc.dom.append_child(outer, slot);
    let after = doc.dom.create_element("span", ());
    doc.dom.append_child(outer, after);
    let slotted = doc.el(host, "view");
    let frame = doc.dom.commit();
    assert_eq!(
        shape(&frame),
        [
            (root, None),
            (host, Some(root)),
            (outer, Some(host)),
            (slotted, Some(outer)),
            (after, Some(outer)),
        ]
    );
}

#[test]
fn boxless_and_skipped_elements_are_absent() {
    let mut doc = recorded(
        "page { display: flex; width: 800px; height: 600px; }
         .none { display: none; }
         .contents { display: contents; }
         .skipped { content-visibility: hidden; width: 20px; height: 20px; }",
    );
    let root = doc.root;
    let none = doc.el(root, ".none");
    doc.el(none, "view");
    let contents = doc.el(root, ".contents");
    let first = doc.el(contents, "view");
    let second = doc.el(contents, "view");
    let skipped = doc.el(root, ".skipped");
    doc.el(skipped, "view");
    let frame = doc.dom.commit();
    assert_eq!(
        shape(&frame),
        [
            (root, None),
            (first, Some(root)),
            (second, Some(root)),
            (skipped, Some(root)),
        ]
    );
}

#[test]
fn loose_text_in_a_flex_container_records_its_anonymous_block_box() {
    let mut doc = recorded(
        "page { display: flex; width: 800px; height: 600px; }
         .row { display: flex; width: 200px; height: 40px; }",
    );
    let root = doc.root;
    let row = doc.el(root, ".row");
    let text = doc.dom.create_text_node("loose", ());
    doc.dom.append_child(row, text);
    let after = doc.el(row, "view");
    let frame = doc.dom.commit();
    let tree = frame.box_tree().expect("recorded");
    let boxes = tree.boxes();
    assert_eq!(boxes.len(), 5);
    assert_eq!(boxes[1].node(), row);
    let anonymous = boxes[2];
    assert!(anonymous.is_anonymous());
    assert_eq!(anonymous.parent(), Some(1));
    assert!(frame.box_rects(&committed, None).rect(2).is_some());
    assert_eq!(boxes[3].node(), text);
    assert!(boxes[3].is_text() && !boxes[3].is_anonymous());
    assert_eq!(boxes[3].parent(), Some(2));
    assert_eq!(frame.box_rects(&committed, None).rect(3), None);
    assert_eq!(boxes[4].node(), after);
    assert!(!boxes[4].is_anonymous() && !boxes[4].is_text());
}

#[test]
fn an_inline_box_is_recorded_without_a_rectangle() {
    let mut doc = recorded("page { display: flex; width: 800px; height: 600px; }");
    doc.add_ua_css("p { display: block; width: 200px; } span { display: inline; }");
    let root = doc.root;
    let paragraph = doc.el(root, "p");
    let span = doc.el(paragraph, "span");
    let text = doc.dom.create_text_node("inline", ());
    doc.dom.append_child(span, text);
    let frame = doc.dom.commit();
    assert_eq!(
        shape(&frame),
        [
            (root, None),
            (paragraph, Some(root)),
            (span, Some(paragraph)),
            (text, Some(span)),
        ]
    );
    assert!(entry(&frame, span).is_inline());
    assert!(entry(&frame, text).is_text());
    assert!(!entry(&frame, paragraph).is_inline());
    assert_eq!(rect_at(&frame, span, &committed), None);
}

#[test]
fn an_atom_inside_an_inline_box_hangs_under_the_inline_box() {
    let mut doc = recorded("page { display: flex; width: 800px; height: 600px; }");
    doc.add_ua_css(
        "p { display: block; width: 200px; } span { display: inline; }
         em { display: inline; } i { display: flex; width: 10px; height: 10px; }",
    );
    let root = doc.root;
    let paragraph = doc.el(root, "p");
    let carrier = doc.el(paragraph, "span");
    let plain = doc.el(carrier, "em");
    let atom = doc.el(carrier, "i");
    let frame = doc.dom.commit();
    assert_eq!(
        shape(&frame),
        [
            (root, None),
            (paragraph, Some(root)),
            (carrier, Some(paragraph)),
            (plain, Some(carrier)),
            (atom, Some(carrier)),
        ]
    );
    assert!(entry(&frame, carrier).is_inline() && entry(&frame, plain).is_inline());
    assert!(!entry(&frame, atom).is_inline());
    assert_eq!(rect_at(&frame, carrier, &committed), None);
    assert_eq!(
        rect_at(&frame, atom, &committed),
        doc.dom.bounding_client_rect(atom)
    );
}

#[test]
fn a_nested_lynx_text_is_recorded_as_inline_content() {
    let mut doc = recorded("page { display: flex; width: 800px; height: 600px; }");
    doc.define_lynx_text("text");
    let root = doc.root;
    let paragraph = doc.el(root, "text");
    let first = doc.dom.create_text_node("outer ", ());
    doc.dom.append_child(paragraph, first);
    let nested = doc.el(paragraph, "text");
    let second = doc.dom.create_text_node("inner", ());
    doc.dom.append_child(nested, second);
    let frame = doc.dom.commit();
    assert_eq!(
        shape(&frame),
        [
            (root, None),
            (paragraph, Some(root)),
            (first, Some(paragraph)),
            (nested, Some(paragraph)),
            (second, Some(nested)),
        ]
    );
    assert!(entry(&frame, nested).is_inline());
    assert!(!entry(&frame, paragraph).is_inline());
    assert_eq!(rect_at(&frame, nested, &committed), None);
    assert_eq!(
        rect_at(&frame, paragraph, &committed),
        doc.dom.bounding_client_rect(paragraph)
    );
}

#[test]
fn a_hidden_box_is_recorded_with_its_visible_child() {
    let mut doc = recorded(
        "page { display: flex; width: 800px; height: 600px; }
         .hidden { display: flex; visibility: hidden; width: 100px; height: 100px; }
         .shown { visibility: visible; width: 10px; height: 10px; }",
    );
    let root = doc.root;
    let hidden = doc.el(root, ".hidden");
    let shown = doc.el(hidden, ".shown");
    let frame = doc.dom.commit();
    assert_eq!(
        shape(&frame),
        [(root, None), (hidden, Some(root)), (shown, Some(hidden))]
    );
    assert_eq!(rect_at(&frame, hidden, &committed), None);
    assert_eq!(
        rect_at(&frame, shown, &committed),
        doc.dom.bounding_client_rect(shown)
    );
}

#[test]
fn text_boxes_keep_their_place_among_element_siblings() {
    let mut doc = recorded("page { display: flex; width: 800px; height: 600px; }");
    doc.add_ua_css(
        "p { display: block; width: 200px; } span { display: inline; }
         i { display: inline-block; width: 10px; height: 10px; }
         .contents { display: contents; } .none { display: none; }",
    );
    let root = doc.root;
    let paragraph = doc.el(root, "p");
    let head = doc.dom.create_text_node("head ", ());
    doc.dom.append_child(paragraph, head);
    let atom = doc.el(paragraph, "i");
    let contents = doc.el(paragraph, ".contents");
    let inside = doc.dom.create_text_node("inside ", ());
    doc.dom.append_child(contents, inside);
    let gone = doc.el(paragraph, ".none");
    let unseen = doc.dom.create_text_node("unseen", ());
    doc.dom.append_child(gone, unseen);
    let tail = doc.dom.create_text_node("tail", ());
    doc.dom.append_child(paragraph, tail);
    let frame = doc.dom.commit();
    assert_eq!(
        shape(&frame),
        [
            (root, None),
            (paragraph, Some(root)),
            (head, Some(paragraph)),
            (atom, Some(paragraph)),
            (inside, Some(paragraph)),
            (tail, Some(paragraph)),
        ]
    );
}

#[test]
fn skipped_and_replaced_contents_record_no_text() {
    let mut doc = recorded(
        "page { display: flex; width: 800px; height: 600px; }
         .skipped { display: block; content-visibility: hidden; width: 20px; height: 20px; }
         text { content: '[' attr(label) ']'; }",
    );
    doc.define_lynx_text("text");
    let root = doc.root;
    let skipped = doc.el(root, "p.skipped");
    let hidden = doc.dom.create_text_node("hidden", ());
    doc.dom.append_child(skipped, hidden);
    let generated = doc.el(root, "text[label=made up]");
    let replaced = doc.dom.create_text_node("replaced", ());
    doc.dom.append_child(generated, replaced);
    let frame = doc.dom.commit();
    assert_eq!(
        shape(&frame),
        [(root, None), (skipped, Some(root)), (generated, Some(root))]
    );
    let tree = frame.box_tree().expect("recorded");
    assert_eq!(generated_text(tree, 2).as_deref(), Some("[made up]"));
    assert_eq!(generated_text(tree, 1), None);
    assert_eq!(generated_text(tree, 0), None);
}

#[test]
fn a_box_records_its_computed_visibility() {
    let mut doc = recorded(
        "page { display: flex; width: 800px; height: 600px; }
         .hidden { visibility: hidden; width: 10px; height: 10px; }
         .shown { visibility: visible; width: 10px; height: 10px; }",
    );
    let root = doc.root;
    let hidden = doc.el(root, ".hidden");
    let shown = doc.el(hidden, ".shown");
    let inherited = doc.el(hidden, "view");
    let frame = doc.dom.commit();
    assert!(!entry(&frame, root).is_invisible());
    assert!(entry(&frame, hidden).is_invisible());
    assert!(!entry(&frame, shown).is_invisible());
    assert!(entry(&frame, inherited).is_invisible());
}

#[test]
fn a_box_that_clips_both_axes_records_it() {
    let mut doc = recorded(
        "page { display: flex; width: 800px; height: 600px; }
         .clip { overflow: clip; width: 10px; height: 10px; }
         .hidden { overflow: hidden; width: 10px; height: 10px; }
         .scroll { overflow: scroll; width: 10px; height: 10px; }
         .paint { contain: paint; width: 10px; height: 10px; }
         .plain { width: 10px; height: 10px; }",
    );
    let root = doc.root;
    let clip = doc.el(root, ".clip");
    let hidden = doc.el(root, ".hidden");
    let scroll = doc.el(root, ".scroll");
    let paint = doc.el(root, ".paint");
    let plain = doc.el(root, ".plain");
    let frame = doc.dom.commit();
    assert!(entry(&frame, clip).clips_children());
    assert!(entry(&frame, hidden).clips_children());
    assert!(entry(&frame, scroll).clips_children());
    assert!(entry(&frame, paint).clips_children());
    assert!(!entry(&frame, plain).clips_children());
}

#[test]
fn a_box_that_clips_one_axis_is_not_recorded_as_clipping() {
    let mut doc = recorded(
        "page { display: flex; width: 800px; height: 600px; }
         .one { overflow-x: clip; overflow-y: visible; width: 10px; height: 10px; }",
    );
    let root = doc.root;
    let one = doc.el(root, ".one");
    let frame = doc.dom.commit();
    let style = doc
        .dom
        .get(one)
        .and_then(Node::computed_style)
        .expect("styled");
    assert!(matches!(
        (*style.get_overflow_x(), *style.get_overflow_y()),
        (Overflow::Clip, Overflow::Visible)
    ));
    assert!(!entry(&frame, one).clips_children());
}

#[test]
fn an_inline_box_is_not_recorded_as_clipping() {
    let mut doc = recorded("page { display: flex; width: 800px; height: 600px; }");
    doc.add_ua_css("p { display: block; width: 200px; } span { display: inline; overflow: clip; }");
    let root = doc.root;
    let paragraph = doc.el(root, "p");
    let span = doc.el(paragraph, "span");
    let text = doc.dom.create_text_node("inline", ());
    doc.dom.append_child(span, text);
    let frame = doc.dom.commit();
    assert!(entry(&frame, span).is_inline());
    assert!(!entry(&frame, span).clips_children());
}

#[test]
fn an_escaping_absolute_box_keeps_its_flat_tree_parent() {
    let mut doc = recorded(
        "page { display: flex; position: relative; width: 800px; height: 600px; }
         .wrap { display: flex; margin-left: 30px; width: 100px; height: 100px; }
         .abs { position: absolute; left: 5px; top: 7px; width: 10px; height: 10px; }",
    );
    let root = doc.root;
    let wrap = doc.el(root, ".wrap");
    let abs = doc.el(wrap, ".abs");
    let frame = doc.dom.commit();
    assert_eq!(
        shape(&frame),
        [(root, None), (wrap, Some(root)), (abs, Some(wrap))]
    );
    assert_eq!(
        rect_at(&frame, abs, &committed),
        Some(Rect::new(Point2D::new(5.0, 7.0), Size2D::new(10.0, 10.0)))
    );
}

const SCROLLING: &str = "page { display: flex; width: 800px; height: 600px; }
     .scroller { display: flex; flex-direction: column; overflow: scroll;
                 margin-top: 40px; width: 200px; height: 200px; }
     .spacer { flex-shrink: 0; height: 60px; }
     .item { flex-shrink: 0; width: 50px; height: 30px; }
     .sticky { position: sticky; top: 0; flex-shrink: 0; height: 20px; }
     .fixed { position: fixed; left: 300px; top: 10px; width: 20px; height: 20px; }
     .long { flex-shrink: 0; height: 1000px; }";

#[test]
fn rectangles_follow_the_consumers_offsets_without_a_commit() {
    let mut doc = recorded(SCROLLING);
    let root = doc.root;
    let scroller = doc.el(root, ".scroller");
    doc.el(scroller, ".spacer");
    let item = doc.el(scroller, ".item");
    doc.el(scroller, ".long");
    doc.dom.layout();
    doc.dom.scroll_to(scroller, Vector2D::new(0.0, 50.0));
    let frame = doc.dom.commit();
    let at_commit = rect_at(&frame, item, &committed).expect("a box item");
    assert_eq!(Some(at_commit), doc.dom.bounding_client_rect(item));
    assert_eq!(at_commit.origin.y, 40.0 + 60.0 - 50.0);

    let later = |slot: &ScrollSlot| (slot.node == scroller).then_some(Vector2D::new(0.0, 80.0));
    let moved = rect_at(&frame, item, &later).expect("a box item");
    assert_eq!(moved.origin.y, at_commit.origin.y - 30.0);
    assert_eq!(
        doc.dom.bounding_client_rect(item),
        Some(at_commit),
        "the document has not adopted the consumer's offset"
    );
    let slot = entry(&frame, scroller)
        .scroll_slot()
        .expect("the scroller has a slot");
    assert_eq!(frame.scroll_slots()[slot as usize].node, scroller);
    assert_eq!(
        frame.scroll_slots()[slot as usize].offset,
        Vector2D::new(0.0, 50.0)
    );

    doc.dom.scroll_to(scroller, Vector2D::new(0.0, 80.0));
    assert_eq!(doc.dom.bounding_client_rect(item), Some(moved));
}

#[test]
fn a_sticky_box_follows_the_consumers_offset_and_a_fixed_box_stays() {
    let mut doc = recorded(SCROLLING);
    let root = doc.root;
    let scroller = doc.el(root, ".scroller");
    doc.el(scroller, ".spacer");
    let sticky = doc.el(scroller, ".sticky");
    let fixed = doc.el(scroller, ".fixed");
    doc.el(scroller, ".long");
    let frame = doc.dom.commit();
    let before = rect_at(&frame, sticky, &committed).expect("a box item");
    assert_eq!(before.origin.y, 100.0);
    let fixed_before = rect_at(&frame, fixed, &committed).expect("a box item");

    let later = |slot: &ScrollSlot| (slot.node == scroller).then_some(Vector2D::new(0.0, 120.0));
    let stuck = rect_at(&frame, sticky, &later).expect("a box item");
    assert_eq!(stuck.origin.y, 40.0, "pinned to the scrollport's top");
    doc.dom.scroll_to(scroller, Vector2D::new(0.0, 120.0));
    assert_eq!(doc.dom.bounding_client_rect(sticky), Some(stuck));
    assert_eq!(rect_at(&frame, fixed, &later), Some(fixed_before));
    assert_eq!(
        fixed_before,
        Rect::new(Point2D::new(300.0, 10.0), Size2D::new(20.0, 20.0))
    );
}

#[test]
fn a_box_names_the_slot_that_scrolls_it() {
    let mut doc = recorded(SCROLLING);
    let root = doc.root;
    let scroller = doc.el(root, ".scroller");
    let item = doc.el(scroller, ".item");
    let nested = doc.el(scroller, ".scroller");
    let deep = doc.el(nested, ".item");
    let fixed = doc.el(scroller, ".fixed");
    doc.el(scroller, ".long");
    let frame = doc.dom.commit();
    let tree = frame.box_tree().expect("recorded");
    let scrolled_by = |node: NodeId| frame.box_scrolled_by(index_of(tree, node));
    let outer = entry(&frame, scroller).scroll_slot();
    let inner = entry(&frame, nested).scroll_slot();
    assert!(outer.is_some() && inner.is_some() && outer != inner);
    assert_eq!(scrolled_by(root), None);
    assert_eq!(scrolled_by(scroller), None);
    assert_eq!(scrolled_by(item), outer);
    assert_eq!(scrolled_by(nested), outer);
    assert_eq!(scrolled_by(deep), inner);
    assert_eq!(scrolled_by(fixed), None);
    assert_eq!(frame.device_pixel_ratio(), doc.dom.device_pixel_ratio());
}

#[test]
fn a_transformed_box_answers_its_transformed_bounding_rectangle() {
    let mut doc = recorded(
        "page { display: flex; width: 800px; height: 600px; }
         .turned { margin: 100px; width: 100px; height: 50px; transform: rotate(90deg); }
         .grown { margin: 10px; width: 40px; height: 20px; transform: scale(2); }",
    );
    let root = doc.root;
    let turned = doc.el(root, ".turned");
    let grown = doc.el(root, ".grown");
    let frame = doc.dom.commit();
    assert_close(
        rect_at(&frame, turned, &committed).expect("a box item"),
        Rect::new(Point2D::new(125.0, 75.0), Size2D::new(50.0, 100.0)),
    );
    assert_close(
        rect_at(&frame, grown, &committed).expect("a box item"),
        Rect::new(Point2D::new(290.0, 0.0), Size2D::new(80.0, 40.0)),
    );
}

#[test]
fn the_record_is_absent_while_off_shared_by_a_paint_only_commit_and_dropped_by_the_next_build() {
    let mut doc = Doc::with_css("page { display: flex; width: 800px; height: 600px; }");
    let root = doc.root;
    doc.el(root, "view");
    let frame = doc.dom.commit();
    assert!(frame.box_tree().is_none());
    assert!(!doc.dom.box_tree_recorded());
    let storage = doc.dom.paint_storage_capacities();
    doc.dom.set_inline_style(root, "width: 700px");
    assert!(doc.dom.commit().box_tree().is_none());
    assert_eq!(doc.dom.paint_storage_capacities(), storage);

    doc.dom.set_box_tree_recorded(true);
    assert!(doc.dom.needs_render());
    let first = doc.dom.commit();
    let tree = Arc::clone(first.box_tree().expect("recorded"));
    doc.dom
        .set_inline_style(root, "width: 700px; background-color: teal");
    let repainted = doc.dom.commit();
    assert_ne!(repainted.commit_id(), first.commit_id());
    assert!(Arc::ptr_eq(repainted.box_tree().expect("recorded"), &tree));

    doc.dom.set_box_tree_recorded(false);
    assert!(!doc.dom.box_tree_recorded());
    assert!(!doc.dom.needs_render());
    let kept = doc.dom.commit();
    assert_eq!(kept.commit_id(), repainted.commit_id());
    assert!(Arc::ptr_eq(kept.box_tree().expect("kept"), &tree));

    doc.dom.set_inline_style(root, "width: 600px");
    assert!(doc.dom.commit().box_tree().is_none());
}

#[test]
fn the_record_leaves_the_paint_item_alone() {
    assert_eq!(std::mem::size_of::<PaintItem>(), 104);
    assert_eq!(std::mem::size_of::<RenderedBox>(), 24);
}

#[test]
fn a_contents_element_whose_content_replaces_it_is_a_text_box_of_its_paragraph() {
    let mut doc = recorded(
        "p { display: block; width: 200px; }
         carrier { display: contents; content: attr(text); }",
    );
    let root = doc.root;
    let paragraph = doc.el(root, "p");
    let head = doc.dom.create_text_node("head ", ());
    doc.dom.append_child(paragraph, head);
    let carrier = doc.el(paragraph, "carrier[text=carried]");
    let tail = doc.dom.create_text_node(" tail", ());
    doc.dom.append_child(paragraph, tail);
    let frame = doc.dom.commit();
    let tree = frame.box_tree().expect("recorded");
    let at = |node: NodeId| {
        tree.boxes()
            .iter()
            .position(|entry| entry.node() == node)
            .expect("recorded")
    };
    let (head, carrier, tail) = (at(head), at(carrier), at(tail));
    assert_eq!((carrier, tail), (head + 1, head + 2));
    let parent = tree.boxes()[head].parent();
    assert!(parent.is_some());
    for index in [carrier, tail] {
        assert!(tree.boxes()[index].is_text());
        assert_eq!(tree.boxes()[index].parent(), parent);
    }
    assert_eq!(generated_text(tree, carrier).as_deref(), Some("carried"));
    assert_eq!(generated_text(tree, head), None);
}

const REPLACED: &str = "p { display: block; width: 200px; }
     span, b, em { display: inline; }
     i { display: inline-block; width: 10px; height: 10px; }
     .abs { position: absolute; display: block; width: 10px; height: 10px; }
     .replaced { display: contents; content: '新'; }
     .contents { display: contents; }
     .hidden { visibility: hidden; }
     .shown { visibility: visible; }";

fn replaced_doc() -> Doc {
    let mut doc = recorded("page { display: flex; width: 800px; height: 600px; }");
    doc.add_ua_css(REPLACED);
    doc
}

fn text(doc: &mut Doc, parent: NodeId, data: &str) -> NodeId {
    let node = doc.dom.create_text_node(data, ());
    doc.dom.append_child(parent, node);
    node
}

#[test]
fn an_inline_descendant_replaced_by_its_contents_ancestors_content_is_absent() {
    let mut doc = replaced_doc();
    let root = doc.root;
    let paragraph = doc.el(root, "p");
    let replaced = doc.el(paragraph, "span.replaced");
    let old = doc.el(replaced, "em");
    text(&mut doc, old, "旧");
    let frame = doc.dom.commit();
    assert_eq!(
        shape(&frame),
        [
            (root, None),
            (paragraph, Some(root)),
            (replaced, Some(paragraph)),
        ]
    );
    let tree = frame.box_tree().expect("recorded");
    assert!(entry(&frame, replaced).is_text());
    assert_eq!(generated_text(tree, 2).as_deref(), Some("新"));
}

#[test]
fn a_replaced_contents_element_inside_an_inline_box_hides_its_descendants() {
    let mut doc = replaced_doc();
    let root = doc.root;
    let paragraph = doc.el(root, "p");
    let outer = doc.el(paragraph, "b");
    let replaced = doc.el(outer, "span.replaced");
    let old = doc.el(replaced, "em");
    text(&mut doc, old, "旧");
    let frame = doc.dom.commit();
    assert_eq!(
        shape(&frame),
        [
            (root, None),
            (paragraph, Some(root)),
            (outer, Some(paragraph)),
            (replaced, Some(outer)),
        ]
    );
    assert!(entry(&frame, outer).is_inline());
    assert!(entry(&frame, replaced).is_text());
}

#[test]
fn boxes_under_a_replaced_contents_element_are_absent() {
    let mut doc = replaced_doc();
    let root = doc.root;
    let paragraph = doc.el(root, "p");
    let replaced = doc.el(paragraph, "span.replaced");
    doc.el(replaced, "i");
    doc.el(replaced, "view.abs");
    let frame = doc.dom.commit();
    assert_eq!(
        shape(&frame),
        [
            (root, None),
            (paragraph, Some(root)),
            (replaced, Some(paragraph)),
        ]
    );
}

#[test]
fn an_inline_descendant_of_a_contents_element_without_content_is_recorded() {
    let mut doc = replaced_doc();
    let root = doc.root;
    let paragraph = doc.el(root, "p");
    let contents = doc.el(paragraph, "span.contents");
    let kept = doc.el(contents, "em");
    let inner = text(&mut doc, kept, "旧");
    let frame = doc.dom.commit();
    assert_eq!(
        shape(&frame),
        [
            (root, None),
            (paragraph, Some(root)),
            (kept, Some(paragraph)),
            (inner, Some(kept)),
        ]
    );
    assert!(entry(&frame, kept).is_inline());
    assert!(entry(&frame, inner).is_text());
}

#[test]
fn text_in_a_hidden_inline_box_is_invisible_and_its_siblings_are_not() {
    let mut doc = replaced_doc();
    let root = doc.root;
    let paragraph = doc.el(root, "p");
    let sibling = text(&mut doc, paragraph, "seen ");
    let span = doc.el(paragraph, "span.hidden");
    let inside = text(&mut doc, span, "unseen");
    let frame = doc.dom.commit();
    assert!(entry(&frame, span).is_invisible());
    assert!(entry(&frame, inside).is_invisible());
    assert!(!entry(&frame, sibling).is_invisible());
    assert!(!entry(&frame, paragraph).is_invisible());
}

#[test]
fn text_under_a_hidden_contents_element_is_invisible() {
    let mut doc = replaced_doc();
    let root = doc.root;
    let paragraph = doc.el(root, "p");
    let sibling = text(&mut doc, paragraph, "seen ");
    let wrapper = doc.el(paragraph, "span.contents.hidden");
    let inside = text(&mut doc, wrapper, "unseen");
    let frame = doc.dom.commit();
    assert_eq!(
        entry(&frame, inside).parent(),
        entry(&frame, sibling).parent()
    );
    assert!(entry(&frame, inside).is_invisible());
    assert!(!entry(&frame, sibling).is_invisible());
}

#[test]
fn a_hidden_contents_element_carrying_content_is_an_invisible_text_box() {
    let mut doc = replaced_doc();
    let root = doc.root;
    let paragraph = doc.el(root, "p");
    let sibling = text(&mut doc, paragraph, "seen ");
    let replaced = doc.el(paragraph, "span.replaced.hidden");
    let frame = doc.dom.commit();
    assert!(entry(&frame, replaced).is_text());
    assert!(entry(&frame, replaced).is_invisible());
    assert!(!entry(&frame, sibling).is_invisible());
}

#[test]
fn text_in_a_visible_box_inside_a_hidden_box_is_visible() {
    let mut doc = replaced_doc();
    let root = doc.root;
    let paragraph = doc.el(root, "p");
    let hidden = doc.el(paragraph, "span.hidden");
    let hidden_text = text(&mut doc, hidden, "unseen ");
    let shown = doc.el(hidden, "em.shown");
    let shown_text = text(&mut doc, shown, "seen");
    let frame = doc.dom.commit();
    assert!(entry(&frame, hidden_text).is_invisible());
    assert!(!entry(&frame, shown).is_invisible());
    assert!(!entry(&frame, shown_text).is_invisible());
}
