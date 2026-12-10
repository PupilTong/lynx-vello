//! The typed `DOM`, `CSS` and `Overlay` interface over a test document: each
//! public method, each DOM change event and each error a method answers.

use std::num::NonZeroU32;

use super::Error;
use super::css::{
    get_computed_style_for_node, get_inline_styles_for_node, get_matched_styles_for_node,
};
use super::dom::{DomAgent, Event, Node, get_box_model, get_node_for_location};
use super::overlay::{self, HighlightConfig, INSPECT_EVENTS, InspectMode, OverlayAgent};
use crate::observe::{Interest, NodeKind};
use crate::paint::highlight::NodeHighlight;
use crate::peniko::Color;
use crate::style::matched::MatchedDeclaration;
use crate::test_common::Doc;
use crate::tree::document::{Document, NodeId};
use crate::tree::shadow::ShadowRootMode;

const ONE: NonZeroU32 = NonZeroU32::MIN;
const ALL: NonZeroU32 = NonZeroU32::MAX;

const PAGE: &str = "page { display: flex; position: relative; width: 400px; height: 300px; }
    .box { position: absolute; left: 20px; top: 30px; width: 100px; height: 60px;
           box-sizing: border-box; padding: 5px 6px 7px 8px;
           border: 2px solid black; margin: 3px 4px 9px 10px; }";

#[derive(Debug, PartialEq, Eq)]
enum Seen {
    SetChildNodes(NodeId, Vec<NodeId>),
    AttributeModified(NodeId, String, String),
    AttributeRemoved(NodeId, String),
    CharacterDataModified(NodeId, String),
    ChildNodeCountUpdated(NodeId, usize),
    ChildNodeInserted(NodeId, Option<NodeId>, NodeId),
    ChildNodeRemoved(NodeId, NodeId),
    ShadowRootPushed(NodeId, NodeId),
}

fn seen(event: Event<'_>) -> Seen {
    match event {
        Event::SetChildNodes { parent_id, nodes } => {
            Seen::SetChildNodes(parent_id, nodes.iter().map(|node| node.node_id).collect())
        }
        Event::AttributeModified {
            node_id,
            name,
            value,
        } => Seen::AttributeModified(node_id, name.to_owned(), value.into_owned()),
        Event::AttributeRemoved { node_id, name } => {
            Seen::AttributeRemoved(node_id, name.to_owned())
        }
        Event::CharacterDataModified {
            node_id,
            character_data,
        } => Seen::CharacterDataModified(node_id, character_data.to_owned()),
        Event::ChildNodeCountUpdated {
            node_id,
            child_node_count,
        } => Seen::ChildNodeCountUpdated(node_id, child_node_count),
        Event::ChildNodeInserted {
            parent_node_id,
            previous_node_id,
            node,
        } => Seen::ChildNodeInserted(parent_node_id, previous_node_id, node.node_id),
        Event::ChildNodeRemoved {
            parent_node_id,
            node_id,
        } => Seen::ChildNodeRemoved(parent_node_id, node_id),
        Event::ShadowRootPushed { host_id, root } => Seen::ShadowRootPushed(host_id, root.node_id),
    }
}

fn recorded<R>(run: impl FnOnce(&mut dyn FnMut(Event<'_>)) -> R) -> (R, Vec<Seen>) {
    let mut events = Vec::new();
    let result = run(&mut |event| events.push(seen(event)));
    (result, events)
}

fn changes(agent: &mut DomAgent, document: &mut Document<()>) -> Vec<Seen> {
    recorded(|events| agent.document_changed(document, events)).1
}

fn text(doc: &mut Doc, parent: NodeId, data: &str) -> NodeId {
    let text = doc.dom.create_text_node(data, ());
    doc.dom.append_child(parent, text);
    text
}

fn child<'n, 'd>(node: &'n Node<'d>, at: usize) -> &'n Node<'d> {
    &node.children.as_ref().expect("the children were sent")[at]
}

fn whole(agent: &mut DomAgent, doc: &mut Doc) {
    let _ = agent.get_document(&mut doc.dom, ALL, true);
}

#[test]
fn error_texts_are_the_protocol_messages() {
    assert_eq!(
        Error::NodeNotFound.to_string(),
        "Could not find node with given id"
    );
    assert_eq!(
        Error::BackendNodeNotFound.to_string(),
        "No node found for given backend id"
    );
    assert_eq!(
        Error::DocumentNotRequested.to_string(),
        "Document needs to be requested first"
    );
    assert_eq!(
        Error::NoNodeAtLocation.to_string(),
        "No node found at given location"
    );
    assert_eq!(
        Error::NoBoxModel.to_string(),
        "Could not compute box model."
    );
    assert_eq!(Error::NotAnElement.to_string(), "Node is not an Element");
}

#[test]
fn get_document_describes_the_tree_to_the_depth_asked() {
    let mut doc = Doc::new();
    let a = doc.el(doc.root, "view[title=first][data-x=y]");
    let label = doc.el(a, "text");
    let data = text(&mut doc, label, "hello");
    doc.el(a, "view");
    let document = doc.dom.root_node().id();
    let mut agent = DomAgent::default();

    let root = agent.get_document(&mut doc.dom, ONE, false);
    assert_eq!(root.kind, NodeKind::Document);
    assert_eq!(root.node_name, "#document");
    assert_eq!(root.node_id, document);
    assert_eq!(root.parent_id, None);
    assert_eq!(root.child_node_count, Some(1));
    assert_eq!(root.attributes, None);
    let page = child(&root, 0);
    assert_eq!((page.kind, page.node_name), (NodeKind::Element, "page"));
    assert_eq!(page.parent_id, Some(root.node_id));
    assert_eq!(page.child_node_count, Some(1));
    assert_eq!(page.children, None);
    assert_eq!(page.attributes, Some(Vec::new()));

    let root = agent.get_document(&mut doc.dom, ALL, false);
    let a_node = child(child(&root, 0), 0);
    assert_eq!(a_node.node_id, a);
    assert_eq!(
        a_node.attributes,
        Some(vec![("title", "first".into()), ("data-x", "y".into())])
    );
    let text_node = child(child(a_node, 0), 0);
    assert_eq!(text_node.node_id, data);
    assert_eq!(
        (text_node.kind, text_node.node_name, text_node.node_value),
        (NodeKind::Text, "#text", "hello")
    );
    assert_eq!(text_node.child_node_count, None);
    assert_eq!(text_node.attributes, None);
    assert_eq!(child(a_node, 1).children, Some(Vec::new()));

    let two = NonZeroU32::new(2).unwrap();
    let root = agent.get_document(&mut doc.dom, two, false);
    let a_node = child(child(&root, 0), 0);
    assert_eq!(a_node.child_node_count, Some(2));
    assert_eq!(a_node.children, None);
}

#[test]
fn a_lone_text_child_is_sent_whatever_the_depth() {
    let mut doc = Doc::new();
    let label = doc.el(doc.root, "text");
    let data = text(&mut doc, label, "only");
    let mut agent = DomAgent::default();
    let root = agent.get_document(&mut doc.dom, NonZeroU32::new(2).unwrap(), false);
    let label_node = child(child(&root, 0), 0);
    assert_eq!(label_node.node_id, label);
    assert_eq!(child(label_node, 0).node_id, data);
}

#[test]
fn a_shadow_root_is_described_under_its_host_and_pierced_on_request() {
    let mut doc = Doc::new();
    let host = doc.el(doc.root, "view");
    let shadow = doc.dom.attach_shadow(host, ShadowRootMode::Closed);
    let inner = doc.el(shadow, "view");
    let mut agent = DomAgent::default();

    let root = agent.get_document(&mut doc.dom, NonZeroU32::new(2).unwrap(), false);
    let host_node = child(child(&root, 0), 0);
    let [shadow_node] = host_node.shadow_roots.as_slice() else {
        panic!("one shadow root: {host_node:?}");
    };
    assert_eq!(shadow_node.node_id, shadow);
    assert_eq!(shadow_node.kind, NodeKind::ShadowRoot);
    assert_eq!(shadow_node.node_name, "#document-fragment");
    assert_eq!(shadow_node.shadow_root_type, Some(ShadowRootMode::Closed));
    assert_eq!(shadow_node.attributes, None);
    assert_eq!(shadow_node.children, None);

    let root = agent.get_document(&mut doc.dom, ALL, true);
    let shadow_node = &child(child(&root, 0), 0).shadow_roots[0];
    assert_eq!(child(shadow_node, 0).node_id, inner);
}

#[test]
fn enable_and_disable_decide_whether_changes_are_found() {
    let mut doc = Doc::new();
    let mut agent = DomAgent::default();
    agent.enable();
    assert!(!agent.knows(doc.dom.root_node().id()));
    assert_eq!(
        recorded(|events| agent.push_nodes_by_backend_ids_to_frontend(&doc.dom, &[], events)).0,
        Err(Error::DocumentNotRequested)
    );

    whole(&mut agent, &mut doc);
    assert!(agent.knows(doc.root));
    agent.enable();
    assert!(agent.knows(doc.root), "enable keeps what was sent");

    agent.disable(Some(&mut doc.dom));
    assert!(!agent.knows(doc.root));
    doc.el(doc.root, "view");
    assert_eq!(changes(&mut agent, &mut doc.dom), Vec::new());
}

#[test]
fn request_child_nodes_sends_set_child_nodes() {
    let mut doc = Doc::new();
    let a = doc.el(doc.root, "view");
    let b = doc.el(a, "view");
    let c = doc.el(b, "view");
    let mut agent = DomAgent::default();
    let _ = agent.get_document(&mut doc.dom, ONE, false);

    let (answer, events) =
        recorded(|events| agent.request_child_nodes(&doc.dom, doc.root, ONE, false, events));
    assert_eq!(answer, Ok(()));
    assert_eq!(events, vec![Seen::SetChildNodes(doc.root, vec![a])]);

    let (answer, events) =
        recorded(|events| agent.request_child_nodes(&doc.dom, doc.root, ALL, false, events));
    assert_eq!(answer, Ok(()));
    assert_eq!(events, vec![Seen::SetChildNodes(a, vec![b])]);
    assert!(agent.knows(c));
}

#[test]
fn request_child_nodes_refuses_a_node_it_did_not_send() {
    let mut doc = Doc::new();
    let a = doc.el(doc.root, "view");
    let b = doc.el(a, "view");
    let mut agent = DomAgent::default();
    assert_eq!(
        recorded(|events| agent.request_child_nodes(&doc.dom, doc.root, ONE, false, events)).0,
        Err(Error::NodeNotFound)
    );
    let _ = agent.get_document(&mut doc.dom, ONE, false);
    assert_eq!(
        recorded(|events| agent.request_child_nodes(&doc.dom, b, ONE, false, events)).0,
        Err(Error::NodeNotFound)
    );

    whole(&mut agent, &mut doc);
    doc.dom.remove_element(a);
    assert_eq!(
        recorded(|events| agent.request_child_nodes(&doc.dom, a, ONE, false, events)),
        (Err(Error::NodeNotFound), Vec::new())
    );
}

#[test]
fn push_nodes_by_backend_ids_sends_the_path_top_down() {
    let mut doc = Doc::new();
    let a = doc.el(doc.root, "view");
    let b = doc.el(a, "view");
    let c = doc.el(b, "view");
    let detached = doc.el(doc.root, "view");
    doc.dom.remove_element(detached);
    let mut agent = DomAgent::default();
    let _ = agent.get_document(&mut doc.dom, ONE, false);

    let (answer, events) = recorded(|events| {
        agent.push_nodes_by_backend_ids_to_frontend(&doc.dom, &[c, detached, a], events)
    });
    assert_eq!(answer, Ok(vec![Some(c), None, Some(a)]));
    assert_eq!(
        events,
        vec![
            Seen::SetChildNodes(doc.root, vec![a]),
            Seen::SetChildNodes(a, vec![b]),
            Seen::SetChildNodes(b, vec![c]),
        ]
    );
}

#[test]
fn attribute_changes_are_modified_and_removed_events() {
    let mut doc = Doc::new();
    let a = doc.el(doc.root, "view[title=one][lang=en]");
    let mut agent = DomAgent::default();
    whole(&mut agent, &mut doc);

    doc.dom.set_attribute(a, "title", "two");
    doc.dom.remove_attribute(a, "lang");
    doc.dom.set_attribute(a, "role", "button");
    assert_eq!(
        changes(&mut agent, &mut doc.dom),
        vec![
            Seen::AttributeRemoved(a, "lang".to_owned()),
            Seen::AttributeModified(a, "title".to_owned(), "two".to_owned()),
            Seen::AttributeModified(a, "role".to_owned(), "button".to_owned()),
        ]
    );
    assert_eq!(changes(&mut agent, &mut doc.dom), Vec::new());
}

#[test]
fn a_text_change_is_character_data_modified() {
    let mut doc = Doc::new();
    let label = doc.el(doc.root, "text");
    let data = text(&mut doc, label, "before");
    let mut agent = DomAgent::default();
    whole(&mut agent, &mut doc);

    doc.dom.set_text_node_data(data, "after");
    assert_eq!(
        changes(&mut agent, &mut doc.dom),
        vec![Seen::CharacterDataModified(data, "after".to_owned())]
    );
}

#[test]
fn an_unsent_child_list_reports_its_count() {
    let mut doc = Doc::new();
    let a = doc.el(doc.root, "view");
    doc.el(a, "view");
    let mut agent = DomAgent::default();
    let _ = agent.get_document(&mut doc.dom, NonZeroU32::new(2).unwrap(), false);

    doc.el(a, "view");
    assert_eq!(
        changes(&mut agent, &mut doc.dom),
        vec![Seen::ChildNodeCountUpdated(a, 2)]
    );
}

#[test]
fn a_sent_child_list_reports_insertions_and_removals() {
    let mut doc = Doc::new();
    let a = doc.el(doc.root, "view");
    let b = doc.el(doc.root, "view");
    let c = doc.el(doc.root, "view");
    let mut agent = DomAgent::default();
    whole(&mut agent, &mut doc);

    doc.dom.remove_element(b);
    let d = doc.el(doc.root, "view");
    let first = doc.dom.create_element("view", ());
    doc.dom.insert_before(doc.root, first, Some(a));
    assert_eq!(
        changes(&mut agent, &mut doc.dom),
        vec![
            Seen::ChildNodeRemoved(doc.root, b),
            Seen::ChildNodeInserted(doc.root, None, first),
            Seen::ChildNodeInserted(doc.root, Some(c), d),
        ]
    );
    assert!(!agent.knows(b));

    doc.dom.insert_before(doc.root, c, Some(a));
    assert_eq!(
        changes(&mut agent, &mut doc.dom),
        vec![
            Seen::ChildNodeRemoved(doc.root, c),
            Seen::ChildNodeInserted(doc.root, Some(first), c),
        ]
    );
}

#[test]
fn an_attached_shadow_root_is_shadow_root_pushed() {
    let mut doc = Doc::new();
    let host = doc.el(doc.root, "view");
    let mut agent = DomAgent::default();
    whole(&mut agent, &mut doc);

    let shadow = doc.dom.attach_shadow(host, ShadowRootMode::Open);
    assert_eq!(
        changes(&mut agent, &mut doc.dom),
        vec![Seen::ShadowRootPushed(host, shadow)]
    );
    assert!(agent.knows(shadow));
}

#[test]
fn no_changes_are_found_before_the_document_is_requested() {
    let mut doc = Doc::new();
    let mut agent = DomAgent::default();
    agent.enable();
    doc.el(doc.root, "view");
    assert_eq!(changes(&mut agent, &mut doc.dom), Vec::new());
}

#[test]
fn the_comparison_visits_only_the_noted_nodes() {
    let mut doc = Doc::new();
    let a = doc.el(doc.root, "view");
    let b = doc.el(doc.root, "view");
    let mut agent = DomAgent::default();
    whole(&mut agent, &mut doc);

    doc.dom.set_attribute(a, "title", "one");
    assert_eq!(doc.dom.take_touched(), vec![a]);
    assert_eq!(changes(&mut agent, &mut doc.dom), Vec::new());

    doc.dom.set_attribute(b, "title", "two");
    assert_eq!(
        changes(&mut agent, &mut doc.dom),
        vec![Seen::AttributeModified(
            b,
            "title".to_owned(),
            "two".to_owned()
        )]
    );
}

#[test]
fn a_freed_child_is_child_node_removed() {
    let mut doc = Doc::new();
    let a = doc.el(doc.root, "view");
    let b = doc.el(a, "view");
    let label = doc.el(doc.root, "text");
    let data = text(&mut doc, label, "x");
    let mut agent = DomAgent::default();
    whole(&mut agent, &mut doc);

    let _ = doc.dom.drop_subtree(a);
    assert_eq!(
        changes(&mut agent, &mut doc.dom),
        vec![Seen::ChildNodeRemoved(doc.root, a)]
    );
    assert!(!agent.knows(a));
    assert!(!agent.knows(b));

    doc.dom.drop_element(label);
    assert_eq!(
        changes(&mut agent, &mut doc.dom),
        vec![Seen::ChildNodeRemoved(doc.root, label)]
    );
    assert!(!agent.knows(data));
}

#[test]
fn class_list_and_declaration_writes_are_attribute_modified() {
    let mut doc = Doc::new();
    let a = doc.el(doc.root, "view");
    let mut agent = DomAgent::default();
    whole(&mut agent, &mut doc);

    doc.dom.add_class(a, "big");
    doc.dom.set_inline_style_property(a, "width", "1px");
    let style = doc
        .dom
        .get(a)
        .and_then(|node| node.attribute("style"))
        .expect("a style attribute")
        .into_owned();
    assert_eq!(
        changes(&mut agent, &mut doc.dom),
        vec![
            Seen::AttributeModified(a, "class".to_owned(), "big".to_owned()),
            Seen::AttributeModified(a, "style".to_owned(), style),
        ]
    );
}

#[test]
fn a_change_inside_a_shadow_tree_is_found() {
    let mut doc = Doc::new();
    let host = doc.el(doc.root, "view");
    let shadow = doc.dom.attach_shadow(host, ShadowRootMode::Open);
    let inner = doc.el(shadow, "view");
    let mut agent = DomAgent::default();
    whole(&mut agent, &mut doc);
    assert!(agent.knows(inner));

    doc.dom.set_attribute(inner, "title", "inside");
    let added = doc.el(shadow, "view");
    assert_eq!(
        changes(&mut agent, &mut doc.dom),
        vec![
            Seen::AttributeModified(inner, "title".to_owned(), "inside".to_owned()),
            Seen::ChildNodeInserted(shadow, Some(inner), added),
        ]
    );
}

#[test]
fn nothing_is_noted_before_get_document_or_after_disable() {
    let mut doc = Doc::new();
    let a = doc.el(doc.root, "view");
    doc.dom.set_attribute(a, "title", "one");
    assert_eq!(doc.dom.take_touched(), Vec::new());

    let mut agent = DomAgent::default();
    whole(&mut agent, &mut doc);
    doc.dom.set_attribute(a, "title", "two");
    agent.disable(Some(&mut doc.dom));
    assert_eq!(doc.dom.take_touched(), Vec::new());
    doc.dom.set_attribute(a, "title", "three");
    doc.el(a, "view");
    assert_eq!(doc.dom.take_touched(), Vec::new());
}

#[test]
fn the_record_and_the_observation_are_independent() {
    let mut doc = Doc::new();
    let a = doc.el(doc.root, "view");
    let b = doc.el(doc.root, "view");
    let mut agent = DomAgent::default();
    whole(&mut agent, &mut doc);

    doc.dom.set_attribute(a, "title", "one");
    assert!(!doc.dom.is_observed());
    assert!(doc.dom.take_operations().is_none());

    doc.dom.observe(Interest::new().with_all_attributes());
    assert!(doc.dom.take_operations().is_some());
    doc.dom.set_attribute(b, "title", "two");
    assert!(doc.dom.take_operations().is_some());
    doc.dom.unobserve();
    assert_eq!(doc.dom.take_touched(), vec![a, b]);
}

#[test]
fn several_writes_to_one_node_give_one_event_per_attribute() {
    let mut doc = Doc::new();
    let a = doc.el(doc.root, "view[title=zero]");
    let mut agent = DomAgent::default();
    whole(&mut agent, &mut doc);

    doc.dom.set_attribute(a, "title", "one");
    doc.dom.set_attribute(a, "lang", "en");
    doc.dom.set_attribute(a, "title", "two");
    doc.dom.set_attribute(a, "lang", "fr");
    doc.dom.set_attribute(a, "title", "three");
    assert_eq!(
        changes(&mut agent, &mut doc.dom),
        vec![
            Seen::AttributeModified(a, "title".to_owned(), "three".to_owned()),
            Seen::AttributeModified(a, "lang".to_owned(), "fr".to_owned()),
        ]
    );
}

#[test]
fn box_model_quads_follow_the_border_padding_and_margin_edges() {
    let mut doc = Doc::with_css(PAGE);
    let target = doc.el(doc.root, "view.box");
    let label = doc.el(doc.root, "view");
    let data = text(&mut doc, label, "x");
    doc.flush();

    let model = get_box_model(&doc.dom, target).expect("a laid-out box");
    assert_eq!(
        model.border,
        [30.0, 33.0, 130.0, 33.0, 130.0, 93.0, 30.0, 93.0]
    );
    assert_eq!(
        model.padding,
        [32.0, 35.0, 128.0, 35.0, 128.0, 91.0, 32.0, 91.0]
    );
    assert_eq!(
        model.content,
        [40.0, 40.0, 122.0, 40.0, 122.0, 84.0, 40.0, 84.0]
    );
    assert_eq!(
        model.margin,
        [20.0, 30.0, 134.0, 30.0, 134.0, 102.0, 20.0, 102.0]
    );
    assert_eq!((model.width, model.height), (100, 60));

    assert_eq!(get_box_model(&doc.dom, data), Err(Error::NoBoxModel));
    doc.dom.remove_element(target);
    assert_eq!(get_box_model(&doc.dom, target), Err(Error::NodeNotFound));
}

#[test]
fn node_for_location_answers_the_frontmost_element() {
    let mut doc = Doc::with_css(PAGE);
    let target = doc.el(doc.root, "view.box");
    doc.flush();
    doc.dom.render();

    assert_eq!(get_node_for_location(&doc.dom, 60.0, 60.0), Ok(target));
    assert_eq!(get_node_for_location(&doc.dom, 300.0, 200.0), Ok(doc.root));
    assert_eq!(
        get_node_for_location(&doc.dom, 5000.0, 5000.0),
        Err(Error::NoNodeAtLocation)
    );
}

#[test]
fn computed_style_lists_the_resolved_longhands() {
    let mut doc = Doc::with_css(PAGE);
    let target = doc.el(doc.root, "view.box");
    let label = doc.el(doc.root, "view");
    let data = text(&mut doc, label, "x");
    doc.flush();

    let entries = get_computed_style_for_node(&doc.dom, target).expect("an element");
    assert!(entries.contains(&("width".to_owned(), "100px".to_owned())));
    assert_eq!(
        get_computed_style_for_node(&doc.dom, data),
        Err(Error::NotAnElement)
    );
    doc.dom.remove_element(target);
    assert_eq!(
        get_computed_style_for_node(&doc.dom, target),
        Err(Error::NodeNotFound)
    );
}

#[test]
fn inline_styles_are_the_style_attribute_declarations() {
    let mut doc = Doc::new();
    let target = doc.el(doc.root, "view[style=\"height: 5px\"]");
    let label = doc.el(doc.root, "view");
    let data = text(&mut doc, label, "x");
    doc.flush();

    let matched = get_inline_styles_for_node(&doc.dom, target)
        .expect("an element")
        .expect("a styled element");
    assert_eq!(
        matched.inline,
        Some(vec![MatchedDeclaration {
            name: "height".to_owned(),
            value: "5px".to_owned(),
            important: false,
        }])
    );
    assert_eq!(
        get_inline_styles_for_node(&doc.dom, data),
        Err(Error::NotAnElement)
    );
    doc.dom.remove_element(target);
    assert_eq!(
        get_inline_styles_for_node(&doc.dom, target),
        Err(Error::NodeNotFound)
    );
}

#[test]
fn matched_styles_list_the_ancestor_elements_nearest_first() {
    let mut doc = Doc::with_css(".outer { color: red; } .inner { width: 1px; }");
    let outer = doc.el(doc.root, "view.outer");
    let inner = doc.el(outer, "view.inner");
    let data = text(&mut doc, inner, "x");
    doc.flush();

    let matched = get_matched_styles_for_node(&doc.dom, inner).expect("an element");
    assert_eq!(matched.element, doc.dom.matched_styles(inner));
    assert_eq!(
        matched.inherited,
        vec![
            doc.dom.matched_styles(outer),
            doc.dom.matched_styles(doc.root)
        ]
    );
    assert!(
        matched.inherited[0]
            .as_ref()
            .is_some_and(|outer| outer.rules[0].selectors[0].text == ".outer")
    );
    assert_eq!(
        get_matched_styles_for_node(&doc.dom, data),
        Err(Error::NotAnElement)
    );
    doc.dom.remove_element(outer);
    assert_eq!(
        get_matched_styles_for_node(&doc.dom, inner),
        Err(Error::NodeNotFound)
    );
}

fn config() -> HighlightConfig {
    HighlightConfig {
        content_color: Color::from_rgba8(0, 0, 255, 128),
        padding_color: Color::from_rgba8(0, 255, 0, 128),
        border_color: Color::from_rgba8(255, 255, 0, 128),
        margin_color: Color::TRANSPARENT,
    }
}

fn highlighted(node: NodeId) -> NodeHighlight {
    let config = config();
    NodeHighlight {
        node,
        content: config.content_color,
        padding: config.padding_color,
        border: config.border_color,
        margin: config.margin_color,
    }
}

#[test]
fn a_default_highlight_config_is_transparent() {
    let config = HighlightConfig::default();
    for color in [
        config.content_color,
        config.padding_color,
        config.border_color,
        config.margin_color,
    ] {
        assert_eq!(color, Color::TRANSPARENT);
    }
}

#[test]
fn highlight_node_sets_and_hide_highlight_clears_the_highlight() {
    let mut doc = Doc::new();
    let target = doc.el(doc.root, "view");

    assert_eq!(
        overlay::highlight_node(&mut doc.dom, target, config()),
        Ok(())
    );
    assert_eq!(doc.dom.node_highlight, Some(highlighted(target)));
    overlay::hide_highlight(&mut doc.dom);
    assert_eq!(doc.dom.node_highlight, None);
}

#[test]
fn highlight_node_refuses_a_node_not_in_the_document() {
    let mut doc = Doc::new();
    let absent = NodeId::from_bits((1 << 40) | 3).unwrap();
    assert_eq!(
        overlay::highlight_node(&mut doc.dom, absent, config()),
        Err(Error::NodeNotFound)
    );
    assert_eq!(doc.dom.node_highlight, None);
}

#[test]
fn set_inspect_mode_turns_inspecting_on_and_off() {
    let mut doc = Doc::new();
    let target = doc.el(doc.root, "view");
    let mut agent = OverlayAgent::default();
    assert!(!agent.is_inspecting());

    agent.set_inspect_mode(
        None::<&mut Document<()>>,
        InspectMode::SearchForNode,
        config(),
    );
    assert!(agent.is_inspecting());
    agent.set_inspect_mode(
        Some(&mut doc.dom),
        InspectMode::SearchForUaShadowDom,
        config(),
    );
    assert!(agent.is_inspecting());

    let _ = agent.input_event(Some(&mut doc.dom), target, "pointermove");
    assert_eq!(doc.dom.node_highlight, Some(highlighted(target)));
    agent.set_inspect_mode(Some(&mut doc.dom), InspectMode::None, config());
    assert!(!agent.is_inspecting());
    assert_eq!(doc.dom.node_highlight, None);

    overlay::highlight_node(&mut doc.dom, target, config()).unwrap();
    agent.set_inspect_mode(Some(&mut doc.dom), InspectMode::None, config());
    assert_eq!(
        doc.dom.node_highlight,
        Some(highlighted(target)),
        "leaving a mode that was off keeps the highlight"
    );
}

#[test]
fn input_event_is_taken_only_while_inspecting() {
    let mut doc = Doc::new();
    let target = doc.el(doc.root, "view");
    let mut agent = OverlayAgent::default();
    for name in INSPECT_EVENTS {
        assert_eq!(
            agent.input_event(Some(&mut doc.dom), target, name),
            (false, None)
        );
    }

    agent.set_inspect_mode(Some(&mut doc.dom), InspectMode::SearchForNode, config());
    assert_eq!(
        agent.input_event(Some(&mut doc.dom), target, "pointerdown"),
        (true, None)
    );
    assert_eq!(doc.dom.node_highlight, Some(highlighted(target)));
    assert_eq!(
        agent.input_event(Some(&mut doc.dom), doc.root, "pointermove"),
        (true, None)
    );
    assert_eq!(doc.dom.node_highlight, Some(highlighted(doc.root)));
    assert_eq!(
        agent.input_event(Some(&mut doc.dom), target, "pointerup"),
        (
            true,
            Some(overlay::Event::InspectNodeRequested {
                backend_node_id: target
            })
        )
    );
    assert_eq!(
        agent.input_event(Some(&mut doc.dom), target, "tap"),
        (true, None)
    );
    assert_eq!(
        agent.input_event(None::<&mut Document<()>>, target, "pointerdown"),
        (true, None)
    );
}

#[test]
fn disable_ends_inspect_mode_and_clears_the_highlight() {
    let mut doc = Doc::new();
    let target = doc.el(doc.root, "view");
    let mut agent = OverlayAgent::default();
    agent.set_inspect_mode(Some(&mut doc.dom), InspectMode::SearchForNode, config());
    overlay::highlight_node(&mut doc.dom, target, config()).unwrap();

    agent.disable(Some(&mut doc.dom));
    assert!(!agent.is_inspecting());
    assert_eq!(doc.dom.node_highlight, None);

    agent.set_inspect_mode(
        None::<&mut Document<()>>,
        InspectMode::SearchForNode,
        config(),
    );
    agent.disable(None::<&mut Document<()>>);
    assert!(!agent.is_inspecting());
}
