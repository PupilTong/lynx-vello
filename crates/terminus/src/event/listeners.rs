//! The document's event listener table: which registrant listens for which
//! event type on which node, minus the callback itself.
//!
//! A script listener's callback is a JavaScript value in a realm this crate
//! knows nothing about, so it stays in the realm; the realm reports the rest
//! of a registration here. That is enough for this crate to answer what no
//! layer above can answer without walking the tree: whether anything would
//! hear an event, so an event that is costly to produce is produced only
//! when someone hears it; which registrants one dispatch reaches, so a
//! registrant with nothing to run is not called; and when a name's
//! registration count crosses zero.
//!
//! The standard keeps the listener list on every node; this table sits
//! beside the tree rather than on [`Node`](crate::tree::node::Node) because
//! registrations are sparse: the project's performance assumption is that a
//! page registers on a small fraction of its nodes. A field on `Node` would
//! make every node pay for an empty list, while the table costs the free
//! path one probe per freed node, and none when it is empty.
//!
//! Rows are keyed by node alone rather than by (node, name) so a freed
//! node's rows leave in one removal. Global registrations are also listed
//! per name, so which of them a path reaches is a scan of the name's few
//! global rows rather than of the table. A name's id is not recycled: the
//! set of names is the page's event vocabulary, a few dozen strings for the
//! life of the document. Nothing is kept per registrant: a registrant's
//! removal scans the table.
//!
//! A node freed by a removal or a handle collection has no caller to report
//! a name's last removal to, so those names wait in a queue the host drains
//! after every mutation batch. An add that undoes a waiting last removal
//! withdraws it, so a host that applies every change it gets holds the
//! table's set of heard names after each drain.

use std::ops::BitOr;
use std::sync::Arc;

use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use super::EventSteps;
use crate::tree::document::{Document, NodeId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ListenerKey(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ListenerKinds(u8);

impl ListenerKinds {
    pub const PATH_BUBBLE: Self = Self(1);
    pub const PATH_CAPTURE: Self = Self(1 << 1);
    pub const GLOBAL: Self = Self(1 << 2);
    pub const NON_PASSIVE: Self = Self(1 << 3);

    const PATH: u8 = Self::PATH_BUBBLE.0 | Self::PATH_CAPTURE.0;
    const ALL: u8 = Self::PATH | Self::GLOBAL.0 | Self::NON_PASSIVE.0;

    #[must_use]
    pub const fn empty() -> Self {
        Self(0)
    }

    #[must_use]
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits & Self::ALL)
    }

    #[must_use]
    pub const fn bits(self) -> u8 {
        self.0
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    #[must_use]
    pub const fn has_delivery(self) -> bool {
        self.on_path() || self.global()
    }

    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    #[must_use]
    pub const fn on_path(self) -> bool {
        self.0 & Self::PATH != 0
    }

    #[must_use]
    pub const fn global(self) -> bool {
        self.0 & Self::GLOBAL.0 != 0
    }

    #[must_use]
    pub const fn is_passive(self) -> bool {
        self.0 & Self::NON_PASSIVE.0 == 0
    }
}

impl BitOr for ListenerKinds {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistrationChange {
    Unchanged,
    FirstAdded,
    LastRemoved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct NameId(u32);

#[derive(Debug, Clone, Copy)]
struct Registration {
    name: NameId,
    key: ListenerKey,
    kinds: ListenerKinds,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Counts {
    pub(crate) path: u32,
    pub(crate) capture: u32,
    pub(crate) global: u32,
    pub(crate) non_passive: u32,
}

impl Counts {
    fn add(&mut self, kinds: ListenerKinds) {
        self.path += u32::from(kinds.on_path());
        self.capture += u32::from(kinds.contains(ListenerKinds::PATH_CAPTURE));
        self.global += u32::from(kinds.global());
        self.non_passive += u32::from(kinds.on_path() && !kinds.is_passive());
    }

    fn subtract(&mut self, kinds: ListenerKinds) {
        self.path -= u32::from(kinds.on_path());
        self.capture -= u32::from(kinds.contains(ListenerKinds::PATH_CAPTURE));
        self.global -= u32::from(kinds.global());
        self.non_passive -= u32::from(kinds.on_path() && !kinds.is_passive());
    }

    pub(crate) fn is_zero(self) -> bool {
        self.path == 0 && self.global == 0
    }
}

#[derive(Debug)]
struct NameSlot {
    spelling: Arc<str>,
    counts: Counts,
}

#[derive(Debug, Default)]
pub(crate) struct Listeners {
    by_target: FxHashMap<NodeId, SmallVec<[Registration; 2]>>,
    global_rows: FxHashMap<NameId, SmallVec<[(NodeId, ListenerKey); 2]>>,
    by_name: FxHashMap<Arc<str>, NameId>,
    names: Vec<NameSlot>,
    pending_last_removals: SmallVec<[(Arc<str>, RegistrationChange); 2]>,
}

impl Listeners {
    pub(crate) fn id(&self, name: &str) -> Option<NameId> {
        self.by_name.get(name).copied()
    }

    pub(crate) fn counts(&self, id: NameId) -> Counts {
        self.names[id.0 as usize].counts
    }

    pub(crate) fn path_keys_for_step(
        &self,
        id: NameId,
        node: NodeId,
        capture: bool,
    ) -> SmallVec<[ListenerKey; 2]> {
        let mut keys = SmallVec::new();
        let Some(rows) = self.by_target.get(&node) else {
            return keys;
        };
        let wanted = if capture {
            ListenerKinds::PATH_CAPTURE
        } else {
            ListenerKinds::PATH_BUBBLE
        };
        for row in rows {
            if row.name == id && row.kinds.contains(wanted) && !keys.contains(&row.key) {
                keys.push(row.key);
            }
        }
        keys
    }

    fn intern(&mut self, name: &str) -> NameId {
        if let Some(id) = self.id(name) {
            return id;
        }
        let id = NameId(u32::try_from(self.names.len()).expect("fewer than 2^32 event names"));
        let spelling: Arc<str> = Arc::from(name);
        self.names.push(NameSlot {
            spelling: Arc::clone(&spelling),
            counts: Counts::default(),
        });
        self.by_name.insert(spelling, id);
        id
    }

    fn count_in(&mut self, id: NameId, kinds: ListenerKinds) {
        self.names[id.0 as usize].counts.add(kinds);
    }

    fn count_out(names: &mut [NameSlot], id: NameId, kinds: ListenerKinds) -> bool {
        let counts = &mut names[id.0 as usize].counts;
        counts.subtract(kinds);
        counts.is_zero()
    }

    fn global_in(
        global_rows: &mut FxHashMap<NameId, SmallVec<[(NodeId, ListenerKey); 2]>>,
        id: NameId,
        node: NodeId,
        key: ListenerKey,
    ) {
        global_rows.entry(id).or_default().push((node, key));
    }

    fn global_out(
        global_rows: &mut FxHashMap<NameId, SmallVec<[(NodeId, ListenerKey); 2]>>,
        id: NameId,
        node: NodeId,
        key: ListenerKey,
    ) {
        if let Some(rows) = global_rows.get_mut(&id) {
            rows.retain(|row| *row != (node, key));
            if rows.is_empty() {
                global_rows.remove(&id);
            }
        }
    }

    pub(crate) fn forget_node(&mut self, node: NodeId) {
        let Some(rows) = self.by_target.remove(&node) else {
            return;
        };
        for row in rows {
            if row.kinds.global() {
                Self::global_out(&mut self.global_rows, row.name, node, row.key);
            }
            if Self::count_out(&mut self.names, row.name, row.kinds) {
                let spelling = Arc::clone(&self.names[row.name.0 as usize].spelling);
                self.pending_last_removals
                    .push((spelling, RegistrationChange::LastRemoved));
            }
        }
    }

    pub(crate) fn snapshot_into(
        &self,
        interest: &crate::observe::Interest,
        operations: &mut Vec<crate::observe::Op>,
    ) {
        for (&node, rows) in &self.by_target {
            for (index, row) in rows.iter().enumerate() {
                let spelling = &self.names[row.name.0 as usize].spelling;
                if rows[..index].iter().any(|earlier| earlier.name == row.name)
                    || !interest.wants_listener(spelling)
                {
                    continue;
                }
                operations.push(crate::observe::Op::Listener {
                    node,
                    name: Arc::clone(spelling),
                    listening: true,
                });
            }
        }
    }

    fn visit_on_path(
        &self,
        steps: &EventSteps,
        id: NameId,
        has_listeners: impl Fn(NodeId) -> bool,
        mut visit: impl FnMut(ListenerKey) -> bool,
    ) {
        let mut seen: SmallVec<[ListenerKey; 2]> = SmallVec::new();
        for step in steps.steps().iter().filter(|step| step.capture) {
            if !has_listeners(step.node) {
                continue;
            }
            let Some(rows) = self.by_target.get(&step.node) else {
                continue;
            };
            let has_bubble_step = steps.bubbles || step.node == step.target;
            for row in rows {
                if row.name != id || seen.contains(&row.key) {
                    continue;
                }
                let runs = row.kinds.contains(ListenerKinds::PATH_CAPTURE)
                    || (has_bubble_step && row.kinds.contains(ListenerKinds::PATH_BUBBLE));
                if runs {
                    seen.push(row.key);
                    if !visit(row.key) {
                        return;
                    }
                }
            }
        }
    }

    fn has_non_passive_on_path(
        &self,
        steps: &EventSteps,
        id: NameId,
        has_listeners: impl Fn(NodeId) -> bool,
    ) -> bool {
        for step in steps.steps().iter().filter(|step| step.capture) {
            if !has_listeners(step.node) {
                continue;
            }
            let Some(rows) = self.by_target.get(&step.node) else {
                continue;
            };
            let has_bubble_step = steps.bubbles || step.node == step.target;
            for row in rows {
                if row.name != id || row.kinds.is_passive() {
                    continue;
                }
                let runs = row.kinds.contains(ListenerKinds::PATH_CAPTURE)
                    || (has_bubble_step && row.kinds.contains(ListenerKinds::PATH_BUBBLE));
                if runs {
                    return true;
                }
            }
        }
        false
    }
}

impl<T> Document<T> {
    pub fn add_listener(
        &mut self,
        node: NodeId,
        name: &str,
        kinds: ListenerKinds,
        key: ListenerKey,
    ) -> RegistrationChange {
        if !kinds.has_delivery() {
            return self.remove_listener(node, name, key);
        }
        if !self.contains_node(node) {
            return RegistrationChange::Unchanged;
        }
        let table = &mut self.listeners;
        let id = table.intern(name);
        let was_heard = !table.counts(id).is_zero();
        let rows = table.by_target.entry(node).or_default();
        if let Some(row) = rows.iter_mut().find(|row| row.name == id && row.key == key) {
            let old = std::mem::replace(&mut row.kinds, kinds);
            if old != kinds {
                Listeners::count_out(&mut table.names, id, old);
                table.count_in(id, kinds);
            }
            match (old.global(), kinds.global()) {
                (false, true) => Listeners::global_in(&mut table.global_rows, id, node, key),
                (true, false) => Listeners::global_out(&mut table.global_rows, id, node, key),
                _ => {}
            }
            return RegistrationChange::Unchanged;
        }
        let first_for_node = rows.is_empty();
        rows.push(Registration {
            name: id,
            key,
            kinds,
        });
        table.count_in(id, kinds);
        if kinds.global() {
            Listeners::global_in(&mut table.global_rows, id, node, key);
        }
        let change = if was_heard {
            RegistrationChange::Unchanged
        } else if let Some(index) = table
            .pending_last_removals
            .iter()
            .position(|(waiting, _)| **waiting == *name)
        {
            table.pending_last_removals.remove(index);
            RegistrationChange::Unchanged
        } else {
            RegistrationChange::FirstAdded
        };
        if first_for_node {
            self.live_node_mut(node).set_has_listeners(true);
        }
        if self.arenas().is_observed() {
            self.record_listener(node, id, true);
        }
        change
    }

    pub fn remove_listener(
        &mut self,
        node: NodeId,
        name: &str,
        key: ListenerKey,
    ) -> RegistrationChange {
        let table = &mut self.listeners;
        let Some(id) = table.id(name) else {
            return RegistrationChange::Unchanged;
        };
        let Some(rows) = table.by_target.get_mut(&node) else {
            return RegistrationChange::Unchanged;
        };
        let Some(index) = rows.iter().position(|row| row.name == id && row.key == key) else {
            return RegistrationChange::Unchanged;
        };
        let row = rows.remove(index);
        let emptied = rows.is_empty();
        if emptied {
            table.by_target.remove(&node);
        }
        if row.kinds.global() {
            Listeners::global_out(&mut table.global_rows, id, node, key);
        }
        let last_removed = Listeners::count_out(&mut table.names, id, row.kinds);
        if emptied && let Some(live) = self.arenas_mut().get_mut(node) {
            live.set_has_listeners(false);
        }
        if self.arenas().is_observed() {
            self.record_listener(node, id, false);
        }
        if last_removed {
            RegistrationChange::LastRemoved
        } else {
            RegistrationChange::Unchanged
        }
    }

    pub fn remove_listeners_of(&mut self, key: ListenerKey) -> SmallVec<[Arc<str>; 4]> {
        if self.arenas().is_observed() {
            self.record_listeners_of_removed(key);
        }
        let Listeners {
            by_target,
            global_rows,
            names,
            ..
        } = &mut self.listeners;
        global_rows.retain(|_, rows| {
            rows.retain(|(_, holder)| *holder != key);
            !rows.is_empty()
        });
        let mut last_removed = SmallVec::new();
        let mut emptied_nodes: SmallVec<[NodeId; 8]> = SmallVec::new();
        by_target.retain(|&node, rows| {
            rows.retain(|row| {
                if row.key != key {
                    return true;
                }
                if Listeners::count_out(names, row.name, row.kinds) {
                    last_removed.push(Arc::clone(&names[row.name.0 as usize].spelling));
                }
                false
            });
            if rows.is_empty() {
                emptied_nodes.push(node);
                false
            } else {
                true
            }
        });
        for node in emptied_nodes {
            if let Some(live) = self.arenas_mut().get_mut(node) {
                live.set_has_listeners(false);
            }
        }
        last_removed
    }

    #[cold]
    #[inline(never)]
    fn record_listener(&mut self, node: NodeId, id: NameId, listening: bool) {
        let (table, observation) = self.listener_parts();
        let Some(observation) = observation else {
            return;
        };
        let rows = table.by_target.get(&node).map_or(&[][..], |rows| &rows[..]);
        if rows.iter().filter(|row| row.name == id).count() == usize::from(listening) {
            observation.listener(node, &table.names[id.0 as usize].spelling, listening);
        }
    }

    #[cold]
    #[inline(never)]
    fn record_listeners_of_removed(&mut self, key: ListenerKey) {
        let (table, observation) = self.listener_parts();
        let Some(observation) = observation else {
            return;
        };
        for (&node, rows) in &table.by_target {
            for row in rows.iter().filter(|row| row.key == key) {
                if !rows
                    .iter()
                    .any(|other| other.name == row.name && other.key != key)
                {
                    observation.listener(node, &table.names[row.name.0 as usize].spelling, false);
                }
            }
        }
    }

    pub fn take_pending_last_removals(&mut self) -> SmallVec<[(Arc<str>, RegistrationChange); 2]> {
        std::mem::take(&mut self.listeners.pending_last_removals)
    }

    #[must_use]
    pub fn has_listener(&self, node: NodeId, name: &str) -> bool {
        if !self
            .get(node)
            .is_some_and(crate::tree::node::Node::has_listeners)
        {
            return false;
        }
        let table = &self.listeners;
        let Some(id) = table.id(name) else {
            return false;
        };
        table
            .by_target
            .get(&node)
            .is_some_and(|rows| rows.iter().any(|row| row.name == id))
    }

    #[must_use]
    pub fn hears(&self, name: &str) -> bool {
        let table = &self.listeners;
        table.id(name).is_some_and(|id| !table.counts(id).is_zero()) || self.observes_event(name)
    }

    #[must_use]
    pub fn has_listeners_for(&self, name: &str) -> bool {
        let table = &self.listeners;
        table.id(name).is_some_and(|id| !table.counts(id).is_zero())
    }

    #[must_use]
    pub fn has_non_passive_listeners_for(&self, name: &str) -> bool {
        let table = &self.listeners;
        table
            .id(name)
            .is_some_and(|id| table.counts(id).non_passive > 0)
    }

    #[must_use]
    pub fn listeners_on_path(&self, steps: &EventSteps, name: &str) -> SmallVec<[ListenerKey; 2]> {
        let table = &self.listeners;
        let mut reached = SmallVec::new();
        let Some(id) = table.id(name) else {
            return reached;
        };
        if table.counts(id).path == 0 {
            return reached;
        }
        table.visit_on_path(
            steps,
            id,
            |node| {
                self.get(node)
                    .is_some_and(crate::tree::node::Node::has_listeners)
            },
            |key| {
                reached.push(key);
                true
            },
        );
        reached
    }

    #[must_use]
    pub fn would_reach_listener(
        &self,
        target: NodeId,
        name: &str,
        bubbles: bool,
        composed: bool,
    ) -> bool {
        let table = &self.listeners;
        let Some(id) = table.id(name) else {
            return false;
        };
        let counts = table.counts(id);
        if counts.global > 0 {
            return true;
        }
        if counts.path == 0 {
            return false;
        }
        let Some(target_node) = self.get(target) else {
            return false;
        };
        if !bubbles && !composed && counts.capture == 0 {
            if !target_node.has_listeners() {
                return false;
            }
            return table
                .by_target
                .get(&target)
                .is_some_and(|rows| rows.iter().any(|row| row.name == id));
        }
        let steps = self.event_steps(target, bubbles, composed);
        let mut reached = false;
        table.visit_on_path(
            &steps,
            id,
            |node| {
                self.get(node)
                    .is_some_and(crate::tree::node::Node::has_listeners)
            },
            |_| {
                reached = true;
                false
            },
        );
        reached
    }

    #[must_use]
    pub fn would_reach_non_passive_listener(
        &self,
        target: NodeId,
        name: &str,
        bubbles: bool,
        composed: bool,
    ) -> bool {
        let table = &self.listeners;
        let Some(id) = table.id(name) else {
            return false;
        };
        let counts = table.counts(id);
        if counts.non_passive == 0 {
            return false;
        }
        let Some(target_node) = self.get(target) else {
            return false;
        };
        if !bubbles && !composed && counts.capture == 0 {
            if !target_node.has_listeners() {
                return false;
            }
            return table.by_target.get(&target).is_some_and(|rows| {
                rows.iter()
                    .any(|row| row.name == id && row.kinds.on_path() && !row.kinds.is_passive())
            });
        }
        let steps = self.event_steps(target, bubbles, composed);
        table.has_non_passive_on_path(&steps, id, |node| {
            self.get(node)
                .is_some_and(crate::tree::node::Node::has_listeners)
        })
    }

    #[must_use]
    pub fn global_registrants_on_path(
        &self,
        steps: &EventSteps,
        name: &str,
    ) -> SmallVec<[ListenerKey; 2]> {
        let table = &self.listeners;
        let mut reached = SmallVec::new();
        let Some(rows) = table.id(name).and_then(|id| table.global_rows.get(&id)) else {
            return reached;
        };
        for &(node, key) in rows {
            if reached.contains(&key) {
                continue;
            }
            let root = self.tree_root(node);
            if steps
                .steps()
                .iter()
                .any(|step| step.capture && step.node == root)
            {
                reached.push(key);
            }
        }
        reached
    }

    #[must_use]
    pub fn global_registrants(&self, name: &str) -> SmallVec<[ListenerKey; 2]> {
        let table = &self.listeners;
        let mut registrants = SmallVec::new();
        let Some(rows) = table.id(name).and_then(|id| table.global_rows.get(&id)) else {
            return registrants;
        };
        for &(_, key) in rows {
            if !registrants.contains(&key) {
                registrants.push(key);
            }
        }
        registrants
    }
}
