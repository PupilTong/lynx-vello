//! The accessibility tree derived without the document: from a `Mirror` of
//! the DOM, a committed frame's box tree and scroll slots, the consumer's
//! scroll offsets, and the WAI-ARIA attributes and listeners of the mirror
//! nodes (`docs/observer-design.md`, "Accessibility on the observer
//! thread"). It holds only `Send` data, so it runs on whichever thread holds
//! the mirror. A host states once, at construction, the event names whose
//! listeners make an element activatable; the interest it observes with
//! records those listeners and the ARIA attributes, so a change of either
//! reaches the derivation as a marked node.
//!
//! Nodes are the element and anonymous boxes of the box tree that lie in the
//! scroll windows, so a long list sends the rows near its scrollport and not
//! every row. The rules per node are `rules.rs`.
//!
//! Between updates it keeps, per node, a fixed-size record: a hash of what
//! places the node and shapes its structure, the node's box index, and the
//! two flags its own semantics pass to its descendants. The key also holds
//! whether the box is user-scrollable, which decides the scroll view role
//! and can change while the slot and the placement stay. It keeps no
//! `accesskit::Node`, so the unchanged case allocates nothing and the
//! retained memory does not grow with the size of a node's data. A new box
//! tree or new scroll offsets run one pass over the boxes that recomputes
//! each key and builds only the nodes whose key differs or whose mirror node
//! was marked. Marked nodes alone, with the same box tree and offsets, are
//! rebuilt from per-box values the last pass left (subtree ends, rectangles,
//! inherited contexts), unless their semantics change what their descendants
//! inherit; then the pass runs.
//!
//! Translations, bounds and scroll values are put on a 1/64 CSS px grid
//! before they are hashed and emitted, so a node whose position relative to
//! its scrolled ancestor did not change gets the same key at any offset.
//!
//! A paragraph's text is the mirror text of the visible text boxes it lays
//! out, through its inline content, in box order. Text and visibility changes
//! reach the frame as a new box tree, so its hash is computed once per box
//! tree.
//!
//! A box tree without boxes (the document element is `display: none`)
//! derives the document element alone, so a consumer drops the nodes it was
//! shown; it is sent once until boxes return, and the per-node records are
//! dropped so that the next pass builds every node.

use std::hash::{Hash as _, Hasher as _};
use std::sync::Arc;

use accesskit::{TreeId, TreeInfo, TreeUpdate};
use euclid::default::{Box2D, Rect, Vector2D};
use rustc_hash::{FxHashMap, FxHasher};
use stylo_dom::ElementState;

use super::aria::{self, Aria};
use super::rules::{self, Context, Facts, Own, Placement, Scroll};
use crate::editing::{InputType, makes_host};
use crate::observe::{Interest, Mirror, MirrorNode, NodeKind};
use crate::tree::document::{DOCUMENT_ELEMENT_NODE_ID, NodeId};
use crate::visual::{BoxTree, CommittedFrame, RenderedBox, ScrollSlot};

const SEEN: u8 = 1;
const MARKED: u8 = 2;
const ACTIVATES: u8 = 4;
const PRESENTS: u8 = 8;

#[derive(Clone, Copy, Debug)]
struct Record {
    key: u64,
    index: u32,
    flags: u8,
}

impl Record {
    const fn own(self) -> Own {
        Own {
            activatable: self.flags & ACTIVATES != 0,
            presents_if_visible: self.flags & PRESENTS != 0,
        }
    }
}

const fn own_flags(own: Own) -> u8 {
    (if own.activatable { ACTIVATES } else { 0 })
        | (if own.presents_if_visible { PRESENTS } else { 0 })
}

#[derive(Clone, Copy, Debug, Default)]
struct Placed {
    rect: Option<Rect<f32>>,
    visible: bool,
    node: bool,
    inner: Context,
}

#[derive(Debug)]
pub struct AccessibilityTree {
    activation: &'static [&'static str],
    records: FxHashMap<NodeId, Record>,
    seen: u8,
    marked: Vec<NodeId>,
    focus_candidate: Option<NodeId>,
    focus: Option<accesskit::NodeId>,
    root: Option<NodeId>,
    boxes: Option<Arc<BoxTree>>,
    offsets: Vec<Vector2D<f32>>,
    ends: Vec<u32>,
    text_hashes: Vec<u64>,
    slot_boxes: Vec<u32>,
    placed: Vec<Placed>,
    windows: Vec<Option<Box2D<f32>>>,
    children: Vec<accesskit::NodeId>,
    pending: Vec<(NodeId, usize, Facts)>,
}

fn node_id(id: NodeId) -> accesskit::NodeId {
    accesskit::NodeId(id.to_bits())
}

fn to_index(value: usize) -> u32 {
    u32::try_from(value).expect("a frame cannot hold 2^32 boxes")
}

impl AccessibilityTree {
    #[must_use]
    pub fn new(activation: &'static [&'static str]) -> Self {
        Self {
            activation,
            records: FxHashMap::default(),
            seen: 0,
            marked: Vec::new(),
            focus_candidate: None,
            focus: None,
            root: None,
            boxes: None,
            offsets: Vec::new(),
            ends: Vec::new(),
            text_hashes: Vec::new(),
            slot_boxes: Vec::new(),
            placed: Vec::new(),
            windows: Vec::new(),
            children: Vec::new(),
            pending: Vec::new(),
        }
    }

    #[must_use]
    pub fn interest(activation: &[&str]) -> Interest {
        Interest::new()
            .with_listeners(activation.iter().copied())
            .with_attributes(["contenteditable", "type"])
            .with_attributes(aria::ATTRIBUTES)
            .with_state(ElementState::FOCUS | ElementState::MODAL)
    }

    pub fn mark(&mut self, touched: &[NodeId]) {
        for id in touched {
            if let Some(record) = self.records.get_mut(id) {
                record.flags |= MARKED;
            }
        }
        self.marked.extend_from_slice(touched);
    }

    pub fn update(
        &mut self,
        mirror: &Mirror,
        frame: &CommittedFrame,
        offset_of: &dyn Fn(&ScrollSlot) -> Option<Vector2D<f32>>,
    ) -> Option<TreeUpdate> {
        let tree = Arc::clone(frame.box_tree()?);
        let first = self.boxes.is_none();
        let Some(root) = tree.boxes().first().map(RenderedBox::node) else {
            return self.update_empty(tree, mirror, first);
        };
        let same_tree = self
            .boxes
            .as_ref()
            .is_some_and(|boxes| Arc::ptr_eq(boxes, &tree));
        let moved = self.read_offsets(frame, offset_of);
        self.track_focus(mirror, first);
        let mut nodes = Vec::new();
        if !same_tree || moved {
            if !same_tree {
                self.index(&tree, mirror, frame);
                self.boxes = Some(Arc::clone(&tree));
            }
            self.pass(&tree, mirror, frame, offset_of, &mut nodes);
        } else if !self.marked.is_empty() && !self.rebuild_marked(&tree, mirror, frame, &mut nodes)
        {
            self.pass(&tree, mirror, frame, offset_of, &mut nodes);
        }
        self.marked.clear();
        let focus = node_id(
            self.focus_candidate
                .filter(|id| self.records.contains_key(id))
                .unwrap_or(root),
        );
        let new_root = self.root != Some(root);
        if nodes.is_empty() && self.focus == Some(focus) && !new_root {
            return None;
        }
        self.focus = Some(focus);
        self.root = Some(root);
        Some(TreeUpdate {
            nodes,
            tree: new_root.then(|| TreeInfo::new(node_id(root))),
            tree_id: TreeId::ROOT,
            focus,
        })
    }

    fn update_empty(
        &mut self,
        tree: Arc<BoxTree>,
        mirror: &Mirror,
        first: bool,
    ) -> Option<TreeUpdate> {
        self.track_focus(mirror, first);
        self.marked.clear();
        let was_empty = self
            .boxes
            .replace(tree)
            .is_some_and(|boxes| boxes.boxes().is_empty());
        if was_empty {
            return None;
        }
        self.records.clear();
        self.offsets.clear();
        self.ends.clear();
        self.text_hashes.clear();
        self.slot_boxes.clear();
        self.placed.clear();
        self.windows.clear();
        let root = DOCUMENT_ELEMENT_NODE_ID;
        let facts = Facts {
            activatable: false,
            scroller: false,
            aria: Aria::default(),
            html_role: None,
            is_root: true,
            visible: true,
            input_type: None,
            modal: false,
        };
        let node = rules::semantic_node(facts, &Context::default(), String::new, || None);
        let focus = node_id(root);
        let new_root = self.root != Some(root);
        self.focus = Some(focus);
        self.root = Some(root);
        Some(TreeUpdate {
            nodes: vec![(focus, node)],
            tree: new_root.then(|| TreeInfo::new(focus)),
            tree_id: TreeId::ROOT,
            focus,
        })
    }

    fn read_offsets(
        &mut self,
        frame: &CommittedFrame,
        offset_of: &dyn Fn(&ScrollSlot) -> Option<Vector2D<f32>>,
    ) -> bool {
        let slots = frame.scroll_slots();
        let mut moved = slots.len() != self.offsets.len();
        self.offsets.resize(slots.len(), Vector2D::zero());
        for (slot, stored) in slots.iter().zip(&mut self.offsets) {
            let offset = offset_of(slot).map_or(slot.offset, |offset| slot.wrap(offset));
            if *stored != offset {
                *stored = offset;
                moved = true;
            }
        }
        moved
    }

    fn track_focus(&mut self, mirror: &Mirror, first: bool) {
        let focused = |id: &NodeId| {
            mirror
                .get(*id)
                .is_some_and(|node| node.state().contains(ElementState::FOCUS))
        };
        if first {
            self.focus_candidate = mirror.ids().find(focused);
            return;
        }
        for id in &self.marked {
            if focused(id) {
                self.focus_candidate = Some(*id);
            } else if self.focus_candidate == Some(*id) {
                self.focus_candidate = None;
            }
        }
    }

    fn index(&mut self, tree: &BoxTree, mirror: &Mirror, frame: &CommittedFrame) {
        let boxes = tree.boxes();
        self.ends.clear();
        self.ends.extend((1..=boxes.len()).map(to_index));
        for (at, entry) in boxes.iter().enumerate().rev() {
            if let Some(parent) = entry.parent() {
                self.ends[parent] = self.ends[parent].max(self.ends[at]);
            }
        }
        self.slot_boxes.clear();
        self.slot_boxes.resize(frame.scroll_slots().len(), u32::MAX);
        for (at, entry) in boxes.iter().enumerate() {
            if let Some(slot) = entry.scroll_slot() {
                self.slot_boxes[slot as usize] = to_index(at);
            }
        }
        self.text_hashes.clear();
        for (at, entry) in boxes.iter().enumerate() {
            let mut hasher = FxHasher::default();
            if !entry.is_text() && !entry.is_inline() {
                paragraph_pieces(tree, &self.ends, mirror, at, |piece| {
                    hasher.write(piece.as_bytes());
                });
            }
            self.text_hashes.push(hasher.finish());
        }
    }

    fn pass(
        &mut self,
        tree: &BoxTree,
        mirror: &Mirror,
        frame: &CommittedFrame,
        offset_of: &dyn Fn(&ScrollSlot) -> Option<Vector2D<f32>>,
        nodes: &mut Vec<(accesskit::NodeId, accesskit::Node)>,
    ) {
        let boxes = tree.boxes();
        self.place_boxes(tree, frame, offset_of);
        let seen = self.seen ^ SEEN;
        let ratio = frame.device_pixel_ratio();
        let mut at = 0;
        while at < boxes.len() {
            let entry = boxes[at];
            if entry.is_text() {
                at += 1;
                continue;
            }
            if !self.placed[at].node {
                at = self.ends[at] as usize;
                continue;
            }
            let context = self.context_of(boxes, at);
            let rect = self.placed[at].rect;
            let scroll = self.scroll_of(frame, entry);
            let placement = Placement::of(rect, &context, scroll, entry.clips_children()).snapped();
            collect_children(boxes, &self.ends, &self.placed, at, &mut self.children);
            let mut hasher = FxHasher::default();
            entry
                .parent()
                .map(|parent| boxes[parent].node())
                .or((at != 0).then_some(boxes[0].node()))
                .map(NodeId::to_bits)
                .hash(&mut hasher);
            self.children.len().hash(&mut hasher);
            for child in &self.children {
                child.0.hash(&mut hasher);
            }
            placement.hash_into(&mut hasher);
            (
                user_scrollable(frame, entry),
                context.activatable,
                context.in_scroller,
                context.presentational,
                entry.is_invisible(),
                at == 0,
            )
                .hash(&mut hasher);
            self.text_hashes[at].hash(&mut hasher);
            if at == 0 {
                ratio.to_bits().hash(&mut hasher);
            }
            let key = hasher.finish();
            let id = entry.node();
            let record = self.records.get(&id).copied();
            let own = match record {
                Some(record) if record.key == key && record.flags & MARKED == 0 => record.own(),
                _ => {
                    let facts = facts(tree, at, mirror, frame, self.activation);
                    let own = facts.own();
                    nodes.push((
                        node_id(id),
                        self.build(tree, mirror, at, facts, &context, placement, ratio),
                    ));
                    own
                }
            };
            self.placed[at].inner =
                rules::inner(&context, own, !entry.is_invisible(), rect, scroll);
            self.records.insert(
                id,
                Record {
                    key,
                    index: to_index(at),
                    flags: seen | own_flags(own),
                },
            );
            at += 1;
        }
        self.records.retain(|_, record| record.flags & SEEN == seen);
        self.seen = seen;
    }

    fn place_boxes(
        &mut self,
        tree: &BoxTree,
        frame: &CommittedFrame,
        offset_of: &dyn Fn(&ScrollSlot) -> Option<Vector2D<f32>>,
    ) {
        let boxes = tree.boxes();
        let rects = frame.box_rects(offset_of, None);
        self.placed.clear();
        self.placed.resize(boxes.len(), Placed::default());
        for (at, entry) in boxes.iter().enumerate() {
            if !entry.is_text() {
                self.placed[at].rect = rects.rect(at);
            }
        }
        let slots = frame.scroll_slots();
        self.windows.clear();
        for (index, slot) in slots.iter().enumerate() {
            let outer = slot
                .parent
                .and_then(|parent| self.windows.get(parent as usize).copied().flatten());
            let own = self
                .slot_boxes
                .get(index)
                .and_then(|&at| self.placed.get(at as usize))
                .and_then(|placed| placed.rect)
                .map(|rect| {
                    let grow = |max: f32, length: f32| if max > 0.0 { length } else { 0.0 };
                    let x = grow(slot.max_offset.x, slot.scrollport.width);
                    let y = grow(slot.max_offset.y, slot.scrollport.height);
                    let window = rect.to_box2d();
                    Box2D::new(
                        euclid::point2(window.min.x - x, window.min.y - y),
                        euclid::point2(window.max.x + x, window.max.y + y),
                    )
                });
            self.windows.push(match (own, outer) {
                (Some(own), Some(outer)) => Some(own.intersection_unchecked(&outer)),
                (own, outer) => own.or(outer),
            });
        }
        for (at, entry) in boxes.iter().enumerate() {
            if entry.is_text() {
                continue;
            }
            let inherited = entry
                .parent()
                .is_none_or(|parent| self.placed[parent].visible);
            self.placed[at].visible = match self.placed[at].rect {
                Some(rect) => frame
                    .box_scrolled_by(at)
                    .and_then(|slot| self.windows[slot as usize])
                    .is_none_or(|window| overlaps(&rect.to_box2d(), &window)),
                None => inherited,
            };
        }
        for (at, entry) in boxes.iter().enumerate().rev() {
            if entry.is_text() {
                continue;
            }
            let placed = &mut self.placed[at];
            placed.node = at == 0 || placed.visible || placed.node;
            if placed.node
                && let Some(parent) = entry.parent()
            {
                self.placed[parent].node = true;
            }
        }
    }

    fn context_of(&self, boxes: &[RenderedBox], at: usize) -> Context {
        match boxes[at].parent() {
            Some(parent) => self.placed[parent].inner,
            None if at == 0 => Context::default(),
            None => self.placed[0].inner,
        }
    }

    fn scroll_of(&self, frame: &CommittedFrame, entry: RenderedBox) -> Option<Scroll> {
        entry.scroll_slot().map(|slot| Scroll {
            offset: self.offsets[slot as usize],
            max: frame.scroll_slots()[slot as usize].max_offset,
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the inputs of one node, read by the pass and the marked rebuild alike"
    )]
    fn build(
        &self,
        tree: &BoxTree,
        mirror: &Mirror,
        at: usize,
        facts: Facts,
        context: &Context,
        placement: Placement,
        ratio: f32,
    ) -> accesskit::Node {
        let id = tree.boxes()[at].node();
        let mut node = rules::semantic_node(
            facts,
            context,
            || host_value(mirror, id),
            || paragraph_text(tree, &self.ends, mirror, at),
        );
        placement.apply(&mut node, (at == 0).then_some(ratio));
        node.set_children(self.children.clone());
        node
    }

    fn rebuild_marked(
        &mut self,
        tree: &BoxTree,
        mirror: &Mirror,
        frame: &CommittedFrame,
        nodes: &mut Vec<(accesskit::NodeId, accesskit::Node)>,
    ) -> bool {
        let mut pending = std::mem::take(&mut self.pending);
        let mut inherited_change = false;
        for id in &self.marked {
            let Some(record) = self.records.get_mut(id) else {
                continue;
            };
            if record.flags & MARKED == 0 {
                continue;
            }
            record.flags &= !MARKED;
            let at = record.index as usize;
            let facts = facts(tree, at, mirror, frame, self.activation);
            inherited_change |= facts.own() != record.own();
            pending.push((*id, at, facts));
        }
        if inherited_change {
            for (id, ..) in pending.drain(..) {
                if let Some(record) = self.records.get_mut(&id) {
                    record.flags |= MARKED;
                }
            }
            self.pending = pending;
            return false;
        }
        let boxes = tree.boxes();
        let ratio = frame.device_pixel_ratio();
        for (id, at, facts) in pending.drain(..) {
            let context = self.context_of(boxes, at);
            let placement = Placement::of(
                self.placed[at].rect,
                &context,
                self.scroll_of(frame, boxes[at]),
                boxes[at].clips_children(),
            )
            .snapped();
            collect_children(boxes, &self.ends, &self.placed, at, &mut self.children);
            nodes.push((
                node_id(id),
                self.build(tree, mirror, at, facts, &context, placement, ratio),
            ));
        }
        self.pending = pending;
        true
    }
}

fn overlaps(rect: &Box2D<f32>, window: &Box2D<f32>) -> bool {
    window.min.x <= window.max.x
        && window.min.y <= window.max.y
        && rect.min.x <= window.max.x
        && window.min.x <= rect.max.x
        && rect.min.y <= window.max.y
        && window.min.y <= rect.max.y
}

fn collect_children(
    boxes: &[RenderedBox],
    ends: &[u32],
    placed: &[Placed],
    at: usize,
    children: &mut Vec<accesskit::NodeId>,
) {
    children.clear();
    let mut child = at + 1;
    let end = ends[at] as usize;
    let mut push = |child: usize| {
        if !boxes[child].is_text() && placed[child].node {
            children.push(node_id(boxes[child].node()));
        }
    };
    while child < end {
        push(child);
        child = ends[child] as usize;
    }
    if at == 0 {
        while child < boxes.len() {
            push(child);
            child = ends[child] as usize;
        }
    }
}

fn user_scrollable(frame: &CommittedFrame, entry: RenderedBox) -> bool {
    entry.scroll_slot().is_some_and(|slot| {
        let axes = frame.scroll_slots()[slot as usize].user_scrollable;
        axes.x || axes.y
    })
}

fn facts(
    tree: &BoxTree,
    at: usize,
    mirror: &Mirror,
    frame: &CommittedFrame,
    activation: &[&str],
) -> Facts {
    let entry = tree.boxes()[at];
    let element = if entry.is_anonymous() {
        None
    } else {
        mirror.get(entry.node())
    };
    let is_root = at == 0;
    let input_type = element
        .filter(|node| makes_host(node.attribute("contenteditable")))
        .map(|node| InputType::parse(node.attribute("type")));
    Facts {
        activatable: element
            .is_some_and(|node| activation.iter().any(|name| node.has_listener(name))),
        scroller: user_scrollable(frame, entry),
        aria: element.map_or_else(Aria::default, |node| {
            Aria::read(|name| node.attribute(name), is_root, input_type.is_some())
        }),
        html_role: element.and_then(|node| rules::html_role(node.tag(), node.is_svg_element())),
        is_root,
        visible: !entry.is_invisible(),
        input_type,
        modal: element.is_some_and(|node| node.state().contains(ElementState::MODAL)),
    }
}

fn host_value(mirror: &Mirror, id: NodeId) -> String {
    let mut value = String::new();
    for child in mirror.get(id).map_or(&[][..], MirrorNode::children) {
        if let Some(text) = mirror
            .get(*child)
            .filter(|node| node.kind() == NodeKind::Text)
            .and_then(MirrorNode::text)
        {
            value.push_str(text);
        }
    }
    value
}

fn paragraph_pieces<'a>(
    tree: &'a BoxTree,
    ends: &[u32],
    mirror: &'a Mirror,
    at: usize,
    mut piece: impl FnMut(&'a str),
) {
    if let Some(pieces) = tree.generated_pieces(at) {
        pieces.for_each(piece);
        return;
    }
    let boxes = tree.boxes();
    let end = ends[at] as usize;
    let mut child = at + 1;
    while child < end {
        let entry = &boxes[child];
        if entry.is_text() {
            if !entry.is_invisible() {
                if let Some(pieces) = tree.generated_pieces(child) {
                    pieces.for_each(&mut piece);
                } else if let Some(text) = mirror.get(entry.node()).and_then(MirrorNode::text) {
                    piece(text);
                }
            }
            child += 1;
        } else if entry.is_inline() {
            if !entry.is_invisible()
                && let Some(pieces) = tree.generated_pieces(child)
            {
                pieces.for_each(&mut piece);
            }
            child += 1;
        } else {
            child = ends[child] as usize;
        }
    }
}

fn paragraph_text(tree: &BoxTree, ends: &[u32], mirror: &Mirror, at: usize) -> Option<String> {
    let mut text = String::new();
    paragraph_pieces(tree, ends, mirror, at, |piece| text.push_str(piece));
    (!text.trim().is_empty()).then_some(text)
}
