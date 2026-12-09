//! The accessibility tree as AccessKit updates. Roles, names, hidden rules
//! and geometry are W3C-layer behaviour and live here, and so do the
//! WAI-ARIA attributes, which this crate reads from each mirror node itself
//! (`aria.rs`). A host's own vocabulary enters as DOM data, as an element's
//! semantics do on the web platform: a role is the `role` attribute the
//! element carries, and the event names that make an element activatable
//! are a list given to `AccessibilityTree::new` and matched against the
//! listeners the mirror records. The tree is derived from a `Mirror` of the
//! DOM and a committed frame (`derive.rs`), on whichever thread holds them,
//! and never reads a `Document`; `rules.rs` builds each node. Each update
//! carries only the nodes that changed, and rectangles are relative to the
//! nearest ancestor with a box in its unscrolled space, so a scroll changes
//! one node. `docs/terminus-architecture.md`, "Accessibility tree", gives the
//! rules.

use crate::tree::document::{Document, NodeId};

mod aria;
#[cfg(test)]
mod aria_tests;
mod derive;
#[cfg(test)]
mod derive_tests;
mod rules;

pub use self::derive::AccessibilityTree;

impl<T> Document<T> {
    #[must_use]
    pub fn accessibility_element(&self, node: NodeId) -> Option<NodeId> {
        self.get(node)?;
        Some(self.hit_target(node))
    }
}
