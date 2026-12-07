//! The observer thread, `bobcat-observer`: what consumers of a view's DOM
//! (accessibility now, devtools later) derive their output from, kept off the
//! thread that owns the document (`docs/observer-design.md`).
//!
//! The document thread and this one share no data structure. While a view has
//! a consumer its document is observed: the change funnels record operations,
//! and the paint-order build records the box tree. At the end of each entry
//! whose document is settled, the document thread sends the operations, the
//! frame committed since the last message and the scroll offsets the painter
//! moved without a commit, all of it immutable; the observer applies them to
//! a mirror of its own and derives from the mirror and the frame. So nothing
//! on the observer thread reads a `Document`, and the mirror is never ahead
//! of the frame it is read with.
//!
//! One thread per group, as for `bobcat-workers`, because its work per view
//! is short and the views of a group take turns on `bobcat-main` anyway. It
//! is started by the first view that gets a consumer and joined when the last
//! one lets go, so a group in which nothing observes has no thread, no
//! channel and no mirror, and its documents record nothing. The thread is
//! owned by `bobcat-main`, through the group's `ObserverGroup`, because only
//! that thread knows when a view gains or loses a consumer; nothing else
//! sends to it.
//!
//! Offsets are sent whole, as the list of scroll containers whose adopted
//! offset differs from the committed frame's, and only when that list
//! changed, so a painter-side scroll costs one message per entry that adopted
//! it and the observer keeps no history of them.
//!
//! A panic on the observer thread is reported to every view attached to it
//! as `EngineEvent::Panicked`, as a panic on `bobcat-main` is to its view;
//! a view that asks for a consumer once the thread has trapped is told the
//! same at once.

#[cfg(test)]
mod tests;
mod thread;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};

use terminus::link::observe::{Interest, Operations};
use terminus::link::{CommittedFrame, Document, NodeId, Vector2D};

use crate::link::HostOutbox;
use crate::threads::{ThreadBuilder, ThreadJoin};

type ViewKey = u64;

pub(crate) enum ToObserver {
    Attach {
        view: ViewKey,
        outbox: HostOutbox,
    },
    Commit(Box<Commit>),
    Detach {
        view: ViewKey,
    },
    #[cfg(test)]
    Sync(Sender<bool>),
    #[cfg(test)]
    Panic,
}

pub(crate) struct Commit {
    view: ViewKey,
    operations: Operations,
    frame: Option<Arc<CommittedFrame>>,
    offsets: Option<Vec<(NodeId, Vector2D<f32>)>>,
}

#[derive(Clone, Default)]
pub(crate) struct ObserverGroup(Rc<RefCell<GroupState>>);

#[derive(Default)]
struct GroupState {
    running: Option<Running>,
    next_view: ViewKey,
}

struct Running {
    sender: Sender<ToObserver>,
    trapped: Arc<AtomicBool>,
    views: usize,
    _thread: ThreadJoin,
}

impl ObserverGroup {
    pub(crate) fn attach(&self, outbox: HostOutbox) -> Result<ObservedView, String> {
        let mut state = self.0.borrow_mut();
        if state.running.is_none() {
            state.running = Some(spawn()?);
        }
        state.next_view += 1;
        let view = state.next_view;
        let running = state.running.as_mut().expect("started above");
        if running.trapped.load(Ordering::Acquire)
            || running
                .sender
                .send(ToObserver::Attach { view, outbox })
                .is_err()
        {
            return Err("the observer thread panicked before this view attached".to_owned());
        }
        running.views += 1;
        Ok(ObservedView {
            group: self.clone(),
            view,
            snapshot: false,
            commit: None,
            offsets: Vec::new(),
        })
    }

    #[cfg(test)]
    pub(crate) fn is_running(&self) -> bool {
        self.0.borrow().running.is_some()
    }

    fn send(&self, message: ToObserver) {
        if let Some(running) = &self.0.borrow().running {
            let _ = running.sender.send(message);
        }
    }

    fn release(&self) {
        let mut state = self.0.borrow_mut();
        let Some(running) = state.running.as_mut() else {
            return;
        };
        running.views -= 1;
        if running.views == 0 {
            let running = state.running.take();
            drop(state);
            drop(running);
        }
    }
}

fn spawn() -> Result<Running, String> {
    let (sender, messages) = channel();
    let trapped = Arc::new(AtomicBool::new(false));
    let thread = ThreadBuilder::new()
        .name("bobcat-observer".to_owned())
        .spawn({
            let trapped = Arc::clone(&trapped);
            move || thread::run(&messages, &trapped)
        })
        .map_err(|error| format!("the observer thread did not start: {error}"))?;
    Ok(Running {
        sender,
        trapped,
        views: 0,
        _thread: ThreadJoin::new(thread),
    })
}

pub(crate) struct ObservedView {
    group: ObserverGroup,
    view: ViewKey,
    snapshot: bool,
    commit: Option<u64>,
    offsets: Vec<(NodeId, Vector2D<f32>)>,
}

impl ObservedView {
    pub(crate) fn observe<T>(&mut self, document: &mut Document<T>, interest: Interest) {
        document.observe(interest);
        document.set_box_tree_recorded(true);
        self.snapshot = true;
    }

    pub(crate) fn publish<T>(&mut self, document: &mut Document<T>) {
        let operations = if std::mem::take(&mut self.snapshot) {
            document.snapshot_operations()
        } else {
            document.take_operations()
        };
        let committed = document.committed_frame();
        let offsets = committed
            .as_deref()
            .map(|frame| adopted_offsets(document, frame))
            .unwrap_or_default();
        let offsets = (offsets != self.offsets).then(|| {
            self.offsets.clone_from(&offsets);
            offsets
        });
        let frame = committed.filter(|frame| self.commit != Some(frame.commit_id()));
        if operations.is_empty() && frame.is_none() && offsets.is_none() {
            return;
        }
        if let Some(frame) = &frame {
            self.commit = Some(frame.commit_id());
        }
        self.group.send(ToObserver::Commit(Box::new(Commit {
            view: self.view,
            operations,
            frame,
            offsets,
        })));
    }

    #[cfg(test)]
    pub(crate) fn sync(&self, reply: Sender<bool>) {
        self.group.send(ToObserver::Sync(reply));
    }
}

impl Drop for ObservedView {
    fn drop(&mut self) {
        self.group.send(ToObserver::Detach { view: self.view });
        self.group.release();
    }
}

fn adopted_offsets<T>(
    document: &Document<T>,
    frame: &CommittedFrame,
) -> Vec<(NodeId, Vector2D<f32>)> {
    frame
        .scroll_slots()
        .iter()
        .filter_map(|slot| {
            let offset = document.scroll_offset(slot.node);
            (offset != slot.offset).then_some((slot.node, offset))
        })
        .collect()
}
