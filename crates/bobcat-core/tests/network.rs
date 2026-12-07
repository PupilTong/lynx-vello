//! The public connection seam, `ResourceFetcher::connection`: a card's BTS
//! opens a `WebSocket` and an `EventSource` over a real group, and a fetcher
//! answers them on the embedder's thread inside `LynxView::pump`; with the
//! trait's default, both fail.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bobcat_core::network::{ConnectionId, ConnectionRequest, EventStreamEvents, SocketEvents};
use bobcat_core::resource::{
    LoadedSource, ResourceError, ResourceErrorKind, ResourceErrorPhase, ResourceFetcher,
    RetryAdvice, SourceCompletion, SourceRequest,
};
use bobcat_core::{
    DrawTarget, EngineEvent, LynxGroup, LynxView, NativeModule, NoWakeup, Painter, ScriptSource,
    StyleThreads, ViewSources,
};
use rustc_hash::FxHashMap;
use vant::event_stream::Event;
use vant::socket::{SocketClose, SocketSink};

const SCREEN: bobcat_core::ScreenMetrics =
    bobcat_core::ScreenMetrics::for_viewport(32.0, 24.0, 1.0);
const DEVICE: bobcat_core::DeviceSize = bobcat_core::DeviceSize::new(32.0, 24.0);

const MAIN_URL: &str = "app:///main.js";
const SOCKET_URL: &str = "app:///socket.js";
const STREAM_URL: &str = "app:///stream.js";
const UNSERVED_URL: &str = "app:///unserved.js";
const HOLD_URL: &str = "app:///hold.js";
const SHEET_URL: &str = "app:///missing.css";

const MAIN_ENTRY: &str = r"
globalThis.renderPage = function () {
  __AppendElement(__CreatePage('card', 0), __CreateView(0));
};
";

const SOCKET_ENTRY: &str = r"
import { console } from 'bobcat:bts-runtime';
const socket = new WebSocket('ws://echo.test/', 'echo');
const received = [];
socket.onopen = () => {
  socket.send('hello');
  socket.send(new Uint8Array([1, 2]));
};
socket.onmessage = event => {
  received.push(typeof event.data === 'string'
    ? event.data
    : Array.from(new Uint8Array(event.data)).join('+'));
  if (received.length === 2) socket.close(1000, 'done');
};
socket.onclose = event => console.log([
  'close', socket.protocol, received.join(','), event.code, event.reason, event.wasClean,
  socket.readyState, socket.bufferedAmount,
].join(' '));
";

const STREAM_ENTRY: &str = r"
import { console } from 'bobcat:bts-runtime';
const source = new EventSource('https://feed.test/events');
const seen = [];
source.onopen = () => seen.push('open ' + source.readyState);
source.onmessage = event => seen.push([event.type, event.data, event.lastEventId, event.origin].join(':'));
source.addEventListener('tick', event => {
  seen.push([event.type, event.data, event.lastEventId].join(':'));
  source.close();
  setTimeout(() => console.log(seen.join(' | ') + ' | ' + source.readyState), 0);
});
";

const UNSERVED_ENTRY: &str = r"
import { console } from 'bobcat:bts-runtime';
const order = [];
const socket = new WebSocket('ws://nowhere.test/');
socket.onopen = () => order.push('open');
socket.onerror = () => order.push('error ' + socket.readyState);
socket.onclose = event => {
  order.push('close ' + event.code + ' ' + event.wasClean + ' ' + socket.readyState);
  const source = new EventSource('https://nowhere.test/');
  source.onerror = () => console.log(order.join(' | ') + ' | error ' + source.readyState);
};
";

const HOLD_ENTRY: &str = r"
globalThis.socket = new WebSocket('ws://hold.test/');
";

fn source(specifier: &str) -> Option<String> {
    match specifier {
        MAIN_URL => Some(format!("{}{MAIN_ENTRY}", bobcat_core::MTS_CHUNK_PREAMBLE)),
        SOCKET_URL => Some(SOCKET_ENTRY.to_owned()),
        STREAM_URL => Some(STREAM_ENTRY.to_owned()),
        UNSERVED_URL => Some(UNSERVED_ENTRY.to_owned()),
        HOLD_URL => Some(HOLD_ENTRY.to_owned()),
        _ => None,
    }
}

fn serve(request: &SourceRequest, completion: SourceCompletion) {
    let specifier = match request {
        SourceRequest::Module(url)
        | SourceRequest::StyleSheet(url)
        | SourceRequest::Font { url }
        | SourceRequest::Fetch { url, .. } => url.clone(),
    };
    completion.complete(source(&specifier).map_or_else(
        || {
            Err(ResourceError {
                kind: ResourceErrorKind::NotFound,
                phase: ResourceErrorPhase::Resolve,
                locator: Some(Arc::from(specifier.as_str())),
                message: "this host serves four entries".into(),
                retry: RetryAdvice::Never,
            }
            .into())
        },
        |source| {
            Ok(LoadedSource::Module {
                source: source.into(),
                url: specifier.clone(),
            })
        },
    ));
}

struct Unserved;

macro_rules! no_images {
    ($fetcher:ty) => {
        impl bobcat_core::FrameImages for $fetcher {
            type PlatformFrame = std::convert::Infallible;

            fn describe(
                &self,
                _picture: &bobcat_core::PictureKey,
                _hint: bobcat_core::ImageSizeHint,
            ) -> Option<bobcat_core::FrameImage> {
                None
            }

            fn want(&self, _picture: &bobcat_core::PictureKey, _hint: bobcat_core::ImageSizeHint) {}

            fn retain(&self, _frame: &[bobcat_core::PictureKey]) {}
        }
    };
}

no_images!(Unserved);
no_images!(Echoing);
no_images!(FailingSheet);

impl ResourceFetcher for Unserved {
    fn request_source(&self, request: SourceRequest, completion: SourceCompletion) {
        serve(&request, completion);
    }
}

#[derive(Default)]
struct Echoing {
    sockets: RefCell<FxHashMap<ConnectionId, SocketEvents>>,
    streams: RefCell<FxHashMap<ConnectionId, EventStreamEvents>>,
    log: Rc<RefCell<Vec<String>>>,
}

impl ResourceFetcher for Echoing {
    fn request_source(&self, request: SourceRequest, completion: SourceCompletion) {
        serve(&request, completion);
    }

    fn connection(&self, request: ConnectionRequest) {
        match request {
            ConnectionRequest::OpenSocket {
                id,
                request,
                events,
            } => {
                self.log
                    .borrow_mut()
                    .push(format!("open {}", request.url()));
                events.opened(request.protocols().first().map_or("", String::as_str), "");
                self.sockets.borrow_mut().insert(id, events);
            }
            ConnectionRequest::SendSocket { id, message } => {
                if let Some(events) = self.sockets.borrow().get(&id) {
                    events.sent(message.len());
                    events.message(message);
                }
            }
            ConnectionRequest::CloseSocket { id, code, reason } => {
                if let Some(events) = self.sockets.borrow_mut().remove(&id) {
                    events.closed(SocketClose {
                        code: code.unwrap_or(1005),
                        reason,
                        was_clean: true,
                    });
                }
            }
            ConnectionRequest::OpenEventStream {
                id,
                request,
                events,
            } => {
                self.log
                    .borrow_mut()
                    .push(format!("stream {}", request.url));
                events.opened(&request.url);
                for (kind, data, last_event_id) in [
                    ("message", "one", ""),
                    ("tick", "two", "2"),
                    ("message", "after close", "3"),
                ] {
                    events.event(Event {
                        kind: kind.to_owned(),
                        data: data.to_owned(),
                        last_event_id: last_event_id.to_owned(),
                    });
                }
                self.streams.borrow_mut().insert(id, events);
            }
            ConnectionRequest::Release { id } => {
                self.log.borrow_mut().push("release".to_owned());
                self.sockets.borrow_mut().remove(&id);
                self.streams.borrow_mut().remove(&id);
            }
        }
    }
}

#[derive(Default)]
struct FailingSheet {
    sheet: RefCell<Option<SourceCompletion>>,
    sockets: RefCell<Vec<SocketEvents>>,
    log: Rc<RefCell<Vec<String>>>,
}

impl ResourceFetcher for FailingSheet {
    fn request_source(&self, request: SourceRequest, completion: SourceCompletion) {
        if matches!(request, SourceRequest::StyleSheet(_)) {
            *self.sheet.borrow_mut() = Some(completion);
        } else {
            serve(&request, completion);
        }
    }

    fn connection(&self, request: ConnectionRequest) {
        match request {
            ConnectionRequest::OpenSocket { events, .. } => {
                self.log.borrow_mut().push("open".to_owned());
                self.sockets.borrow_mut().push(events);
                if let Some(sheet) = self.sheet.borrow_mut().take() {
                    serve(&SourceRequest::StyleSheet(SHEET_URL.to_owned()), sheet);
                }
            }
            ConnectionRequest::Release { .. } => self.log.borrow_mut().push("release".to_owned()),
            _ => {}
        }
    }
}

async fn view<F: ResourceFetcher<PlatformFrame = std::convert::Infallible> + 'static>(
    group: &LynxGroup,
    fetcher: F,
    background: &str,
) -> (LynxView<F>, Painter) {
    view_with_sheets(group, fetcher, background, Vec::new()).await
}

async fn view_with_sheets<
    F: ResourceFetcher<PlatformFrame = std::convert::Infallible> + 'static,
>(
    group: &LynxGroup,
    fetcher: F,
    background: &str,
    style_sheets: Vec<String>,
) -> (LynxView<F>, Painter) {
    let mut sources = ViewSources::new("app:///", MAIN_URL, SCREEN, DEVICE, "en-US");
    sources.background_entry = Some(background.to_owned());
    sources.style_sheets = style_sheets;
    let view = group
        .create_lynx_view(
            32.0,
            24.0,
            1.0,
            move |_reports| fetcher,
            Vec::<Box<dyn NativeModule>>::new(),
            sources,
        )
        .expect("the view is built");
    let mut painter = Painter::new(DrawTarget::Offscreen, 32.0, 24.0, 1.0)
        .await
        .expect("the painter is built");
    painter.attach(&view).expect("a fresh view takes a painter");
    (view, painter)
}

fn first_bts_message<F: ResourceFetcher + 'static>(view: &mut LynxView<F>) -> String {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        for event in view.pump() {
            match event {
                EngineEvent::ConsoleMessage {
                    source: ScriptSource::Worker { url, .. },
                    message,
                    ..
                } if &*url == "bobcat:bts" => return message,
                EngineEvent::StartupFailed(error) => panic!("boot failed: {error}"),
                EngineEvent::WorkerThrew { error, .. }
                | EngineEvent::WorkerEnded { error, .. }
                | EngineEvent::ScriptRunError(error)
                | EngineEvent::Panicked(error) => {
                    panic!("the realm failed: {}", error.message)
                }
                _ => {}
            }
        }
        assert!(Instant::now() < deadline, "the BTS printed its result");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[tokio::test]
async fn a_fetcher_echoes_text_and_bytes_and_closes_cleanly() {
    let group = LynxGroup::new(Arc::new(NoWakeup), StyleThreads::Sequential)
        .await
        .expect("the group starts");
    let fetcher = Echoing::default();
    let log = Rc::clone(&fetcher.log);
    let (mut view, _painter) = view(&group, fetcher, SOCKET_URL).await;
    assert_eq!(
        first_bts_message(&mut view),
        "close echo hello,1+2 1000 done true 3 0"
    );
    assert_eq!(
        log.borrow().as_slice(),
        ["open ws://echo.test/", "release"],
        "the job that delivered the close released the connection before the event ran"
    );
}

#[tokio::test]
async fn an_event_source_dispatches_typed_events_and_ignores_them_after_close() {
    let group = LynxGroup::new(Arc::new(NoWakeup), StyleThreads::Sequential)
        .await
        .expect("the group starts");
    let fetcher = Echoing::default();
    let log = Rc::clone(&fetcher.log);
    let (mut view, _painter) = view(&group, fetcher, STREAM_URL).await;
    assert_eq!(
        first_bts_message(&mut view),
        "open 1 | message:one::https://feed.test | tick:two:2 | 2"
    );
    assert_eq!(
        log.borrow().as_slice(),
        ["stream https://feed.test/events", "release"],
        "close() released the stream, which the fetcher dropped"
    );
}

#[tokio::test]
async fn the_default_connection_fails_a_socket_and_a_stream() {
    let group = LynxGroup::new(Arc::new(NoWakeup), StyleThreads::Sequential)
        .await
        .expect("the group starts");
    let (mut view, _painter) = view(&group, Unserved, UNSERVED_URL).await;
    assert_eq!(
        first_bts_message(&mut view),
        "error 3 | close 1006 false 3 | error 2"
    );
}

#[tokio::test]
async fn a_failed_view_still_hands_the_fetcher_its_releases() {
    let group = LynxGroup::new(Arc::new(NoWakeup), StyleThreads::Sequential)
        .await
        .expect("the group starts");
    let fetcher = FailingSheet::default();
    let log = Rc::clone(&fetcher.log);
    let (mut view, _painter) =
        view_with_sheets(&group, fetcher, HOLD_URL, vec![SHEET_URL.to_owned()]).await;
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut failed = false;
    while !(failed && log.borrow().len() == 2) {
        for event in view.pump() {
            failed |= matches!(event, EngineEvent::StartupFailed(_));
        }
        assert!(
            Instant::now() < deadline,
            "the view failed ({failed}) and the fetcher saw {:?}",
            log.borrow()
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(
        log.borrow().as_slice(),
        ["open", "release"],
        "the socket opened before the sheet failed the view, and its release came after"
    );
}
