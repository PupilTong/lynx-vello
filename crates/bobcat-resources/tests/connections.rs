//! A card's background script opens a `WebSocket` and an `EventSource`
//! against servers on `127.0.0.1`, through `ViewResources::connection`,
//! `NativeSockets` and `NativeFetch::open_stream`; dropping the view ends
//! its socket.

#![cfg(not(target_arch = "wasm32"))]

mod support;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use bobcat_core::{EngineEvent, LynxGroup, LynxView, Painter, ScriptSource, ViewSources};
use bobcat_resources::{Resources, ViewResources};
use bobcat_source::mts_entry_source;
use futures_util::{SinkExt, StreamExt};
use support::{DEVICE, SCREEN, setup, view};
use tokio_tungstenite::tungstenite::handshake::server::{
    Callback, ErrorResponse, Request, Response,
};
use tokio_tungstenite::tungstenite::http::HeaderValue;

const MAIN: &str = r"
globalThis.renderPage = () => {
    __AppendElement(__CreatePage('page', 0), __CreateView(0));
};
";

const SOCKET: &str = r"
import { console } from 'bobcat:bts-runtime';
const seen = [];
const socket = new WebSocket('SERVER_URL', ['a', 'b']);
socket.onopen = () => {
    seen.push('open ' + socket.protocol + ' ' + socket.readyState);
    socket.send('hello');
};
socket.onmessage = event => {
    if (typeof event.data === 'string') {
        seen.push('text ' + event.data);
        socket.send(new Uint8Array([1, 2, 250]).buffer);
        return;
    }
    seen.push('binary ' + (event.data instanceof ArrayBuffer) + ' '
        + Array.from(new Uint8Array(event.data)).join(','));
    seen.push('buffered ' + socket.bufferedAmount);
    socket.close(1000, 'done');
    seen.push('closing ' + socket.readyState);
};
socket.onerror = () => seen.push('error');
socket.onclose = event => {
    seen.push(['close', event.code, event.reason, event.wasClean, socket.readyState].join(' '));
    console.log(seen.join(' | '));
};
";

const STREAM: &str = r"
import { console } from 'bobcat:bts-runtime';
const seen = [];
const source = new EventSource('SERVER_URL');
source.onopen = () => seen.push('open ' + source.readyState);
source.onerror = () => seen.push('error ' + source.readyState);
source.addEventListener('tick', event => {
    seen.push(['tick', event.data, event.lastEventId].join(' '));
});
source.onmessage = event => {
    seen.push(['message', event.data, event.lastEventId].join(' '));
    if (event.data === 'three') {
        source.close();
        seen.push('closed ' + source.readyState);
        console.log(seen.join(' | '));
    }
};
";

const NO_CONTENT: &str = r"
import { console } from 'bobcat:bts-runtime';
const seen = [];
const source = new EventSource('SERVER_URL');
source.onopen = () => seen.push('open');
source.onerror = () => {
    seen.push('error ' + source.readyState);
    setTimeout(() => console.log(seen.join(' | ')), 200);
};
";

const HOLD: &str = r"
import { console } from 'bobcat:bts-runtime';
globalThis.socket = new WebSocket('SERVER_URL');
socket.onopen = () => console.log('open');
";

struct Card {
    _group: LynxGroup,
    _resources: Resources,
    _painter: Painter,
}

async fn card(background: &str, server: &str) -> (Card, LynxView<ViewResources>) {
    let (group, resources, _receiver) = setup().await;
    resources
        .register(
            "app:///main.js",
            mts_entry_source(MAIN),
            Some("text/javascript"),
        )
        .unwrap();
    resources
        .register(
            "app:///background.js",
            background.replace("SERVER_URL", server),
            Some("text/javascript"),
        )
        .unwrap();
    let (view, painter) = view(
        &group,
        &resources,
        ViewSources {
            background_entry: Some("app:///background.js".to_owned()),
            ..ViewSources::new("app:///", "app:///main.js", SCREEN, DEVICE, "en-US")
        },
    )
    .await;
    (
        Card {
            _group: group,
            _resources: resources,
            _painter: painter,
        },
        view,
    )
}

async fn bts_message(view: &mut LynxView<ViewResources>) -> String {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        for event in view.pump() {
            match event {
                EngineEvent::ConsoleMessage {
                    source: ScriptSource::Worker { .. },
                    message,
                    ..
                } => return message,
                EngineEvent::StartupFailed(error) => panic!("startup: {error}"),
                EngineEvent::WorkerThrew { error, .. }
                | EngineEvent::WorkerEnded { error, .. }
                | EngineEvent::ListenerFailed(error)
                | EngineEvent::ScriptRunError(error)
                | EngineEvent::Panicked(error) => panic!("script: {error}"),
                _ => {}
            }
        }
        assert!(Instant::now() < deadline, "the BTS printed its result");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

struct Select(tokio::sync::oneshot::Sender<Option<String>>);

impl Callback for Select {
    fn on_request(
        self,
        request: &Request,
        mut response: Response,
    ) -> Result<Response, ErrorResponse> {
        let _ = self.0.send(
            request
                .headers()
                .get("sec-websocket-protocol")
                .map(|value| value.to_str().unwrap().to_owned()),
        );
        response
            .headers_mut()
            .insert("sec-websocket-protocol", HeaderValue::from_static("b"));
        Ok(response)
    }
}

async fn socket_server() -> (tokio::net::TcpListener, String) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/", listener.local_addr().unwrap());
    (listener, url)
}

#[tokio::test]
async fn a_socket_negotiates_a_protocol_echoes_text_and_bytes_and_closes_cleanly() {
    let (listener, url) = socket_server().await;
    let (requested, requested_receiver) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_hdr_async(stream, Select(requested))
            .await
            .unwrap();
        while let Some(Ok(message)) = socket.next().await {
            if message.is_text() || message.is_binary() {
                socket.send(message).await.unwrap();
            }
        }
    });
    let (_card, mut view) = card(SOCKET, &url).await;
    assert_eq!(
        bts_message(&mut view).await,
        "open b 1 | text hello | binary true 1,2,250 | buffered 0 | closing 2 \
         | close 1000 done true 3"
    );
    assert_eq!(requested_receiver.await.unwrap().as_deref(), Some("a, b"));
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("the server's side of the socket ends")
        .unwrap();
}

#[tokio::test]
async fn dropping_the_view_ends_its_open_socket() {
    let (listener, url) = socket_server().await;
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        while let Some(Ok(_)) = socket.next().await {}
    });
    let (_card, mut view) = card(HOLD, &url).await;
    assert_eq!(bts_message(&mut view).await, "open");
    drop(view);
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("the server's side of the socket ends once the view is gone")
        .unwrap();
}

struct Seen {
    path: String,
    last_event_id: Option<String>,
}

fn stream_server() -> (String, mpsc::Receiver<Seen>, mpsc::Receiver<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (requests, seen) = mpsc::channel();
    let (closed, closed_receiver) = mpsc::channel();
    std::thread::spawn(move || {
        for (order, stream) in listener.incoming().enumerate() {
            let Ok(stream) = stream else { break };
            let requests = requests.clone();
            let closed = closed.clone();
            std::thread::spawn(move || answer(stream, order, &requests, &closed));
        }
    });
    (format!("http://{address}"), seen, closed_receiver)
}

fn answer(
    mut stream: TcpStream,
    order: usize,
    requests: &mpsc::Sender<Seen>,
    closed: &mpsc::Sender<()>,
) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut request_line = String::new();
    reader.read_line(&mut request_line).unwrap();
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .to_owned();
    let mut last_event_id = None;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let line = line.trim();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("last-event-id")
        {
            last_event_id = Some(value.trim().to_owned());
        }
    }
    let _ = requests.send(Seen {
        path: path.clone(),
        last_event_id,
    });
    if path == "/empty" {
        stream
            .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .unwrap();
        return;
    }
    stream
        .write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        )
        .unwrap();
    if order == 0 {
        stream
            .write_all(b"retry: 50\n\ndata: one\nid: 1\n\nevent: tick\ndata: two\nid: 2\n\n")
            .unwrap();
        stream.flush().unwrap();
        return;
    }
    stream.write_all(b"data: three\nid: 3\n\n").unwrap();
    stream.flush().unwrap();
    let mut sink = [0_u8; 64];
    while reader.read(&mut sink).is_ok_and(|read| read > 0) {}
    let _ = closed.send(());
}

#[tokio::test]
async fn an_event_source_reconnects_with_its_last_event_id_and_close_ends_the_connection() {
    let (base, seen, closed) = stream_server();
    let (_card, mut view) = card(STREAM, &format!("{base}/events")).await;
    assert_eq!(
        bts_message(&mut view).await,
        "open 1 | message one 1 | tick two 2 | error 0 | open 1 | message three 3 | closed 2"
    );
    let requests: Vec<Seen> = seen.try_iter().collect();
    assert_eq!(
        requests
            .iter()
            .map(|seen| (seen.path.as_str(), seen.last_event_id.as_deref()))
            .collect::<Vec<_>>(),
        [("/events", None), ("/events", Some("2"))]
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while closed.try_recv().is_err() {
        assert!(
            Instant::now() < deadline,
            "the server sees the connection end after close()"
        );
        let _ = view.pump();
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn a_no_content_answer_fails_the_event_source_without_a_second_request() {
    let (base, seen, _closed) = stream_server();
    let (_card, mut view) = card(NO_CONTENT, &format!("{base}/empty")).await;
    assert_eq!(bts_message(&mut view).await, "error 2");
    let deadline = Instant::now() + Duration::from_millis(300);
    while Instant::now() < deadline {
        let _ = view.pump();
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        seen.try_iter().map(|seen| seen.path).collect::<Vec<_>>(),
        ["/empty"]
    );
}
