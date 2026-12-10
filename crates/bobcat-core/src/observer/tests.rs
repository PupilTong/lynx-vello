//! The observer thread's lifetime and its trap, without a view: a group's
//! home, a detached outbox per attached view, and either a test message or a
//! batch the mirror refuses to make the thread panic.

use std::sync::Arc;

use terminus::link::observe::Interest;

use super::{Commit, ObserverHome, ToObserver};
use crate::EngineEvent;
use crate::link::{ViewNotice, detached_outbox};
use crate::main::tree::{
    Autoplays, ComponentEvents, ImageSources, PageConfig, Videos, Viewport, new_document,
};
use crate::view::NoWakeup;

#[test]
fn a_trap_is_reported_to_every_attached_view_and_refuses_later_ones() {
    let home = ObserverHome::default();
    let (first, mut first_end) = detached_outbox(Arc::new(NoWakeup));
    let (second, mut second_end) = detached_outbox(Arc::new(NoWakeup));
    let first = home
        .link()
        .expect("the thread starts")
        .attach(first.host_outbox(first.token().clone()))
        .expect("the view attaches");
    let second = home
        .link()
        .expect("the thread is running")
        .attach(second.host_outbox(second.token().clone()))
        .expect("the view attaches");
    assert!(home.is_running());
    assert_eq!(home.spawns(), 1);
    home.link()
        .expect("the thread is running")
        .send(ToObserver::Panic);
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
        home.link()
            .expect("the trapped thread's link is still held")
            .attach(third.host_outbox(third.token().clone()))
            .is_err()
    );
    drop(first);
    assert!(home.is_running());
    drop(second);
    assert!(!home.is_running(), "joined once the last view let go");
    let (fourth, _fourth_end) = detached_outbox(Arc::new(NoWakeup));
    let fourth = home
        .link()
        .expect("a later view starts a new thread")
        .attach(fourth.host_outbox(fourth.token().clone()))
        .expect("the view attaches");
    assert_eq!(home.spawns(), 2);
    drop(fourth);
    assert!(!home.is_running());
}

#[test]
fn a_batch_the_mirror_refuses_traps_the_thread_and_is_reported() {
    let home = ObserverHome::default();
    let (outbox, mut end) = detached_outbox(Arc::new(NoWakeup));
    let link = home.link().expect("the thread starts");
    let observed = link
        .clone()
        .attach(outbox.host_outbox(outbox.token().clone()))
        .expect("the view attaches");
    let mut document = new_document(
        Viewport::new(393.0, 727.0),
        crate::DeviceSize::new(393.0, 727.0),
        PageConfig::default(),
        ComponentEvents::default(),
        Autoplays::default(),
        ImageSources::default(),
        Videos::default(),
    );
    document.observe(Interest::new());
    let _snapshot = document
        .take_operations()
        .expect("the first batch is the snapshot");
    let page = document.document_element().id();
    let element = document.create_element("view", ());
    document.append_child(page, element);
    let increment = document.take_operations().expect("the append is recorded");
    link.send(ToObserver::Commit(Box::new(Commit {
        view: observed.view,
        operations: Some(increment),
        frame: None,
        offsets: None,
    })));
    match end.notices.blocking_recv() {
        Some(ViewNotice::Engine(EngineEvent::Panicked(error))) => {
            assert!(
                error.message.starts_with("the observer thread panicked"),
                "{}",
                error.message
            );
        }
        _ => panic!("the attached view is told the thread trapped"),
    }
}
