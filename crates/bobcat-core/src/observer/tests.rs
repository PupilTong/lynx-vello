//! The observer thread's lifetime and its trap, without a view: a group
//! handle, a detached outbox per attached view, and a test message that
//! makes the thread panic.

use std::sync::Arc;

use super::{ObserverGroup, ToObserver};
use crate::EngineEvent;
use crate::link::{ViewNotice, detached_outbox};
use crate::view::NoWakeup;

#[test]
fn a_trap_is_reported_to_every_attached_view_and_refuses_later_ones() {
    let group = ObserverGroup::default();
    let (first, mut first_end) = detached_outbox(Arc::new(NoWakeup));
    let (second, mut second_end) = detached_outbox(Arc::new(NoWakeup));
    let first = group
        .attach(first.host_outbox(first.token().clone()))
        .expect("the thread starts");
    let second = group
        .attach(second.host_outbox(second.token().clone()))
        .expect("the thread is running");
    assert!(group.is_running());
    group.send(ToObserver::Panic);
    for notices in [&mut first_end.notices, &mut second_end.notices] {
        match notices.blocking_recv() {
            Some(ViewNotice::Engine(EngineEvent::Panicked(error))) => {
                assert!(
                    error.message.starts_with("the observer thread panicked"),
                    "{}",
                    error.message
                );
            }
            _ => panic!("each attached view is told the thread trapped"),
        }
    }
    let (third, _third_end) = detached_outbox(Arc::new(NoWakeup));
    assert!(
        group
            .attach(third.host_outbox(third.token().clone()))
            .is_err()
    );
    drop(first);
    assert!(group.is_running());
    drop(second);
    assert!(!group.is_running(), "joined once the last view let go");
    let (fourth, _fourth_end) = detached_outbox(Arc::new(NoWakeup));
    let fourth = group
        .attach(fourth.host_outbox(fourth.token().clone()))
        .expect("a later view starts a new thread");
    drop(fourth);
    assert!(!group.is_running());
}
