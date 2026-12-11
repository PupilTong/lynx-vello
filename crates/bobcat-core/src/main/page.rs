//! One view on `bobcat-main`: the page every task of that view acts on, and
//! the one boundary each of them enters JavaScript through.
//!
//! Tasks wait; jobs run JavaScript. `bobcat-main` is one engine thread of
//! [`crate::jobs`], whose module doc is the model: nothing here runs
//! JavaScript, touches this view's document or borrows the group's
//! `ScriptRuntime` from inside a task.
//!
//! A view is not one task with a wait for everything. It is a set of tasks,
//! one per thing that can be waited for, and tokio polls, parks and wakes
//! them. Nothing is spawned per input: an ordered stream stays serial because
//! one task consumes it — a consumer, not a scheduler.
//!
//! Every task reaches the realm through [`owner::enter`], the driver a view
//! shares with every worker, so what an operation leaves owing is settled by
//! one epilogue in one place. Before the operation the document's animation
//! clock moves to the painter's, so whatever it restyles computes from the
//! current instant. [`Page::open_realm`] is the *first* job of every view,
//! queued before any task is spawned, so a command that arrived before the
//! realm existed is a job queued behind it rather than something a task has
//! to answer on its own.
//!
//! Jobs are one FIFO for the whole thread and each is synchronous, so entries
//! never interleave, and a burst of commands is one entry, one commit and one
//! acknowledgement. A burst of image reports alone and a component-event
//! delivery hold their commit for the next frame post when they run no
//! JavaScript, so a display frame's reports are one commit, as a browser
//! renders them; while one is held, an entry lays the document out before its
//! first script, so geometry read there is the held commit's. A posted frame
//! is applied only after every command the seat sent before the post (its
//! [`FramePost::fence`]), so the events a painter pass dispatched and the
//! host's own updates run before the frame an acknowledgement implies. A
//! [`ToMain::ModuleCallback`] and a [`ToMain::CanvasResized`] are not sent
//! through that sender, so a frame post does not wait for one sent before it.
//!
//! What ended a view is not recorded, because nothing reads it. Between an
//! embedder-side cancel and the owner's turn a task may still queue one
//! entry, because only this thread writes the latch, so the discard cannot
//! rest on the owner running first: [`consume_commands`] reads the token at
//! the wake boundary and the burst's job reads it again as it starts. A burst
//! already inside its entry when the cancel lands finishes, the way
//! synchronous JavaScript already executing does. Worker tokens are
//! independent: MTS completes JS disposal over the Worker inbox before
//! releasing its realm.
//!
//! No `RefCell` borrow and no borrow of the shared script runtime is ever held
//! across an `.await`, and none is ever taken by a task; a job holds them for
//! its whole length, its own synchronous wait included, which [`crate::jobs`]
//! makes safe. Every `select!` in this crate is a wait rather than a
//! dispatcher.

use std::cell::{Cell, RefCell};
use std::future::poll_fn;
use std::pin::pin;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

use rustc_hash::FxHashMap;
use smallvec::SmallVec;
use terminus::link::NodeId;
use terminus::link::html::canvas::update_placeholders;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use super::quickjs::{DEFERRED_COLLECTION_DELAY, ScriptRuntime, SharedRuntime};
use super::runtime::{
    Deliveries, DocumentIngredients, MainThreadRuntime, RealmStartup, SOFT_WATERMARK_REMOVALS,
};
use super::{AttachedView, GroupContext};
use crate::background::WorkerEvent;
use crate::clock::ClockInstant;
use crate::jobs::{JobKind, JsThreadName};
use crate::lifetime::{Lifetime, Settles, run_job, serve_clock};
use crate::link::{FramePost, HostOutbox, ScrollEntry, ScrollMailbox, ToMain, ViewOutbox};
use crate::performance::{MemoryCategory, MemoryItem};
use crate::realm::RealmCore;
use crate::realm::owner::{self, RealmOwner};
use crate::realm::policy::{self, Row, Scene};
use crate::resource::{LoadedSource, SourceRequest};
use crate::script::ScriptError;
use crate::threads::platform_script_error;
use crate::view::{
    EngineEvent, LynxViewError, StartupSource, StartupSources, ViewSources, Viewport,
};

pub(super) struct Page {
    context: Rc<GroupContext>,
    outbox: ViewOutbox,
    host: HostOutbox,
    realm: RefCell<Option<Box<MainThreadRuntime>>>,
    metrics: watch::Receiver<Option<Viewport>>,
    worker_events: RefCell<Option<mpsc::UnboundedReceiver<WorkerEvent>>>,
    scroll: Arc<ScrollMailbox>,
    scrolled: RefCell<FxHashMap<NodeId, ScrollEntry>>,
    frame_due: Cell<Option<FramePost>>,
    applied: Cell<u64>,
    pending_begin_frame: Cell<Option<u64>>,
    may_hold: Cell<Option<u64>>,
    boot_settled: Cell<bool>,
    boot_report_owed: Cell<bool>,
    frame_activity: Cell<bool>,
    content_visibility_posted: Cell<bool>,
    intersections_posted: Cell<bool>,
    resizes_posted: Cell<bool>,
    component_events_posted: Cell<bool>,
    lifetime: Lifetime,
    #[cfg(feature = "devtools")]
    console: std::cell::OnceCell<Rc<crate::devtools::runtime::ConsoleTap>>,
}

impl Page {
    fn new(
        context: Rc<GroupContext>,
        outbox: ViewOutbox,
        metrics: watch::Receiver<Option<Viewport>>,
        scroll: Arc<ScrollMailbox>,
        token: CancellationToken,
    ) -> Rc<Self> {
        let lifetime = Lifetime::new(token, context.thread.clone());
        let host = outbox.host_outbox(outbox.token().clone());
        Rc::new(Self {
            context,
            outbox,
            host,
            realm: RefCell::new(None),
            metrics,
            worker_events: RefCell::new(None),
            scroll,
            scrolled: RefCell::default(),
            frame_due: Cell::new(None),
            applied: Cell::new(0),
            pending_begin_frame: Cell::new(None),
            may_hold: Cell::new(None),
            boot_settled: Cell::new(false),
            boot_report_owed: Cell::new(false),
            frame_activity: Cell::new(false),
            content_visibility_posted: Cell::new(false),
            intersections_posted: Cell::new(false),
            resizes_posted: Cell::new(false),
            component_events_posted: Cell::new(false),
            lifetime,
            #[cfg(feature = "devtools")]
            console: std::cell::OnceCell::new(),
        })
    }

    fn ended(&self) -> bool {
        self.lifetime.ended()
    }

    fn sample_memory(self: &Rc<Self>, epoch: u64) {
        let page = Rc::clone(self);
        owner::queue(self, JobKind::Memory, move |runtime, js| {
            let registry = page.host.registry();
            if !registry.memory_is_current(epoch) {
                return;
            }
            let mut reported = registry.note_memory(MemoryItem::scripting_engine(
                MemoryCategory::MainThreadScriptingEngine,
                &js.memory_usage(),
            ));
            let footprint = runtime.with_document(|document| document.memory_footprint());
            reported |= registry.note_memory(MemoryItem::elements(&footprint));
            if let Some(key) = registry.page_background() {
                runtime.send_to_worker(
                    key,
                    crate::background::WorkerMessage::MemorySample {
                        enqueued: registry.js_blocking_stamp(),
                    },
                );
            }
            if reported {
                page.host.wake();
            }
        });
    }

    fn post_content_visibility_changes(self: &Rc<Self>) {
        let page = Rc::clone(self);
        owner::queue(self, JobKind::ContentVisibility, move |runtime, js| {
            page.content_visibility_posted.set(false);
            for failure in runtime.dispatch_content_visibility_changes(js) {
                policy::report(&page, Scene::Listener, failure.into_script_error());
            }
        });
    }

    fn post_intersection_notifications(self: &Rc<Self>) {
        let page = Rc::clone(self);
        owner::queue(self, JobKind::Intersection, move |runtime, js| {
            page.intersections_posted.set(false);
            for failure in runtime.notify_intersection_observers(js) {
                policy::report(&page, Scene::Listener, failure.into_script_error());
            }
        });
    }

    fn post_resize_notifications(self: &Rc<Self>) {
        let page = Rc::clone(self);
        owner::queue(self, JobKind::ResizeObserver, move |runtime, js| {
            page.resizes_posted.set(false);
            for failure in runtime.notify_resize_observers(js) {
                policy::report(&page, Scene::Listener, failure.into_script_error());
            }
        });
    }

    fn post_component_events(self: &Rc<Self>) {
        let page = Rc::clone(self);
        drop(owner::enter_holding(
            self,
            JobKind::ComponentEvent,
            true,
            move |runtime, js| {
                page.component_events_posted.set(false);
                for failure in runtime.dispatch_component_events(js) {
                    policy::report(&page, Scene::Listener, failure.into_script_error());
                }
            },
        ));
    }

    async fn apply(self: &Rc<Self>, commands: Vec<ToMain>) {
        if self.ended() {
            return;
        }
        let count = commands
            .iter()
            .filter(|command| {
                !matches!(
                    command,
                    ToMain::ModuleCallback { .. } | ToMain::CanvasResized
                )
            })
            .count() as u64;
        #[cfg(test)]
        let commands = self.take_test_seams(commands);
        let images_only = commands
            .iter()
            .all(|command| matches!(command, ToMain::ImageEvents(_)));
        let page = Rc::clone(self);
        owner::enter_holding(self, JobKind::Command, images_only, move |runtime, js| {
            if page.outbox.is_cancelled() {
                owner::end(&page);
                return;
            }
            for command in commands {
                if page.ended() {
                    break;
                }
                page.apply_command(runtime, js, command);
            }
            page.applied.set(page.applied.get() + count);
            if let Some(frame) = page.frame_due.get()
                && frame.fence <= page.applied.get()
                && !page.ended()
            {
                page.frame_due.set(None);
                page.may_hold.set(None);
                let pending = page.pending_begin_frame.get().unwrap_or(0);
                page.pending_begin_frame.set(Some(frame.seq.max(pending)));
                page.frame_activity.set(true);
                runtime.begin_frame(frame.now);
            }
        })
        .await;
    }

    fn adopt_posted(&self, runtime: &mut MainThreadRuntime) {
        let mut scrolled = self.scrolled.borrow_mut();
        if let Some(frame) = self.scroll.take(&mut scrolled) {
            let due = self.frame_due.get();
            self.frame_due
                .set(Some(due.map_or(frame, |due| due.merge(frame))));
        }
        runtime.adopt_scroll_offsets(scrolled.drain());
    }

    fn apply_command(
        self: &Rc<Self>,
        runtime: &mut MainThreadRuntime,
        js: &mut ScriptRuntime,
        command: ToMain,
    ) {
        match command {
            ToMain::PageUpdate(update) => {
                if let Err(error) = runtime.apply_page_update(js, &update) {
                    policy::report(self, Scene::HostCall, error.into_script_error());
                }
            }
            ToMain::DispatchEvent {
                target,
                name,
                payload,
                release,
            } => {
                for error in runtime.deliver_input_event(js, target, name, &payload, release) {
                    policy::report(self, Scene::Listener, error.into_script_error());
                }
            }
            ToMain::Active(target) => runtime.set_active_target(target),
            ToMain::Boundary { from, to, payload } => {
                for error in runtime.deliver_boundary(js, from, to, &payload) {
                    policy::report(self, Scene::Listener, error.into_script_error());
                }
            }
            ToMain::Edit(command) => {
                for error in runtime.apply_host_edit(js, command) {
                    policy::report(self, Scene::Listener, error.into_script_error());
                }
            }
            ToMain::TextInputSource(source) => runtime.set_text_input_source(source),
            ToMain::AccessibilityActive(link) => runtime.set_accessibility_active(link),
            ToMain::AccessibilityAction(request) => {
                for error in runtime.perform_accessibility_action(js, &request) {
                    policy::report(self, Scene::Listener, error.into_script_error());
                }
            }
            ToMain::DeviceSize(device) => runtime.set_device_size(device),
            ToMain::RegisterFallbackFont(font) => runtime.register_fallback_font(font),
            ToMain::Vsync(milliseconds) => {
                self.frame_activity.set(true);
                if let Err(error) = runtime.vsync(js, milliseconds) {
                    policy::report(self, Scene::Frame, error.into_script_error());
                }
            }
            ToMain::Posted => self.adopt_posted(runtime),
            ToMain::ModuleCallback {
                call,
                index,
                arguments,
            } => {
                if let Err(error) =
                    runtime.deliver_module_callback(js, call, index, arguments.as_deref())
                {
                    policy::report(self, Scene::HostCall, error.into_script_error());
                }
            }
            ToMain::ImageEvents(events) => runtime.apply_image_events(&events),
            ToMain::CanvasResized => runtime.with_document(update_placeholders),
            ToMain::FrameLoadMetrics { card, json } => {
                if let Err(error) = runtime.deliver_frame_load_metrics(js, card, &json) {
                    policy::report(self, Scene::HostCall, error.into_script_error());
                }
            }
            #[cfg(feature = "devtools")]
            ToMain::Devtools(attach) => {
                let crate::devtools::Attach {
                    messages,
                    attachment,
                } = *attach;
                let outlet = runtime.devtools_attach(attachment);
                owner::spawn(self, serve_devtools(Rc::clone(self), messages, outlet));
            }
            ToMain::StartMonitorTask(task) => {
                let page = Rc::clone(self);
                owner::spawn(
                    self,
                    task.serve(self.host.clone(), move |epoch| page.sample_memory(epoch)),
                );
            }
            #[cfg(test)]
            ToMain::Probe(probe) => runtime.with_document(probe),
            #[cfg(test)]
            ToMain::ObserverSync(reply) => runtime.observer_sync(reply),
            #[cfg(test)]
            ToMain::Trap(_) => unreachable!("the trap seam is taken before the entry"),
        }
    }

    fn open_realm(self: &Rc<Self>, ingredients: DocumentIngredients, startup: RealmStartup) {
        if self.ended() {
            return;
        }
        let opened = {
            let mut js = self.context.js.borrow_mut();
            match js.as_mut() {
                Err(error) => Some(Err(error.clone())),
                Ok(js) => self.build_realm(js, ingredients, startup),
            }
        };
        match opened {
            None => owner::end(self),
            Some(Err(error)) => policy::report(self, Scene::Open, error),
            Some(Ok(_)) if self.ended() => {}
            Some(Ok((worker_events, checkpoints))) => {
                *self.worker_events.borrow_mut() = Some(worker_events);
                owner::spawn(self, consume_worker_events(Rc::clone(self)));
                owner::spawn(
                    self,
                    serve_clock(Rc::clone(self), self.lifetime.deadlines(), checkpoints),
                );
                let _ = owner::enter_now(self, |_, _| ());
            }
        }
    }

    #[expect(clippy::type_complexity, reason = "one call site, spelled once")]
    fn build_realm(
        self: &Rc<Self>,
        js: &mut ScriptRuntime,
        ingredients: DocumentIngredients,
        startup: RealmStartup,
    ) -> Option<
        Result<
            (
                mpsc::UnboundedReceiver<WorkerEvent>,
                tokio::sync::watch::Receiver<u64>,
            ),
            ScriptError,
        >,
    > {
        let (mut runtime, worker_events) = match MainThreadRuntime::new(
            js,
            ingredients,
            self.metrics.clone(),
            self.outbox.clone(),
            &self.context.workers,
            self.lifetime.thread().clone(),
            startup,
        ) {
            Ok(opened) => opened,
            Err(error) => return Some(Err(error.into_script_error())),
        };
        if self.outbox.is_cancelled() {
            return None;
        }
        if let Err(error) = runtime.run_boot_module(js) {
            if self.outbox.is_cancelled() {
                return None;
            }
            return Some(Err(error.into_script_error()));
        }
        let checkpoints = js.checkpoints();
        self.lifetime.record_checkpoint(js.checkpoint_generation());
        #[cfg(feature = "devtools")]
        let _ = self.console.set(Rc::clone(&runtime.core().console));
        *self.realm.borrow_mut() = Some(Box::new(runtime));
        Some(Ok((worker_events, checkpoints)))
    }

    async fn dispose(
        self: &Rc<Self>,
        events: &mut mpsc::UnboundedReceiver<WorkerEvent>,
    ) -> Result<(), super::runtime::MainThreadError> {
        let Some(started) = owner::after_end(self, |realm, js| {
            let runtime = realm.as_deref_mut()?;
            Some(
                runtime
                    .begin_dispose(js)
                    .and_then(|()| runtime.disposal_finished()),
            )
        })
        .await
        .flatten() else {
            return Ok(());
        };
        if started? {
            return Ok(());
        }
        loop {
            let Some(WorkerEvent { key, payload }) = events.recv().await else {
                return Ok(());
            };
            let Some((delivered, finished)) = owner::after_end(self, move |realm, js| {
                let runtime = realm.as_deref_mut()?;
                let delivered = runtime.dispatch_worker_event(js, key, payload);
                Some((delivered, runtime.disposal_finished()))
            })
            .await
            .flatten() else {
                return Ok(());
            };
            if let Err(error) = delivered {
                self.send(policy::main_thread_disposal().event_for(error.into_script_error()));
            }
            if finished? {
                return Ok(());
            }
        }
    }

    #[cfg(test)]
    fn take_test_seams(self: &Rc<Self>, commands: Vec<ToMain>) -> Vec<ToMain> {
        let mut rest = Vec::new();
        for command in commands {
            let ToMain::Trap(recorder) = command else {
                rest.push(command);
                continue;
            };
            owner::spawn(self, async { panic!("a task of the view trapped") });
            let page = Rc::clone(self);
            owner::spawn(self, async move {
                let _ = recorder.send(page.ended());
            });
        }
        rest
    }

    #[cfg(test)]
    fn spawn(self: &Rc<Self>, future: impl std::future::Future<Output = ()> + 'static) {
        owner::spawn(self, future);
    }

    #[cfg(test)]
    fn fail(self: &Rc<Self>, event: EngineEvent) {
        owner::terminal(self, event);
    }

    #[cfg(test)]
    async fn run_owner(self: &Rc<Self>) {
        owner::run_owner(self).await;
    }

    #[cfg(test)]
    pub(super) fn task_count(&self) -> usize {
        self.lifetime.task_count()
    }

    #[cfg(test)]
    pub(super) fn epilogue_count(&self) -> u64 {
        self.lifetime.epilogue_count()
    }

    #[cfg(test)]
    pub(super) fn arm_begin_frame_for_test(&self, seq: u64) {
        self.pending_begin_frame.set(Some(seq));
    }

    #[cfg(test)]
    pub(super) fn armed_deadline(&self) -> Option<ClockInstant> {
        self.lifetime.armed_deadline()
    }
}

impl RealmOwner for Page {
    #[cfg(feature = "devtools")]
    fn console(&self) -> Option<&crate::devtools::runtime::ConsoleTap> {
        self.console.get().map(|console| &**console)
    }

    type Realm = MainThreadRuntime;
    type Event = EngineEvent;
    const THREAD: JsThreadName = JsThreadName::Main;

    const BOOT_REJECTION: Option<(Scene, Option<&'static str>)> =
        Some((Scene::Open, Some("booting the MTS entry")));

    fn lifetime(&self) -> &Lifetime {
        &self.lifetime
    }

    fn runtime(&self) -> &SharedRuntime {
        &self.context.js
    }

    fn realm(&self) -> &RefCell<Option<Box<MainThreadRuntime>>> {
        &self.realm
    }

    fn core(runtime: &mut MainThreadRuntime) -> &RealmCore {
        runtime.core()
    }

    fn host(&self) -> &HostOutbox {
        &self.host
    }

    fn send(&self, event: EngineEvent) {
        self.outbox.engine_event(event);
    }

    fn row(scene: Scene) -> Row<EngineEvent> {
        policy::main_thread(scene)
    }

    fn panic_row() -> Row<EngineEvent> {
        policy::main_thread_panic()
    }

    fn before_operation(
        &self,
        runtime: &mut MainThreadRuntime,
        js: &ScriptRuntime,
        may_hold: bool,
    ) {
        runtime.sync_animation_clock(self.scroll.clock());
        self.may_hold
            .set(may_hold.then(|| js.checkpoint_generation()));
        runtime.begin_entry(may_hold);
    }

    fn run_due_timers(runtime: &mut MainThreadRuntime, js: &mut ScriptRuntime) -> Vec<ScriptError> {
        runtime.run_due_timers(js)
    }

    fn next_deadline(runtime: &mut MainThreadRuntime) -> Option<ClockInstant> {
        runtime.next_deadline()
    }

    fn after_timers(page: &Rc<Self>, runtime: &mut MainThreadRuntime, js: &ScriptRuntime) {
        let may_hold = page
            .may_hold
            .take()
            .is_some_and(|started| started == js.checkpoint_generation());
        let owed = runtime.settle_entry(may_hold);
        if owed.contains(Deliveries::RESIZE) && !page.resizes_posted.replace(true) {
            page.post_resize_notifications();
        }
        if owed.contains(Deliveries::INTERSECTION) && !page.intersections_posted.replace(true) {
            page.post_intersection_notifications();
        }
        if owed.contains(Deliveries::CONTENT_VISIBILITY)
            && !page.content_visibility_posted.replace(true)
        {
            page.post_content_visibility_changes();
        }
        if owed.contains(Deliveries::COMPONENT_EVENTS)
            && !page.component_events_posted.replace(true)
        {
            page.post_component_events();
        }
    }

    fn booted(&self) -> bool {
        self.boot_settled.get()
    }

    fn mark_booted(&self) {
        self.boot_settled.set(true);
    }

    fn on_booted(&self) {
        self.boot_report_owed.set(true);
    }

    fn after_boot(&self) {
        if self.boot_report_owed.get() && self.outbox.has_published_frame() {
            self.boot_report_owed.set(false);
            self.outbox.engine_event(EngineEvent::ScriptFinished);
        }
        if let Some(seq) = self.pending_begin_frame.take() {
            self.outbox.begin_frame_serviced(seq);
        }
    }

    fn entry_name(&self, runtime: &MainThreadRuntime) -> Option<String> {
        runtime.entry_module_name().ok()
    }

    fn after_settles(page: &Rc<Self>, runtime: &mut MainThreadRuntime, js: &ScriptRuntime) {
        for request in runtime.take_font_face_requests() {
            owner::spawn(page, load_font_face(Rc::clone(page), request));
        }
        runtime.sync_gc_epoch(js);
        if page.booted() {
            js.end_boot();
        }
        let pending = runtime
            .pending_removals()
            .max(u32::from(js.boot_collection_owed()));
        let frame_busy = page.frame_activity.replace(false)
            || page.frame_due.get().is_some()
            || page.pending_begin_frame.get().is_some()
            || runtime.has_active_frame_work();
        page.context.gc.update(
            page,
            pending,
            js.gc_epoch(),
            frame_busy,
            page.context.gc.now(),
        );
    }

    fn on_end(&self) {
        self.outbox.set_commit_held(false);
        self.context.gc.remove_page(self);
        let due = self.frame_due.take().map(|frame| frame.seq);
        if let Some(seq) = self.pending_begin_frame.take().max(due) {
            self.outbox.begin_frame_serviced(seq);
        }
    }

    async fn before_release(page: &Rc<Self>) {
        let events = page.worker_events.borrow_mut().take();
        if let Some(mut events) = events
            && let Err(error) = page.dispose(&mut events).await
        {
            page.send(policy::main_thread_disposal().event_for(error.into_script_error()));
        }
        owner::after_end(page, |realm, js| {
            if let Some(runtime) = realm.as_deref_mut() {
                let _ = runtime.collect_garbage(js);
            }
        })
        .await;
    }
}

pub(super) async fn serve_view(context: Rc<GroupContext>, view: AttachedView, outbox: ViewOutbox) {
    let AttachedView {
        viewport,
        sources,
        text_context,
        startup,
        native_modules,
        commands,
        metrics,
        scroll,
        cancel,
    } = view;
    let _cancel = cancel.clone().drop_guard();
    let ViewSources {
        base_url: _,
        config,
        fonts: _,
        default_font_family: _,
        fallback_fonts: _,
        locale: _,
        style_sheets: _,
        entry: _,
        card_url,
        background_entry,
        init_data,
        initial_processor,
        global_props,
        screen,
        device,
        #[cfg(feature = "devtools")]
            devtools: _,
    } = sources;
    let ingredients = DocumentIngredients {
        viewport,
        config,
        text_context,
        style_pool: context.style_pool.clone(),
    };
    let StartupSources { sheets, entry } = startup;
    let entry_url = entry.url.clone();
    let page = Page::new(context, outbox, metrics.clone(), scroll, cancel);
    drop(run_job(&page, JobKind::Start, move |page| {
        page.open_realm(
            ingredients,
            RealmStartup {
                sheets,
                screen,
                device,
                entry: entry_url,
                card: card_url,
                background_entry,
                initial_processor,
                init_data,
                global_props,
                native_modules,
            },
        );
        Some(())
    }));
    owner::spawn(&page, load_entry(Rc::clone(&page), entry));
    owner::spawn(&page, consume_commands(Rc::clone(&page), commands));
    owner::spawn(&page, consume_metrics(Rc::clone(&page), metrics));
    owner::run_owner(&page).await;
}

fn burst<T, C: FromIterator<T>>(receiver: &mut mpsc::UnboundedReceiver<T>, first: T) -> C {
    let queued = receiver.len();
    let rest = std::iter::from_fn(|| receiver.try_recv().ok()).take(queued);
    std::iter::once(first).chain(rest).collect()
}

async fn consume_commands(page: Rc<Page>, mut commands: mpsc::UnboundedReceiver<ToMain>) {
    while let Some(first) = commands.recv().await {
        if page.outbox.is_cancelled() {
            owner::end(&page);
            return;
        }
        page.apply(burst(&mut commands, first)).await;
    }
    owner::end(&page);
}

async fn consume_metrics(page: Rc<Page>, mut metrics: watch::Receiver<Option<Viewport>>) {
    loop {
        tokio::select! {
            biased;
            () = page.lifetime.token().cancelled() => return,
            changed = metrics.changed() => if changed.is_err() {
                return;
            },
        }
        <Page as Settles>::settle(&page, JobKind::Settle).await;
    }
}

async fn load_entry(page: Rc<Page>, entry: StartupSource) {
    let StartupSource { url, answer } = entry;
    let answered = owner::await_source(answer).await.and_then(|answer| {
        owner::module_answer(&url, answer)
            .and_then(|(response, source)| Ok((absolute_response(&url, response)?, source)))
            .map_err(|reason| LynxViewError::Script(platform_script_error(reason)))
    });
    let completing = Rc::clone(&page);
    owner::enter(&page, JobKind::Entry, move |runtime, js| {
        let completed = answered.and_then(|(response_url, module)| {
            runtime.complete_entry(js, &response_url, module.body())
        });
        match completed {
            Ok(Ok(())) => {}
            _ if completing.outbox.is_cancelled() => owner::end(&completing),
            Ok(Err(error)) => policy::report(&completing, Scene::Boot, error.into_script_error()),
            Err(error) => owner::terminal(&completing, EngineEvent::StartupFailed(error)),
        }
    })
    .await;
}

fn absolute_response(url: &str, response: String) -> Result<String, String> {
    match url::Url::parse(&response) {
        Ok(_) => Ok(response),
        Err(_) => Err(format!(
            "the fetcher answered {url} from {response:?}, which is not an absolute URL"
        )),
    }
}

async fn load_font_face(page: Rc<Page>, request: terminus::link::FontFaceRequest) {
    let terminus::link::FontFaceRequest { family, sources } = request;
    let mut loaded = None;
    for source in sources {
        let terminus::link::FontFaceSource::Url(url) = source else {
            continue;
        };
        if page.ended() {
            return;
        }
        if let Ok(LoadedSource::Font(blob)) =
            request_source(&page.outbox, SourceRequest::Font { url }).await
        {
            loaded = Some(blob);
            break;
        }
    }
    let Some(blob) = loaded else {
        return;
    };
    owner::enter(&page, JobKind::FontFace, move |runtime, _| {
        runtime.register_font_face(&family, blob);
    })
    .await;
}

async fn consume_worker_events(page: Rc<Page>) {
    loop {
        let event = tokio::select! {
            biased;
            () = page.lifetime.token().cancelled() => return,
            event = poll_fn(|cx| {
                page.worker_events
                    .borrow_mut()
                    .as_mut()
                    .expect("the live realm installed its Worker inbox")
                    .poll_recv(cx)
            }) => event,
        };
        let Some(first) = event else {
            return;
        };
        let events: SmallVec<[WorkerEvent; 1]> = burst(
            page.worker_events
                .borrow_mut()
                .as_mut()
                .expect("the live realm installed its Worker inbox"),
            first,
        );
        let delivering = Rc::clone(&page);
        owner::enter(&page, JobKind::WorkerEvent, move |runtime, js| {
            for WorkerEvent { key, payload } in events {
                if delivering.ended() {
                    break;
                }
                if let Err(error) = runtime.dispatch_worker_event(js, key, payload) {
                    policy::report(&delivering, Scene::Listener, error.into_script_error());
                }
            }
        })
        .await;
    }
}

#[cfg(feature = "devtools")]
async fn serve_devtools(
    page: Rc<Page>,
    mut messages: mpsc::UnboundedReceiver<String>,
    outlet: Arc<crate::devtools::Outlet>,
) {
    while let Some(text) = messages.recv().await {
        let outlet = Arc::clone(&outlet);
        let reporting = Rc::clone(&page);
        owner::queue(&page, JobKind::Devtools, move |runtime, js| {
            if let Err(error) = runtime.devtools_message(js, &outlet, &text) {
                policy::report(&reporting, Scene::Devtools, error);
            }
        });
    }
    owner::queue(&page, JobKind::Devtools, move |runtime, _| {
        runtime.devtools_end(&outlet);
    });
}

async fn request_source(
    outbox: &ViewOutbox,
    request: SourceRequest,
) -> Result<LoadedSource, LynxViewError> {
    owner::await_source(outbox.request_source(request)).await
}

pub(crate) const DEFERRED_COLLECTION_MAX_AGE: Duration = Duration::from_millis(250);

struct PendingPage {
    page: Weak<Page>,
    removals: u32,
    epoch: u64,
}

struct DeferredGcState {
    pages: Vec<PendingPage>,
    first_pending_at: Option<ClockInstant>,
}

pub(super) struct DeferredGc {
    state: RefCell<DeferredGcState>,
    deadline: watch::Sender<Option<ClockInstant>>,
    #[cfg(test)]
    test_clock: Cell<Option<ClockInstant>>,
}

impl DeferredGc {
    pub(super) fn new() -> Self {
        Self {
            state: RefCell::new(DeferredGcState {
                pages: Vec::new(),
                first_pending_at: None,
            }),
            deadline: watch::channel(None).0,
            #[cfg(test)]
            test_clock: Cell::new(None),
        }
    }

    #[cfg_attr(
        not(test),
        expect(clippy::unused_self, reason = "test builds read test_clock")
    )]
    fn now(&self) -> ClockInstant {
        #[cfg(test)]
        if let Some(now) = self.test_clock.get() {
            return now;
        }
        ClockInstant::now()
    }

    fn set_deadline(&self, next: Option<ClockInstant>) {
        self.deadline.send_if_modified(|armed| {
            if *armed == next {
                return false;
            }
            *armed = next;
            true
        });
    }

    fn update(
        &self,
        page: &Rc<Page>,
        removals: u32,
        epoch: u64,
        frame_busy: bool,
        now: ClockInstant,
    ) {
        let mut state = self.state.borrow_mut();
        state.pages.retain(|entry| {
            entry.epoch == epoch && entry.page.upgrade().is_some_and(|p| !p.ended())
        });
        let mut pending_changed = false;
        if let Some(index) = state
            .pages
            .iter()
            .position(|entry| std::ptr::eq(entry.page.as_ptr(), Rc::as_ptr(page)))
        {
            if removals == 0 {
                state.pages.swap_remove(index);
            } else {
                if state.pages[index].removals != removals {
                    pending_changed = true;
                }
                state.pages[index].removals = removals;
            }
        } else if removals > 0 {
            state.pages.push(PendingPage {
                page: Rc::downgrade(page),
                removals,
                epoch,
            });
            pending_changed = true;
        }
        let total_pending = state
            .pages
            .iter()
            .fold(0u32, |total, entry| total.saturating_add(entry.removals));
        if total_pending == 0 {
            state.first_pending_at = None;
            self.set_deadline(None);
            return;
        }
        let first = *state.first_pending_at.get_or_insert(now);
        let max_deadline = first + DEFERRED_COLLECTION_MAX_AGE;
        if total_pending >= SOFT_WATERMARK_REMOVALS || now >= max_deadline {
            self.set_deadline(Some(now));
        } else if pending_changed || frame_busy || self.deadline.borrow().is_none() {
            let next = (now + DEFERRED_COLLECTION_DELAY).min(max_deadline);
            self.set_deadline(Some(next));
        }
    }

    fn remove_page(&self, page: &Page) {
        let mut state = self.state.borrow_mut();
        state.pages.retain(|entry| {
            !std::ptr::eq(entry.page.as_ptr(), page) && entry.page.strong_count() > 0
        });
        if state.pages.is_empty() {
            state.first_pending_at = None;
            self.set_deadline(None);
        }
    }

    fn take_target(&self) -> Option<(Rc<Page>, u64)> {
        let mut state = self.state.borrow_mut();
        state
            .pages
            .retain(|entry| entry.page.upgrade().is_some_and(|p| !p.ended()));
        let target = state
            .pages
            .iter()
            .find_map(|entry| entry.page.upgrade().map(|page| (page, entry.epoch)));
        if target.is_none() {
            state.first_pending_at = None;
        }
        self.set_deadline(None);
        target
    }

    fn rearm_if_pending(&self) {
        let mut state = self.state.borrow_mut();
        state
            .pages
            .retain(|entry| entry.page.upgrade().is_some_and(|p| !p.ended()));
        if state.pages.is_empty() {
            state.first_pending_at = None;
            self.set_deadline(None);
        } else {
            self.set_deadline(Some(self.now()));
        }
    }

    pub(super) async fn wait_due(&self) -> (Rc<Page>, u64) {
        let mut deadlines = self.deadline.subscribe();
        let mut armed: Option<ClockInstant> = None;
        let mut sleep = pin!(crate::clock::sleep_until(ClockInstant::now()));
        loop {
            let deadline = *deadlines.borrow_and_update();
            if deadline != armed {
                if let Some(deadline) = deadline {
                    sleep.set(crate::clock::sleep_until(deadline));
                }
                armed = deadline;
            }
            tokio::select! {
                () = &mut sleep, if armed.is_some() => {
                    armed = None;
                    if let Some(target) = self.take_target() {
                        return target;
                    }
                }
                changed = deadlines.changed() => {
                    if changed.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
            }
        }
    }

    pub(super) async fn run_due(&self, page: Rc<Page>, expected_epoch: u64) {
        let report_page = Rc::downgrade(&page);
        let ran = owner::enter(&page, JobKind::GarbageCollect, move |runtime, js| {
            runtime.sync_gc_epoch(js);
            if js.gc_epoch() == expected_epoch
                && let Err(error) = runtime.collect_garbage(js)
                && let Some(page) = report_page.upgrade()
            {
                policy::report(&page, Scene::Collect, error.into_script_error());
            }
        });
        drop(page);
        if ran.await.is_none() {
            self.rearm_if_pending();
        }
    }

    #[cfg(test)]
    pub(super) fn pause_clock(&self, now: ClockInstant) {
        self.test_clock.set(Some(now));
    }

    #[cfg(test)]
    pub(super) fn advance_clock(&self, delta: Duration) -> ClockInstant {
        let next = self.now() + delta;
        self.test_clock.set(Some(next));
        next
    }

    #[cfg(test)]
    pub(super) fn armed_deadline(&self) -> Option<ClockInstant> {
        *self.deadline.borrow()
    }

    #[cfg(test)]
    pub(super) async fn step_if_due(&self) -> bool {
        let Some(deadline) = *self.deadline.borrow() else {
            return false;
        };
        if self.now() < deadline {
            return false;
        }
        let Some((page, expected_epoch)) = self.take_target() else {
            return false;
        };
        self.run_due(page, expected_epoch).await;
        true
    }
}

#[cfg(test)]
#[path = "page_tests.rs"]
mod page_tests;

#[cfg(test)]
#[path = "font_face_tests.rs"]
mod font_face_tests;

#[cfg(test)]
#[path = "editing_tests.rs"]
mod editing_tests;

#[cfg(test)]
#[path = "pointer_state_tests.rs"]
mod pointer_state_tests;

#[cfg(test)]
#[path = "accessibility_tests.rs"]
mod accessibility_tests;
