//! Where a page's commit goes, as one state: kept for a painter that has not
//! bound the view, published, or held for the painter's next frame post.
//!
//! The decision read five values kept in two modules (the slot's binding, the
//! frame it kept while unbound and its hold, the page's per-entry mark, and
//! `Published::commit_held`), and no type said which combinations exist. A
//! painter binds a view once and a detach leaves its metrics, so a hold
//! exists only once the view is bound, and an unbound view keeps its newest
//! commit and nothing else: [`Publication`] has exactly those values. The
//! entry's eligibility (it may hold, no script ran since its checkpoint
//! generation, it applied no frame post) is legal with every publication.
//!
//! `settle(e, b, d)`: `e` the entry is eligible, `b` a painter's metrics are
//! in the seat's watch, `d` the document needs a commit; `k` the kept frame.
//!
//! | publication     | e | b | d | next             | action                 |
//! |-----------------|---|---|---|------------------|------------------------|
//! | `Unbound(k)`    | * | 0 | 0 | `Unbound(k)`     |                        |
//! | `Unbound(k)`    | * | 0 | 1 | `Unbound(k)`     | `Commit`               |
//! | `Unbound(None)` | 1 | 1 | 1 | `Bound(Held)`    | `Hold`                 |
//! | `Unbound(k)`    | * | 1 | 1 | `Bound(NotHeld)` | `Commit`, all others   |
//! | `Unbound(k)`    | * | 1 | 0 | `Bound(NotHeld)` | `Publish(k)` if any    |
//! | `Bound(_)`      | 1 | * | 1 | `Bound(Held)`    | `Hold`                 |
//! | `Bound(h)`      | 0 | * | 1 | `Bound(h)`       | `Commit`               |
//! | `Bound(h)`      | * | * | 0 | `Bound(h)`       |                        |
//!
//! | publication             | event               | next                    | action       |
//! |-------------------------|---------------------|-------------------------|--------------|
//! | `Unbound(_)`            | `bind`              | `Bound(NotHeld)`        |              |
//! | `Unbound(_)`            | `committed(f)`      | `Unbound(Some(f))`      |              |
//! | `Bound(_)`              | `committed(f)`      | `Bound(NotHeld)`        | `Publish(f)` |
//! | `Bound(Held*)`          | `begin_entry(Some)` | `Bound(HeldLayoutOwed)` |              |
//! | `Bound(Held*)`          | `begin_entry(None)` | `Bound(Held)`           | `LayOut`     |
//! | `Bound(HeldLayoutOwed)` | `lay_out`           | `Bound(Held)`           | `LayOut`     |
//! | other                   | `bind`, `begin_entry`, `lay_out` | unchanged  |              |
//!
//! `Held*` is `Held` or `HeldLayoutOwed`. `bind` comes from a flush, which
//! commits next, or from the document's creation, before any commit, so it
//! drops `k`. A bound view holds over no frame kept while unbound, because
//! that frame was never shown. `HeldLayoutOwed` is an entry's state, ended by
//! the settle that commits or holds again; a held document stays dirty until
//! it commits, so the last settle row never meets it. `begin_entry(g)`
//! records `g`, `frame_posted` clears it and `end_entry` answers whether it is
//! still the runtime's generation, clearing it. `Commit` makes the caller
//! commit, which delivers `committed`. `Published` says a commit is held from
//! `Hold` until the next `Publish` or the view's end; [`DocumentSlot::perform`]
//! and [`CommitPolicy::end`] are its only writers.

use std::sync::Arc;

use terminus::link::CommittedFrame;

use super::DocumentSlot;
use crate::link::ViewOutbox;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CommitHold {
    NotHeld,
    Held,
    HeldLayoutOwed,
}

#[derive(Debug)]
enum Publication {
    Unbound(Option<Arc<CommittedFrame>>),
    Bound(CommitHold),
}

#[derive(Debug)]
pub(crate) struct CommitPolicy {
    publication: Publication,
    entry: Option<u64>,
}

#[derive(Debug)]
pub(super) enum CommitAction {
    None,
    LayOut,
    Hold,
    Commit,
    Publish(Arc<CommittedFrame>),
}

impl CommitPolicy {
    pub(super) const fn new() -> Self {
        Self {
            publication: Publication::Unbound(None),
            entry: None,
        }
    }

    pub(crate) fn end(outbox: &ViewOutbox) {
        outbox.set_commit_held(false);
    }

    #[cfg(test)]
    pub(super) const fn hold(&self) -> CommitHold {
        match self.publication {
            Publication::Unbound(_) => CommitHold::NotHeld,
            Publication::Bound(hold) => hold,
        }
    }

    pub(super) const fn layout_owed(&self) -> bool {
        matches!(
            self.publication,
            Publication::Bound(CommitHold::HeldLayoutOwed)
        )
    }

    pub(super) fn bind(&mut self) {
        if let Publication::Unbound(_) = self.publication {
            self.publication = Publication::Bound(CommitHold::NotHeld);
        }
    }

    pub(super) fn begin_entry(&mut self, may_hold_since: Option<u64>) -> CommitAction {
        self.entry = may_hold_since;
        match self.publication {
            Publication::Bound(CommitHold::Held | CommitHold::HeldLayoutOwed) => {
                if may_hold_since.is_some() {
                    self.publication = Publication::Bound(CommitHold::HeldLayoutOwed);
                    CommitAction::None
                } else {
                    self.publication = Publication::Bound(CommitHold::Held);
                    CommitAction::LayOut
                }
            }
            Publication::Unbound(_) | Publication::Bound(CommitHold::NotHeld) => CommitAction::None,
        }
    }

    pub(super) fn lay_out(&mut self) -> CommitAction {
        if self.layout_owed() {
            self.publication = Publication::Bound(CommitHold::Held);
            return CommitAction::LayOut;
        }
        CommitAction::None
    }

    pub(super) const fn frame_posted(&mut self) {
        self.entry = None;
    }

    pub(super) fn end_entry(&mut self, generation: impl FnOnce() -> u64) -> bool {
        self.entry
            .take()
            .is_some_and(|started| started == generation())
    }

    pub(super) fn settle(&mut self, eligible: bool, bound: bool, dirty: bool) -> CommitAction {
        let publication = std::mem::replace(
            &mut self.publication,
            Publication::Bound(CommitHold::NotHeld),
        );
        let (next, action) = match publication {
            Publication::Unbound(kept) if !bound => {
                let action = if dirty {
                    CommitAction::Commit
                } else {
                    CommitAction::None
                };
                (Publication::Unbound(kept), action)
            }
            Publication::Unbound(kept) => match (dirty, kept) {
                (true, None) if eligible => {
                    (Publication::Bound(CommitHold::Held), CommitAction::Hold)
                }
                (true, _) => (
                    Publication::Bound(CommitHold::NotHeld),
                    CommitAction::Commit,
                ),
                (false, Some(frame)) => (
                    Publication::Bound(CommitHold::NotHeld),
                    CommitAction::Publish(frame),
                ),
                (false, None) => (Publication::Bound(CommitHold::NotHeld), CommitAction::None),
            },
            Publication::Bound(_) if dirty && eligible => {
                (Publication::Bound(CommitHold::Held), CommitAction::Hold)
            }
            Publication::Bound(hold) if dirty => (Publication::Bound(hold), CommitAction::Commit),
            Publication::Bound(hold) => (Publication::Bound(hold), CommitAction::None),
        };
        self.publication = next;
        action
    }

    pub(super) fn committed(&mut self, frame: Arc<CommittedFrame>) -> CommitAction {
        match self.publication {
            Publication::Unbound(_) => {
                self.publication = Publication::Unbound(Some(frame));
                CommitAction::None
            }
            Publication::Bound(_) => {
                self.publication = Publication::Bound(CommitHold::NotHeld);
                CommitAction::Publish(frame)
            }
        }
    }
}

impl DocumentSlot {
    pub(super) fn perform(&mut self, action: CommitAction) {
        match action {
            CommitAction::None => {}
            CommitAction::LayOut => self.document_mut().layout(),
            CommitAction::Hold => self.outbox.set_commit_held(true),
            CommitAction::Commit => {
                self.commit_frame();
            }
            CommitAction::Publish(frame) => self.outbox.publish_frame(frame),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use terminus::link::CommittedFrame;

    use super::{CommitAction, CommitHold, CommitPolicy, Publication};
    use crate::main::tree::{
        Autoplays, ComponentEvents, ImageSources, PageConfig, Videos, Viewport, new_document,
    };

    fn frame() -> Arc<CommittedFrame> {
        new_document(
            Viewport::new(10.0, 10.0),
            crate::view::DeviceSize::new(10.0, 10.0),
            PageConfig::default(),
            ComponentEvents::default(),
            Autoplays::default(),
            ImageSources::default(),
            Videos::default(),
        )
        .commit()
    }

    fn unbound(kept: bool) -> CommitPolicy {
        let mut policy = CommitPolicy::new();
        if kept {
            assert!(matches!(policy.committed(frame()), CommitAction::None));
        }
        policy
    }

    fn bound(hold: CommitHold) -> CommitPolicy {
        CommitPolicy {
            publication: Publication::Bound(hold),
            entry: None,
        }
    }

    fn kept(policy: &CommitPolicy) -> Option<bool> {
        match &policy.publication {
            Publication::Unbound(kept) => Some(kept.is_some()),
            Publication::Bound(_) => None,
        }
    }

    const HOLDS: [CommitHold; 3] = [
        CommitHold::NotHeld,
        CommitHold::Held,
        CommitHold::HeldLayoutOwed,
    ];

    #[test]
    fn an_unbound_view_keeps_its_newest_commit_and_never_holds() {
        for (eligible, dirty) in [(false, false), (false, true), (true, false), (true, true)] {
            for was_kept in [false, true] {
                let mut policy = unbound(was_kept);
                let action = policy.settle(eligible, false, dirty);
                assert_eq!(
                    matches!(action, CommitAction::Commit),
                    dirty,
                    "an unbound dirty document commits, whatever the entry"
                );
                if !dirty {
                    assert!(matches!(action, CommitAction::None));
                }
                assert_eq!(kept(&policy), Some(was_kept));
                assert_eq!(policy.hold(), CommitHold::NotHeld);
            }
        }
        let mut policy = unbound(true);
        assert!(matches!(policy.committed(frame()), CommitAction::None));
        assert_eq!(kept(&policy), Some(true), "the newest commit replaces it");
    }

    #[test]
    fn the_binding_publishes_the_kept_frame_or_commits_and_never_holds_over_it() {
        for eligible in [false, true] {
            let mut policy = unbound(true);
            assert!(matches!(
                policy.settle(eligible, true, false),
                CommitAction::Publish(_)
            ));
            assert_eq!(policy.hold(), CommitHold::NotHeld);
            assert_eq!(kept(&policy), None);

            let mut policy = unbound(true);
            assert!(
                matches!(policy.settle(eligible, true, true), CommitAction::Commit),
                "a frame never shown is not held over"
            );
            assert_eq!(policy.hold(), CommitHold::NotHeld);
            assert!(matches!(
                policy.committed(frame()),
                CommitAction::Publish(_)
            ));
        }

        let mut policy = unbound(false);
        assert!(matches!(
            policy.settle(true, true, true),
            CommitAction::Hold
        ));
        assert_eq!(policy.hold(), CommitHold::Held);

        let mut policy = unbound(false);
        assert!(matches!(
            policy.settle(false, true, true),
            CommitAction::Commit
        ));
        assert_eq!(policy.hold(), CommitHold::NotHeld);

        let mut policy = unbound(false);
        assert!(matches!(
            policy.settle(true, true, false),
            CommitAction::None
        ));
        assert_eq!(kept(&policy), None);
    }

    #[test]
    fn bind_drops_the_kept_frame_and_does_nothing_once_bound() {
        let mut policy = unbound(true);
        policy.bind();
        assert_eq!(kept(&policy), None);
        assert_eq!(policy.hold(), CommitHold::NotHeld);
        for hold in HOLDS {
            let mut policy = bound(hold);
            policy.bind();
            assert_eq!(policy.hold(), hold);
        }
    }

    #[test]
    fn a_bound_view_holds_only_an_eligible_dirty_settle() {
        for hold in HOLDS {
            for bound_now in [false, true] {
                let mut policy = bound(hold);
                assert!(matches!(
                    policy.settle(true, bound_now, true),
                    CommitAction::Hold
                ));
                assert_eq!(policy.hold(), CommitHold::Held);

                let mut policy = bound(hold);
                assert!(matches!(
                    policy.settle(false, bound_now, true),
                    CommitAction::Commit
                ));
                assert_eq!(policy.hold(), hold, "the commit's own event clears it");
                assert!(matches!(
                    policy.committed(frame()),
                    CommitAction::Publish(_)
                ));
                assert_eq!(policy.hold(), CommitHold::NotHeld);

                for eligible in [false, true] {
                    let mut policy = bound(hold);
                    assert!(matches!(
                        policy.settle(eligible, bound_now, false),
                        CommitAction::None
                    ));
                    assert_eq!(policy.hold(), hold);
                }
            }
        }
    }

    #[test]
    fn an_entry_lays_a_held_commit_out_now_or_when_script_needs_it() {
        for hold in [CommitHold::Held, CommitHold::HeldLayoutOwed] {
            let mut policy = bound(hold);
            assert!(matches!(policy.begin_entry(None), CommitAction::LayOut));
            assert_eq!(policy.hold(), CommitHold::Held);
            assert!(matches!(policy.lay_out(), CommitAction::None));

            let mut policy = bound(hold);
            assert!(matches!(policy.begin_entry(Some(4)), CommitAction::None));
            assert_eq!(policy.hold(), CommitHold::HeldLayoutOwed);
            assert!(policy.layout_owed());
            assert!(matches!(policy.lay_out(), CommitAction::LayOut));
            assert_eq!(policy.hold(), CommitHold::Held);
            assert!(matches!(policy.lay_out(), CommitAction::None), "once");
        }
    }

    #[test]
    fn an_entry_with_nothing_held_lays_nothing_out() {
        let policies = [unbound(false), unbound(true), bound(CommitHold::NotHeld)];
        for mut policy in policies {
            let before = kept(&policy);
            for may_hold in [None, Some(1)] {
                assert!(matches!(policy.begin_entry(may_hold), CommitAction::None));
                assert!(!policy.layout_owed());
                assert!(matches!(policy.lay_out(), CommitAction::None));
            }
            assert_eq!(kept(&policy), before);
            assert_eq!(policy.hold(), CommitHold::NotHeld);
        }
    }

    #[test]
    fn an_entry_is_eligible_only_at_the_generation_it_began_and_before_a_frame_post() {
        let mut policy = bound(CommitHold::NotHeld);
        let _ = policy.begin_entry(Some(7));
        assert!(policy.end_entry(|| 7));
        assert!(
            !policy.end_entry(|| unreachable!("nothing is recorded")),
            "end_entry clears the mark"
        );

        let _ = policy.begin_entry(Some(7));
        assert!(!policy.end_entry(|| 8), "script ran over the entry");

        let _ = policy.begin_entry(Some(7));
        policy.frame_posted();
        assert!(!policy.end_entry(|| unreachable!("a frame post cleared it")));

        let _ = policy.begin_entry(None);
        assert!(!policy.end_entry(|| unreachable!("the entry cannot hold")));

        policy.frame_posted();
        assert_eq!(policy.hold(), CommitHold::NotHeld, "a post moves no commit");
    }
}
