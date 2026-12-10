//! Each funnel's operation and the filters around it, the order of batches
//! and the mirror's refusals, then mirror equivalence: a mirror kept up to
//! date from operations equals one built from a fresh snapshot, and both match
//! the document read directly, after every step of the scenarios and of a
//! seeded random mutation sequence. The fresh snapshot is built directly, so
//! comparing with it leaves the observation under test where it was.

use std::sync::Arc;

use stylo_dom::ElementState;

use super::*;
use crate::event::listeners::{ListenerKey, ListenerKinds};
use crate::test_common::Doc;
use crate::tree::custom::CustomElement;
use crate::tree::shadow::ShadowRootMode;

const ATTRIBUTES: [&str; 6] = ["title", "class", "id", "style", "slot", "contenteditable"];
const LISTENERS: [&str; 2] = ["tap", "scroll"];
const STATE: ElementState = ElementState::FOCUS.union(ElementState::HOVER);

fn interest() -> Interest {
    Interest::new()
        .with_attributes(ATTRIBUTES)
        .with_listeners(LISTENERS)
        .with_state(STATE)
}

fn ops(document: &mut Document<()>) -> Vec<Op> {
    document.take_operations().map_or_else(Vec::new, |batch| {
        assert!(!batch.is_snapshot(), "an increment, not a snapshot");
        assert!(!batch.is_empty(), "a returned batch is never empty");
        batch.ops
    })
}

fn take_snapshot(document: &mut Document<()>) -> Operations {
    let batch = document
        .take_operations()
        .expect("an observed document owes its snapshot");
    assert!(batch.is_snapshot(), "the first batch is the snapshot");
    batch
}

fn fresh_mirror(document: &Document<()>) -> Mirror {
    let mut mirror = Mirror::new();
    mirror
        .apply(Operations {
            observation: 0,
            sequence: 0,
            ops: document.build_snapshot(),
        })
        .expect("a snapshot is always accepted");
    mirror
}

fn increment(document: &mut Document<()>) -> Operations {
    let batch = document
        .take_operations()
        .expect("the document recorded something");
    assert!(!batch.is_snapshot());
    batch
}

fn tag(name: &str) -> Kind {
    Kind::Element {
        tag: LocalName::from(name),
        svg: false,
    }
}

fn set(node: NodeId, name: &str, value: &str) -> Op {
    Op::SetAttribute {
        node,
        name: LocalName::from(name),
        value: AttrText::from_str(value),
    }
}

fn listener(node: NodeId, name: &str, listening: bool) -> Op {
    Op::Listener {
        node,
        name: Arc::from(name),
        listening,
    }
}

fn observed() -> Doc {
    let mut doc = Doc::new();
    doc.dom.observe(interest());
    assert!(doc.dom.is_observed());
    take_snapshot(&mut doc.dom);
    doc
}

struct Watch {
    mirror: Mirror,
    interest: Interest,
}

impl Watch {
    fn attach(document: &mut Document<()>, interest: Interest) -> Self {
        document.observe(interest.clone());
        let mut mirror = Mirror::new();
        mirror
            .apply(take_snapshot(document))
            .expect("a snapshot is always accepted");
        let watch = Self { mirror, interest };
        watch.assert_matches(document);
        watch
    }

    fn check(&mut self, document: &mut Document<()>) {
        if let Some(batch) = document.take_operations() {
            assert!(!batch.is_snapshot());
            self.mirror
                .apply(batch)
                .expect("the next batch continues the mirror");
        }
        let fresh = fresh_mirror(document);
        assert_eq!(
            self.mirror, fresh,
            "applied operations and a fresh snapshot differ"
        );
        self.assert_matches(document);
    }

    fn assert_matches(&self, document: &Document<()>) {
        let tree = document.arenas();
        let mut count = 0;
        for (key, node) in tree.nodes() {
            if node.id().arena_key() != key || node.is_generated_box() {
                continue;
            }
            count += 1;
            let id = node.id();
            let mirrored = self.mirror.get(id).expect("every DOM node is mirrored");
            let kind = if node.is_document() {
                NodeKind::Document
            } else if node.is_shadow_root() {
                NodeKind::ShadowRoot
            } else if node.is_text_node() {
                NodeKind::Text
            } else {
                NodeKind::Element
            };
            assert_eq!(mirrored.kind(), kind);
            assert_eq!(mirrored.tag(), node.tag_name());
            assert_eq!(mirrored.is_svg_element(), node.is_svg_element());
            assert_eq!(mirrored.parent(), node.parent_id(), "parent of {id}");
            assert_eq!(mirrored.children(), node.child_ids(), "children of {id}");
            assert_eq!(mirrored.shadow_root(), node.shadow_root_id());
            assert_eq!(mirrored.text(), node.text());
            assert_eq!(
                mirrored.state(),
                node.element_state() & self.interest.state_mask()
            );
            let mut expected: Vec<(String, String)> = node
                .attributes()
                .filter(|(name, _)| self.interest.wants_attribute(&LocalName::from(*name)))
                .map(|(name, value)| (name.to_owned(), value.into_owned()))
                .collect();
            let mut actual: Vec<(String, String)> = mirrored
                .attributes()
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .collect();
            expected.sort();
            actual.sort();
            assert_eq!(actual, expected, "attributes of {id}");
            for name in LISTENERS {
                assert_eq!(
                    mirrored.has_listener(name),
                    self.interest.wants_listener(name) && document.has_listener(id, name),
                    "listener {name} on {id}"
                );
            }
        }
        assert_eq!(self.mirror.len(), count, "the mirror holds no freed node");
    }
}

#[test]
fn creation_records_the_kind_text_and_interesting_state() {
    let mut doc = observed();
    let element = doc.dom.create_element("view", ());
    let svg = doc.dom.create_svg_element("path", ());
    let text = doc.dom.create_text_node("hi", ());
    let empty = doc.dom.create_text_node("", ());
    assert_eq!(
        ops(&mut doc.dom),
        vec![
            Op::Create {
                node: element,
                kind: tag("view")
            },
            Op::Create {
                node: svg,
                kind: Kind::Element {
                    tag: LocalName::from("path"),
                    svg: true
                }
            },
            Op::Create {
                node: text,
                kind: Kind::Text
            },
            Op::SetText {
                node: text,
                text: "hi".into()
            },
            Op::Create {
                node: empty,
                kind: Kind::Text
            },
        ]
    );

    doc.dom
        .observe(Interest::new().with_state(ElementState::DEFINED));
    take_snapshot(&mut doc.dom);
    let defined = doc.dom.create_element("view", ());
    assert_eq!(
        ops(&mut doc.dom),
        vec![
            Op::Create {
                node: defined,
                kind: tag("view")
            },
            Op::State {
                node: defined,
                state: ElementState::DEFINED
            },
        ]
    );
}

#[test]
fn links_and_frees_record_insert_remove_and_destroy() {
    let mut doc = observed();
    let root = doc.root;
    let first = doc.dom.create_element("view", ());
    let second = doc.dom.create_element("view", ());
    ops(&mut doc.dom);
    doc.dom.append_child(root, first);
    doc.dom.insert_before(root, second, Some(first));
    doc.dom.append_child(second, first);
    assert_eq!(
        ops(&mut doc.dom),
        vec![
            Op::Insert {
                parent: root,
                index: 0,
                child: first
            },
            Op::Insert {
                parent: root,
                index: 0,
                child: second
            },
            Op::Remove {
                parent: root,
                child: first
            },
            Op::Insert {
                parent: second,
                index: 0,
                child: first
            },
        ]
    );
    let text = doc.dom.create_text_node("t", ());
    doc.dom.append_child(first, text);
    ops(&mut doc.dom);
    doc.dom.drop_element(second);
    assert_eq!(
        ops(&mut doc.dom),
        vec![
            Op::Remove {
                parent: root,
                child: second
            },
            Op::Remove {
                parent: second,
                child: first
            },
            Op::Destroy { node: second },
        ]
    );
    doc.dom.drop_subtree(first);
    assert_eq!(
        ops(&mut doc.dom),
        vec![Op::Destroy { node: first }, Op::Destroy { node: text }]
    );
}

#[test]
fn attaching_a_shadow_root_records_its_creation_and_the_link() {
    let mut doc = observed();
    let host = doc.el(doc.root, "view");
    ops(&mut doc.dom);
    let root = doc.dom.attach_shadow(host, ShadowRootMode::Open);
    assert_eq!(
        ops(&mut doc.dom),
        vec![
            Op::Create {
                node: root,
                kind: Kind::ShadowRoot
            },
            Op::AttachShadow { host, root },
        ]
    );
}

#[test]
fn attributes_record_only_names_of_interest() {
    let mut doc = observed();
    let element = doc.el(doc.root, "view");
    ops(&mut doc.dom);
    doc.dom
        .set_attribute(element, "title", "a long title with spaces");
    doc.dom.set_attribute(element, "data-x", "1");
    doc.dom.set_id_attribute(element, Some("main"));
    doc.dom.remove_attribute(element, "data-x");
    doc.dom.remove_attribute(element, "title");
    assert_eq!(
        ops(&mut doc.dom),
        vec![
            set(element, "title", "a long title with spaces"),
            set(element, "id", "main"),
            Op::RemoveAttribute {
                node: element,
                name: LocalName::from("title")
            },
        ]
    );
    doc.dom.observe(Interest::new().with_all_attributes());
    take_snapshot(&mut doc.dom);
    doc.dom.set_attribute(element, "data-x", "2");
    assert_eq!(ops(&mut doc.dom), vec![set(element, "data-x", "2")]);
}

#[test]
fn class_and_style_record_the_text_a_read_returns_once_per_batch() {
    let mut doc = observed();
    let element = doc.el(doc.root, "view");
    ops(&mut doc.dom);
    doc.dom.set_classes(element, "a b");
    doc.dom.add_class(element, "c");
    doc.dom.remove_class(element, "a");
    doc.dom.set_inline_style_property(element, "width", "10px");
    doc.dom.set_inline_style_property(element, "height", "20px");
    assert_eq!(
        ops(&mut doc.dom),
        vec![
            set(element, "class", "b c"),
            set(element, "style", "width: 10px; height: 20px;"),
        ]
    );
    doc.dom.set_classes(element, "  spaced  out ");
    doc.dom.set_inline_style(element, "color: red");
    assert_eq!(
        ops(&mut doc.dom),
        vec![
            set(element, "class", "  spaced  out "),
            set(element, "style", "color: red"),
        ]
    );
    doc.dom.remove_attribute(element, "class");
    doc.dom.remove_attribute(element, "style");
    assert_eq!(
        ops(&mut doc.dom),
        vec![
            Op::RemoveAttribute {
                node: element,
                name: LocalName::from("class")
            },
            Op::RemoveAttribute {
                node: element,
                name: LocalName::from("style")
            },
        ]
    );
    doc.dom.add_class(element, "late");
    doc.dom.drop_element(element);
    assert_eq!(
        ops(&mut doc.dom),
        vec![
            Op::Remove {
                parent: doc.root,
                child: element
            },
            Op::Destroy { node: element },
        ],
        "a derived write on a node freed in the same batch is not read"
    );
}

#[test]
fn text_writes_record_the_new_text() {
    let mut doc = observed();
    let text = doc.dom.create_text_node("one", ());
    ops(&mut doc.dom);
    doc.dom.set_text_node_data(text, "two");
    assert_eq!(
        ops(&mut doc.dom),
        vec![Op::SetText {
            node: text,
            text: "two".into()
        }]
    );
}

#[test]
fn listeners_record_only_transitions_through_zero_on_a_node() {
    let mut doc = observed();
    let element = doc.el(doc.root, "view");
    let other = doc.el(doc.root, "view");
    ops(&mut doc.dom);
    let bubble = ListenerKinds::PATH_BUBBLE;
    doc.dom.add_listener(element, "tap", bubble, ListenerKey(1));
    doc.dom.add_listener(element, "tap", bubble, ListenerKey(2));
    doc.dom.add_listener(other, "tap", bubble, ListenerKey(1));
    doc.dom
        .add_listener(element, "touchstart", bubble, ListenerKey(1));
    assert_eq!(
        ops(&mut doc.dom),
        vec![listener(element, "tap", true), listener(other, "tap", true)]
    );
    doc.dom.remove_listener(element, "tap", ListenerKey(1));
    assert_eq!(ops(&mut doc.dom), vec![]);
    doc.dom.remove_listener(element, "tap", ListenerKey(2));
    doc.dom
        .remove_listener(element, "touchstart", ListenerKey(1));
    assert_eq!(ops(&mut doc.dom), vec![listener(element, "tap", false)]);

    doc.dom.add_listener(element, "tap", bubble, ListenerKey(3));
    doc.dom
        .add_listener(element, "scroll", bubble, ListenerKey(3));
    doc.dom.add_listener(other, "tap", bubble, ListenerKey(3));
    ops(&mut doc.dom);
    doc.dom.remove_listeners_of(ListenerKey(3));
    let mut removed = ops(&mut doc.dom);
    removed.sort_by_key(|op| match op {
        Op::Listener { node, name, .. } => (node.to_bits(), name.to_string()),
        _ => unreachable!(),
    });
    let mut expected = vec![
        listener(element, "tap", false),
        listener(element, "scroll", false),
    ];
    expected.sort_by_key(|op| match op {
        Op::Listener { node, name, .. } => (node.to_bits(), name.to_string()),
        _ => unreachable!(),
    });
    assert_eq!(removed, expected, "`other` still holds key 1");

    doc.dom.drop_element(other);
    assert_eq!(
        ops(&mut doc.dom),
        vec![
            Op::Remove {
                parent: doc.root,
                child: other
            },
            Op::Destroy { node: other },
        ],
        "a freed node's listeners leave with its Destroy"
    );
}

#[test]
fn element_state_is_masked_by_the_interest() {
    let mut doc = observed();
    let element = doc.el(doc.root, "view");
    ops(&mut doc.dom);
    doc.dom.add_element_state(element, ElementState::FOCUS);
    doc.dom.add_element_state(element, ElementState::CHECKED);
    doc.dom.add_element_state(element, ElementState::HOVER);
    doc.dom.remove_element_state(element, ElementState::FOCUS);
    assert_eq!(
        ops(&mut doc.dom),
        vec![
            Op::State {
                node: element,
                state: ElementState::FOCUS
            },
            Op::State {
                node: element,
                state: ElementState::FOCUS | ElementState::HOVER
            },
            Op::State {
                node: element,
                state: ElementState::HOVER
            },
        ]
    );
}

#[test]
fn anonymous_boxes_and_backdrops_record_nothing() {
    let mut doc = Doc::with_css("page { display: flex; } view { display: block; }");
    doc.dom.observe(interest());
    let root = doc.root;
    let text = doc.dom.create_text_node("loose", ());
    doc.dom.append_child(root, text);
    doc.el(root, "view");
    take_snapshot(&mut doc.dom);
    doc.flush();
    assert!(
        doc.dom
            .arenas()
            .nodes()
            .iter()
            .any(|(_, node)| node.is_anonymous_box()),
        "the flush made an anonymous box"
    );
    assert_eq!(
        ops(&mut doc.dom),
        vec![],
        "the box's creation is not recorded"
    );
    doc.dom.set_text_node_data(text, "changed");
    doc.dom.drop_element(text);
    doc.flush();
    assert_eq!(
        ops(&mut doc.dom),
        vec![
            Op::SetText {
                node: text,
                text: "changed".into()
            },
            Op::Remove {
                parent: root,
                child: text
            },
            Op::Destroy { node: text },
        ],
        "the box's free is not recorded"
    );

    let dialog = doc.el(root, "view");
    ops(&mut doc.dom);
    doc.dom.add_to_top_layer(dialog, true);
    doc.flush();
    assert!(
        doc.dom
            .arenas()
            .nodes()
            .iter()
            .any(|(_, node)| node.is_backdrop_node())
    );
    assert_eq!(ops(&mut doc.dom), vec![]);
    let mut watch = Watch::attach(&mut doc.dom, interest());
    doc.dom.remove_from_top_layer(dialog);
    doc.flush();
    assert_eq!(doc.dom.take_operations(), None);
    watch.check(&mut doc.dom);
}

#[test]
fn an_unobserved_document_records_nothing() {
    let mut doc = Doc::new();
    assert!(!doc.dom.is_observed());
    let element = doc.el(doc.root, "view");
    doc.dom.set_attribute(element, "title", "x");
    doc.dom.add_class(element, "a");
    doc.dom
        .add_listener(element, "tap", ListenerKinds::PATH_BUBBLE, ListenerKey(1));
    doc.dom.add_element_state(element, ElementState::FOCUS);
    doc.dom.drop_element(element);
    assert_eq!(doc.dom.take_operations(), None);

    doc.dom.observe(interest());
    doc.dom.unobserve();
    doc.el(doc.root, "view");
    assert_eq!(doc.dom.take_operations(), None);
}

#[test]
fn observation_adds_no_per_node_state() {
    #[cfg(target_pointer_width = "64")]
    assert_eq!(size_of::<Node<()>>(), NODE_SIZE);
    assert_eq!(size_of::<Option<Box<Observation>>>(), size_of::<usize>());
}

#[cfg(target_pointer_width = "64")]
const NODE_SIZE: usize = 232;

#[test]
fn operations_and_mirrors_cross_threads() {
    fn send<S: Send>() {}
    send::<Operations>();
    send::<Mirror>();
}

fn creations_of(batch: &Operations, id: NodeId) -> usize {
    batch
        .ops
        .iter()
        .filter(|op| matches!(op, Op::Create { node, .. } if *node == id))
        .count()
}

#[test]
fn the_first_take_is_the_snapshot_and_later_takes_are_increments() {
    let mut doc = Doc::new();
    doc.dom.observe(interest());
    let element = doc.el(doc.root, "view");
    let snapshot = take_snapshot(&mut doc.dom);
    assert_eq!(snapshot.sequence, 0);
    assert_eq!(
        creations_of(&snapshot, element),
        1,
        "the log before the snapshot is not delivered beside it"
    );
    assert_eq!(doc.dom.take_operations(), None);
    let mut mirror = Mirror::new();
    mirror.apply(snapshot).unwrap();

    doc.dom.set_attribute(element, "title", "a");
    let first = increment(&mut doc.dom);
    assert_eq!(first.sequence, 1);
    assert_eq!(doc.dom.take_operations(), None);
    doc.dom.set_attribute(element, "title", "b");
    let second = increment(&mut doc.dom);
    assert_eq!(
        second.sequence, 2,
        "a take that returned None used no number"
    );
    assert_eq!(first.observation, second.observation);
    mirror.apply(first).unwrap();
    mirror.apply(second).unwrap();
    assert_eq!(
        mirror.get(element).and_then(|node| node.attribute("title")),
        Some("b")
    );
    assert_eq!(mirror, fresh_mirror(&doc.dom));
}

#[test]
fn observing_again_makes_the_next_take_a_snapshot() {
    let mut doc = Doc::new();
    doc.dom.observe(interest());
    let first = take_snapshot(&mut doc.dom);
    let element = doc.el(doc.root, "view");
    doc.dom.set_attribute(element, "title", "logged");
    doc.dom.observe(interest());
    let second = take_snapshot(&mut doc.dom);
    assert_ne!(first.observation, second.observation);
    assert_eq!(creations_of(&second, element), 1);
    assert_eq!(
        second
            .ops
            .iter()
            .filter(|op| matches!(op, Op::SetAttribute { node, .. } if *node == element))
            .count(),
        1,
        "what was logged before observing again is not delivered"
    );
    assert_eq!(doc.dom.take_operations(), None);
}

#[test]
fn observation_numbers_differ_between_documents() {
    let mut one = Doc::new();
    let mut two = Doc::new();
    one.dom.observe(interest());
    two.dom.observe(interest());
    assert_ne!(
        take_snapshot(&mut one.dom).observation,
        take_snapshot(&mut two.dom).observation
    );
}

#[test]
fn a_new_mirror_refuses_an_increment() {
    let mut doc = observed();
    doc.el(doc.root, "view");
    let mut mirror = Mirror::new();
    assert_eq!(
        mirror.apply(increment(&mut doc.dom)),
        Err(MirrorError::NotContinuous)
    );
    assert_eq!(mirror, Mirror::new());
    assert!(mirror.is_empty());
}

#[test]
fn a_mirror_refuses_a_batch_after_a_skipped_one() {
    let mut doc = Doc::new();
    let mut watch = Watch::attach(&mut doc.dom, interest());
    let element = doc.el(doc.root, "view");
    watch.check(&mut doc.dom);
    doc.dom.set_attribute(element, "title", "skipped");
    increment(&mut doc.dom);
    doc.dom.set_attribute(element, "id", "late");
    let before = watch.mirror.clone();
    assert_eq!(
        watch.mirror.apply(increment(&mut doc.dom)),
        Err(MirrorError::NotContinuous)
    );
    assert_eq!(watch.mirror, before);
}

#[test]
fn a_mirror_refuses_an_increment_of_another_observation() {
    let mut doc = Doc::new();
    let mut watch = Watch::attach(&mut doc.dom, interest());
    let element = doc.el(doc.root, "view");
    doc.dom.observe(interest());
    take_snapshot(&mut doc.dom);
    doc.dom.set_attribute(element, "title", "t");
    let batch = increment(&mut doc.dom);
    assert_eq!(batch.sequence, 1, "the place the mirror expects next");
    let before = watch.mirror.clone();
    assert_eq!(watch.mirror.apply(batch), Err(MirrorError::NotContinuous));
    assert_eq!(watch.mirror, before);
}

#[test]
fn a_snapshot_replaces_whatever_the_mirror_holds() {
    let mut large = Doc::new();
    let mut watch = Watch::attach(&mut large.dom, interest());
    for _ in 0..8 {
        let element = large.el(large.root, "view");
        large.dom.set_attribute(element, "title", "large");
    }
    watch.check(&mut large.dom);

    let mut small = Doc::new();
    let only = small.el(small.root, "item");
    small.dom.observe(interest());
    watch.mirror.apply(take_snapshot(&mut small.dom)).unwrap();
    assert_eq!(watch.mirror, fresh_mirror(&small.dom));
    assert!(watch.mirror.get(only).is_some());
    let mut touched = watch.mirror.touched().to_vec();
    touched.sort_by_key(|id| id.to_bits());
    let mut expected: Vec<NodeId> = watch.mirror.ids().collect();
    expected.sort_by_key(|id| id.to_bits());
    assert_eq!(touched, expected, "a snapshot touches each of its nodes");
}

#[test]
fn an_insert_beyond_the_list_is_refused_until_the_next_snapshot() {
    let mut doc = Doc::new();
    doc.dom.observe(interest());
    let child = doc.dom.create_element("view", ());
    let snapshot = take_snapshot(&mut doc.dom);
    let observation = snapshot.observation;
    let mut mirror = Mirror::new();
    mirror.apply(snapshot).unwrap();
    let impossible = Operations {
        observation,
        sequence: 1,
        ops: vec![Op::Insert {
            parent: doc.root,
            index: 5,
            child,
        }],
    };
    assert_eq!(mirror.apply(impossible), Err(MirrorError::Impossible));

    doc.dom.append_child(doc.root, child);
    let next = increment(&mut doc.dom);
    assert_eq!(next.sequence, 1);
    assert_eq!(mirror.apply(next), Err(MirrorError::NotContinuous));

    doc.dom.observe(interest());
    mirror.apply(take_snapshot(&mut doc.dom)).unwrap();
    assert_eq!(mirror, fresh_mirror(&doc.dom));
    doc.dom.set_attribute(child, "title", "after");
    mirror.apply(increment(&mut doc.dom)).unwrap();
    assert_eq!(mirror, fresh_mirror(&doc.dom));
}

#[test]
fn mirror_errors_display_and_are_errors() {
    fn error<E: std::error::Error>(_: &E) {}
    error(&MirrorError::Impossible);
    assert_ne!(
        MirrorError::NotContinuous.to_string(),
        MirrorError::Impossible.to_string()
    );
}

#[test]
fn the_mirror_reports_each_touched_node_once_per_batch() {
    let mut doc = Doc::new();
    let mut watch = Watch::attach(&mut doc.dom, interest());
    let element = doc.el(doc.root, "view");
    doc.dom.set_attribute(element, "title", "a");
    doc.dom.set_attribute(element, "title", "b");
    let text = doc.dom.create_text_node("x", ());
    doc.dom.drop_element(text);
    watch.mirror.apply(increment(&mut doc.dom)).unwrap();
    let mut touched = watch.mirror.touched().to_vec();
    touched.sort_by_key(|id| id.to_bits());
    let mut expected = vec![doc.root, element, text];
    expected.sort_by_key(|id| id.to_bits());
    assert_eq!(touched, expected);
    assert_eq!(doc.dom.take_operations(), None);
    doc.dom.set_attribute(element, "title", "c");
    watch.mirror.apply(increment(&mut doc.dom)).unwrap();
    assert_eq!(watch.mirror.touched(), &[element]);
}

#[test]
fn scenario_building_moving_and_freeing() {
    let mut doc = Doc::new();
    let mut watch = Watch::attach(&mut doc.dom, interest());
    let root = doc.root;
    let list = doc.el(root, "list");
    let mut items = Vec::new();
    for index in 0..6 {
        let item = doc.el(list, "item");
        let text = doc.dom.create_text_node(format!("item {index}"), ());
        doc.dom.append_child(item, text);
        items.push(item);
    }
    watch.check(&mut doc.dom);
    let other = doc.el(root, "other");
    doc.dom.append_child(other, list);
    watch.check(&mut doc.dom);
    doc.dom.insert_before(list, items[5], Some(items[0]));
    doc.dom.swap_element(items[1], items[3]);
    watch.check(&mut doc.dom);
    doc.dom.remove_element(items[2]);
    watch.check(&mut doc.dom);
    doc.dom.drop_element(items[2]);
    watch.check(&mut doc.dom);
    doc.dom.drop_element(list);
    watch.check(&mut doc.dom);
    doc.dom.drop_subtree(items[4]);
    watch.check(&mut doc.dom);
    doc.dom.drop_subtree(other);
    watch.check(&mut doc.dom);
}

#[test]
fn scenario_text_and_attribute_churn() {
    let mut doc = Doc::new();
    let mut watch = Watch::attach(&mut doc.dom, interest());
    let element = doc.el(doc.root, "view");
    let text = doc.dom.create_text_node("0", ());
    doc.dom.append_child(element, text);
    for round in 0..20 {
        doc.dom.set_text_node_data(text, format!("{round}"));
        doc.dom
            .set_attribute(element, "title", &format!("title {round}"));
        doc.dom.set_attribute(element, "data-ignored", "x");
        if round % 3 == 0 {
            doc.dom.remove_attribute(element, "title");
        }
        doc.dom.set_classes(element, &format!("c{round} shared"));
        doc.dom.add_class(element, "extra");
        doc.dom.remove_class(element, "shared");
        doc.dom
            .set_id_attribute(element, (round % 2 == 0).then_some("even"));
        doc.dom
            .set_inline_style_property(element, "width", &format!("{round}px"));
        if round % 4 == 0 {
            doc.dom.set_inline_style(element, "height: 3px");
        }
        if round % 5 == 0 {
            doc.dom.remove_attribute(element, "style");
            doc.dom.remove_attribute(element, "class");
        }
        doc.dom
            .set_inline_style_declarations(element, [("opacity", "0.5")]);
        watch.check(&mut doc.dom);
    }
}

#[test]
fn scenario_shadow_root_with_slotted_children() {
    let mut doc = Doc::new();
    let mut watch = Watch::attach(&mut doc.dom, interest());
    let host = doc.el(doc.root, "host");
    let light = doc.el(host, "light");
    doc.dom.set_attribute(light, "slot", "named");
    let loose = doc.dom.create_text_node("loose", ());
    doc.dom.append_child(host, loose);
    watch.check(&mut doc.dom);
    let shadow = doc.dom.attach_shadow(host, ShadowRootMode::Open);
    let named = doc.dom.create_element("slot", ());
    doc.dom.set_attribute(named, "name", "named");
    doc.dom.append_child(shadow, named);
    let default = doc.dom.create_element("slot", ());
    doc.dom.append_child(shadow, default);
    let inner = doc.dom.create_element("inner", ());
    doc.dom.append_child(shadow, inner);
    watch.check(&mut doc.dom);
    doc.dom.set_attribute(light, "slot", "other");
    doc.dom.remove_element(default);
    watch.check(&mut doc.dom);
    doc.dom.drop_element(host);
    watch.check(&mut doc.dom);
}

#[test]
fn scenario_listeners_added_and_removed() {
    let mut doc = Doc::new();
    let early = doc.el(doc.root, "view");
    doc.dom
        .add_listener(early, "tap", ListenerKinds::PATH_BUBBLE, ListenerKey(9));
    let mut watch = Watch::attach(&mut doc.dom, interest());
    let late = doc.el(doc.root, "view");
    for key in 0..4 {
        doc.dom.add_listener(
            late,
            if key % 2 == 0 { "tap" } else { "scroll" },
            ListenerKinds::PATH_CAPTURE | ListenerKinds::GLOBAL,
            ListenerKey(key),
        );
        watch.check(&mut doc.dom);
    }
    doc.dom
        .add_listener(late, "tap", ListenerKinds::empty(), ListenerKey(0));
    watch.check(&mut doc.dom);
    doc.dom.remove_listeners_of(ListenerKey(2));
    watch.check(&mut doc.dom);
    doc.dom.remove_listeners_of(ListenerKey(9));
    watch.check(&mut doc.dom);
    doc.dom.drop_element(late);
    watch.check(&mut doc.dom);
}

#[test]
fn scenario_focus_on_an_editing_host() {
    let mut doc = Doc::with_css("view { display: block; }");
    let mut watch = Watch::attach(&mut doc.dom, interest());
    let host = doc.el(doc.root, "view");
    doc.dom.set_attribute(host, "contenteditable", "true");
    let text = doc.dom.create_text_node("edit me", ());
    doc.dom.append_child(host, text);
    doc.flush();
    watch.check(&mut doc.dom);
    assert!(doc.dom.focus(host));
    watch.check(&mut doc.dom);
    assert!(
        watch
            .mirror
            .get(host)
            .is_some_and(|node| node.state().contains(ElementState::FOCUS))
    );
    assert!(doc.dom.blur());
    watch.check(&mut doc.dom);
    assert!(
        watch
            .mirror
            .get(host)
            .is_some_and(|node| !node.state().contains(ElementState::FOCUS))
    );
}

struct SelfBuilding;

impl CustomElement<()> for SelfBuilding {
    fn observed_attributes(&self) -> Vec<String> {
        vec!["label".to_owned()]
    }

    fn connected_callback(&self, document: &mut Document<()>, element: NodeId) {
        if document
            .get(element)
            .is_some_and(|node| node.child_ids().is_empty())
        {
            let child = document.create_element("part", ());
            document.append_child(element, child);
            let text = document.create_text_node("built", ());
            document.append_child(child, text);
        }
    }

    fn attribute_changed_callback(
        &self,
        document: &mut Document<()>,
        element: NodeId,
        _name: &str,
        _old: Option<&str>,
        new: Option<&str>,
    ) {
        document.set_attribute(element, "title", new.unwrap_or("none"));
        if let Some(&child) = document
            .get(element)
            .and_then(|node| node.child_ids().first())
        {
            document.set_classes(child, new.unwrap_or_default());
        }
    }
}

#[test]
fn scenario_a_custom_element_that_mutates_its_own_subtree() {
    let mut doc = Doc::new();
    doc.dom.define("x-built", Box::new(SelfBuilding));
    let mut watch = Watch::attach(&mut doc.dom, interest());
    let element = doc.el(doc.root, "x-built");
    watch.check(&mut doc.dom);
    assert_eq!(
        watch.mirror.get(element).map(|node| node.children().len()),
        Some(1)
    );
    doc.dom.set_attribute(element, "label", "hello");
    watch.check(&mut doc.dom);
    assert_eq!(
        watch
            .mirror
            .get(element)
            .and_then(|node| node.attribute("title")),
        Some("hello")
    );
    doc.dom.remove_element(element);
    doc.dom.append_child(doc.root, element);
    watch.check(&mut doc.dom);
    doc.dom.drop_subtree(element);
    watch.check(&mut doc.dom);
}

#[test]
fn changing_the_interest_is_a_new_observation_and_snapshot() {
    let mut doc = Doc::new();
    let element = doc.el(doc.root, "view");
    doc.dom.set_attribute(element, "data-a", "1");
    doc.dom.set_attribute(element, "title", "t");
    let mut watch = Watch::attach(&mut doc.dom, interest());
    assert_eq!(
        watch
            .mirror
            .get(element)
            .map(|node| node.attributes().len()),
        Some(1)
    );
    watch = Watch::attach(&mut doc.dom, Interest::new().with_all_attributes());
    assert_eq!(
        watch
            .mirror
            .get(element)
            .map(|node| node.attributes().len()),
        Some(2)
    );
    doc.dom.set_attribute(element, "data-b", "2");
    watch.check(&mut doc.dom);
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, bound: usize) -> usize {
        usize::try_from(self.next() % bound as u64).expect("below a usize bound")
    }

    fn pick(&mut self, from: &[NodeId]) -> Option<NodeId> {
        (!from.is_empty()).then(|| from[self.below(from.len())])
    }
}

struct Pools {
    elements: Vec<NodeId>,
    texts: Vec<NodeId>,
    containers: Vec<NodeId>,
    movable: Vec<NodeId>,
}

fn pools(doc: &Doc, nodes: &[NodeId]) -> Pools {
    let elements: Vec<NodeId> = nodes
        .iter()
        .copied()
        .filter(|&id| doc.dom.get(id).is_some_and(Node::is_element))
        .collect();
    let texts: Vec<NodeId> = nodes
        .iter()
        .copied()
        .filter(|&id| {
            doc.dom.get(id).is_some_and(|node| {
                node.is_text_node()
                    && node
                        .parent_id()
                        .is_none_or(|parent| doc.dom.get(parent).is_some_and(Node::is_element))
            })
        })
        .collect();
    let containers: Vec<NodeId> = nodes
        .iter()
        .copied()
        .filter(|&id| {
            doc.dom
                .get(id)
                .is_some_and(|node| node.is_element() || node.is_shadow_root())
        })
        .collect();
    let movable: Vec<NodeId> = nodes
        .iter()
        .copied()
        .filter(|&id| id != doc.root && doc.dom.get(id).is_some_and(|node| !node.is_shadow_root()))
        .collect();
    Pools {
        elements,
        texts,
        containers,
        movable,
    }
}

fn random_step(doc: &mut Doc, rng: &mut Rng, nodes: &mut Vec<NodeId>) {
    nodes.retain(|&id| doc.dom.get(id).is_some());
    let pools = pools(doc, nodes);
    let choice = rng.below(20);
    if choice < 9 {
        structural_step(doc, rng, nodes, &pools, choice);
    } else {
        value_step(doc, rng, nodes, &pools, choice);
    }
}

fn structural_step(
    doc: &mut Doc,
    rng: &mut Rng,
    nodes: &mut Vec<NodeId>,
    pools: &Pools,
    choice: usize,
) {
    let Pools {
        containers,
        movable,
        ..
    } = pools;
    match choice {
        0..=2 => {
            let id = doc
                .dom
                .create_element(["view", "slot", "item"][rng.below(3)], ());
            nodes.push(id);
        }
        3 => {
            let id = doc
                .dom
                .create_text_node(format!("t{}", rng.next() % 100), ());
            nodes.push(id);
        }
        4..=6 => {
            if let (Some(parent), Some(child)) = (rng.pick(containers), rng.pick(movable))
                && parent != child
                && !doc.dom.is_ancestor(child, parent)
            {
                let siblings = doc.dom.get(parent).map_or(0, |node| node.child_ids().len());
                let before = (siblings > 0 && rng.below(2) == 0)
                    .then(|| {
                        doc.dom
                            .get(parent)
                            .map(|node| node.child_ids()[rng.below(siblings)])
                    })
                    .flatten()
                    .filter(|&before| before != child);
                doc.dom.insert_before(parent, child, before);
            }
        }
        7 => {
            if let Some(child) = rng.pick(movable) {
                doc.dom.remove_element(child);
            }
        }
        8 => {
            if let Some(child) = rng.pick(movable) {
                if rng.below(2) == 0 {
                    doc.dom.drop_element(child);
                } else {
                    doc.dom.drop_subtree(child);
                }
            }
        }
        _ => {}
    }
}

fn value_step(doc: &mut Doc, rng: &mut Rng, nodes: &mut Vec<NodeId>, pools: &Pools, choice: usize) {
    let Pools {
        elements, texts, ..
    } = pools;
    let names = ["title", "data-x", "slot", "id"];
    let classes = ["a", "b", "c"];
    match choice {
        9..=10 => {
            if let Some(element) = rng.pick(elements) {
                let name = names[rng.below(names.len())];
                if rng.below(3) == 0 {
                    doc.dom.remove_attribute(element, name);
                } else {
                    doc.dom
                        .set_attribute(element, name, &format!("v{}", rng.next() % 10));
                }
            }
        }
        11 => {
            if let Some(element) = rng.pick(elements) {
                let class = classes[rng.below(classes.len())];
                match rng.below(4) {
                    0 => doc.dom.add_class(element, class),
                    1 => doc.dom.remove_class(element, class),
                    2 => doc.dom.set_classes(element, &format!("{class} x")),
                    _ => doc.dom.remove_attribute(element, "class"),
                }
            }
        }
        12 => {
            if let Some(element) = rng.pick(elements) {
                match rng.below(3) {
                    0 => doc.dom.set_inline_style_property(
                        element,
                        "width",
                        &format!("{}px", rng.below(50)),
                    ),
                    1 => doc.dom.set_inline_style(element, "color: blue"),
                    _ => doc.dom.remove_attribute(element, "style"),
                }
            }
        }
        13 => {
            if let Some(text) = rng.pick(texts) {
                doc.dom
                    .set_text_node_data(text, format!("d{}", rng.next() % 1000));
            }
        }
        14..=15 => {
            if let Some(node) = rng.pick(elements) {
                let name = ["tap", "scroll", "other"][rng.below(3)];
                let key = ListenerKey(rng.next() % 4);
                if rng.below(3) == 0 {
                    doc.dom.remove_listener(node, name, key);
                } else {
                    doc.dom
                        .add_listener(node, name, ListenerKinds::PATH_BUBBLE, key);
                }
            }
        }
        16 => {
            doc.dom.remove_listeners_of(ListenerKey(rng.next() % 4));
        }
        17 => {
            if let Some(element) = rng.pick(elements) {
                let state = [
                    ElementState::FOCUS,
                    ElementState::HOVER,
                    ElementState::CHECKED,
                ][rng.below(3)];
                if rng.below(2) == 0 {
                    doc.dom.add_element_state(element, state);
                } else {
                    doc.dom.remove_element_state(element, state);
                }
            }
        }
        18 => {
            if let Some(host) = rng.pick(elements)
                && doc.dom.shadow_root(host).is_none()
            {
                let root = doc.dom.attach_shadow(host, ShadowRootMode::Open);
                nodes.push(root);
            }
        }
        _ => {
            if let Some(element) = rng.pick(elements) {
                doc.dom.set_id_attribute(element, None);
            }
        }
    }
}

#[test]
fn random_mutations_keep_the_mirror_equivalent() {
    for seed in [0x9E37_79B9_7F4A_7C15_u64, 0x2545_F491_4F6C_DD1D, 7] {
        let mut doc = Doc::new();
        let mut watch = Watch::attach(&mut doc.dom, interest());
        let mut nodes = vec![doc.root];
        let mut rng = Rng(seed);
        for step in 1..=3_000 {
            random_step(&mut doc, &mut rng, &mut nodes);
            if step % 50 == 0 {
                watch.check(&mut doc.dom);
            }
        }
        watch.check(&mut doc.dom);
    }
}
