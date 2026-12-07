//! [`NativeSockets`]: the WebSocket client of macOS and Linux, a
//! `vant::Sockets` over tokio's TCP stream, `rustls` for `wss:` and
//! `tokio-tungstenite` for the handshake and the framing.
//!
//! [`Sockets::open`] spawns one task per connection on the executor's
//! runtime, so it must be called inside that runtime's context; outside any
//! runtime it reports an abnormal close at once.
//!
//! The handshake sends no `Origin` or cookie header, and a response other
//! than 101 fails the connection, so a redirect is never followed.
//! tungstenite also fails it when the server's protocol selection does not
//! match the request (RFC 6455 §4.1, as Chromium and Firefox do).
//!
//! TLS uses `rustls` with the `aws-lc-rs` provider named explicitly, never the
//! process default, and checks the server's certificate with the OS trust
//! store (`rustls-platform-verifier`).
//!
//! The closing handshake is bounded by Chromium's two timeouts
//! (`kClosingHandshakeTimeoutSeconds` and
//! `kUnderlyingConnectionCloseTimeoutSeconds`), [`CLOSING_TIMEOUT`] and
//! [`CONNECTION_CLOSE_TIMEOUT`].

use std::future::poll_fn;
use std::pin::pin;
use std::sync::{Arc, OnceLock};
use std::task::Poll;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use http::HeaderValue;
use http::header::{SEC_WEBSOCKET_PROTOCOL, USER_AGENT};
use rustls::ClientConfig;
use rustls::pki_types::ServerName;
use rustls_platform_verifier::BuilderVerifierExt;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use url::Host;
use vant::socket::{Socket, SocketClose, SocketMessage, SocketRequest, SocketSink, Sockets};

pub const CLOSING_TIMEOUT: Duration = Duration::from_secs(60);

pub const CONNECTION_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, Default)]
pub struct NativeSockets;

#[derive(Debug)]
pub struct NativeSocket {
    commands: mpsc::UnboundedSender<Command>,
}

#[derive(Debug)]
enum Command {
    Send(SocketMessage),
    Close(Option<u16>, String),
}

impl Socket for NativeSocket {
    fn send(&self, message: SocketMessage) {
        let _ = self.commands.send(Command::Send(message));
    }

    fn close(&self, code: Option<u16>, reason: &str) {
        let _ = self.commands.send(Command::Close(code, reason.to_owned()));
    }
}

impl Sockets for NativeSockets {
    type Socket = NativeSocket;

    fn open<S: SocketSink>(&self, request: SocketRequest, sink: S) -> NativeSocket {
        let (commands, receiver) = mpsc::unbounded_channel();
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn(run(request, sink, receiver))),
            Err(_) => sink.closed(SocketClose::abnormal()),
        }
        NativeSocket { commands }
    }
}

trait Io: AsyncRead + AsyncWrite + Send + Unpin {}

impl<T: AsyncRead + AsyncWrite + Send + Unpin> Io for T {}

type Connection = Box<WebSocketStream<Box<dyn Io>>>;

enum Opening {
    Connected(Result<(Connection, String), String>),
    TimedOut,
    Closed,
    Dropped,
}

enum Step {
    Command(Option<Command>),
    Read(Option<Result<Message, tokio_tungstenite::tungstenite::Error>>),
    Expired,
}

async fn run<S: SocketSink>(
    request: SocketRequest,
    sink: S,
    mut commands: mpsc::UnboundedReceiver<Command>,
) {
    let mut connecting = pin!(tokio::time::timeout(request.timeout(), connect(&request)));
    let opening = poll_fn(|cx| {
        loop {
            match commands.poll_recv(cx) {
                Poll::Ready(Some(Command::Send(_))) => {}
                Poll::Ready(Some(Command::Close(..))) => return Poll::Ready(Opening::Closed),
                Poll::Ready(None) => return Poll::Ready(Opening::Dropped),
                Poll::Pending => break,
            }
        }
        connecting
            .as_mut()
            .poll(cx)
            .map(|connected| connected.map_or(Opening::TimedOut, Opening::Connected))
    })
    .await;
    match opening {
        Opening::Connected(Ok((connection, protocol))) => {
            sink.opened(&protocol, "");
            converse(connection, sink, commands).await;
        }
        Opening::Dropped => {}
        Opening::Connected(Err(_)) | Opening::TimedOut | Opening::Closed => {
            sink.closed(SocketClose::abnormal());
        }
    }
}

async fn converse<S: SocketSink>(
    mut connection: Connection,
    sink: S,
    mut commands: mpsc::UnboundedReceiver<Command>,
) {
    let mut deadline: Option<tokio::time::Instant> = None;
    let mut received: Option<SocketClose> = None;
    loop {
        let current = deadline;
        let mut expiry = pin!(async move {
            match current {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending().await,
            }
        });
        let step = poll_fn(|cx| {
            if let Poll::Ready(command) = commands.poll_recv(cx) {
                return Poll::Ready(Step::Command(command));
            }
            if let Poll::Ready(message) = connection.poll_next_unpin(cx) {
                return Poll::Ready(Step::Read(message));
            }
            expiry.as_mut().poll(cx).map(|()| Step::Expired)
        })
        .await;
        match step {
            Step::Command(None) => return,
            Step::Command(Some(_)) if deadline.is_some() => {}
            Step::Command(Some(Command::Send(message))) => {
                let length = message.len();
                let frame = match message {
                    SocketMessage::Text(text) => Message::Text(text.into()),
                    SocketMessage::Binary(bytes) => Message::Binary(bytes),
                };
                if connection.send(frame).await.is_err() {
                    break;
                }
                sink.sent(length);
            }
            Step::Command(Some(Command::Close(code, reason))) => {
                deadline = Some(tokio::time::Instant::now() + CLOSING_TIMEOUT);
                let frame = code.map(|code| CloseFrame {
                    code: CloseCode::from(code),
                    reason: reason.into(),
                });
                if connection.send(Message::Close(frame)).await.is_err() {
                    break;
                }
            }
            Step::Read(Some(Ok(Message::Text(text)))) => {
                sink.message(SocketMessage::Text(text.as_str().to_owned()));
            }
            Step::Read(Some(Ok(Message::Binary(bytes)))) => {
                sink.message(SocketMessage::Binary(bytes));
            }
            Step::Read(Some(Ok(Message::Close(frame)))) => {
                received = Some(SocketClose {
                    code: frame
                        .as_ref()
                        .map_or(SocketClose::NO_STATUS_CODE, |frame| frame.code.into()),
                    reason: frame
                        .map(|frame| frame.reason.as_str().to_owned())
                        .unwrap_or_default(),
                    was_clean: true,
                });
                deadline = Some(tokio::time::Instant::now() + CONNECTION_CLOSE_TIMEOUT);
            }
            Step::Read(Some(Ok(_))) => {}
            Step::Read(Some(Err(_)) | None) | Step::Expired => break,
        }
    }
    drop(connection);
    sink.closed(received.unwrap_or_else(SocketClose::abnormal));
}

async fn connect(request: &SocketRequest) -> Result<(Connection, String), String> {
    let url = request.url();
    let secure = url.scheme() == "wss";
    let port = url
        .port_or_known_default()
        .unwrap_or(if secure { 443 } else { 80 });
    let host = url.host().ok_or("the URL has no host")?;
    let tcp = match &host {
        Host::Domain(domain) => TcpStream::connect((*domain, port)).await,
        Host::Ipv4(address) => TcpStream::connect((*address, port)).await,
        Host::Ipv6(address) => TcpStream::connect((*address, port)).await,
    }
    .map_err(|error| error.to_string())?;
    let _ = tcp.set_nodelay(true);
    let io: Box<dyn Io> = if secure {
        let name = match host {
            Host::Domain(domain) => {
                ServerName::try_from(domain.to_owned()).map_err(|error| error.to_string())?
            }
            Host::Ipv4(address) => ServerName::IpAddress(std::net::IpAddr::V4(address).into()),
            Host::Ipv6(address) => ServerName::IpAddress(std::net::IpAddr::V6(address).into()),
        };
        let connector = tokio_rustls::TlsConnector::from(tls_config()?);
        Box::new(
            connector
                .connect(name, tcp)
                .await
                .map_err(|error| error.to_string())?,
        )
    } else {
        Box::new(tcp)
    };
    let mut handshake = url
        .as_str()
        .into_client_request()
        .map_err(|error| error.to_string())?;
    if !request.protocols().is_empty() {
        let protocols = HeaderValue::from_str(&request.protocols().join(", "))
            .map_err(|error| error.to_string())?;
        handshake
            .headers_mut()
            .insert(SEC_WEBSOCKET_PROTOCOL, protocols);
    }
    if !request.user_agent().is_empty() {
        let user_agent =
            HeaderValue::from_str(request.user_agent()).map_err(|error| error.to_string())?;
        handshake.headers_mut().insert(USER_AGENT, user_agent);
    }
    let (connection, response) = tokio_tungstenite::client_async_with_config(handshake, io, None)
        .await
        .map_err(|error| error.to_string())?;
    let connection = Box::new(connection);
    let protocol = response
        .headers()
        .get(SEC_WEBSOCKET_PROTOCOL)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    Ok((connection, protocol))
}

fn tls_config() -> Result<Arc<ClientConfig>, String> {
    static CONFIG: OnceLock<Result<Arc<ClientConfig>, String>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
            let mut config = ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(|error| error.to_string())?
                .with_platform_verifier()
                .map_err(|error| error.to_string())?
                .with_no_client_auth();
            config.alpn_protocols = vec![b"http/1.1".to_vec()];
            Ok(Arc::new(config))
        })
        .clone()
}

#[cfg(test)]
mod tests;
