//! Lynx vocabulary for the accessibility tree `terminus` derives, given to
//! it as DOM data (ruling 2026-12-09), as an element's semantics are on the
//! web platform: the activation event names, matched by `terminus` against
//! each mirror node's listeners, and the `role` attribute some element
//! definitions write on their own element at construction. An author's
//! `role` replaces that attribute, and removing it leaves the element with
//! no role: no definition observes `role`. Names, states and author roles
//! are WAI-ARIA attributes, which `terminus` reads itself; Lynx's own
//! `accessibility-*` attributes are not read. An assistive technology's
//! actions go through the UI methods a script calls, so an action can do
//! nothing a script could not.

use terminus::link::{MethodCall, NodeId};

use super::LynxDocument;
use super::base_methods::{invoke_ui_method, scroll_into_view as scroll_into_view_method};
use super::text_field::field_of_editor;

const TAP_EVENT: &str = "tap";
const ROLE_ATTRIBUTE: &str = "role";
const DEFAULT_SCROLL_INTO_VIEW: &str = r#"{"scrollIntoViewOptions":{}}"#;

pub(crate) const ACTIVATION_EVENTS: &[&str] = &[TAP_EVENT];

pub(super) fn write_role(document: &mut LynxDocument, element: NodeId, role: &str) {
    document.set_attribute(element, ROLE_ATTRIBUTE, role);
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
pub(super) fn assert_default_role(tag: &str, role: &str) {
    use super::test_support::{child, document};

    let mut document = document();
    let element = child(&mut document, tag, "");
    let read = |document: &LynxDocument| {
        document
            .get(element)
            .and_then(|node| node.attribute(ROLE_ATTRIBUTE).map(String::from))
    };
    assert_eq!(read(&document).as_deref(), Some(role), "{tag}");
    document.set_attribute(element, ROLE_ATTRIBUTE, "button");
    assert_eq!(read(&document).as_deref(), Some("button"), "{tag}");
    document.remove_attribute(element, ROLE_ATTRIBUTE);
    assert_eq!(read(&document), None, "{tag}");
}
