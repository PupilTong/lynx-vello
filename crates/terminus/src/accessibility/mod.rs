//! The accessibility tree as AccessKit updates. Roles, names, hidden rules
//! and geometry are W3C-layer behaviour and live here; a host's own
//! vocabulary enters only through `SemanticsHost`, which reads a mirror
//! node. The tree is derived from a `Mirror` of the DOM and a committed
//! frame (`derive.rs`), on whichever thread holds them, and never reads a
//! `Document`; `rules.rs` builds each node. Each update carries only the
//! nodes that changed, and rectangles are relative to the nearest ancestor
//! with a box in its unscrolled space, so a scroll changes one node.
//! `docs/terminus-architecture.md`, "Accessibility tree", gives the rules.

use accesskit::Role;

use crate::tree::document::{Document, NodeId};

mod derive;
#[cfg(test)]
mod derive_tests;
mod rules;

pub use self::derive::{AccessibilityTree, SemanticsHost};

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

impl<T> Document<T> {
    #[must_use]
    pub fn accessibility_element(&self, node: NodeId) -> Option<NodeId> {
        self.get(node)?;
        Some(self.hit_target(node))
    }
}
