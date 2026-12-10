//! The consumer's copy of what an observation records, built only from
//! operations and holding no reference to the document, so it lives on the
//! thread that applies them.
//!
//! Nodes are keyed by id in one hash map, so an operation finds its node in
//! constant time; inserting into and removing from a child list is linear in
//! that list, and an attribute or listener write is linear in the node's own
//! short list, as on `Node`. Each batch stamps the nodes it reaches with the
//! batch's number, so the list of touched ids holds each id once without a
//! set and without an allocation per operation; it is the input of a consumer
//! that re-derives only what changed.
//!
//! A mirror holds the place it has reached in one observation and applies an
//! increment only if it is the next batch of that observation, since a
//! skipped, repeated or foreign batch would leave it different from the
//! document with no sign of it. A snapshot carries every node, so applying one
//! empties the mirror first and is accepted in any state: it is how a mirror
//! starts, moves to a new observation, and recovers after a refused batch. An
//! insertion past the end of a child list can only come from such a gap; it
//! is refused, and the mirror then refuses increments until the next snapshot,
//! because the batch it was in is only partly applied.
//!
//! Equality compares nodes, with attributes and listener names as sets: a
//! derived `class` or `style` is resolved at the end of its batch, so the
//! order of a node's attributes depends on when it was read, which no reader
//! of the DOM can observe.

use std::fmt;
use std::sync::Arc;

use rustc_hash::FxHashMap;
use stylo::LocalName;
use stylo_dom::ElementState;

use super::{Kind, Op, Operations};
use crate::tree::document::NodeId;
use crate::tree::node::AttrText;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeKind {
    Document,
    Element,
    Text,
    ShadowRoot,
}

#[derive(Clone, Debug)]
pub struct MirrorNode {
    kind: NodeKind,
    tag: Option<LocalName>,
    svg: bool,
    parent: Option<NodeId>,
    children: Vec<NodeId>,
    shadow_root: Option<NodeId>,
    attributes: Vec<(LocalName, AttrText)>,
    text: Option<Box<str>>,
    listeners: Vec<Arc<str>>,
    state: ElementState,
    batch: u32,
}

impl MirrorNode {
    fn new(kind: Kind) -> Self {
        let (kind, tag, svg, text) = match kind {
            Kind::Document => (NodeKind::Document, None, false, None),
            Kind::Element { tag, svg } => (NodeKind::Element, Some(tag), svg, None),
            Kind::Text => (NodeKind::Text, None, false, Some(Box::default())),
            Kind::ShadowRoot => (NodeKind::ShadowRoot, None, false, None),
        };
        Self {
            kind,
            tag,
            svg,
            parent: None,
            children: Vec::new(),
            shadow_root: None,
            attributes: Vec::new(),
            text,
            listeners: Vec::new(),
            state: ElementState::empty(),
            batch: 0,
        }
    }

    #[must_use]
    pub const fn kind(&self) -> NodeKind {
        self.kind
    }

    #[must_use]
    pub fn tag(&self) -> Option<&str> {
        self.tag.as_ref().map(|tag| tag.0.as_ref())
    }

    #[must_use]
    pub const fn is_svg_element(&self) -> bool {
        self.svg
    }

    #[must_use]
    pub const fn parent(&self) -> Option<NodeId> {
        self.parent
    }

    #[must_use]
    pub fn children(&self) -> &[NodeId] {
        &self.children
    }

    #[must_use]
    pub const fn shadow_root(&self) -> Option<NodeId> {
        self.shadow_root
    }

    #[must_use]
    pub fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|(candidate, _)| AsRef::<str>::as_ref(&candidate.0) == name)
            .map(|(_, value)| value.as_str())
    }

    pub fn attributes(&self) -> impl ExactSizeIterator<Item = (&str, &str)> {
        self.attributes
            .iter()
            .map(|(name, value)| (name.0.as_ref(), value.as_str()))
    }

    #[must_use]
    pub fn text(&self) -> Option<&str> {
        self.text.as_deref()
    }

    #[must_use]
    pub fn has_listener(&self, name: &str) -> bool {
        self.listeners.iter().any(|candidate| **candidate == *name)
    }

    pub fn listeners(&self) -> impl ExactSizeIterator<Item = &str> {
        self.listeners.iter().map(AsRef::as_ref)
    }

    #[must_use]
    pub const fn state(&self) -> ElementState {
        self.state
    }

    fn set_attribute(&mut self, name: LocalName, value: AttrText) {
        if let Some(slot) = self
            .attributes
            .iter_mut()
            .find(|(candidate, _)| *candidate == name)
        {
            slot.1 = value;
        } else {
            self.attributes.push((name, value));
        }
    }

    fn remove_attribute(&mut self, name: &LocalName) {
        if let Some(index) = self
            .attributes
            .iter()
            .position(|(candidate, _)| candidate == name)
        {
            self.attributes.swap_remove(index);
        }
    }

    fn set_listening(&mut self, name: Arc<str>, listening: bool) {
        let index = self
            .listeners
            .iter()
            .position(|candidate| *candidate == name);
        match (index, listening) {
            (None, true) => self.listeners.push(name),
            (Some(index), false) => {
                self.listeners.swap_remove(index);
            }
            _ => {}
        }
    }
}

impl PartialEq for MirrorNode {
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.tag == other.tag
            && self.svg == other.svg
            && self.parent == other.parent
            && self.children == other.children
            && self.shadow_root == other.shadow_root
            && self.text == other.text
            && self.state == other.state
            && self.attributes.len() == other.attributes.len()
            && self
                .attributes
                .iter()
                .all(|attribute| other.attributes.contains(attribute))
            && self.listeners.len() == other.listeners.len()
            && self
                .listeners
                .iter()
                .all(|name| other.listeners.contains(name))
    }
}

impl Eq for MirrorNode {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MirrorError {
    NotContinuous,
    Impossible,
}

impl fmt::Display for MirrorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotContinuous => "the batch does not continue the mirror's observation",
            Self::Impossible => "the batch inserts past the end of a mirrored child list",
        })
    }
}

impl std::error::Error for MirrorError {}

#[derive(Clone, Debug, Default)]
pub struct Mirror {
    nodes: FxHashMap<NodeId, MirrorNode>,
    touched: Vec<NodeId>,
    batch: u32,
    expected: Option<(u64, u64)>,
}

impl PartialEq for Mirror {
    fn eq(&self, other: &Self) -> bool {
        self.nodes == other.nodes
    }
}

impl Eq for Mirror {}

impl Mirror {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    #[must_use]
    pub fn get(&self, id: NodeId) -> Option<&MirrorNode> {
        self.nodes.get(&id)
    }

    pub fn ids(&self) -> impl ExactSizeIterator<Item = NodeId> + '_ {
        self.nodes.keys().copied()
    }

    #[must_use]
    pub fn touched(&self) -> &[NodeId] {
        &self.touched
    }

    pub fn apply(&mut self, operations: Operations) -> Result<(), MirrorError> {
        let Operations {
            observation,
            sequence,
            ops,
        } = operations;
        if sequence == 0 {
            self.nodes.clear();
        } else if self.expected != Some((observation, sequence)) {
            return Err(MirrorError::NotContinuous);
        }
        self.expected = None;
        self.touched.clear();
        self.batch = self.batch.wrapping_add(1).max(1);
        for operation in ops {
            self.apply_one(operation)?;
        }
        self.expected = Some((observation, sequence + 1));
        Ok(())
    }

    fn touch(&mut self, id: NodeId) -> Option<&mut MirrorNode> {
        let node = self.nodes.get_mut(&id)?;
        if node.batch != self.batch {
            node.batch = self.batch;
            self.touched.push(id);
        }
        Some(node)
    }

    fn apply_one(&mut self, operation: Op) -> Result<(), MirrorError> {
        match operation {
            Op::Create { node, kind } => {
                self.nodes.insert(node, MirrorNode::new(kind));
                self.touch(node);
            }
            Op::Destroy { node } => {
                self.touch(node);
                let Some(removed) = self.nodes.remove(&node) else {
                    return Ok(());
                };
                if let Some(parent) = removed
                    .parent
                    .and_then(|parent| self.nodes.get_mut(&parent))
                {
                    if parent.shadow_root == Some(node) {
                        parent.shadow_root = None;
                    } else if let Some(index) = parent.children.iter().position(|&id| id == node) {
                        parent.children.remove(index);
                    }
                }
            }
            Op::Insert {
                parent,
                index,
                child,
            } => {
                if let Some(child_node) = self.touch(child) {
                    child_node.parent = Some(parent);
                }
                if let Some(parent_node) = self.touch(parent) {
                    let index = index as usize;
                    if index > parent_node.children.len() {
                        return Err(MirrorError::Impossible);
                    }
                    parent_node.children.insert(index, child);
                }
            }
            Op::Remove { parent, child } => {
                if let Some(child_node) = self.touch(child) {
                    child_node.parent = None;
                }
                if let Some(parent_node) = self.touch(parent)
                    && let Some(index) = parent_node.children.iter().position(|&id| id == child)
                {
                    parent_node.children.remove(index);
                }
            }
            Op::AttachShadow { host, root } => {
                if let Some(root_node) = self.touch(root) {
                    root_node.parent = Some(host);
                }
                if let Some(host_node) = self.touch(host) {
                    host_node.shadow_root = Some(root);
                }
            }
            Op::SetAttribute { node, name, value } => {
                if let Some(node) = self.touch(node) {
                    node.set_attribute(name, value);
                }
            }
            Op::RemoveAttribute { node, name } => {
                if let Some(node) = self.touch(node) {
                    node.remove_attribute(&name);
                }
            }
            Op::SetText { node, text } => {
                if let Some(node) = self.touch(node) {
                    node.text = Some(text);
                }
            }
            Op::Listener {
                node,
                name,
                listening,
            } => {
                if let Some(node) = self.touch(node) {
                    node.set_listening(name, listening);
                }
            }
            Op::State { node, state } => {
                if let Some(node) = self.touch(node) {
                    node.state = state;
                }
            }
        }
        Ok(())
    }
}
