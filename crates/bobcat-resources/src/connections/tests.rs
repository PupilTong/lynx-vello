use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::header::CONTENT_TYPE;
use http::{HeaderMap, HeaderValue};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use vant::{Request, Response, ResponseHead};

use super::*;

type Answer = Result<(u16, Option<&'static str>, Vec<&'static [u8]>, bool), Failure>;

#[derive(Default)]
struct Scripted {
    answers: Mutex<VecDeque<Answer>>,
    requests: Mutex<Vec<(Request, Instant)>>,
}

struct Chunks {
    chunks: VecDeque<Bytes>,
    endless: bool,
}

impl ByteStream for Chunks {
    async fn chunk(&mut self) -> Option<Result<Bytes, Failure>> {
        match self.chunks.pop_front() {
            Some(chunk) => Some(Ok(chunk)),
            None if self.endless => std::future::pending().await,
            None => None,
        }
    }
}

impl Fetch for Scripted {
    type Stream = Chunks;

    fn fetch_blocking(&self, _request: &Request) -> Option<Result<Response, Failure>> {
        None
    }

    async fn open_stream(&self, request: Request) -> Result<(ResponseHead, Chunks), Failure> {
        let url = request.url.clone();
        self.requests
            .lock()
            .unwrap()
            .push((request, Instant::now()));
        let answer = self.answers.lock().unwrap().pop_front();
        let Some(answer) = answer else {
            return std::future::pending().await;
        };
        let (status, content_type, chunks, endless) = answer?;
        let mut headers = HeaderMap::new();
        if let Some(content_type) = content_type {
            headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
        }
        Ok((
            ResponseHead {
                url: url.join("/final").unwrap(),
                status,
                headers,
            },
            Chunks {
                chunks: chunks.into_iter().map(Bytes::from_static).collect(),
                endless,
            },
        ))
    }

    fn owns_http_cache(&self) -> bool {
        false
    }
}

struct Recorder(UnboundedSender<String>);

impl StreamEvents for Recorder {
    fn opened(&self, url: &Url) {
        let _ = self.0.send(format!("opened {url}"));
    }

    fn event(&self, event: Event) {
        let _ = self.0.send(format!(
            "event {} {} {}",
            event.kind, event.data, event.last_event_id
        ));
    }

    fn reconnecting(&self) {
        let _ = self.0.send("reconnecting".to_owned());
    }

    fn failed(self) {
        let _ = self.0.send("failed".to_owned());
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        let _ = self.0.send("dropped".to_owned());
    }
}

const STREAM: Option<&str> = Some("text/event-stream");

fn settings() -> HttpSettings {
    HttpSettings {
        timeout: Duration::from_secs(5),
        max_body: 10,
        user_agent: "test".to_owned(),
        max_redirects: 3,
    }
}

fn stream_request(with_credentials: bool) -> EventStreamRequest {
    EventStreamRequest {
        url: Url::parse("https://cards.test/events").unwrap(),
        with_credentials,
    }
}

async fn run(answers: Vec<Answer>, with_credentials: bool) -> (Vec<String>, Arc<Scripted>) {
    let fetch = Arc::new(Scripted {
        answers: Mutex::new(answers.into()),
        ..Scripted::default()
    });
    let (sender, mut receiver) = unbounded_channel();
    tokio::time::timeout(
        Duration::from_secs(10),
        run_event_stream(
            Arc::clone(&fetch),
            settings(),
            stream_request(with_credentials),
            Recorder(sender),
        ),
    )
    .await
    .expect("the stream ends");
    let mut seen = Vec::new();
    while let Ok(line) = receiver.try_recv() {
        seen.push(line);
    }
    (seen, fetch)
}

fn failure(kind: ResourceErrorKind, phase: ResourceErrorPhase) -> Answer {
    Err(Failure::new(kind, phase, "scripted"))
}

#[tokio::test]
async fn events_reach_the_sink_and_the_end_of_the_body_reconnects_with_the_last_id() {
    let (seen, fetch) = run(
        vec![
            Ok((
                200,
                STREAM,
                vec![b"retry: 30\nid: 7\nda", b"ta: a\n\nevent: x\ndata: b\n\n"],
                false,
            )),
            Ok((204, STREAM, Vec::new(), false)),
        ],
        true,
    )
    .await;
    assert_eq!(
        seen,
        [
            "opened https://cards.test/final",
            "event message a 7",
            "event x b 7",
            "reconnecting",
            "failed",
            "dropped",
        ]
    );
    let requests = fetch.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let (first, first_at) = &requests[0];
    let (second, second_at) = &requests[1];
    assert_eq!(first.url.as_str(), "https://cards.test/events");
    assert_eq!(first.headers.get("accept").unwrap(), "text/event-stream");
    assert!(first.headers.get("last-event-id").is_none());
    assert!(first.include_credentials);
    assert_eq!(first.user_agent, "test");
    assert_eq!(first.max_redirects, 3);
    assert_eq!(first.timeout, Duration::from_secs(5));
    assert_eq!(second.url.as_str(), "https://cards.test/events");
    assert_eq!(second.headers.get("last-event-id").unwrap(), "7");
    let waited = second_at.duration_since(*first_at);
    assert!(waited >= Duration::from_millis(30), "{waited:?}");
    assert!(waited < Duration::from_secs(2), "{waited:?}");
}

#[tokio::test]
async fn a_response_judge_refuses_fails_without_reconnecting() {
    for (status, content_type) in [(204, STREAM), (200, Some("text/plain")), (500, STREAM)] {
        let (seen, fetch) = run(vec![Ok((status, content_type, Vec::new(), false))], false).await;
        assert_eq!(seen, ["failed", "dropped"], "{status} {content_type:?}");
        assert_eq!(fetch.requests.lock().unwrap().len(), 1);
        assert!(!fetch.requests.lock().unwrap()[0].0.include_credentials);
    }
}

#[tokio::test]
async fn a_network_error_reconnects_and_a_futile_one_fails() {
    let (seen, fetch) = run(
        vec![
            Ok((200, STREAM, vec![b"retry: 1\n"], false)),
            failure(ResourceErrorKind::Connect, ResourceErrorPhase::Connect),
            failure(
                ResourceErrorKind::UnsupportedOperation,
                ResourceErrorPhase::Open,
            ),
        ],
        false,
    )
    .await;
    assert_eq!(
        seen,
        [
            "opened https://cards.test/final",
            "reconnecting",
            "reconnecting",
            "failed",
            "dropped",
        ]
    );
    assert_eq!(fetch.requests.lock().unwrap().len(), 3);
}

#[test]
fn futile_failures_are_the_ones_no_retry_changes() {
    for (kind, phase, expected) in [
        (
            ResourceErrorKind::UnsupportedScheme,
            ResourceErrorPhase::Open,
            true,
        ),
        (
            ResourceErrorKind::InvalidUrl,
            ResourceErrorPhase::Open,
            true,
        ),
        (
            ResourceErrorKind::InvalidRequest,
            ResourceErrorPhase::Open,
            true,
        ),
        (
            ResourceErrorKind::UnsupportedOperation,
            ResourceErrorPhase::Open,
            true,
        ),
        (
            ResourceErrorKind::Unavailable,
            ResourceErrorPhase::Open,
            true,
        ),
        (
            ResourceErrorKind::Unavailable,
            ResourceErrorPhase::ReceiveHeaders,
            false,
        ),
        (ResourceErrorKind::Dns, ResourceErrorPhase::Connect, false),
        (ResourceErrorKind::Tls, ResourceErrorPhase::Connect, false),
        (ResourceErrorKind::Io, ResourceErrorPhase::ReadBody, false),
    ] {
        assert_eq!(
            futile(&Failure::new(kind, phase, "")),
            expected,
            "{kind:?} {phase:?}"
        );
    }
}

#[tokio::test]
async fn releasing_the_entry_ends_an_open_stream() {
    let fetch = Arc::new(Scripted {
        answers: Mutex::new(VecDeque::from([Ok((
            200,
            STREAM,
            vec![&b"data: a\n\n"[..]],
            true,
        ))])),
        ..Scripted::default()
    });
    let (sender, mut receiver): (UnboundedSender<String>, UnboundedReceiver<String>) =
        unbounded_channel();
    let (release, released) = oneshot::channel();
    let task = tokio::spawn(until_released(
        run_event_stream(fetch, settings(), stream_request(false), Recorder(sender)),
        released,
    ));
    assert_eq!(
        receiver.recv().await.unwrap(),
        "opened https://cards.test/final"
    );
    assert_eq!(receiver.recv().await.unwrap(), "event message a ");
    drop(release);
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("the task ends when released")
        .unwrap();
    assert_eq!(receiver.recv().await.unwrap(), "dropped");
    assert!(receiver.recv().await.is_none());
}
