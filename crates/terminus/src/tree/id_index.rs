//! Tree-scoped `id` attribute index for O(1) `#id` queries and `getElementById`.
//!
//! Each indexed tree scope — the document tree ([`DOCUMENT_NODE_ID`]) and each
//! live [`ShadowRoot`](crate::tree::shadow::ShadowRootData) — maps an `id`
//! [`Atom`] to a [`SmallVec<[NodeId; 1]>`] of connected elements in that scope
//! carrying that `id`, kept sorted in light-tree pre-order.
//!
//! For unique IDs (`len == 1`), lookup and insertion touch zero tree links.
//! Duplicate IDs in the same scope are ordered with O(depth) LCA comparisons via
//! [`Node::index_in`](crate::tree::node::Node::index_in) so `getElementById`
//! and `querySelector` always return the first element in tree order.

use std::cmp::Ordering;

use rustc_hash::FxHashMap;
use smallvec::SmallVec;
use stylo_atoms::Atom;

use crate::tree::arena::{DOCUMENT_NODE_ID, NodeId};
use crate::tree::node::Node;

pub(crate) type ScopeIdMap = FxHashMap<Atom, SmallVec<[NodeId; 1]>>;

#[derive(Default, Debug)]
pub(crate) struct IdIndex {
    document: ScopeIdMap,
    shadows: FxHashMap<NodeId, ScopeIdMap>,
}

impl IdIndex {
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.document.is_empty() && self.shadows.is_empty()
    }

    #[inline]
    pub(crate) fn candidates(&self, scope: NodeId, id: &Atom) -> &[NodeId] {
        let map = if scope == DOCUMENT_NODE_ID {
            Some(&self.document)
        } else {
            self.shadows.get(&scope)
        };
        map.and_then(|entries| entries.get(id))
            .map_or(&[], SmallVec::as_slice)
    }

    #[inline]
    pub(crate) fn first(&self, scope: NodeId, id: &Atom) -> Option<NodeId> {
        self.candidates(scope, id).first().copied()
    }

    pub(crate) fn insert<T>(
        &mut self,
        nodes: &[Option<Node<T>>],
        scope: NodeId,
        id: Atom,
        node: NodeId,
    ) {
        let map = if scope == DOCUMENT_NODE_ID {
            &mut self.document
        } else {
            self.shadows.entry(scope).or_default()
        };
        let bucket = map.entry(id).or_default();
        if bucket.is_empty() {
            bucket.push(node);
            return;
        }
        let last = *bucket.last().expect("bucket was just checked non-empty");
        if cmp_tree_order(nodes, scope, last, node) == Ordering::Less {
            bucket.push(node);
            return;
        }
        match bucket.binary_search_by(|&existing| cmp_tree_order(nodes, scope, existing, node)) {
            Ok(pos) => debug_assert_eq!(
                bucket[pos], node,
                "distinct nodes in one tree scope cannot occupy the same pre-order slot"
            ),
            Err(pos) => bucket.insert(pos, node),
        }
    }

    pub(crate) fn remove(&mut self, scope: NodeId, id: &Atom, node: NodeId) {
        if scope == DOCUMENT_NODE_ID {
            remove_from_map(&mut self.document, id, node);
        } else if let Some(map) = self.shadows.get_mut(&scope) {
            remove_from_map(map, id, node);
            if map.is_empty() {
                self.shadows.remove(&scope);
            }
        }
    }

    pub(crate) fn remove_scope(&mut self, shadow_root: NodeId) {
        if shadow_root != DOCUMENT_NODE_ID {
            self.shadows.remove(&shadow_root);
        }
    }

    #[cfg(test)]
    pub(crate) fn debug_parts(&self) -> (&ScopeIdMap, &FxHashMap<NodeId, ScopeIdMap>) {
        (&self.document, &self.shadows)
    }
}

fn remove_from_map(map: &mut ScopeIdMap, id: &Atom, node: NodeId) {
    let Some(bucket) = map.get_mut(id) else {
        return;
    };
    if bucket.len() == 1 {
        if bucket[0] == node {
            map.remove(id);
        }
    } else if let Some(pos) = bucket.iter().position(|&existing| existing == node) {
        bucket.remove(pos);
        if bucket.is_empty() {
            map.remove(id);
        }
    }
}

fn depth_to_scope<T>(nodes: &[Option<Node<T>>], scope: NodeId, mut current: NodeId) -> usize {
    let mut depth = 0;
    while current != scope {
        let node = nodes
            .get(current.arena_key())
            .and_then(Option::as_ref)
            .expect("indexed node must be live");
        current = node
            .parent_id()
            .expect("indexed node must reach its scope root");
        depth += 1;
    }
    depth
}

fn ancestor_at_depth<T>(nodes: &[Option<Node<T>>], mut current: NodeId, steps: usize) -> NodeId {
    for _ in 0..steps {
        current = nodes[current.arena_key()]
            .as_ref()
            .expect("indexed node must be live")
            .parent_id()
            .expect("ancestor walk stays inside scope");
    }
    current
}

/// Compares the light-tree pre-order position of two nodes in `scope`.
pub(crate) fn cmp_tree_order<T>(
    nodes: &[Option<Node<T>>],
    scope: NodeId,
    a: NodeId,
    b: NodeId,
) -> Ordering {
    if a == b {
        return Ordering::Equal;
    }
    let depth_a = depth_to_scope(nodes, scope, a);
    let depth_b = depth_to_scope(nodes, scope, b);
    let mut cur_a = if depth_a > depth_b {
        ancestor_at_depth(nodes, a, depth_a - depth_b)
    } else {
        a
    };
    let mut cur_b = if depth_b > depth_a {
        ancestor_at_depth(nodes, b, depth_b - depth_a)
    } else {
        b
    };
    if cur_a == cur_b {
        return depth_a.cmp(&depth_b);
    }
    loop {
        let node_a = nodes[cur_a.arena_key()].as_ref().expect("live node");
        let node_b = nodes[cur_b.arena_key()].as_ref().expect("live node");
        let parent_a = node_a.parent_id().expect("live parent");
        let parent_b = node_b.parent_id().expect("live parent");
        if parent_a == parent_b {
            let parent = nodes[parent_a.arena_key()].as_ref().expect("live parent");
            return node_a.index_in(parent).cmp(&node_b.index_in(parent));
        }
        cur_a = parent_a;
        cur_b = parent_b;
    }
}
