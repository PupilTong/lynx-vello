//! The connection table and the two event types, without a realm: what each
//! sends to the fetcher and to the worker's message queue.

use std::rc::Rc;
use std::sync::Arc;

use tokio::sync::mpsc;
use url::Url;
use vant::socket::{SocketClose, SocketSink};

use super::*;
use crate::background::{WorkerKey, WorkerMessage};
use crate::link::{HostOutbox, ViewNotice};

struct Table {
    connections: Rc<Connections>,
    notices: mpsc::UnboundedReceiver<ViewNotice>,
    inbox: mpsc::UnboundedReceiver<WorkerMessage>,
    _messages: mpsc::UnboundedSender<WorkerMessage>,
}

fn table() -> Table {
    let (notices, notice_receiver) = mpsc::unbounded_channel();
    let (messages, inbox) = mpsc::unbounded_channel();
    let host = HostOutbox::new(
        notices,
        Arc::new(crate::NoWakeup),
        tokio_util::sync::CancellationToken::new(),
        None,
        Arc::new(Url::parse("https://cards.test/app/index.html").unwrap()),
        PipelineRegistry::detached(),
    );
    Table {
        connections: Connections::new(WorkerKey::new(7), host, messages.downgrade()),
        notices: notice_receiver,
        inbox,
        _messages: messages,
    }
}

fn requests(table: &mut Table) -> Vec<ConnectionRequest> {
    std::iter::from_fn(|| table.notices.try_recv().ok())
        .map(|notice| match notice {
            ViewNotice::Connection(request) => *request,
            _ => panic!("the table sends connection requests only"),
        })
        .collect()
}

fn events(table: &mut Table) -> Vec<(u32, ConnectionEventKind)> {
    std::iter::from_fn(|| table.inbox.try_recv().ok())
        .map(|message| match message {
            WorkerMessage::Connection(event) => (event.connection, event.kind),
            _ => panic!("the events send connection events only"),
        })
        .collect()
}

#[test]
fn a_socket_url_is_resolved_against_the_base_and_a_bad_one_is_a_syntax_error() {
    let mut table = table();
    let opened = table
        .connections
        .open_socket("socket", vec!["chat".to_owned()]);
    assert!(matches!(opened, HostValue::Number(id) if id.total_cmp(&1.0).is_eq()));
    assert_eq!(
        table.connections.url(1).as_deref(),
        Some("wss://cards.test/app/socket")
    );
    for (url, protocols) in [
        ("ftp://a.test/", vec![]),
        ("ws://a.test/#x", vec![]),
        ("ws://a.test/", vec!["a b".to_owned()]),
        ("ws://a.test/", vec!["a".to_owned(), "a".to_owned()]),
    ] {
        assert!(
            matches!(table.connections.open_socket(url, protocols), HostValue::String(name) if name == "SyntaxError"),
            "{url}"
        );
    }
    let [ConnectionRequest::OpenSocket { id, request, .. }] =
        <[_; 1]>::try_from(requests(&mut table)).unwrap()
    else {
        panic!("one open request");
    };
    assert_eq!(id, table.connections.id(1));
    assert_eq!(request.protocols(), ["chat"]);
    assert!(
        matches!(table.connections.open_event_stream("http://[::1", false), HostValue::String(name) if name == "SyntaxError")
    );
}

#[test]
fn a_dropped_socket_sink_reports_an_abnormal_close_and_a_closed_one_reports_its_own() {
    let mut table = table();
    table.connections.open_socket("ws://a.test/", Vec::new());
    table.connections.open_socket("ws://a.test/", Vec::new());
    let mut opened = requests(&mut table)
        .into_iter()
        .map(|request| match request {
            ConnectionRequest::OpenSocket { events, .. } => events,
            _ => panic!("two open requests"),
        });
    let (first, second) = (opened.next().unwrap(), opened.next().unwrap());
    first.opened("chat", "permessage-deflate");
    drop(first);
    second.closed(SocketClose {
        code: 1000,
        reason: "done".to_owned(),
        was_clean: true,
    });
    let events = events(&mut table);
    assert!(matches!(
        &events[..],
        [
            (1, ConnectionEventKind::SocketOpened { protocol, extensions, origin }),
            (1, ConnectionEventKind::SocketClosed(abnormal)),
            (2, ConnectionEventKind::SocketClosed(clean)),
        ] if protocol == "chat" && extensions == "permessage-deflate" && origin == "ws://a.test"
            && *abnormal == SocketClose::abnormal() && clean.was_clean && clean.reason == "done"
    ));
}

#[test]
fn a_dropped_stream_sink_fails_and_the_origin_is_the_final_urls() {
    let mut table = table();
    table.connections.open_event_stream("/events", true);
    let [
        ConnectionRequest::OpenEventStream {
            request,
            events: stream,
            ..
        },
    ] = <[_; 1]>::try_from(requests(&mut table)).unwrap()
    else {
        panic!("one open request");
    };
    assert_eq!(request.url.as_str(), "https://cards.test/events");
    assert!(request.with_credentials);
    stream.opened(&Url::parse("https://other.test:8443/moved").unwrap());
    stream.reconnecting();
    drop(stream);
    let events = events(&mut table);
    assert!(matches!(
        &events[..],
        [
            (1, ConnectionEventKind::StreamOpened { origin }),
            (1, ConnectionEventKind::StreamReconnecting),
            (1, ConnectionEventKind::StreamFailed),
        ] if origin == "https://other.test:8443"
    ));
}

#[test]
fn each_id_is_released_once_and_nothing_is_sent_after_close() {
    let mut table = table();
    table.connections.open_socket("ws://a.test/", Vec::new());
    table.connections.open_event_stream("/events", false);
    table.connections.open_socket("ws://a.test/", Vec::new());
    drop(requests(&mut table));

    assert!(matches!(
        table.connections.close(1, Some(1001), ""),
        HostValue::String(name) if name == "InvalidAccessError"
    ));
    assert!(matches!(
        table.connections.close(1, None, &"x".repeat(124)),
        HostValue::String(name) if name == "SyntaxError"
    ));
    assert!(matches!(
        table.connections.close(1, Some(1000), ""),
        HostValue::Undefined
    ));
    assert!(matches!(
        table.connections.close(1, None, ""),
        HostValue::Undefined
    ));
    assert!(matches!(
        table.connections.send(1, SocketMessage::Text("é".to_owned())),
        HostValue::Number(length) if length.total_cmp(&2.0).is_eq()
    ));
    let sent = requests(&mut table);
    assert!(
        matches!(
            &sent[..],
            [ConnectionRequest::CloseSocket {
                code: Some(1000),
                ..
            }]
        ),
        "{sent:?}"
    );

    let closed = ConnectionEvent {
        connection: 1,
        kind: ConnectionEventKind::SocketClosed(SocketClose::abnormal()),
        enqueued: None,
    };
    assert!(table.connections.accept(&closed));
    assert!(
        !table.connections.accept(&closed),
        "a released id takes no event"
    );
    table.connections.release(2);
    table.connections.release(2);
    assert_eq!(table.connections.live(), 1);
    let released: Vec<_> = requests(&mut table)
        .into_iter()
        .map(|request| match request {
            ConnectionRequest::Release { id } => id,
            _ => panic!("only releases"),
        })
        .collect();
    assert_eq!(released, [table.connections.id(1), table.connections.id(2)]);

    let Table {
        connections,
        mut notices,
        ..
    } = table;
    let id = connections.id(3);
    drop(connections);
    let Some(ViewNotice::Connection(request)) = notices.try_recv().ok() else {
        panic!("the table's drop released the last connection");
    };
    assert!(matches!(*request, ConnectionRequest::Release { id: released } if released == id));
    assert!(notices.try_recv().is_err());
}
