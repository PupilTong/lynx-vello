//! Lynx vocabulary for the accessibility tree `terminus` derives: the roles
//! of Lynx tags and whether an element is activatable, which is whether it
//! has a `tap` listener, read from a mirror node on the observer thread, and
//! the interest that makes the document record that listener. Names, states
//! and author roles are WAI-ARIA attributes, which `terminus` reads itself;
//! by ruling (2026-12-09) Lynx's own `accessibility-*` attributes are not
//! read. An assistive technology's actions go through the UI methods a
//! script calls, so an action can do nothing a script could not.

use terminus::link::accessibility::{ElementSemantics, SemanticsHost};
use terminus::link::accesskit::Role;
use terminus::link::observe::{Interest, MirrorNode};
use terminus::link::{MethodCall, NodeId};

use super::LynxDocument;
use super::base_methods::{invoke_ui_method, scroll_into_view as scroll_into_view_method};
use super::image::IMAGE_TAG;
use super::list::{CELL_TAG, LIST_TAG};
use super::lynx_svg::SVG_TAG;
use super::scroll_container::SCROLL_VIEW_TAG;
use super::text_field::field_of_editor;
use super::video::VIDEO_TAG;

const TAP_EVENT: &str = "tap";
const DEFAULT_SCROLL_INTO_VIEW: &str = r#"{"scrollIntoViewOptions":{}}"#;

pub(crate) fn interest() -> Interest {
    Interest::new().with_listeners([TAP_EVENT])
}

pub(crate) struct LynxAccessibility;

impl SemanticsHost for LynxAccessibility {
    fn semantics(&self, node: &MirrorNode) -> ElementSemantics {
        ElementSemantics {
            role: node.tag().and_then(tag_role),
            activatable: node.has_listener(TAP_EVENT),
        }
    }
}

fn tag_role(tag: &str) -> Option<Role> {
    match tag {
        IMAGE_TAG | "filter-image" | "inline-image" | SVG_TAG => Some(Role::Image),
        SCROLL_VIEW_TAG => Some(Role::ScrollView),
        LIST_TAG => Some(Role::List),
        CELL_TAG => Some(Role::ListItem),
        VIDEO_TAG => Some(Role::Video),
        _ => None,
    }
}

pub(crate) fn focus(document: &mut LynxDocument, node: NodeId) {
    if !document.is_editing_host(node) {
        return;
    }
    let element = field_of_editor(document, node).unwrap_or(node);
    let _ = invoke_ui_method(
        document,
        element,
        MethodCall {
            name: "focus",
            params: "{}",
        },
    );
}

pub(crate) fn scroll_into_view(document: &mut LynxDocument, node: NodeId) {
    let _ = scroll_into_view_method(document, node, DEFAULT_SCROLL_INTO_VIEW);
}

#[cfg(test)]
mod tests {
    use terminus::link::NodeId;
    use terminus::link::accessibility::{ElementSemantics, SemanticsHost};
    use terminus::link::accesskit::Role;
    use terminus::link::event::{ListenerKey, ListenerKinds};
    use terminus::link::observe::Mirror;

    use super::super::LynxDocument;
    use super::super::test_support::{child, document};
    use super::{LynxAccessibility, interest};

    fn mirrored(document: &mut LynxDocument, element: NodeId) -> ElementSemantics {
        document.observe(interest());
        let mut mirror = Mirror::new();
        mirror.apply(document.snapshot_operations());
        LynxAccessibility.semantics(mirror.get(element).expect("a mirrored element"))
    }

    fn with(tag: &str, attributes: &[(&str, &str)]) -> (LynxDocument, NodeId) {
        let mut document = document();
        let element = child(&mut document, tag, "");
        for (name, value) in attributes {
            document.set_attribute(element, name, value);
        }
        (document, element)
    }

    fn semantics(tag: &str, attributes: &[(&str, &str)]) -> ElementSemantics {
        let (mut document, element) = with(tag, attributes);
        mirrored(&mut document, element)
    }

    fn role(tag: &str, attributes: &[(&str, &str)]) -> Option<Role> {
        semantics(tag, attributes).role
    }

    #[test]
    fn tags_take_their_roles() {
        for (tag, expected) in [
            ("image", Some(Role::Image)),
            ("filter-image", Some(Role::Image)),
            ("inline-image", Some(Role::Image)),
            ("lynx-svg", Some(Role::Image)),
            ("scroll-view", Some(Role::ScrollView)),
            ("list", Some(Role::List)),
            ("list-item", Some(Role::ListItem)),
            ("video", Some(Role::Video)),
            ("view", None),
            ("text", None),
        ] {
            assert_eq!(role(tag, &[]), expected, "{tag}");
        }
    }

    #[test]
    fn lynx_accessibility_attributes_change_nothing() {
        for tag in ["view", "image"] {
            let plain = semantics(tag, &[]);
            let (mut document, element) = with(
                tag,
                &[
                    ("accessibility-label", "Wi-Fi"),
                    ("accessibility-traits", "button"),
                    ("accessibility-element", "true"),
                ],
            );
            document.observe(interest().with_all_attributes());
            let mut mirror = Mirror::new();
            mirror.apply(document.snapshot_operations());
            let node = mirror.get(element).expect("a mirrored element");
            assert_eq!(node.attribute("accessibility-label"), Some("Wi-Fi"));
            assert_eq!(LynxAccessibility.semantics(node), plain, "{tag}");
        }
    }

    #[test]
    fn a_tap_listener_of_any_form_makes_an_element_activatable() {
        let (mut document, element) = with("view", &[]);
        assert!(!mirrored(&mut document, element).activatable);
        for kinds in [ListenerKinds::PATH_BUBBLE, ListenerKinds::PATH_CAPTURE] {
            document.add_listener(element, "tap", kinds, ListenerKey(1));
            assert!(mirrored(&mut document, element).activatable);
            document.remove_listener(element, "tap", ListenerKey(1));
            assert!(!mirrored(&mut document, element).activatable);
        }
        document.add_listener(
            element,
            "longpress",
            ListenerKinds::PATH_BUBBLE,
            ListenerKey(1),
        );
        assert!(!mirrored(&mut document, element).activatable);
    }
}
