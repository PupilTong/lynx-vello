//! The accessibility tree as AccessKit updates. Roles, names, hidden rules
//! and geometry are W3C-layer behaviour and live here; a host's own
//! vocabulary enters only through [`AccessibilityHost`]. Each update carries
//! only the nodes that changed, and rectangles are relative to the nearest
//! ancestor with a box in its unscrolled space, so a scroll changes one node.
//! `docs/terminus-architecture.md`, "Accessibility tree", gives the rules.

use accesskit::{Action, Affine, Role, TreeId, TreeInfo, TreeUpdate};
use euclid::default::{Point2D, Vector2D};
use rustc_hash::FxHashMap;
use seldon::style::visibility;

use crate::editing::InputType;
use crate::html::canvas::CANVAS_TAG;
use crate::html::dialog::DIALOG_TAG;
use crate::layout::{DisplayMode, StyleView, skips_contents};
use crate::tree::document::{Document, NodeId};

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Exposure {
    #[default]
    Auto,
    Force,
    Suppress,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ElementSemantics {
    pub role: Option<Role>,
    pub label: Option<String>,
    pub hidden: bool,
    pub exposure: Exposure,
    pub activatable: bool,
    pub value: Option<String>,
    pub role_description: Option<String>,
    pub disabled: bool,
    pub selected: Option<bool>,
}

pub trait AccessibilityHost<T> {
    fn semantics(&self, document: &Document<T>, element: NodeId) -> ElementSemantics;
}

#[derive(Debug, Default)]
pub(crate) struct AccessibilityState {
    nodes: FxHashMap<accesskit::NodeId, accesskit::Node>,
    focus: Option<accesskit::NodeId>,
}

#[derive(Clone, Copy)]
struct Visit {
    id: NodeId,
    activatable: bool,
    in_scroller: bool,
    presentational: bool,
    origin: Point2D<f32>,
    scroll: Vector2D<f32>,
}

fn node_id(id: NodeId) -> accesskit::NodeId {
    accesskit::NodeId(id.to_bits())
}

impl<T> Document<T> {
    pub fn set_accessibility_active(&mut self, active: bool) {
        if !active {
            self.accessibility = None;
        } else if self.accessibility.is_none() {
            self.accessibility = Some(Box::default());
        }
    }

    #[must_use]
    pub fn accessibility_active(&self) -> bool {
        self.accessibility.is_some()
    }

    pub fn accessibility_update(&mut self, host: &dyn AccessibilityHost<T>) -> Option<TreeUpdate> {
        let mut state = self.accessibility.take()?;
        let update = self.accessibility_walk(host, &mut state);
        self.accessibility = Some(state);
        update
    }

    fn accessibility_walk(
        &self,
        host: &dyn AccessibilityHost<T>,
        state: &mut AccessibilityState,
    ) -> Option<TreeUpdate> {
        let root = self.document_element().id();
        let mut previous = std::mem::take(&mut state.nodes);
        let mut nodes =
            FxHashMap::with_capacity_and_hasher(previous.len(), rustc_hash::FxBuildHasher);
        let mut changed = Vec::new();
        let mut stack = vec![Visit {
            id: root,
            activatable: false,
            in_scroller: false,
            presentational: false,
            origin: Point2D::zero(),
            scroll: Vector2D::zero(),
        }];
        let mut children = Vec::new();
        while let Some(visit) = stack.pop() {
            let (mut node, inner) = self.accessibility_node(host, visit, visit.id == root);
            self.accessible_children(visit.id, &mut children);
            node.set_children(
                children
                    .iter()
                    .map(|&child| node_id(child))
                    .collect::<Vec<_>>(),
            );
            stack.extend(children.drain(..).rev().map(|id| Visit { id, ..inner }));
            let id = node_id(visit.id);
            if previous.remove(&id).as_ref() != Some(&node) {
                changed.push((id, node.clone()));
            }
            nodes.insert(id, node);
        }
        state.nodes = nodes;
        let focus = self
            .focused()
            .map(node_id)
            .filter(|id| state.nodes.contains_key(id))
            .unwrap_or_else(|| node_id(root));
        let first = state.focus.is_none();
        if changed.is_empty() && state.focus == Some(focus) {
            return None;
        }
        state.focus = Some(focus);
        Some(TreeUpdate {
            nodes: changed,
            tree: first.then(|| TreeInfo::new(node_id(root))),
            tree_id: TreeId::ROOT,
            focus,
        })
    }

    fn accessible_children(&self, id: NodeId, children: &mut Vec<NodeId>) {
        let Some(node) = self.get(id) else {
            return;
        };
        let Some(style) = StyleView::try_of(node) else {
            return;
        };
        if node.is_anonymous_box()
            || style.display_mode() == DisplayMode::None
            || skips_contents(node, style.values())
        {
            return;
        }
        let rendered = |child: &crate::tree::node::Node<T>| {
            child.is_element()
                && StyleView::try_of(child)
                    .is_some_and(|style| style.display_mode() != DisplayMode::None)
        };
        if let Some(boxes) = self.arenas().anonymous().layout_children(id) {
            children.extend(
                boxes
                    .iter()
                    .copied()
                    .filter(|&child| self.get(child).is_some_and(rendered)),
            );
        } else {
            children.extend(
                node.flat_children_iter()
                    .filter(|child| rendered(child))
                    .map(crate::tree::node::Node::id),
            );
        }
    }

    #[must_use]
    pub fn accessibility_element(&self, node: NodeId) -> Option<NodeId> {
        self.get(node)?;
        Some(self.hit_target(node))
    }

    fn accessibility_node(
        &self,
        host: &dyn AccessibilityHost<T>,
        visit: Visit,
        is_root: bool,
    ) -> (accesskit::Node, Visit) {
        let id = visit.id;
        let element = self.get(id);
        let semantics = if element.is_some_and(crate::tree::node::Node::is_anonymous_box) {
            ElementSemantics::default()
        } else {
            host.semantics(self, id)
        };
        let visible = self
            .paint_style(id)
            .is_none_or(|style| matches!(*style.get_visibility(), visibility::T::Visible));
        let suppressed = semantics.exposure == Exposure::Suppress || !visible;
        let editing = self.is_editing_host(id);
        let input_type = element
            .filter(|_| editing)
            .map(|node| InputType::parse(node.attribute("type").as_deref()));

        let mut label = semantics.label.filter(|label| !label.is_empty());
        let mut value = semantics.value.filter(|value| !value.is_empty());
        let mut role_description = semantics
            .role_description
            .filter(|description| !description.is_empty());
        let mut disabled = semantics.disabled;
        let mut selected = semantics.selected;
        let mut role = semantics
            .role
            .or_else(|| element.and_then(html_role))
            .or(is_root.then_some(Role::Document));
        if let Some(input_type) = input_type {
            role = Some(input_role(input_type));
            value = (input_type != InputType::Password).then(|| self.host_value(id));
        }
        let mut role = role.unwrap_or(
            if semantics.exposure == Exposure::Force || label.is_some() {
                Role::Group
            } else {
                Role::GenericContainer
            },
        );
        if suppressed {
            role = Role::GenericContainer;
            label = None;
            value = None;
            role_description = None;
            disabled = false;
            selected = None;
        } else if !editing && let Some(text) = self.accessible_text(id) {
            if role == Role::GenericContainer {
                role = Role::Label;
                value = value.or(Some(text));
            } else if label.is_none() {
                label = Some(text);
            }
        }
        if role == Role::Label && value.is_none() {
            value.clone_from(&label);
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
        if semantics.hidden || visit.presentational {
            node.set_hidden();
        }
        if role == Role::Dialog && self.blocks_document(id) {
            node.set_modal();
        }
        if editing && !suppressed {
            node.add_action(Action::Focus);
        }
        let activatable = visit.activatable || semantics.activatable;
        if role != Role::GenericContainer {
            if activatable {
                node.add_action(Action::Click);
            }
            if visit.in_scroller {
                node.add_action(Action::ScrollIntoView);
            }
        }

        let inner = self.place_accessible(
            &mut node,
            Visit {
                activatable,
                presentational: presents_children(role),
                ..visit
            },
            is_root,
        );
        (node, inner)
    }

    fn place_accessible(&self, node: &mut accesskit::Node, visit: Visit, is_root: bool) -> Visit {
        let id = visit.id;
        let scroll_box = self.scroll_box(id);
        let scroll = scroll_box.map_or_else(Vector2D::zero, |scroll_box| scroll_box.offset);
        let mut inner = visit;
        let mut transform = None;
        if let Some(rect) = self.bounding_client_rect(id) {
            let x = f64::from(rect.origin.x) - f64::from(visit.origin.x)
                + f64::from(visit.scroll.x)
                - f64::from(scroll.x);
            let y = f64::from(rect.origin.y) - f64::from(visit.origin.y)
                + f64::from(visit.scroll.y)
                - f64::from(scroll.y);
            transform = Some(Affine::translate((x, y)));
            let left = f64::from(scroll.x);
            let top = f64::from(scroll.y);
            node.set_bounds(accesskit::Rect::new(
                left,
                top,
                left + f64::from(rect.size.width),
                top + f64::from(rect.size.height),
            ));
            inner.origin = rect.origin;
            inner.scroll = scroll;
        }
        if is_root {
            let scale = Affine::scale(f64::from(self.device_pixel_ratio()));
            transform = Some(transform.map_or(scale, |transform| scale * transform));
        }
        if let Some(transform) = transform {
            node.set_transform(transform);
        }
        if let Some(scroll_box) = scroll_box {
            inner.in_scroller = true;
            let max = scroll_box.max_offset();
            node.set_clips_children();
            node.set_scroll_x(f64::from(scroll.x));
            node.set_scroll_x_min(0.0);
            node.set_scroll_x_max(f64::from(max.x));
            node.set_scroll_y(f64::from(scroll.y));
            node.set_scroll_y_min(0.0);
            node.set_scroll_y_max(f64::from(max.y));
        }
        inner
    }

    fn accessible_text(&self, id: NodeId) -> Option<String> {
        self.committed_paragraph(id)?;
        let mut text = self.paragraph_source_text(id)?;
        text.retain(|character| character != '\u{FFFC}');
        (!text.trim().is_empty()).then_some(text)
    }
}

fn input_role(input_type: InputType) -> Role {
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

fn presents_children(role: Role) -> bool {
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

fn html_role<T>(node: &crate::tree::node::Node<T>) -> Option<Role> {
    if node.is_svg_element() {
        return None;
    }
    match node.tag_name()? {
        DIALOG_TAG => Some(Role::Dialog),
        CANVAS_TAG => Some(Role::Canvas),
        _ => None,
    }
}
