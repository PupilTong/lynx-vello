//! The Render Worker's half of a CDP session: the sink core's devtools
//! backend writes into, and the one session a renderer keeps.
//!
//! `DevtoolsSink::message` runs on `bobcat-main` or a worker realm's thread
//! while core holds the attachment's outlet lock, and only the Render Worker
//! may call the facade's posting function, so the sink appends the text to a
//! queue and wakes the Render Worker through the renderer's
//! `EventRequester`; `closed` sets a flag and wakes it too. The renderer's
//! pump posts what is queued.
//!
//! `Devtools::pump` reads the flag before it takes the queue. Core starts no
//! `message` call after `closed`, so a pump that saw the flag set also takes
//! every message written before it, and posts the close after them. A pump
//! that saw the flag unset leaves the close to the next pump, which
//! `closed`'s wake asks for.
//!
//! A session the renderer ends itself is dropped before the queue is read
//! for the last time. Dropping it takes the outlet lock, so no `message` call
//! is running then or starts afterwards. Core does not call `closed` for a
//! session dropped this way, so the close a load owes the facade is posted
//! here, after the messages queued before it.
//!
//! The session is a type parameter so that the native test build checks
//! these orders without a view.

use std::mem;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use bobcat_core::{DevtoolsSink, EventRequester};

pub(crate) struct DevtoolsQueue {
    messages: Mutex<Vec<String>>,
    closed: AtomicBool,
    wake: Arc<dyn EventRequester>,
}

impl DevtoolsQueue {
    pub(crate) fn new(wake: Arc<dyn EventRequester>) -> Self {
        Self {
            messages: Mutex::new(Vec::new()),
            closed: AtomicBool::new(false),
            wake,
        }
    }

    fn take(&self) -> Vec<String> {
        mem::take(&mut *self.messages.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl DevtoolsSink for DevtoolsQueue {
    fn message(&self, message: String) {
        self.messages
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(message);
        self.wake.request_event();
    }

    fn closed(&self) {
        self.closed.store(true, Ordering::Release);
        self.wake.request_event();
    }
}

impl std::fmt::Debug for DevtoolsQueue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DevtoolsQueue")
            .field("closed", &self.closed.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
struct Open<S> {
    number: u32,
    session: S,
    queue: Arc<DevtoolsQueue>,
}

#[derive(Debug)]
pub(crate) struct Devtools<S>(Option<Open<S>>);

impl<S> Default for Devtools<S> {
    fn default() -> Self {
        Self(None)
    }
}

impl<S> Devtools<S> {
    pub(crate) const fn is_open(&self) -> bool {
        self.0.is_some()
    }

    pub(crate) fn open(&mut self, number: u32, session: S, queue: Arc<DevtoolsQueue>) {
        self.0 = Some(Open {
            number,
            session,
            queue,
        });
    }

    pub(crate) fn session(&self, number: u32) -> Option<&S> {
        self.0
            .as_ref()
            .filter(|open| open.number == number)
            .map(|open| &open.session)
    }

    pub(crate) fn detach(&mut self, number: u32) {
        if self.0.as_ref().is_some_and(|open| open.number == number) {
            self.0 = None;
        }
    }

    pub(crate) fn drop_session(&mut self) {
        self.0 = None;
    }

    pub(crate) fn pump(&mut self, mut post: impl FnMut(u32, Option<String>)) {
        let Some(open) = &self.0 else {
            return;
        };
        let closed = open.queue.closed.load(Ordering::Acquire);
        let number = open.number;
        for message in open.queue.take() {
            post(number, Some(message));
        }
        if closed {
            self.0 = None;
            post(number, None);
        }
    }

    pub(crate) fn close(&mut self, mut post: impl FnMut(u32, Option<String>)) {
        let Some(Open {
            number,
            session,
            queue,
        }) = self.0.take()
        else {
            return;
        };
        drop(session);
        for message in queue.take() {
            post(number, Some(message));
        }
        post(number, None);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::thread;

    use super::*;

    #[derive(Debug, Default)]
    struct Wakes(AtomicUsize);

    impl EventRequester for Wakes {
        fn request_event(&self) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Seen {
        Message(u32, String),
        Closed(u32),
        SessionDropped(u32),
    }

    type Log = Arc<Mutex<Vec<Seen>>>;

    #[derive(Debug)]
    struct Session {
        number: u32,
        log: Log,
    }

    impl Drop for Session {
        fn drop(&mut self) {
            self.log
                .lock()
                .unwrap()
                .push(Seen::SessionDropped(self.number));
        }
    }

    fn opened(number: u32, log: &Log) -> (Devtools<Session>, Arc<DevtoolsQueue>, Arc<Wakes>) {
        let wakes = Arc::new(Wakes::default());
        let queue = Arc::new(DevtoolsQueue::new(wakes.clone()));
        let mut devtools = Devtools::default();
        devtools.open(
            number,
            Session {
                number,
                log: Arc::clone(log),
            },
            Arc::clone(&queue),
        );
        (devtools, queue, wakes)
    }

    fn poster(log: &Log) -> impl FnMut(u32, Option<String>) + '_ {
        move |number, message| {
            log.lock().unwrap().push(match message {
                Some(text) => Seen::Message(number, text),
                None => Seen::Closed(number),
            });
        }
    }

    fn seen(log: &Log) -> Vec<Seen> {
        mem::take(&mut *log.lock().unwrap())
    }

    #[test]
    fn each_write_wakes_the_render_worker() {
        let log = Log::default();
        let (_devtools, queue, wakes) = opened(1, &log);
        queue.message("a".to_owned());
        queue.message("b".to_owned());
        queue.closed();
        assert_eq!(wakes.0.load(Ordering::Acquire), 3);
    }

    #[test]
    fn a_pump_posts_messages_in_order_and_keeps_an_open_session() {
        let log = Log::default();
        let (mut devtools, queue, _) = opened(7, &log);
        queue.message("first".to_owned());
        queue.message("second".to_owned());
        devtools.pump(poster(&log));
        assert_eq!(
            seen(&log),
            [
                Seen::Message(7, "first".to_owned()),
                Seen::Message(7, "second".to_owned()),
            ]
        );
        assert!(devtools.is_open());
        devtools.pump(poster(&log));
        assert_eq!(seen(&log), []);
    }

    #[test]
    fn a_close_is_posted_after_the_messages_written_before_it() {
        let log = Log::default();
        let (mut devtools, queue, _) = opened(3, &log);
        queue.message("answer".to_owned());
        queue.closed();
        devtools.pump(poster(&log));
        assert_eq!(
            seen(&log),
            [
                Seen::Message(3, "answer".to_owned()),
                Seen::SessionDropped(3),
                Seen::Closed(3),
            ]
        );
        assert!(!devtools.is_open());
        devtools.pump(poster(&log));
        assert_eq!(seen(&log), []);
    }

    #[test]
    fn a_close_written_on_another_thread_follows_every_message() {
        const COUNT: usize = 2_000;
        let log = Log::default();
        let (mut devtools, queue, _) = opened(9, &log);
        let writer = {
            let queue = Arc::clone(&queue);
            thread::spawn(move || {
                for index in 0..COUNT {
                    queue.message(index.to_string());
                }
                queue.closed();
            })
        };
        while devtools.is_open() {
            devtools.pump(poster(&log));
            thread::yield_now();
        }
        writer.join().unwrap();
        let mut expected: Vec<_> = (0..COUNT)
            .map(|index| Seen::Message(9, index.to_string()))
            .collect();
        expected.push(Seen::SessionDropped(9));
        expected.push(Seen::Closed(9));
        assert_eq!(seen(&log), expected);
    }

    #[test]
    fn closing_drops_the_session_then_posts_what_was_queued_and_the_close() {
        let log = Log::default();
        let (mut devtools, queue, _) = opened(4, &log);
        queue.message("queued".to_owned());
        devtools.close(poster(&log));
        assert_eq!(
            seen(&log),
            [
                Seen::SessionDropped(4),
                Seen::Message(4, "queued".to_owned()),
                Seen::Closed(4),
            ]
        );
        assert!(!devtools.is_open());
        devtools.close(poster(&log));
        assert_eq!(seen(&log), []);
    }

    #[test]
    fn only_the_open_number_reaches_the_session_or_detaches_it() {
        let log = Log::default();
        let (mut devtools, queue, _) = opened(5, &log);
        assert!(devtools.session(4).is_none());
        assert_eq!(devtools.session(5).map(|session| session.number), Some(5));
        devtools.detach(4);
        assert!(devtools.is_open());
        assert_eq!(seen(&log), []);
        queue.message("dropped".to_owned());
        devtools.detach(5);
        assert!(!devtools.is_open());
        assert_eq!(seen(&log), [Seen::SessionDropped(5)]);
    }

    #[test]
    fn dropping_the_session_posts_nothing() {
        let log = Log::default();
        let (mut devtools, queue, _) = opened(6, &log);
        queue.message("unread".to_owned());
        devtools.drop_session();
        devtools.pump(poster(&log));
        assert_eq!(seen(&log), [Seen::SessionDropped(6)]);
    }
}
