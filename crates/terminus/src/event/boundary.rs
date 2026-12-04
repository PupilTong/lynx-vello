//! The events one boundary change dispatches: a pointer that was over one node
//! and is now over another, or over none.
//!
//! The painting side decides that a pointer's node changed; this module decides
//! which events that change owes, at which nodes and in which order, because
//! that needs the tree. The host dispatches them; nothing here calls anyone.
//!
//! For a change from `from` to `to` ([`Document::boundary_events`]), in order:
//!
//! 1. `out` at `from` (Pointer Events Level 3 §4.2.8 `pointerout`).
//! 2. `leave` at each inclusive ancestor element of `from` that is not an inclusive ancestor of
//!    `to`, innermost first (§4.2.9 `pointerleave`: the pointer left the element and all of its
//!    descendants).
//! 3. `over` at `to` (§4.2.1 `pointerover`).
//! 4. `enter` at each inclusive ancestor element of `to` that is not an inclusive ancestor of
//!    `from`, outermost first (§4.2.2 `pointerenter`).
//!
//! That is the order Pointer Events Level 4's mouse event order gives for its
//! nested-element example (`mouseenter` at A, B, C entering C inside B inside A,
//! `mouseleave` at C, B, A leaving it), applied to the pointer events and to the
//! compatibility mouse events alike ([`BoundaryKind::pointer_name`],
//! [`BoundaryKind::mouse_name`]). `over` and `out` bubble and are composed;
//! `enter` and `leave` do neither (§4.1.3.1, and the mouse events' tables).
//!
//! The ancestors are the event path's parents, composed — the walk
//! [`Document::nearest_common_event_ancestor`] takes — so a slotted node's
//! ancestors pass through its slot and a shadow tree's through its host, and
//! the shadow roots and the document node on that walk receive nothing: an
//! `enter` or a `leave` is dispatched to elements. A node freed since the
//! change was decided receives nothing and has no ancestors. A host that has
//! no listener for `enter` or for `leave` asks for neither expansion, so a
//! deep tree costs nothing for a name nobody hears.

use smallvec::SmallVec;

use crate::tree::document::{Document, NodeId};
use crate::tree::node::Node;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoundaryKind {
    Out,
    Leave,
    Over,
    Enter,
}

impl BoundaryKind {
    #[must_use]
    pub const fn pointer_name(self) -> &'static str {
        match self {
            Self::Out => "pointerout",
            Self::Leave => "pointerleave",
            Self::Over => "pointerover",
            Self::Enter => "pointerenter",
        }
    }

    #[must_use]
    pub const fn mouse_name(self) -> &'static str {
        match self {
            Self::Out => "mouseout",
            Self::Leave => "mouseleave",
            Self::Over => "mouseover",
            Self::Enter => "mouseenter",
        }
    }

    #[must_use]
    pub const fn bubbles(self) -> bool {
        matches!(self, Self::Out | Self::Over)
    }

    #[must_use]
    pub const fn composed(self) -> bool {
        matches!(self, Self::Out | Self::Over)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoundaryEvent {
    pub kind: BoundaryKind,
    pub target: NodeId,
}

pub type BoundaryEvents = SmallVec<[BoundaryEvent; 8]>;

impl<T> Document<T> {
    #[must_use]
    pub fn boundary_events(
        &self,
        from: Option<NodeId>,
        to: Option<NodeId>,
        leave: bool,
        enter: bool,
    ) -> BoundaryEvents {
        let mut events = BoundaryEvents::new();
        let from = from.filter(|&node| self.contains_node(node));
        let to = to.filter(|&node| self.contains_node(node));
        if from == to {
            return events;
        }
        let chain = |node: Option<NodeId>| {
            node.filter(|_| leave || enter)
                .map(|node| self.inclusive_event_ancestors(node))
                .unwrap_or_default()
        };
        let from_chain = chain(from);
        let to_chain = chain(to);
        let is_element = |node: NodeId| self.get(node).is_some_and(Node::is_element);
        if let Some(from) = from {
            events.push(BoundaryEvent {
                kind: BoundaryKind::Out,
                target: from,
            });
        }
        if leave {
            events.extend(
                from_chain
                    .iter()
                    .copied()
                    .filter(|&node| !to_chain.contains(&node) && is_element(node))
                    .map(|target| BoundaryEvent {
                        kind: BoundaryKind::Leave,
                        target,
                    }),
            );
        }
        if let Some(to) = to {
            events.push(BoundaryEvent {
                kind: BoundaryKind::Over,
                target: to,
            });
        }
        if enter {
            events.extend(
                to_chain
                    .iter()
                    .rev()
                    .copied()
                    .filter(|&node| !from_chain.contains(&node) && is_element(node))
                    .map(|target| BoundaryEvent {
                        kind: BoundaryKind::Enter,
                        target,
                    }),
            );
        }
        events
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::{BoundaryEvent, BoundaryKind};
    use crate::tree::document::tests::device;
    use crate::tree::document::{Document, NodeId};
    use crate::tree::shadow::ShadowRootMode;

    struct Tree {
        document: Document<()>,
        page: NodeId,
        a: NodeId,
        b: NodeId,
        c: NodeId,
        sibling: NodeId,
    }

    fn tree() -> Tree {
        let mut document: Document<()> = Document::new(device(), "page", ());
        let page = document.document_element().id();
        let a = document.create_element("view", ());
        let b = document.create_element("view", ());
        let c = document.create_element("view", ());
        let sibling = document.create_element("view", ());
        document.append_child(page, a);
        document.append_child(a, b);
        document.append_child(b, c);
        document.append_child(a, sibling);
        Tree {
            document,
            page,
            a,
            b,
            c,
            sibling,
        }
    }

    fn trace(events: &[BoundaryEvent], names: &[(NodeId, &str)]) -> Vec<String> {
        events
            .iter()
            .map(|event| {
                let name = names
                    .iter()
                    .find(|(node, _)| *node == event.target)
                    .map_or("?", |(_, name)| name);
                format!("{}@{name}", event.kind.pointer_name())
            })
            .collect()
    }

    fn names(tree: &Tree) -> Vec<(NodeId, &'static str)> {
        vec![
            (tree.page, "page"),
            (tree.a, "a"),
            (tree.b, "b"),
            (tree.c, "c"),
            (tree.sibling, "sibling"),
        ]
    }

    #[test]
    fn entering_a_nested_element_from_outside_enters_every_ancestor_outermost_first() {
        let tree = tree();
        let events = tree
            .document
            .boundary_events(None, Some(tree.c), true, true);
        assert_eq!(
            trace(&events, &names(&tree)),
            [
                "pointerover@c",
                "pointerenter@page",
                "pointerenter@a",
                "pointerenter@b",
                "pointerenter@c"
            ],
            "the document node on the walk is no element and receives nothing"
        );
    }

    #[test]
    fn leaving_the_view_leaves_every_ancestor_innermost_first() {
        let tree = tree();
        let events = tree
            .document
            .boundary_events(Some(tree.c), None, true, true);
        assert_eq!(
            trace(&events, &names(&tree)),
            [
                "pointerout@c",
                "pointerleave@c",
                "pointerleave@b",
                "pointerleave@a",
                "pointerleave@page"
            ]
        );
    }

    #[test]
    fn moving_between_cousins_leaves_and_enters_below_the_common_ancestor() {
        let tree = tree();
        let events = tree
            .document
            .boundary_events(Some(tree.c), Some(tree.sibling), true, true);
        assert_eq!(
            trace(&events, &names(&tree)),
            [
                "pointerout@c",
                "pointerleave@c",
                "pointerleave@b",
                "pointerover@sibling",
                "pointerenter@sibling"
            ]
        );
    }

    #[test]
    fn moving_into_a_child_enters_the_child_alone_and_leaves_nothing() {
        let tree = tree();
        let events = tree
            .document
            .boundary_events(Some(tree.b), Some(tree.c), true, true);
        assert_eq!(
            trace(&events, &names(&tree)),
            ["pointerout@b", "pointerover@c", "pointerenter@c"]
        );
        let events = tree
            .document
            .boundary_events(Some(tree.c), Some(tree.b), true, true);
        assert_eq!(
            trace(&events, &names(&tree)),
            ["pointerout@c", "pointerleave@c", "pointerover@b"]
        );
    }

    #[test]
    fn an_expansion_nobody_asked_for_is_not_computed() {
        let tree = tree();
        let events = tree
            .document
            .boundary_events(Some(tree.c), Some(tree.sibling), false, false);
        assert_eq!(
            trace(&events, &names(&tree)),
            ["pointerout@c", "pointerover@sibling"]
        );
        let events = tree
            .document
            .boundary_events(Some(tree.c), Some(tree.sibling), false, true);
        assert_eq!(
            trace(&events, &names(&tree)),
            [
                "pointerout@c",
                "pointerover@sibling",
                "pointerenter@sibling"
            ]
        );
        let events = tree
            .document
            .boundary_events(Some(tree.c), Some(tree.sibling), true, false);
        assert_eq!(
            trace(&events, &names(&tree)),
            [
                "pointerout@c",
                "pointerleave@c",
                "pointerleave@b",
                "pointerover@sibling"
            ]
        );
    }

    #[test]
    fn a_freed_node_receives_nothing_and_has_no_ancestors() {
        let mut tree = tree();
        let c = tree.c;
        tree.document.drop_element(c);
        let events = tree
            .document
            .boundary_events(Some(c), Some(tree.sibling), true, true);
        assert_eq!(
            trace(&events, &names(&tree)),
            [
                "pointerover@sibling",
                "pointerenter@page",
                "pointerenter@a",
                "pointerenter@sibling"
            ]
        );
        assert!(
            tree.document
                .boundary_events(Some(c), None, true, true)
                .is_empty()
        );
    }

    #[test]
    fn a_shadow_tree_is_left_through_its_host_and_its_root_receives_nothing() {
        let mut tree = tree();
        let host = tree.sibling;
        let root = tree.document.attach_shadow(host, ShadowRootMode::Open);
        let inner = tree.document.create_element("view", ());
        tree.document.append_child(root, inner);
        let mut names = names(&tree);
        names.push((inner, "inner"));
        names.push((root, "root"));
        let events = tree
            .document
            .boundary_events(Some(tree.c), Some(inner), true, true);
        assert_eq!(
            trace(&events, &names),
            [
                "pointerout@c",
                "pointerleave@c",
                "pointerleave@b",
                "pointerover@inner",
                "pointerenter@sibling",
                "pointerenter@inner"
            ]
        );
    }

    #[test]
    fn over_and_out_bubble_and_compose_and_enter_and_leave_do_neither() {
        for kind in [BoundaryKind::Out, BoundaryKind::Over] {
            assert!(kind.bubbles() && kind.composed());
        }
        for kind in [BoundaryKind::Leave, BoundaryKind::Enter] {
            assert!(!kind.bubbles() && !kind.composed());
        }
        assert_eq!(
            [
                BoundaryKind::Out,
                BoundaryKind::Leave,
                BoundaryKind::Over,
                BoundaryKind::Enter
            ]
            .map(BoundaryKind::mouse_name),
            ["mouseout", "mouseleave", "mouseover", "mouseenter"]
        );
    }
}
