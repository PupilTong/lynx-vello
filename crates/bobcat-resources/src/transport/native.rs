//! [`NativeFetch`]: the [`Fetch`] of macOS and Linux — `file:` URLs from the
//! local filesystem and `http(s)` through libcurl loaded at runtime.
//!
//! Its streaming GET ([`Fetch::open_stream`], what an `EventSource` reads) is
//! `http(s)` only: every other scheme fails with `UnsupportedScheme`. Each
//! stream is one libcurl transfer on a `bobcat-event-stream` thread of its
//! own, not the executor's blocking pool, whose bounded threads a long-lived
//! stream would hold. The future answers when the transfer hands over the
//! final head; [`NativeStream::chunk`] reads the body from a bounded channel,
//! answering `None` at its end and one `Failure` when the transfer failed
//! after the head. Dropping the future or the stream ends the transfer
//! within about a second. `Request::include_credentials` is ignored: this
//! libcurl keeps no cookie store.

use std::future::Future;
use std::time::Duration;

use bobcat_core::resource::{ResourceErrorKind, ResourceErrorPhase, RetryAdvice};
use bytes::Bytes;
use http::HeaderMap;
use tokio::sync::{mpsc, oneshot};
use url::Url;
use vant::error::Failure;
use vant::{ByteStream, Fetch, Request, Response, ResponseHead};

use super::{curl, file};
use crate::file_body::Body;

#[derive(Clone, Copy, Debug, Default)]
pub struct NativeFetch;

const STREAM_CHUNKS: usize = 16;

#[derive(Debug)]
pub struct NativeStream {
    body: mpsc::Receiver<Result<Bytes, curl::TransportError>>,
}

impl ByteStream for NativeStream {
    async fn chunk(&mut self) -> Option<Result<Bytes, Failure>> {
        self.body
            .recv()
            .await
            .map(|chunk| chunk.map_err(|error| transport_failure(&error)))
    }
}

impl Fetch for NativeFetch {
    type Stream = NativeStream;

    fn open_stream(
        &self,
        request: Request,
    ) -> impl Future<Output = Result<(ResponseHead, NativeStream), Failure>> + Send {
        let started = start_stream(&request);
        async move {
            let (head, body) = started?;
            let head = head
                .await
                .map_err(|_| {
                    Failure::new(
                        ResourceErrorKind::Other,
                        ResourceErrorPhase::ReceiveHeaders,
                        "the stream's transfer ended without an answer",
                    )
                })?
                .map_err(|error| transport_failure(&error))?;
            Ok((
                ResponseHead {
                    url: Url::parse(&head.effective_url).unwrap_or(request.url),
                    status: head.status,
                    headers: head.headers,
                },
                NativeStream { body },
            ))
        }
    }

    fn fetch_blocking(&self, request: &Request) -> Option<Result<Response, Failure>> {
        Some(match request.url.scheme() {
            "file" => file::read(&request.url, Body::Read).map(|body| Response {
                url: request.url.clone(),
                status: 200,
                headers: HeaderMap::new(),
                body,
            }),
            "http" | "https" => http(request),
            other => Err(Failure::new(
                ResourceErrorKind::UnsupportedScheme,
                ResourceErrorPhase::Open,
                format!("no transport serves `{other}:` URLs"),
            )),
        })
    }

    fn owns_http_cache(&self) -> bool {
        false
    }

    fn map_file(&self, url: &Url) -> Option<Result<Bytes, Failure>> {
        (url.scheme() == "file").then(|| file::read(url, Body::Mapped))
    }
}

type Started = (
    oneshot::Receiver<Result<curl::StreamHead, curl::TransportError>>,
    mpsc::Receiver<Result<Bytes, curl::TransportError>>,
);

fn start_stream(request: &Request) -> Result<Started, Failure> {
    let scheme = request.url.scheme();
    if !matches!(scheme, "http" | "https") {
        return Err(Failure::new(
            ResourceErrorKind::UnsupportedScheme,
            ResourceErrorPhase::Open,
            format!("no streaming transport serves `{scheme}:` URLs"),
        ));
    }
    let curl = curl::Curl::load().map_err(|error| transport_failure(&error))?;
    let curl_request = curl_request(request);
    let (head, head_receiver) = oneshot::channel();
    let (body, body_receiver) = mpsc::channel(STREAM_CHUNKS);
    std::thread::Builder::new()
        .name("bobcat-event-stream".to_owned())
        .spawn(move || curl.stream(&curl_request, head, body))
        .map_err(|error| {
            Failure::new(
                ResourceErrorKind::Unavailable,
                ResourceErrorPhase::Open,
                format!("the stream's thread could not start: {error}"),
            )
        })?;
    Ok((head_receiver, body_receiver))
}

fn curl_request(request: &Request) -> curl::HttpRequest {
    let mut curl_request = curl::HttpRequest::new(request.url.as_str());
    curl_request.timeout = request.timeout;
    curl_request.max_body = request.max_body;
    curl_request.max_redirects = request.max_redirects;
    curl_request.user_agent.clone_from(&request.user_agent);
    for (name, value) in &request.headers {
        if let Ok(value) = value.to_str() {
            curl_request
                .headers
                .push((name.to_string(), value.to_owned()));
        }
    }
    curl_request
}

fn http(request: &Request) -> Result<Response, Failure> {
    let curl_request = curl_request(request);
    let response = curl::Curl::load()
        .and_then(|curl| curl.get(&curl_request))
        .map_err(|error| transport_failure(&error))?;
    Ok(Response {
        url: Url::parse(&response.effective_url).unwrap_or_else(|_| request.url.clone()),
        status: response.status.as_u16(),
        headers: response.headers,
        body: Bytes::from(response.body),
    })
}

fn transport_failure(error: &curl::TransportError) -> Failure {
    use curl::TransportError;

    let (kind, phase) = match error {
        TransportError::Unavailable(_) => {
            (ResourceErrorKind::Unavailable, ResourceErrorPhase::Open)
        }
        TransportError::InvalidRequest(_) => {
            (ResourceErrorKind::InvalidRequest, ResourceErrorPhase::Open)
        }
        TransportError::Dns => (ResourceErrorKind::Dns, ResourceErrorPhase::Connect),
        TransportError::Connect(_) => (ResourceErrorKind::Connect, ResourceErrorPhase::Connect),
        TransportError::Tls(_) => (ResourceErrorKind::Tls, ResourceErrorPhase::Connect),
        TransportError::TooManyRedirects => (
            ResourceErrorKind::TooManyRedirects,
            ResourceErrorPhase::ReceiveHeaders,
        ),
        TransportError::TooLarge { .. } => (
            ResourceErrorKind::ResponseTooLarge,
            ResourceErrorPhase::ReadBody,
        ),
        TransportError::Timeout => (ResourceErrorKind::Io, ResourceErrorPhase::ReadBody),
        TransportError::Curl { .. } => {
            (ResourceErrorKind::Protocol, ResourceErrorPhase::SendRequest)
        }
    };
    let retry = match error {
        TransportError::Dns | TransportError::Connect(_) | TransportError::Timeout => {
            RetryAdvice::After(Duration::from_secs(1))
        }
        _ => RetryAdvice::Never,
    };
    Failure::new(kind, phase, error.to_string()).with_retry(retry)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(url: &str) -> Request {
        vant::event_stream::request(
            Url::parse(url).unwrap(),
            "",
            Duration::from_secs(5),
            3,
            "test".to_owned(),
            false,
        )
    }

    #[tokio::test]
    async fn a_stream_of_another_scheme_is_refused() {
        let failure = NativeFetch
            .open_stream(request("file:///tmp/events"))
            .await
            .expect_err("no stream");
        assert_eq!(failure.kind, ResourceErrorKind::UnsupportedScheme);
    }

    #[tokio::test]
    async fn a_stream_that_cannot_connect_is_a_failure() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let failure = NativeFetch
            .open_stream(request(&format!("http://{address}/events")))
            .await
            .expect_err("refused");
        assert!(
            matches!(
                failure.kind,
                ResourceErrorKind::Connect | ResourceErrorKind::Io
            ),
            "{failure:?}"
        );
    }
}
