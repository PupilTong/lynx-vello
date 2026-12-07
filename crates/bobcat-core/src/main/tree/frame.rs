//! The `frame` tag: a box another card renders into.
//!
//! This engine follows web-core's structure (a nested `lynx-view`) over one
//! document, as a custom element ability (user ruling): the element, its open
//! shadow root and the nested page in it are this component's, and the realm
//! that renders the card is a `ShadowRealm` child of the MTS realm, which
//! `bobcat:frame` creates and disposes of.
//!
//! The page belongs to the card, not to the frame: a card the frame lets go
//! of takes its page and its shadow sheets with it, and the next card gets a
//! fresh page, so a card's realm never meets the next card's nodes. The
//! shadow root has no slot, so light children never render, which is native's
//! "a frame cannot adopt any child" without refusing the insertion.
//!
//! Connection changes are queued as component events rather than acted on,
//! because the callback holds the document; the runtime dispatches them to
//! the realm that holds the frame's handle.
//!
//! `contain: strict`, web-core's `lynx-view` containment, makes the frame's
//! size independent of the card in it. `auto-height` relaxes it to inline-size
//! containment, as web-core does. `auto-width` is native's alone, and native
//! is what this follows (user ruling); CSS has no containment of the height
//! alone, so an `auto-width` frame with no author height takes its content's
//! height too, where native leaves it 0 tall (a gap accepted by the same
//! ruling). Both attributes are matched with `:not([…="false"])` because
//! `__SetAttribute` writes `false` as the string `"false"`.
//!
//! `preset-width`, `preset-height` and `enable-multi-async-thread` are
//! accepted and do nothing: the nested page lays out in the same pass as the
//! frame, so there is no moment before the frame has a size, and web-core
//! reads none of them.

use terminus::link::{CustomElement, NodeId, ShadowRootMode};

use super::{ComponentEvents, LynxDocument, PAGE_TAG};

pub(super) const FRAME_TAG: &str = "frame";

const PAGE_PART: &str = "page";

pub(crate) const MAX_FRAME_DEPTH: usize = 8;

pub(super) const UA_RULES: &str = r#"frame { display: flex; contain: strict; }
frame[auto-height]:not([auto-height="false"]) { contain: inline-size layout paint style; }
frame[auto-width]:not([auto-width="false"]) { contain: layout paint style; }
"#;

pub(super) fn define(document: &mut LynxDocument, events: ComponentEvents) {
    document.define(FRAME_TAG, Box::new(Frame { events }));
}

struct Frame {
    events: ComponentEvents,
}

impl CustomElement<()> for Frame {
    fn constructed(&self, document: &mut LynxDocument, element: NodeId) {
        let shadow = document.attach_shadow(element, ShadowRootMode::Open);
        append_nested_page(document, shadow);
    }

    fn connected_callback(&self, _document: &mut LynxDocument, element: NodeId) {
        self.events.queue_frame(element, true);
    }

    fn disconnected_callback(&self, _document: &LynxDocument, element: NodeId) {
        self.events.queue_frame(element, false);
    }
}

fn append_nested_page(document: &mut LynxDocument, shadow: NodeId) -> NodeId {
    let page = document.create_element(PAGE_TAG, ());
    document.set_attribute(page, "part", PAGE_PART);
    document.append_child(shadow, page);
    page
}

pub(crate) fn reset_frame(document: &mut LynxDocument, frame: NodeId) -> Option<NodeId> {
    let page = nested_page(document, frame)?;
    let shadow = document
        .shadow_root(frame)
        .expect("a nested page sits in its frame's shadow root");
    document.drop_element(page);
    document.clear_shadow_stylesheets(shadow);
    Some(append_nested_page(document, shadow))
}

pub(crate) fn is_frame(document: &LynxDocument, node: NodeId) -> bool {
    document
        .get(node)
        .and_then(terminus::link::Node::tag_name)
        .is_some_and(|tag| tag == FRAME_TAG)
}

pub(crate) fn nested_page(document: &LynxDocument, frame: NodeId) -> Option<NodeId> {
    if !is_frame(document, frame) {
        return None;
    }
    let shadow = document.shadow_root(frame)?;
    document
        .get(shadow)?
        .children()
        .find(|child| child.is_element())
        .map(terminus::link::Node::id)
}

pub(crate) fn frame_depth(document: &LynxDocument, node: NodeId) -> usize {
    let mut depth = 0;
    let mut current = Some(node);
    while let Some(id) = current {
        if is_frame(document, id) {
            depth += 1;
        }
        current = document.get(id).and_then(terminus::link::Node::parent_id);
    }
    depth
}

#[cfg(test)]
mod tests {
    #![allow(clippy::float_cmp)]

    use terminus::link::stylo::values::computed::Display;
    use terminus::link::{NodeId, ShadowRootMode};

    use super::super::test_support::{
        child, display, document, element_under, with_component_events, with_config,
    };
    use super::super::{ComponentEvent, ComponentEvents, LynxDocument, PAGE_TAG, PageConfig};
    use super::{FRAME_TAG, frame_depth, is_frame, nested_page, reset_frame};

    #[test]
    fn a_frame_has_an_open_shadow_root_and_is_a_flex_box_under_either_switch() {
        for linear in [true, false] {
            let mut document = with_config(PageConfig {
                default_display_linear: linear,
                ..PageConfig::default()
            });
            let frame = child(&mut document, FRAME_TAG, "width: 100px; height: 50px");
            let shadow = document
                .shadow_root(frame)
                .expect("a frame hosts a shadow root");
            assert_eq!(
                document.shadow_root_mode(shadow),
                Some(ShadowRootMode::Open)
            );
            document.layout();
            assert_eq!(display(&document, frame), Display::Flex, "linear {linear}");
            let size = document.rounded_layout(frame).expect("laid out").size;
            assert_eq!((size.width, size.height), (100.0, 50.0));
        }
    }

    #[test]
    fn a_frame_is_constructed_with_its_nested_page() {
        let mut document = document();
        let frame = document.create_element(FRAME_TAG, ());
        let shadow = document.shadow_root(frame).expect("a shadow root");
        let page = nested_page(&document, frame).expect("a nested page");
        let node = document.get(page).expect("live");
        assert_eq!(node.tag_name(), Some(PAGE_TAG));
        assert_eq!(node.attribute("part").as_deref(), Some("page"));
        assert_eq!(document.get(shadow).unwrap().child_ids(), [page]);
        let view = child(&mut document, "view", "");
        assert_eq!(nested_page(&document, view), None, "a view is no frame");
    }

    #[test]
    fn a_reset_frees_the_nested_page_and_builds_the_next() {
        let mut document = document();
        let frame = child(&mut document, FRAME_TAG, "width: 100px; height: 50px");
        let shadow = document.shadow_root(frame).expect("a shadow root");
        let old = nested_page(&document, frame).expect("a nested page");
        let content = element_under(&mut document, old, "view", "width: 80px; height: 80px");
        let deeper = element_under(&mut document, content, "view", "");
        document.add_shadow_stylesheet(shadow, "view { color: red; }");
        document.layout();

        let page = reset_frame(&mut document, frame).expect("a frame");
        assert_ne!(page, old, "a page of its own for the next card");
        assert_eq!(nested_page(&document, frame), Some(page));
        assert_eq!(document.get(shadow).unwrap().child_ids(), [page]);
        let node = document.get(page).expect("live");
        assert_eq!(node.tag_name(), Some(PAGE_TAG));
        assert_eq!(node.attribute("part").as_deref(), Some("page"));
        for freed in [old, content, deeper] {
            assert!(document.get(freed).is_none(), "{freed:?} was freed");
        }
        document.layout();
        let size = document.rounded_layout(page).expect("laid out").size;
        assert_eq!(
            (size.width, size.height),
            (100.0, 50.0),
            "it fills the frame"
        );

        let view = child(&mut document, "view", "");
        assert_eq!(reset_frame(&mut document, view), None, "a view is no frame");
        assert!(document.get(view).is_some());
    }

    #[test]
    fn a_frames_content_does_not_size_it() {
        let mut document = document();
        let frame = child(&mut document, FRAME_TAG, "");
        let page = nested_page(&document, frame).expect("a nested page");
        element_under(&mut document, page, "view", "width: 80px; height: 80px");
        document.layout();
        let size = document.rounded_layout(frame).expect("laid out").size;
        assert_eq!((size.width, size.height), (393.0, 0.0));
    }

    #[test]
    fn a_frames_light_children_do_not_render() {
        let mut document = document();
        let frame = child(&mut document, FRAME_TAG, "width: 100px; height: 50px");
        let light = element_under(&mut document, frame, "view", "width: 40px; height: 40px");
        document.layout();
        assert!(
            document.bounding_client_rect(light).is_none(),
            "a light child of a frame has no box"
        );
    }

    #[test]
    fn the_nested_page_fills_the_frame() {
        let mut document = document();
        let frame = child(&mut document, FRAME_TAG, "width: 100px; height: 50px");
        let page = nested_page(&document, frame).expect("a nested page");
        document.layout();
        let size = document.rounded_layout(page).expect("laid out").size;
        assert_eq!((size.width, size.height), (100.0, 50.0));
    }

    fn under_either_switch() -> impl Iterator<Item = (bool, LynxDocument)> {
        [true, false].into_iter().map(|linear| {
            (
                linear,
                with_config(PageConfig {
                    default_display_linear: linear,
                    ..PageConfig::default()
                }),
            )
        })
    }

    fn frame_holding(
        document: &mut LynxDocument,
        parent: NodeId,
        style: &str,
        attributes: &[(&str, &str)],
        content: &str,
    ) -> (NodeId, NodeId) {
        let frame = element_under(document, parent, FRAME_TAG, style);
        for (name, value) in attributes {
            document.set_attribute(frame, name, value);
        }
        let page = nested_page(document, frame).expect("a nested page");
        element_under(document, page, "view", content);
        (frame, page)
    }

    fn container(document: &mut LynxDocument, style: &str) -> NodeId {
        child(document, "view", &format!("display: flex; {style}"))
    }

    fn row(document: &mut LynxDocument) -> NodeId {
        container(document, "flex-direction: row; align-items: flex-start")
    }

    fn size_of(document: &LynxDocument, node: NodeId) -> (f32, f32) {
        let size = document.rounded_layout(node).expect("laid out").size;
        (size.width, size.height)
    }

    #[test]
    fn an_auto_height_frame_takes_its_contents_height() {
        for (linear, mut document) in under_either_switch() {
            let column = container(&mut document, "flex-direction: column");
            let (frame, nested) = frame_holding(
                &mut document,
                column,
                "width: 300px",
                &[("auto-height", "")],
                "width: 80px; height: 80px",
            );
            document.layout();
            assert_eq!(size_of(&document, frame), (300.0, 80.0), "linear {linear}");
            assert_eq!(size_of(&document, nested), (300.0, 80.0), "linear {linear}");
        }
    }

    #[test]
    fn auto_height_false_is_off() {
        let mut document = document();
        let page = document.document_element().id();
        let (frame, _) = frame_holding(
            &mut document,
            page,
            "width: 300px",
            &[("auto-height", "false")],
            "width: 80px; height: 80px",
        );
        document.layout();
        assert_eq!(size_of(&document, frame), (300.0, 0.0));
    }

    #[test]
    fn an_author_height_wins_over_auto_height() {
        let mut document = document();
        let page = document.document_element().id();
        let (frame, nested) = frame_holding(
            &mut document,
            page,
            "width: 300px; height: 50px",
            &[("auto-height", "")],
            "width: 80px; height: 80px",
        );
        document.layout();
        assert_eq!(size_of(&document, frame), (300.0, 50.0));
        assert_eq!(size_of(&document, nested), (300.0, 50.0));
    }

    #[test]
    fn an_auto_width_frame_takes_its_contents_width() {
        for (linear, mut document) in under_either_switch() {
            let row = row(&mut document);
            let (frame, nested) = frame_holding(
                &mut document,
                row,
                "height: 120px",
                &[("auto-width", "")],
                "width: 70px; height: 80px",
            );
            document.layout();
            assert_eq!(size_of(&document, frame), (70.0, 120.0), "linear {linear}");
            assert_eq!(size_of(&document, nested), (70.0, 120.0), "linear {linear}");
        }
    }

    #[test]
    fn a_frame_with_both_attributes_takes_its_contents_size() {
        for (linear, mut document) in under_either_switch() {
            let row = row(&mut document);
            let (frame, nested) = frame_holding(
                &mut document,
                row,
                "",
                &[("auto-width", ""), ("auto-height", "")],
                "width: 70px; height: 80px",
            );
            document.layout();
            assert_eq!(size_of(&document, frame), (70.0, 80.0), "linear {linear}");
            assert_eq!(size_of(&document, nested), (70.0, 80.0), "linear {linear}");
        }
    }

    #[test]
    fn a_stretched_auto_width_frame_keeps_the_stretched_width() {
        for (linear, mut document) in under_either_switch() {
            let column = container(&mut document, "flex-direction: column; width: 200px");
            let (frame, nested) = frame_holding(
                &mut document,
                column,
                "",
                &[("auto-width", "")],
                "width: 70px; height: 80px",
            );
            document.layout();
            assert_eq!(size_of(&document, frame), (200.0, 80.0), "linear {linear}");
            assert_eq!(size_of(&document, nested), (200.0, 80.0), "linear {linear}");
        }
    }

    #[test]
    fn a_stretched_auto_height_frame_keeps_the_stretched_height() {
        for (linear, mut document) in under_either_switch() {
            let row = container(&mut document, "flex-direction: row; height: 150px");
            let (frame, nested) = frame_holding(
                &mut document,
                row,
                "width: 300px",
                &[("auto-height", "")],
                "width: 80px; height: 80px",
            );
            document.layout();
            assert_eq!(size_of(&document, frame), (300.0, 150.0), "linear {linear}");
            assert_eq!(
                size_of(&document, nested),
                (300.0, 150.0),
                "linear {linear}"
            );
        }
    }

    #[test]
    fn preset_height_has_no_effect() {
        let mut document = document();
        let page = document.document_element().id();
        let (frame, _) = frame_holding(
            &mut document,
            page,
            "",
            &[("preset-height", "200px"), ("preset-width", "100px")],
            "width: 80px; height: 80px",
        );
        document.layout();
        assert_eq!(size_of(&document, frame), (393.0, 0.0));
    }

    #[test]
    fn toggling_auto_height_relayouts_the_frame() {
        let mut document = document();
        let page = document.document_element().id();
        let (frame, _) = frame_holding(
            &mut document,
            page,
            "width: 300px",
            &[],
            "width: 80px; height: 80px",
        );
        document.layout();
        assert_eq!(size_of(&document, frame), (300.0, 0.0));
        document.set_attribute(frame, "auto-height", "");
        document.layout();
        assert_eq!(size_of(&document, frame), (300.0, 80.0), "on");
        document.remove_attribute(frame, "auto-height");
        document.layout();
        assert_eq!(size_of(&document, frame), (300.0, 0.0), "off again");
        document.set_attribute(frame, "auto-height", "false");
        document.layout();
        assert_eq!(size_of(&document, frame), (300.0, 0.0), "\"false\"");
    }

    fn queued(events: &ComponentEvents) -> Vec<(terminus::link::NodeId, bool)> {
        events
            .take()
            .into_iter()
            .map(|event| match event {
                ComponentEvent::Frame { node, connected } => (node, connected),
                other => panic!("no such event here: {other:?}"),
            })
            .collect()
    }

    #[test]
    fn connecting_and_disconnecting_a_frame_queues_one_event_each() {
        let (mut document, events) = with_component_events(PageConfig::default());
        let frame = document.create_element(FRAME_TAG, ());
        let inner = document.create_element(FRAME_TAG, ());
        let nested = nested_page(&document, frame).expect("a nested page");
        document.append_child(nested, inner);
        assert_eq!(queued(&events), [], "nothing is connected yet");
        let page = document.document_element().id();
        document.append_child(page, frame);
        assert_eq!(queued(&events), [(frame, true), (inner, true)]);
        document.remove_element(frame);
        assert_eq!(queued(&events), [(frame, false), (inner, false)]);
        document.append_child(page, frame);
        assert_eq!(queued(&events), [(frame, true), (inner, true)]);
    }

    #[test]
    fn frame_depth_counts_the_frames_a_node_sits_in() {
        let mut document = document();
        let outer = child(&mut document, FRAME_TAG, "");
        let inner = document.create_element(FRAME_TAG, ());
        let page = nested_page(&document, outer).expect("a nested page");
        document.append_child(page, inner);
        let deep = nested_page(&document, inner).expect("a nested page");
        assert_eq!(frame_depth(&document, document.document_element().id()), 0);
        assert_eq!(frame_depth(&document, outer), 1);
        assert_eq!(frame_depth(&document, page), 1);
        assert_eq!(frame_depth(&document, inner), 2);
        assert_eq!(frame_depth(&document, deep), 2);
    }

    #[test]
    fn is_frame_names_frames_alone() {
        let mut document = document();
        let frame = child(&mut document, FRAME_TAG, "");
        let view = child(&mut document, "view", "");
        assert!(is_frame(&document, frame));
        assert!(!is_frame(&document, view));
        assert!(!is_frame(&document, document.document_element().id()));
        let page = nested_page(&document, frame).expect("a nested page");
        document.remove_element(frame);
        document.drop_element(frame);
        assert!(!is_frame(&document, frame), "a freed frame is no frame");
        assert!(document.get(page).is_none(), "its nested page went with it");
    }
}
