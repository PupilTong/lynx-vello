use std::time::Duration;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio_tungstenite::tungstenite::handshake::server::{
    Callback, ErrorResponse, Request, Response,
};

use super::*;

#[derive(Debug, PartialEq, Eq)]
enum Seen {
    Opened(String, String),
    Message(SocketMessage),
    Sent(usize),
    Closed(SocketClose),
}

struct Recorder(UnboundedSender<Seen>);

impl SocketSink for Recorder {
    fn opened(&self, protocol: &str, extensions: &str) {
        let _ = self
            .0
            .send(Seen::Opened(protocol.to_owned(), extensions.to_owned()));
    }

    fn message(&self, message: SocketMessage) {
        let _ = self.0.send(Seen::Message(message));
    }

    fn sent(&self, bytes: usize) {
        let _ = self.0.send(Seen::Sent(bytes));
    }

    fn closed(self, close: SocketClose) {
        let _ = self.0.send(Seen::Closed(close));
    }
}

fn open(url: &str, protocols: &[&str]) -> (NativeSocket, UnboundedReceiver<Seen>) {
    let request = SocketRequest::new(
        url,
        None,
        protocols
            .iter()
            .map(|protocol| (*protocol).to_owned())
            .collect(),
    )
    .unwrap();
    open_request(request)
}

fn open_request(request: SocketRequest) -> (NativeSocket, UnboundedReceiver<Seen>) {
    let (sender, receiver) = unbounded_channel();
    (NativeSockets.open(request, Recorder(sender)), receiver)
}

async fn next(seen: &mut UnboundedReceiver<Seen>) -> Seen {
    tokio::time::timeout(Duration::from_secs(10), seen.recv())
        .await
        .expect("the socket reports in time")
        .expect("the socket reports before its sink is gone")
}

async fn listener() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/socket", listener.local_addr().unwrap());
    (listener, url)
}

async fn accept(listener: &TcpListener) -> WebSocketStream<TcpStream> {
    let (stream, _) = listener.accept().await.unwrap();
    tokio_tungstenite::accept_async(stream).await.unwrap()
}

struct Select {
    protocol: &'static str,
    requested: Option<UnboundedSender<(Option<String>, bool)>>,
}

impl Callback for Select {
    fn on_request(
        self,
        request: &Request,
        mut response: Response,
    ) -> Result<Response, ErrorResponse> {
        if let Some(requested) = self.requested {
            let header = request
                .headers()
                .get(SEC_WEBSOCKET_PROTOCOL)
                .map(|value| value.to_str().unwrap().to_owned());
            let _ = requested.send((header, request.headers().contains_key("origin")));
        }
        response.headers_mut().insert(
            SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static(self.protocol),
        );
        Ok(response)
    }
}

fn closed(code: u16, reason: &str, was_clean: bool) -> Seen {
    Seen::Closed(SocketClose {
        code,
        reason: reason.to_owned(),
        was_clean,
    })
}

#[tokio::test]
async fn text_and_binary_messages_echo_and_report_their_sent_bytes() {
    let (listener, url) = listener().await;
    let server = tokio::spawn(async move {
        let mut server = accept(&listener).await;
        while let Some(Ok(message)) = server.next().await {
            if message.is_text() || message.is_binary() {
                server.send(message).await.unwrap();
            }
        }
    });
    let (socket, mut seen) = open(&url, &[]);
    assert_eq!(
        next(&mut seen).await,
        Seen::Opened(String::new(), String::new())
    );
    socket.send(SocketMessage::Text("h\u{e9}llo".to_owned()));
    socket.send(SocketMessage::Binary(Bytes::from_static(&[1, 2, 3])));
    let mut reports = Vec::new();
    for _ in 0..4 {
        reports.push(next(&mut seen).await);
    }
    let sent: Vec<&Seen> = reports
        .iter()
        .filter(|seen| matches!(seen, Seen::Sent(_)))
        .collect();
    assert_eq!(sent, [&Seen::Sent(6), &Seen::Sent(3)]);
    let messages: Vec<&Seen> = reports
        .iter()
        .filter(|seen| matches!(seen, Seen::Message(_)))
        .collect();
    assert_eq!(
        messages,
        [
            &Seen::Message(SocketMessage::Text("h\u{e9}llo".to_owned())),
            &Seen::Message(SocketMessage::Binary(Bytes::from_static(&[1, 2, 3]))),
        ]
    );
    socket.close(Some(1000), "done");
    assert_eq!(next(&mut seen).await, closed(1000, "done", true));
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn a_close_without_a_code_sends_an_empty_close_frame() {
    let (listener, url) = listener().await;
    let server = tokio::spawn(async move {
        let mut server = accept(&listener).await;
        let mut frames = Vec::new();
        while let Some(Ok(message)) = server.next().await {
            if let Message::Close(frame) = message {
                frames.push(frame);
            }
        }
        frames
    });
    let (socket, mut seen) = open(&url, &[]);
    assert!(matches!(next(&mut seen).await, Seen::Opened(..)));
    socket.close(None, "");
    assert_eq!(
        next(&mut seen).await,
        closed(SocketClose::NO_STATUS_CODE, "", true)
    );
    let frames = tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(frames, [None]);
}

#[tokio::test]
async fn the_selected_subprotocol_is_reported() {
    let (listener, url) = listener().await;
    let (requested, mut asked) = unbounded_channel();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut server = tokio_tungstenite::accept_hdr_async(
            stream,
            Select {
                protocol: "json",
                requested: Some(requested),
            },
        )
        .await
        .unwrap();
        while server.next().await.is_some() {}
    });
    let (_socket, mut seen) = open(&url, &["chat", "json"]);
    assert_eq!(
        next(&mut seen).await,
        Seen::Opened("json".to_owned(), String::new())
    );
    assert_eq!(
        asked.recv().await.unwrap(),
        (Some("chat, json".to_owned()), false)
    );
}

#[tokio::test]
async fn a_protocol_that_was_not_requested_fails_the_connection() {
    let (listener, url) = listener().await;
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let _ = tokio_tungstenite::accept_hdr_async(
            stream,
            Select {
                protocol: "other",
                requested: None,
            },
        )
        .await;
    });
    let (_socket, mut seen) = open(&url, &["chat"]);
    assert_eq!(next(&mut seen).await, closed(1006, "", false));
}

#[tokio::test]
async fn a_server_close_reports_its_code_and_reason_as_clean() {
    let (listener, url) = listener().await;
    tokio::spawn(async move {
        let mut server = accept(&listener).await;
        server
            .close(Some(CloseFrame {
                code: CloseCode::from(4001),
                reason: "bye".into(),
            }))
            .await
            .unwrap();
        while server.next().await.is_some() {}
    });
    let (_socket, mut seen) = open(&url, &[]);
    assert!(matches!(next(&mut seen).await, Seen::Opened(..)));
    assert_eq!(next(&mut seen).await, closed(4001, "bye", true));
}

#[tokio::test]
async fn a_dropped_tcp_connection_is_an_abnormal_close() {
    let (listener, url) = listener().await;
    tokio::spawn(async move {
        let server = accept(&listener).await;
        drop(server);
    });
    let (_socket, mut seen) = open(&url, &[]);
    assert!(matches!(next(&mut seen).await, Seen::Opened(..)));
    assert_eq!(next(&mut seen).await, closed(1006, "", false));
}

#[tokio::test]
async fn a_refused_connection_is_an_abnormal_close() {
    let (listener, url) = listener().await;
    drop(listener);
    let (_socket, mut seen) = open(&url, &[]);
    assert_eq!(next(&mut seen).await, closed(1006, "", false));
}

#[tokio::test]
async fn a_response_other_than_101_fails_the_connection() {
    let (listener, url) = listener().await;
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = [0_u8; 1024];
        let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut request).await;
        let _ = tokio::io::AsyncWriteExt::write_all(
            &mut stream,
            b"HTTP/1.1 302 Found\r\nLocation: /elsewhere\r\nContent-Length: 0\r\n\r\n",
        )
        .await;
    });
    let (_socket, mut seen) = open(&url, &[]);
    assert_eq!(next(&mut seen).await, closed(1006, "", false));
}

#[tokio::test]
async fn close_before_the_connection_opened_fails_it() {
    let (listener, url) = listener().await;
    let (socket, mut seen) = open(&url, &[]);
    socket.close(Some(1000), "");
    assert_eq!(next(&mut seen).await, closed(1006, "", false));
    drop(listener);
}

#[tokio::test]
async fn dropping_the_handle_ends_the_servers_stream() {
    let (listener, url) = listener().await;
    let server = tokio::spawn(async move {
        let mut server = accept(&listener).await;
        while let Some(Ok(_)) = server.next().await {}
    });
    let (socket, mut seen) = open(&url, &[]);
    assert!(matches!(next(&mut seen).await, Seen::Opened(..)));
    drop(socket);
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("the server sees the connection end")
        .unwrap();
}

#[tokio::test]
async fn wss_to_a_server_that_does_not_speak_tls_is_an_abnormal_close() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("wss://{}/socket", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = tokio::io::AsyncWriteExt::write_all(
            &mut stream,
            b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n",
        )
        .await;
    });
    let (_socket, mut seen) = open(&url, &[]);
    assert_eq!(next(&mut seen).await, closed(1006, "", false));
}

#[test]
fn the_tls_configuration_is_built_once_with_the_named_provider() {
    let first = tls_config().expect("the platform verifier is available");
    let second = tls_config().unwrap();
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(first.alpn_protocols, [b"http/1.1".to_vec()]);
}

#[test]
fn open_outside_a_runtime_reports_an_abnormal_close() {
    let (_socket, mut seen) = open("ws://127.0.0.1:9/", &[]);
    assert_eq!(seen.try_recv().unwrap(), closed(1006, "", false));
}

#[tokio::test]
async fn a_completed_closing_handshake_waits_two_seconds_for_the_connection_to_close() {
    let (listener, url) = listener().await;
    tokio::spawn(async move {
        let mut server = accept(&listener).await;
        while let Some(Ok(_)) = server.next().await {}
        tokio::time::sleep(Duration::from_secs(30)).await;
        drop(server);
    });
    let (socket, mut seen) = open(&url, &[]);
    assert!(matches!(next(&mut seen).await, Seen::Opened(..)));
    let started = tokio::time::Instant::now();
    socket.close(Some(1000), "done");
    assert_eq!(next(&mut seen).await, closed(1000, "done", true));
    let waited = started.elapsed();
    assert!(waited >= Duration::from_millis(1900), "{waited:?}");
    assert!(waited < Duration::from_secs(5), "{waited:?}");
}

#[tokio::test]
async fn the_configured_user_agent_reaches_the_server() {
    let (listener, url) = listener().await;
    let (agents, mut seen_agents) = unbounded_channel();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut server = tokio_tungstenite::accept_hdr_async(stream, Agent(agents))
            .await
            .unwrap();
        while server.next().await.is_some() {}
    });
    let request = SocketRequest::new(&url, None, Vec::new())
        .unwrap()
        .with_transport("bobcat-test/1".to_owned(), Duration::from_secs(5));
    let (_socket, mut seen) = open_request(request);
    assert!(matches!(next(&mut seen).await, Seen::Opened(..)));
    assert_eq!(
        seen_agents.recv().await.unwrap(),
        Some("bobcat-test/1".to_owned())
    );
}

#[tokio::test]
async fn an_empty_user_agent_sends_none() {
    let (listener, url) = listener().await;
    let (agents, mut seen_agents) = unbounded_channel();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut server = tokio_tungstenite::accept_hdr_async(stream, Agent(agents))
            .await
            .unwrap();
        while server.next().await.is_some() {}
    });
    let (_socket, mut seen) = open(&url, &[]);
    assert!(matches!(next(&mut seen).await, Seen::Opened(..)));
    assert_eq!(seen_agents.recv().await.unwrap(), None);
}

struct Agent(UnboundedSender<Option<String>>);

impl Callback for Agent {
    fn on_request(self, request: &Request, response: Response) -> Result<Response, ErrorResponse> {
        let _ = self.0.send(
            request
                .headers()
                .get(USER_AGENT)
                .map(|value| value.to_str().unwrap().to_owned()),
        );
        Ok(response)
    }
}
