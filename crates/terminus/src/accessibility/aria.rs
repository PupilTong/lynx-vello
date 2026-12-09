//! The WAI-ARIA 1.2 attributes the accessibility tree reads from a mirror
//! node: `role` and six `aria-*` attributes. They are W3C vocabulary, so this
//! crate reads them itself; a host's default role is a `role` attribute its
//! element carries, read here like an author's.
//!
//! `role` is a token list resolved as Chromium resolves it: the first token,
//! compared ASCII case-insensitively, that names a non-abstract WAI-ARIA 1.2
//! role applies, and unknown or abstract tokens are skipped (WAI-ARIA 1.2
//! §7.1, `AXObject::FirstValidRoleInRoleString`). `form` and `region` count
//! only with a non-blank `aria-label`, as Chromium's name-dependent roles.
//! `none` and `presentation` are presentational unless the element is an
//! editing host or carries one of the global attributes `aria-label`,
//! `aria-hidden`, `aria-disabled` or `aria-roledescription`; then the
//! element has no ARIA role (§5.3.3, `AXObject::DetermineAriaRole`).
//! The root reads neither `role` nor `aria-hidden`, since the tree needs its
//! root node (`AXObject::IsAriaHiddenRoot`).
//!
//! The reader takes an attribute lookup rather than a `MirrorNode`, so the
//! value rules are testable without a mirror, and returns owned strings,
//! because the facts it feeds wait in the derivation between calls.

use accesskit::Role;

pub(super) const ATTRIBUTES: [&str; 7] = [
    "role",
    "aria-label",
    "aria-hidden",
    "aria-disabled",
    "aria-selected",
    "aria-valuetext",
    "aria-roledescription",
];

const CONFLICTING: [&str; 4] = [
    "aria-label",
    "aria-hidden",
    "aria-disabled",
    "aria-roledescription",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AriaRole {
    Role(Role),
    Presentational,
}

pub(super) const ROLES: [(&str, AriaRole); 82] = {
    use AriaRole::{Presentational, Role as R};
    [
        ("alert", R(Role::Alert)),
        ("alertdialog", R(Role::AlertDialog)),
        ("application", R(Role::Application)),
        ("article", R(Role::Article)),
        ("banner", R(Role::Banner)),
        ("blockquote", R(Role::Blockquote)),
        ("button", R(Role::Button)),
        ("caption", R(Role::Caption)),
        ("cell", R(Role::Cell)),
        ("checkbox", R(Role::CheckBox)),
        ("code", R(Role::Code)),
        ("columnheader", R(Role::ColumnHeader)),
        ("combobox", R(Role::ComboBox)),
        ("complementary", R(Role::Complementary)),
        ("contentinfo", R(Role::ContentInfo)),
        ("definition", R(Role::Definition)),
        ("deletion", R(Role::ContentDeletion)),
        ("dialog", R(Role::Dialog)),
        ("directory", R(Role::List)),
        ("document", R(Role::Document)),
        ("emphasis", R(Role::Emphasis)),
        ("feed", R(Role::Feed)),
        ("figure", R(Role::Figure)),
        ("form", R(Role::Form)),
        ("generic", R(Role::GenericContainer)),
        ("grid", R(Role::Grid)),
        ("gridcell", R(Role::GridCell)),
        ("group", R(Role::Group)),
        ("heading", R(Role::Heading)),
        ("img", R(Role::Image)),
        ("insertion", R(Role::ContentInsertion)),
        ("link", R(Role::Link)),
        ("list", R(Role::List)),
        ("listbox", R(Role::ListBox)),
        ("listitem", R(Role::ListItem)),
        ("log", R(Role::Log)),
        ("main", R(Role::Main)),
        ("marquee", R(Role::Marquee)),
        ("math", R(Role::Math)),
        ("meter", R(Role::Meter)),
        ("menu", R(Role::Menu)),
        ("menubar", R(Role::MenuBar)),
        ("menuitem", R(Role::MenuItem)),
        ("menuitemcheckbox", R(Role::MenuItemCheckBox)),
        ("menuitemradio", R(Role::MenuItemRadio)),
        ("navigation", R(Role::Navigation)),
        ("none", Presentational),
        ("note", R(Role::Note)),
        ("option", R(Role::ListBoxOption)),
        ("paragraph", R(Role::Paragraph)),
        ("presentation", Presentational),
        ("progressbar", R(Role::ProgressIndicator)),
        ("radio", R(Role::RadioButton)),
        ("radiogroup", R(Role::RadioGroup)),
        ("region", R(Role::Region)),
        ("row", R(Role::Row)),
        ("rowgroup", R(Role::RowGroup)),
        ("rowheader", R(Role::RowHeader)),
        ("scrollbar", R(Role::ScrollBar)),
        ("search", R(Role::Search)),
        ("searchbox", R(Role::SearchInput)),
        ("separator", R(Role::Splitter)),
        ("slider", R(Role::Slider)),
        ("spinbutton", R(Role::SpinButton)),
        ("status", R(Role::Status)),
        ("strong", R(Role::Strong)),
        ("subscript", R(Role::GenericContainer)),
        ("superscript", R(Role::GenericContainer)),
        ("switch", R(Role::Switch)),
        ("tab", R(Role::Tab)),
        ("table", R(Role::Table)),
        ("tablist", R(Role::TabList)),
        ("tabpanel", R(Role::TabPanel)),
        ("term", R(Role::Term)),
        ("textbox", R(Role::TextInput)),
        ("time", R(Role::Time)),
        ("timer", R(Role::Timer)),
        ("toolbar", R(Role::Toolbar)),
        ("tooltip", R(Role::Tooltip)),
        ("tree", R(Role::Tree)),
        ("treegrid", R(Role::TreeGrid)),
        ("treeitem", R(Role::TreeItem)),
    ]
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Aria {
    pub(super) role: Option<AriaRole>,
    pub(super) label: Option<String>,
    pub(super) hidden: bool,
    pub(super) disabled: bool,
    pub(super) selected: Option<bool>,
    pub(super) value: Option<String>,
    pub(super) role_description: Option<String>,
}

pub(super) fn role_token(token: &str) -> Option<AriaRole> {
    ROLES
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(token))
        .map(|&(_, role)| role)
}

fn non_blank(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim_ascii)
        .filter(|value| !value.is_empty())
        .map(Into::into)
}

fn is_true(value: Option<&str>) -> bool {
    value.is_some_and(|value| value.eq_ignore_ascii_case("true"))
}

impl Aria {
    pub(super) fn read<'a>(
        attribute: impl Fn(&str) -> Option<&'a str>,
        is_root: bool,
        editing: bool,
    ) -> Self {
        let label = non_blank(attribute("aria-label"));
        let role = if is_root {
            None
        } else {
            attribute("role").and_then(|value| {
                let conflicts = editing || CONFLICTING.iter().any(|name| attribute(name).is_some());
                resolve_role(value, label.is_some(), conflicts)
            })
        };
        Self {
            role,
            label,
            hidden: !is_root && is_true(attribute("aria-hidden")),
            disabled: is_true(attribute("aria-disabled")),
            selected: attribute("aria-selected").and_then(|value| {
                if value.eq_ignore_ascii_case("true") {
                    Some(true)
                } else if value.eq_ignore_ascii_case("false") {
                    Some(false)
                } else {
                    None
                }
            }),
            value: attribute("aria-valuetext")
                .filter(|value| !value.is_empty())
                .map(Into::into),
            role_description: non_blank(attribute("aria-roledescription")),
        }
    }

    pub(super) fn presentational(&self) -> bool {
        self.role == Some(AriaRole::Presentational)
    }
}

fn resolve_role(value: &str, labelled: bool, conflicts: bool) -> Option<AriaRole> {
    for token in value.split_ascii_whitespace() {
        match role_token(token) {
            None => {}
            Some(AriaRole::Role(Role::Form | Role::Region)) if !labelled => {}
            Some(AriaRole::Presentational) if conflicts => return None,
            Some(role) => return Some(role),
        }
    }
    None
}
