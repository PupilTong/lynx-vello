//! The per-node rules of the accessibility tree: the derivation adapts its
//! reads of a mirror node and a box into `Facts`, a placement input and a
//! `Context` inherited from the parent node, and builds the
//! `accesskit::Node` from them here.
//!
//! `Facts` holds the WAI-ARIA attributes read from the mirror node, whether
//! the element has a listener of an activation event, and whether its box
//! is user-scrollable. The role is decided here: an editing host's input
//! role, then a presentational ARIA role, then the ARIA role, then the HTML
//! default, then the document role of the root, then a scroll view for a
//! user-scrollable box, then a group when labelled. A host's default role
//! is a `role` attribute its element definitions write, so it is the ARIA
//! role here. A presentational node keeps the text rule and does not make
//! its own children presentational.
//!
//! What a node passes to its descendants (`Own`) is split from the node
//! itself, so the derivation can keep it in a fixed-size record and decide
//! from it whether a changed node changes its descendants. Geometry is split
//! the same way: a `Placement` is computed, put on a grid, hashed, and only
//! then applied to a node.

use accesskit::{Action, Affine, Role};
use euclid::default::{Point2D, Rect, Vector2D};
use rustc_hash::FxHasher;

use super::aria::{Aria, AriaRole};
use crate::editing::InputType;
use crate::html::canvas::CANVAS_TAG;
use crate::html::dialog::DIALOG_TAG;

const GRID: f64 = 64.0;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Context {
    pub(super) activatable: bool,
    pub(super) in_scroller: bool,
    pub(super) presentational: bool,
    pub(super) origin: Point2D<f32>,
    pub(super) scroll: Vector2D<f32>,
}

#[derive(Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent facts read from the mirror node and the box, not states of one machine"
)]
pub(super) struct Facts {
    pub(super) activatable: bool,
    pub(super) scroller: bool,
    pub(super) aria: Aria,
    pub(super) html_role: Option<Role>,
    pub(super) is_root: bool,
    pub(super) visible: bool,
    pub(super) input_type: Option<InputType>,
    pub(super) modal: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Own {
    pub(super) activatable: bool,
    pub(super) presents_if_visible: bool,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Scroll {
    pub(super) offset: Vector2D<f32>,
    pub(super) max: Vector2D<f32>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Placement {
    translate: Option<[f64; 2]>,
    bounds: Option<[f64; 4]>,
    scroll: Option<[f64; 4]>,
    clips_children: bool,
}

impl Facts {
    fn base_role(&self) -> Role {
        if let Some(input_type) = self.input_type {
            return input_role(input_type);
        }
        match self.aria.role {
            Some(AriaRole::Presentational) => return Role::GenericContainer,
            Some(AriaRole::Role(role)) => return role,
            None => {}
        }
        self.html_role
            .or(self.is_root.then_some(Role::Document))
            .or(self.scroller.then_some(Role::ScrollView))
            .unwrap_or(if self.aria.label.is_some() {
                Role::Group
            } else {
                Role::GenericContainer
            })
    }

    pub(super) fn own(&self) -> Own {
        Own {
            activatable: self.activatable,
            presents_if_visible: presents_children(self.base_role()),
        }
    }
}

pub(super) fn semantic_node(
    facts: Facts,
    context: &Context,
    host_value: impl FnOnce() -> String,
    text: impl FnOnce() -> Option<String>,
) -> accesskit::Node {
    let base_role = facts.base_role();
    let presentational = facts.aria.presentational();
    let Facts {
        activatable,
        aria,
        visible,
        input_type,
        modal,
        ..
    } = facts;
    let suppressed = !visible;
    let editing = input_type.is_some();
    let mut label = aria.label;
    let (mut value, mut selected) = if presentational {
        (None, None)
    } else {
        (aria.value, aria.selected)
    };
    let mut role_description = aria
        .role_description
        .filter(|_| base_role != Role::GenericContainer);
    let mut disabled = aria.disabled;
    if let Some(input_type) = input_type {
        value = (input_type != InputType::Password).then(host_value);
    }
    let mut role = base_role;
    if suppressed {
        role = Role::GenericContainer;
        label = None;
        value = None;
        role_description = None;
        disabled = false;
        selected = None;
    } else if !editing && let Some(text) = text() {
        if role == Role::GenericContainer {
            role = Role::Label;
            value = value.or(Some(text));
        } else if label.is_none() {
            label = Some(text);
        }
    }

    let mut node = accesskit::Node::new(role);
    if let Some(label) = label {
        node.set_label(label);
    }
    if let Some(value) = value {
        node.set_value(value);
    }
    if let Some(description) = role_description {
        node.set_role_description(description);
    }
    if disabled {
        node.set_disabled();
    }
    if let Some(selected) = selected {
        node.set_selected(selected);
    }
    if aria.hidden || context.presentational {
        node.set_hidden();
    }
    if role == Role::Dialog && modal {
        node.set_modal();
    }
    if editing && !suppressed {
        node.add_action(Action::Focus);
    }
    if role != Role::GenericContainer {
        if context.activatable || activatable {
            node.add_action(Action::Click);
        }
        if context.in_scroller {
            node.add_action(Action::ScrollIntoView);
        }
    }
    node
}

pub(super) fn inner(
    context: &Context,
    own: Own,
    visible: bool,
    rect: Option<Rect<f32>>,
    scroll: Option<Scroll>,
) -> Context {
    let (origin, offset) = match rect {
        Some(rect) => (
            rect.origin,
            scroll.map_or_else(Vector2D::zero, |scroll| scroll.offset),
        ),
        None => (context.origin, context.scroll),
    };
    Context {
        activatable: context.activatable || own.activatable,
        in_scroller: context.in_scroller || scroll.is_some(),
        presentational: visible && own.presents_if_visible,
        origin,
        scroll: offset,
    }
}

impl Placement {
    pub(super) fn of(
        rect: Option<Rect<f32>>,
        context: &Context,
        scroll: Option<Scroll>,
        clips_children: bool,
    ) -> Self {
        let offset = scroll.map_or_else(Vector2D::zero, |scroll| scroll.offset);
        let (translate, bounds) = rect.map_or((None, None), |rect| {
            let x = f64::from(rect.origin.x) - f64::from(context.origin.x)
                + f64::from(context.scroll.x)
                - f64::from(offset.x);
            let y = f64::from(rect.origin.y) - f64::from(context.origin.y)
                + f64::from(context.scroll.y)
                - f64::from(offset.y);
            (
                Some([x, y]),
                Some([
                    f64::from(offset.x),
                    f64::from(offset.y),
                    f64::from(rect.size.width),
                    f64::from(rect.size.height),
                ]),
            )
        });
        Self {
            translate,
            bounds,
            scroll: scroll.map(|scroll| {
                [
                    f64::from(scroll.offset.x),
                    f64::from(scroll.offset.y),
                    f64::from(scroll.max.x),
                    f64::from(scroll.max.y),
                ]
            }),
            clips_children: clips_children || scroll.is_some(),
        }
    }

    pub(super) fn snapped(self) -> Self {
        let snap = |value: f64| (value * GRID).round() / GRID + 0.0;
        Self {
            translate: self.translate.map(|values| values.map(snap)),
            bounds: self.bounds.map(|values| values.map(snap)),
            scroll: self.scroll.map(|values| values.map(snap)),
            clips_children: self.clips_children,
        }
    }

    pub(super) fn hash_into(&self, hasher: &mut FxHasher) {
        use std::hash::Hash as _;
        self.translate
            .map(|values| values.map(f64::to_bits))
            .hash(hasher);
        self.bounds
            .map(|values| values.map(f64::to_bits))
            .hash(hasher);
        self.scroll
            .map(|values| values.map(f64::to_bits))
            .hash(hasher);
        self.clips_children.hash(hasher);
    }

    pub(super) fn apply(&self, node: &mut accesskit::Node, root_scale: Option<f32>) {
        let mut transform = self.translate.map(|[x, y]| Affine::translate((x, y)));
        if let Some([left, top, width, height]) = self.bounds {
            node.set_bounds(accesskit::Rect::new(left, top, left + width, top + height));
        }
        if let Some(scale) = root_scale {
            let scale = Affine::scale(f64::from(scale));
            transform = Some(transform.map_or(scale, |transform| scale * transform));
        }
        if let Some(transform) = transform {
            node.set_transform(transform);
        }
        if self.clips_children {
            node.set_clips_children();
        }
        if let Some([x, y, max_x, max_y]) = self.scroll {
            node.set_scroll_x(x);
            node.set_scroll_x_min(0.0);
            node.set_scroll_x_max(max_x);
            node.set_scroll_y(y);
            node.set_scroll_y_min(0.0);
            node.set_scroll_y_max(max_y);
        }
    }
}

const fn input_role(input_type: InputType) -> Role {
    match input_type {
        InputType::Text => Role::TextInput,
        InputType::Password => Role::PasswordInput,
        InputType::Search => Role::SearchInput,
        InputType::Email => Role::EmailInput,
        InputType::Number => Role::NumberInput,
        InputType::Tel => Role::PhoneNumberInput,
        InputType::Url => Role::UrlInput,
    }
}

const fn presents_children(role: Role) -> bool {
    matches!(
        role,
        Role::Button
            | Role::DefaultButton
            | Role::CheckBox
            | Role::Image
            | Role::Math
            | Role::MenuItemCheckBox
            | Role::MenuItemRadio
            | Role::ListBoxOption
            | Role::ProgressIndicator
            | Role::RadioButton
            | Role::ScrollBar
            | Role::Splitter
            | Role::Slider
            | Role::Switch
            | Role::Tab
    )
}

pub(super) fn html_role(tag: Option<&str>, svg: bool) -> Option<Role> {
    if svg {
        return None;
    }
    match tag? {
        DIALOG_TAG => Some(Role::Dialog),
        CANVAS_TAG => Some(Role::Canvas),
        _ => None,
    }
}
