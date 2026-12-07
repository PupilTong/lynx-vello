//! Lynx vocabulary for the accessibility tree `terminus` derives: what Lynx
//! tags and `accessibility-*` attributes mean there, read from a mirror node
//! on the observer thread, and the interest that makes the document record
//! exactly those attributes and the `tap` listener. An assistive
//! technology's actions go through the UI methods a script calls, so an
//! action can do nothing a script could not.

use terminus::link::accessibility::{ElementSemantics, Exposure, SemanticsHost};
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
const STATUS_SEPARATOR: &str = ", ";
const DEFAULT_SCROLL_INTO_VIEW: &str = r#"{"scrollIntoViewOptions":{}}"#;

const LABEL: &str = "accessibility-label";
const STATUS: &str = "accessibility-status";
const ELEMENT: &str = "accessibility-element";
const ELEMENTS_HIDDEN: &str = "accessibility-elements-hidden";
const TRAITS: &str = "accessibility-traits";
const HEADING: &str = "accessibility-heading";
const VALUE: &str = "accessibility-value";
const ROLE_DESCRIPTION: &str = "accessibility-role-description";

pub(crate) fn interest() -> Interest {
    Interest::new()
        .with_attributes([
            LABEL,
            STATUS,
            ELEMENT,
            ELEMENTS_HIDDEN,
            TRAITS,
            HEADING,
            VALUE,
            ROLE_DESCRIPTION,
        ])
        .with_listeners([TAP_EVENT])
}

pub(crate) struct LynxAccessibility;

impl SemanticsHost for LynxAccessibility {
    fn semantics(&self, node: &MirrorNode) -> ElementSemantics {
        let mut semantics = ElementSemantics::default();
        let attribute = |name: &str| node.attribute(name);
        let tag_role = node.tag().and_then(tag_role);
        let mut traits_role = None;
        if let Some(traits) = attribute(TRAITS) {
            for token in traits.split(',') {
                match token {
                    "selected" => semantics.selected = Some(true),
                    "disabled" => semantics.disabled = true,
                    _ => {
                        if traits_role.is_none() {
                            traits_role = trait_role(token);
                        }
                    }
                }
            }
        }
        let heading = attribute(HEADING)
            .is_some_and(is_true)
            .then_some(Role::Heading);
        semantics.role = traits_role.or(heading).or(tag_role);
        let status = attribute(STATUS).filter(|status| !status.is_empty());
        let label = attribute(LABEL).filter(|label| !label.is_empty());
        semantics.label = match (status, label) {
            (Some(status), Some(label)) => Some(format!("{status}{STATUS_SEPARATOR}{label}")),
            (status, label) => status.or(label).map(Into::into),
        };
        semantics.exposure = match attribute(ELEMENT) {
            None => Exposure::Auto,
            Some(value) if is_true(value) => Exposure::Force,
            Some(_) => Exposure::Suppress,
        };
        semantics.hidden = attribute(ELEMENTS_HIDDEN).is_some_and(is_true);
        semantics.value = attribute(VALUE).map(Into::into);
        semantics.role_description = attribute(ROLE_DESCRIPTION).map(Into::into);
        semantics.activatable = node.has_listener(TAP_EVENT);
        semantics
    }
}

fn is_true(value: &str) -> bool {
    value.is_empty() || value.eq_ignore_ascii_case("true")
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

fn trait_role(token: &str) -> Option<Role> {
    match token {
        "button" => Some(Role::Button),
        "link" => Some(Role::Link),
        "image" => Some(Role::Image),
        "header" => Some(Role::Heading),
        "search" => Some(Role::SearchInput),
        "text" => Some(Role::Label),
        "adjustable" => Some(Role::Slider),
        "tabbar" => Some(Role::TabList),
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
    use terminus::link::accessibility::{ElementSemantics, Exposure, SemanticsHost};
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
    fn traits_name_the_role_from_their_first_role_token() {
        for (traits, expected) in [
            ("button", Some(Role::Button)),
            ("link", Some(Role::Link)),
            ("image", Some(Role::Image)),
            ("header", Some(Role::Heading)),
            ("search", Some(Role::SearchInput)),
            ("text", Some(Role::Label)),
            ("adjustable", Some(Role::Slider)),
            ("tabbar", Some(Role::TabList)),
            ("none,playable,keyboard,summary,updating", None),
            ("selected,link,button", Some(Role::Link)),
            ("Button", None),
            ("button ", None),
            (" link", None),
        ] {
            assert_eq!(
                role("view", &[("accessibility-traits", traits)]),
                expected,
                "{traits:?}"
            );
        }
        assert_eq!(
            role("image", &[("accessibility-traits", "button")]),
            Some(Role::Button)
        );
        assert_eq!(
            role("image", &[("accessibility-traits", "playable")]),
            Some(Role::Image)
        );
        let states = semantics("view", &[("accessibility-traits", "selected,disabled")]);
        assert_eq!(states.selected, Some(true));
        assert!(states.disabled);
        let plain = semantics("view", &[("accessibility-traits", "button")]);
        assert_eq!(plain.selected, None);
        assert!(!plain.disabled);
    }

    #[test]
    fn heading_applies_when_traits_give_no_role() {
        for value in ["", "true", "TRUE"] {
            assert_eq!(
                role("view", &[("accessibility-heading", value)]),
                Some(Role::Heading)
            );
        }
        assert_eq!(role("view", &[("accessibility-heading", "false")]), None);
        assert_eq!(
            role("image", &[("accessibility-heading", "true")]),
            Some(Role::Heading)
        );
        assert_eq!(
            role(
                "view",
                &[
                    ("accessibility-heading", "true"),
                    ("accessibility-traits", "button")
                ]
            ),
            Some(Role::Button)
        );
    }

    #[test]
    fn status_prefixes_the_label() {
        let label = |attributes: &[(&str, &str)]| semantics("view", attributes).label;
        assert_eq!(
            label(&[("accessibility-label", "Wi-Fi")]),
            Some("Wi-Fi".into())
        );
        assert_eq!(
            label(&[
                ("accessibility-label", "Wi-Fi"),
                ("accessibility-status", "On")
            ]),
            Some("On, Wi-Fi".into())
        );
        assert_eq!(
            label(&[
                ("accessibility-label", "Wi-Fi"),
                ("accessibility-status", "")
            ]),
            Some("Wi-Fi".into())
        );
        assert_eq!(label(&[("accessibility-status", "On")]), Some("On".into()));
        assert_eq!(label(&[]), None);
    }

    #[test]
    fn element_and_hidden_flags() {
        let exposure = |value: Option<&str>| {
            let attributes: Vec<_> = value
                .map(|value| ("accessibility-element", value))
                .into_iter()
                .collect();
            semantics("view", &attributes).exposure
        };
        assert_eq!(exposure(None), Exposure::Auto);
        assert_eq!(exposure(Some("")), Exposure::Force);
        assert_eq!(exposure(Some("true")), Exposure::Force);
        assert_eq!(exposure(Some("True")), Exposure::Force);
        assert_eq!(exposure(Some("false")), Exposure::Suppress);
        assert_eq!(exposure(Some("no")), Exposure::Suppress);
        let hidden =
            |value: &str| semantics("view", &[("accessibility-elements-hidden", value)]).hidden;
        assert!(hidden("") && hidden("true"));
        assert!(!hidden("false"));
        assert!(!semantics("view", &[]).hidden);
    }

    #[test]
    fn value_and_role_description_pass_through() {
        let read = semantics(
            "view",
            &[
                ("accessibility-value", "40%"),
                ("accessibility-role-description", "dial"),
            ],
        );
        assert_eq!(read.value.as_deref(), Some("40%"));
        assert_eq!(read.role_description.as_deref(), Some("dial"));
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
