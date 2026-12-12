//! What a painter knows of its frame posts and of the commit its view holds,
//! as one value.
//!
//! A post is numbered by the painter (`sent`), across every view it has been
//! attached to, and serviced by the view, which counts from zero; so whether
//! a post to the attached view is outstanding is that view's serviced count
//! against the last post sent to it. A commit held by main wants a frame and
//! is answered by one post at a time. These facts were two counters of the
//! painter and its copy of `Published::commit_held`, which `release_seat`
//! cleared by hand so that a painter with no view wanted no frame. Here a
//! painter with no view is [`ViewPosts::Released`], which has neither a last
//! post nor a held commit.
//!
//! | view                    | event           | next                       | answer       |
//! |-------------------------|-----------------|----------------------------|--------------|
//! | any                     | `attach(s)`     | `Attached { 0, false }`    |              |
//! | any                     | `release`       | `Released`                 |              |
//! | `Attached { last, _ }`  | `observe(h)`    | `Attached { last, h }`     |              |
//! | `Attached { _, h }`     | `post`          | `Attached { sent + 1, h }` | `sent + 1`   |
//! | `Released`              | `observe(_)` (illegal) | `Released`          |              |
//! | `Released`              | `post` (illegal)       | `Released`          | none         |
//!
//! `attach(s)` also raises `sent` to `s`, the new view's serviced count, so a
//! post to it is numbered after every post it has already serviced, from any
//! painter. Queries: `commit_held` is `Attached { commit_held: true }`, and
//! `held_commit_due(s)` is that with `last <= s`, so a held commit is asked
//! for once per serviced post.
//!
//! The painter releases when it detaches and when its view is gone or the
//! view's frame cannot be adopted; in both it drops the seat, and a painter
//! with no seat neither observes nor posts, so the illegal rows are never
//! delivered and leave the state as it is. `Released` therefore always
//! coincides with an empty seat. A view dropped while attached stays
//! `Attached` until the painter's next poll releases it; until then
//! `is_attached`, which reads the seat, keeps that view's held commit from
//! being wanted.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FramePosts {
    sent: u64,
    view: ViewPosts,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ViewPosts {
    Released,
    Attached { last_post: u64, commit_held: bool },
}

impl FramePosts {
    pub(super) const fn new() -> Self {
        Self {
            sent: 0,
            view: ViewPosts::Released,
        }
    }

    pub(super) fn attach(&mut self, serviced: u64) {
        self.sent = self.sent.max(serviced);
        self.view = ViewPosts::Attached {
            last_post: 0,
            commit_held: false,
        };
    }

    pub(super) const fn release(&mut self) {
        self.view = ViewPosts::Released;
    }

    pub(super) const fn observe(&mut self, commit_held: bool) {
        if let ViewPosts::Attached { last_post, .. } = self.view {
            self.view = ViewPosts::Attached {
                last_post,
                commit_held,
            };
        }
    }

    pub(super) const fn post(&mut self) -> Option<u64> {
        let ViewPosts::Attached { commit_held, .. } = self.view else {
            return None;
        };
        self.sent += 1;
        self.view = ViewPosts::Attached {
            last_post: self.sent,
            commit_held,
        };
        Some(self.sent)
    }

    pub(super) const fn commit_held(&self) -> bool {
        matches!(
            self.view,
            ViewPosts::Attached {
                commit_held: true,
                ..
            }
        )
    }

    pub(super) const fn held_commit_due(&self, serviced: u64) -> bool {
        matches!(
            self.view,
            ViewPosts::Attached { last_post, commit_held: true } if last_post <= serviced
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{FramePosts, ViewPosts};

    fn attached(sent: u64, last_post: u64, commit_held: bool) -> FramePosts {
        FramePosts {
            sent,
            view: ViewPosts::Attached {
                last_post,
                commit_held,
            },
        }
    }

    #[test]
    fn a_painter_with_no_view_wants_no_frame_and_posts_nothing() {
        let mut posts = FramePosts::new();
        assert!(!posts.commit_held());
        assert!(!posts.held_commit_due(u64::MAX));
        posts.observe(true);
        assert_eq!(posts, FramePosts::new(), "observe is ignored");
        assert_eq!(posts.post(), None, "post is ignored");
        assert_eq!(posts, FramePosts::new());
    }

    #[test]
    fn a_held_commit_is_asked_for_once_per_serviced_post() {
        let mut posts = FramePosts::new();
        posts.attach(0);
        posts.observe(true);
        assert!(posts.commit_held());
        assert!(posts.held_commit_due(0));
        assert_eq!(posts.post(), Some(1));
        assert!(
            posts.commit_held(),
            "the commit is held until main publishes"
        );
        assert!(!posts.held_commit_due(0), "post 1 is outstanding");
        assert!(posts.held_commit_due(1));
        posts.observe(false);
        assert!(!posts.commit_held());
        assert!(!posts.held_commit_due(1));
    }

    #[test]
    fn any_post_counts_as_the_outstanding_one() {
        let mut posts = FramePosts::new();
        posts.attach(0);
        assert_eq!(posts.post(), Some(1), "a post made for another reason");
        posts.observe(true);
        assert!(!posts.held_commit_due(0));
        assert!(posts.held_commit_due(1));
    }

    #[test]
    fn attaching_numbers_posts_after_what_the_view_serviced_and_forgets_the_last_view() {
        let mut posts = attached(9, 9, true);
        posts.attach(4);
        assert_eq!(posts, attached(9, 0, false));
        assert!(!posts.commit_held());
        assert_eq!(posts.post(), Some(10));

        let mut posts = attached(3, 3, false);
        posts.attach(12);
        assert_eq!(posts.post(), Some(13), "after the posts the view serviced");
    }

    #[test]
    fn release_forgets_the_view_and_keeps_the_numbering() {
        for commit_held in [false, true] {
            let mut posts = attached(5, 5, commit_held);
            posts.release();
            assert!(!posts.commit_held());
            assert!(!posts.held_commit_due(u64::MAX));
            posts.release();
            posts.attach(0);
            assert_eq!(posts.post(), Some(6));
        }
    }
}
