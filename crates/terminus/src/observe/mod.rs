//! A record of DOM changes for a consumer on another thread, and the mirror
//! that consumer applies it to (`docs/observer-design.md`, "Document part").
//!
//! While a document is observed, each place that changes a node's identity,
//! links, attributes, text, listeners or element state appends one operation
//! to a log held by `TreeArenas`; an unobserved document holds a null pointer
//! there and pays one test of it at each of those places, with the recording
//! itself out of line. The operations carry only values the tree already
//! holds (`LocalName` and `AttrText` atoms, the listener table's `Arc<str>`
//! spellings), so recording one copies a reference count or, for text that is
//! not an atom, one string, and never formats or parses.
//!
//! What a consumer reads is named by an `Interest`, which is decided before
//! anything is copied. `class` and `style` are the two attributes whose text
//! the tree derives on read (the class list joined, the declaration block
//! serialized); a write that stores them derived is noted per node and read
//! once when the log is taken, so a script writing one inline property after
//! another serializes the block once per batch, not once per write.
//!
//! Anonymous block boxes and `::backdrop` nodes are layout's, not the DOM's:
//! they are filtered at creation and free by their node flags and never reach
//! the link funnels. A snapshot is the same operations for every live DOM node,
//! creations first, then links, so a mirror applies it from empty.
//!
//! A mirror equals the document only if it starts from a snapshot of the same
//! observation and then applies every later batch once, in order. Both are
//! carried by the batches rather than left to the caller: the first batch
//! taken after `observe` is the snapshot, which replaces whatever was logged
//! before it, and each batch names its observation, numbered from a process
//! counter so that two documents never share one, and its place in that
//! observation. `Mirror::apply` refuses a batch that does not continue what
//! the mirror holds.

mod mirror;
mod snapshot;
#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rustc_hash::FxHashSet;
use stylo::LocalName;
use stylo_dom::ElementState;

pub use self::mirror::{Mirror, MirrorError, MirrorNode, NodeKind};
use crate::tree::document::{Document, NodeId};
use crate::tree::node::{AttrText, CLASS, Node, STYLE};

#[derive(Clone, Debug)]
pub struct Interest {
    attributes: Attributes,
    listeners: FxHashSet<Box<str>>,
    state: ElementState,
}

#[derive(Clone, Debug)]
enum Attributes {
    Names(FxHashSet<LocalName>),
    All,
}

impl Default for Attributes {
    fn default() -> Self {
        Self::Names(FxHashSet::default())
    }
}

impl Default for Interest {
    fn default() -> Self {
        Self {
            attributes: Attributes::default(),
            listeners: FxHashSet::default(),
            state: ElementState::empty(),
        }
    }
}

impl Interest {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_all_attributes(mut self) -> Self {
        self.attributes = Attributes::All;
        self
    }

    #[must_use]
    pub fn with_attributes<'a>(mut self, names: impl IntoIterator<Item = &'a str>) -> Self {
        if let Attributes::Names(set) = &mut self.attributes {
            set.extend(names.into_iter().map(LocalName::from));
        }
        self
    }

    #[must_use]
    pub fn with_listeners<'a>(mut self, names: impl IntoIterator<Item = &'a str>) -> Self {
        self.listeners.extend(names.into_iter().map(Box::from));
        self
    }

    #[must_use]
    pub fn with_state(mut self, state: ElementState) -> Self {
        self.state |= state;
        self
    }

    pub(crate) fn wants_attribute(&self, name: &LocalName) -> bool {
        match &self.attributes {
            Attributes::All => true,
            Attributes::Names(set) => set.contains(name),
        }
    }

    pub(crate) fn wants_listener(&self, name: &str) -> bool {
        self.listeners.contains(name)
    }

    pub(crate) const fn state_mask(&self) -> ElementState {
        self.state
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Document,
    Element { tag: LocalName, svg: bool },
    Text,
    ShadowRoot,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Op {
    Create {
        node: NodeId,
        kind: Kind,
    },
    Destroy {
        node: NodeId,
    },
    Insert {
        parent: NodeId,
        index: u32,
        child: NodeId,
    },
    Remove {
        parent: NodeId,
        child: NodeId,
    },
    AttachShadow {
        host: NodeId,
        root: NodeId,
    },
    SetAttribute {
        node: NodeId,
        name: LocalName,
        value: AttrText,
    },
    RemoveAttribute {
        node: NodeId,
        name: LocalName,
    },
    SetText {
        node: NodeId,
        text: Box<str>,
    },
    Listener {
        node: NodeId,
        name: Arc<str>,
        listening: bool,
    },
    State {
        node: NodeId,
        state: ElementState,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Operations {
    observation: u64,
    sequence: u64,
    ops: Vec<Op>,
}

impl Operations {
    #[must_use]
    pub fn len(&self) -> usize {
        self.ops.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    #[must_use]
    pub const fn is_snapshot(&self) -> bool {
        self.sequence == 0
    }
}

static OBSERVATIONS: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Derived {
    Class,
    Style,
}

impl Derived {
    fn name(self) -> &'static LocalName {
        match self {
            Self::Class => &CLASS,
            Self::Style => &STYLE,
        }
    }
}

pub(crate) struct Observation {
    interest: Interest,
    operations: Vec<Op>,
    derived: Vec<(NodeId, Derived)>,
    number: u64,
    sequence: u64,
}

impl Observation {
    fn new(interest: Interest) -> Self {
        Self {
            interest,
            operations: Vec::new(),
            derived: Vec::new(),
            number: OBSERVATIONS.fetch_add(1, Ordering::Relaxed),
            sequence: 0,
        }
    }

    fn batch(&mut self, operations: Vec<Op>) -> Operations {
        let sequence = self.sequence;
        self.sequence += 1;
        Operations {
            observation: self.number,
            sequence,
            ops: operations,
        }
    }

    #[inline(never)]
    pub(crate) fn created<T>(&mut self, node: &Node<T>) {
        push_created(&mut self.operations, &self.interest, node);
    }

    #[inline(never)]
    pub(crate) fn destroyed<T>(&mut self, node: &Node<T>) {
        if !node.is_generated_box() {
            self.operations.push(Op::Destroy { node: node.id() });
        }
    }

    #[inline(never)]
    pub(crate) fn inserted(&mut self, parent: NodeId, index: usize, child: NodeId) {
        self.operations.push(Op::Insert {
            parent,
            index: u32::try_from(index).expect("a node has fewer than u32::MAX children"),
            child,
        });
    }

    #[inline(never)]
    pub(crate) fn removed(&mut self, parent: NodeId, child: NodeId) {
        self.operations.push(Op::Remove { parent, child });
    }

    #[inline(never)]
    pub(crate) fn attached_shadow(&mut self, host: NodeId, root: NodeId) {
        self.operations.push(Op::AttachShadow { host, root });
    }

    #[inline(never)]
    pub(crate) fn attribute(&mut self, node: NodeId, name: &LocalName, value: Option<&AttrText>) {
        if !self.interest.wants_attribute(name) {
            return;
        }
        match value {
            Some(value) if value.is_empty() && (*name == *CLASS || *name == *STYLE) => {
                let derived = if *name == *CLASS {
                    Derived::Class
                } else {
                    Derived::Style
                };
                self.derived.push((node, derived));
            }
            Some(value) => self.operations.push(Op::SetAttribute {
                node,
                name: name.clone(),
                value: value.clone(),
            }),
            None => self.operations.push(Op::RemoveAttribute {
                node,
                name: name.clone(),
            }),
        }
    }

    fn text(&mut self, node: NodeId, text: Box<str>) {
        self.operations.push(Op::SetText { node, text });
    }

    #[inline(never)]
    pub(crate) fn listener(&mut self, node: NodeId, name: &Arc<str>, listening: bool) {
        if self.interest.wants_listener(name) {
            self.operations.push(Op::Listener {
                node,
                name: Arc::clone(name),
                listening,
            });
        }
    }

    fn state(&mut self, node: NodeId, changed: ElementState, state: ElementState) {
        let mask = self.interest.state_mask();
        if changed.intersects(mask) {
            self.operations.push(Op::State {
                node,
                state: state & mask,
            });
        }
    }
}

fn push_created<T>(operations: &mut Vec<Op>, interest: &Interest, node: &Node<T>) {
    if node.is_generated_box() {
        return;
    }
    let id = node.id();
    let kind = if node.is_document() {
        Kind::Document
    } else if node.is_shadow_root() {
        Kind::ShadowRoot
    } else if node.is_text_node() {
        Kind::Text
    } else {
        Kind::Element {
            tag: node
                .local_name
                .clone()
                .expect("an element node carries its local name"),
            svg: node.in_svg_namespace(),
        }
    };
    operations.push(Op::Create { node: id, kind });
    if let Some(text) = node.text().filter(|text| !text.is_empty()) {
        operations.push(Op::SetText {
            node: id,
            text: Box::from(text),
        });
    }
    let state = node.element_state() & interest.state_mask();
    if !state.is_empty() {
        operations.push(Op::State { node: id, state });
    }
}

fn derived_value<T>(node: &Node<T>, name: &LocalName) -> Option<AttrText> {
    node.attr_local_name(name)
        .map(|text| AttrText::from_str(&text))
}

impl<T> Document<T> {
    pub fn observe(&mut self, interest: Interest) {
        self.arenas_mut()
            .set_observation(Some(Box::new(Observation::new(interest))));
    }

    pub fn unobserve(&mut self) {
        self.arenas_mut().set_observation(None);
    }

    #[must_use]
    pub fn is_observed(&self) -> bool {
        self.arenas().is_observed()
    }

    pub fn take_operations(&mut self) -> Option<Operations> {
        let observation = self.arenas_mut().observation_mut()?;
        if observation.sequence == 0 {
            observation.operations.clear();
            observation.derived.clear();
            let snapshot = self.build_snapshot();
            return self
                .arenas_mut()
                .observation_mut()
                .map(|observation| observation.batch(snapshot));
        }
        let mut operations = std::mem::take(&mut observation.operations);
        if !observation.derived.is_empty() {
            let mut derived = std::mem::take(&mut observation.derived);
            derived.sort_unstable_by_key(|&(node, which)| (node.to_bits(), which));
            derived.dedup();
            let tree = self.arenas();
            for &(id, which) in &derived {
                let Some(node) = tree.get(id) else {
                    continue;
                };
                let name = which.name();
                operations.push(match derived_value(node, name) {
                    Some(value) => Op::SetAttribute {
                        node: id,
                        name: name.clone(),
                        value,
                    },
                    None => Op::RemoveAttribute {
                        node: id,
                        name: name.clone(),
                    },
                });
            }
            derived.clear();
            if let Some(observation) = self.arenas_mut().observation_mut() {
                observation.derived = derived;
            }
        }
        let observation = self.arenas_mut().observation_mut()?;
        if operations.is_empty() {
            observation.operations = operations;
            return None;
        }
        Some(observation.batch(operations))
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn record_text(&mut self, id: NodeId) {
        let text = Box::from(self.live(id).text().unwrap_or_default());
        if let Some(observation) = self.arenas_mut().observation_mut() {
            observation.text(id, text);
        }
    }

    #[inline(never)]
    pub(crate) fn record_element_state(&mut self, id: NodeId, changed: ElementState) {
        let state = self.live(id).element_state();
        if let Some(observation) = self.arenas_mut().observation_mut() {
            observation.state(id, changed, state);
        }
    }
}
