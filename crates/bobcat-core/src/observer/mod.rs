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
//! is started by the first view that gets a consumer and ends when the last
//! one lets go, so a group in which nothing observes has no thread, no
//! channel and no mirror, and its documents record nothing.
//!
//! The thread is started on the thread that asks a view for a consumer, the
//! embedder's, where `LynxGroup::spawn` starts every other engine thread. On
//! wasm32 each engine thread is a Worker started by the Worker that asks for
//! it, and a Worker that never returns to its event loop, as `bobcat-main`
//! does not, cannot start one. So the group's handle on the embedder thread
//! holds the running thread only weakly: each observed view on `bobcat-main`
//! holds it, as does an activation on its way there, and the thread ends and
//! is joined when the last of them is dropped. No one counts views, and the
//! thread holds no handle to itself.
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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Weak};

use terminus::link::observe::{Interest, Operations};
use terminus::link::{CommittedFrame, Document, NodeId, Vector2D};

use crate::link::HostOutbox;
use crate::threads::{ThreadBuilder, ThreadJoin};
use crate::view::EngineError;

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

#[derive(Default)]
pub(crate) struct ObserverHome {
    running: RefCell<Weak<LinkState>>,
    #[cfg(test)]
    spawns: std::cell::Cell<usize>,
}

impl ObserverHome {
    pub(crate) fn link(&self) -> Result<ObserverLink, EngineError> {
        if let Some(state) = self.running.borrow().upgrade() {
            return Ok(ObserverLink(state));
        }
        let link = ObserverLink::spawn()?;
        *self.running.borrow_mut() = Arc::downgrade(&link.0);
        #[cfg(test)]
        self.spawns.set(self.spawns.get() + 1);
        Ok(link)
    }

    #[cfg(test)]
    pub(crate) fn is_running(&self) -> bool {
        self.running.borrow().strong_count() > 0
    }

    #[cfg(test)]
    pub(crate) fn spawns(&self) -> usize {
        self.spawns.get()
    }
}

#[derive(Clone)]
pub(crate) struct ObserverLink(Arc<LinkState>);

struct LinkState {
    sender: Sender<ToObserver>,
    trapped: Arc<AtomicBool>,
    next_view: AtomicU64,
    _thread: ThreadJoin,
}

impl ObserverLink {
    fn spawn() -> Result<Self, EngineError> {
        let (sender, messages) = channel();
        let trapped = Arc::new(AtomicBool::new(false));
        let thread = ThreadBuilder::new()
            .name("bobcat-observer".to_owned())
            .spawn({
                let trapped = Arc::clone(&trapped);
                move || thread::run(&messages, &trapped)
            })
            .map_err(|error| EngineError::Thread {
                name: "observer",
                message: error.to_string(),
            })?;
        Ok(Self(Arc::new(LinkState {
            sender,
            trapped,
            next_view: AtomicU64::new(0),
            _thread: ThreadJoin::new(thread),
        })))
    }

    pub(crate) fn attach(self, outbox: HostOutbox) -> Result<ObservedView, String> {
        let view = self.0.next_view.fetch_add(1, Ordering::Relaxed) + 1;
        if self.0.trapped.load(Ordering::Acquire)
            || self
                .0
                .sender
                .send(ToObserver::Attach { view, outbox })
                .is_err()
        {
            return Err("the observer thread panicked before this view attached".to_owned());
        }
        Ok(ObservedView {
            link: self,
            view,
            snapshot: false,
            commit: None,
            offsets: Vec::new(),
        })
    }

    fn send(&self, message: ToObserver) {
        let _ = self.0.sender.send(message);
    }
}

pub(crate) struct ObservedView {
    link: ObserverLink,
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
        self.link.send(ToObserver::Commit(Box::new(Commit {
            view: self.view,
            operations,
            frame,
            offsets,
        })));
    }

    #[cfg(test)]
    pub(crate) fn sync(&self, reply: Sender<bool>) {
        self.link.send(ToObserver::Sync(reply));
    }
}

impl Drop for ObservedView {
    fn drop(&mut self) {
        self.link.send(ToObserver::Detach { view: self.view });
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
