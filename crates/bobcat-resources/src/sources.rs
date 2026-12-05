//! Active source loading owned by the fetcher, with concrete completion values.

use std::sync::{Arc, Mutex};

use bobcat_core::performance::Instant;
use bobcat_core::resource::{
    FetchOutcome, LoadedSource, ResourceErrorKind, ResourceErrorPhase, RetryAdvice,
    SourceCompletion, SourceRequest, StyleSheetSource,
};
use bobcat_core::{FontBlob, LynxViewError};
use http::HeaderMap;
use rustc_hash::FxHashMap;
use tokio::sync::watch;
use url::Url;
use vant::Platform;

use crate::{CachePolicy, Registered, Resources, SharedHandle, preprocess_fetched};

type SourceResult = Result<LoadedSource, LynxViewError>;
type CachedStyle = watch::Receiver<Option<SourceResult>>;

pub(crate) type StyleCache = FxHashMap<Url, CachedStyle>;

fn is_retryable_error(result: &SourceResult) -> bool {
    matches!(
        result,
        Err(LynxViewError::Resource(error)) if !matches!(error.retry, RetryAdvice::Never)
    )
}

#[derive(Clone)]
struct FetchSharedOutcome {
    size_bytes: Option<u64>,
    received: Instant,
    installed: Option<std::ops::Range<Instant>>,
}

impl FetchSharedOutcome {
    fn for_caller(&self, timed: bool, initiator: bool) -> FetchOutcome {
        if !timed {
            return FetchOutcome::default();
        }
        FetchOutcome {
            size_bytes: self.size_bytes,
            received: initiator.then_some(self.received),
            installed: initiator.then(|| self.installed.clone()).flatten(),
        }
    }
}

type FetchResult = Result<FetchSharedOutcome, LynxViewError>;
type PendingFetch = watch::Receiver<Option<FetchResult>>;

#[derive(Default)]
pub(crate) struct InFlightFetches(Mutex<FxHashMap<Url, PendingFetch>>);

impl InFlightFetches {
    fn cancel_if_unused(&self, url: &Url, sender: &watch::Sender<Option<FetchResult>>) -> bool {
        let mut entries = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let same = entries
            .get(url)
            .is_some_and(|rx| rx.same_channel(&sender.subscribe()));
        if same && sender.receiver_count() <= 1 {
            entries.remove(url);
            return true;
        }
        false
    }

    fn remove_if_same(&self, url: &Url, sender: &watch::Sender<Option<FetchResult>>) {
        let mut entries = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if entries
            .get(url)
            .is_some_and(|rx| rx.same_channel(&sender.subscribe()))
        {
            entries.remove(url);
        }
    }

    #[cfg(all(test, not(target_arch = "wasm32")))]
    fn is_empty(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SourceKind {
    StyleSheet,
    Script,
    Font,
    Fetch,
}

impl SourceKind {
    #[cfg(not(target_arch = "wasm32"))]
    fn body(self) -> crate::file_body::Body {
        match self {
            Self::Font => crate::file_body::Body::Mapped,
            Self::StyleSheet | Self::Script | Self::Fetch => crate::file_body::Body::Read,
        }
    }
}

enum Destination {
    Request(SourceCompletion),
    Cache(watch::Sender<Option<SourceResult>>),
}

impl Destination {
    fn is_cancelled(&self) -> bool {
        match self {
            Self::Request(completion) => completion.is_cancelled(),
            Self::Cache(sender) => sender.is_closed(),
        }
    }

    fn complete(self, result: SourceResult) {
        match self {
            Self::Request(completion) => completion.complete(result),
            Self::Cache(sender) => {
                let _ = sender.send(Some(result));
            }
        }
    }
}

enum LoadSink {
    Source(Destination),
    Fetch(watch::Sender<Option<FetchResult>>),
}

enum Prepared {
    Source(SourceResult),
    Fetch(FetchResult),
}

impl LoadSink {
    fn is_cancelled<P: Platform>(&self, shared: &SharedHandle<P>, url: &Url) -> bool {
        match self {
            Self::Source(destination) => destination.is_cancelled(),
            Self::Fetch(sender) => shared.in_flight_fetches.cancel_if_unused(url, sender),
        }
    }

    async fn finish<P: Platform>(self, shared: &SharedHandle<P>, url: &Url, prepared: Prepared) {
        match (self, prepared) {
            (Self::Source(destination), Prepared::Source(result)) => {
                destination.complete(preloaded(shared, result).await);
            }
            (Self::Fetch(sender), Prepared::Fetch(result)) => {
                shared.in_flight_fetches.remove_if_same(url, &sender);
                let _ = sender.send(Some(result));
            }
            _ => unreachable!("load sink kind always matches prepared result kind"),
        }
    }

    fn fail<P: Platform>(self, shared: &SharedHandle<P>, url: &Url, error: LynxViewError) {
        match self {
            Self::Source(destination) => destination.complete(Err(error)),
            Self::Fetch(sender) => {
                shared.in_flight_fetches.remove_if_same(url, &sender);
                let _ = sender.send(Some(Err(error)));
            }
        }
    }
}

pub(crate) fn preload<P: Platform>(resources: &Resources<P>, request: SourceRequest) {
    if let SourceRequest::StyleSheet(specifier) = request
        && let Ok(url) = resources
            .shared
            .transports
            .resolve(&specifier, resources.base_url().as_ref())
        && !matches!(
            resources.shared.transports.registry.get(&url),
            Some(Registered::StyleSheet(_))
        )
    {
        let _ = cached_style(resources, url);
    }
}

fn cached_style<P: Platform>(resources: &Resources<P>, url: Url) -> CachedStyle {
    let mut cache = resources.style_cache.borrow_mut();
    if let Some(response) = cache.get(&url) {
        let retryable = response.borrow().as_ref().is_some_and(is_retryable_error);
        if !retryable {
            return response.clone();
        }
    }
    let (sender, response) = watch::channel(None);
    cache.insert(url.clone(), response.clone());
    start(
        resources,
        url,
        SourceKind::StyleSheet,
        LoadSink::Source(Destination::Cache(sender)),
    );
    response
}

async fn answer_cached_style(mut response: CachedStyle, completion: SourceCompletion) {
    let result = response.wait_for(Option::is_some).await.map(|value| {
        value
            .as_ref()
            .expect("wait_for required a completed result")
            .clone()
    });
    if let Ok(result) = result {
        completion.complete(result);
    }
}

enum FetchLoad {
    AlreadyFetched(FetchOutcome),
    Pending {
        receiver: PendingFetch,
        initiator: bool,
    },
}

fn coalesced_fetch<P: Platform>(resources: &Resources<P>, url: Url, timed: bool) -> FetchLoad {
    let mut entries = resources
        .shared
        .in_flight_fetches
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(receiver) = entries.get(&url)
        && receiver.has_changed().is_ok()
    {
        return FetchLoad::Pending {
            receiver: receiver.clone(),
            initiator: false,
        };
    }
    if let Some(outcome) = resources.shared.fetches.outcome(&url, timed) {
        return FetchLoad::AlreadyFetched(outcome);
    }
    let (sender, receiver) = watch::channel(None);
    entries.insert(url.clone(), receiver.clone());
    drop(entries);
    start(resources, url, SourceKind::Fetch, LoadSink::Fetch(sender));
    FetchLoad::Pending {
        receiver,
        initiator: true,
    }
}

async fn answer_in_flight_fetch(
    mut receiver: PendingFetch,
    completion: SourceCompletion,
    timed: bool,
    initiator: bool,
) {
    let result = receiver.wait_for(Option::is_some).await.map(|value| {
        value
            .as_ref()
            .expect("wait_for required a completed result")
            .as_ref()
            .map(|outcome| LoadedSource::Fetched(outcome.for_caller(timed, initiator)))
            .map_err(Clone::clone)
    });
    if let Ok(result) = result {
        completion.complete(result);
    }
}

pub(crate) fn request<P: Platform>(
    resources: &Resources<P>,
    request: SourceRequest,
    completion: SourceCompletion,
) {
    if completion.is_cancelled() {
        return;
    }
    let (specifier, kind, timed) = match request {
        SourceRequest::StyleSheet(url) => (url, SourceKind::StyleSheet, false),
        SourceRequest::Module(url) => (url, SourceKind::Script, false),
        SourceRequest::Font { url } => (url, SourceKind::Font, false),
        SourceRequest::Fetch { url, timed } => (url, SourceKind::Fetch, timed),
    };
    let url = match resources
        .shared
        .transports
        .resolve(&specifier, resources.base_url().as_ref())
    {
        Ok(url) => url,
        Err(failure) => {
            completion.complete(Err(failure.into_error(Some(specifier.into())).into()));
            return;
        }
    };
    if let Some(answer) = registered_answer(&resources.shared, &url, kind) {
        completion.complete(answer);
        return;
    }
    match kind {
        SourceKind::StyleSheet => {
            let response = cached_style(resources, url);
            let answer = answer_cached_style(response, completion);
            #[cfg(not(target_arch = "wasm32"))]
            resources.executor.spawn(answer);
            #[cfg(target_arch = "wasm32")]
            wasm_bindgen_futures::spawn_local(answer);
        }
        SourceKind::Fetch => match coalesced_fetch(resources, url, timed) {
            FetchLoad::AlreadyFetched(outcome) => {
                completion.complete(Ok(LoadedSource::Fetched(outcome)));
            }
            FetchLoad::Pending {
                receiver,
                initiator,
            } => {
                let answer = answer_in_flight_fetch(receiver, completion, timed, initiator);
                #[cfg(not(target_arch = "wasm32"))]
                resources.executor.spawn(answer);
                #[cfg(target_arch = "wasm32")]
                wasm_bindgen_futures::spawn_local(answer);
            }
        },
        SourceKind::Script | SourceKind::Font => {
            start(
                resources,
                url,
                kind,
                LoadSink::Source(Destination::Request(completion)),
            );
        }
    }
}

fn start<P: Platform>(resources: &Resources<P>, url: Url, kind: SourceKind, sink: LoadSink) {
    #[cfg(not(target_arch = "wasm32"))]
    spawn(resources, url, kind, sink);
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(run(SharedHandle::clone(&resources.shared), url, kind, sink));
}

#[cfg(not(target_arch = "wasm32"))]
fn spawn<P: Platform>(resources: &Resources<P>, url: Url, kind: SourceKind, sink: LoadSink) {
    let shared = SharedHandle::clone(&resources.shared);
    let handle = resources.executor.handle();
    resources.executor.spawn(async move {
        if sink.is_cancelled(&shared, &url) {
            return;
        }
        if let Some(answer) = after_install(&shared, &url, kind).await {
            match answer {
                Ok(source) => {
                    sink.finish(&shared, &url, Prepared::Source(Ok(source)))
                        .await;
                }
                Err(error) => sink.fail(&shared, &url, error),
            }
            return;
        }
        let fetched = {
            let shared = SharedHandle::clone(&shared);
            let url = url.clone();
            crate::executor::blocking(&handle, "source load", move || {
                shared.fetch_job(&url, CachePolicy::Default, &HeaderMap::new(), kind.body())
            })
            .await
        };
        let fetched = match fetched {
            Ok(fetched) => fetched,
            Err(message) => {
                sink.fail(&shared, &url, panicked(&message, &url));
                return;
            }
        };
        let received = arrival(kind);
        if sink.is_cancelled(&shared, &url) {
            return;
        }
        let prepared = crate::executor::blocking(&handle, "source load", {
            let url = url.clone();
            let shared = SharedHandle::clone(&shared);
            move || prepare(fetched, &url, kind, received, &shared)
        })
        .await;
        match prepared {
            Ok(prepared) => sink.finish(&shared, &url, prepared).await,
            Err(message) => sink.fail(&shared, &url, panicked(&message, &url)),
        }
    });
}

#[cfg(not(target_arch = "wasm32"))]
fn panicked(message: &str, url: &Url) -> LynxViewError {
    vant::error::Failure::new(
        ResourceErrorKind::Unavailable,
        ResourceErrorPhase::ReadBody,
        message,
    )
    .into_error(Some(Arc::from(url.as_str())))
    .into()
}

#[cfg(target_arch = "wasm32")]
async fn run<P: Platform>(shared: SharedHandle<P>, url: Url, kind: SourceKind, sink: LoadSink) {
    if sink.is_cancelled(&shared, &url) {
        return;
    }
    if let Some(answer) = after_install(&shared, &url, kind).await {
        match answer {
            Ok(source) => {
                sink.finish(&shared, &url, Prepared::Source(Ok(source)))
                    .await;
            }
            Err(error) => sink.fail(&shared, &url, error),
        }
        return;
    }
    let fetched = shared
        .transports
        .fetch(&url, CachePolicy::Default, &HeaderMap::new())
        .await;
    let received = arrival(kind);
    if sink.is_cancelled(&shared, &url) {
        return;
    }
    let prepared = prepare(fetched, &url, kind, received, &shared);
    sink.finish(&shared, &url, prepared).await;
}

async fn preloaded<P: Platform>(shared: &SharedHandle<P>, prepared: SourceResult) -> SourceResult {
    let text = match &prepared {
        Ok(LoadedSource::Module { source, .. }) => Some(source.as_str()),
        _ => None,
    };
    if let (Some(code), Some(text)) = (&shared.code, text) {
        code.preload_async(text).await;
    }
    prepared
}

fn arrival(kind: SourceKind) -> Option<Instant> {
    (kind == SourceKind::Fetch).then(Instant::now)
}

async fn wait_for_install<P: Platform>(
    shared: &SharedHandle<P>,
    url: &Url,
) -> Result<(), LynxViewError> {
    if let Some(mut done) = shared.transports.installs.install_covering(url) {
        let ended = done
            .wait_for(Option::is_some)
            .await
            .map(|result| result.clone().expect("wait_for required a result"));
        let failure = |message: &str| {
            Err(vant::error::Failure::new(
                ResourceErrorKind::ResponseBody,
                ResourceErrorPhase::ReadBody,
                message,
            )
            .into_error(Some(Arc::from(url.as_str())))
            .into())
        };
        match ended {
            Ok(Ok(())) => {}
            Ok(Err(message)) => return failure(&message),
            Err(_) => return failure("the container install ended without an answer"),
        }
    }
    Ok(())
}

async fn after_install<P: Platform>(
    shared: &SharedHandle<P>,
    url: &Url,
    kind: SourceKind,
) -> Option<SourceResult> {
    if let Err(error) = wait_for_install(shared, url).await {
        return Some(Err(error));
    }
    registered_answer(shared, url, kind)
}

fn registered_answer<P: Platform>(
    shared: &SharedHandle<P>,
    url: &Url,
    kind: SourceKind,
) -> Option<SourceResult> {
    match (kind, shared.transports.registry.get(url)?) {
        (SourceKind::StyleSheet, Registered::StyleSheet(sheet)) => Some(Ok(
            LoadedSource::StyleSheet(StyleSheetSource::Preparsed(sheet)),
        )),
        (SourceKind::Script, Registered::ModuleBytecode(module)) => {
            Some(Ok(LoadedSource::ModuleBytecode {
                module,
                url: url.to_string(),
            }))
        }
        _ => None,
    }
}

fn prepare_fetch<P: Platform>(
    fetched: Result<crate::Fetched, vant::error::Failure>,
    url: &Url,
    received: Instant,
    shared: &SharedHandle<P>,
) -> FetchResult {
    let bytes = fetched
        .map_err(|failure| LynxViewError::from(failure.into_error(Some(Arc::from(url.as_str())))))?
        .bytes;
    let size_bytes = u64::try_from(bytes.len()).ok();
    let install_start = Instant::now();
    shared
        .install_container(url, &bytes)
        .map(|installed| {
            shared.fetches.remember(url, size_bytes);
            FetchSharedOutcome {
                size_bytes,
                received,
                installed: installed.then(|| install_start..Instant::now()),
            }
        })
        .map_err(|message| {
            vant::error::Failure::new(
                ResourceErrorKind::ResponseBody,
                ResourceErrorPhase::ReadBody,
                message,
            )
            .into_error(Some(Arc::from(url.as_str())))
            .into()
        })
}

fn prepare_source<P: Platform>(
    fetched: Result<crate::Fetched, vant::error::Failure>,
    url: &Url,
    kind: SourceKind,
    shared: &SharedHandle<P>,
) -> SourceResult {
    fetched
        .and_then(|fetched| preprocess_fetched(fetched, url))
        .map_err(|failure| LynxViewError::from(failure.into_error(Some(Arc::from(url.as_str())))))
        .and_then(|(fetched, processed)| {
            let url = fetched.url.to_string();
            if kind == SourceKind::Font {
                return Ok(LoadedSource::Font(FontBlob::new(processed.bytes)));
            }
            let style_sheet = kind == SourceKind::StyleSheet;
            let source = std::str::from_utf8(&processed.bytes)
                .map_err(|error| {
                    if style_sheet {
                        LynxViewError::InvalidStyleSheetEncoding {
                            url: url.clone(),
                            message: error.to_string(),
                        }
                    } else {
                        LynxViewError::InvalidScriptEncoding {
                            url: url.clone(),
                            message: error.to_string(),
                        }
                    }
                })?
                .to_owned();
            if style_sheet {
                return Ok(LoadedSource::StyleSheet(StyleSheetSource::Text(source)));
            }
            if let Some(code) = &shared.code {
                code.preload(&source);
            }
            Ok(LoadedSource::Module { source, url })
        })
}

fn prepare<P: Platform>(
    fetched: Result<crate::Fetched, vant::error::Failure>,
    url: &Url,
    kind: SourceKind,
    received: Option<Instant>,
    shared: &SharedHandle<P>,
) -> Prepared {
    if kind == SourceKind::Fetch {
        return Prepared::Fetch(prepare_fetch(
            fetched,
            url,
            received.unwrap_or_else(Instant::now),
            shared,
        ));
    }
    Prepared::Source(prepare_source(fetched, url, kind, shared))
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "sources_tests.rs"]
mod tests;
