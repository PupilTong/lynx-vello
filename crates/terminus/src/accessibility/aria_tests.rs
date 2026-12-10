//! The WAI-ARIA reader over attribute lists: the role table, token
//! resolution and the value rules, without a mirror or a frame.

use accesskit::Role;

use super::aria::{Aria, AriaRole, ROLES, role_token};

fn read(attributes: &[(&str, &str)]) -> Aria {
    read_as(attributes, false, false)
}

fn read_as(attributes: &[(&str, &str)], is_root: bool, editing: bool) -> Aria {
    Aria::read(
        |name| {
            attributes
                .iter()
                .find(|(candidate, _)| *candidate == name)
                .map(|&(_, value)| value)
        },
        is_root,
        editing,
    )
}

fn role(attributes: &[(&str, &str)]) -> Option<AriaRole> {
    read(attributes).role
}

#[test]
fn every_table_name_resolves_to_its_own_entry() {
    for &(name, role) in &ROLES {
        assert_eq!(role_token(name), Some(role), "{name}");
        assert_eq!(role_token(&name.to_ascii_uppercase()), Some(role), "{name}");
    }
}

#[test]
fn renamed_roles_map_onto_their_accesskit_roles() {
    for (name, expected) in [
        ("img", Role::Image),
        ("option", Role::ListBoxOption),
        ("separator", Role::Splitter),
        ("textbox", Role::TextInput),
        ("searchbox", Role::SearchInput),
        ("progressbar", Role::ProgressIndicator),
        ("radio", Role::RadioButton),
        ("deletion", Role::ContentDeletion),
        ("insertion", Role::ContentInsertion),
        ("directory", Role::List),
        ("subscript", Role::GenericContainer),
        ("superscript", Role::GenericContainer),
    ] {
        assert_eq!(role_token(name), Some(AriaRole::Role(expected)), "{name}");
    }
    for name in ["none", "presentation", "None", "PRESENTATION"] {
        assert_eq!(role_token(name), Some(AriaRole::Presentational), "{name}");
    }
}

#[test]
fn abstract_and_unknown_tokens_have_no_role() {
    for name in [
        "command",
        "composite",
        "input",
        "landmark",
        "range",
        "roletype",
        "section",
        "sectionhead",
        "select",
        "structure",
        "widget",
        "window",
        "image",
        "comment",
        "mark",
        "suggestion",
        "doc-abstract",
        "graphics-document",
        "",
        "butto",
    ] {
        assert_eq!(role_token(name), None, "{name}");
    }
}

#[test]
fn the_first_known_token_applies() {
    let button = Some(AriaRole::Role(Role::Button));
    assert_eq!(role(&[("role", "foo button")]), button);
    assert_eq!(role(&[("role", "BUTTON")]), button);
    assert_eq!(role(&[("role", "widget\tlandmark\n button link")]), button);
    assert_eq!(role(&[("role", "  ")]), None);
    assert_eq!(role(&[("role", "widget foo")]), None);
    assert_eq!(role(&[("role", "button\u{a0}link")]), None);
}

#[test]
fn form_and_region_need_a_non_blank_label() {
    assert_eq!(role(&[("role", "form")]), None);
    assert_eq!(role(&[("role", "region"), ("aria-label", " \t")]), None);
    assert_eq!(
        role(&[("role", "region link")]),
        Some(AriaRole::Role(Role::Link))
    );
    assert_eq!(
        role(&[("role", "form"), ("aria-label", "Pay")]),
        Some(AriaRole::Role(Role::Form))
    );
    assert_eq!(
        role(&[("role", "region"), ("aria-label", "Side")]),
        Some(AriaRole::Role(Role::Region))
    );
}

#[test]
fn a_presentational_role_yields_to_a_conflict() {
    let presentational = Some(AriaRole::Presentational);
    assert_eq!(role(&[("role", "none")]), presentational);
    assert_eq!(role(&[("role", "foo presentation")]), presentational);
    assert_eq!(
        role(&[("role", "none"), ("aria-selected", "true")]),
        presentational
    );
    for conflict in [
        "aria-label",
        "aria-hidden",
        "aria-disabled",
        "aria-roledescription",
    ] {
        assert_eq!(role(&[("role", "none button"), (conflict, "")]), None);
        assert_eq!(role(&[("role", "presentation"), (conflict, "x")]), None);
    }
    assert_eq!(read_as(&[("role", "none button")], false, true).role, None);
    assert_eq!(
        read_as(&[("role", "button")], false, true).role,
        Some(AriaRole::Role(Role::Button))
    );
}

#[test]
fn the_root_reads_neither_role_nor_hidden() {
    let root = read_as(
        &[
            ("role", "button"),
            ("aria-hidden", "true"),
            ("aria-label", "Page"),
        ],
        true,
        false,
    );
    assert_eq!(root.role, None);
    assert!(!root.hidden);
    assert_eq!(root.label.as_deref(), Some("Page"));
}

#[test]
fn values_follow_their_rules() {
    let hidden = |value| read(&[("aria-hidden", value)]).hidden;
    assert!(hidden("true") && hidden("TRUE") && hidden("True"));
    assert!(!hidden("false") && !hidden("") && !hidden("yes") && !hidden(" true"));

    let disabled = |value| read(&[("aria-disabled", value)]).disabled;
    assert!(disabled("true") && disabled("TRUE"));
    assert!(!disabled("false") && !disabled(""));

    let selected = |value| read(&[("aria-selected", value)]).selected;
    assert_eq!(selected("true"), Some(true));
    assert_eq!(selected("FALSE"), Some(false));
    assert_eq!(selected("undefined"), None);
    assert_eq!(selected(""), None);
    assert_eq!(read(&[]).selected, None);

    let label = |value| read(&[("aria-label", value)]).label;
    assert_eq!(label("  Go \n"), Some("Go".into()));
    assert_eq!(label(" \t "), None);

    let value = |text| read(&[("aria-valuetext", text)]).value;
    assert_eq!(value(" medium "), Some(" medium ".into()));
    assert_eq!(value(""), None);

    let description = |text| read(&[("aria-roledescription", text)]).role_description;
    assert_eq!(description(" toggle "), Some("toggle".into()));
    assert_eq!(description("  "), None);

    assert_eq!(read(&[]), Aria::default());
}
