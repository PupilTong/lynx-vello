//! What a native element host currently shows, and the comparison that sends
//! it the difference to a frame's record.
//!
//! The state is what was sent, not the previous frame: a frame the painter
//! adopted and replaced before presenting was never sent, so comparing frames
//! would lose its changes. One present removes the elements that left,
//! descendants before ancestors, then walks the record in pre-order, so a
//! host always receives a parent before its children and an element's
//! previous sibling before the element. An element created again (its kind
//! changed) is a new element to the host, so its children are inserted again.
//! The record is compared once per commit; scroll offsets are compared on
//! every present, over the record's scroll containers only.

use std::sync::Arc;

use euclid::default::Vector2D;
use rustc_hash::FxHashMap;
use stylo::properties::ComputedValues;
use stylo::servo_arc::Arc as StyleArc;

use super::record::{Entry, NativeElements, Text};
use super::{ElementKind, Frame, NativeElementHost, Style};
use crate::tree::document::NodeId;

#[derive(Debug, Default)]
pub(crate) struct Shown {
    elements: FxHashMap<NodeId, ShownElement>,
    commit: Option<u64>,
    pass: u32,
    removed: Vec<(u32, NodeId)>,
    created: Vec<bool>,
    last_child: Vec<Option<NodeId>>,
    text: String,
    sent_text: String,
}

#[derive(Debug)]
struct ShownElement {
    kind: ElementKind,
    parent: Option<NodeId>,
    after: Option<NodeId>,
    style: Option<StyleArc<ComputedValues>>,
    frame: Option<Frame>,
    text: Text,
    image: Option<Arc<str>>,
    scroll: Vector2D<f32>,
    pass: u32,
}

struct Sent<'a> {
    host: &'a mut dyn NativeElementHost,
    any: bool,
}

impl Sent<'_> {
    fn host(&mut self) -> &mut dyn NativeElementHost {
        self.any = true;
        self.host
    }
}

fn same_style(
    left: Option<&StyleArc<ComputedValues>>,
    right: Option<&StyleArc<ComputedValues>>,
) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => StyleArc::ptr_eq(left, right),
        (None, None) => true,
        _ => false,
    }
}

fn same_source(left: Option<&Arc<str>>, right: Option<&Arc<str>>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => Arc::ptr_eq(left, right) || left == right,
        (None, None) => true,
        _ => false,
    }
}

impl Shown {
    pub(crate) fn shows(&self, commit: u64) -> bool {
        self.commit == Some(commit)
    }

    pub(crate) fn clear(&mut self) {
        self.elements.clear();
        self.commit = None;
    }

    pub(crate) fn present(
        &mut self,
        host: &mut dyn NativeElementHost,
        commit: u64,
        record: &NativeElements,
        offset_of: &dyn Fn(u32) -> Option<Vector2D<f32>>,
    ) -> bool {
        let mut sent = Sent { host, any: false };
        if self.commit != Some(commit) {
            self.commit = Some(commit);
            self.apply(&mut sent, record);
        }
        for &index in &record.scrollers {
            let entry = &record.entries[index as usize];
            let Some(offset) = entry.scroll.and_then(offset_of) else {
                continue;
            };
            let Some(shown) = self.elements.get_mut(&entry.node) else {
                continue;
            };
            if shown.scroll != offset {
                shown.scroll = offset;
                sent.host().set_scroll_offset(entry.node, offset);
            }
        }
        if sent.any {
            sent.host.flush();
        }
        sent.any
    }

    fn apply(&mut self, sent: &mut Sent<'_>, record: &NativeElements) {
        self.pass = self.pass.wrapping_add(1);
        self.remove_absent(sent, record);
        let count = record.entries.len();
        self.created.clear();
        self.created.resize(count, false);
        self.last_child.clear();
        self.last_child.resize(count, None);
        let mut last_root = None;
        for (index, entry) in record.entries.iter().enumerate() {
            let node = entry.node;
            let parent = entry.parent.map(|parent| parent as usize);
            let parent_node = parent.map(|parent| record.entries[parent].node);
            let slot = parent.map_or(&mut last_root, |parent| &mut self.last_child[parent]);
            let after = slot.replace(node);
            let parent_created = parent.is_some_and(|parent| self.created[parent]);
            let created = !self.elements.contains_key(&node);
            self.created[index] = created;
            if created {
                sent.host().create(node, entry.kind);
            }
            let shown = self.elements.entry(node).or_insert_with(|| ShownElement {
                kind: entry.kind,
                parent: None,
                after: None,
                style: None,
                frame: None,
                text: Text::None,
                image: None,
                scroll: Vector2D::zero(),
                pass: self.pass,
            });
            send_content(
                sent,
                entry,
                shown,
                created,
                (&mut self.text, &mut self.sent_text),
            );
            if created || parent_created || shown.parent != parent_node || shown.after != after {
                sent.host().insert(parent_node, node, after);
            }
            shown.parent = parent_node;
            shown.after = after;
        }
    }

    fn remove_absent(&mut self, sent: &mut Sent<'_>, record: &NativeElements) {
        let pass = self.pass;
        for entry in &record.entries {
            if let Some(shown) = self.elements.get_mut(&entry.node)
                && shown.kind == entry.kind
            {
                shown.pass = pass;
            }
        }
        self.removed.clear();
        for (&node, shown) in &self.elements {
            if shown.pass != pass {
                let mut depth = 0_u32;
                let mut parent = shown.parent;
                while let Some(above) = parent {
                    depth += 1;
                    parent = self.elements.get(&above).and_then(|shown| shown.parent);
                }
                self.removed.push((depth, node));
            }
        }
        self.removed
            .sort_unstable_by_key(|&(depth, _)| std::cmp::Reverse(depth));
        for &(_, node) in &self.removed {
            self.elements.remove(&node);
            sent.host().remove(node);
        }
    }
}

fn send_content(
    sent: &mut Sent<'_>,
    entry: &Entry,
    shown: &mut ShownElement,
    created: bool,
    (text, previous): (&mut String, &mut String),
) {
    let node = entry.node;
    if entry.kind != ElementKind::Text
        && (created || !same_style(shown.style.as_ref(), entry.style.as_ref()))
        && let Some(style) = entry.style.as_deref()
    {
        sent.host().set_style(node, Style::new(style));
    }
    let unchanged_text = match (&entry.text, &shown.text) {
        (Text::Generated, Text::Generated)
            if same_style(entry.style.as_ref(), shown.style.as_ref()) =>
        {
            true
        }
        (Text::Data(new), Text::Data(old)) => {
            if **new == **old {
                true
            } else {
                entry.text.write(entry.style.as_deref(), text);
                false
            }
        }
        (Text::None, Text::None) => true,
        _ => {
            let now_present = entry.text.write(entry.style.as_deref(), text);
            let then_present = shown.text.write(shown.style.as_deref(), previous);
            now_present == then_present && text == previous
        }
    };
    if !unchanged_text {
        sent.host().set_text(node, text);
    }
    if !same_source(entry.image.as_ref(), shown.image.as_ref()) {
        sent.host().set_image(node, entry.image.as_deref());
    }
    if let Some(frame) = entry.frame
        && (created || shown.frame != Some(frame))
    {
        sent.host().set_frame(node, frame);
    }
    shown.style.clone_from(&entry.style);
    shown.frame = entry.frame;
    if !unchanged_text || !matches!(shown.text, Text::Data(_)) {
        shown.text = entry.text.clone();
    }
    shown.image.clone_from(&entry.image);
}
