//! Every live DOM node as operations a mirror applies from empty: each
//! creation with its text and state, then attributes and listeners, then the
//! child lists in order and the shadow roots, so every link names nodes that
//! already exist. This is the one page-proportional pass on the document's
//! thread, run when a consumer attaches or changes its interest.
//!
//! Tests also build a mirror from it directly, without taking a batch, so
//! they can compare that mirror with one kept up to date while the observation
//! under test continues where it was.

#[cfg(test)]
use super::{Mirror, Operations};
use super::{Op, derived_value, push_created};
use crate::tree::document::Document;
use crate::tree::node::{CLASS, STYLE};

impl<T> Document<T> {
    pub(super) fn build_snapshot(&self) -> Vec<Op> {
        let tree = self.arenas();
        let Some(observation) = tree.observation() else {
            return Vec::new();
        };
        let interest = &observation.interest;
        let mut operations = Vec::with_capacity(tree.nodes().len() * 2);
        for (key, node) in tree.nodes() {
            if node.id().arena_key() != key {
                continue;
            }
            push_created(&mut operations, interest, node);
            if node.is_generated_box() {
                continue;
            }
            for attr in &node.attrs {
                if !interest.wants_attribute(&attr.local_name) {
                    continue;
                }
                let value = if attr.value.is_empty()
                    && (attr.local_name == *CLASS || attr.local_name == *STYLE)
                {
                    derived_value(node, &attr.local_name)
                        .expect("a listed attribute reads back a value")
                } else {
                    attr.value.clone()
                };
                operations.push(Op::SetAttribute {
                    node: node.id(),
                    name: attr.local_name.clone(),
                    value,
                });
            }
        }
        self.listeners.snapshot_into(interest, &mut operations);
        for (key, node) in tree.nodes() {
            if node.id().arena_key() != key || node.is_generated_box() {
                continue;
            }
            for (index, &child) in node.child_ids().iter().enumerate() {
                operations.push(Op::Insert {
                    parent: node.id(),
                    index: u32::try_from(index).expect("a node has fewer than u32::MAX children"),
                    child,
                });
            }
            if let Some(root) = node.shadow_root_id() {
                operations.push(Op::AttachShadow {
                    host: node.id(),
                    root,
                });
            }
        }
        operations
    }

    #[cfg(test)]
    pub(crate) fn fresh_mirror(&self) -> Mirror {
        let mut mirror = Mirror::new();
        mirror
            .apply(Operations {
                observation: 0,
                sequence: 0,
                ops: self.build_snapshot(),
            })
            .expect("a snapshot is always accepted");
        mirror
    }
}
