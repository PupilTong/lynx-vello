//! Tests for native element presentation: a host that records each call, fed
//! by a painter over committed frames of a document with the record on.

#![allow(clippy::float_cmp, reason = "the expectations are exact CSS px")]

use std::cell::RefCell;
use std::future::Future;
use std::pin::pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use euclid::default::{Point2D, Vector2D};

use super::{ElementKind, Frame, NativeElementHost, Style};
use crate::painter::{DrawTarget, GesturePolicy, Painter};
use crate::render::image::NoImages;
use crate::test_common::Doc;
use crate::tree::document::NodeId;

#[derive(Debug, Clone, PartialEq)]
enum Call {
    Create(NodeId, ElementKind),
    Insert(Option<NodeId>, NodeId, Option<NodeId>),
    Remove(NodeId),
    Frame(NodeId, Frame),
    Style(NodeId, String),
    Text(NodeId, String),
    Image(NodeId, Option<String>),
    Scroll(NodeId, Vector2D<f32>),
    Clear,
    Flush,
}

struct Recorder(Rc<RefCell<Vec<Call>>>);

impl NativeElementHost for Recorder {
    fn create(&mut self, element: NodeId, kind: ElementKind) {
        self.0.borrow_mut().push(Call::Create(element, kind));
    }

    fn insert(&mut self, parent: Option<NodeId>, element: NodeId, after: Option<NodeId>) {
        self.0
            .borrow_mut()
            .push(Call::Insert(parent, element, after));
    }

    fn remove(&mut self, element: NodeId) {
        self.0.borrow_mut().push(Call::Remove(element));
    }

    fn set_frame(&mut self, element: NodeId, frame: Frame) {
        self.0.borrow_mut().push(Call::Frame(element, frame));
    }

    fn set_style(&mut self, element: NodeId, style: Style<'_>) {
        let mut css = String::new();
        style.write_css(&mut css);
        self.0.borrow_mut().push(Call::Style(element, css));
    }

    fn set_text(&mut self, element: NodeId, text: &str) {
        self.0
            .borrow_mut()
            .push(Call::Text(element, text.to_owned()));
    }

    fn set_image(&mut self, element: NodeId, source: Option<&str>) {
        self.0
            .borrow_mut()
            .push(Call::Image(element, source.map(str::to_owned)));
    }

    fn set_scroll_offset(&mut self, element: NodeId, offset: Vector2D<f32>) {
        self.0.borrow_mut().push(Call::Scroll(element, offset));
    }

    fn clear(&mut self) {
        self.0.borrow_mut().push(Call::Clear);
    }

    fn flush(&mut self) {
        self.0.borrow_mut().push(Call::Flush);
    }
}

struct Harness {
    doc: Doc,
    painter: Painter,
    calls: Rc<RefCell<Vec<Call>>>,
}

const POLICY: GesturePolicy = GesturePolicy {
    tap_slop: 10.0,
    long_press_move_slop: 10.0,
    drag_slop: 10.0,
    long_press_seconds: 0.5,
    tap_event: "tap",
    long_press_event: "longpress",
};

fn ready<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    match future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("a native element painter is built without waiting"),
    }
}

impl Harness {
    fn new(css: &str) -> Self {
        let mut doc = Doc::with_css(css);
        doc.dom.set_native_elements_recorded(true);
        let calls = Rc::new(RefCell::new(Vec::new()));
        let painter = ready(Painter::new(
            DrawTarget::native_elements(Recorder(Rc::clone(&calls))),
            800.0,
            600.0,
            1.0,
            POLICY,
        ))
        .expect("a native element painter needs no device");
        assert!(painter.presents_native_elements());
        Self {
            doc,
            painter,
            calls,
        }
    }

    fn present(&mut self) -> Vec<Call> {
        let frame = self.doc.dom.commit();
        assert!(self.painter.adopt(Some(frame), None::<&NoImages>));
        let sent = self.painter.present_native();
        let calls = self.take();
        assert_eq!(sent, !calls.is_empty(), "{calls:?}");
        calls
    }

    fn take(&self) -> Vec<Call> {
        std::mem::take(&mut *self.calls.borrow_mut())
    }
}

fn structure(calls: &[Call]) -> Vec<Call> {
    calls
        .iter()
        .filter(|call| {
            matches!(
                call,
                Call::Create(..) | Call::Insert(..) | Call::Remove(..) | Call::Flush
            )
        })
        .cloned()
        .collect()
}

fn for_node(calls: &[Call], node: NodeId) -> Vec<Call> {
    calls
        .iter()
        .filter(|call| match call {
            Call::Create(id, _)
            | Call::Insert(_, id, _)
            | Call::Remove(id)
            | Call::Frame(id, _)
            | Call::Style(id, _)
            | Call::Text(id, _)
            | Call::Image(id, _)
            | Call::Scroll(id, _) => *id == node,
            Call::Clear | Call::Flush => false,
        })
        .cloned()
        .collect()
}

fn frame_of(calls: &[Call], node: NodeId) -> Frame {
    calls
        .iter()
        .find_map(|call| match call {
            Call::Frame(id, frame) if *id == node => Some(*frame),
            _ => None,
        })
        .expect("the node was sent a frame")
}

const ROW: &str = "page { display: flex; width: 800px; height: 600px; }
     view { display: flex; width: 100px; height: 50px; }
     .bordered { border: 3px solid black; width: 200px; height: 100px; }";

#[test]
fn the_first_frame_creates_and_inserts_in_pre_order() {
    let mut harness = Harness::new(ROW);
    let root = harness.doc.root;
    let a = harness.doc.el(root, "view.bordered");
    let a1 = harness.doc.el(a, "view");
    let b = harness.doc.el(root, "view");
    let calls = harness.present();
    assert_eq!(
        structure(&calls),
        [
            Call::Create(root, ElementKind::Box),
            Call::Insert(None, root, None),
            Call::Create(a, ElementKind::Box),
            Call::Insert(Some(root), a, None),
            Call::Create(a1, ElementKind::Box),
            Call::Insert(Some(a), a1, None),
            Call::Create(b, ElementKind::Box),
            Call::Insert(Some(root), b, Some(a)),
            Call::Flush,
        ]
    );
    let of_a1 = for_node(&calls, a1);
    assert!(matches!(of_a1[0], Call::Create(..)));
    assert!(matches!(of_a1[1], Call::Style(..)));
    assert!(matches!(of_a1.last(), Some(Call::Insert(..))));
    assert_eq!(frame_of(&calls, b).rect.origin, Point2D::new(206.0, 0.0));
    let nested = frame_of(&calls, a1);
    assert_eq!(nested.rect.origin, Point2D::new(3.0, 3.0));
    assert_eq!(nested.parent_border, Vector2D::new(3.0, 3.0));
    assert!(
        calls
            .iter()
            .all(|call| !matches!(call, Call::Scroll(..) | Call::Text(..) | Call::Image(..)))
    );
}

#[test]
fn nothing_changed_sends_nothing_and_does_not_flush() {
    let mut harness = Harness::new(ROW);
    let root = harness.doc.root;
    harness.doc.el(root, "view");
    assert_ne!(harness.present(), Vec::<Call>::new());
    assert_eq!(harness.present(), []);
    assert!(!harness.painter.present_native());
    assert_eq!(harness.take(), []);
}

#[test]
fn a_moved_box_is_sent_only_its_frame() {
    let mut harness = Harness::new(ROW);
    let root = harness.doc.root;
    let a = harness.doc.el(root, "view");
    let b = harness.doc.el(root, "view");
    harness.present();
    harness.doc.dom.set_inline_style(a, "width: 150px");
    let calls = harness.present();
    let of_b = for_node(&calls, b);
    assert_eq!(of_b.len(), 1, "{of_b:?}");
    assert_eq!(frame_of(&of_b, b).rect.origin, Point2D::new(150.0, 0.0));
    assert_eq!(calls.last(), Some(&Call::Flush));
}

#[test]
fn a_restyle_sends_the_new_style() {
    let mut harness = Harness::new(ROW);
    let root = harness.doc.root;
    let a = harness.doc.el(root, "view");
    harness.present();
    harness
        .doc
        .dom
        .set_inline_style(a, "background-color: rgb(255, 0, 0)");
    let calls = harness.present();
    let Some(Call::Style(id, css)) = calls.first() else {
        panic!("a restyle sends a style first: {calls:?}");
    };
    assert_eq!(*id, a);
    assert!(css.contains("background-color: rgb(255, 0, 0);"), "{css}");
    assert!(css.contains("opacity: 1;"), "{css}");
    let names: Vec<&str> = css
        .split(';')
        .filter_map(|declaration| declaration.split(':').next())
        .collect();
    assert!(!names.contains(&"width"), "{css}");
    assert!(!names.contains(&"display"), "{css}");
    assert_eq!(calls.last(), Some(&Call::Flush));
}

#[test]
fn a_text_node_is_sent_its_data_and_its_change() {
    let mut harness = Harness::new(
        "page { display: block; width: 800px; height: 600px; }
         view { display: block; width: 100px; height: 50px; }",
    );
    let root = harness.doc.root;
    let a = harness.doc.el(root, "view");
    let text = harness.doc.dom.create_text_node("hello", ());
    harness.doc.dom.append_child(a, text);
    let calls = harness.present();
    let of_text = for_node(&calls, text);
    assert_eq!(
        of_text[..2],
        [
            Call::Create(text, ElementKind::Text),
            Call::Text(text, "hello".to_owned()),
        ]
    );
    let [Call::Insert(Some(parent), _, None)] = of_text[2..] else {
        panic!("a text element is inserted under a box: {calls:?}");
    };
    assert!(
        parent == a || calls.contains(&Call::Insert(Some(a), parent, None)),
        "{calls:?}"
    );
    harness.doc.dom.set_text_node_data(text, "world");
    let calls = harness.present();
    assert_eq!(
        for_node(&calls, text),
        [Call::Text(text, "world".to_owned())]
    );
}

#[test]
fn generated_content_is_sent_as_the_text_of_its_box() {
    let mut harness = Harness::new(
        "page { display: flex; width: 800px; height: 600px; }
         text { content: 'one' 'two'; }",
    );
    harness.doc.define_lynx_text("text");
    let root = harness.doc.root;
    let a = harness.doc.el(root, "text");
    let calls = harness.present();
    assert!(
        for_node(&calls, a).contains(&Call::Text(a, "onetwo".to_owned())),
        "{calls:?}"
    );
}

#[test]
fn removed_elements_go_descendants_first() {
    let mut harness = Harness::new(ROW);
    let root = harness.doc.root;
    let a = harness.doc.el(root, "view");
    let a1 = harness.doc.el(a, "view");
    let a2 = harness.doc.el(a1, "view");
    let b = harness.doc.el(root, "view");
    harness.present();
    harness.doc.dom.remove_element(a);
    let calls = harness.present();
    assert_eq!(
        structure(&calls),
        [
            Call::Remove(a2),
            Call::Remove(a1),
            Call::Remove(a),
            Call::Insert(Some(root), b, None),
            Call::Flush,
        ]
    );
}

#[test]
fn a_reorder_moves_elements_by_insert() {
    let mut harness = Harness::new(ROW);
    let root = harness.doc.root;
    let a = harness.doc.el(root, "view");
    harness.doc.el(root, "view");
    let c = harness.doc.el(root, "view");
    harness.present();
    harness.doc.dom.insert_before(root, c, Some(a));
    let calls = harness.present();
    assert_eq!(
        structure(&calls),
        [
            Call::Insert(Some(root), c, None),
            Call::Insert(Some(root), a, Some(c)),
            Call::Flush,
        ]
    );
}

#[test]
fn a_scroll_container_is_sent_its_offset_when_it_moves() {
    let mut harness = Harness::new(
        "page { display: flex; width: 800px; height: 600px; }
         .scroller { display: flex; flex-direction: column; overflow: scroll;
                     width: 100px; height: 100px; }
         .tall { display: flex; flex-shrink: 0; width: 100px; height: 400px; }",
    );
    let root = harness.doc.root;
    let scroller = harness.doc.el(root, "view.scroller");
    harness.doc.el(scroller, "view.tall");
    let calls = harness.present();
    assert!(
        calls.iter().all(|call| !matches!(call, Call::Scroll(..))),
        "a zero offset is not sent to a new element: {calls:?}"
    );
    harness
        .doc
        .dom
        .scroll_to(scroller, Vector2D::new(0.0, 30.0));
    harness.doc.dom.set_inline_style(root, "opacity: 0.5");
    let calls = harness.present();
    assert!(
        calls.contains(&Call::Scroll(scroller, Vector2D::new(0.0, 30.0))),
        "{calls:?}"
    );
    assert_eq!(calls.last(), Some(&Call::Flush));
}

#[test]
fn forgetting_the_target_clears_the_host_and_the_next_present_rebuilds() {
    let mut harness = Harness::new(ROW);
    let root = harness.doc.root;
    let a = harness.doc.el(root, "view");
    harness.present();
    harness.painter.forget_target();
    assert_eq!(harness.take(), [Call::Clear, Call::Flush]);
    assert!(harness.painter.present_native());
    assert_eq!(
        structure(&harness.take()),
        [
            Call::Create(root, ElementKind::Box),
            Call::Insert(None, root, None),
            Call::Create(a, ElementKind::Box),
            Call::Insert(Some(root), a, None),
            Call::Flush,
        ]
    );
}

#[test]
fn a_native_element_painter_draws_no_pixels() {
    let mut harness = Harness::new(ROW);
    harness.present();
    assert!(harness.painter.draw_offscreen(0.0, true).is_err());
    assert!(harness.painter.capture(0.0).is_err());
}

#[test]
fn a_native_painter_with_a_pending_redraw_owes_a_frame() {
    let mut harness = Harness::new(ROW);
    let root = harness.doc.root;
    harness.doc.el(root, "view");
    let frame = harness.doc.dom.commit();
    assert!(harness.painter.adopt(Some(frame), None::<&NoImages>));
    assert!(harness.painter.owes_frame(|| false));
}

#[test]
fn a_subtree_moved_to_another_parent_is_inserted_there() {
    let mut harness = Harness::new(ROW);
    let root = harness.doc.root;
    let a = harness.doc.el(root, "view");
    let b = harness.doc.el(root, "view");
    let moved = harness.doc.el(a, "view");
    let inner = harness.doc.el(moved, "view");
    harness.present();
    harness.doc.dom.append_child(b, moved);
    let calls = harness.present();
    assert_eq!(
        structure(&calls),
        [Call::Insert(Some(b), moved, None), Call::Flush]
    );
    assert!(
        for_node(&calls, inner)
            .iter()
            .all(|call| matches!(call, Call::Frame(..) | Call::Style(..))),
        "{calls:?}"
    );
}

#[test]
fn removals_around_a_moved_element_go_descendants_first() {
    let mut harness = Harness::new(ROW);
    let root = harness.doc.root;
    let outer = harness.doc.el(root, "view");
    let middle = harness.doc.el(outer, "view");
    let inner = harness.doc.el(middle, "view");
    let moved = harness.doc.el(inner, "view");
    let leaf = harness.doc.el(moved, "view");
    harness.present();
    harness.doc.dom.append_child(root, moved);
    harness.doc.dom.remove_element(leaf);
    harness.doc.dom.remove_element(outer);
    let calls = harness.present();
    let structure = structure(&calls);
    let at = |node| {
        structure
            .iter()
            .position(|call| *call == Call::Remove(node))
            .expect("the element is removed")
    };
    assert!(
        at(leaf) < at(inner) && at(inner) < at(middle) && at(middle) < at(outer),
        "{structure:?}"
    );
    assert!(
        structure.contains(&Call::Insert(Some(root), moved, None)),
        "{structure:?}"
    );
    assert!(!structure.contains(&Call::Remove(moved)), "{structure:?}");
}
