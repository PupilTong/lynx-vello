//! The WebSocket capability: a platform's own WebSocket client, which opens
//! one connection for a `WebSocket` object of a card (the WHATWG `WebSockets`
//! Standard).
//!
//! [`SocketRequest::new`] runs the steps of the `WebSocket` constructor that
//! need no network: the URL is parsed against a base, `http` becomes `ws` and
//! `https` becomes `wss`, any other scheme and a non-null fragment are
//! refused, and every protocol must be an RFC 7230 token (the element grammar
//! of `Sec-WebSocket-Protocol`, RFC 6455 §4.1) that occurs once, compared
//! case-sensitively. The request also carries what the connection is made
//! with: a `User-Agent` (empty, the default, sends none) and the bound on
//! connecting, the TCP connect, TLS and the handshake together
//! ([`DEFAULT_CONNECT_TIMEOUT`], 30 s, unless
//! [`SocketRequest::with_transport`] sets it); a browser sets both itself
//! and ignores them. Each refusal is a `SyntaxError` in the standard; the
//! caller maps [`SocketRequestError`] to it. [`validate_close`] is the
//! argument check of `close(code, reason)`: a code is 1000 or in
//! 3000..=4999 ([`CloseError::InvalidCode`], an `InvalidAccessError`), and a
//! reason is at most 123 UTF-8 bytes ([`CloseError::ReasonTooLong`], a
//! `SyntaxError`).
//!
//! [`Sockets::open`] starts a connection and answers its [`Socket`] at once.
//! What the connection produces goes to the [`SocketSink`] the caller handed
//! it: `opened` with the negotiated protocol and extensions, each message,
//! `sent` with the byte count of an earlier [`Socket::send`] once it reached
//! the network (the caller lowers `bufferedAmount` by it), and `closed`, the
//! one terminal call, after which the sink is gone. [`Socket::close`] starts
//! the closing handshake; dropping a [`Socket`] ends the connection without
//! one. A platform with no WebSocket client names [`NoSockets`], whose every
//! open reports an abnormal close (1006) at once.

use std::time::Duration;

use bytes::Bytes;
use url::Url;

use crate::platform::{MaybeSend, Threaded};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SocketRequest {
    url: Url,
    protocols: Vec<String>,
    user_agent: String,
    timeout: Duration,
}

pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SocketRequestError {
    #[error("the URL cannot be parsed")]
    InvalidUrl,
    #[error("the URL scheme {0:?} is not ws, wss, http or https")]
    UnsupportedScheme(String),
    #[error("the URL has a fragment")]
    Fragment,
    #[error("the protocol {0:?} is given more than once")]
    DuplicateProtocol(String),
    #[error("the protocol {0:?} is not a token")]
    InvalidProtocol(String),
}

impl SocketRequest {
    pub fn new(
        url: &str,
        base: Option<&Url>,
        protocols: Vec<String>,
    ) -> Result<Self, SocketRequestError> {
        let mut url = Url::options()
            .base_url(base)
            .parse(url)
            .map_err(|_| SocketRequestError::InvalidUrl)?;
        let scheme = match url.scheme() {
            "http" => Some("ws"),
            "https" => Some("wss"),
            "ws" | "wss" => None,
            other => return Err(SocketRequestError::UnsupportedScheme(other.to_owned())),
        };
        if let Some(scheme) = scheme
            && url.set_scheme(scheme).is_err()
        {
            return Err(SocketRequestError::UnsupportedScheme(
                url.scheme().to_owned(),
            ));
        }
        if url.fragment().is_some() {
            return Err(SocketRequestError::Fragment);
        }
        for (index, protocol) in protocols.iter().enumerate() {
            if !crate::mime::is_token(protocol) {
                return Err(SocketRequestError::InvalidProtocol(protocol.clone()));
            }
            if protocols[..index].contains(protocol) {
                return Err(SocketRequestError::DuplicateProtocol(protocol.clone()));
            }
        }
        Ok(Self {
            url,
            protocols,
            user_agent: String::new(),
            timeout: DEFAULT_CONNECT_TIMEOUT,
        })
    }

    #[must_use]
    pub fn with_transport(mut self, user_agent: String, timeout: Duration) -> Self {
        self.user_agent = user_agent;
        self.timeout = timeout;
        self
    }

    #[must_use]
    pub const fn url(&self) -> &Url {
        &self.url
    }

    #[must_use]
    pub fn protocols(&self) -> &[String] {
        &self.protocols
    }

    #[must_use]
    pub fn user_agent(&self) -> &str {
        &self.user_agent
    }

    #[must_use]
    pub const fn timeout(&self) -> Duration {
        self.timeout
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SocketMessage {
    Text(String),
    Binary(Bytes),
}

impl SocketMessage {
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Text(text) => text.len(),
            Self::Binary(bytes) => bytes.len(),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SocketClose {
    pub code: u16,
    pub reason: String,
    pub was_clean: bool,
}

impl SocketClose {
    pub const ABNORMAL_CODE: u16 = 1006;

    pub const NO_STATUS_CODE: u16 = 1005;

    #[must_use]
    pub const fn abnormal() -> Self {
        Self {
            code: Self::ABNORMAL_CODE,
            reason: String::new(),
            was_clean: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CloseError {
    #[error("a close code is 1000 or in 3000..=4999")]
    InvalidCode,
    #[error("a close reason is at most 123 UTF-8 bytes")]
    ReasonTooLong,
}

pub const MAX_CLOSE_REASON_BYTES: usize = 123;

pub fn validate_close(code: Option<u16>, reason: &str) -> Result<(), CloseError> {
    if let Some(code) = code
        && code != 1000
        && !(3000..=4999).contains(&code)
    {
        return Err(CloseError::InvalidCode);
    }
    if reason.len() > MAX_CLOSE_REASON_BYTES {
        return Err(CloseError::ReasonTooLong);
    }
    Ok(())
}

pub trait SocketSink: MaybeSend + 'static {
    fn opened(&self, protocol: &str, extensions: &str);
    fn message(&self, message: SocketMessage);
    fn sent(&self, bytes: usize);
    fn closed(self, close: SocketClose);
}

pub trait Socket: 'static {
    fn send(&self, message: SocketMessage);
    fn close(&self, code: Option<u16>, reason: &str);
}

pub trait Sockets: Threaded {
    type Socket: Socket;

    fn open<S: SocketSink>(&self, request: SocketRequest, sink: S) -> Self::Socket;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct NoSockets;

#[derive(Clone, Copy, Debug, Default)]
pub struct NoSocket;

impl Socket for NoSocket {
    fn send(&self, _message: SocketMessage) {}

    fn close(&self, _code: Option<u16>, _reason: &str) {}
}

impl Sockets for NoSockets {
    type Socket = NoSocket;

    fn open<S: SocketSink>(&self, _request: SocketRequest, sink: S) -> NoSocket {
        sink.closed(SocketClose::abnormal());
        NoSocket
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    fn protocols(list: &[&str]) -> Vec<String> {
        list.iter().map(|protocol| (*protocol).to_owned()).collect()
    }

    fn url(input: &str) -> Result<String, SocketRequestError> {
        SocketRequest::new(input, None, Vec::new()).map(|request| request.url().to_string())
    }

    #[test]
    fn http_schemes_become_websocket_schemes() {
        assert_eq!(url("http://a.test/x").unwrap(), "ws://a.test/x");
        assert_eq!(url("https://a.test:8443/x").unwrap(), "wss://a.test:8443/x");
        assert_eq!(url("ws://a.test/").unwrap(), "ws://a.test/");
        assert_eq!(url("wss://a.test/?q=1").unwrap(), "wss://a.test/?q=1");
    }

    #[test]
    fn other_schemes_are_refused() {
        assert_eq!(
            url("ftp://a.test/"),
            Err(SocketRequestError::UnsupportedScheme("ftp".to_owned()))
        );
        assert_eq!(
            url("data:text/plain,x"),
            Err(SocketRequestError::UnsupportedScheme("data".to_owned()))
        );
        assert_eq!(url("not a url"), Err(SocketRequestError::InvalidUrl));
    }

    #[test]
    fn a_fragment_is_refused_even_when_empty() {
        assert_eq!(url("ws://a.test/#x"), Err(SocketRequestError::Fragment));
        assert_eq!(url("ws://a.test/#"), Err(SocketRequestError::Fragment));
    }

    #[test]
    fn a_relative_url_is_parsed_against_the_base() {
        let base = Url::parse("https://a.test/dir/page.html").unwrap();
        let request = SocketRequest::new("socket?x=1", Some(&base), Vec::new()).unwrap();
        assert_eq!(request.url().as_str(), "wss://a.test/dir/socket?x=1");
        assert_eq!(
            SocketRequest::new("socket", None, Vec::new()),
            Err(SocketRequestError::InvalidUrl)
        );
    }

    #[test]
    fn a_repeated_protocol_is_refused() {
        assert_eq!(
            SocketRequest::new("ws://a.test/", None, protocols(&["chat", "json", "chat"])),
            Err(SocketRequestError::DuplicateProtocol("chat".to_owned()))
        );
        assert!(SocketRequest::new("ws://a.test/", None, protocols(&["chat", "Chat"])).is_ok());
    }

    #[test]
    fn a_protocol_outside_the_token_grammar_is_refused() {
        for bad in ["", "a b", "a,b", "a/b", "é", "a\"b", "{x}"] {
            assert_eq!(
                SocketRequest::new("ws://a.test/", None, protocols(&[bad])),
                Err(SocketRequestError::InvalidProtocol(bad.to_owned())),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn the_transport_defaults_to_no_user_agent_and_thirty_seconds() {
        let request = SocketRequest::new("ws://a.test/", None, Vec::new()).unwrap();
        assert_eq!(request.user_agent(), "");
        assert_eq!(request.timeout(), DEFAULT_CONNECT_TIMEOUT);
        let request = request.with_transport("ua/1".to_owned(), Duration::from_secs(5));
        assert_eq!(request.user_agent(), "ua/1");
        assert_eq!(request.timeout(), Duration::from_secs(5));
    }

    #[test]
    fn a_valid_protocol_list_is_kept_in_order() {
        let request = SocketRequest::new(
            "ws://a.test/",
            None,
            protocols(&["chat.v2", "x-json!#$%&'*+-.^_`|~"]),
        )
        .unwrap();
        assert_eq!(
            request.protocols(),
            protocols(&["chat.v2", "x-json!#$%&'*+-.^_`|~"])
        );
    }

    #[test]
    fn close_codes_are_checked() {
        for (code, ok) in [
            (999, false),
            (1000, true),
            (1001, false),
            (2999, false),
            (3000, true),
            (4999, true),
            (5000, false),
        ] {
            let expected = if ok {
                Ok(())
            } else {
                Err(CloseError::InvalidCode)
            };
            assert_eq!(validate_close(Some(code), ""), expected, "{code}");
        }
        assert_eq!(validate_close(None, ""), Ok(()));
    }

    #[test]
    fn close_reasons_are_counted_in_utf8_bytes() {
        let at_limit = "é".repeat(61) + "a";
        assert_eq!(at_limit.len(), 123);
        assert_eq!(validate_close(Some(1000), &at_limit), Ok(()));
        let over = "é".repeat(62);
        assert_eq!(over.len(), 124);
        assert_eq!(over.chars().count(), 62);
        assert_eq!(
            validate_close(Some(1000), &over),
            Err(CloseError::ReasonTooLong)
        );
        assert_eq!(validate_close(None, &over), Err(CloseError::ReasonTooLong));
    }

    #[test]
    fn message_length_is_in_bytes() {
        assert_eq!(SocketMessage::Text("é".to_owned()).len(), 2);
        assert_eq!(
            SocketMessage::Binary(Bytes::from_static(&[1, 2, 3])).len(),
            3
        );
        assert!(SocketMessage::Text(String::new()).is_empty());
    }

    #[derive(Clone, Default)]
    struct Recorder(Arc<Mutex<Vec<String>>>);

    impl SocketSink for Recorder {
        fn opened(&self, protocol: &str, extensions: &str) {
            self.0
                .lock()
                .unwrap()
                .push(format!("opened {protocol} {extensions}"));
        }

        fn message(&self, message: SocketMessage) {
            self.0.lock().unwrap().push(format!("message {message:?}"));
        }

        fn sent(&self, bytes: usize) {
            self.0.lock().unwrap().push(format!("sent {bytes}"));
        }

        fn closed(self, close: SocketClose) {
            self.0.lock().unwrap().push(format!(
                "closed {} {:?} {}",
                close.code, close.reason, close.was_clean
            ));
        }
    }

    #[test]
    fn no_sockets_reports_one_abnormal_close() {
        let recorder = Recorder::default();
        let request = SocketRequest::new("ws://a.test/", None, Vec::new()).unwrap();
        let socket = NoSockets.open(request, recorder.clone());
        socket.send(SocketMessage::Text("x".to_owned()));
        socket.close(Some(1000), "");
        assert_eq!(*recorder.0.lock().unwrap(), ["closed 1006 \"\" false"]);
    }
}
