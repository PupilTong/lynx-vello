//! The record of touched nodes the `DOM` domain reads: the ids of the nodes
//! whose description changed since the agent last read the record. A node's
//! description changes when a child is linked to it or unlinked from it, when
//! a linked child is freed, when a shadow root is attached to it, and when one
//! of its attributes or its text is set; the tree notes the id at each of
//! those places while the record is on.
//!
//! The record holds ids only, not the changes: the agent compares what it told
//! the frontend with the document at the next commit, which reports one event
//! for several writes to a node and reads the values in place. An id equal to
//! the last one noted is skipped, so a run of writes to one node costs one
//! entry. The record is independent of the observation: turning either on or
//! off leaves the other as it is.

use crate::tree::document::{Document, NodeId};

#[derive(Debug, Default)]
pub(crate) struct Touched(Vec<NodeId>);

impl Touched {
    #[inline]
    pub(crate) fn note(&mut self, id: NodeId) {
        if self.0.last() != Some(&id) {
            self.0.push(id);
        }
    }

    pub(crate) fn take(&mut self) -> Vec<NodeId> {
        std::mem::take(&mut self.0)
    }
}

impl<T> Document<T> {
    pub(crate) fn record_touched(&mut self, on: bool) {
        self.arenas_mut().set_touched(on.then(Touched::default));
    }

    pub(crate) fn take_touched(&mut self) -> Vec<NodeId> {
        self.arenas_mut()
            .touched_mut()
            .map_or_else(Vec::new, Touched::take)
    }
}
