//! The network connections of a worker realm: the `WebSocket` and
//! `EventSource` of a card, as the requests a realm hands the embedder's
//! [`ResourceFetcher`](crate::resource::ResourceFetcher) and the events the
//! embedder answers with.
//!
//! A worker realm (the BTS or a plain `Worker`) declares the host module
//! `bobcat-internal:network`, which [`install`] registers over the realm's
//! [`Connections`] table. Each `new WebSocket(..)` or `new EventSource(..)`
//! is one entry under a [`ConnectionId`]: the worker's key and a number the
//! table counts up from one. Opening one checks its arguments with `vant`
//! (`SocketRequest::new`, `validate_close`, the URL parser) against the
//! view's base URL, and sends a [`ConnectionRequest`] as a `ViewNotice`;
//! `LynxView::pump` hands it to `ResourceFetcher::connection` on the
//! embedder's thread. A failure the standard names is answered to the realm
//! as the `DOMException` name, never thrown.
//!
//! An open request carries [`SocketEvents`] or [`EventStreamEvents`]: what
//! the connection produces is posted from whichever thread the embedder's
//! adapter runs on into the worker's message queue as a
//! `WorkerMessage::Connection`, the way a native-module callback is, and a
//! job of the worker calls `bobcat:websocket`'s or `bobcat:event-source`'s
//! export with primitive arguments. An event for a worker that is gone is
//! discarded. Dropping either event type before its terminal call reports
//! that terminal call: a socket closes with 1006, not clean, and a stream
//! fails.
//!
//! [`ConnectionRequest::Release`] says the realm is done with an id: the
//! fetcher removes its entry and drops the connection. The realm sends it
//! once per id, at the first of the job that delivers the id's terminal
//! event, `EventSource.close()`, and the drop of the realm's table at
//! teardown. After it, the realm ignores every event for the id.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use bytes::Bytes;
use quickjs_rust_bridge::{HostArgument, HostValue};
use rustc_hash::FxHashMap;
use tokio::sync::mpsc;
use url::Url;
use vant::event_stream::Event;
use vant::socket::{CloseError, SocketClose, SocketMessage, SocketRequest, SocketSink};

use crate::background::{WorkerKey, WorkerMessage};
use crate::clock::ClockInstant;
use crate::esm::{Export, NETWORK_HOST_SPECIFIER};
use crate::link::{HostOutbox, ViewNotice};
use crate::main::quickjs::{ScriptEngine, ScriptRuntime};
use crate::performance::PipelineRegistry;
use crate::script::ScriptError;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ConnectionId {
    worker: WorkerKey,
    connection: u32,
}

#[derive(Debug)]
pub enum ConnectionRequest {
    OpenSocket {
        id: ConnectionId,
        request: SocketRequest,
        events: SocketEvents,
    },
    SendSocket {
        id: ConnectionId,
        message: SocketMessage,
    },
    CloseSocket {
        id: ConnectionId,
        code: Option<u16>,
        reason: String,
    },
    OpenEventStream {
        id: ConnectionId,
        request: EventStreamRequest,
        events: EventStreamEvents,
    },
    Release {
        id: ConnectionId,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventStreamRequest {
    pub url: Url,
    pub with_credentials: bool,
}

#[derive(Clone)]
struct Inbox {
    connection: u32,
    messages: mpsc::WeakUnboundedSender<WorkerMessage>,
    registry: Arc<PipelineRegistry>,
}

impl Inbox {
    fn send(&self, kind: ConnectionEventKind) {
        if let Some(messages) = self.messages.upgrade() {
            let _ = messages.send(WorkerMessage::Connection(Box::new(ConnectionEvent {
                connection: self.connection,
                kind,
                enqueued: self.registry.js_blocking_stamp(),
            })));
        }
    }

    fn is_closed(&self) -> bool {
        self.messages
            .upgrade()
            .is_none_or(|sender| sender.is_closed())
    }
}

pub struct SocketEvents {
    inbox: Inbox,
    origin: String,
    closed: bool,
}

impl std::fmt::Debug for SocketEvents {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SocketEvents")
            .field("connection", &self.inbox.connection)
            .field("cancelled", &self.is_cancelled())
            .finish_non_exhaustive()
    }
}

impl SocketEvents {
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.inbox.is_closed()
    }
}

impl SocketSink for SocketEvents {
    fn opened(&self, protocol: &str, extensions: &str) {
        self.inbox.send(ConnectionEventKind::SocketOpened {
            protocol: protocol.to_owned(),
            extensions: extensions.to_owned(),
            origin: self.origin.clone(),
        });
    }

    fn message(&self, message: SocketMessage) {
        self.inbox.send(ConnectionEventKind::SocketMessage(message));
    }

    fn sent(&self, bytes: usize) {
        self.inbox.send(ConnectionEventKind::SocketSent(bytes));
    }

    fn closed(mut self, close: SocketClose) {
        self.closed = true;
        self.inbox.send(ConnectionEventKind::SocketClosed(close));
    }
}

impl Drop for SocketEvents {
    fn drop(&mut self) {
        if !self.closed {
            self.inbox
                .send(ConnectionEventKind::SocketClosed(SocketClose::abnormal()));
        }
    }
}

pub struct EventStreamEvents {
    inbox: Inbox,
    failed: bool,
}

impl std::fmt::Debug for EventStreamEvents {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EventStreamEvents")
            .field("connection", &self.inbox.connection)
            .field("cancelled", &self.is_cancelled())
            .finish_non_exhaustive()
    }
}

impl EventStreamEvents {
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.inbox.is_closed()
    }

    pub fn opened(&self, url: &Url) {
        self.inbox.send(ConnectionEventKind::StreamOpened {
            origin: url.origin().ascii_serialization(),
        });
    }

    pub fn event(&self, event: Event) {
        self.inbox.send(ConnectionEventKind::StreamEvent(event));
    }

    pub fn reconnecting(&self) {
        self.inbox.send(ConnectionEventKind::StreamReconnecting);
    }

    pub fn failed(mut self) {
        self.failed = true;
        self.inbox.send(ConnectionEventKind::StreamFailed);
    }
}

impl Drop for EventStreamEvents {
    fn drop(&mut self) {
        if !self.failed {
            self.inbox.send(ConnectionEventKind::StreamFailed);
        }
    }
}

pub(crate) struct ConnectionEvent {
    pub(crate) connection: u32,
    pub(crate) kind: ConnectionEventKind,
    pub(crate) enqueued: Option<ClockInstant>,
}

pub(crate) enum ConnectionEventKind {
    SocketOpened {
        protocol: String,
        extensions: String,
        origin: String,
    },
    SocketMessage(SocketMessage),
    SocketSent(usize),
    SocketClosed(SocketClose),
    StreamOpened {
        origin: String,
    },
    StreamEvent(Event),
    StreamReconnecting,
    StreamFailed,
}

impl ConnectionEventKind {
    const fn is_terminal(&self) -> bool {
        matches!(self, Self::SocketClosed(_) | Self::StreamFailed)
    }
}

enum Entry {
    Socket { url: Url, closing: bool },
    Stream { url: Url },
}

impl Entry {
    const fn url(&self) -> &Url {
        match self {
            Self::Socket { url, .. } | Self::Stream { url } => url,
        }
    }
}

pub(crate) struct Connections {
    worker: WorkerKey,
    host: HostOutbox,
    messages: mpsc::WeakUnboundedSender<WorkerMessage>,
    next: Cell<u32>,
    live: RefCell<FxHashMap<u32, Entry>>,
}

impl Connections {
    pub(crate) fn new(
        worker: WorkerKey,
        host: HostOutbox,
        messages: mpsc::WeakUnboundedSender<WorkerMessage>,
    ) -> Rc<Self> {
        Rc::new(Self {
            worker,
            host,
            messages,
            next: Cell::new(0),
            live: RefCell::default(),
        })
    }

    const fn id(&self, connection: u32) -> ConnectionId {
        ConnectionId {
            worker: self.worker,
            connection,
        }
    }

    fn inbox(&self, connection: u32) -> Inbox {
        Inbox {
            connection,
            messages: self.messages.clone(),
            registry: Arc::clone(self.host.registry()),
        }
    }

    fn request(&self, request: ConnectionRequest) {
        self.host.notify(ViewNotice::Connection(Box::new(request)));
    }

    fn allocate(&self, entry: Entry) -> u32 {
        let connection = self.next.get() + 1;
        self.next.set(connection);
        self.live.borrow_mut().insert(connection, entry);
        connection
    }

    fn open_socket(&self, url: &str, protocols: Vec<String>) -> HostValue {
        let Ok(request) = SocketRequest::new(url, Some(self.host.base()), protocols) else {
            return HostValue::String(SYNTAX_ERROR.to_owned());
        };
        let connection = self.allocate(Entry::Socket {
            url: request.url().clone(),
            closing: false,
        });
        let events = SocketEvents {
            inbox: self.inbox(connection),
            origin: request.url().origin().ascii_serialization(),
            closed: false,
        };
        self.request(ConnectionRequest::OpenSocket {
            id: self.id(connection),
            request,
            events,
        });
        HostValue::Number(f64::from(connection))
    }

    fn open_event_stream(&self, url: &str, with_credentials: bool) -> HostValue {
        let Ok(url) = Url::options().base_url(Some(self.host.base())).parse(url) else {
            return HostValue::String(SYNTAX_ERROR.to_owned());
        };
        let connection = self.allocate(Entry::Stream { url: url.clone() });
        let events = EventStreamEvents {
            inbox: self.inbox(connection),
            failed: false,
        };
        self.request(ConnectionRequest::OpenEventStream {
            id: self.id(connection),
            request: EventStreamRequest {
                url,
                with_credentials,
            },
            events,
        });
        HostValue::Number(f64::from(connection))
    }

    fn url(&self, connection: u32) -> Option<String> {
        self.live
            .borrow()
            .get(&connection)
            .map(|entry| entry.url().as_str().to_owned())
    }

    fn sending(&self, connection: u32) -> bool {
        matches!(
            self.live.borrow().get(&connection),
            Some(Entry::Socket { closing: false, .. })
        )
    }

    fn send(&self, connection: u32, message: SocketMessage) -> HostValue {
        #[expect(
            clippy::cast_precision_loss,
            reason = "a message's length is far below 2^53"
        )]
        let length = message.len() as f64;
        if self.sending(connection) {
            self.request(ConnectionRequest::SendSocket {
                id: self.id(connection),
                message,
            });
        }
        HostValue::Number(length)
    }

    fn close(&self, connection: u32, code: Option<u16>, reason: &str) -> HostValue {
        if let Err(error) = vant::socket::validate_close(code, reason) {
            return HostValue::String(
                match error {
                    CloseError::InvalidCode => INVALID_ACCESS_ERROR,
                    CloseError::ReasonTooLong => SYNTAX_ERROR,
                }
                .to_owned(),
            );
        }
        let started = match self.live.borrow_mut().get_mut(&connection) {
            Some(Entry::Socket { closing, .. }) if !*closing => {
                *closing = true;
                true
            }
            _ => false,
        };
        if started {
            self.request(ConnectionRequest::CloseSocket {
                id: self.id(connection),
                code,
                reason: reason.to_owned(),
            });
        }
        HostValue::Undefined
    }

    fn release(&self, connection: u32) {
        let removed = self.live.borrow_mut().remove(&connection);
        if removed.is_some() {
            self.request(ConnectionRequest::Release {
                id: self.id(connection),
            });
        }
    }

    pub(crate) fn accept(&self, event: &ConnectionEvent) -> bool {
        if !self.live.borrow().contains_key(&event.connection) {
            return false;
        }
        if event.kind.is_terminal() {
            self.release(event.connection);
        }
        true
    }

    #[cfg(test)]
    pub(crate) fn live(&self) -> usize {
        self.live.borrow().len()
    }
}

impl Drop for Connections {
    fn drop(&mut self) {
        let mut live: Vec<u32> = self.live.get_mut().drain().map(|(id, _)| id).collect();
        live.sort_unstable();
        for connection in live {
            self.request(ConnectionRequest::Release {
                id: self.id(connection),
            });
        }
    }
}

const SYNTAX_ERROR: &str = "SyntaxError";

const INVALID_ACCESS_ERROR: &str = "InvalidAccessError";

pub(crate) fn install(
    engine: &mut ScriptEngine,
    connections: &Rc<Connections>,
) -> Result<(), ScriptError> {
    let table = Rc::clone(connections);
    engine.register_host_module_function(
        NETWORK_HOST_SPECIFIER,
        "openSocket",
        1,
        move |arguments| {
            const NAME: &str = "bobcat-internal:network.openSocket";
            let url = string(NAME, arguments, 0)?;
            let protocols = (1..arguments.len())
                .map(|index| string(NAME, arguments, index).map(str::to_owned))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(table.open_socket(url, protocols))
        },
    )?;
    let table = Rc::clone(connections);
    engine.register_host_module_function(
        NETWORK_HOST_SPECIFIER,
        "openEventStream",
        2,
        move |arguments| {
            const NAME: &str = "bobcat-internal:network.openEventStream";
            let url = string(NAME, arguments, 0)?;
            let Some(&HostArgument::Boolean(with_credentials)) = arguments.get(1) else {
                return Err(format!("{NAME} expects a boolean for argument 1"));
            };
            Ok(table.open_event_stream(url, with_credentials))
        },
    )?;
    let table = Rc::clone(connections);
    engine.register_host_module_function(
        NETWORK_HOST_SPECIFIER,
        "connectionUrl",
        1,
        move |arguments| {
            const NAME: &str = "bobcat-internal:network.connectionUrl";
            let connection = connection(NAME, arguments)?;
            table
                .url(connection)
                .map(HostValue::String)
                .ok_or_else(|| format!("{NAME} was given an id that names no connection"))
        },
    )?;
    let table = Rc::clone(connections);
    engine.register_host_module_function(
        NETWORK_HOST_SPECIFIER,
        "sendSocket",
        2,
        move |arguments| {
            const NAME: &str = "bobcat-internal:network.sendSocket";
            let connection = connection(NAME, arguments)?;
            Ok(table.send(connection, socket_message(NAME, arguments)?))
        },
    )?;
    let table = Rc::clone(connections);
    engine.register_host_module_function(
        NETWORK_HOST_SPECIFIER,
        "closeSocket",
        3,
        move |arguments| {
            const NAME: &str = "bobcat-internal:network.closeSocket";
            let connection = connection(NAME, arguments)?;
            let code = close_code(NAME, arguments)?;
            let reason = string(NAME, arguments, 2)?;
            Ok(table.close(connection, code, reason))
        },
    )?;
    let table = Rc::clone(connections);
    engine.register_host_module_function(
        NETWORK_HOST_SPECIFIER,
        "releaseConnection",
        1,
        move |arguments| {
            table.release(connection(
                "bobcat-internal:network.releaseConnection",
                arguments,
            )?);
            Ok(HostValue::Undefined)
        },
    )
}

fn socket_message(name: &str, arguments: &[HostArgument<'_>]) -> Result<SocketMessage, String> {
    match arguments.get(1) {
        Some(&HostArgument::String(text)) => Ok(SocketMessage::Text(text.to_owned())),
        Some(&HostArgument::Bytes(bytes)) => {
            Ok(SocketMessage::Binary(Bytes::copy_from_slice(bytes)))
        }
        _ => Err(format!(
            "{name} expects a string or a fixed-length ArrayBuffer for argument 1"
        )),
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the guard leaves a whole number in the range of u16"
)]
fn close_code(name: &str, arguments: &[HostArgument<'_>]) -> Result<Option<u16>, String> {
    match arguments.get(1) {
        None | Some(HostArgument::Undefined) => Ok(None),
        Some(&HostArgument::Number(code))
            if code.fract() == 0.0 && (0.0..=f64::from(u16::MAX)).contains(&code) =>
        {
            Ok(Some(code as u16))
        }
        _ => Err(format!(
            "{name} expects an unsigned short or undefined for argument 1"
        )),
    }
}

fn string<'a>(name: &str, arguments: &[HostArgument<'a>], index: usize) -> Result<&'a str, String> {
    match arguments.get(index) {
        Some(&HostArgument::String(value)) => Ok(value),
        _ => Err(format!("{name} expects a string for argument {index}")),
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the guard leaves a whole number in the range of u32"
)]
fn connection(name: &str, arguments: &[HostArgument<'_>]) -> Result<u32, String> {
    match arguments.first() {
        Some(&HostArgument::Number(value))
            if value.fract() == 0.0 && (1.0..=f64::from(u32::MAX)).contains(&value) =>
        {
            Ok(value as u32)
        }
        _ => Err(format!("{name} expects a connection id for argument 0")),
    }
}

pub(crate) fn deliver(
    engine: &ScriptEngine,
    js_runtime: &mut ScriptRuntime,
    event: &ConnectionEvent,
) -> Result<(), ScriptError> {
    let id = HostArgument::Number(f64::from(event.connection));
    #[expect(
        clippy::cast_precision_loss,
        reason = "a message's length is far below 2^53"
    )]
    let (export, arguments): (Export, Vec<HostArgument<'_>>) = match &event.kind {
        ConnectionEventKind::SocketOpened {
            protocol,
            extensions,
            origin,
        } => (
            Export::SocketEvent,
            vec![
                id,
                HostArgument::String("open"),
                HostArgument::String(protocol),
                HostArgument::String(extensions),
                HostArgument::String(origin),
            ],
        ),
        ConnectionEventKind::SocketMessage(message) => (
            Export::SocketEvent,
            vec![
                id,
                HostArgument::String("message"),
                match message {
                    SocketMessage::Text(text) => HostArgument::String(text),
                    SocketMessage::Binary(bytes) => HostArgument::Bytes(bytes),
                },
            ],
        ),
        ConnectionEventKind::SocketSent(bytes) => (
            Export::SocketEvent,
            vec![
                id,
                HostArgument::String("sent"),
                HostArgument::Number(*bytes as f64),
            ],
        ),
        ConnectionEventKind::SocketClosed(close) => (
            Export::SocketEvent,
            vec![
                id,
                HostArgument::String("close"),
                HostArgument::Number(f64::from(close.code)),
                HostArgument::String(&close.reason),
                HostArgument::Boolean(close.was_clean),
            ],
        ),
        ConnectionEventKind::StreamOpened { origin } => (
            Export::EventSourceEvent,
            vec![
                id,
                HostArgument::String("open"),
                HostArgument::String(origin),
            ],
        ),
        ConnectionEventKind::StreamEvent(stream_event) => (
            Export::EventSourceEvent,
            vec![
                id,
                HostArgument::String("message"),
                HostArgument::String(&stream_event.kind),
                HostArgument::String(&stream_event.data),
                HostArgument::String(&stream_event.last_event_id),
            ],
        ),
        ConnectionEventKind::StreamReconnecting => (
            Export::EventSourceEvent,
            vec![id, HostArgument::String("reconnecting")],
        ),
        ConnectionEventKind::StreamFailed => (
            Export::EventSourceEvent,
            vec![id, HostArgument::String("failed")],
        ),
    };
    engine
        .call_module_export(js_runtime, export, &arguments)
        .map(|_| ())
}

#[cfg(test)]
mod tests;
