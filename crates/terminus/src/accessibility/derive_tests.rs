//! The derivation over a mirror and a committed frame, checked as the
//! platform adapters see it: each update is fed to an
//! `accesskit_consumer::Tree`, and after every step a fresh derivation from a
//! fresh snapshot and the same frame must give the same consumer tree.

#![allow(clippy::float_cmp, reason = "the expectations are exact CSS px")]

use std::fmt::Write as _;
use std::sync::Arc;

use accesskit::{Action, Role, TreeUpdate};
use accesskit_consumer::{FilterResult, NodeRef, Tree, TreeChangeHandler, common_filter};
use euclid::default::Vector2D;
use rustc_hash::FxHashMap;
use seldon::text::FontBlob;

use super::AccessibilityTree;
use crate::event::{ListenerKey, ListenerKinds};
use crate::observe::Mirror;
use crate::style::engine::StylesheetOrigin;
use crate::tree::document::{Document, NodeId};
use crate::visual::{BoxTree, CommittedFrame, ScrollSlot};

const SHEET: &str = "* { display: block; font-family: Ahem; font-size: 10px; line-height: 10px; } \
                     span { display: inline; } \
                     .none { display: none; } \
                     .contents { display: contents; } \
                     .hidden { visibility: hidden; } \
                     .visible { visibility: visible; } \
                     .scroll { display: flex; flex-direction: column; overflow: scroll; width: 100px; height: 50px; } \
                     .tall { width: 40px; height: 40px; flex-shrink: 0; } \
                     .skip { content-visibility: hidden; } \
                     .pad { padding: 7px 3px; margin-top: 5px; } \
                     .flex { display: flex; } \
                     .list { display: flex; flex-direction: column; overflow: scroll; width: 100px; height: 100px; } \
                     .row { flex-shrink: 0; width: 100px; height: 20px; } \
                     .inner { display: flex; flex-direction: column; overflow: scroll; flex-shrink: 0; width: 80px; height: 20px; } \
                     .cell { flex-shrink: 0; width: 80px; height: 5px; } \
                     .fill { width: 100px; height: 20px; } \
                     .clip { overflow: clip; } \
                     .hidden-overflow { overflow: hidden; } \
                     .fixed { position: fixed; left: 300px; top: 10px; width: 20px; height: 20px; }";

const ACTIVATE: &str = "activate";
const ACTIVATION: &[&str] = &[ACTIVATE];
const LISTENER: ListenerKey = ListenerKey(1);

struct Ignore;

impl TreeChangeHandler for Ignore {
    fn node_added(&mut self, _: &NodeRef) {}
    fn node_updated(&mut self, _: &NodeRef, _: &NodeRef) {}
    fn focus_moved(&mut self, _: Option<&NodeRef>, _: Option<&NodeRef>) {}
    fn node_removed(&mut self, _: &NodeRef) {}
}

fn ids(update: &TreeUpdate) -> Vec<NodeId> {
    let mut ids: Vec<_> = update
        .nodes
        .iter()
        .map(|(id, _)| NodeId::from_bits(id.0).expect("a node id"))
        .collect();
    ids.sort_unstable_by_key(|id| id.to_bits());
    ids
}

fn sorted(mut ids: Vec<NodeId>) -> Vec<NodeId> {
    ids.sort_unstable_by_key(|id| id.to_bits());
    ids
}

fn contents(tree: &Tree) -> (Vec<(accesskit::NodeId, accesskit::Node)>, accesskit::NodeId) {
    let state = tree.state();
    let mut out = Vec::new();
    let mut pending = vec![state.root()];
    while let Some(node) = pending.pop() {
        out.push((node.locate().0, node.data().clone()));
        pending.extend(node.children());
    }
    out.sort_unstable_by_key(|(id, _)| id.0);
    let focus = state
        .focus()
        .map_or(state.root().locate().0, |node| node.locate().0);
    (out, focus)
}

struct Harness {
    doc: Document<()>,
    root: NodeId,
    mirror: Mirror,
    derived: AccessibilityTree,
    tree: Option<Tree>,
    frame: Option<Arc<CommittedFrame>>,
    offsets: FxHashMap<NodeId, Vector2D<f32>>,
}

impl Harness {
    fn new() -> Self {
        let mut doc = Document::new(crate::tree::document::tests::device(), "page", ());
        doc.register_fonts(FontBlob::from_static(include_bytes!(
            "../../../seldon/tests/fixtures/Ahem.ttf"
        )));
        doc.add_stylesheet(SHEET, StylesheetOrigin::UserAgent);
        doc.observe(AccessibilityTree::interest(ACTIVATION));
        doc.set_box_tree_recorded(true);
        let root = doc.document_element().id();
        let mut mirror = Mirror::new();
        mirror
            .apply(
                doc.take_operations()
                    .expect("an observed document owes its snapshot"),
            )
            .expect("a snapshot is always accepted");
        let mut derived = AccessibilityTree::new(ACTIVATION);
        derived.mark(mirror.touched());
        Self {
            doc,
            root,
            mirror,
            derived,
            tree: None,
            frame: None,
            offsets: FxHashMap::default(),
        }
    }

    fn element(&mut self, parent: NodeId, tag: &str, attributes: &[(&str, &str)]) -> NodeId {
        let element = self.doc.create_element(tag, ());
        for (name, value) in attributes {
            self.doc.set_attribute(element, name, value);
        }
        self.doc.append_child(parent, element);
        element
    }

    fn with_role(&mut self, parent: NodeId, role: &str, attributes: &[(&str, &str)]) -> NodeId {
        let element = self.element(parent, "div", &[("role", role)]);
        for (name, value) in attributes {
            self.doc.set_attribute(element, name, value);
        }
        element
    }

    fn button(&mut self, parent: NodeId, attributes: &[(&str, &str)]) -> NodeId {
        let button = self.with_role(parent, "button", attributes);
        self.listen(button, ACTIVATE);
        button
    }

    fn image(&mut self, parent: NodeId, attributes: &[(&str, &str)]) -> NodeId {
        self.with_role(parent, "img", attributes)
    }

    fn listen(&mut self, node: NodeId, name: &str) {
        self.doc
            .add_listener(node, name, ListenerKinds::PATH_BUBBLE, LISTENER);
    }

    fn text(&mut self, parent: NodeId, text: &str) -> NodeId {
        let node = self.doc.create_text_node(text, ());
        self.doc.append_child(parent, node);
        node
    }

    fn commit(&mut self) -> Arc<CommittedFrame> {
        let frame = self.doc.commit();
        if let Some(batch) = self.doc.take_operations() {
            self.mirror
                .apply(batch)
                .expect("the next batch continues the mirror");
            self.derived.mark(self.mirror.touched());
        }
        self.frame = Some(Arc::clone(&frame));
        frame
    }

    fn update(&mut self) -> Option<TreeUpdate> {
        let frame = self.commit();
        self.derive(&frame)
    }

    fn derive(&mut self, frame: &CommittedFrame) -> Option<TreeUpdate> {
        let offsets = &self.offsets;
        let offset_of = |slot: &ScrollSlot| offsets.get(&slot.node).copied();
        let update = self.derived.update(&self.mirror, frame, &offset_of);
        if let Some(update) = &update {
            match &mut self.tree {
                Some(tree) => tree.update_and_process_changes(update.clone(), &mut Ignore),
                None => self.tree = Some(Tree::new(update.clone(), true)),
            }
        }
        self.check_fresh(frame);
        update
    }

    fn scroll_consumer(&mut self, node: NodeId, offset: Vector2D<f32>) -> Option<TreeUpdate> {
        self.offsets.insert(node, offset);
        let frame = Arc::clone(self.frame.as_ref().expect("a committed frame"));
        self.derive(&frame)
    }

    fn check_fresh(&mut self, frame: &CommittedFrame) {
        let mirror = self.doc.fresh_mirror();
        assert!(mirror == self.mirror, "the mirror follows the document");
        let mut fresh = AccessibilityTree::new(ACTIVATION);
        fresh.mark(mirror.touched());
        let offsets = &self.offsets;
        let offset_of = |slot: &ScrollSlot| offsets.get(&slot.node).copied();
        let update = fresh
            .update(&mirror, frame, &offset_of)
            .expect("a fresh derivation answers the full tree");
        assert!(update.tree.is_some());
        let fresh = Tree::new(update, true);
        let incremental = self.tree.as_ref().expect("an incremental tree");
        assert!(
            contents(incremental) == contents(&fresh),
            "the incremental tree equals the fresh one"
        );
    }

    fn changed(&mut self) -> Vec<NodeId> {
        ids(&self.update().expect("an update"))
    }

    fn box_tree(&self) -> Arc<BoxTree> {
        Arc::clone(
            self.frame
                .as_ref()
                .and_then(|frame| frame.box_tree())
                .expect("recorded"),
        )
    }

    fn consumer(&self) -> &Tree {
        self.tree.as_ref().expect("a tree")
    }

    fn node(&self, id: NodeId) -> Option<NodeRef<'_>> {
        self.consumer()
            .state()
            .node_by_tree_local_id(accesskit::NodeId(id.to_bits()), accesskit::TreeId::ROOT)
    }

    fn dump(&self) -> String {
        let mut out = String::new();
        line(&self.consumer().state().root(), 0, &mut out);
        out
    }

    fn check_rects(&self) {
        let frame = self.frame.as_ref().expect("a frame");
        let boxes = frame.box_tree().expect("recorded");
        let offsets = &self.offsets;
        let offset_of = |slot: &ScrollSlot| offsets.get(&slot.node).copied();
        let rects = frame.box_rects(&offset_of, None);
        let scale = f64::from(frame.device_pixel_ratio());
        let index: FxHashMap<_, _> = boxes
            .boxes()
            .iter()
            .enumerate()
            .map(|(at, entry)| (entry.node(), at))
            .collect();
        let mut pending = vec![self.consumer().state().root()];
        let mut checked = 0;
        while let Some(node) = pending.pop() {
            pending.extend(node.children());
            let id = NodeId::from_bits(node.locate().0.0).expect("a node id");
            let expected = rects.rect(index[&id]);
            let actual = node.bounding_box();
            assert_eq!(expected.is_some(), actual.is_some(), "{id:?}");
            if let (Some(expected), Some(actual)) = (expected, actual) {
                let close = |a: f64, b: f32| (a - f64::from(b) * scale).abs() < 1e-3;
                assert!(
                    close(actual.x0, expected.min_x())
                        && close(actual.y0, expected.min_y())
                        && close(actual.x1, expected.max_x())
                        && close(actual.y1, expected.max_y()),
                    "{id:?}: {actual:?} vs {expected:?} at scale {scale}"
                );
                checked += 1;
            }
        }
        assert!(checked > 1);
    }
}

fn line(node: &NodeRef, depth: usize, out: &mut String) {
    let data = node.data();
    out.push_str(&"+".repeat(depth));
    let _ = write!(out, "{:?}", data.role());
    if let Some(label) = data.label() {
        let _ = write!(out, " label={label:?}");
    }
    if let Some(value) = data.value() {
        let _ = write!(out, " value={value:?}");
    }
    if node.supports_action(Action::Click, &|_| FilterResult::Include) {
        out.push_str(" click");
    }
    if node.supports_action(Action::Focus, &|_| FilterResult::Include) {
        out.push_str(" focusable");
    }
    if data.supports_action(Action::ScrollIntoView) {
        out.push_str(" scrolls-into-view");
    }
    if let Some(description) = data.role_description() {
        let _ = write!(out, " role-description={description:?}");
    }
    if data.is_disabled() {
        out.push_str(" disabled");
    }
    if let Some(selected) = data.is_selected() {
        let _ = write!(out, " selected={selected}");
    }
    if data.is_modal() {
        out.push_str(" modal");
    }
    if node.is_focused() {
        out.push_str(" focused");
    }
    out.push('\n');
    for child in node.filtered_children(common_filter) {
        line(&child, depth + 1, out);
    }
}

fn dedent(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .fold(String::new(), |mut out, line| {
            out.push_str(line);
            out.push('\n');
            out
        })
}

#[test]
fn a_frame_without_a_box_tree_answers_nothing() {
    let mut harness = Harness::new();
    harness.doc.set_box_tree_recorded(false);
    let frame = harness.doc.commit();
    assert!(frame.box_tree().is_none());
    let mut derived = AccessibilityTree::new(ACTIVATION);
    assert!(derived.update(&harness.mirror, &frame, &|_| None).is_none());
}

#[test]
fn the_first_update_is_the_full_tree() {
    let mut harness = Harness::new();
    let root = harness.root;
    let section = harness.element(root, "div", &[]);
    let button = harness.button(section, &[("aria-label", "Go")]);
    let note = harness.element(root, "div", &[]);
    harness.text(note, "Hello");
    let update = harness.update().expect("a first update");
    assert_eq!(
        update.tree.map(|info| info.root),
        Some(accesskit::NodeId(root.to_bits()))
    );
    assert_eq!(update.nodes.len(), 4);
    assert_eq!(update.focus, accesskit::NodeId(root.to_bits()));
    assert_eq!(
        harness.dump(),
        dedent(
            r#"
            Document focused
            +Button label="Go" click
            +Label value="Hello"
            "#
        )
    );
    assert!(update.nodes.iter().any(|(id, _)| id.0 == button.to_bits()));
    harness.check_rects();
    assert!(harness.update().is_none());
}

#[test]
fn nothing_changed_answers_none() {
    let mut harness = Harness::new();
    let root = harness.root;
    harness.button(root, &[]);
    assert!(harness.update().is_some());
    assert!(harness.update().is_none());
    assert!(harness.update().is_none());
}

#[test]
fn changes_emit_only_the_affected_nodes() {
    let mut harness = Harness::new();
    let root = harness.root;
    let button = harness.button(root, &[("aria-label", "A")]);
    let note = harness.element(root, "div", &[]);
    let text = harness.text(note, "One");
    let list = harness.element(root, "div", &[]);
    harness.update();
    let boxes = harness.box_tree();

    harness.doc.set_attribute(button, "aria-label", "B");
    assert_eq!(harness.changed(), vec![button]);
    assert!(
        Arc::ptr_eq(&harness.box_tree(), &boxes),
        "an attribute the style does not read keeps the box tree"
    );

    harness.doc.set_text_node_data(text, "Two");
    assert_eq!(harness.changed(), vec![note]);

    let item = harness.image(list, &[("aria-label", "Cat")]);
    assert_eq!(harness.changed(), sorted(vec![list, item]));
    assert_eq!(
        harness.dump(),
        dedent(
            r#"
            Document focused
            +Button label="B" click
            +Label value="Two"
            +Image label="Cat"
            "#
        )
    );
}

#[test]
fn a_removed_element_leaves_through_its_parent() {
    let mut harness = Harness::new();
    let root = harness.root;
    let list = harness.element(root, "div", &[]);
    let item = harness.button(list, &[("aria-label", "Gone")]);
    let inner = harness.image(item, &[]);
    harness.update();

    harness.doc.remove_element(item);
    let update = harness.update().expect("an update");
    let ids: Vec<_> = update.nodes.iter().map(|(id, _)| id.0).collect();
    assert_eq!(ids, vec![list.to_bits()]);
    assert!(!ids.contains(&inner.to_bits()));
    assert_eq!(harness.dump(), "Document focused\n");
    assert!(harness.update().is_none());
}

#[test]
fn display_none_subtrees_have_no_nodes() {
    let mut harness = Harness::new();
    let root = harness.root;
    let gone = harness.element(root, "div", &[("class", "none")]);
    let inner = harness.button(gone, &[]);
    harness.button(root, &[("aria-label", "Kept")]);
    let update = harness.update().expect("an update");
    let ids: Vec<_> = update.nodes.iter().map(|(id, _)| id.0).collect();
    assert!(!ids.contains(&gone.to_bits()) && !ids.contains(&inner.to_bits()));
    assert_eq!(ids.len(), 2);

    harness.doc.set_attribute(gone, "class", "");
    assert_eq!(harness.changed(), sorted(vec![root, gone, inner]));
}

#[test]
fn skipped_contents_keep_the_element_only() {
    let mut harness = Harness::new();
    let root = harness.root;
    let skipped = harness.element(root, "div", &[("class", "skip"), ("aria-label", "Closed")]);
    harness.button(skipped, &[]);
    let update = harness.update().expect("an update");
    assert_eq!(update.nodes.len(), 2);
    assert_eq!(
        harness.dump(),
        dedent(
            r#"
            Document focused
            +Group label="Closed"
            "#
        )
    );
}

#[test]
fn visibility_hidden_suppresses_only_the_element() {
    let mut harness = Harness::new();
    let root = harness.root;
    let parent = harness.button(root, &[("class", "hidden"), ("aria-label", "Invisible")]);
    harness.image(parent, &[("class", "visible"), ("aria-label", "Shown")]);
    let quiet = harness.element(root, "div", &[("class", "hidden")]);
    harness.text(quiet, "Unseen");
    harness.update();
    assert_eq!(
        harness.dump(),
        dedent(
            r#"
            Document focused
            +Image label="Shown" click
            "#
        )
    );
    let parent = harness
        .node(parent)
        .expect("the hidden element keeps its node");
    assert_eq!(parent.role(), Role::GenericContainer);
    assert!(parent.data().label().is_none());
}

#[test]
fn group_role_none_and_aria_hidden() {
    let mut harness = Harness::new();
    let root = harness.root;
    harness.element(root, "div", &[("role", "group")]);
    let presentational = harness.image(root, &[("role", "none")]);
    harness.button(presentational, &[("aria-label", "Inside")]);
    let hidden = harness.element(root, "div", &[("aria-hidden", "true")]);
    harness.button(hidden, &[("aria-label", "Hidden")]);
    harness.update();
    assert_eq!(
        harness.dump(),
        dedent(
            r#"
            Document focused
            +Group
            +Button label="Inside" click
            "#
        )
    );
    assert!(
        harness
            .node(hidden)
            .expect("a hidden node stays in the tree")
            .is_hidden()
    );
}

#[test]
fn html_elements_take_their_roles() {
    let mut harness = Harness::new();
    let root = harness.root;
    harness.doc.define_html_elements();
    harness
        .doc
        .add_stylesheet(crate::html::dialog::UA_RULES, StylesheetOrigin::UserAgent);
    let dialog = harness.element(root, "dialog", &[]);
    harness.button(dialog, &[("class", "tall"), ("aria-label", "OK")]);
    harness.element(root, "canvas", &[]);
    harness.update();
    assert_eq!(
        harness.dump(),
        dedent(
            r"
            Document focused
            +Canvas
            "
        )
    );
    crate::html::dialog::show_modal(&mut harness.doc, dialog).expect("a modal dialog");
    harness.update();
    assert_eq!(
        harness.dump(),
        dedent(
            r#"
            Document focused
            +Canvas
            +Dialog modal
            ++Button label="OK" click scrolls-into-view
            "#
        )
    );
}

#[test]
fn display_contents_dissolves_into_its_children() {
    let mut harness = Harness::new();
    let root = harness.root;
    let outer = harness.element(root, "div", &[("class", "pad")]);
    let contents = harness.element(outer, "div", &[("class", "contents"), ("aria-label", "C")]);
    let inner = harness.button(contents, &[("class", "pad"), ("aria-label", "B")]);
    harness.update();
    assert!(harness.node(contents).is_none());
    assert!(
        harness
            .node(inner)
            .expect("a node")
            .data()
            .bounds()
            .is_some()
    );
    assert_eq!(
        harness
            .node(inner)
            .and_then(|node| node.parent())
            .map(|parent| parent.locate().0),
        Some(accesskit::NodeId(outer.to_bits()))
    );
    assert_eq!(
        harness.dump(),
        dedent(
            r#"
            Document focused
            +Button label="B" click
            "#
        )
    );
    harness.check_rects();
}

#[test]
fn a_scroll_changes_only_the_scroller() {
    let mut harness = Harness::new();
    harness.doc.set_device_pixel_ratio(2.0);
    let root = harness.root;
    harness.element(root, "div", &[("class", "pad")]);
    let scroller = harness.element(root, "div", &[("class", "scroll pad")]);
    let mut items = Vec::new();
    let mut buttons = Vec::new();
    for index in 0..4 {
        let item = harness.element(scroller, "div", &[("class", "tall pad")]);
        items.push(item);
        buttons.push(harness.button(item, &[("aria-label", &format!("Item {index}"))]));
    }
    let update = harness.update().expect("an update");
    let (_, node) = update
        .nodes
        .iter()
        .find(|(id, _)| id.0 == scroller.to_bits())
        .expect("the scroller");
    assert!(node.clips_children());
    assert_eq!(node.scroll_y(), Some(0.0));
    assert!(node.scroll_y_max().is_some_and(|max| max > 0.0));
    harness.check_rects();
    let translation = |harness: &Harness| {
        harness
            .node(items[1])
            .and_then(|node| node.data().transform().copied())
            .expect("a placed item")
    };
    let before = translation(&harness);

    let moved = harness.doc.scroll_to(scroller, Vector2D::new(0.0, 30.0));
    assert_eq!(moved, Vector2D::new(0.0, 30.0));
    let same_frame = harness.doc.commit();
    assert!(Arc::ptr_eq(
        &same_frame,
        harness.frame.as_ref().expect("a frame")
    ));
    assert!(harness.node(items[2]).is_none(), "below the window");
    harness.offsets.insert(scroller, moved);
    let update = harness.update().expect("an update");
    assert_eq!(ids(&update), sorted(vec![scroller, items[2], buttons[2]]));
    let (_, node) = update
        .nodes
        .iter()
        .find(|(id, _)| id.0 == scroller.to_bits())
        .expect("the scroller");
    assert_eq!(node.scroll_y(), Some(30.0));
    harness.check_rects();
    assert_eq!(translation(&harness), before);

    let update = harness
        .scroll_consumer(scroller, Vector2D::new(0.0, 30.5))
        .expect("an update");
    assert_eq!(ids(&update), vec![scroller]);
    assert_eq!(update.nodes[0].1.scroll_y(), Some(30.5));
    harness.check_rects();
    assert_eq!(translation(&harness), before);
    assert!(
        harness
            .scroll_consumer(scroller, Vector2D::new(0.0, 30.5))
            .is_none()
    );
}

#[test]
fn a_box_that_clips_without_scrolling_clips_its_children() {
    let mut harness = Harness::new();
    let root = harness.root;
    let clip = harness.element(root, "div", &[("class", "fill clip")]);
    harness.button(clip, &[("aria-label", "Inside")]);
    let plain = harness.element(root, "div", &[("class", "fill")]);
    harness.button(plain, &[("aria-label", "Free")]);
    harness.update().expect("an update");
    let node = harness.node(clip).expect("the clipping box");
    assert!(node.data().clips_children());
    assert_eq!(node.data().scroll_x(), None);
    assert_eq!(node.data().scroll_y(), None);
    assert_eq!(node.data().scroll_y_max(), None);
    assert!(
        !harness
            .node(plain)
            .expect("the plain box")
            .data()
            .clips_children()
    );
    harness.check_rects();
}

#[test]
fn a_box_that_starts_to_clip_is_sent_again() {
    let mut harness = Harness::new();
    let root = harness.root;
    let target = harness.element(root, "div", &[("class", "fill")]);
    harness.button(target, &[("aria-label", "Inside")]);
    harness.update().expect("an update");
    assert!(
        !harness
            .node(target)
            .expect("the box")
            .data()
            .clips_children()
    );

    harness.doc.set_attribute(target, "class", "fill clip");
    let update = harness.update().expect("an update");
    assert_eq!(ids(&update), vec![target]);
    assert!(update.nodes[0].1.clips_children());
    assert!(
        harness
            .node(target)
            .expect("the box")
            .data()
            .clips_children()
    );
}

#[test]
fn activatable_ancestors_give_exposed_descendants_click() {
    let mut harness = Harness::new();
    let root = harness.root;
    let row = harness.element(root, "div", &[]);
    harness.listen(row, ACTIVATE);
    harness.image(row, &[("aria-label", "Icon")]);
    let plain = harness.element(row, "div", &[]);
    harness.image(plain, &[("aria-label", "Deep")]);
    let outside = harness.image(root, &[("aria-label", "Outside")]);
    harness.update();
    assert_eq!(
        harness.dump(),
        dedent(
            r#"
            Document focused
            +Image label="Icon" click
            +Image label="Deep" click
            +Image label="Outside"
            "#
        )
    );
    assert!(
        !harness
            .node(row)
            .expect("a node")
            .data()
            .supports_action(Action::Click)
    );

    let boxes = harness.box_tree();
    harness.doc.remove_listener(row, ACTIVATE, LISTENER);
    harness.listen(outside, ACTIVATE);
    harness.update().expect("an update");
    assert!(Arc::ptr_eq(&harness.box_tree(), &boxes));
    assert_eq!(
        harness.dump(),
        dedent(
            r#"
            Document focused
            +Image label="Icon"
            +Image label="Deep"
            +Image label="Outside" click
            "#
        )
    );
}

#[test]
fn paragraph_text_names_or_labels() {
    let mut harness = Harness::new();
    let root = harness.root;
    let plain = harness.element(root, "div", &[]);
    harness.text(plain, "Plain ");
    let span = harness.element(plain, "span", &[("aria-label", "Inline")]);
    harness.text(span, "words");
    let send = harness.button(root, &[]);
    harness.text(send, "Send");
    let named = harness.button(root, &[("aria-label", "Named")]);
    harness.text(named, "Ignored");
    let blank = harness.element(root, "div", &[]);
    harness.text(blank, "   ");
    harness.update();
    assert_eq!(
        harness.dump(),
        dedent(
            r#"
            Document focused
            +Label value="Plain words"
            ++Group label="Inline"
            +Button label="Send" click
            +Button label="Named" click
            "#
        )
    );
    assert!(
        harness
            .node(span)
            .expect("a node")
            .data()
            .bounds()
            .is_none()
    );
    harness.check_rects();
}

#[test]
fn editing_hosts_are_text_inputs() {
    let mut harness = Harness::new();
    let root = harness.root;
    let field = harness.element(root, "div", &[("contenteditable", "")]);
    harness.text(field, "typed");
    let secret = harness.element(
        root,
        "div",
        &[("contenteditable", ""), ("type", "password")],
    );
    harness.text(secret, "hunter2");
    harness.update();
    assert_eq!(
        harness.dump(),
        dedent(
            r#"
            Document focused
            +TextInput value="typed" focusable
            +PasswordInput focusable
            "#
        )
    );

    assert!(harness.doc.focus(field));
    harness.doc.take_focus_events();
    let update = harness.update().expect("a focus update");
    assert_eq!(update.focus, accesskit::NodeId(field.to_bits()));
    assert_eq!(ids(&update), vec![field]);
    assert_eq!(
        harness.dump(),
        dedent(
            r#"
            Document
            +TextInput value="typed" focusable focused
            +PasswordInput focusable
            "#
        )
    );

    harness.doc.set_attribute(secret, "type", "email");
    harness.update();
    assert_eq!(
        harness.dump(),
        dedent(
            r#"
            Document
            +TextInput value="typed" focusable focused
            +EmailInput value="hunter2" focusable
            "#
        )
    );
}

#[test]
fn a_new_tree_starts_with_the_full_tree() {
    let mut harness = Harness::new();
    let root = harness.root;
    harness.button(root, &[]);
    let first = harness.update().expect("an update");
    let frame = Arc::clone(harness.frame.as_ref().expect("a frame"));
    let mut again = AccessibilityTree::new(ACTIVATION);
    let update = again
        .update(&harness.mirror, &frame, &|_| None)
        .expect("a full update");
    assert!(update.tree.is_some());
    assert_eq!(update.nodes.len(), first.nodes.len());
}

#[test]
fn aria_states_are_set_and_invisibility_drops_them() {
    let mut harness = Harness::new();
    let root = harness.root;
    let states = [
        ("aria-valuetext", "3 of 5"),
        ("aria-roledescription", "stepper"),
        ("aria-disabled", "true"),
        ("aria-selected", "true"),
    ];
    harness.button(root, &states);
    let mut suppressed = states.to_vec();
    suppressed.push(("class", "hidden"));
    let quiet = harness.button(root, &suppressed);
    harness.element(
        root,
        "div",
        &[("aria-selected", "false"), ("aria-label", "Off")],
    );
    harness.update();
    assert_eq!(
        harness.dump(),
        dedent(
            r#"
            Document focused
            +Button value="3 of 5" click role-description="stepper" disabled selected=true
            +Group label="Off" selected=false
            "#
        )
    );
    let quiet = harness
        .node(quiet)
        .expect("an invisible node stays in the tree");
    assert_eq!(quiet.role(), Role::GenericContainer);
    assert!(quiet.data().value().is_none() && quiet.data().role_description().is_none());
    assert!(!quiet.data().is_disabled() && quiet.data().is_selected().is_none());
}

#[test]
fn children_presentational_roles_hide_their_children_and_keep_their_names() {
    let mut harness = Harness::new();
    let root = harness.root;
    let button = harness.button(root, &[]);
    let row = harness.element(button, "div", &[]);
    let caption = harness.element(row, "div", &[]);
    harness.text(caption, "Send");
    harness.image(row, &[("aria-label", "arrow")]);
    let image = harness.image(root, &[("aria-label", "Cat")]);
    let inner = harness.button(image, &[("aria-label", "Inside")]);
    harness.update();
    assert_eq!(
        harness.dump(),
        dedent(
            r#"
            Document focused
            +Button click
            +Image label="Cat"
            "#
        )
    );
    let node = |id: NodeId| harness.node(id).expect("a node");
    assert_eq!(node(button).label().as_deref(), Some("Send arrow"));
    assert!(node(row).data().is_hidden());
    assert!(!node(caption).data().is_hidden());
    assert!(node(caption).is_hidden());
    assert!(node(inner).data().is_hidden());

    let boxes = harness.box_tree();
    harness.doc.set_attribute(button, "role", "none");
    harness.update().expect("an update");
    assert!(Arc::ptr_eq(&harness.box_tree(), &boxes));
    assert!(!harness.node(row).expect("a node").data().is_hidden());
}

#[test]
fn exposed_nodes_in_a_scroller_scroll_into_view() {
    let mut harness = Harness::new();
    let root = harness.root;
    harness.button(root, &[("aria-label", "Outside")]);
    let scroller = harness.element(root, "div", &[("class", "scroll")]);
    let item = harness.element(scroller, "div", &[("class", "tall")]);
    harness.button(item, &[("aria-label", "Deep")]);
    let note = harness.element(scroller, "div", &[("class", "tall")]);
    harness.text(note, "Note");
    harness.update();
    assert_eq!(
        harness.dump(),
        dedent(
            r#"
            Document focused
            +Button label="Outside" click
            +ScrollView
            ++Button label="Deep" click scrolls-into-view
            ++Label value="Note" scrolls-into-view
            "#
        )
    );
    assert!(
        !harness
            .node(item)
            .expect("a node")
            .data()
            .supports_action(Action::ScrollIntoView)
    );
}

#[test]
fn editing_hosts_take_the_role_of_their_type() {
    let mut harness = Harness::new();
    let root = harness.root;
    for kind in ["search", "email", "number", "tel", "url", "date"] {
        let field = harness.element(root, "div", &[("contenteditable", ""), ("type", kind)]);
        harness.text(field, "x");
    }
    harness.update();
    assert_eq!(
        harness.dump(),
        dedent(
            r#"
            Document focused
            +SearchInput value="x" focusable
            +EmailInput value="x" focusable
            +NumberInput value="x" focusable
            +PhoneNumberInput value="x" focusable
            +UrlInput value="x" focusable
            +TextInput value="x" focusable
            "#
        )
    );
}

#[test]
fn loose_text_in_anonymous_boxes_is_exposed_in_box_order() {
    let mut harness = Harness::new();
    let root = harness.root;
    let row = harness.element(root, "div", &[("class", "flex")]);
    harness.listen(row, ACTIVATE);
    let head = harness.text(row, "Loose");
    let button = harness.button(row, &[("aria-label", "Mid")]);
    let contents = harness.element(row, "div", &[("class", "contents")]);
    harness.text(contents, "Tail");
    harness.update();
    assert_eq!(
        harness.dump(),
        dedent(
            r#"
            Document focused
            +Label value="Loose" click
            +Button label="Mid" click
            +Label value="Tail" click
            "#
        )
    );
    harness.check_rects();

    let first = harness
        .consumer()
        .state()
        .root()
        .children()
        .next()
        .expect("the row");
    let boxes: Vec<_> = first
        .children()
        .map(|child| NodeId::from_bits(child.locate().0.0).expect("a node id"))
        .collect();
    assert_eq!(boxes[1], button);
    assert_eq!(harness.doc.accessibility_element(boxes[0]), Some(row));

    harness.doc.set_text_node_data(head, "Moved");
    assert_eq!(harness.changed(), vec![boxes[0]]);
}

fn list(harness: &mut Harness, rows: usize) -> (NodeId, Vec<NodeId>) {
    let root = harness.root;
    let scroller = harness.element(root, "div", &[("class", "list")]);
    let rows = (0..rows)
        .map(|index| {
            let row = harness.element(scroller, "div", &[("class", "row")]);
            harness.image(
                row,
                &[("class", "fill"), ("aria-label", &format!("Row {index}"))],
            );
            row
        })
        .collect();
    (scroller, rows)
}

fn rows_in(harness: &Harness, rows: &[NodeId]) -> Vec<usize> {
    rows.iter()
        .enumerate()
        .filter(|(_, row)| harness.node(**row).is_some())
        .map(|(index, _)| index)
        .collect()
}

#[test]
fn a_long_list_sends_only_the_rows_in_its_window() {
    let mut harness = Harness::new();
    let (scroller, rows) = list(&mut harness, 300);
    let update = harness.update().expect("a first update");
    let window: Vec<usize> = (0..=10).collect();
    assert_eq!(rows_in(&harness, &rows), window);
    assert!(update.nodes.len() < 40, "{} nodes", update.nodes.len());
    harness.check_rects();

    let update = harness
        .scroll_consumer(scroller, Vector2D::new(0.0, 400.0))
        .expect("an update");
    assert_eq!(rows_in(&harness, &rows), (14..=30).collect::<Vec<_>>());
    let mut expected = vec![scroller];
    for &row in &rows[14..=30] {
        expected.push(row);
        let image = harness.doc.get(row).expect("a row").child_ids()[0];
        expected.push(image);
    }
    assert_eq!(ids(&update), sorted(expected));
    harness.check_rects();

    let update = harness
        .scroll_consumer(scroller, Vector2D::new(0.0, 420.0))
        .expect("an update");
    let mut expected = vec![scroller, rows[31]];
    expected.push(harness.doc.get(rows[31]).expect("a row").child_ids()[0]);
    assert_eq!(ids(&update), sorted(expected));
    assert_eq!(rows_in(&harness, &rows), (15..=31).collect::<Vec<_>>());
}

#[test]
fn a_fixed_box_under_a_far_row_is_still_a_node() {
    let mut harness = Harness::new();
    let (_, rows) = list(&mut harness, 300);
    let fixed = harness.image(rows[250], &[("class", "fixed"), ("aria-label", "Pinned")]);
    harness.update().expect("a first update");
    assert!(harness.node(fixed).is_some());
    assert!(harness.node(rows[250]).is_some());
    assert!(harness.node(rows[249]).is_none());
    harness.check_rects();
}

#[test]
fn nested_scrollers_each_apply_their_window() {
    let mut harness = Harness::new();
    let root = harness.root;
    let outer = harness.element(root, "div", &[("class", "list")]);
    let mut inners = Vec::new();
    let mut cells = Vec::new();
    for _ in 0..40 {
        let inner = harness.element(outer, "div", &[("class", "inner")]);
        inners.push(inner);
        let column = (0..50)
            .map(|_| harness.image(inner, &[("class", "cell"), ("aria-label", "c")]))
            .collect::<Vec<_>>();
        cells.push(column);
    }
    harness.update().expect("a first update");
    assert_eq!(rows_in(&harness, &inners), (0..=10).collect::<Vec<_>>());
    assert_eq!(rows_in(&harness, &cells[0]), (0..=8).collect::<Vec<_>>());
    assert_eq!(rows_in(&harness, &cells[20]), Vec::<usize>::new());
    harness.check_rects();

    harness
        .scroll_consumer(inners[0], Vector2D::new(0.0, 100.0))
        .expect("an update");
    assert_eq!(rows_in(&harness, &cells[0]), (15..=28).collect::<Vec<_>>());
    assert_eq!(rows_in(&harness, &cells[1]), (0..=8).collect::<Vec<_>>());
    harness.check_rects();
}

#[test]
fn the_derivation_and_its_inputs_are_send() {
    fn send<T: Send>() {}
    send::<AccessibilityTree>();
    send::<Mirror>();
    send::<TreeUpdate>();
    send::<Arc<CommittedFrame>>();
}

#[test]
fn generated_content_is_a_paragraphs_text() {
    let mut harness = Harness::new();
    crate::test_common::define_lynx_text(&mut harness.doc, "text");
    harness.doc.add_stylesheet(
        "text { content: '[' attr(caption) ']'; }",
        StylesheetOrigin::Author,
    );
    let root = harness.root;
    let text = harness.element(root, "text", &[("caption", "made")]);
    harness.text(text, "replaced");
    harness.update();
    assert_eq!(
        harness.dump(),
        dedent(
            r#"
            Document focused
            +Label value="[made]"
            "#
        )
    );
    harness.doc.set_attribute(text, "caption", "again");
    assert!(harness.changed().contains(&text));
    assert_eq!(
        harness.dump(),
        dedent(
            r#"
            Document focused
            +Label value="[again]"
            "#
        )
    );
}

#[test]
fn a_contents_element_with_content_is_text_of_its_paragraph() {
    let mut harness = Harness::new();
    harness.doc.add_stylesheet(
        "carrier { display: contents; content: attr(caption); }",
        StylesheetOrigin::Author,
    );
    let root = harness.root;
    let paragraph = harness.element(root, "p", &[]);
    harness.text(paragraph, "Hello ");
    harness.element(paragraph, "carrier", &[("caption", "world")]);
    harness.update();
    assert_eq!(
        harness.dump(),
        dedent(
            r#"
            Document focused
            +Label value="Hello world"
            "#
        )
    );
}

fn value_of(harness: &Harness, id: NodeId) -> Option<String> {
    harness
        .node(id)
        .expect("a node")
        .data()
        .value()
        .map(Into::into)
}

#[test]
fn a_root_that_stops_rendering_leaves_the_root_alone() {
    let mut harness = Harness::new();
    let root = harness.root;
    harness.button(root, &[("aria-label", "Go")]);
    harness.update().expect("a first update");
    harness.doc.set_attribute(root, "class", "none");
    let update = harness.update().expect("the emptied tree is sent");
    assert!(update.tree.is_none());
    assert_eq!(ids(&update), vec![root]);
    assert_eq!(update.focus, accesskit::NodeId(root.to_bits()));
    assert_eq!(harness.consumer().state().root().children().count(), 0);
    assert_eq!(harness.dump(), "Document focused\n");
}

#[test]
fn a_first_update_on_an_undisplayed_root_is_the_root_alone() {
    let mut harness = Harness::new();
    let root = harness.root;
    let button = harness.button(root, &[("aria-label", "Go")]);
    harness.doc.set_attribute(root, "class", "none");
    let update = harness.update().expect("a first update");
    assert_eq!(ids(&update), vec![root]);
    assert_eq!(
        update.tree.map(|info| info.root),
        Some(accesskit::NodeId(root.to_bits()))
    );
    assert_eq!(harness.consumer().state().root().children().count(), 0);
    assert_eq!(harness.dump(), "Document focused\n");

    harness.doc.set_attribute(root, "class", "");
    let update = harness.update().expect("the full tree");
    assert!(update.tree.is_none());
    assert_eq!(ids(&update), sorted(vec![root, button]));
    assert_eq!(
        harness.dump(),
        dedent(
            r#"
            Document focused
            +Button label="Go" click
            "#
        )
    );
    harness.check_rects();
}

#[test]
fn an_unchanged_empty_tree_answers_none() {
    let mut harness = Harness::new();
    let root = harness.root;
    harness.doc.set_attribute(root, "class", "none");
    assert!(harness.update().is_some());
    assert!(harness.update().is_none());
    let before = harness.box_tree();
    harness.button(root, &[]);
    assert!(harness.update().is_none());
    let after = harness.box_tree();
    assert_eq!(after.boxes(), []);
    assert!(!Arc::ptr_eq(&before, &after), "another frame was committed");
}

#[test]
fn a_descendant_replaced_by_content_is_not_paragraph_text() {
    let mut harness = Harness::new();
    harness.doc.add_stylesheet(
        ".replaced { display: contents; content: '新'; }",
        StylesheetOrigin::Author,
    );
    let root = harness.root;
    let paragraph = harness.element(root, "p", &[]);
    let replaced = harness.element(paragraph, "span", &[("class", "replaced")]);
    let old = harness.element(replaced, "span", &[]);
    harness.text(old, "旧");
    harness.update();
    assert_eq!(value_of(&harness, paragraph).as_deref(), Some("新"));
    assert!(harness.node(old).is_none());
}

#[test]
fn hidden_inline_text_is_not_paragraph_text() {
    let mut harness = Harness::new();
    let root = harness.root;
    let paragraph = harness.element(root, "p", &[]);
    harness.text(paragraph, "Seen");
    let span = harness.element(paragraph, "span", &[("class", "hidden")]);
    harness.text(span, " unseen");
    harness.update();
    assert_eq!(value_of(&harness, paragraph).as_deref(), Some("Seen"));
}

#[test]
fn inline_text_that_becomes_hidden_leaves_the_paragraph_text() {
    let mut harness = Harness::new();
    let root = harness.root;
    let paragraph = harness.element(root, "p", &[]);
    harness.text(paragraph, "Seen");
    let span = harness.element(paragraph, "span", &[]);
    harness.text(span, " unseen");
    harness.update();
    assert_eq!(
        value_of(&harness, paragraph).as_deref(),
        Some("Seen unseen")
    );
    harness.doc.set_attribute(span, "class", "hidden");
    assert!(harness.changed().contains(&paragraph));
    assert_eq!(value_of(&harness, paragraph).as_deref(), Some("Seen"));
}

#[test]
fn visible_text_inside_hidden_inline_text_is_paragraph_text() {
    let mut harness = Harness::new();
    let root = harness.root;
    let paragraph = harness.element(root, "p", &[]);
    harness.text(paragraph, "Seen");
    let hidden = harness.element(paragraph, "span", &[("class", "hidden")]);
    harness.text(hidden, " unseen");
    let shown = harness.element(hidden, "span", &[("class", "visible")]);
    harness.text(shown, " shown");
    harness.update();
    assert_eq!(value_of(&harness, paragraph).as_deref(), Some("Seen shown"));
}

#[test]
fn hidden_generated_inline_content_is_not_paragraph_text() {
    let mut harness = Harness::new();
    harness
        .doc
        .add_stylesheet(".made { content: 'made'; }", StylesheetOrigin::Author);
    let root = harness.root;
    let paragraph = harness.element(root, "p", &[]);
    harness.text(paragraph, "Seen ");
    harness.element(paragraph, "span", &[("class", "made hidden")]);
    harness.element(paragraph, "span", &[("class", "made")]);
    harness.update();
    assert_eq!(value_of(&harness, paragraph).as_deref(), Some("Seen made"));
}

fn role_of(harness: &Harness, id: NodeId) -> Role {
    harness.node(id).expect("a node").role()
}

#[test]
fn role_tokens_fall_back_to_the_first_known_role() {
    let mut harness = Harness::new();
    let root = harness.root;
    let fallback = harness.element(root, "div", &[("role", "foo button")]);
    let upper = harness.element(root, "div", &[("role", "BUTTON")]);
    let skipped = harness.element(root, "div", &[("role", "widget landmark link")]);
    let unknown = harness.element(root, "div", &[("role", "widget foo")]);
    let generic = harness.image(root, &[("role", "generic")]);
    harness.update();
    assert_eq!(role_of(&harness, fallback), Role::Button);
    assert_eq!(role_of(&harness, upper), Role::Button);
    assert_eq!(role_of(&harness, skipped), Role::Link);
    assert_eq!(role_of(&harness, unknown), Role::GenericContainer);
    assert_eq!(role_of(&harness, generic), Role::GenericContainer);
}

#[test]
fn form_and_region_count_only_with_a_label() {
    let mut harness = Harness::new();
    let root = harness.root;
    let form = harness.element(root, "div", &[("role", "form")]);
    let named_form = harness.element(root, "div", &[("role", "form"), ("aria-label", "Pay")]);
    let blank_region = harness.element(root, "div", &[("role", "region"), ("aria-label", "  ")]);
    let region = harness.element(root, "div", &[("role", "region"), ("aria-label", "Side")]);
    let next = harness.element(root, "div", &[("role", "region navigation")]);
    harness.update();
    assert_eq!(role_of(&harness, form), Role::GenericContainer);
    assert_eq!(role_of(&harness, named_form), Role::Form);
    assert_eq!(role_of(&harness, blank_region), Role::GenericContainer);
    assert_eq!(role_of(&harness, region), Role::Region);
    assert_eq!(role_of(&harness, next), Role::Navigation);
}

#[test]
fn role_none_drops_the_role_and_keeps_text() {
    let mut harness = Harness::new();
    let root = harness.root;
    let button = harness.button(root, &[("role", "presentation")]);
    let inner = harness.image(button, &[("aria-label", "Icon")]);
    let paragraph = harness.element(root, "p", &[("role", "none")]);
    harness.text(paragraph, "Hello");
    let option = harness.element(
        root,
        "div",
        &[
            ("role", "none"),
            ("aria-selected", "true"),
            ("aria-valuetext", "Ignored"),
        ],
    );
    harness.update();
    assert_eq!(
        harness.dump(),
        dedent(
            r#"
            Document focused
            +Image label="Icon" click
            +Label value="Hello"
            "#
        )
    );
    assert_eq!(role_of(&harness, button), Role::GenericContainer);
    assert!(!harness.node(inner).expect("a node").is_hidden());
    let option = harness.node(option).expect("a node");
    assert_eq!(option.role(), Role::GenericContainer);
    assert!(option.data().is_selected().is_none() && option.data().value().is_none());
}

#[test]
fn role_none_yields_to_a_conflicting_attribute() {
    let mut harness = Harness::new();
    let root = harness.root;
    let labelled = harness.element(root, "canvas", &[("role", "none"), ("aria-label", "Cat")]);
    let hidden = harness.element(
        root,
        "canvas",
        &[("role", "none"), ("aria-hidden", "false")],
    );
    let disabled = harness.element(root, "canvas", &[("role", "none"), ("aria-disabled", "")]);
    let described = harness.element(
        root,
        "canvas",
        &[("role", "none"), ("aria-roledescription", "")],
    );
    let no_fallback = harness.element(
        root,
        "div",
        &[("role", "none button"), ("aria-label", "Kept")],
    );
    let editing = harness.element(
        root,
        "div",
        &[
            ("role", "none"),
            ("contenteditable", ""),
            ("aria-selected", "true"),
        ],
    );
    let canvas = harness.element(root, "canvas", &[("role", "none")]);
    harness.update();
    assert_eq!(role_of(&harness, labelled), Role::Canvas);
    assert_eq!(role_of(&harness, hidden), Role::Canvas);
    assert_eq!(role_of(&harness, disabled), Role::Canvas);
    assert_eq!(role_of(&harness, described), Role::Canvas);
    assert_eq!(role_of(&harness, no_fallback), Role::Group);
    assert_eq!(role_of(&harness, editing), Role::TextInput);
    assert_eq!(
        harness.node(editing).expect("a node").data().is_selected(),
        Some(true)
    );
    assert_eq!(role_of(&harness, canvas), Role::GenericContainer);
}

#[test]
fn the_root_ignores_role_and_aria_hidden() {
    let mut harness = Harness::new();
    let root = harness.root;
    harness.doc.set_attribute(root, "role", "button");
    harness.doc.set_attribute(root, "aria-hidden", "true");
    harness.doc.set_attribute(root, "aria-label", "Page");
    harness.button(root, &[("aria-label", "Go")]);
    harness.update();
    assert_eq!(
        harness.dump(),
        dedent(
            r#"
            Document label="Page" focused
            +Button label="Go" click
            "#
        )
    );
    assert!(!harness.node(root).expect("the root").data().is_hidden());
}

#[test]
fn aria_hidden_is_true_alone() {
    let mut harness = Harness::new();
    let root = harness.root;
    let values = ["true", "TRUE", "false", "", "yes"];
    let buttons: Vec<_> = values
        .iter()
        .map(|value| harness.button(root, &[("aria-hidden", value)]))
        .collect();
    harness.update();
    let hidden: Vec<_> = buttons
        .iter()
        .map(|id| harness.node(*id).expect("a node").data().is_hidden())
        .collect();
    assert_eq!(hidden, [true, true, false, false, false]);
}

#[test]
fn a_blank_aria_label_is_no_label() {
    let mut harness = Harness::new();
    let root = harness.root;
    let blank = harness.element(root, "div", &[("aria-label", " \n ")]);
    let button = harness.button(root, &[("aria-label", "  ")]);
    harness.text(button, "Send");
    let padded = harness.image(root, &[("aria-label", "  Cat ")]);
    harness.update();
    assert_eq!(role_of(&harness, blank), Role::GenericContainer);
    assert_eq!(
        harness.node(button).expect("a node").data().label(),
        Some("Send")
    );
    assert_eq!(
        harness.node(padded).expect("a node").data().label(),
        Some("Cat")
    );
}

#[test]
fn aria_selected_has_three_states() {
    let mut harness = Harness::new();
    let root = harness.root;
    let values = ["true", "FALSE", "mixed"];
    let options: Vec<_> = values
        .iter()
        .map(|value| harness.element(root, "div", &[("role", "option"), ("aria-selected", value)]))
        .collect();
    harness.update();
    let selected: Vec<_> = options
        .iter()
        .map(|id| harness.node(*id).expect("a node").data().is_selected())
        .collect();
    assert_eq!(selected, [Some(true), Some(false), None]);
}

#[test]
fn aria_disabled_and_valuetext() {
    let mut harness = Harness::new();
    let root = harness.root;
    let on = harness.button(root, &[("aria-disabled", "TRUE")]);
    let off = harness.button(root, &[("aria-disabled", "false")]);
    let slider = harness.element(
        root,
        "div",
        &[("role", "slider"), ("aria-valuetext", "Medium")],
    );
    let empty = harness.element(root, "div", &[("role", "slider"), ("aria-valuetext", "")]);
    harness.update();
    assert!(harness.node(on).expect("a node").data().is_disabled());
    assert!(!harness.node(off).expect("a node").data().is_disabled());
    assert_eq!(value_of(&harness, slider).as_deref(), Some("Medium"));
    assert_eq!(value_of(&harness, empty), None);
}

#[test]
fn aria_roledescription_needs_a_role() {
    let mut harness = Harness::new();
    let root = harness.root;
    let toggle = harness.element(
        root,
        "div",
        &[("role", "button"), ("aria-roledescription", " toggle ")],
    );
    let generic = harness.element(root, "div", &[("aria-roledescription", "box")]);
    let paragraph = harness.element(root, "p", &[("aria-roledescription", "note")]);
    harness.text(paragraph, "Words");
    let group = harness.element(
        root,
        "div",
        &[("aria-label", "Tools"), ("aria-roledescription", "toolbox")],
    );
    harness.update();
    assert_eq!(
        harness
            .node(toggle)
            .expect("a node")
            .data()
            .role_description(),
        Some("toggle")
    );
    let generic = harness.node(generic).expect("a node");
    assert_eq!(generic.role(), Role::GenericContainer);
    assert!(generic.data().role_description().is_none());
    let paragraph = harness.node(paragraph).expect("a node");
    assert_eq!(paragraph.role(), Role::Label);
    assert!(paragraph.data().role_description().is_none());
    let group = harness.node(group).expect("a node");
    assert_eq!(group.role(), Role::Group);
    assert_eq!(group.data().role_description(), Some("toolbox"));
}

#[test]
fn an_aria_attribute_set_later_rebuilds_its_node() {
    let mut harness = Harness::new();
    let root = harness.root;
    let target = harness.element(root, "div", &[]);
    harness.button(root, &[("aria-label", "Other")]);
    harness.update();
    let boxes = harness.box_tree();

    harness.doc.set_attribute(target, "aria-label", "Named");
    assert_eq!(harness.changed(), vec![target]);
    assert_eq!(role_of(&harness, target), Role::Group);

    harness.doc.set_attribute(target, "role", "button");
    assert_eq!(harness.changed(), vec![target]);
    assert_eq!(role_of(&harness, target), Role::Button);

    harness.doc.set_attribute(target, "aria-hidden", "true");
    assert_eq!(harness.changed(), vec![target]);
    assert!(harness.node(target).expect("a node").data().is_hidden());
    assert!(Arc::ptr_eq(&harness.box_tree(), &boxes));
}

#[test]
fn a_role_that_presents_its_children_rebuilds_them() {
    let mut harness = Harness::new();
    let root = harness.root;
    let parent = harness.element(root, "div", &[]);
    let child = harness.image(parent, &[("aria-label", "Icon")]);
    harness.update();
    assert!(!harness.node(child).expect("a node").data().is_hidden());

    harness.doc.set_attribute(parent, "role", "button");
    assert_eq!(harness.changed(), sorted(vec![parent, child]));
    assert!(harness.node(child).expect("a node").data().is_hidden());

    harness.doc.set_attribute(parent, "role", "none button");
    assert_eq!(harness.changed(), sorted(vec![parent, child]));
    assert!(!harness.node(child).expect("a node").data().is_hidden());
}

#[test]
fn the_interest_records_the_aria_attributes() {
    let mut doc = Document::new(crate::tree::document::tests::device(), "page", ());
    doc.observe(AccessibilityTree::interest(ACTIVATION));
    let root = doc.document_element().id();
    let element = doc.create_element("div", ());
    doc.append_child(root, element);
    let mut mirror = Mirror::new();
    mirror
        .apply(
            doc.take_operations()
                .expect("an observed document owes its snapshot"),
        )
        .expect("a snapshot is always accepted");
    let names = [
        "role",
        "aria-label",
        "aria-hidden",
        "aria-disabled",
        "aria-selected",
        "aria-valuetext",
        "aria-roledescription",
    ];
    for name in names {
        doc.set_attribute(element, name, "x");
    }
    doc.set_attribute(element, "aria-checked", "x");
    mirror
        .apply(
            doc.take_operations()
                .expect("the document recorded something"),
        )
        .expect("the next batch continues the mirror");
    assert_eq!(mirror.touched(), [element]);
    let node = mirror.get(element).expect("a mirror node");
    for name in names {
        assert_eq!(node.attribute(name), Some("x"), "{name}");
    }
    assert_eq!(node.attribute("aria-checked"), None);
}

#[test]
fn the_interest_records_the_activation_listeners() {
    let interest = AccessibilityTree::interest(ACTIVATION);
    assert!(interest.wants_listener(ACTIVATE));
    assert!(!interest.wants_listener("other"));

    let mut doc = Document::new(crate::tree::document::tests::device(), "page", ());
    doc.observe(interest);
    let root = doc.document_element().id();
    let element = doc.create_element("div", ());
    doc.append_child(root, element);
    let mut mirror = Mirror::new();
    mirror
        .apply(
            doc.take_operations()
                .expect("an observed document owes its snapshot"),
        )
        .expect("a snapshot is always accepted");
    doc.add_listener(element, ACTIVATE, ListenerKinds::PATH_BUBBLE, LISTENER);
    doc.add_listener(element, "other", ListenerKinds::PATH_BUBBLE, LISTENER);
    mirror
        .apply(
            doc.take_operations()
                .expect("the document recorded something"),
        )
        .expect("the next batch continues the mirror");
    assert_eq!(mirror.touched(), [element]);
    let node = mirror.get(element).expect("a mirror node");
    assert!(node.has_listener(ACTIVATE));
    assert!(!node.has_listener("other"));
}

#[test]
fn an_activation_listener_gives_click_to_role_bearing_nodes() {
    let mut harness = Harness::new();
    let root = harness.root;
    let row = harness.with_role(root, "listitem", &[("aria-label", "Row")]);
    harness.listen(row, ACTIVATE);
    let plain = harness.element(row, "div", &[]);
    harness.image(plain, &[("aria-label", "Icon")]);
    let other = harness.with_role(root, "listitem", &[("aria-label", "Other")]);
    harness.listen(other, "other");
    harness.image(other, &[("aria-label", "Quiet")]);
    harness.update();
    assert_eq!(
        harness.dump(),
        dedent(
            r#"
            Document focused
            +ListItem label="Row" click
            ++Image label="Icon" click
            +ListItem label="Other"
            ++Image label="Quiet"
            "#
        )
    );

    let boxes = harness.box_tree();
    harness.doc.remove_listener(row, ACTIVATE, LISTENER);
    harness.update().expect("an update");
    assert!(Arc::ptr_eq(&harness.box_tree(), &boxes));
    assert_eq!(
        harness.dump(),
        dedent(
            r#"
            Document focused
            +ListItem label="Row"
            ++Image label="Icon"
            +ListItem label="Other"
            ++Image label="Quiet"
            "#
        )
    );
}

#[test]
fn a_user_scrollable_box_is_a_scroll_view() {
    let mut harness = Harness::new();
    let root = harness.root;
    let scroller = harness.element(root, "div", &[("class", "scroll")]);
    harness.element(scroller, "div", &[("class", "tall")]);
    let hidden = harness.element(root, "div", &[("class", "scroll hidden-overflow")]);
    harness.element(hidden, "div", &[("class", "tall")]);
    let list = harness.element(root, "div", &[("class", "scroll"), ("role", "list")]);
    harness.element(list, "div", &[("class", "tall")]);
    let labelled = harness.element(root, "div", &[("class", "scroll"), ("aria-label", "Feed")]);
    harness.element(labelled, "div", &[("class", "tall")]);
    harness.update();
    assert_eq!(role_of(&harness, scroller), Role::ScrollView);
    assert_eq!(role_of(&harness, hidden), Role::GenericContainer);
    assert!(
        harness
            .node(hidden)
            .expect("a node")
            .data()
            .scroll_y()
            .is_some(),
        "an overflow: hidden box keeps its scroll values"
    );
    assert_eq!(role_of(&harness, list), Role::List);
    assert_eq!(role_of(&harness, labelled), Role::ScrollView);
    assert_eq!(
        harness.node(labelled).expect("a node").data().label(),
        Some("Feed")
    );
}

#[test]
fn a_scrolling_root_is_the_document() {
    let mut harness = Harness::new();
    let root = harness.root;
    harness.doc.set_attribute(root, "class", "scroll");
    harness.element(root, "div", &[("class", "tall")]);
    harness.update();
    assert!(
        harness
            .frame
            .as_ref()
            .expect("a frame")
            .scroll_slots()
            .iter()
            .any(|slot| slot.node == root && (slot.user_scrollable.x || slot.user_scrollable.y))
    );
    assert_eq!(role_of(&harness, root), Role::Document);
}

#[test]
fn overflow_from_hidden_to_scroll_rebuilds_the_role() {
    let mut harness = Harness::new();
    let root = harness.root;
    let target = harness.element(root, "div", &[("class", "scroll hidden-overflow")]);
    harness.element(target, "div", &[("class", "tall")]);
    harness.update();
    assert_eq!(role_of(&harness, target), Role::GenericContainer);

    harness.doc.set_attribute(target, "class", "scroll");
    assert!(harness.changed().contains(&target));
    assert_eq!(role_of(&harness, target), Role::ScrollView);

    harness
        .doc
        .set_attribute(target, "class", "scroll hidden-overflow");
    assert!(harness.changed().contains(&target));
    assert_eq!(role_of(&harness, target), Role::GenericContainer);
}
