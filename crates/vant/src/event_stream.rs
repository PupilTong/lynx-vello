//! The `EventSource` processing model without IO (HTML Standard §9.2,
//! "Server-sent events"): the request of a connection ([`request`]), the
//! response check ([`judge`]) and the interpretation of the body
//! ([`Parser`]). It is here because this crate holds the Fetch-side WHATWG
//! algorithms (`data_url`, `mime`). Pure and synchronous: it reads no clock
//! and does no IO.
//!
//! [`request`] builds the GET of a connection: `Accept: text/event-stream`,
//! cache mode no-store, credentials mode "include" when `withCredentials`
//! was given (otherwise the adapter's default), and `Last-Event-ID` with the last event ID string
//! when it is not empty (left out when the string is not a valid header
//! value). [`judge`] is the response step: status 200 with a `Content-Type`
//! whose essence is `text/event-stream` opens the connection, and any other
//! response fails it, with no reconnection. A network error is not its
//! input; the caller reconnects on it.
//!
//! [`Parser`] is §9.2.6, fed the body in chunks of any size. The bytes are
//! decoded as UTF-8 (an invalid sequence becomes U+FFFD, and one leading BOM
//! of each stream is dropped), a line ends at CRLF, LF or CR, and a chunk
//! may end anywhere, between CR and LF and inside a multi-byte sequence
//! included. An empty line dispatches the event: the last event ID string
//! takes the ID buffer; an empty data buffer resets the data and type
//! buffers and produces no event; otherwise one trailing LF is removed and
//! the type is `message` when the type buffer is empty. An event not ended
//! by an empty line when the stream ends is never dispatched. A `retry`
//! value of ASCII digits sets the reconnection time in milliseconds,
//! saturating; it starts at [`DEFAULT_RECONNECTION_TIME`], the 3 s that
//! Chromium and `WebKit` use. [`Parser::reconnected`] starts a new stream: it
//! resets the decoder, the BOM check, the line, data and type buffers, and
//! sets the ID buffer to the last event ID string, as Chromium and `WebKit`
//! seed a new stream's parser; the last event ID string and the
//! reconnection time are kept.
//!
//! The connection loop, the reconnection timer and the reconnection on a
//! network error are the caller's.

use std::time::Duration;

use http::HeaderValue;
use http::header::{ACCEPT, CONTENT_TYPE};
use url::Url;

use crate::CachePolicy;
use crate::mime::MediaType;
use crate::platform::{Request, ResponseHead};

pub const DEFAULT_RECONNECTION_TIME: Duration = Duration::from_secs(3);

pub const MIME_TYPE: &str = "text/event-stream";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    pub kind: String,
    pub data: String,
    pub last_event_id: String,
}

#[derive(Clone, Debug)]
pub struct Parser {
    pending: Vec<u8>,
    text: String,
    at_start: bool,
    after_cr: bool,
    line: String,
    data: String,
    kind: String,
    id: String,
    last_event_id: String,
    reconnection_time: Duration,
}

impl Default for Parser {
    fn default() -> Self {
        Self::new()
    }
}

impl Parser {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            pending: Vec::new(),
            text: String::new(),
            at_start: true,
            after_cr: false,
            line: String::new(),
            data: String::new(),
            kind: String::new(),
            id: String::new(),
            last_event_id: String::new(),
            reconnection_time: DEFAULT_RECONNECTION_TIME,
        }
    }

    #[must_use]
    pub fn last_event_id(&self) -> &str {
        &self.last_event_id
    }

    #[must_use]
    pub const fn reconnection_time(&self) -> Duration {
        self.reconnection_time
    }

    pub fn reconnected(&mut self) {
        self.pending.clear();
        self.at_start = true;
        self.after_cr = false;
        self.line.clear();
        self.data.clear();
        self.kind.clear();
        self.id.clone_from(&self.last_event_id);
    }

    pub fn feed(&mut self, bytes: &[u8], events: &mut Vec<Event>) {
        let mut text = std::mem::take(&mut self.text);
        self.decode(bytes, &mut text);
        let mut rest = text.as_str();
        if self.at_start && !rest.is_empty() {
            self.at_start = false;
            rest = rest.strip_prefix('\u{FEFF}').unwrap_or(rest);
        }
        if self.after_cr && !rest.is_empty() {
            self.after_cr = false;
            rest = rest.strip_prefix('\n').unwrap_or(rest);
        }
        while let Some(end) = rest.find(['\r', '\n']) {
            self.line.push_str(&rest[..end]);
            self.line_ended(events);
            let terminator = rest.as_bytes()[end];
            rest = &rest[end + 1..];
            if terminator == b'\r' {
                if rest.is_empty() {
                    self.after_cr = true;
                } else {
                    rest = rest.strip_prefix('\n').unwrap_or(rest);
                }
            }
        }
        self.line.push_str(rest);
        text.clear();
        self.text = text;
    }

    fn decode(&mut self, mut bytes: &[u8], out: &mut String) {
        while !self.pending.is_empty() {
            let Some((&byte, rest)) = bytes.split_first() else {
                return;
            };
            bytes = rest;
            let mut sequence = std::mem::take(&mut self.pending);
            sequence.push(byte);
            decode_utf8(&sequence, &mut self.pending, out);
        }
        decode_utf8(bytes, &mut self.pending, out);
    }

    fn line_ended(&mut self, events: &mut Vec<Event>) {
        let line = std::mem::take(&mut self.line);
        if line.is_empty() {
            self.dispatch(events);
        } else if !line.starts_with(':') {
            let (name, value) = match line.split_once(':') {
                Some((name, value)) => (name, value.strip_prefix(' ').unwrap_or(value)),
                None => (line.as_str(), ""),
            };
            self.field(name, value);
        }
        self.line = line;
        self.line.clear();
    }

    fn field(&mut self, name: &str, value: &str) {
        match name {
            "event" => value.clone_into(&mut self.kind),
            "data" => {
                self.data.push_str(value);
                self.data.push('\n');
            }
            "id" if !value.contains('\0') => value.clone_into(&mut self.id),
            "retry" if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) => {
                let millis = value.bytes().fold(0_u64, |total, digit| {
                    total
                        .saturating_mul(10)
                        .saturating_add(u64::from(digit - b'0'))
                });
                self.reconnection_time = Duration::from_millis(millis);
            }
            _ => {}
        }
    }

    fn dispatch(&mut self, events: &mut Vec<Event>) {
        self.last_event_id.clone_from(&self.id);
        if self.data.is_empty() {
            self.kind.clear();
            return;
        }
        if self.data.ends_with('\n') {
            self.data.pop();
        }
        let kind = if self.kind.is_empty() {
            "message".to_owned()
        } else {
            std::mem::take(&mut self.kind)
        };
        events.push(Event {
            kind,
            data: std::mem::take(&mut self.data),
            last_event_id: self.last_event_id.clone(),
        });
    }
}

fn decode_utf8(input: &[u8], pending: &mut Vec<u8>, out: &mut String) {
    let mut chunks = input.utf8_chunks().peekable();
    while let Some(chunk) = chunks.next() {
        out.push_str(chunk.valid());
        let invalid = chunk.invalid();
        if invalid.is_empty() {
            continue;
        }
        let incomplete = chunks.peek().is_none()
            && matches!(std::str::from_utf8(invalid), Err(error) if error.error_len().is_none());
        if incomplete {
            pending.extend_from_slice(invalid);
        } else {
            out.push(char::REPLACEMENT_CHARACTER);
        }
    }
}

#[must_use]
pub fn request(
    url: Url,
    last_event_id: &str,
    timeout: Duration,
    max_redirects: u32,
    user_agent: String,
    with_credentials: bool,
) -> Request {
    let mut headers = http::HeaderMap::new();
    headers.insert(ACCEPT, HeaderValue::from_static(MIME_TYPE));
    if !last_event_id.is_empty()
        && let Ok(value) = HeaderValue::from_bytes(last_event_id.as_bytes())
    {
        headers.insert("last-event-id", value);
    }
    Request {
        url,
        policy: CachePolicy::NoStore,
        headers,
        timeout,
        max_body: usize::MAX,
        max_redirects,
        user_agent,
        include_credentials: with_credentials,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Open,
    Fail,
}

#[must_use]
pub fn judge(head: &ResponseHead) -> Verdict {
    let event_stream = head
        .headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(MediaType::parse)
        .is_some_and(|media_type| media_type.essence() == MIME_TYPE);
    if head.status == 200 && event_stream {
        Verdict::Open
    } else {
        Verdict::Fail
    }
}

#[cfg(test)]
mod tests {
    use http::HeaderMap;

    use super::*;

    fn event(kind: &str, data: &str, id: &str) -> Event {
        Event {
            kind: kind.to_owned(),
            data: data.to_owned(),
            last_event_id: id.to_owned(),
        }
    }

    fn parse(bytes: &[u8]) -> (Vec<Event>, Parser) {
        let mut parser = Parser::new();
        let mut events = Vec::new();
        parser.feed(bytes, &mut events);
        (events, parser)
    }

    fn events(bytes: &[u8]) -> Vec<Event> {
        parse(bytes).0
    }

    #[test]
    fn multiple_data_lines_join_with_line_feeds() {
        assert_eq!(
            events(b"data: YHOO\ndata: +2\ndata: 10\n\n"),
            [event("message", "YHOO\n+2\n10", "")]
        );
    }

    #[test]
    fn an_empty_id_field_resets_the_last_event_id() {
        let (events, parser) = parse(
            b": test stream\n\ndata: first event\nid: 1\n\ndata:second event\nid\n\ndata:  third event\n",
        );
        assert_eq!(
            events,
            [
                event("message", "first event", "1"),
                event("message", "second event", ""),
            ]
        );
        assert_eq!(parser.last_event_id(), "");
    }

    #[test]
    fn empty_data_fields_dispatch_empty_and_newline_data() {
        assert_eq!(
            events(b"data\n\ndata\ndata\n\ndata:"),
            [event("message", "", ""), event("message", "\n", "")]
        );
    }

    #[test]
    fn one_leading_space_of_a_value_is_removed() {
        assert_eq!(
            events(b"data:test\n\ndata: test\n\ndata:  test\n\n"),
            [
                event("message", "test", ""),
                event("message", "test", ""),
                event("message", " test", ""),
            ]
        );
    }

    #[test]
    fn event_sets_the_type_for_one_event() {
        assert_eq!(
            events(b"event: add\ndata: 73857293\n\ndata: plain\n\n"),
            [event("add", "73857293", ""), event("message", "plain", "")]
        );
    }

    #[test]
    fn an_event_without_data_is_not_dispatched_and_resets_the_type() {
        let (events, parser) = parse(b"event: add\nid: 7\n\ndata: x\n\n");
        assert_eq!(events, [event("message", "x", "7")]);
        assert_eq!(parser.last_event_id(), "7");
    }

    #[test]
    fn comments_and_unknown_fields_are_ignored() {
        assert_eq!(
            events(b": comment\nfoo: bar\nDATA: upper\ndata: x\n\n"),
            [event("message", "x", "")]
        );
    }

    #[test]
    fn every_line_terminator_ends_a_line() {
        let expected = [event("message", "a\nb", "")];
        assert_eq!(events(b"data: a\ndata: b\n\n"), expected);
        assert_eq!(events(b"data: a\r\ndata: b\r\n\r\n"), expected);
        assert_eq!(events(b"data: a\rdata: b\r\r"), expected);
        assert_eq!(events(b"data: a\r\ndata: b\r\n\n"), expected);
        assert_eq!(events(b"data: a\rdata: b\n\r"), expected);
    }

    #[test]
    fn a_split_at_any_byte_gives_the_same_events() {
        let stream = "\u{FEFF}data: h\u{e9}llo \u{1F600}\r\nid: \u{4e2d}\r\n\r\nevent: x\rdata: \u{20AC}\r\rdata: y\n\n:c\r\n"
            .as_bytes()
            .to_vec();
        let mut stream = stream;
        stream.extend_from_slice(b"data: \xFF\xE2\x82\n\n");
        let whole = events(&stream);
        assert_eq!(whole.len(), 4);
        for split in 0..=stream.len() {
            let mut parser = Parser::new();
            let mut events = Vec::new();
            parser.feed(&stream[..split], &mut events);
            parser.feed(&stream[split..], &mut events);
            assert_eq!(events, whole, "split at {split}");
        }
        let mut parser = Parser::new();
        let mut events = Vec::new();
        for byte in &stream {
            parser.feed(std::slice::from_ref(byte), &mut events);
        }
        assert_eq!(events, whole, "one byte at a time");
    }

    #[test]
    fn one_leading_bom_is_dropped() {
        assert_eq!(
            events("\u{FEFF}data: a\n\n".as_bytes()),
            [event("message", "a", "")]
        );
        assert_eq!(
            events("\u{FEFF}\u{FEFF}data: a\n\n".as_bytes()),
            Vec::<Event>::new()
        );
        assert_eq!(
            events("data: \u{FEFF}a\n\n".as_bytes()),
            [event("message", "\u{FEFF}a", "")]
        );
    }

    #[test]
    fn invalid_utf8_becomes_replacement_characters() {
        assert_eq!(
            events(b"data: a\xFFb\xE2\x82c\xF0\x9F\n\n"),
            [event("message", "a\u{FFFD}b\u{FFFD}c\u{FFFD}", "")]
        );
    }

    #[test]
    fn retry_takes_ascii_digits_only() {
        let (_, parser) = parse(b"retry: 2500\n");
        assert_eq!(parser.reconnection_time(), Duration::from_millis(2500));
        for ignored in [
            &b"retry: 25s\n"[..],
            b"retry: -1\n",
            b"retry: 1.5\n",
            b"retry:\n",
            b"retry\n",
        ] {
            let (_, parser) = parse(ignored);
            assert_eq!(parser.reconnection_time(), DEFAULT_RECONNECTION_TIME);
        }
        let (_, parser) = parse(b"retry: 99999999999999999999999\n");
        assert_eq!(parser.reconnection_time(), Duration::from_millis(u64::MAX));
    }

    #[test]
    fn an_id_containing_nul_is_ignored() {
        let (events, parser) = parse(b"id: 1\n\nid: 2\0x\ndata: y\n\n");
        assert_eq!(events, [event("message", "y", "1")]);
        assert_eq!(parser.last_event_id(), "1");
    }

    #[test]
    fn an_unterminated_final_event_is_not_dispatched() {
        let (events, _) = parse(b"data: a\n\ndata: b\n");
        assert_eq!(events, [event("message", "a", "")]);
    }

    #[test]
    fn reconnected_keeps_the_id_and_the_retry_time() {
        let mut parser = Parser::new();
        let mut events = Vec::new();
        parser.feed(
            b"retry: 100\nid: 5\ndata: a\n\nid: 6\ndata: lost\r",
            &mut events,
        );
        assert_eq!(events, [event("message", "a", "5")]);
        parser.reconnected();
        assert_eq!(parser.last_event_id(), "5");
        assert_eq!(parser.reconnection_time(), Duration::from_millis(100));
        events.clear();
        parser.feed("\u{FEFF}data: b\n\n".as_bytes(), &mut events);
        assert_eq!(events, [event("message", "b", "5")]);
    }

    #[test]
    fn the_request_asks_for_an_event_stream_without_the_cache() {
        let url = Url::parse("https://a.test/events").unwrap();
        let first = request(
            url.clone(),
            "",
            Duration::from_secs(5),
            3,
            "ua".to_owned(),
            false,
        );
        assert_eq!(first.headers.get(ACCEPT).unwrap(), MIME_TYPE);
        assert!(first.headers.get("last-event-id").is_none());
        assert_eq!(first.policy, CachePolicy::NoStore);
        assert_eq!(first.max_redirects, 3);
        assert!(!first.include_credentials);
        let again = request(
            url,
            "\u{e9}7",
            Duration::from_secs(5),
            3,
            "ua".to_owned(),
            true,
        );
        assert!(again.include_credentials);
        assert_eq!(
            again.headers.get("last-event-id").unwrap().as_bytes(),
            "\u{e9}7".as_bytes()
        );
    }

    fn head(status: u16, content_type: Option<&str>) -> ResponseHead {
        let mut headers = HeaderMap::new();
        if let Some(content_type) = content_type {
            headers.insert(CONTENT_TYPE, HeaderValue::from_str(content_type).unwrap());
        }
        ResponseHead {
            url: Url::parse("https://a.test/events").unwrap(),
            status,
            headers,
        }
    }

    #[test]
    fn only_200_with_an_event_stream_type_opens() {
        assert_eq!(judge(&head(200, Some("text/event-stream"))), Verdict::Open);
        assert_eq!(
            judge(&head(200, Some("Text/Event-Stream; charset=utf-8"))),
            Verdict::Open
        );
        assert_eq!(judge(&head(200, Some("text/plain"))), Verdict::Fail);
        assert_eq!(judge(&head(200, None)), Verdict::Fail);
        assert_eq!(judge(&head(204, Some("text/event-stream"))), Verdict::Fail);
        assert_eq!(judge(&head(500, Some("text/event-stream"))), Verdict::Fail);
    }
}
