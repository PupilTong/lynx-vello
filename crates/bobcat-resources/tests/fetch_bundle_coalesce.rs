//! End-to-end regression tests for cross-thread `lynx.fetchBundle` coalescing
//! across MTS (`bobcat-main`) and BTS (`bobcat-workers`) over a delayed HTTP
//! transport.
#![cfg(not(target_arch = "wasm32"))]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bobcat_core::network::ConnectionRequest;
use bobcat_core::performance::{EntryTypes, LazyBundleEntry, PerformanceEntry};
use bobcat_core::resource::{ResourceFetcher, SourceCompletion, SourceRequest, StyleSheetProbe};
use bobcat_core::{
    DeviceSize, DocumentKind, DrawTarget, EngineEvent, EventRequester, FrameImage, FrameImages,
    ImageSizeHint, LynxGroup, Painter, PictureId, PictureKey, PlaybackRequest, ScreenMetrics,
    StyleThreads, TakenFrame, ViewSources,
};
use bobcat_resources::{NativeDecoder, Resources, ResourcesConfig, ViewResources};
use bobcat_source::web::{MAGIC_0, MAGIC_1, SectionLabel};
use bobcat_source::{BundleInstaller, mts_entry_source};
use bytes::Bytes;
use http::HeaderMap;
use url::Url;
use vant::error::Failure;
use vant::{Fetch, NoStore, Parts, Platform, Request, Response};

const SCREEN: ScreenMetrics = ScreenMetrics::for_viewport(32.0, 24.0, 1.0);
const DEVICE: DeviceSize = DeviceSize::new(32.0, 24.0);
const EXTERNAL_URL: &str = "https://cdn.test/external.web.bundle";

struct Wake(flume::Sender<()>);

impl EventRequester for Wake {
    fn request_event(&self) {
        let _ = self.0.send(());
    }
}

struct DelayedFetch {
    expected_url: String,
    bundle: Bytes,
    first_delay: Duration,
    requests: Arc<AtomicUsize>,
}

impl Fetch for DelayedFetch {
    type Stream = vant::NoStream;

    fn fetch_blocking(&self, request: &Request) -> Option<Result<Response, Failure>> {
        assert_eq!(request.url.as_str(), self.expected_url);
        let attempt = self.requests.fetch_add(1, Ordering::SeqCst);
        if attempt == 0 {
            std::thread::sleep(self.first_delay);
        }
        Some(Ok(Response {
            url: request.url.clone(),
            status: 200,
            headers: HeaderMap::new(),
            body: self.bundle.clone(),
        }))
    }

    fn owns_http_cache(&self) -> bool {
        true
    }
}

struct DelayedHttpPlatform {
    fetch: DelayedFetch,
}

impl Platform for DelayedHttpPlatform {
    type Fetch = DelayedFetch;
    type Store = NoStore;
    type AsyncStore = NoStore;
    type Decoder = NativeDecoder;
    type Media = vant::media::NoMedia;
    type Sockets = vant::NoSockets;

    fn into_parts(
        self,
    ) -> Parts<DelayedFetch, NoStore, NoStore, NativeDecoder, vant::media::NoMedia> {
        Parts {
            fetch: self.fetch,
            decoder: NativeDecoder,
            media: vant::media::NoMedia,
            sockets: vant::NoSockets,
            bytes: None,
            artifacts: None,
        }
    }
}

fn push_len_prefixed(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&u32::try_from(bytes.len()).unwrap().to_le_bytes());
    out.extend_from_slice(bytes);
}

fn encode_utf16_le(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() * 2);
    for unit in text.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

fn external_web_bundle() -> Bytes {
    let sections = serde_json::json!({
        "main-thread": {
            "type": "js",
            "content": "(function (snapshots) { snapshots.add('ExternalSnapshot'); })"
        },
        "background": {
            "type": "js",
            "content": "module.exports = { snapshotName: function () { return 'ExternalSnapshot'; } };"
        }
    })
    .to_string();
    let payload = encode_utf16_le(&sections);
    let mut bytes = Vec::new();
    for word in [MAGIC_0, MAGIC_1, 1] {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    bytes.extend_from_slice(&(SectionLabel::CustomSections as u32).to_le_bytes());
    push_len_prefixed(&mut bytes, &payload);
    Bytes::from(bytes)
}

fn pump_until_complete(
    view: &mut bobcat_core::LynxView<bobcat_resources::ViewResources<DelayedHttpPlatform>>,
    wake_rx: &flume::Receiver<()>,
) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut booted = false;
    let mut logged = Vec::new();
    let has = |logged: &[String], expected: &str| logged.iter().any(|line| line == expected);
    while !booted
        || !has(&logged, "bts-loaded:ExternalSnapshot")
        || !has(&logged, "mts-applied:ExternalSnapshot")
        || !has(&logged, "bts-ack:ok")
    {
        for event in view.pump() {
            match event {
                EngineEvent::ScriptFinished => booted = true,
                EngineEvent::ConsoleMessage { message, .. } => logged.push(message),
                EngineEvent::StartupFailed(error) => panic!("startup failed: {error}"),
                EngineEvent::ScriptRunError(error)
                | EngineEvent::ListenerFailed(error)
                | EngineEvent::TimerFailed(error)
                | EngineEvent::Panicked(error)
                | EngineEvent::WorkerThrew { error, .. }
                | EngineEvent::WorkerEnded { error, .. } => {
                    panic!(
                        "unexpected runtime error: {} (logged={logged:?})",
                        error.message
                    );
                }
                _ => {}
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for MTS+BTS external bundle completion; logged={logged:?}"
        );
        let _ = wake_rx.recv_timeout(Duration::from_millis(5));
    }
    logged
}

fn setup_delayed_resources(
    mts_source: &str,
    bts_source: &str,
) -> (Resources<DelayedHttpPlatform>, Arc<AtomicUsize>, usize) {
    let bundle = external_web_bundle();
    let bundle_len = bundle.len();
    let http_requests = Arc::new(AtomicUsize::new(0));
    let platform = DelayedHttpPlatform {
        fetch: DelayedFetch {
            expected_url: EXTERNAL_URL.to_owned(),
            bundle,
            first_delay: Duration::from_millis(200),
            requests: Arc::clone(&http_requests),
        },
    };
    let resources = Resources::with_platform(
        ResourcesConfig {
            base_url: Some(Url::parse("https://cdn.test/card/").unwrap()),
            log_to_stderr: false,
            container_installer: Some(Arc::new(BundleInstaller)),
            ..ResourcesConfig::default()
        },
        platform,
        Vec::new(),
        || {},
    );
    resources
        .register(
            "https://cdn.test/card/root.js",
            mts_entry_source(mts_source),
            Some("text/javascript"),
        )
        .unwrap();
    resources
        .register(
            "https://cdn.test/card/app-service.js",
            bts_source.to_owned(),
            Some("text/javascript"),
        )
        .unwrap();
    (resources, http_requests, bundle_len)
}

async fn run_cross_thread_external_bundle_case(mts_source: &str, bts_source: &str) {
    let (resources, http_requests, _) = setup_delayed_resources(mts_source, bts_source);
    let main_url = "https://cdn.test/card/root.js";
    let bts_url = "https://cdn.test/card/app-service.js";

    let (wake_tx, wake_rx) = flume::unbounded();
    let group = LynxGroup::new(Arc::new(Wake(wake_tx)), StyleThreads::Sequential)
        .await
        .expect("group starts");
    let mut sources = ViewSources::new("https://cdn.test/card/", main_url, SCREEN, DEVICE, "en-US");
    sources.background_entry = Some(bts_url.to_owned());
    let mut view = group
        .create_lynx_view(32.0, 24.0, 1.0, resources.builder(), Vec::new(), sources)
        .expect("view starts");
    let mut painter = Painter::new(DrawTarget::Offscreen, 32.0, 24.0, 1.0)
        .await
        .expect("offscreen painter starts");
    painter.attach(&view).expect("painter attaches");

    let logged = pump_until_complete(&mut view, &wake_rx);
    assert_eq!(
        http_requests.load(Ordering::SeqCst),
        1,
        "concurrent MTS and BTS fetchBundle calls must share one HTTP request"
    );
    assert!(logged.iter().any(|line| line == "mts-registered"));
    assert!(
        logged
            .iter()
            .any(|line| line == "bts-loaded:ExternalSnapshot")
    );
    assert!(
        logged
            .iter()
            .any(|line| line == "mts-applied:ExternalSnapshot")
    );
    assert!(logged.iter().any(|line| line == "bts-ack:ok"));
}

#[tokio::test]
async fn delayed_first_http_request_coalesces_across_mts_and_bts_without_snapshot_not_found() {
    let mts = r"
        globalThis.snapshots = new Set();
        globalThis.rLynxChange = function (patch) {
            const snapshotName = patch && patch.snapshot;
            if (!globalThis.snapshots.has(snapshotName)) {
                throw new Error('Snapshot not found: ' + snapshotName);
            }
            console.log('mts-applied:' + snapshotName);
            return 'ok';
        };
        lynx.fetchBundle('https://cdn.test/external.web.bundle', {}).then(function (info) {
            if (info.code !== 0) {
                throw new Error('MTS fetch failed: ' + info.error_msg);
            }
            const register = lynx.loadScript('main-thread', { bundleName: info.url });
            register(globalThis.snapshots);
            console.log('mts-registered');
        });
    ";
    let bts = r"
        import { lynx, console } from 'bobcat:bts-runtime';
        lynx.fetchBundle('https://cdn.test/external.web.bundle', {}).then(function (info) {
            if (info.code !== 0) {
                throw new Error('BTS fetch failed: ' + info.error_msg);
            }
            const mod = lynx.loadScript('background', { bundleName: info.url });
            const snapshot = mod.snapshotName();
            console.log('bts-loaded:' + snapshot);
            lynx.getNativeApp().callLepusMethod('rLynxChange', { snapshot }, function (res) {
                console.log('bts-ack:' + res);
            });
        });
    ";
    run_cross_thread_external_bundle_case(mts, bts).await;
}

#[tokio::test]
async fn delayed_first_http_request_from_bts_still_allows_mts_to_register_snapshot_first() {
    let mts = r"
        globalThis.snapshots = new Set();
        globalThis.rLynxChange = function (patch) {
            const snapshotName = patch && patch.snapshot;
            if (!globalThis.snapshots.has(snapshotName)) {
                throw new Error('Snapshot not found: ' + snapshotName);
            }
            console.log('mts-applied:' + snapshotName);
            return 'ok';
        };
        setTimeout(function () {
            lynx.fetchBundle('https://cdn.test/external.web.bundle', {}).then(function (info) {
                if (info.code !== 0) {
                    throw new Error('MTS fetch failed: ' + info.error_msg);
                }
                const register = lynx.loadScript('main-thread', { bundleName: info.url });
                register(globalThis.snapshots);
                console.log('mts-registered');
            });
        }, 20);
    ";
    let bts = r"
        import { lynx, console } from 'bobcat:bts-runtime';
        lynx.fetchBundle('https://cdn.test/external.web.bundle', {}).then(function (info) {
            if (info.code !== 0) {
                throw new Error('BTS fetch failed: ' + info.error_msg);
            }
            const mod = lynx.loadScript('background', { bundleName: info.url });
            const snapshot = mod.snapshotName();
            console.log('bts-loaded:' + snapshot);
            lynx.getNativeApp().callLepusMethod('rLynxChange', { snapshot }, function (res) {
                console.log('bts-ack:' + res);
            });
        });
    ";
    run_cross_thread_external_bundle_case(mts, bts).await;
}

struct ProbeDisabledFetcher(ViewResources<DelayedHttpPlatform>);

impl FrameImages for ProbeDisabledFetcher {
    type PlatformFrame = <ViewResources<DelayedHttpPlatform> as FrameImages>::PlatformFrame;

    fn describe(
        &self,
        picture: &PictureKey,
        hint: ImageSizeHint,
    ) -> Option<FrameImage<Self::PlatformFrame>> {
        self.0.describe(picture, hint)
    }

    fn take_frame(&self, picture: PictureId) -> Option<TakenFrame<Self::PlatformFrame>> {
        self.0.take_frame(picture)
    }

    fn want(&self, picture: &PictureKey, hint: ImageSizeHint) {
        self.0.want(picture, hint);
    }

    fn retain(&self, frame: &[PictureKey]) {
        self.0.retain(frame);
    }

    fn release(&self, pictures: &[PictureKey]) {
        self.0.release(pictures);
    }
}

impl ResourceFetcher for ProbeDisabledFetcher {
    fn request_source(&self, request: SourceRequest, completion: SourceCompletion) {
        self.0.request_source(request, completion);
    }

    fn preload_source(&self, request: SourceRequest) {
        self.0.preload_source(request);
    }

    fn request_image(&self, source: &str) {
        self.0.request_image(source);
    }

    fn request_document(&self, source: &str, bytes: Bytes, kind: DocumentKind) {
        self.0.request_document(source, bytes, kind);
    }

    fn request_playback(&self, request: PlaybackRequest) {
        self.0.request_playback(request);
    }

    fn service_images(&self) {
        self.0.service_images();
    }

    fn style_sheet_probe(&self) -> Option<StyleSheetProbe> {
        self.0.style_sheet_probe()
    }

    fn connection(&self, request: ConnectionRequest) {
        self.0.connection(request);
    }
}

fn pump_until_timed_entries(
    view: &mut bobcat_core::LynxView<ProbeDisabledFetcher>,
    wake_rx: &flume::Receiver<()>,
) -> Vec<LazyBundleEntry> {
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut booted = false;
    let mut logged = Vec::new();
    let mut entries: Vec<LazyBundleEntry> = Vec::new();
    let has = |logged: &[String], expected: &str| logged.iter().any(|line| line == expected);
    while !booted
        || !has(&logged, "mts-initiator-done")
        || !has(&logged, "bts-joiner-done")
        || !has(&logged, "mts-late-done")
        || entries.len() < 3
    {
        for event in view.pump() {
            match event {
                EngineEvent::ScriptFinished => booted = true,
                EngineEvent::ConsoleMessage { message, .. } => logged.push(message),
                EngineEvent::Performance(PerformanceEntry::LazyBundle(entry)) => {
                    entries.push(entry);
                }
                EngineEvent::StartupFailed(error) => panic!("startup failed: {error}"),
                EngineEvent::ScriptRunError(error)
                | EngineEvent::ListenerFailed(error)
                | EngineEvent::TimerFailed(error)
                | EngineEvent::Panicked(error)
                | EngineEvent::WorkerThrew { error, .. }
                | EngineEvent::WorkerEnded { error, .. } => {
                    panic!(
                        "unexpected runtime error: {} (logged={logged:?})",
                        error.message
                    );
                }
                _ => {}
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for timed coalesced entries; logged={logged:?}, entries={entries:?}"
        );
        let _ = wake_rx.recv_timeout(Duration::from_millis(5));
    }
    entries
}

#[tokio::test]
async fn timed_coalesced_fetches_report_transport_timestamps_only_to_initiator() {
    let mts = r"
        globalThis.startInitiator = function () {
            lynx.fetchBundle('https://cdn.test/external.web.bundle', {}).then(function (info) {
                if (info.code !== 0) {
                    throw new Error('MTS initiator fetch failed: ' + info.error_msg);
                }
                console.log('mts-initiator-done');
            });
            return 'started';
        };
        globalThis.runLateFetch = function () {
            lynx.fetchBundle('https://cdn.test/external.web.bundle', {}).then(function (info) {
                if (info.code !== 0) {
                    throw new Error('MTS late fetch failed: ' + info.error_msg);
                }
                console.log('mts-late-done');
            });
            return 'late-started';
        };
    ";
    let bts = r"
        import { lynx, console } from 'bobcat:bts-runtime';
        lynx.performance.createObserver(function () {}).observe(['resource']);
        lynx.getNativeApp().callLepusMethod('startInitiator', {}, function () {
            lynx.fetchBundle('https://cdn.test/external.web.bundle', {}).then(function (info) {
                if (info.code !== 0) {
                    throw new Error('BTS joiner fetch failed: ' + info.error_msg);
                }
                console.log('bts-joiner-done');
                lynx.getNativeApp().callLepusMethod('runLateFetch', {}, function (res) {
                    console.log('bts-late-ack:' + res);
                });
            });
        });
    ";
    let (resources, http_requests, bundle_len) = setup_delayed_resources(mts, bts);
    let (wake_tx, wake_rx) = flume::unbounded();
    let group = LynxGroup::new(Arc::new(Wake(wake_tx)), StyleThreads::Sequential)
        .await
        .expect("group starts");
    let mut sources = ViewSources::new(
        "https://cdn.test/card/",
        "https://cdn.test/card/root.js",
        SCREEN,
        DEVICE,
        "en-US",
    );
    sources.background_entry = Some("https://cdn.test/card/app-service.js".to_owned());
    let builder = resources.builder();
    let mut view = group
        .create_lynx_view(
            32.0,
            24.0,
            1.0,
            move |reports| ProbeDisabledFetcher(builder(reports)),
            Vec::new(),
            sources,
        )
        .expect("view starts");
    view.observe_performance(EntryTypes::RESOURCE);
    let mut painter = Painter::new(DrawTarget::Offscreen, 32.0, 24.0, 1.0)
        .await
        .expect("offscreen painter starts");
    painter.attach(&view).expect("painter attaches");

    let entries = pump_until_timed_entries(&mut view, &wake_rx);
    assert_eq!(http_requests.load(Ordering::SeqCst), 1);
    assert_eq!(entries.len(), 3);
    let (initiators, rest): (Vec<_>, Vec<_>) = entries
        .into_iter()
        .partition(|entry| entry.decode.is_some());
    assert_eq!(initiators.len(), 1);
    assert_eq!(rest.len(), 2);

    let initiator = &initiators[0];
    let initiator_decode = initiator.decode.as_ref().expect("initiator has decode");
    assert!(initiator.load_success);
    assert_eq!(initiator.size_bytes, Some(bundle_len as u64));
    assert!(initiator.require.start <= initiator.require.end);
    assert!(initiator.require.end <= initiator_decode.start);
    assert!(initiator_decode.start <= initiator_decode.end);

    for follower in &rest {
        assert!(follower.load_success);
        assert_eq!(follower.size_bytes, Some(bundle_len as u64));
        assert!(follower.decode.is_none());
        assert!(follower.require.start <= follower.require.end);
        assert!(follower.require.end >= initiator_decode.end);
    }
    assert!(
        rest.iter()
            .any(|entry| entry.require.start >= initiator_decode.end)
    );
}
