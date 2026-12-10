//! The `DOM` domain: node descriptions, the set of nodes the frontend was
//! told about, and the change events found by comparing that set with the
//! document.
//!
//! The agent keeps, per node it described, what it told the frontend (the
//! text, the attributes, the shadow root, the child list or only its length),
//! and finds the changes by comparing that record with the document when the
//! embedder asks. Removals are found top-down before insertions, so a moved
//! node is reported removed and then inserted.
//!
//! The document's record of touched ids (`touched.rs`) bounds the comparison:
//! it visits only the known nodes noted since the last comparison and the
//! nodes above them, top-down in the known tree as a comparison of the whole
//! known tree would, so the events come in that order. A node that left its
//! known parent is found because unlinking or freeing it notes that parent.
//! The record holds ids rather than the changes themselves, because the
//! comparison at commit reports one event for several writes to one node and
//! reads the values in place, so the tree records nothing but an id. The
//! record is on only between `get_document` and `disable`: a document no
//! frontend has requested costs the tree one `Option` test per change.
//!
//! `get_box_model` and `get_node_for_location` read only the document, so
//! they are free functions that do not need the agent.

use std::borrow::Cow;
use std::num::NonZeroU32;

use euclid::default::Point2D;
use rustc_hash::{FxHashMap, FxHashSet};

use super::{Error, connected};
use crate::observe::NodeKind;
use crate::tree::document::{Document, NodeId};
use crate::tree::node::Node as TreeNode;
use crate::tree::shadow::ShadowRootMode;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node<'d> {
    pub node_id: NodeId,
    pub parent_id: Option<NodeId>,
    pub kind: NodeKind,
    pub node_name: &'d str,
    pub node_value: &'d str,
    pub child_node_count: Option<usize>,
    pub children: Option<Vec<Node<'d>>>,
    pub attributes: Option<Vec<(&'d str, Cow<'d, str>)>>,
    pub shadow_roots: Vec<Node<'d>>,
    pub shadow_root_type: Option<ShadowRootMode>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event<'d> {
    SetChildNodes {
        parent_id: NodeId,
        nodes: Vec<Node<'d>>,
    },
    AttributeModified {
        node_id: NodeId,
        name: &'d str,
        value: Cow<'d, str>,
    },
    AttributeRemoved {
        node_id: NodeId,
        name: &'d str,
    },
    CharacterDataModified {
        node_id: NodeId,
        character_data: &'d str,
    },
    ChildNodeCountUpdated {
        node_id: NodeId,
        child_node_count: usize,
    },
    ChildNodeInserted {
        parent_node_id: NodeId,
        previous_node_id: Option<NodeId>,
        node: Node<'d>,
    },
    ChildNodeRemoved {
        parent_node_id: NodeId,
        node_id: NodeId,
    },
    ShadowRootPushed {
        host_id: NodeId,
        root: Node<'d>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BoxModel {
    pub content: [f32; 8],
    pub padding: [f32; 8],
    pub border: [f32; 8],
    pub margin: [f32; 8],
    pub width: i64,
    pub height: i64,
}

#[derive(Debug, Default)]
pub struct DomAgent(Option<Known>);

#[derive(Debug, Default)]
struct Known(FxHashMap<NodeId, Entry>);

#[derive(Debug)]
enum Entry {
    Text(String),
    Parent {
        attributes: Vec<(String, String)>,
        shadow: Option<NodeId>,
        children: Children,
    },
}

#[derive(Debug)]
enum Children {
    Count(usize),
    Sent(Vec<NodeId>),
}

type Events<'e> = dyn FnMut(Event<'_>) + 'e;

impl DomAgent {
    pub fn enable(&mut self) {
        self.0.get_or_insert_default();
    }

    pub fn disable<T>(&mut self, document: Option<&mut Document<T>>) {
        if let Some(document) = document {
            document.record_touched(false);
        }
        self.0 = None;
    }

    pub fn get_document<'d, T>(
        &mut self,
        document: &'d mut Document<T>,
        depth: NonZeroU32,
        pierce: bool,
    ) -> Node<'d> {
        document.record_touched(true);
        let document: &'d Document<T> = document;
        self.0.insert(Known::default()).describe(
            document,
            document.root_node(),
            depth.get(),
            pierce,
        )
    }

    pub fn request_child_nodes<T>(
        &mut self,
        document: &Document<T>,
        node: NodeId,
        depth: NonZeroU32,
        pierce: bool,
        events: &mut Events<'_>,
    ) -> Result<(), Error> {
        let known = self
            .0
            .as_mut()
            .filter(|known| known.0.contains_key(&node))
            .ok_or(Error::NodeNotFound)?;
        let node = connected(document, node).ok_or(Error::NodeNotFound)?;
        known.push_children(document, events, node, depth.get(), pierce);
        Ok(())
    }

    pub fn push_nodes_by_backend_ids_to_frontend<T>(
        &mut self,
        document: &Document<T>,
        backend_node_ids: &[NodeId],
        events: &mut Events<'_>,
    ) -> Result<Vec<Option<NodeId>>, Error> {
        let root = document.root_node().id();
        let known = self
            .0
            .as_mut()
            .filter(|known| known.0.contains_key(&root))
            .ok_or(Error::DocumentNotRequested)?;
        Ok(backend_node_ids
            .iter()
            .map(|&id| known.push_path(document, events, id))
            .collect())
    }

    #[must_use]
    pub fn knows(&self, node: NodeId) -> bool {
        self.0
            .as_ref()
            .is_some_and(|known| known.0.contains_key(&node))
    }

    pub fn document_changed<T>(&mut self, document: &mut Document<T>, events: &mut Events<'_>) {
        let touched = document.take_touched();
        if touched.is_empty() {
            return;
        }
        let document: &Document<T> = document;
        let root = document.root_node().id();
        let Some(known) = self.0.as_mut().filter(|known| known.0.contains_key(&root)) else {
            return;
        };
        let visit = known.paths(document, &touched);
        if visit.contains(&root) {
            known.remove_changed(document, events, root, &visit);
            known.insert_changed(document, events, root, &visit);
        }
    }
}

pub fn get_box_model<T>(document: &Document<T>, node: NodeId) -> Result<BoxModel, Error> {
    let node = connected(document, node).ok_or(Error::NodeNotFound)?;
    let rect = document
        .bounding_client_rect(node.id())
        .ok_or(Error::NoBoxModel)?;
    let [border, padding, margin] =
        document
            .rounded_layout(node.id())
            .map_or([[0.0; 4]; 3], |layout| {
                [layout.border, layout.padding, layout.margin]
                    .map(|edges| [edges.left, edges.top, edges.right, edges.bottom])
            });
    let border_box = [rect.min_x(), rect.min_y(), rect.max_x(), rect.max_y()];
    let inset = |sides: [f32; 4], by: [f32; 4], sign: f32| {
        [
            sides[0] + sign * by[0],
            sides[1] + sign * by[1],
            sides[2] - sign * by[2],
            sides[3] - sign * by[3],
        ]
    };
    let padding_box = inset(border_box, border, 1.0);
    let quad =
        |[left, top, right, bottom]: [f32; 4]| [left, top, right, top, right, bottom, left, bottom];
    #[expect(
        clippy::cast_possible_truncation,
        reason = "a laid-out box size in CSS px, far inside i64; `as` saturates"
    )]
    let [width, height] = [rect.width(), rect.height()].map(|size| size.round() as i64);
    Ok(BoxModel {
        content: quad(inset(padding_box, padding, 1.0)),
        padding: quad(padding_box),
        border: quad(border_box),
        margin: quad(inset(border_box, margin, -1.0)),
        width,
        height,
    })
}

pub fn get_node_for_location<T>(document: &Document<T>, x: f32, y: f32) -> Result<NodeId, Error> {
    let mut node = document
        .elements_from_point(Point2D::new(x, y))
        .first()
        .and_then(|&id| document.get(id))
        .ok_or(Error::NoNodeAtLocation)?;
    while node.is_text_node()
        && let Some(parent) = node.parent_id().and_then(|id| document.get(id))
    {
        node = parent;
    }
    Ok(node.id())
}

impl Known {
    fn describe<'d, T>(
        &mut self,
        document: &'d Document<T>,
        node: &'d TreeNode<T>,
        depth: u32,
        pierce: bool,
    ) -> Node<'d> {
        let id = node.id();
        let (kind, node_name) = if node.is_element() {
            (NodeKind::Element, node.tag_name().unwrap_or_default())
        } else if node.is_text_node() {
            (NodeKind::Text, "#text")
        } else if node.is_document() {
            (NodeKind::Document, "#document")
        } else {
            (NodeKind::ShadowRoot, "#document-fragment")
        };
        let mut description = Node {
            node_id: id,
            parent_id: node.parent_id(),
            kind,
            node_name,
            node_value: node.text().unwrap_or_default(),
            child_node_count: None,
            children: None,
            attributes: None,
            shadow_roots: Vec::new(),
            shadow_root_type: document.shadow_root_mode(id),
        };
        if node.is_text_node() {
            self.0
                .insert(id, Entry::Text(description.node_value.to_owned()));
            return description;
        }
        let attributes: Vec<(&str, Cow<'d, str>)> = node.attributes().collect();
        let shadow = document.shadow_root(id).and_then(|root| document.get(root));
        description.shadow_roots = shadow
            .map(|root| self.describe(document, root, if pierce { depth } else { 0 }, pierce))
            .into_iter()
            .collect();
        let depth = if shadow.is_some() {
            depth.max(1)
        } else {
            depth
        };
        let child_ids = node.child_ids();
        description.child_node_count = Some(child_ids.len());
        let only_text =
            matches!(child_ids, [only] if document.get(*only).is_some_and(TreeNode::is_text_node));
        let children = if depth > 0 || only_text {
            description.children =
                Some(self.describe_children(document, node, depth.saturating_sub(1), pierce));
            Children::Sent(child_ids.to_vec())
        } else {
            Children::Count(child_ids.len())
        };
        self.0.insert(
            id,
            Entry::Parent {
                attributes: attributes
                    .iter()
                    .map(|(name, value)| ((*name).to_owned(), value.clone().into_owned()))
                    .collect(),
                shadow: shadow.map(TreeNode::id),
                children,
            },
        );
        if node.is_element() {
            description.attributes = Some(attributes);
        }
        description
    }

    fn describe_children<'d, T>(
        &mut self,
        document: &'d Document<T>,
        node: &'d TreeNode<T>,
        depth: u32,
        pierce: bool,
    ) -> Vec<Node<'d>> {
        node.child_ids()
            .iter()
            .filter_map(|&child| document.get(child))
            .map(|child| self.describe(document, child, depth, pierce))
            .collect()
    }

    fn push_children<T>(
        &mut self,
        document: &Document<T>,
        events: &mut Events<'_>,
        node: &TreeNode<T>,
        depth: u32,
        pierce: bool,
    ) {
        let id = node.id();
        match self.0.get_mut(&id) {
            Some(Entry::Parent {
                children: Children::Sent(sent),
                ..
            }) => {
                if depth > 1 {
                    for child in sent.clone() {
                        if let Some(child) = document.get(child) {
                            self.push_children(document, events, child, depth - 1, pierce);
                        }
                    }
                }
            }
            Some(Entry::Parent { children, .. }) => {
                *children = Children::Sent(node.child_ids().to_vec());
                let nodes = self.describe_children(document, node, depth - 1, pierce);
                events(Event::SetChildNodes {
                    parent_id: id,
                    nodes,
                });
            }
            Some(Entry::Text(_)) | None => {}
        }
    }

    fn push_path<T>(
        &mut self,
        document: &Document<T>,
        events: &mut Events<'_>,
        id: NodeId,
    ) -> Option<NodeId> {
        let node = connected(document, id)?;
        let mut path = Vec::new();
        let mut at = node;
        while !self.0.contains_key(&at.id()) {
            let parent = at.parent_id().and_then(|id| document.get(id))?;
            path.push(parent);
            at = parent;
        }
        for ancestor in path.into_iter().rev() {
            self.push_children(document, events, ancestor, 1, false);
        }
        self.0.contains_key(&id).then_some(id)
    }

    fn paths<T>(&self, document: &Document<T>, touched: &[NodeId]) -> FxHashSet<NodeId> {
        let mut visit = FxHashSet::default();
        for &id in touched {
            if !self.0.contains_key(&id) {
                continue;
            }
            let mut at = Some(id);
            while let Some(node) = at
                && visit.insert(node)
            {
                at = document.get(node).and_then(TreeNode::parent_id);
            }
        }
        visit
    }

    fn forget(&mut self, id: NodeId) {
        if let Some(entry) = self.0.remove(&id) {
            for child in descendants(&entry) {
                self.forget(child);
            }
        }
    }

    fn remove_changed<T>(
        &mut self,
        document: &Document<T>,
        events: &mut Events<'_>,
        id: NodeId,
        visit: &FxHashSet<NodeId>,
    ) {
        let (Some(node), Some(mut entry)) = (document.get(id), self.0.remove(&id)) else {
            return;
        };
        match &mut entry {
            Entry::Text(data) => {
                let live = node.text().unwrap_or_default();
                if data != live {
                    live.clone_into(data);
                    events(Event::CharacterDataModified {
                        node_id: id,
                        character_data: live,
                    });
                }
            }
            Entry::Parent {
                attributes,
                children,
                ..
            } => {
                attributes.retain(|(name, _)| {
                    let kept = node.attribute(name).is_some();
                    if !kept {
                        events(Event::AttributeRemoved {
                            node_id: id,
                            name: name.as_str(),
                        });
                    }
                    kept
                });
                for (name, value) in node.attributes() {
                    match attributes.iter_mut().find(|(known, _)| known == name) {
                        Some((_, known)) if *known == *value => continue,
                        Some((_, known)) => value.as_ref().clone_into(known),
                        None => attributes.push((name.to_owned(), value.clone().into_owned())),
                    }
                    events(Event::AttributeModified {
                        node_id: id,
                        name,
                        value,
                    });
                }
                let live = node.child_ids();
                match children {
                    Children::Count(count) => {
                        if *count != live.len() {
                            *count = live.len();
                            events(Event::ChildNodeCountUpdated {
                                node_id: id,
                                child_node_count: *count,
                            });
                        }
                    }
                    Children::Sent(sent) if sent.as_slice() == live => {}
                    Children::Sent(sent) => {
                        let positions: FxHashMap<NodeId, usize> = live
                            .iter()
                            .enumerate()
                            .map(|(at, &child)| (child, at))
                            .collect();
                        let mut last = None;
                        sent.retain(|child| {
                            let at = positions.get(child).copied();
                            (at.is_some() && at > last && {
                                last = at;
                                true
                            }) || {
                                events(Event::ChildNodeRemoved {
                                    parent_node_id: id,
                                    node_id: *child,
                                });
                                self.forget(*child);
                                false
                            }
                        });
                    }
                }
            }
        }
        let descend = descendants(&entry);
        self.0.insert(id, entry);
        for child in descend {
            if visit.contains(&child) {
                self.remove_changed(document, events, child, visit);
            }
        }
    }

    fn insert_changed<T>(
        &mut self,
        document: &Document<T>,
        events: &mut Events<'_>,
        id: NodeId,
        visit: &FxHashSet<NodeId>,
    ) {
        let (Some(node), Some(mut entry)) = (document.get(id), self.0.remove(&id)) else {
            return;
        };
        let descend = descendants(&entry);
        if let Entry::Parent {
            shadow, children, ..
        } = &mut entry
        {
            if shadow.is_none()
                && let Some(root) = document.shadow_root(id).and_then(|root| document.get(root))
            {
                *shadow = Some(root.id());
                let root = self.describe(document, root, 0, false);
                events(Event::ShadowRootPushed { host_id: id, root });
            }
            let live = node.child_ids();
            if let Children::Sent(sent) = children
                && sent.as_slice() != live
            {
                let mut previous = None;
                for &child in live {
                    if !self.0.contains_key(&child)
                        && let Some(child) = document.get(child)
                    {
                        let node = self.describe(document, child, 0, false);
                        events(Event::ChildNodeInserted {
                            parent_node_id: id,
                            previous_node_id: previous,
                            node,
                        });
                    }
                    previous = Some(child);
                }
                *sent = live.to_vec();
            }
        }
        self.0.insert(id, entry);
        for child in descend {
            if visit.contains(&child) {
                self.insert_changed(document, events, child, visit);
            }
        }
    }
}

fn descendants(entry: &Entry) -> Vec<NodeId> {
    match entry {
        Entry::Parent {
            shadow,
            children: Children::Sent(sent),
            ..
        } => sent.iter().copied().chain(*shadow).collect(),
        Entry::Parent { shadow, .. } => shadow.iter().copied().collect(),
        Entry::Text(_) => Vec::new(),
    }
}
