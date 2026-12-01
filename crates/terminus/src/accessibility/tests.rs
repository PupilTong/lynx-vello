//! The accessibility tree's rules over small documents on Ahem, each update
//! fed to an `accesskit_consumer::Tree` and the result read back as the
//! platform adapters see it.

use std::fmt::Write as _;

use accesskit::{Action, Role, TreeUpdate};
use accesskit_consumer::{FilterResult, NodeRef, Tree, TreeChangeHandler, common_filter};
use euclid::default::Vector2D;
use seldon::text::FontBlob;

use super::*;
use crate::style::engine::StylesheetOrigin;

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
                     .flex { display: flex; }";

struct Host;

impl AccessibilityHost<()> for Host {
    fn semantics(&self, document: &Document<()>, element: NodeId) -> ElementSemantics {
        let node = document.get(element).expect("a live element");
        let mut semantics = ElementSemantics::default();
        match node.tag_name() {
            Some("button") => {
                semantics.role = Some(Role::Button);
                semantics.activatable = true;
            }
            Some("img") => semantics.role = Some(Role::Image),
            Some("tag") => semantics.role = Some(Role::Label),
            _ => {}
        }
        semantics.label = node.attribute("label").map(Into::into);
        semantics.hidden = node.attribute("ax-hidden").is_some();
        semantics.exposure = match node.attribute("exposure").as_deref() {
            Some("force") => Exposure::Force,
            Some("suppress") => Exposure::Suppress,
            _ => Exposure::Auto,
        };
        semantics.activatable |= node.attribute("onactivate").is_some();
        semantics.value = node.attribute("ax-value").map(Into::into);
        semantics.role_description = node.attribute("ax-roledesc").map(Into::into);
        semantics.disabled = node.attribute("ax-disabled").is_some();
        semantics.selected = node
            .attribute("ax-selected")
            .map(|selected| selected == "true");
        semantics
    }
}

struct Ignore;

impl TreeChangeHandler for Ignore {
    fn node_added(&mut self, _: &NodeRef) {}
    fn node_updated(&mut self, _: &NodeRef, _: &NodeRef) {}
    fn focus_moved(&mut self, _: Option<&NodeRef>, _: Option<&NodeRef>) {}
    fn node_removed(&mut self, _: &NodeRef) {}
}

struct Harness {
    doc: Document<()>,
    root: NodeId,
    tree: Option<Tree>,
}

impl Harness {
    fn new() -> Self {
        let mut doc = Document::new(crate::tree::document::tests::device(), "page", ());
        doc.register_fonts(FontBlob::from_static(include_bytes!(
            "../../../seldon/tests/fixtures/Ahem.ttf"
        )));
        doc.add_stylesheet(SHEET, StylesheetOrigin::UserAgent);
        let root = doc.document_element().id();
        doc.set_accessibility_active(true);
        Self {
            doc,
            root,
            tree: None,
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

    fn text(&mut self, parent: NodeId, text: &str) -> NodeId {
        let node = self.doc.create_text_node(text, ());
        self.doc.append_child(parent, node);
        node
    }

    fn update(&mut self) -> Option<TreeUpdate> {
        self.doc.layout();
        let update = self.doc.accessibility_update(&Host)?;
        match &mut self.tree {
            Some(tree) => tree.update_and_process_changes(update.clone(), &mut Ignore),
            None => self.tree = Some(Tree::new(update.clone(), true)),
        }
        Some(update)
    }

    fn changed(&mut self) -> Vec<NodeId> {
        let update = self.update().expect("an update");
        let mut ids: Vec<_> = update
            .nodes
            .iter()
            .map(|(id, _)| NodeId::from_bits(id.0).expect("a node id"))
            .collect();
        ids.sort_unstable_by_key(|id| id.to_bits());
        ids
    }

    fn dump(&self) -> String {
        let tree = self.tree.as_ref().expect("a tree");
        let mut out = String::new();
        line(&tree.state().root(), 0, &mut out);
        out
    }

    fn check_rects(&self) {
        let tree = self.tree.as_ref().expect("a tree");
        let scale = f64::from(self.doc.device_pixel_ratio());
        let mut pending = vec![tree.state().root()];
        let mut checked = 0;
        while let Some(node) = pending.pop() {
            pending.extend(node.children());
            let id = NodeId::from_bits(node.locate().0.0).expect("a node id");
            let expected = self.doc.bounding_client_rect(id);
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
fn inactive_documents_answer_nothing() {
    let mut harness = Harness::new();
    harness.doc.set_accessibility_active(false);
    assert!(!harness.doc.accessibility_active());
    harness.doc.layout();
    assert!(harness.doc.accessibility_update(&Host).is_none());
}

#[test]
fn activation_returns_the_full_tree() {
    let mut harness = Harness::new();
    let root = harness.root;
    let section = harness.element(root, "div", &[]);
    let button = harness.element(section, "button", &[("label", "Go")]);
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
}

#[test]
fn nothing_changed_answers_none() {
    let mut harness = Harness::new();
    let root = harness.root;
    harness.element(root, "button", &[]);
    assert!(harness.update().is_some());
    assert!(harness.update().is_none());
    assert!(harness.update().is_none());
}

#[test]
fn changes_emit_only_the_affected_nodes() {
    let mut harness = Harness::new();
    let root = harness.root;
    let button = harness.element(root, "button", &[("label", "A")]);
    let note = harness.element(root, "div", &[]);
    let text = harness.text(note, "One");
    let list = harness.element(root, "div", &[]);
    harness.update();

    harness.doc.set_attribute(button, "label", "B");
    assert_eq!(harness.changed(), vec![button]);

    harness.doc.set_text_node_data(text, "Two");
    assert_eq!(harness.changed(), vec![note]);

    let item = harness.element(list, "img", &[("label", "Cat")]);
    assert_eq!(harness.changed(), vec![list, item]);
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
    let item = harness.element(list, "button", &[("label", "Gone")]);
    let inner = harness.element(item, "img", &[]);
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
    let inner = harness.element(gone, "button", &[]);
    harness.element(root, "button", &[("label", "Kept")]);
    let update = harness.update().expect("an update");
    let ids: Vec<_> = update.nodes.iter().map(|(id, _)| id.0).collect();
    assert!(!ids.contains(&gone.to_bits()) && !ids.contains(&inner.to_bits()));
    assert_eq!(ids.len(), 2);

    harness.doc.set_attribute(gone, "class", "");
    assert_eq!(harness.changed(), vec![root, gone, inner]);
}

#[test]
fn skipped_contents_keep_the_element_only() {
    let mut harness = Harness::new();
    let root = harness.root;
    let skipped = harness.element(root, "div", &[("class", "skip"), ("label", "Closed")]);
    harness.element(skipped, "button", &[]);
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
    let parent = harness.element(
        root,
        "button",
        &[("class", "hidden"), ("label", "Invisible")],
    );
    harness.element(parent, "img", &[("class", "visible"), ("label", "Shown")]);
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
    let tree = harness.tree.as_ref().expect("a tree");
    let parent = tree
        .state()
        .node_by_tree_local_id(accesskit::NodeId(parent.to_bits()), accesskit::TreeId::ROOT)
        .expect("the hidden element keeps its node");
    assert_eq!(parent.role(), Role::GenericContainer);
    assert!(parent.data().label().is_none());
}

#[test]
fn exposure_and_hidden() {
    let mut harness = Harness::new();
    let root = harness.root;
    harness.element(root, "div", &[("exposure", "force")]);
    let suppressed = harness.element(root, "img", &[("exposure", "suppress"), ("label", "X")]);
    harness.element(suppressed, "button", &[("label", "Inside")]);
    let hidden = harness.element(root, "div", &[("ax-hidden", "")]);
    harness.element(hidden, "button", &[("label", "Hidden")]);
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
    let tree = harness.tree.as_ref().expect("a tree");
    let hidden = tree
        .state()
        .node_by_tree_local_id(accesskit::NodeId(hidden.to_bits()), accesskit::TreeId::ROOT)
        .expect("a hidden node stays in the tree");
    assert!(hidden.is_hidden());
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
    harness.element(dialog, "button", &[("class", "tall"), ("label", "OK")]);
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
            +Dialog modal
            ++Button label="OK" click scrolls-into-view
            +Canvas
            "#
        )
    );
}

#[test]
fn display_contents_has_no_geometry() {
    let mut harness = Harness::new();
    let root = harness.root;
    let outer = harness.element(root, "div", &[("class", "pad")]);
    let contents = harness.element(outer, "div", &[("class", "contents"), ("label", "C")]);
    let inner = harness.element(contents, "button", &[("class", "pad"), ("label", "B")]);
    harness.update();
    let tree = harness.tree.as_ref().expect("a tree");
    let node = |id: NodeId| {
        tree.state()
            .node_by_tree_local_id(accesskit::NodeId(id.to_bits()), accesskit::TreeId::ROOT)
            .expect("a node")
    };
    assert!(node(contents).data().bounds().is_none());
    assert!(node(contents).data().transform().is_none());
    assert!(node(inner).data().bounds().is_some());
    assert_eq!(
        harness.dump(),
        dedent(
            r#"
            Document focused
            +Group label="C"
            ++Button label="B" click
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
    for index in 0..4 {
        let item = harness.element(scroller, "div", &[("class", "tall pad")]);
        harness.element(item, "button", &[("label", &format!("Item {index}"))]);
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

    let moved = harness.doc.scroll_to(scroller, Vector2D::new(0.0, 30.0));
    assert_eq!(moved, Vector2D::new(0.0, 30.0));
    let update = harness.update().expect("an update");
    let ids: Vec<_> = update.nodes.iter().map(|(id, _)| id.0).collect();
    assert_eq!(ids, vec![scroller.to_bits()]);
    assert_eq!(update.nodes[0].1.scroll_y(), Some(30.0));
    harness.check_rects();
}

#[test]
fn activatable_ancestors_give_exposed_descendants_click() {
    let mut harness = Harness::new();
    let root = harness.root;
    let row = harness.element(root, "div", &[("onactivate", "")]);
    harness.element(row, "img", &[("label", "Icon")]);
    let plain = harness.element(row, "div", &[]);
    harness.element(plain, "img", &[("label", "Deep")]);
    harness.element(root, "img", &[("label", "Outside")]);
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
    let tree = harness.tree.as_ref().expect("a tree");
    let row = tree
        .state()
        .node_by_tree_local_id(accesskit::NodeId(row.to_bits()), accesskit::TreeId::ROOT)
        .expect("a node");
    assert!(!row.data().supports_action(Action::Click));
}

#[test]
fn paragraph_text_names_or_labels() {
    let mut harness = Harness::new();
    let root = harness.root;
    let plain = harness.element(root, "div", &[]);
    harness.text(plain, "Plain ");
    let span = harness.element(plain, "span", &[("label", "Inline")]);
    harness.text(span, "words");
    let send = harness.element(root, "button", &[]);
    harness.text(send, "Send");
    let named = harness.element(root, "button", &[("label", "Named")]);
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
    assert_eq!(update.nodes.len(), 0);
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
}

#[test]
fn deactivation_drops_state() {
    let mut harness = Harness::new();
    let root = harness.root;
    harness.element(root, "button", &[]);
    let first = harness.update().expect("an update");
    harness.doc.set_accessibility_active(false);
    harness.doc.layout();
    assert!(harness.doc.accessibility_update(&Host).is_none());
    harness.doc.set_accessibility_active(true);
    harness.tree = None;
    let again = harness.update().expect("a full update");
    assert!(again.tree.is_some());
    assert_eq!(again.nodes.len(), first.nodes.len());
}

#[test]
fn host_states_are_set_and_suppression_drops_them() {
    let mut harness = Harness::new();
    let root = harness.root;
    let states = [
        ("ax-value", "3 of 5"),
        ("ax-roledesc", "stepper"),
        ("ax-disabled", ""),
        ("ax-selected", "true"),
    ];
    harness.element(root, "button", &states);
    let mut suppressed = states.to_vec();
    suppressed.push(("exposure", "suppress"));
    let quiet = harness.element(root, "button", &suppressed);
    harness.element(root, "div", &[("ax-selected", "false"), ("label", "Off")]);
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
    let tree = harness.tree.as_ref().expect("a tree");
    let quiet = tree
        .state()
        .node_by_tree_local_id(accesskit::NodeId(quiet.to_bits()), accesskit::TreeId::ROOT)
        .expect("a suppressed node stays in the tree");
    assert_eq!(quiet.role(), Role::GenericContainer);
    assert!(quiet.data().value().is_none() && quiet.data().role_description().is_none());
    assert!(!quiet.data().is_disabled() && quiet.data().is_selected().is_none());
}

#[test]
fn a_label_role_reads_its_label_as_its_value() {
    let mut harness = Harness::new();
    let root = harness.root;
    harness.element(root, "tag", &[("label", "Price")]);
    harness.element(root, "tag", &[("label", "Name"), ("ax-value", "Kept")]);
    harness.update();
    assert_eq!(
        harness.dump(),
        dedent(
            r#"
            Document focused
            +Label label="Price" value="Price"
            +Label label="Name" value="Kept"
            "#
        )
    );
}

#[test]
fn children_presentational_roles_hide_their_children_and_keep_their_names() {
    let mut harness = Harness::new();
    let root = harness.root;
    let button = harness.element(root, "button", &[]);
    let row = harness.element(button, "div", &[]);
    let caption = harness.element(row, "div", &[]);
    harness.text(caption, "Send");
    harness.element(row, "img", &[("label", "arrow")]);
    let image = harness.element(root, "img", &[("label", "Cat")]);
    let inner = harness.element(image, "button", &[("label", "Inside")]);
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
    let tree = harness.tree.as_ref().expect("a tree");
    let node = |id: NodeId| {
        tree.state()
            .node_by_tree_local_id(accesskit::NodeId(id.to_bits()), accesskit::TreeId::ROOT)
            .expect("a node")
    };
    assert_eq!(node(button).label().as_deref(), Some("Send arrow"));
    assert!(node(row).data().is_hidden());
    assert!(!node(caption).data().is_hidden());
    assert!(node(caption).is_hidden());
    assert!(node(inner).data().is_hidden());
}

#[test]
fn exposed_nodes_in_a_scroller_scroll_into_view() {
    let mut harness = Harness::new();
    let root = harness.root;
    harness.element(root, "button", &[("label", "Outside")]);
    let scroller = harness.element(root, "div", &[("class", "scroll")]);
    let item = harness.element(scroller, "div", &[("class", "tall")]);
    harness.element(item, "button", &[("label", "Deep")]);
    let note = harness.element(scroller, "div", &[("class", "tall")]);
    harness.text(note, "Note");
    harness.update();
    assert_eq!(
        harness.dump(),
        dedent(
            r#"
            Document focused
            +Button label="Outside" click
            +Button label="Deep" click scrolls-into-view
            +Label value="Note" scrolls-into-view
            "#
        )
    );
    let tree = harness.tree.as_ref().expect("a tree");
    let item = tree
        .state()
        .node_by_tree_local_id(accesskit::NodeId(item.to_bits()), accesskit::TreeId::ROOT)
        .expect("a node");
    assert!(!item.data().supports_action(Action::ScrollIntoView));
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
    let row = harness.element(root, "div", &[("class", "flex"), ("onactivate", "")]);
    let head = harness.text(row, "Loose");
    let button = harness.element(row, "button", &[("label", "Mid")]);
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

    let tree = harness.tree.as_ref().expect("a tree");
    let first = tree.state().root().children().next().expect("the row");
    let boxes: Vec<_> = first
        .children()
        .map(|child| NodeId::from_bits(child.locate().0.0).expect("a node id"))
        .collect();
    assert_eq!(boxes[1], button);
    assert_eq!(harness.doc.accessibility_element(boxes[0]), Some(row));
    assert_eq!(harness.doc.accessibility_element(button), Some(button));

    harness.doc.set_text_node_data(head, "Moved");
    assert_eq!(harness.changed(), vec![boxes[0]]);
}
