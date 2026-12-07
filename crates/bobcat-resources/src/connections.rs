//! The network connections of a view: `ResourceFetcher::connection` over
//! the platform's `Sockets` and `Fetch::open_stream`.
//!
//! Each view owns a table of what keeps each of its connections running,
//! touched only on the embedder's thread. Removing an entry drops it and so
//! ends the connection (a socket without a closing handshake), which is why
//! dropping the view's fetcher ends every connection it had.
//!
//! A socket is opened inside the executor's runtime context so the adapter
//! can spawn on it. An event stream runs HTML §9.2's connection loop with
//! `vant::event_stream`. A network error reestablishes the connection unless
//! it is [`futile`], one that a new attempt would meet again. The wait
//! before reconnecting is the parser's reconnection time with no backoff,
//! Chromium's behaviour.

use std::cell::RefCell;
use std::future::{Future, poll_fn};
use std::pin::{Pin, pin};
use std::task::Poll;

use bobcat_core::network::{
    ConnectionId, ConnectionRequest, EventStreamEvents, EventStreamRequest,
};
use rustc_hash::FxHashMap;
use tokio::sync::oneshot;
use url::Url;
use vant::error::{Failure, ResourceErrorKind, ResourceErrorPhase};
use vant::event_stream::{Event, Parser, Verdict};
use vant::platform::MaybeSend;
use vant::socket::{Socket, Sockets};
use vant::{ByteStream, Fetch, Platform};

use crate::transport::HttpSettings;
use crate::{Handle, Resources};

pub(crate) type Table<P> = RefCell<FxHashMap<ConnectionId, Connection<P>>>;

pub(crate) enum Connection<P: Platform> {
    Socket(<P::Sockets as Sockets>::Socket),
    Stream { _release: oneshot::Sender<()> },
}

pub(crate) fn request<P: Platform>(
    resources: &Resources<P>,
    table: &Table<P>,
    request: ConnectionRequest,
) {
    match request {
        ConnectionRequest::OpenSocket {
            id,
            request,
            events,
        } => {
            let socket = resources.open_socket(request, events);
            let replaced = table.borrow_mut().insert(id, Connection::Socket(socket));
            drop(replaced);
        }
        ConnectionRequest::SendSocket { id, message } => {
            if let Some(Connection::Socket(socket)) = table.borrow().get(&id) {
                socket.send(message);
            }
        }
        ConnectionRequest::CloseSocket { id, code, reason } => {
            if let Some(Connection::Socket(socket)) = table.borrow().get(&id) {
                socket.close(code, &reason);
            }
        }
        ConnectionRequest::OpenEventStream {
            id,
            request,
            events,
        } => {
            let (sender, released) = oneshot::channel();
            let replaced = table
                .borrow_mut()
                .insert(id, Connection::Stream { _release: sender });
            drop(replaced);
            let fetch = Handle::clone(&resources.shared.transports.fetch);
            let http = resources.shared.transports.http.clone();
            resources.spawn(until_released(
                run_event_stream(fetch, http, request, events),
                released,
            ));
        }
        ConnectionRequest::Release { id } => {
            let removed = table.borrow_mut().remove(&id);
            drop(removed);
        }
    }
}

pub(crate) trait StreamEvents: MaybeSend + 'static {
    fn opened(&self, url: &Url);
    fn event(&self, event: Event);
    fn reconnecting(&self);
    fn failed(self);
}

impl StreamEvents for EventStreamEvents {
    fn opened(&self, url: &Url) {
        Self::opened(self, url);
    }

    fn event(&self, event: Event) {
        Self::event(self, event);
    }

    fn reconnecting(&self) {
        Self::reconnecting(self);
    }

    fn failed(self) {
        Self::failed(self);
    }
}

pub(crate) async fn until_released(
    task: impl Future<Output = ()>,
    mut released: oneshot::Receiver<()>,
) {
    let mut task = pin!(task);
    poll_fn(|cx| {
        if Pin::new(&mut released).poll(cx).is_ready() {
            return Poll::Ready(());
        }
        task.as_mut().poll(cx)
    })
    .await;
}

pub(crate) fn futile(failure: &Failure) -> bool {
    match failure.kind {
        ResourceErrorKind::InvalidUrl
        | ResourceErrorKind::InvalidRequest
        | ResourceErrorKind::UnsupportedScheme
        | ResourceErrorKind::UnsupportedOperation => true,
        ResourceErrorKind::Unavailable => failure.phase == ResourceErrorPhase::Open,
        _ => false,
    }
}

pub(crate) async fn run_event_stream<F: Fetch, E: StreamEvents>(
    fetch: Handle<F>,
    http: HttpSettings,
    request: EventStreamRequest,
    events: E,
) {
    let mut parser = Parser::new();
    let mut dispatched = Vec::new();
    loop {
        let connection = vant::event_stream::request(
            request.url.clone(),
            parser.last_event_id(),
            http.timeout,
            http.max_redirects,
            http.user_agent.clone(),
            request.with_credentials,
        );
        match fetch.open_stream(connection).await {
            Err(failure) if futile(&failure) => {
                events.failed();
                return;
            }
            Err(_) => {}
            Ok((head, mut stream)) => {
                if vant::event_stream::judge(&head) == Verdict::Fail {
                    events.failed();
                    return;
                }
                events.opened(&head.url);
                while let Some(Ok(bytes)) = stream.chunk().await {
                    parser.feed(&bytes, &mut dispatched);
                    for event in dispatched.drain(..) {
                        events.event(event);
                    }
                }
            }
        }
        events.reconnecting();
        crate::executor::sleep(parser.reconnection_time()).await;
        parser.reconnected();
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
