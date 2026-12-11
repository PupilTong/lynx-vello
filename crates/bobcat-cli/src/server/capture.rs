//! Bounded admission and the dedicated thread that owns Bobcat screenshot
//! capture.
//!
//! `LynxView` and `Painter` are both deliberately `!Send`: a view owns the
//! host's resource system and a painter owns the GPU target, and both stay on
//! the capture thread that constructed them, while the engine's Lynx-main
//! thread owns the document and realm. HTTP tasks therefore enqueue plain
//! request data and receive only an owned RGBA screenshot back.

use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, PoisonError, TryLockError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use bobcat_core::resource::ResourceFetcher;
use bobcat_core::{
    DeviceSize, DrawTarget, EngineError, EngineEvent, EventRequester, FrameWriter, ImageReports,
    LynxGroup, LynxView, Painter, ScreenMetrics, Screenshot, StyleThreads, ViewSources,
};
use bobcat_resources::{Resources, ResourcesConfig};
use bobcat_source::{DeferredPage, PageSource, ZipSource};
use tokio::sync::oneshot;
use url::Url;

use super::CaptureView;

#[derive(Default)]
struct CaptureWakeup(tokio::sync::Notify);

impl CaptureWakeup {
    async fn drain_pending(&self) {
        tokio::select! {
            biased;
            () = self.0.notified() => {}
            () = std::future::ready(()) => {}
        }
    }
}

impl EventRequester for CaptureWakeup {
    fn request_event(&self) {
        self.0.notify_one();
    }
}

const MAX_QUEUED_CAPTURES: usize = 8;
const FRAME_INTERVAL: Duration = Duration::from_nanos(16_666_667);
const FRAME_DEADLINE: Duration = Duration::from_secs(10);
const GROUP_IDLE_TIMEOUT: Duration = Duration::from_secs(2);
const DEVICE_PIXEL_RATIO: f32 = 1.0;

#[derive(Clone, Debug)]
pub(crate) enum CaptureInput {
    Bytes(Vec<u8>),
    Zip(Vec<u8>),
}

#[derive(Clone, Debug)]
pub(crate) struct CaptureRequest {
    pub(crate) input: CaptureInput,
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) screenshot_settle: Duration,
    pub(crate) timeout: Duration,
    pub(crate) url: Url,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum CaptureFailure {
    #[error("headless {operation} timed out after {timeout_ms} ms")]
    Timeout {
        operation: &'static str,
        timeout_ms: u128,
    },
    #[error("could not load input `{url}`: {source}")]
    Source {
        url: Url,
        #[source]
        source: Box<bobcat_source::SourceError>,
    },
    #[error("could not load ZIP input `{url}`: {source}")]
    Zip {
        url: Url,
        #[source]
        source: Box<bobcat_source::ZipSourceError>,
    },
    #[error("could not start input `{url}`: {source}")]
    StartView {
        url: Url,
        #[source]
        source: Box<bobcat_core::LynxViewError>,
    },
    #[error("could not render input `{url}`: {source}")]
    Render {
        url: Url,
        #[source]
        source: Box<bobcat_core::EngineError>,
    },
    #[error("could not run input `{url}`: {message}")]
    Script { url: Url, message: String },
}

impl CaptureFailure {
    fn timeout(operation: &'static str, timeout: Duration) -> Self {
        Self::Timeout {
            operation,
            timeout_ms: timeout.as_millis(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum CaptureQueueError {
    #[error("The Bobcat capture queue is full; retry the request later.")]
    QueueFull,
    #[error("The Bobcat headless worker is unavailable.")]
    Unavailable,
    #[error("The Bobcat headless worker is shutting down.")]
    ShuttingDown,
    #[error("The Bobcat headless worker stopped before returning a result.")]
    Stopped,
}

#[derive(Debug, thiserror::Error)]
#[error("Bobcat headless worker panicked")]
pub(crate) struct WorkerPanicked;

pub(crate) struct CaptureJob {
    pub(crate) request: CaptureRequest,
    pub(crate) response: oneshot::Sender<Result<Screenshot, CaptureFailure>>,
}

pub(crate) struct CaptureExecutor {
    failure_receiver: Mutex<Option<oneshot::Receiver<()>>>,
    healthy: Arc<AtomicBool>,
    jobs: Arc<Mutex<Receiver<CaptureJob>>>,
    sender: Arc<Mutex<Option<SyncSender<CaptureJob>>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl CaptureExecutor {
    #[cfg(test)]
    pub(crate) fn new(
        mut create_modules: impl FnMut() -> Vec<Box<dyn bobcat_core::NativeModule>> + Send + 'static,
    ) -> io::Result<Self> {
        Self::with_view_factory(move |resources, _| CaptureView {
            before_capture: None,
            resources: move |reports| resources.for_view(reports),
            native_modules: create_modules(),
        })
    }

    pub(crate) fn with_view_factory<B, F>(
        create_view: impl FnMut(Resources, &mut ViewSources) -> CaptureView<B> + Send + 'static,
    ) -> io::Result<Self>
    where
        B: FnOnce(ImageReports) -> F,
        F: ResourceFetcher + 'static,
    {
        Self::with_worker_main(move |jobs| run_capture_worker(jobs, create_view))
    }

    pub(crate) fn with_worker_main<F>(worker_main: F) -> io::Result<Self>
    where
        F: FnOnce(&Mutex<Receiver<CaptureJob>>) + Send + 'static,
    {
        Self::start(worker_main)
    }

    fn start<F>(worker_main: F) -> io::Result<Self>
    where
        F: FnOnce(&Mutex<Receiver<CaptureJob>>) + Send + 'static,
    {
        let (sender, receiver) = mpsc::sync_channel(MAX_QUEUED_CAPTURES);
        let receiver = Arc::new(Mutex::new(receiver));
        let sender = Arc::new(Mutex::new(Some(sender)));
        let (failure_sender, failure_receiver) = oneshot::channel();
        let healthy = Arc::new(AtomicBool::new(true));

        let worker_receiver = Arc::clone(&receiver);
        let panic_receiver = Arc::clone(&receiver);
        let worker_healthy = Arc::clone(&healthy);
        let worker_sender = Arc::clone(&sender);
        let worker = thread::Builder::new()
            .name("bobcat-server-headless".to_owned())
            .spawn(move || {
                let result = catch_unwind(AssertUnwindSafe(|| worker_main(&worker_receiver)));
                if let Err(payload) = result {
                    worker_healthy.store(false, Ordering::Release);
                    close_and_discard_queue(&worker_sender, &panic_receiver);
                    let _ = failure_sender.send(());
                    resume_unwind(payload);
                }
            })?;

        Ok(Self {
            failure_receiver: Mutex::new(Some(failure_receiver)),
            healthy,
            jobs: receiver,
            sender,
            worker: Mutex::new(Some(worker)),
        })
    }

    pub(crate) fn take_failure_receiver(&self) -> Result<oneshot::Receiver<()>, CaptureQueueError> {
        if !self.is_healthy() {
            return Err(CaptureQueueError::Unavailable);
        }
        self.failure_receiver
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .ok_or(CaptureQueueError::Unavailable)
    }

    pub(crate) fn is_healthy(&self) -> bool {
        self.healthy.load(Ordering::Acquire)
    }

    pub(crate) fn submit(
        &self,
        request: CaptureRequest,
    ) -> Result<oneshot::Receiver<Result<Screenshot, CaptureFailure>>, CaptureQueueError> {
        let (response, response_receiver) = oneshot::channel();
        let job = CaptureJob { request, response };
        let sender = self.sender.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(sender) = sender.as_ref() else {
            return Err(CaptureQueueError::ShuttingDown);
        };
        match sender.try_send(job) {
            Ok(()) => Ok(response_receiver),
            Err(TrySendError::Full(job)) => {
                self.retry_after_dropping_cancelled(sender, job)?;
                Ok(response_receiver)
            }
            Err(TrySendError::Disconnected(_)) => Err(CaptureQueueError::Unavailable),
        }
    }

    fn retry_after_dropping_cancelled(
        &self,
        sender: &SyncSender<CaptureJob>,
        job: CaptureJob,
    ) -> Result<(), CaptureQueueError> {
        let jobs = match self.jobs.try_lock() {
            Ok(jobs) => jobs,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return Err(CaptureQueueError::QueueFull),
        };
        let mut live_jobs = Vec::new();
        while let Ok(queued) = jobs.try_recv() {
            if !queued.response.is_closed() {
                live_jobs.push(queued);
            }
        }
        for queued in live_jobs {
            let requeued = sender.try_send(queued);
            assert!(
                requeued.is_ok(),
                "requeuing a drained live capture cannot exceed capacity"
            );
        }
        match sender.try_send(job) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err(CaptureQueueError::QueueFull),
            Err(TrySendError::Disconnected(_)) => Err(CaptureQueueError::Unavailable),
        }
    }

    pub(crate) async fn capture(
        &self,
        request: CaptureRequest,
    ) -> Result<Result<Screenshot, CaptureFailure>, CaptureQueueError> {
        self.submit(request)?
            .await
            .map_err(|_| CaptureQueueError::Stopped)
    }

    pub(crate) fn shutdown(&self) -> Result<(), WorkerPanicked> {
        self.healthy.store(false, Ordering::Release);
        let sender = self
            .sender
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        drop(sender);
        let worker = self
            .worker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(worker) = worker {
            worker.join().map_err(|_| WorkerPanicked)?;
        }
        Ok(())
    }
}

impl Drop for CaptureExecutor {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

fn close_and_discard_queue(
    sender: &Mutex<Option<SyncSender<CaptureJob>>>,
    jobs: &Mutex<Receiver<CaptureJob>>,
) {
    let sender = sender.lock().unwrap_or_else(PoisonError::into_inner).take();
    drop(sender);
    let jobs = jobs.lock().unwrap_or_else(PoisonError::into_inner);
    while jobs.try_recv().is_ok() {}
}

fn run_capture_worker<B, F>(
    jobs: &Mutex<Receiver<CaptureJob>>,
    mut create_view: impl FnMut(Resources, &mut ViewSources) -> CaptureView<B>,
) where
    B: FnOnce(ImageReports) -> F,
    F: ResourceFetcher + 'static,
{
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("the Bobcat capture runtime must initialize");
    let mut state = WarmCaptureState::default();

    loop {
        let job = {
            let jobs = jobs.lock().unwrap_or_else(PoisonError::into_inner);
            jobs.recv()
        };
        let Ok(job) = job else { return };
        if job.response.is_closed() {
            continue;
        }
        let result = runtime.block_on(capture_page(&job.request, &mut create_view, &mut state));
        let _ = job.response.send(result);
    }
}

struct WarmGroup {
    group: LynxGroup,
    wakeup: Arc<CaptureWakeup>,
}

struct WarmCaptureState<P: FrameWriter + 'static> {
    painter: Option<Painter<P>>,
    group: Option<WarmGroup>,
}

impl<P: FrameWriter + 'static> Default for WarmCaptureState<P> {
    fn default() -> Self {
        Self {
            painter: None,
            group: None,
        }
    }
}

impl<P: FrameWriter + 'static> WarmCaptureState<P> {
    async fn acquire_group(
        &mut self,
        startup_deadline: tokio::time::Instant,
        timeout: Duration,
        url: &Url,
    ) -> Result<&WarmGroup, CaptureFailure> {
        if let Some(warm) = self.group.as_ref() {
            let idle_deadline =
                startup_deadline.min(tokio::time::Instant::now() + GROUP_IDLE_TIMEOUT);
            match tokio::time::timeout_at(idle_deadline, warm.group.wait_idle()).await {
                Ok(true) => {
                    warm.wakeup.drain_pending().await;
                }
                Ok(false) => {
                    self.group = None;
                }
                Err(_) => {
                    self.group = None;
                    if tokio::time::Instant::now() >= startup_deadline {
                        return Err(CaptureFailure::timeout("page startup", timeout));
                    }
                }
            }
        }
        if self.group.is_none() {
            let wakeup = Arc::new(CaptureWakeup::default());
            let group = tokio::time::timeout_at(
                startup_deadline,
                LynxGroup::new(Arc::clone(&wakeup), StyleThreads::Auto),
            )
            .await
            .map_err(|_| CaptureFailure::timeout("page startup", timeout))?
            .map_err(|source| CaptureFailure::StartView {
                url: url.clone(),
                source: Box::new(source),
            })?;
            self.group = Some(WarmGroup { group, wakeup });
        }
        Ok(self.group.as_ref().expect("group was initialized"))
    }
}

struct AttachedSession<'a, F: ResourceFetcher + 'static> {
    painter: &'a mut Option<Painter<F::PlatformFrame>>,
    view: Option<LynxView<F>>,
    group: &'a mut Option<WarmGroup>,
    keep_group: bool,
    worker_ended: bool,
    painter_failed: bool,
}

impl<F: ResourceFetcher + 'static> Drop for AttachedSession<'_, F> {
    fn drop(&mut self) {
        if let Some(painter) = self.painter.as_mut() {
            painter.detach();
            if self.painter_failed || painter.has_failed() {
                *self.painter = None;
            }
        }
        drop(self.view.take());
        if !self.keep_group {
            *self.group = None;
        }
    }
}

impl<F: ResourceFetcher + 'static> AttachedSession<'_, F> {
    fn painter_mut(&mut self) -> &mut Painter<F::PlatformFrame> {
        self.painter
            .as_mut()
            .expect("session holds an attached painter")
    }

    fn check_events(&mut self, url: &Url) -> Result<bool, CaptureFailure> {
        let status = check_events(
            self.view.as_mut().expect("session holds an active view"),
            url,
        )?;
        self.worker_ended |= status.worker_ended;
        Ok(status.finished)
    }

    async fn await_host(
        &mut self,
        before_capture: super::BeforeCapture,
        wakeup: &CaptureWakeup,
        request: &CaptureRequest,
    ) -> Result<(), CaptureFailure> {
        let mut ready = before_capture();
        tokio::time::timeout(request.timeout, async {
            loop {
                self.check_events(&request.url)?;
                tokio::select! {
                    () = &mut ready => break Ok::<_, CaptureFailure>(()),
                    () = wakeup.0.notified() => {}
                }
            }
        })
        .await
        .map_err(|_| CaptureFailure::timeout("host resources", request.timeout))?
    }

    async fn settle(
        &mut self,
        wakeup: &CaptureWakeup,
        url: &Url,
        mut remaining: Duration,
    ) -> Result<(), CaptureFailure> {
        while !remaining.is_zero() {
            let step = FRAME_INTERVAL.min(remaining);
            tokio::time::sleep(step).await;
            self.frame(wakeup, url, false).await?;
            self.check_events(url)?;
            remaining = remaining.saturating_sub(step);
        }
        Ok(())
    }

    async fn frame(
        &mut self,
        wakeup: &CaptureWakeup,
        url: &Url,
        force: bool,
    ) -> Result<(), CaptureFailure> {
        let posted = match self.painter_mut().post_frame() {
            Ok(posted) => posted,
            Err(source) => {
                self.painter_failed = true;
                return Err(CaptureFailure::Render {
                    url: url.clone(),
                    source: Box::new(source),
                });
            }
        };
        let deadline = tokio::time::Instant::now() + FRAME_DEADLINE;
        loop {
            self.check_events(url)?;
            if self.painter_mut().frame_serviced(&posted) {
                break;
            }
            if tokio::time::timeout_at(deadline, wakeup.0.notified())
                .await
                .is_err()
            {
                break;
            }
        }
        if let Err(source) = self.painter_mut().draw_posted(posted, force) {
            self.painter_failed = true;
            return Err(CaptureFailure::Render {
                url: url.clone(),
                source: Box::new(source),
            });
        }
        Ok(())
    }

    async fn pictures(&mut self, wakeup: &CaptureWakeup, url: &Url) -> Result<(), CaptureFailure> {
        let deadline = tokio::time::Instant::now() + FRAME_DEADLINE;
        loop {
            self.check_events(url)?;
            if !self.painter_mut().awaits_pictures() {
                return Ok(());
            }
            if tokio::time::timeout_at(deadline, wakeup.0.notified())
                .await
                .is_err()
            {
                return Ok(());
            }
        }
    }

    fn capture(&mut self, url: &Url) -> Result<Screenshot, CaptureFailure> {
        self.painter_mut().capture().map_err(|source| {
            self.painter_failed = true;
            CaptureFailure::Render {
                url: url.clone(),
                source: Box::new(source),
            }
        })
    }
}

fn prepare_source(
    request: &CaptureRequest,
) -> Result<(DeferredPage, Option<ZipSource>), CaptureFailure> {
    let mut archive = None;
    let page = match &request.input {
        CaptureInput::Bytes(bytes) => PageSource::defer(&request.url, bytes.clone()),
        CaptureInput::Zip(bytes) => {
            let zip = ZipSource::from_bytes(bytes).map_err(|source| CaptureFailure::Zip {
                url: request.url.clone(),
                source: Box::new(source),
            })?;
            let page = zip
                .page(&request.url)
                .map_err(|source| CaptureFailure::Zip {
                    url: request.url.clone(),
                    source: Box::new(source),
                })?;
            archive = Some(zip);
            Ok(page.into())
        }
    }
    .map_err(|source| CaptureFailure::Source {
        url: request.url.clone(),
        source: Box::new(source),
    })?;
    Ok((page, archive))
}

async fn attach_painter<F>(
    session: &mut AttachedSession<'_, F>,
    request: &CaptureRequest,
    startup_deadline: tokio::time::Instant,
) -> Result<(), CaptureFailure>
where
    F: ResourceFetcher + 'static,
{
    let width = f32::from(request.width);
    let height = f32::from(request.height);
    if let Some(painter) = session.painter.as_mut() {
        if let Err(error) = painter.resize(width, height, DEVICE_PIXEL_RATIO) {
            session.painter_failed = true;
            return Err(CaptureFailure::StartView {
                url: request.url.clone(),
                source: Box::new(error.into()),
            });
        }
    } else {
        let painter = tokio::time::timeout_at(
            startup_deadline,
            Painter::with_platform_frames(DrawTarget::Offscreen, width, height, DEVICE_PIXEL_RATIO),
        )
        .await
        .map_err(|_| CaptureFailure::timeout("page startup", request.timeout))?
        .map_err(|source| CaptureFailure::StartView {
            url: request.url.clone(),
            source: Box::new(source.into()),
        })?;
        *session.painter = Some(painter);
    }

    let view_ref = session.view.as_ref().expect("session holds an active view");
    let attach_result = session
        .painter
        .as_mut()
        .expect("session holds a painter")
        .attach(view_ref);
    if let Err(error) = attach_result {
        session.painter_failed = true;
        return Err(CaptureFailure::StartView {
            url: request.url.clone(),
            source: Box::new(error.into()),
        });
    }
    Ok(())
}

fn prepare_view_resources(
    request: &CaptureRequest,
    page: &DeferredPage,
    archive: Option<ZipSource>,
    wakeup: &Arc<CaptureWakeup>,
) -> Result<(Resources, ViewSources), CaptureFailure> {
    let resources = Resources::new(resources_config(page, request.timeout), {
        let wakeup = Arc::clone(wakeup);
        move || wakeup.request_event()
    });
    if let Some(archive) = archive {
        archive
            .register_with(&resources, &request.url)
            .map_err(|source| CaptureFailure::Zip {
                url: request.url.clone(),
                source: Box::new(source),
            })?;
    }
    page.register_in_background(&resources);
    for note in resources.take_notes() {
        eprintln!("bobcat-server: warning: {note}");
    }
    let sources = page.view_sources(
        ScreenMetrics::for_viewport(
            f32::from(request.width),
            f32::from(request.height),
            DEVICE_PIXEL_RATIO,
        ),
        DeviceSize::new(f32::from(request.width), f32::from(request.height)),
        "en-US",
    );
    Ok((resources, sources))
}

async fn capture_page<B, F>(
    request: &CaptureRequest,
    create_view: &mut impl FnMut(Resources, &mut ViewSources) -> CaptureView<B>,
    state: &mut WarmCaptureState<F::PlatformFrame>,
) -> Result<Screenshot, CaptureFailure>
where
    B: FnOnce(ImageReports) -> F,
    F: ResourceFetcher + 'static,
{
    let (page, archive) = prepare_source(request)?;
    let startup_deadline = tokio::time::Instant::now() + request.timeout;
    let wakeup = {
        let warm_group = state
            .acquire_group(startup_deadline, request.timeout, &request.url)
            .await?;
        Arc::clone(&warm_group.wakeup)
    };
    let (resources, mut sources) = prepare_view_resources(request, &page, archive, &wakeup)?;
    drop(page);

    let host = create_view(resources, &mut sources);
    let view = state
        .group
        .as_ref()
        .expect("group was acquired")
        .group
        .create_lynx_view(
            f32::from(request.width),
            f32::from(request.height),
            DEVICE_PIXEL_RATIO,
            host.resources,
            host.native_modules,
            sources,
        )
        .map_err(|source| {
            if matches!(
                source,
                bobcat_core::LynxViewError::Engine(EngineError::Thread { .. })
            ) {
                state.group = None;
            }
            CaptureFailure::StartView {
                url: request.url.clone(),
                source: Box::new(source),
            }
        })?;
    let before_capture = host.before_capture;

    if state.painter.as_ref().is_some_and(Painter::has_failed) {
        state.painter = None;
    }
    let mut session = AttachedSession {
        painter: &mut state.painter,
        view: Some(view),
        group: &mut state.group,
        keep_group: false,
        worker_ended: false,
        painter_failed: false,
    };

    attach_painter::<F>(&mut session, request, startup_deadline).await?;

    tokio::time::timeout_at(startup_deadline, async {
        loop {
            if session.check_events(&request.url)? {
                return Ok::<_, CaptureFailure>(());
            }
            wakeup.0.notified().await;
        }
    })
    .await
    .map_err(|_| CaptureFailure::timeout("page startup", request.timeout))??;

    session.frame(&wakeup, &request.url, true).await?;
    session.check_events(&request.url)?;

    session
        .settle(&wakeup, &request.url, request.screenshot_settle)
        .await?;

    if let Some(before_capture) = before_capture {
        session.await_host(before_capture, &wakeup, request).await?;
        session.frame(&wakeup, &request.url, true).await?;
    }

    session.pictures(&wakeup, &request.url).await?;
    let screenshot = session.capture(&request.url)?;
    session.check_events(&request.url)?;
    session.keep_group = !session.worker_ended;
    Ok(screenshot)
}

fn resources_config(page: &DeferredPage, timeout: Duration) -> ResourcesConfig {
    ResourcesConfig {
        base_url: Some(page.input_url().clone()),
        request_timeout: timeout,
        container_installer: Some(std::sync::Arc::new(bobcat_source::BundleInstaller)),
        ..ResourcesConfig::default()
    }
}

struct EventStatus {
    finished: bool,
    worker_ended: bool,
}

fn check_events<F: ResourceFetcher + 'static>(
    view: &mut LynxView<F>,
    url: &Url,
) -> Result<EventStatus, CaptureFailure> {
    let mut status = EventStatus {
        finished: false,
        worker_ended: false,
    };
    for event in view.pump() {
        match event {
            event if event.is_fatal() => return Err(fatal_failure(event, url)),
            EngineEvent::ScriptFinished => status.finished = true,
            EngineEvent::ScriptRunError(error) => {
                eprintln!("bobcat-server: script failed: {error}");
            }
            EngineEvent::ListenerFailed(error) => {
                eprintln!("bobcat-server: event listener failed: {error}");
            }
            EngineEvent::TimerFailed(error) => {
                eprintln!("bobcat-server: timer callback failed: {error}");
            }
            EngineEvent::WorkerThrew { source, error } => {
                eprintln!("bobcat-server: [{source}] worker threw: {error}");
            }
            EngineEvent::WorkerEnded { source, error } => {
                status.worker_ended = true;
                eprintln!("bobcat-server: [{source}] worker ended: {error}");
            }
            EngineEvent::ScriptReported {
                source,
                level,
                message,
            }
            | EngineEvent::ConsoleMessage {
                source,
                level,
                message,
            } => {
                eprintln!("bobcat-server: [{source}] [{level}] {message}");
            }
            _ => eprintln!("bobcat-server: ignored an unknown engine event"),
        }
    }
    Ok(status)
}

fn fatal_failure(event: EngineEvent, url: &Url) -> CaptureFailure {
    match event {
        EngineEvent::StartupFailed(source) => CaptureFailure::StartView {
            url: url.clone(),
            source: Box::new(source),
        },
        EngineEvent::Panicked(error) => CaptureFailure::Script {
            url: url.clone(),
            message: error.to_string(),
        },
        event => CaptureFailure::Script {
            url: url.clone(),
            message: format!("{event:?}"),
        },
    }
}

#[cfg(test)]
#[path = "../../../../packages/reactlynx-test-fixtures/fixtures.rs"]
mod fixtures;

#[cfg(test)]
mod tests {
    use std::sync::mpsc::Sender;

    use super::*;

    struct BlockedExecutor {
        executor: CaptureExecutor,
        release: Option<Sender<()>>,
    }

    impl BlockedExecutor {
        fn new() -> Self {
            let (release, released) = mpsc::channel();
            let executor = CaptureExecutor::with_worker_main(move |_jobs| {
                let _ = released.recv();
            })
            .expect("start blocked worker");
            Self {
                executor,
                release: Some(release),
            }
        }

        fn release_and_shutdown(mut self) {
            let release = self.release.take().expect("worker is still blocked");
            let _ = release.send(());
            self.executor.shutdown().expect("stop worker");
        }
    }

    impl Drop for BlockedExecutor {
        fn drop(&mut self) {
            if let Some(release) = self.release.take() {
                let _ = release.send(());
            }
        }
    }

    fn request() -> CaptureRequest {
        CaptureRequest {
            input: CaptureInput::Bytes(Vec::new()),
            width: 800,
            height: 600,
            screenshot_settle: Duration::ZERO,
            timeout: Duration::from_secs(1),
            url: Url::parse("file:///tmp/card.web.bundle").unwrap(),
        }
    }

    #[test]
    fn a_full_queue_is_reported_instead_of_blocking() {
        let blocked = BlockedExecutor::new();

        let accepted = (0..MAX_QUEUED_CAPTURES)
            .map(|_| {
                blocked
                    .executor
                    .submit(request())
                    .expect("queue accepts request")
            })
            .collect::<Vec<_>>();
        assert!(matches!(
            blocked.executor.submit(request()),
            Err(CaptureQueueError::QueueFull)
        ));
        drop(accepted);
        blocked.release_and_shutdown();
    }

    #[test]
    fn cancelled_jobs_release_queue_capacity() {
        let blocked = BlockedExecutor::new();

        let cancelled = (0..MAX_QUEUED_CAPTURES)
            .map(|_| blocked.executor.submit(request()).expect("fill queue"))
            .collect::<Vec<_>>();
        drop(cancelled);
        let replacement = blocked
            .executor
            .submit(request())
            .expect("cancelled requests release capacity");
        drop(replacement);
        blocked.release_and_shutdown();
    }

    #[tokio::test]
    async fn shutdown_stops_admission() {
        let executor =
            CaptureExecutor::with_worker_main(|_jobs| {}).expect("start short-lived worker");
        executor.shutdown().expect("join worker");
        let error = executor
            .capture(request())
            .await
            .expect_err("shutdown rejects a request");
        assert!(matches!(error, CaptureQueueError::ShuttingDown));
    }

    #[tokio::test]
    async fn each_capture_invokes_its_own_native_module() {
        use std::rc::Rc;

        struct Probe {
            instance: Rc<u32>,
            calls: Sender<u32>,
        }

        impl bobcat_core::NativeModule for Probe {
            fn name(&self) -> &'static str {
                "Probe"
            }

            fn methods(&self) -> Vec<String> {
                vec!["record".to_owned()]
            }

            fn invoke(&self, _: bobcat_core::ModuleCall) {
                self.calls.send(*self.instance).unwrap();
            }
        }

        let (calls, recorded) = mpsc::channel();
        let mut count = 0;
        let executor = CaptureExecutor::new(move || {
            count += 1;
            vec![Box::new(Probe {
                instance: Rc::new(count),
                calls: calls.clone(),
            })]
        })
        .unwrap();
        let xml = br#"<lynx engine-version="4.2">
            <script thread="main">
                const modules = import('bobcat:native-modules');
                globalThis.renderPage = function () {
                    modules.then(({ callNativeModule }) =>
                        callNativeModule('Probe', 'record', []));
                    const page = __CreatePage('0', 0);
                    __FlushElementTree(page);
                };
            </script>
        </lynx>"#;
        for expected in [1, 2] {
            executor
                .capture(CaptureRequest {
                    input: CaptureInput::Bytes(xml.to_vec()),
                    url: Url::parse("file:///probe.lynxml").unwrap(),
                    width: 8,
                    height: 8,
                    timeout: Duration::from_secs(30),
                    ..request()
                })
                .await
                .unwrap()
                .unwrap();
            assert_eq!(recorded.try_recv().unwrap(), expected);
        }
        executor.shutdown().unwrap();
    }

    #[tokio::test]
    async fn capture_uses_the_host_resource_scope_and_startup_sources() {
        use std::cell::RefCell;

        use bobcat_core::{ModuleCall, ModuleCallback, NativeModule};

        struct Probe {
            start: RefCell<Option<oneshot::Sender<ModuleCallback>>>,
            done: RefCell<Option<oneshot::Sender<()>>>,
        }
        impl NativeModule for Probe {
            fn name(&self) -> &'static str {
                "Probe"
            }
            fn methods(&self) -> Vec<String> {
                vec!["start".into(), "done".into()]
            }
            fn invoke(&self, call: ModuleCall) {
                match call.method.as_str() {
                    "start" => self
                        .start
                        .take()
                        .unwrap()
                        .send(call.callbacks.into_iter().next().unwrap())
                        .unwrap(),
                    "done" => self.done.take().unwrap().send(()).unwrap(),
                    _ => unreachable!(),
                }
            }
        }
        let executor = CaptureExecutor::with_view_factory(|resources, sources| {
            let url = resources
                .register(
                    "app:///host.css",
                    "view { width: 8px; height: 8px; background: #00ff00; }",
                    Some("text/css"),
                )
                .unwrap();
            sources.style_sheets.push(url.into());
            let (start, callback) = oneshot::channel::<ModuleCallback>();
            let (done, ready) = oneshot::channel();
            CaptureView {
                before_capture: Some(Box::new(|| {
                    Box::pin(async move {
                        callback.await.unwrap().invoke("[]".to_owned());
                        ready.await.unwrap();
                    })
                })),
                native_modules: vec![Box::new(Probe {
                    start: RefCell::new(Some(start)),
                    done: RefCell::new(Some(done)),
                })],
                resources: move |reports| resources.for_view(reports),
            }
        })
        .unwrap();
        let xml = br#"<lynx engine-version="4.2"><script thread="main">
            const modules = import('bobcat:native-modules');
            globalThis.renderPage = function () {
                const page = __CreatePage('0', 0);
                __FlushElementTree(page);
                modules.then(({ callNativeModule }) =>
                    callNativeModule('Probe', 'start', [() => {
                        __AppendElement(page, __CreateView(0));
                        __FlushElementTree(page);
                        callNativeModule('Probe', 'done', []);
                    }]));
            };
        </script></lynx>"#;
        let screenshot = executor
            .capture(CaptureRequest {
                input: CaptureInput::Bytes(xml.to_vec()),
                url: Url::parse("file:///host.lynxml").unwrap(),
                width: 8,
                height: 8,
                timeout: Duration::from_secs(30),
                ..request()
            })
            .await
            .unwrap()
            .unwrap();
        assert!(
            screenshot
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|&pixel| pixel == [0, 255, 0, 255])
        );
        executor.shutdown().unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_real_web_bundle_renders_to_the_fixed_bmp_contract() {
        let executor = CaptureExecutor::new(Vec::new).expect("start capture owner thread");
        let result = executor
            .capture(CaptureRequest {
                input: CaptureInput::Bytes(fixtures::fixture("basic-class-selector").page.to_vec()),
                width: 800,
                height: 600,
                screenshot_settle: Duration::ZERO,
                timeout: Duration::from_secs(30),
                url: Url::parse("file:///basic-class-selector.web.bundle").expect("fixture URL"),
            })
            .await
            .expect("capture queue remains available");
        executor.shutdown().expect("stop capture owner thread");

        let screenshot = result.expect("decode, boot, and render the web bundle");
        let bmp = crate::server::bmp::encode(&screenshot).expect("encode captured BMP");
        assert_eq!(&bmp[..2], b"BM");
        let image = image::load_from_memory(&bmp)
            .expect("decode captured BMP")
            .to_rgb8();
        assert_eq!(image.dimensions(), (800, 600));
        assert!(
            image
                .pixels()
                .any(|pixel| pixel.0.iter().any(|channel| *channel < 245)),
            "the bundle's pink element must survive rendering and BMP encoding"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_viewpager_card_renders_its_selected_page() {
        let executor = CaptureExecutor::new(Vec::new).expect("start capture owner thread");
        let result = executor
            .capture(CaptureRequest {
                input: CaptureInput::Bytes(fixtures::fixture("react-viewpager").page.to_vec()),
                width: 800,
                height: 600,
                screenshot_settle: Duration::ZERO,
                timeout: Duration::from_secs(30),
                url: Url::parse("file:///react-viewpager.web.bundle").expect("fixture URL"),
            })
            .await
            .expect("capture queue remains available");
        executor.shutdown().expect("stop capture owner thread");

        let screenshot = result.expect("decode, boot, and render the web bundle");
        let width = usize::try_from(screenshot.size.width).expect("an addressable width");
        let pixel = |x: usize, y: usize| {
            let at = (y * width + x) * 4;
            [
                screenshot.pixels[at],
                screenshot.pixels[at + 1],
                screenshot.pixels[at + 2],
            ]
        };
        for (x, y) in [(1, 1), (400, 300), (798, 598)] {
            assert_eq!(
                pixel(x, y),
                [0, 128, 0],
                "page 1 fills the view at ({x}, {y})"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_swiper_card_renders_its_current_items() {
        let executor = CaptureExecutor::new(Vec::new).expect("start capture owner thread");
        let result = executor
            .capture(CaptureRequest {
                input: CaptureInput::Bytes(fixtures::fixture("react-swiper").page.to_vec()),
                width: 800,
                height: 600,
                screenshot_settle: Duration::ZERO,
                timeout: Duration::from_secs(30),
                url: Url::parse("file:///react-swiper.web.bundle").expect("fixture URL"),
            })
            .await
            .expect("capture queue remains available");
        executor.shutdown().expect("stop capture owner thread");

        let screenshot = result.expect("decode, boot, and render the web bundle");
        let width = usize::try_from(screenshot.size.width).expect("an addressable width");
        let pixel = |x: usize, y: usize| {
            let at = (y * width + x) * 4;
            [
                screenshot.pixels[at],
                screenshot.pixels[at + 1],
                screenshot.pixels[at + 2],
            ]
        };
        for (x, y, colour) in [
            (60, 60, [0, 0, 255]),
            (180, 60, [0, 128, 0]),
            (60, 180, [0, 128, 0]),
            (5, 180, [255, 0, 0]),
            (73, 107, [255, 255, 255]),
            (227, 60, [255, 255, 255]),
            (180, 180, [0, 128, 0]),
            (180, 227, [255, 255, 255]),
            (46, 347, [255, 0, 0]),
            (60, 347, [255, 0, 0]),
            (166, 347, [0, 255, 255]),
            (180, 347, [255, 255, 0]),
        ] {
            assert_eq!(pixel(x, y), colour, "at ({x}, {y})");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_refresh_view_card_opens_on_its_content() {
        let executor = CaptureExecutor::new(Vec::new).expect("start capture owner thread");
        let result = executor
            .capture(CaptureRequest {
                input: CaptureInput::Bytes(fixtures::fixture("react-refresh-view").page.to_vec()),
                width: 800,
                height: 600,
                screenshot_settle: Duration::ZERO,
                timeout: Duration::from_secs(30),
                url: Url::parse("file:///react-refresh-view.web.bundle").expect("fixture URL"),
            })
            .await
            .expect("capture queue remains available");
        executor.shutdown().expect("stop capture owner thread");

        let screenshot = result.expect("decode, boot, and render the web bundle");
        let width = usize::try_from(screenshot.size.width).expect("an addressable width");
        let pixel = |x: usize, y: usize| {
            let at = (y * width + x) * 4;
            [
                screenshot.pixels[at],
                screenshot.pixels[at + 1],
                screenshot.pixels[at + 2],
            ]
        };
        for x in [200, 600] {
            for (y, colour) in [
                (1, [255, 255, 0]),
                (60, [255, 255, 0]),
                (170, [0, 128, 0]),
                (500, [255, 255, 0]),
                (598, [0, 128, 0]),
            ] {
                assert_eq!(pixel(x, y), colour, "at ({x}, {y})");
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_scroll_coordinator_card_renders_its_header_over_the_slot() {
        let executor = CaptureExecutor::new(Vec::new).expect("start capture owner thread");
        let result = executor
            .capture(CaptureRequest {
                input: CaptureInput::Bytes(
                    fixtures::fixture("react-scroll-coordinator").page.to_vec(),
                ),
                width: 800,
                height: 600,
                screenshot_settle: Duration::ZERO,
                timeout: Duration::from_secs(30),
                url: Url::parse("file:///react-scroll-coordinator.web.bundle")
                    .expect("fixture URL"),
            })
            .await
            .expect("capture queue remains available");
        executor.shutdown().expect("stop capture owner thread");

        let screenshot = result.expect("decode, boot, and render the web bundle");
        let width = usize::try_from(screenshot.size.width).expect("an addressable width");
        let pixel = |x: usize, y: usize| {
            let at = (y * width + x) * 4;
            [
                screenshot.pixels[at],
                screenshot.pixels[at + 1],
                screenshot.pixels[at + 2],
            ]
        };
        let [red, green, blue] = pixel(150, 30);
        assert!(
            (126..=129).contains(&red) && green == 0 && (126..=129).contains(&blue),
            "the translucent toolbar shows the red header through it, got {:?}",
            pixel(150, 30)
        );
        assert_eq!(pixel(150, 150), [255, 0, 0], "the header below the toolbar");
        assert_eq!(pixel(150, 250), [0, 128, 0], "the slot's first item at 200");
        assert_eq!(pixel(150, 350), [255, 255, 0], "its second item at 300");
        assert_eq!(pixel(500, 300), [255, 255, 255], "nothing past 300");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_scroll_timeline_card_renders_at_its_scroll_progress() {
        let executor = CaptureExecutor::new(Vec::new).expect("start capture owner thread");
        let result = executor
            .capture(CaptureRequest {
                input: CaptureInput::Bytes(
                    fixtures::fixture("react-scroll-timeline").page.to_vec(),
                ),
                width: 800,
                height: 600,
                screenshot_settle: Duration::ZERO,
                timeout: Duration::from_secs(30),
                url: Url::parse("file:///react-scroll-timeline.web.bundle").expect("fixture URL"),
            })
            .await
            .expect("capture queue remains available");
        executor.shutdown().expect("stop capture owner thread");

        let screenshot = result.expect("decode, boot, and render the web bundle");
        let width = usize::try_from(screenshot.size.width).expect("an addressable width");
        let pixel = |x: usize, y: usize| {
            let at = (y * width + x) * 4;
            [
                screenshot.pixels[at],
                screenshot.pixels[at + 1],
                screenshot.pixels[at + 2],
            ]
        };
        let [red, green, blue] = pixel(150, 50);
        assert!(
            (187..=195).contains(&red) && (187..=195).contains(&green) && blue == 255,
            "the revealing row shows its from keyframe, got {:?}",
            pixel(150, 50)
        );
        assert_eq!(pixel(150, 150), [0, 0, 255], "the next row is solid");
        let [red, green, blue] = pixel(150, 250);
        assert!(
            (187..=195).contains(&red) && (187..=195).contains(&green) && blue == 255,
            "the entering row shows its entry 100% keyframe, got {:?}",
            pixel(150, 250)
        );
    }

    fn lynxml_solid_color(color: &str) -> Vec<u8> {
        format!(
            r#"<lynx engine-version="4.2">
                <style>
                    page {{ width: 100%; height: 100%; background-color: {color}; }}
                </style>
                <script thread="main">
                    globalThis.renderPage = function () {{
                        const page = __CreatePage('0', 0);
                        __FlushElementTree(page);
                    }};
                </script>
            </lynx>"#
        )
        .into_bytes()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn capture_wakeup_drain_pending_clears_stale_permits_without_blocking() {
        let wakeup = CaptureWakeup::default();
        wakeup.drain_pending().await;
        wakeup.request_event();
        wakeup.drain_pending().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(10), wakeup.0.notified())
                .await
                .is_err(),
            "stale wakeup permit must be consumed before the next capture"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn warm_state_reuses_group_and_recovers_after_errors() {
        struct Dup(&'static str);
        impl bobcat_core::NativeModule for Dup {
            fn name(&self) -> &'static str {
                self.0
            }
            fn methods(&self) -> Vec<String> {
                Vec::new()
            }
            fn invoke(&self, _: bobcat_core::ModuleCall) {}
        }

        let mut state = WarmCaptureState::<std::convert::Infallible>::default();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let url = Url::parse("file:///card.lynxml").unwrap();

        let initial_wakeup = Arc::clone(
            &state
                .acquire_group(deadline, Duration::from_secs(30), &url)
                .await
                .expect("initial group starts")
                .wakeup,
        );
        assert!(state.group.is_some());
        assert!(state.painter.is_none());

        let bad_zip = CaptureRequest {
            input: CaptureInput::Zip(b"not a zip".to_vec()),
            ..request()
        };
        let mut views = 0_u32;
        let mut factory = |resources: Resources, _: &mut ViewSources| {
            views += 1;
            CaptureView {
                before_capture: None,
                resources: move |reports| resources.for_view(reports),
                native_modules: Vec::new(),
            }
        };
        assert!(matches!(
            capture_page(&bad_zip, &mut factory, &mut state).await,
            Err(CaptureFailure::Zip { .. })
        ));
        assert_eq!(views, 0);
        assert!(state.group.is_some());

        let reused_after_source_error = Arc::clone(
            &state
                .acquire_group(deadline, Duration::from_secs(30), &url)
                .await
                .expect("warm group is reused")
                .wakeup,
        );
        assert!(Arc::ptr_eq(&initial_wakeup, &reused_after_source_error));

        let xml_req = CaptureRequest {
            input: CaptureInput::Bytes(lynxml_solid_color("#ff0000")),
            url: url.clone(),
            width: 16,
            height: 16,
            timeout: Duration::from_secs(30),
            ..request()
        };
        let mut dup_views = 0_u32;
        let mut dup_factory = |resources: Resources, _sources: &mut ViewSources| {
            dup_views += 1;
            CaptureView {
                before_capture: None,
                resources: move |reports| resources.for_view(reports),
                native_modules: vec![Box::new(Dup("Dup")), Box::new(Dup("Dup"))],
            }
        };
        assert!(matches!(
            capture_page(&xml_req, &mut dup_factory, &mut state).await,
            Err(CaptureFailure::StartView { .. })
        ));
        assert_eq!(dup_views, 1);
        let reused_after_start_error = Arc::clone(
            &state
                .acquire_group(deadline, Duration::from_secs(30), &url)
                .await
                .expect("group remains usable after pre-attach StartView error")
                .wakeup,
        );
        assert!(Arc::ptr_eq(&initial_wakeup, &reused_after_start_error));

        state.group = None;
        let recreated_wakeup = Arc::clone(
            &state
                .acquire_group(deadline, Duration::from_secs(30), &url)
                .await
                .expect("missing group is recreated cleanly")
                .wakeup,
        );
        assert!(state.group.is_some());
        assert!(!Arc::ptr_eq(&initial_wakeup, &recreated_wakeup));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn attached_session_drop_policy_controls_group_retention() {
        let mut state = WarmCaptureState::<std::convert::Infallible>::default();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let url = Url::parse("file:///session.lynxml").unwrap();

        let _ = state
            .acquire_group(deadline, Duration::from_secs(30), &url)
            .await
            .unwrap();
        {
            let mut session = AttachedSession::<bobcat_resources::ViewResources> {
                painter: &mut state.painter,
                view: None,
                group: &mut state.group,
                keep_group: true,
                worker_ended: false,
                painter_failed: false,
            };
            session.keep_group = !session.worker_ended;
        }
        assert!(
            state.group.is_some(),
            "healthy session without WorkerEnded keeps the warm group"
        );

        {
            let _session = AttachedSession::<bobcat_resources::ViewResources> {
                painter: &mut state.painter,
                view: None,
                group: &mut state.group,
                keep_group: false,
                worker_ended: false,
                painter_failed: false,
            };
        }
        assert!(
            state.group.is_none(),
            "early exit before keep_group = true drops the group"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn gpu_reuses_group_and_painter_across_viewport_resizes() {
        let mut state = WarmCaptureState::<std::convert::Infallible>::default();
        let mut views = 0_u32;
        let mut factory = |resources: Resources, _: &mut ViewSources| {
            views += 1;
            CaptureView {
                before_capture: None,
                resources: move |reports| resources.for_view(reports),
                native_modules: Vec::new(),
            }
        };
        let cases = [
            (64_u16, 64_u16, "#ff0000", [255_u8, 0, 0, 255]),
            (120_u16, 80_u16, "#00ff00", [0, 255, 0, 255]),
            (40_u16, 90_u16, "#0000ff", [0, 0, 255, 255]),
        ];
        let mut initial_wakeup: Option<Arc<CaptureWakeup>> = None;
        for (width, height, color, expected_pixel) in cases {
            let shot = capture_page(
                &CaptureRequest {
                    input: CaptureInput::Bytes(lynxml_solid_color(color)),
                    width,
                    height,
                    screenshot_settle: Duration::ZERO,
                    timeout: Duration::from_secs(30),
                    url: Url::parse("file:///resize-card.lynxml").unwrap(),
                },
                &mut factory,
                &mut state,
            )
            .await
            .expect("capture succeeds");
            assert_eq!(shot.size.width, u32::from(width));
            assert_eq!(shot.size.height, u32::from(height));
            assert!(
                shot.pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|&pixel| pixel == expected_pixel),
                "expected {expected_pixel:?} across {width}x{height}"
            );

            let warm = state.group.as_ref().expect("warm group retained");
            match initial_wakeup.as_ref() {
                None => initial_wakeup = Some(Arc::clone(&warm.wakeup)),
                Some(first) => assert!(
                    Arc::ptr_eq(first, &warm.wakeup),
                    "warm group is reused across captures"
                ),
            }
            let painter = state
                .painter
                .as_ref()
                .expect("painter retained across viewport resizes");
            assert_eq!(
                painter.frame_size(),
                bobcat_core::FrameSize::for_viewport(
                    f32::from(width),
                    f32::from(height),
                    DEVICE_PIXEL_RATIO,
                )
                .expect("valid frame size")
            );
        }
        assert_eq!(views, 3);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn gpu_warm_captures_match_cold_shots_in_either_order() {
        async fn capture_png(
            state: &mut WarmCaptureState<std::convert::Infallible>,
            fixture: &str,
            width: u16,
            height: u16,
        ) -> Vec<u8> {
            let mut factory = |resources: Resources, _: &mut ViewSources| CaptureView {
                before_capture: None,
                resources: move |reports| resources.for_view(reports),
                native_modules: Vec::new(),
            };
            let shot = capture_page(
                &CaptureRequest {
                    input: CaptureInput::Bytes(fixtures::fixture(fixture).page.to_vec()),
                    width,
                    height,
                    screenshot_settle: Duration::ZERO,
                    timeout: Duration::from_secs(30),
                    url: Url::parse(&format!("file:///{fixture}.web.bundle")).expect("fixture URL"),
                },
                &mut factory,
                state,
            )
            .await
            .expect("capture succeeds");
            prime_radiant::Image::from_rgba8(shot.size.width, shot.size.height, shot.pixels)
                .expect("valid RGBA capture")
                .encode_png()
                .expect("encode PNG")
        }

        let cold_a = capture_png(
            &mut WarmCaptureState::default(),
            "basic-class-selector",
            640,
            480,
        )
        .await;
        let cold_b = capture_png(&mut WarmCaptureState::default(), "react-swiper", 800, 600).await;

        let mut warm_ab = WarmCaptureState::default();
        let ab_a = capture_png(&mut warm_ab, "basic-class-selector", 640, 480).await;
        let ab_wakeup = Arc::clone(&warm_ab.group.as_ref().expect("warm group retained").wakeup);
        let ab_b = capture_png(&mut warm_ab, "react-swiper", 800, 600).await;
        assert!(Arc::ptr_eq(
            &ab_wakeup,
            &warm_ab.group.as_ref().expect("warm group retained").wakeup
        ));
        assert!(warm_ab.painter.is_some());
        assert_eq!(
            ab_a, cold_a,
            "warm [A, B] first card matches cold PNG byte-for-byte"
        );
        assert_eq!(
            ab_b, cold_b,
            "warm [A, B] second card matches cold PNG byte-for-byte"
        );

        let mut warm_ba = WarmCaptureState::default();
        let ba_b = capture_png(&mut warm_ba, "react-swiper", 800, 600).await;
        let ba_wakeup = Arc::clone(&warm_ba.group.as_ref().expect("warm group retained").wakeup);
        let ba_a = capture_png(&mut warm_ba, "basic-class-selector", 640, 480).await;
        assert!(Arc::ptr_eq(
            &ba_wakeup,
            &warm_ba.group.as_ref().expect("warm group retained").wakeup
        ));
        assert!(warm_ba.painter.is_some());
        assert_eq!(
            ba_b, cold_b,
            "warm [B, A] first card matches cold PNG byte-for-byte"
        );
        assert_eq!(
            ba_a, cold_a,
            "warm [B, A] second card matches cold PNG byte-for-byte"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn gpu_isolates_identical_url_with_distinct_payloads_and_bts_state() {
        struct SharedProbe(Sender<String>);
        impl bobcat_core::NativeModule for SharedProbe {
            fn name(&self) -> &'static str {
                "SharedProbe"
            }
            fn methods(&self) -> Vec<String> {
                vec!["report".to_owned()]
            }
            fn invoke(&self, call: bobcat_core::ModuleCall) {
                let _ = self.0.send(call.arguments);
            }
        }

        let (recorded_tx, recorded_rx) = mpsc::channel();

        let executor =
            CaptureExecutor::new(move || vec![Box::new(SharedProbe(recorded_tx.clone()))])
                .expect("start capture worker");
        let same_url = Url::parse("https://example.test/template.lynxml").unwrap();
        let first = br#"<lynx engine-version="4.2">
            <style>page { width: 100%; height: 100%; background-color: #ff0000; }</style>
            <script thread="main">
                globalThis.renderPage = function () {
                    __FlushElementTree(__CreatePage('0', 0));
                };
            </script>
            <script thread="background">
                lynx.setSharedData('leaked', 'from-first-capture');
                NativeModules.SharedProbe.report(String(lynx.getSharedData('leaked')));
            </script>
        </lynx>"#;
        let second = br#"<lynx engine-version="4.2">
            <style>page { width: 100%; height: 100%; background-color: #0000ff; }</style>
            <script thread="main">
                globalThis.renderPage = function () {
                    __FlushElementTree(__CreatePage('0', 0));
                };
            </script>
            <script thread="background">
                NativeModules.SharedProbe.report(String(lynx.getSharedData('leaked')));
            </script>
        </lynx>"#;

        let shot1 = executor
            .capture(CaptureRequest {
                input: CaptureInput::Bytes(first.to_vec()),
                width: 32,
                height: 32,
                screenshot_settle: Duration::from_millis(50),
                timeout: Duration::from_secs(30),
                url: same_url.clone(),
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&shot1.pixels[..4], &[255, 0, 0, 255]);
        assert_eq!(recorded_rx.try_recv().unwrap(), r#"["from-first-capture"]"#);

        let shot2 = executor
            .capture(CaptureRequest {
                input: CaptureInput::Bytes(second.to_vec()),
                width: 48,
                height: 24,
                screenshot_settle: Duration::from_millis(50),
                timeout: Duration::from_secs(30),
                url: same_url,
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(shot2.size.width, 48);
        assert_eq!(shot2.size.height, 24);
        assert_eq!(&shot2.pixels[..4], &[0, 0, 255, 255]);
        assert_eq!(recorded_rx.try_recv().unwrap(), r#"["undefined"]"#);

        executor.shutdown().unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn gpu_recovers_cleanly_after_timeout_and_failure() {
        let executor = CaptureExecutor::new(Vec::new).expect("start capture worker");
        let url = Url::parse("file:///recovery.lynxml").unwrap();

        let first = executor
            .capture(CaptureRequest {
                input: CaptureInput::Bytes(lynxml_solid_color("#ff0000")),
                width: 32,
                height: 32,
                screenshot_settle: Duration::ZERO,
                timeout: Duration::from_secs(30),
                url: url.clone(),
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&first.pixels[..4], &[255, 0, 0, 255]);

        let stalled = br#"<lynx engine-version="4.2">
            <script thread="main">
                const end = Date.now() + 500;
                while (Date.now() < end) {}
            </script>
        </lynx>"#;
        let timed_out = executor
            .capture(CaptureRequest {
                input: CaptureInput::Bytes(stalled.to_vec()),
                width: 32,
                height: 32,
                screenshot_settle: Duration::ZERO,
                timeout: Duration::from_millis(50),
                url: url.clone(),
            })
            .await
            .unwrap();
        assert!(matches!(timed_out, Err(CaptureFailure::Timeout { .. })));

        let recovered = executor
            .capture(CaptureRequest {
                input: CaptureInput::Bytes(lynxml_solid_color("#00ff00")),
                width: 64,
                height: 40,
                screenshot_settle: Duration::ZERO,
                timeout: Duration::from_secs(30),
                url,
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(recovered.size.width, 64);
        assert_eq!(recovered.size.height, 40);
        assert_eq!(&recovered.pixels[..4], &[0, 255, 0, 255]);

        executor.shutdown().unwrap();
    }
}
