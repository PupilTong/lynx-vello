//! [`BrowserFetch`]: `http(s)` in the browser through the Render Worker's
//! own `fetch`, which applies the page's origin, CORS, credentials and
//! HTTP-cache policy for free.
//!
//! The browser's HTTP cache stands in for the byte tier here
//! ([`Fetch::owns_http_cache`]), driven by the same [`CachePolicy`] through
//! the request's cache mode; what it did is opaque, and nothing here asks.
//! `Request::include_credentials` is the request's credentials mode
//! `include`; otherwise the browser's default, `same-origin`, applies.
//!
//! The streaming GET ([`Fetch::open_stream`], what an `EventSource` reads) is
//! the same request with an `AbortController`'s signal: it answers when
//! `fetch` resolves with the final response's head, or fails when no head
//! arrived within `Request::timeout` (timed by the Worker's `setTimeout`,
//! `bobcat_resources::sleep`). [`BrowserStream::chunk`] is one `read()` of the
//! body's reader, `None` when it is done or there is no body, and one
//! failure when it rejects.
//! Dropping the future or the stream aborts the request.

use std::future::{Future, poll_fn};
use std::pin::pin;
use std::task::Poll;

use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue};
use url::Url;
use vant::error::{Failure, ResourceErrorKind, ResourceErrorPhase};
use vant::{ByteStream, CachePolicy, Fetch, Request, Response, ResponseHead};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    AbortController, AbortSignal, Headers, ReadableStreamDefaultReader, ReadableStreamReadResult,
    RequestCache, RequestCredentials, RequestInit, WorkerGlobalScope,
};

#[derive(Clone, Copy, Debug, Default)]
pub struct BrowserFetch;

#[derive(Debug)]
pub struct BrowserStream {
    reader: Option<ReadableStreamDefaultReader>,
    _abort: Abort,
}

#[derive(Debug)]
struct Abort(AbortController);

impl Drop for Abort {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl ByteStream for BrowserStream {
    async fn chunk(&mut self) -> Option<Result<Bytes, Failure>> {
        let read = JsFuture::from(self.reader.as_ref()?.read()).await;
        let result = match read {
            Ok(result) => result.unchecked_into::<ReadableStreamReadResult>(),
            Err(error) => {
                self.reader = None;
                return Some(Err(js_failure(ResourceErrorPhase::ReadBody, &error)));
            }
        };
        if result.get_done().unwrap_or(true) {
            self.reader = None;
            return None;
        }
        Some(Ok(Bytes::from(
            js_sys::Uint8Array::new(&result.get_value()).to_vec(),
        )))
    }
}

impl Fetch for BrowserFetch {
    type Stream = BrowserStream;

    async fn open_stream(
        &self,
        request: Request,
    ) -> Result<(ResponseHead, BrowserStream), Failure> {
        open_stream(&request).await
    }

    fn fetch_blocking(&self, _request: &Request) -> Option<Result<Response, Failure>> {
        None
    }

    async fn fetch(&self, request: Request) -> Result<Response, Failure> {
        fetch(&request).await
    }

    fn owns_http_cache(&self) -> bool {
        true
    }
}

fn build(
    request: &Request,
    signal: Option<&AbortSignal>,
) -> Result<(WorkerGlobalScope, web_sys::Request), Failure> {
    let scope = js_sys::global()
        .dyn_into::<WorkerGlobalScope>()
        .map_err(|_| {
            Failure::new(
                ResourceErrorKind::Unavailable,
                ResourceErrorPhase::Open,
                "browser fetch is only available inside a Worker",
            )
        })?;
    let request_headers =
        Headers::new().map_err(|error| js_failure(ResourceErrorPhase::Open, &error))?;
    for (name, value) in &request.headers {
        if let Ok(value) = value.to_str() {
            let _ = request_headers.append(name.as_str(), value);
        }
    }
    let init = RequestInit::new();
    init.set_method("GET");
    init.set_headers(&request_headers);
    init.set_cache(match request.policy {
        CachePolicy::NoStore => RequestCache::NoStore,
        CachePolicy::Reload => RequestCache::Reload,
        CachePolicy::NoCache => RequestCache::NoCache,
        CachePolicy::ForceCache => RequestCache::ForceCache,
        CachePolicy::OnlyIfCached => RequestCache::OnlyIfCached,
        _ => RequestCache::Default,
    });
    if request.include_credentials {
        init.set_credentials(RequestCredentials::Include);
    }
    init.set_signal(signal);
    let js_request = web_sys::Request::new_with_str_and_init(request.url.as_str(), &init)
        .map_err(|error| js_failure(ResourceErrorPhase::Open, &error))?;
    Ok((scope, js_request))
}

fn response(value: wasm_bindgen::JsValue) -> Result<web_sys::Response, Failure> {
    value.dyn_into::<web_sys::Response>().map_err(|_| {
        Failure::new(
            ResourceErrorKind::Protocol,
            ResourceErrorPhase::ReceiveHeaders,
            "fetch resolved with something other than a Response",
        )
    })
}

async fn open_stream(request: &Request) -> Result<(ResponseHead, BrowserStream), Failure> {
    let controller =
        AbortController::new().map_err(|error| js_failure(ResourceErrorPhase::Open, &error))?;
    let abort = Abort(controller);
    let (scope, js_request) = build(request, Some(&abort.0.signal()))?;
    let mut fetched = pin!(JsFuture::from(scope.fetch_with_request(&js_request)));
    let mut timer = pin!(bobcat_resources::sleep(request.timeout));
    let answered = poll_fn(|cx| {
        if let Poll::Ready(answer) = fetched.as_mut().poll(cx) {
            return Poll::Ready(Some(answer));
        }
        timer.as_mut().poll(cx).map(|()| None)
    })
    .await;
    let Some(answered) = answered else {
        return Err(Failure::new(
            ResourceErrorKind::Io,
            ResourceErrorPhase::ReceiveHeaders,
            "no response head arrived within the request's timeout",
        ));
    };
    let response =
        response(answered.map_err(|error| js_failure(ResourceErrorPhase::Connect, &error))?)?;
    let head = ResponseHead {
        url: Url::parse(&response.url()).unwrap_or_else(|_| request.url.clone()),
        status: response.status(),
        headers: collect_headers(&response.headers()),
    };
    let reader = response.body().map(|body| {
        body.get_reader()
            .unchecked_into::<ReadableStreamDefaultReader>()
    });
    Ok((
        head,
        BrowserStream {
            reader,
            _abort: abort,
        },
    ))
}

async fn fetch(request: &Request) -> Result<Response, Failure> {
    let (scope, js_request) = build(request, None)?;
    let response = response(
        JsFuture::from(scope.fetch_with_request(&js_request))
            .await
            .map_err(|error| js_failure(ResourceErrorPhase::Connect, &error))?,
    )?;
    let status = response.status();
    let headers = collect_headers(&response.headers());
    let url = Url::parse(&response.url()).unwrap_or_else(|_| request.url.clone());
    if !(200..300).contains(&status) {
        return Ok(Response {
            url,
            status,
            headers,
            body: Bytes::new(),
        });
    }
    let buffer = JsFuture::from(
        response
            .array_buffer()
            .map_err(|error| js_failure(ResourceErrorPhase::ReadBody, &error))?,
    )
    .await
    .map_err(|error| js_failure(ResourceErrorPhase::ReadBody, &error))?;
    let array = js_sys::Uint8Array::new(&buffer);
    if usize::try_from(array.length()).unwrap_or(usize::MAX) > request.max_body {
        return Err(Failure::new(
            ResourceErrorKind::ResponseTooLarge,
            ResourceErrorPhase::ReadBody,
            format!("the response exceeded {} bytes", request.max_body),
        ));
    }
    Ok(Response {
        url,
        status,
        headers,
        body: Bytes::from(array.to_vec()),
    })
}

fn collect_headers(headers: &Headers) -> HeaderMap {
    let mut map = HeaderMap::new();
    let Ok(iterator) = js_sys::try_iter(headers.entries().as_ref()) else {
        return map;
    };
    let Some(iterator) = iterator else {
        return map;
    };
    for entry in iterator.flatten() {
        let pair = js_sys::Array::from(&entry);
        let (Some(name), Some(value)) = (pair.get(0).as_string(), pair.get(1).as_string()) else {
            continue;
        };
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            map.append(name, value);
        }
    }
    map
}

fn js_failure(phase: ResourceErrorPhase, error: &wasm_bindgen::JsValue) -> Failure {
    let message = error
        .dyn_ref::<js_sys::Error>()
        .map(|error| String::from(error.message()))
        .or_else(|| error.as_string())
        .unwrap_or_else(|| format!("{error:?}"));
    let kind = match phase {
        ResourceErrorPhase::Connect => ResourceErrorKind::Connect,
        ResourceErrorPhase::ReadBody => ResourceErrorKind::ResponseBody,
        _ => ResourceErrorKind::Other,
    };
    Failure::new(kind, phase, message)
}
