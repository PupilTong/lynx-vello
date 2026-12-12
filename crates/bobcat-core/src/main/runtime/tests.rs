use terminus::link::Point2D;
use tokio::sync::mpsc;

use super::commit_policy::CommitHold;
use super::*;
use crate::background::{WorkerCommand, WorkerEvent, WorkerPayload};
use crate::esm::build_main_runtime;
use crate::jobs::JsThread;
use crate::link::{DetachedView, detached_outbox, detached_outbox_probing_style_sheets};
use crate::main::record::write_record_field;
use crate::main::tree::{PageConfig, Viewport};
use crate::main::workers::WorkerFactory;
use crate::view::{NoWakeup, ScriptSource, WorkerId};

fn node_id(bits: u64) -> terminus::link::NodeId {
    terminus::link::NodeId::from_bits(bits).expect("a well-formed packed handle")
}

fn tap() -> Arc<str> {
    Arc::from("tap")
}

fn event_point() -> Point2D<f32> {
    Point2D::new(12.0, 30.0)
}

fn ingredients() -> DocumentIngredients {
    DocumentIngredients::for_test(Viewport::new(393.0, 727.0), PageConfig::default())
}

fn runtime() -> (ScriptRuntime, MainThreadRuntime, DocumentProbe) {
    runtime_over(ingredients())
}

#[test]
fn boot_defers_flush_to_a_microtask_without_draining_between_hooks() {
    let (mut js, mut runtime, elements, mut far) = runtime_over_watching_names(ingredients());
    runtime
        .run_main_thread_script(
            &mut js,
            r"
        globalThis.processData = function() {
            if (this !== globalThis) throw Error('processor receiver');
            // An ordinary object rather than a Promise: the processed result
            // is posted to BTS, and the transport refuses a value structured
            // clone has no encoding for. `ready` still flips in a queued job,
            // so a drain between the hooks is what this detects.
            const result = { value: 42, ready: false };
            Promise.resolve().then(() => { result.ready = true; });
            globalThis.processed = result;
            return result;
        };
        globalThis.renderPage = function(data) {
            if (this !== globalThis || data !== processed || data.ready || data.value !== 42)
                throw Error('processor result was copied or drained before render');
            const page = __CreatePage();
            const view = __CreateView(0);
            __SetInlineStyles(view, 'width:10px;height:10px');
            __AppendElement(page, view);
            Promise.resolve().then(() => {
                __SetInlineStyles(view, 'width:20px;height:10px');
                Promise.resolve().then(() => {
                    __SetInlineStyles(view, 'width:30px;height:10px');
                });
            });
        };
    ",
            "app:///deferred-flush.js",
        )
        .unwrap();
    let tree = elements.tree();
    let view = tree
        .document_element()
        .first_child()
        .expect("rendered view");
    assert_eq!(tree.rounded_layout(view.id()).unwrap().size.width, 20.0);
    assert_eq!(
        view.attribute("style").as_deref(),
        Some("width:30px;height:10px")
    );
    while let Ok(notice) = far.0.notices.try_recv() {
        assert!(
            !matches!(
                notice,
                ViewNotice::Engine(crate::EngineEvent::ScriptReported { .. })
            ),
            "boot reported an error"
        );
    }
}

#[test]
fn a_throwing_processor_reports_and_still_runs_render_and_flush() {
    let (mut js, mut runtime, elements, mut far) = runtime_over_watching_names(ingredients());
    runtime
        .run_main_thread_script(
            &mut js,
            r"
        const initial = lynx.__initData;
        let processorJobRan = false;
        globalThis.processData = () => {
            Promise.resolve().then(() => { processorJobRan = true; });
            throw Error('processor failed');
        };
        globalThis.renderPage = data => {
            if (data !== initial || processorJobRan)
                throw Error('processor failure changed the result or ran jobs before render');
            const page = __CreatePage();
            __AppendElement(page, __CreateView(0));
        };
    ",
            "app:///processor-error.js",
        )
        .unwrap();
    let tree = elements.tree();
    let view = tree
        .document_element()
        .first_child()
        .expect("rendered after processor failure");
    assert!(
        tree.rounded_layout(view.id()).is_some(),
        "boot still flushed"
    );
    let reports: Vec<_> = std::iter::from_fn(|| far.0.notices.try_recv().ok())
        .filter_map(|notice| match notice {
            ViewNotice::Engine(crate::EngineEvent::ScriptReported { message, .. }) => Some(message),
            _ => None,
        })
        .collect();
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert!(reports[0].contains("processor failed"));
}

#[test]
fn lepus_chunks_load_per_call_and_defer_jobs_to_the_checkpoint() {
    let (mut js, mut runtime, _elements, far) = runtime_over_watching_names(ingredients());
    let mut notices = far.0.notices;
    let host = std::thread::spawn(move || {
        for call in 1..=2 {
            let (url, completion) = requested_module(&mut notices);
            assert_eq!(url, "app:///chunks.js/worklet.js", "call {call}");
            completion.complete(Ok(module_source(
                r"
                globalThis.executions = (globalThis.executions ?? 0) + 1;
                var chunkLocal = true;
                globalThis.chunkRuntime = lynx;
                globalThis.chunkPAPI = __CreateView;
                Promise.resolve().then(() => { globalThis.chunkJob = true; });
                ",
                "app:///chunks.js/worklet.js",
            )));
        }
        let (url, completion) = requested_module(&mut notices);
        assert_eq!(url, "app:///chunks.js/missing.js");
        completion.complete(Err(crate::resource::unanswered_source().into()));
        notices
    });
    runtime
        .run_main_thread_script(
            &mut js,
            r"
        if ((0, eval)('typeof lynx') !== 'undefined'
            || (0, eval)('typeof __CreateView') !== 'undefined')
            throw Error('runtime/PAPI imports were also installed as global bindings');
        if (globalThis.executions !== undefined)
            throw Error('a chunk ran before it was asked for');
        if (!__LoadLepusChunk('worklet', {}) || !__LoadLepusChunk('worklet', {}))
            throw Error('chunk not found');
        if (globalThis.executions !== 2)
            throw Error('a chunk runs on every call: ' + globalThis.executions);
        if (globalThis.chunkRuntime !== lynx || globalThis.chunkPAPI !== __CreateView)
            throw Error('the chunk was given other bindings than the entry');
        if (typeof chunkLocal !== 'undefined' || 'chunkLocal' in globalThis)
            throw Error('a chunk var leaked out of its own call');
        if (globalThis.chunkJob)
            throw Error('a job ran while the load had this job parked');
        if (__LoadLepusChunk('missing', {}))
            throw Error('a chunk this page does not carry was found');
        if (__LoadLepusChunk('worklet', {dynamicComponentEntry: 'app:///other.js'}))
            throw Error('a foreign entry was answered, or asked for');
        globalThis.renderPage = () => {
            if (!globalThis.chunkJob) throw Error('enclosing checkpoint lost chunk jobs');
        };
        ",
            "app:///chunks.js",
        )
        .unwrap();
    let mut notices = host.join().unwrap();
    while let Ok(notice) = notices.try_recv() {
        assert!(
            !matches!(
                notice,
                ViewNotice::Engine(crate::EngineEvent::ScriptReported { .. })
            ),
            "MTS execution reported an error"
        );
    }
}

#[test]
fn mts_imported_inputs_follow_global_props_updates() {
    let (mut js, mut runtime, _elements, mut far) = runtime_over_watching_names(ingredients());
    runtime
        .run_main_thread_script(
            &mut js,
            r"
        const state = {readProps: () => __globalProps};
        globalThis.scriptInputs = state;
        globalThis.updateGlobalProps = props => { state.updated = props; };
        if (state.readProps() !== __globalProps) throw Error('entry inputs');
    ",
            "app:///script-inputs.js",
        )
        .unwrap();
    runtime.evaluate_module(&mut js, &card_entry(r#"
        import {__BobcatUpdateGlobalProps} from 'bobcat:runtime';
        const oldProps = scriptInputs.readProps();
        __BobcatUpdateGlobalProps('{"next":2}');
        if (scriptInputs.readProps() !== __globalProps || __globalProps === oldProps || __globalProps.next !== 2)
            throw Error('Script props binding did not follow its module export');
        if (scriptInputs.updated !== __globalProps)
            throw Error('global-object lifecycle hook was not found');
    "#), "app:///update-script-inputs.js", "updating imported props").unwrap();
    while let Ok(notice) = far.0.notices.try_recv() {
        if let ViewNotice::Engine(crate::EngineEvent::ScriptReported { message, .. }) = notice {
            panic!("{message}");
        }
    }
}

fn text_runtime() -> (ScriptRuntime, MainThreadRuntime, DocumentProbe) {
    const AHEM: &[u8] = include_bytes!("../../../../seldon/tests/fixtures/Ahem.ttf");

    let mut text = terminus::link::TextContext::new();
    assert_eq!(
        text.register_fonts(terminus::link::FontBlob::from_static(AHEM)),
        1
    );
    assert!(text.set_locale("en-US"));
    runtime_over(DocumentIngredients {
        text_context: text,
        ..ingredients()
    })
}

fn runtime_over(
    ingredients: DocumentIngredients,
) -> (ScriptRuntime, MainThreadRuntime, DocumentProbe) {
    let (js_runtime, runtime, elements, _) = runtime_over_watching_names(ingredients);
    (js_runtime, runtime, elements)
}

struct DocumentProbe {
    slot: Rc<RefCell<DocumentSlot>>,
    _workers: mpsc::UnboundedReceiver<WorkerCommand>,
    _worker_events: mpsc::UnboundedReceiver<WorkerEvent>,
    _thread: Rc<JsThread>,
}

impl DocumentProbe {
    fn tree(&self) -> RefMut<'_, LynxDocument> {
        RefMut::filter_map(self.slot.borrow_mut(), |slot| slot.document.as_mut())
            .ok()
            .expect("the realm has created its document")
    }
}

struct PublishedNames(DetachedView);

impl PublishedNames {
    fn contains(&mut self, name: &str) -> bool {
        self.0.published.sync();
        self.0.published.has_listener(name)
    }

    fn names(&mut self) -> Vec<String> {
        self.0.published.sync();
        let mut names: Vec<String> = self
            .0
            .published
            .listener_names()
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        names.sort();
        names
    }
}

fn runtime_over_watching_names(
    ingredients: DocumentIngredients,
) -> (
    ScriptRuntime,
    MainThreadRuntime,
    DocumentProbe,
    PublishedNames,
) {
    runtime_over_watching_names_probing(ingredients, None)
}

fn runtime_over_watching_names_probing(
    ingredients: DocumentIngredients,
    probe: Option<crate::resource::StyleSheetProbe>,
) -> (
    ScriptRuntime,
    MainThreadRuntime,
    DocumentProbe,
    PublishedNames,
) {
    let (outbox, far_end) = detached_outbox_probing_style_sheets(Arc::new(NoWakeup), probe);
    let mut js_runtime = build_main_runtime().expect("the test runtime builds");
    let (workers, inbox) = mpsc::unbounded_channel();
    let thread = JsThread::new();
    let viewport = ingredients.viewport;
    let (runtime, worker_events) = MainThreadRuntime::new(
        &mut js_runtime,
        ingredients,
        bound_metrics(viewport),
        outbox,
        &WorkerFactory::new(workers, Arc::default()),
        thread.handle(),
        RealmStartup::default(),
    )
    .expect("main-thread runtime");
    let probe = DocumentProbe {
        slot: Rc::clone(&runtime.slot),
        _workers: inbox,
        _worker_events: worker_events,
        _thread: thread,
    };
    (js_runtime, runtime, probe, PublishedNames(far_end))
}

fn two_view_group() -> (
    ScriptRuntime,
    MainThreadRuntime,
    MainThreadRuntime,
    GroupFarEnds,
) {
    two_view_group_with([RealmStartup::default(), RealmStartup::default()])
}

fn two_view_group_with(
    pages: [RealmStartup; 2],
) -> (
    ScriptRuntime,
    MainThreadRuntime,
    MainThreadRuntime,
    GroupFarEnds,
) {
    let mut js_runtime = build_main_runtime().expect("the test runtime builds");
    let mut views = Vec::new();
    let mut ends = GroupFarEnds::default();
    let (workers, inbox) = mpsc::unbounded_channel();
    ends.workers = Some(inbox);
    let workers = WorkerFactory::new(workers, Arc::clone(&ends.trapped));
    let thread = JsThread::new();
    ends.thread = Some(Rc::clone(&thread));
    for startup in pages {
        let (outbox, far_end) = detached_outbox(Arc::new(NoWakeup));
        let (runtime, worker_events) = MainThreadRuntime::new(
            &mut js_runtime,
            ingredients(),
            bound_metrics(Viewport::new(393.0, 727.0)),
            outbox,
            &workers,
            thread.handle(),
            startup,
        )
        .expect("main-thread runtime");
        ends.views.push(far_end);
        ends.worker_events.push(worker_events);
        views.push(runtime);
    }
    let second = views.pop().expect("the second view");
    let first = views.pop().expect("the first view");
    (js_runtime, first, second, ends)
}

#[derive(Default)]
struct GroupFarEnds {
    views: Vec<DetachedView>,
    workers: Option<mpsc::UnboundedReceiver<WorkerCommand>>,
    trapped: Arc<std::sync::atomic::AtomicBool>,
    worker_events: Vec<mpsc::UnboundedReceiver<WorkerEvent>>,
    thread: Option<Rc<JsThread>>,
}

#[test]
fn constructing_a_worker_asks_the_host_for_nothing_and_records_its_id_and_url() {
    let (mut js, mut first, _second, mut ends) = two_view_group();
    first
        .run_main_thread_script(
            &mut js,
            r"
            import { Worker } from 'bobcat-internal';
            globalThis.workers = [
                new Worker('bobcat:bts'), new Worker('./w.js'), new Worker('bobcat:timers'),
            ];
            ",
            "app:///workers.js",
        )
        .expect("the entry constructs the three workers");
    let workers = ends.workers.as_mut().expect("the group's worker inbox");
    let mut start = || {
        let Ok(WorkerCommand::Start(start)) = workers.try_recv() else {
            panic!("each `new Worker` sent one Start")
        };
        start
    };
    let (scripted, fetched, engine, background) = (start(), start(), start(), start());
    for (start, url) in [
        (&scripted, "bobcat:bts"),
        (&fetched, "app:///w.js"),
        (&engine, "bobcat:timers"),
        (&background, "bobcat:bts"),
    ] {
        assert_eq!(start.url, url);
        assert_eq!(
            first.workers.source_of(start.key),
            Some(ScriptSource::Worker {
                id: WorkerId::from(start.key),
                url: url.into(),
            }),
            "the worker at {url}"
        );
    }
    assert_ne!(
        first.workers.source_of(scripted.key),
        first.workers.source_of(background.key),
        "two workers over one URL have different ids"
    );
    while let Ok(notice) = ends.views[0].notices.try_recv() {
        assert!(
            !matches!(notice, ViewNotice::RequestSource { .. }),
            "constructing a worker asks the host for nothing, whatever its URL"
        );
    }
}

#[test]
fn a_worker_constructed_after_its_thread_trapped_is_sent_no_start() {
    let (mut js, mut first, _second, mut ends) = two_view_group();
    ends.trapped
        .store(true, std::sync::atomic::Ordering::Release);
    first
        .run_main_thread_script(
            &mut js,
            r"
            import { Worker } from 'bobcat-internal';
            globalThis.worker = new Worker('./w.js');
            ",
            "app:///workers.js",
        )
        .expect("the entry constructs its worker");
    let events = &mut ends.worker_events[0];
    let failed: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
        .map(|event| {
            assert!(
                matches!(event.payload, WorkerPayload::Failed(_)),
                "a worker constructed on a trapped thread has failed"
            );
            (event.key, first.workers.source_of(event.key))
        })
        .collect();
    let [(entry_key, entry_named), (boot_key, boot_named)] = failed.as_slice() else {
        panic!("the entry's worker failed at its construction, then boot's BTS: {failed:?}");
    };
    assert_eq!(
        *entry_named,
        Some(ScriptSource::Worker {
            id: WorkerId::from(*entry_key),
            url: "app:///w.js".into(),
        })
    );
    assert_eq!(
        *boot_named,
        Some(ScriptSource::Worker {
            id: WorkerId::from(*boot_key),
            url: "bobcat:bts".into(),
        })
    );
    let workers = ends.workers.as_mut().expect("the group's worker inbox");
    assert!(
        matches!(workers.try_recv(), Err(mpsc::error::TryRecvError::Empty)),
        "a thread that has trapped is sent no `Start`"
    );
    while let Ok(notice) = ends.views[0].notices.try_recv() {
        assert!(
            !matches!(notice, ViewNotice::WorkerCreated { .. }),
            "the view is not told of a worker that was sent nowhere"
        );
    }
}

#[test]
fn page_data_is_parsed_by_the_realm_it_was_given_to() {
    let (mut js, mut first, mut second, _workers) = two_view_group_with([
        RealmStartup {
            initial_processor: String::new(),
            init_data: Some(r#"{"count": 2, "text": "中文 🦀"}"#.to_owned()),
            global_props: Some(r#"{"theme": "dark"}"#.to_owned()),
            native_modules: String::new(),
            ..RealmStartup::default()
        },
        RealmStartup::default(),
    ]);
    first
        .run_main_thread_script(
            &mut js,
            r"
            if (__globalProps.theme !== 'dark' || lynx.__globalProps !== __globalProps) {
              throw new Error('global props: ' + JSON.stringify(__globalProps));
            }
            globalThis.processData = function (data) {
              if (data.count !== 2 || data.text !== '中文 🦀') {
                throw new Error('init data: ' + JSON.stringify(data));
              }
              return { count: data.count };
            };
            globalThis.renderPage = function (processed) {
              if (processed.count !== 2) throw new Error('renderPage got ' + processed);
            };
            ",
            "app:///first.js",
        )
        .expect("the first view boots over its page data");
    second
        .run_main_thread_script(
            &mut js,
            r"
            if (JSON.stringify(__globalProps) !== '{}' || lynx.__globalProps !== __globalProps) {
              throw new Error('global props: ' + JSON.stringify(__globalProps));
            }
            globalThis.renderPage = function (data) {
              if (JSON.stringify(data) !== '{}') throw new Error('init data: ' + JSON.stringify(data));
            };
            ",
            "app:///second.js",
        )
        .expect("a view given no page data boots over empty objects");
}

#[test]
fn malformed_page_data_fails_boot_before_the_entry_runs() {
    let (mut js, first, second, _workers) = two_view_group_with([
        RealmStartup {
            initial_processor: String::new(),
            init_data: Some("{".to_owned()),
            global_props: None,
            native_modules: String::new(),
            ..RealmStartup::default()
        },
        RealmStartup {
            initial_processor: String::new(),
            init_data: None,
            global_props: Some("[1,".to_owned()),
            native_modules: String::new(),
            ..RealmStartup::default()
        },
    ]);
    for (mut runtime, named) in [
        (first, "initData is not valid JSON"),
        (second, "globalProps is not valid JSON"),
    ] {
        let failure = runtime
            .run_main_thread_script(&mut js, "globalThis.entered = true;", "app:///main.js")
            .expect_err("page data that is not JSON fails boot");
        assert!(failure.to_string().contains(named), "{failure}");
        runtime
            .evaluate_module(
                &mut js,
                "if (globalThis.entered) throw new Error('the entry ran');",
                "app:///verify.js",
                "verifying",
            )
            .expect("the entry never loaded");
    }
}

#[test]
fn initial_values_reach_each_view_before_its_entry_and_render() {
    let (mut js, mut first, mut second, _workers) = two_view_group_with([
        RealmStartup {
            initial_processor: String::new(),
            init_data: Some(
                serde_json::json!({
                    "count": 42, "text": "中文", "items": [null, false, -1.25, "中文\0🦀", [], {}],
                    "__proto__": {"polluted": true}, "large": u64::MAX,
                })
                .to_string(),
            ),
            global_props: Some(serde_json::json!({"theme": "dark"}).to_string()),
            native_modules: String::new(),
            ..RealmStartup::default()
        },
        RealmStartup {
            initial_processor: String::new(),
            init_data: Some("null".to_owned()),
            global_props: None,
            native_modules: String::new(),
            ..RealmStartup::default()
        },
    ]);
    first.core.engine.collect_garbage(&mut js).unwrap();
    first.run_main_thread_script(&mut js, r"
        if (lynx.__initData.count !== 42 || lynx.__initData.text !== '中文') throw Error('entry data');
        const data = lynx.__initData;
        if (data.items[0] !== null || data.items[1] !== false || data.items[2] !== -1.25 ||
            data.items[3] !== '中文\0🦀' || !Array.isArray(data.items[4]) ||
            Object.keys(data.items[5]).length !== 0 || !Object.hasOwn(data, '__proto__') ||
            data.polluted !== undefined || typeof data.large !== 'number' ||
            data.large !== 18446744073709551615) throw Error('JSON conversion');
        if (lynx.__globalProps.theme !== 'dark' || __globalProps !== lynx.__globalProps) throw Error('entry props');
        globalThis.processData = data => {
            if (data !== lynx.__initData) throw Error('different render data');
            return {count: data.count + 1};
        };
        globalThis.renderPage = data => {
            if (data.count !== 43) throw Error('processed render data');
        };
    ", "app:///first.js").unwrap();
    second
        .run_main_thread_script(
            &mut js,
            r"
        if (lynx.__initData !== null) throw Error('null changed');
        if (Object.keys(lynx.__globalProps).length) throw Error('sibling props leaked');
        globalThis.renderPage = data => { if (data !== null) throw Error('null render data'); };
    ",
            "app:///second.js",
        )
        .unwrap();
}

#[test]
fn entry_initialization_cannot_replace_the_host_render_argument() {
    let (mut js, mut first, mut second, _workers) = two_view_group_with([
        RealmStartup {
            initial_processor: String::new(),
            init_data: Some(r#"{"showInitial":false}"#.to_owned()),
            global_props: None,
            native_modules: String::new(),
            ..RealmStartup::default()
        },
        RealmStartup {
            initial_processor: String::new(),
            init_data: Some("null".to_owned()),
            global_props: None,
            native_modules: String::new(),
            ..RealmStartup::default()
        },
    ]);
    first
        .run_main_thread_script(
            &mut js,
            r"
        const original = lynx.__initData;
        // React's MTS bootstrap writes this before installing renderPage.
        lynx.__initData = {};
        await Promise.resolve();
        globalThis.processData = data => {
            if (data !== original || data.showInitial !== false) throw Error('host data lost');
            return {processed: true};
        };
        globalThis.renderPage = data => {
            if (data.processed !== true) throw Error('processor result lost');
        };
    ",
            "app:///first.js",
        )
        .unwrap();
    second
        .run_main_thread_script(
            &mut js,
            r"
        lynx.__initData = {replacement:true};
        const engine = lynx.getEngine();
        engine.addEventListener('__RenderPage', event => {
            if (event.data[0] !== null) throw Error('host null replaced by entry');
        });
    ",
            "app:///second.js",
        )
        .unwrap();
}

#[test]
fn a_failed_boot_leaves_the_group_s_other_view_alone() {
    let (mut js_runtime, mut first, mut second, _workers) = two_view_group();

    let failure = first
        .run_main_thread_script(
            &mut js_runtime,
            r"
                Promise.reject(new Error('first view: floating'));
                throw new Error('first view: boot');
                ",
            "app:///first.js",
        )
        .expect_err("the first view's entry throws");
    assert!(
        failure.to_string().contains("first view"),
        "the first view hears its own failure: {failure}"
    );

    second
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.seen = [];
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  globalThis.held = [page];
                  __AddEventListener(page, 'tap', () => seen.push('tap'), {});
                  setTimeout(() => seen.push('timer'), 0);
                };
                ",
            "app:///second.js",
        )
        .expect("the second view boots on a runtime the first one failed on");

    assert!(
        second
            .dispatch_for_test(&mut js_runtime, node_id(2), &tap(), event_point())
            .expect("the second view's dispatch is not the first view's failure"),
        "the second view's realm published the dispatch export"
    );
    assert!(
        second.run_due_timers(&mut js_runtime).is_empty(),
        "the second view's timer callback is not the first view's failure"
    );

    second
        .evaluate_module(
            &mut js_runtime,
            "if (seen.join('|') !== 'tap|timer') throw new Error(seen.join('|'));",
            "app:///verify.js",
            "verifying",
        )
        .expect("both entry points ran, and ran the second view's own code");
}

#[test]
fn element_papi_boot_builds_the_private_tree() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  __AppendElement(page, __CreateView(0));
                };
                ",
            "app:///main.js",
        )
        .expect("boot");

    assert!(elements.tree().get(node_id(3)).is_some());
}

#[test]
fn boot_dispatches_render_page_when_the_entry_has_no_global_function() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                const engine = lynx.getEngine();
                const page = __CreatePage('card', 0);
                globalThis.processData = function () {
                  return {count:42};
                };
                engine.addEventListener('__RenderPage', function (event) {
                  if (this !== engine || event.type !== '__RenderPage' || event.data[0].count !== 42) {
                    throw new Error('the engine render event lost its target or processed data');
                  }
                  __AppendElement(page, __CreateView(0));
                });
                ",
            "app:///engine-render.js",
        )
        .expect("engine render-event boot");

    assert!(elements.tree().get(node_id(3)).is_some());
}

#[test]
fn boot_allows_an_entry_with_neither_render_path() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            "if ('renderPage' in globalThis) throw new Error('unexpected global');",
            "app:///no-render.js",
        )
        .expect("an entry is not required to assign renderPage or register a listener");

    assert!(
        elements.tree().document_element().child_ids().is_empty(),
        "an unhandled render event must leave the permanent page empty"
    );
}

#[test]
fn boot_awaits_the_esm_entry_before_rendering_once() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                import { __CreateView as createView } from 'bobcat:element';
                await Promise.resolve();
                if (typeof globalThis.__CreateView !== 'undefined') {
                  throw new Error('Element PAPI must be ESM-only');
                }
                globalThis.renderPage = () => { throw Error('engine listener must take precedence'); };
                let renderCount = 0;
                lynx.getEngine().addEventListener('__RenderPage', function () {
                  renderCount += 1;
                  if (renderCount !== 1) {
                    throw new Error('renderPage ran more than once');
                  }
                  const page = __CreatePage('card', 0);
                  __AppendElement(page, createView(0));
                });
                ",
            "app:///async-entry.mjs",
        )
        .expect("top-level-await entry boot");

    assert!(elements.tree().get(node_id(3)).is_some());
}

#[test]
fn imported_runtime_bindings_supply_bridges_without_globals() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                if (lynx.SystemInfo !== SystemInfo || !Object.isFrozen(SystemInfo)) {
                  throw new Error('SystemInfo must be one frozen shared snapshot');
                }
                if (lynx.__globalProps !== __globalProps) {
                  throw new Error('the bare and lynx global props must share identity');
                }
                if (JSON.stringify(lynx.__initData) !== '{}') {
                  throw new Error('omitted init data must be an empty object');
                }
                if (NativeModules !== undefined) {
                  throw new Error('the imported native-module sentinel must be undefined');
                }
                for (const name of [
                  'lynx', 'SystemInfo', '__globalProps', 'NativeModules',
                  '_AddEventListener', '_ReportError', '_SetSourceMapRelease',
                  '__OnLifecycleEvent', 'bobcat'
                ]) {
                  if (name in globalThis) {
                    throw new Error(name + ' must be supplied only by the injected import');
                  }
                }
                if (typeof lynxCoreInject !== 'undefined') {
                  throw new Error('the background-thread injection must not leak into this realm');
                }
                if (typeof globDynamicComponentEntry !== 'undefined') {
                  throw new Error('the dynamic-chunk entry must not leak into the card realm');
                }
                const scoped = __CreateView(0);
                if (typeof __SetCSSId !== 'function' ||
                    __SetCSSId([scoped], 3, 'entry') !== undefined ||
                    __GetAttributeByName(scoped, 'l-css-id') !== '3' ||
                    __GetAttributeByName(scoped, 'l-e-name') !== null) {
                  throw new Error('the scoped-style PAPI must write l-css-id and no entry name');
                }
                __SetCSSId([scoped], 0);
                if (__GetAttributeByName(scoped, 'l-css-id') !== null) {
                  throw new Error('css id 0 must remove l-css-id');
                }

                const core = lynx.getCoreContext();
                const js = lynx.getJSContext();
                const native = lynx.getNative();
                if (core === js || core === native || js === native) {
                  throw new Error('the three context directions must remain distinct');
                }
                for (const [name, context, again] of [
                  ['core', core, lynx.getCoreContext()],
                  ['js', js, lynx.getJSContext()],
                  ['native', native, lynx.getNative()]
                ]) {
                  if (context !== again) {
                    throw new Error(name + ' context identity must be stable');
                  }
                  context.postMessage({});
                  context.addEventListener('ignored', function () {});
                  context.removeEventListener('ignored', function () {});
                  if (context.dispatchEvent({ type: 'ignored', data: {} }) !== (name === 'js' ? 0 : 3)) {
                    throw new Error(name + ' context returned the wrong delivery result');
                  }
                }

                const emitter = lynx.getJSModule('GlobalEventEmitter');
                if (emitter !== lynx.getJSModule('GlobalEventEmitter') ||
                    lynx.getJSModule('missing') !== undefined) {
                  throw new Error('only the stable empty global-event module is exposed');
                }
                for (const method of [
                  'addListener', 'removeListener', 'removeAllListeners',
                  'emit', 'trigger', 'toggle'
                ]) {
                  emitter[method]('ignored', function () {});
                }

                if (lynx.performance.isProfileRecording() !== false ||
                    lynx.performance.profileFlowId() !== 0) {
                  throw new Error('the profile members must stay inert');
                }
                // The pipeline hooks are backed by the view's registry: a
                // fresh decimal id per call, carrying no timestamps.
                const first = lynx.performance._generatePipelineOptions();
                const second = lynx.performance._generatePipelineOptions();
                if (typeof first.pipelineID !== 'string' || first.needTimestamps !== false ||
                    Object.keys(first).join() !== 'pipelineID,needTimestamps' ||
                    Number(second.pipelineID) !== Number(first.pipelineID) + 1) {
                  throw new Error('pipeline options: ' + JSON.stringify([first, second]));
                }
                lynx.performance._onPipelineStart(first.pipelineID, first);
                lynx.performance._markTiming(first.pipelineID, 'diffVdomStart');
                _AddEventListener('ignored', function () {});
                _ReportError(new Error('ignored'));
                _SetSourceMapRelease({ release: 'ignored' });
                __OnLifecycleEvent(['ignored', {}]);

                globalThis.renderPage = function () {
                  __CreatePage('card', 0);
                };
                ",
            "app:///runtime-imports.mjs",
        )
        .expect("imported runtime bindings");
}

#[test]
fn get_engine_returns_one_event_target_with_standard_listener_identity() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                const engine = lynx.getEngine();
                if (engine !== lynx.getEngine() ||
                    Object.prototype.toString.call(engine) !== '[object EventTarget]') {
                  throw new Error('getEngine must return one stable EventTarget');
                }
                const probe = { type: 'probe', data: 7 };
                const calls = [];
                function listener(event) {
                  if (this !== engine || event !== probe) {
                    throw new Error('function listeners need EventTarget receiver semantics');
                  }
                  calls.push('function');
                }
                const objectListener = {
                  handleEvent(event) {
                    if (this !== objectListener || event !== probe) {
                      throw new Error('listener objects need handleEvent receiver semantics');
                    }
                    calls.push('object');
                  }
                };
                engine.addEventListener('probe', listener);
                engine.addEventListener('probe', listener);
                engine.addEventListener('probe', listener, { capture: true, once: true });
                engine.addEventListener('probe', objectListener, { once: true });
                if (engine.dispatchEvent(probe) !== true ||
                    calls.join(',') !== 'function,function,object') {
                  throw new Error('engine listener identity or first dispatch is wrong: ' + calls);
                }
                calls.length = 0;
                engine.dispatchEvent(probe);
                if (calls.join(',') !== 'function') {
                  throw new Error('once listeners must leave only the persistent listener');
                }
                engine.removeEventListener('probe', listener);
                calls.length = 0;
                engine.dispatchEvent(probe);
                if (calls.length !== 0) {
                  throw new Error('removeEventListener must remove the matching listener');
                }
                ",
            "app:///engine-event-target.mjs",
        )
        .expect("engine EventTarget behavior");
}

#[test]
fn bundle_url_reaches_script_error_location() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    let error = runtime
        .run_main_thread_script(&mut js_runtime, "const = 1", "app:///broken.js")
        .expect_err("syntax error");

    let location = error.source.location.expect("the error has a location");
    assert_eq!(location.source.as_deref(), Some("app:///broken.js"));
    assert_eq!(location.line, Some(1), "the body's first line is line 1");
}

#[test]
fn stale_element_ids_become_script_errors_without_losing_the_tree() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    let error = runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                import { removeElement } from 'bobcat-internal:host';
                removeElement(999999);
                ",
            "app:///invalid-tree-operation.js",
        )
        .expect_err("a stale id must be refused");

    assert!(error.source.message.contains("stale element id"));
    assert!(
        elements.tree().get(node_id(2)).is_some(),
        "a rejected callback leaves the document usable"
    );
}

#[test]
fn a_collected_element_retires_its_unique_id_instead_of_lending_it_out() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  globalThis.doomed = __CreateView(0);
                  __AppendElement(page, doomed);
                  if (__GetElementUniqueID(doomed) !== 3) {
                    throw new Error(
                      'the first element is node 3, got ' + __GetElementUniqueID(doomed),
                    );
                  }
                  __RemoveElement(page, doomed);
                };
                ",
            "app:///collected.js",
        )
        .expect("main-thread script");
    assert!(
        elements.tree().get(node_id(3)).is_some(),
        "the detached element is still allocated while script can reach it"
    );

    runtime
        .evaluate_module(
            &mut js_runtime,
            "globalThis.doomed = undefined;",
            "app:///forget-doomed.js",
            "letting go of the detached element",
        )
        .expect("letting go");
    runtime
        .collect_garbage(&mut js_runtime)
        .expect("collection");
    assert!(
        elements.tree().get(node_id(3)).is_none(),
        "a swept handle drops its element through the finalization registry"
    );

    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { __AppendElement, __CreatePage, __CreateView, __GetElementUniqueID }
                  from 'bobcat:element';
                const page = __CreatePage('card', 0);
                const replacement = __CreateView(0);
                __AppendElement(page, replacement);
                if (__GetElementUniqueID(replacement) === 3) {
                  throw new Error('a retired unique id was handed to a new element');
                }
                ",
            "app:///replacement.mjs",
            "replacing",
        )
        .expect("the replacement module runs");
    assert!(
        elements.tree().get(node_id(3)).is_none(),
        "and the retired id keeps naming nothing"
    );
}

#[test]
fn classes_attributes_and_identity_queries_reach_the_private_document() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const view = __CreateView(0);
                  __AppendElement(page, view);
                  __SetClasses(view, 'row bold');
                  __SetID(view, 'header');
                  __SetAttribute(view, 'flex-grow', 1);
                  if (__GetID(view) !== 'header') {
                    throw new Error('__GetID must read the id back, got ' + __GetID(view));
                  }
                  if (__GetTag(view) !== 'view' || __GetTag(page) !== 'page') {
                    throw new Error('__GetTag must report the Lynx tag');
                  }
                  if (__GetElementUniqueID(page) !== 2) {
                    throw new Error('the page is node 2, got ' + __GetElementUniqueID(page));
                  }
                };
                ",
            "app:///properties.js",
        )
        .expect("main-thread script");

    let elements = elements.tree();
    let view = elements.get(node_id(3)).expect("the view is live");
    assert_eq!(view.classes().collect::<Vec<_>>(), ["row", "bold"]);
    assert_eq!(view.id_attribute(), Some("header"));
    assert_eq!(view.attribute("flex-grow").as_deref(), Some("1"));
    assert_eq!(view.tag_name(), Some("view"));
}

#[test]
fn clearing_a_class_id_or_attribute_removes_it_from_the_private_document() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const view = __CreateView(0);
                  __AppendElement(page, view);
                  __SetClasses(view, 'row');
                  __SetID(view, 'header');
                  __SetAttribute(view, 'text', 'hello');
                  __SetClasses(view, '');
                  __SetID(view, null);
                  __SetAttribute(view, 'text', undefined);
                  if (__GetID(view) !== null) {
                    throw new Error('__GetID must report null once the id is cleared');
                  }
                };
                ",
            "app:///clear-properties.js",
        )
        .expect("main-thread script");

    let elements = elements.tree();
    let view = elements.get(node_id(3)).expect("the view is live");
    assert_eq!(view.classes().len(), 0);
    assert_eq!(view.id_attribute(), None);
    assert_eq!(view.attribute("text").as_deref(), None);
}

#[test]
fn the_page_config_written_into_the_boot_module_builds_the_ua_cascade() {
    use terminus::link::stylo::values::computed::{Display, Overflow};

    for linear in [true, false] {
        let (mut js_runtime, mut runtime, elements, _names) =
            runtime_over_watching_names(DocumentIngredients::for_test(
                Viewport::new(393.0, 727.0),
                PageConfig {
                    default_display_linear: linear,
                    default_overflow_visible: !linear,
                    ..PageConfig::default()
                },
            ));
        runtime
            .run_main_thread_script(
                &mut js_runtime,
                r"
                globalThis.renderPage = function () {
                  __AppendElement(__CreatePage('card', 0), __CreateView(0));
                };
                ",
                "app:///config.js",
            )
            .expect("main-thread script");
        let tree = elements.tree();
        let page = tree.get(node_id(2)).expect("the card's page");
        let view = tree.get(node_id(3)).expect("the card's one view");
        assert_eq!(
            *page
                .computed_style()
                .expect("a flushed element has style")
                .get_overflow_x(),
            Overflow::Clip,
            "the page clips whatever `defaultOverflowVisible` says: linear={linear}"
        );
        let style = view.computed_style().expect("a flushed element has style");
        assert_eq!(
            *style.get_display(),
            if linear {
                Display::Linear
            } else {
                Display::Flex
            },
            "`defaultDisplayLinear` reached the cascade: linear={linear}"
        );
        assert_eq!(
            *style.get_overflow_x() == Overflow::Visible,
            !linear,
            "`defaultOverflowVisible` reached it too: linear={linear}"
        );
    }
}

#[test]
fn the_css_inheritance_switch_written_into_the_boot_module_reaches_the_ua_cascade() {
    use terminus::link::stylo::color::AbsoluteColor;

    for inheritance in [true, false] {
        let (mut js_runtime, mut runtime, elements, _names) =
            runtime_over_watching_names(DocumentIngredients::for_test(
                Viewport::new(393.0, 727.0),
                PageConfig {
                    enable_css_inheritance: inheritance,
                    ..PageConfig::default()
                },
            ));
        runtime
            .run_main_thread_script(
                &mut js_runtime,
                r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const view = __CreateView(0);
                  __SetInlineStyles(view, 'color: rgb(1, 2, 3)');
                  __AppendElement(page, view);
                  __AppendElement(view, __CreateText(0));
                };
                ",
                "app:///css-inheritance.js",
            )
            .expect("main-thread script");
        let tree = elements.tree();
        let color = |id, tag| {
            let element = tree.get(node_id(id)).expect("a live element");
            assert_eq!(element.tag_name(), Some(tag));
            element
                .computed_style()
                .expect("a flushed element has style")
                .get_color()
                .solid_color()
        };
        let view = color(3, "view");
        let text = color(4, "text");
        assert_ne!(view, AbsoluteColor::BLACK, "the view declared a color");
        assert_eq!(
            text == view,
            inheritance,
            "`enableCSSInheritance` reached the cascade: inheritance={inheritance}"
        );
        if !inheritance {
            assert_eq!(text, AbsoluteColor::BLACK);
        }
    }
}

#[test]
fn a_non_boolean_page_config_switch_refuses_the_document() {
    let (mut js_runtime, mut runtime, _elements, _names) =
        runtime_over_watching_names(ingredients());
    let error = runtime
        .run_main_thread_script(
            &mut js_runtime,
            r#"
            import { createDocument } from "bobcat-internal:host";
            createDocument(true, "yes", true, false, false);
            "#,
            "app:///bad-config.js",
        )
        .expect_err("a config whose second switch is a string");
    let message = error.to_string();
    assert!(
        message.contains("createDocument expects a boolean for argument 1"),
        "{message}"
    );
}

#[test]
fn inline_styles_reach_computed_style_and_layout() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const fromString = __CreateView(0);
                  const fromRecord = __CreateView(0);
                  __AppendElement(page, fromString);
                  __AppendElement(page, fromRecord);
                  __SetInlineStyles(fromString, 'width:10px;height:10px');
                  __SetInlineStyles(fromRecord, { width: '20px', height: '20px' });
                };
                ",
            "app:///inline-styles.js",
        )
        .expect("main-thread script");

    let elements = elements.tree();
    for (id, expected) in [(node_id(3), 10.0_f32), (node_id(4), 20.0_f32)] {
        let layout = elements
            .rounded_layout(id)
            .expect("the styled view is laid out");
        assert!(
            (layout.size.width - expected).abs() < f32::EPSILON,
            "node {id} width {} should be {expected}",
            layout.size.width
        );
    }
}

#[test]
fn adding_inline_styles_preserves_other_properties_and_uses_cssom_validation() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                const page = __CreatePage();
                const view = __CreateView();
                __AppendElement(page, view);
                __SetInlineStyles(view, 'width:10px;height:14px;padding:9px');
                __AddInlineStyle(view, 'width', '20px');
                __AddInlineStyle(view, 'width', '30px; height:99px');
                __AddInlineStyle(view, 'height', 'not-a-length');
                __AddInlineStyle(view, 'padding', null);
                __AddInlineStyle(view, '--accent', 'green');
                __AddInlineStyle(view, 'unknown-property', 'yes');
                let rejected = false;
                try { __AddInlineStyle(view, 1, '30px'); }
                catch (error) { rejected = error instanceof TypeError; }
                if (!rejected) throw Error('numeric native CSS IDs must be rejected');
                __FlushElementTree();
            ",
            "app:///add-inline-style.js",
        )
        .expect("main-thread script");
    let elements = elements.tree();
    let view = elements.get(node_id(3)).expect("the view is live");
    let style = view.attribute("style").expect("inline style remains");
    assert!(style.contains("--accent: green"), "{style}");
    assert!(!style.contains("padding"), "{style}");
    assert!(!style.contains("unknown-property"), "{style}");
    let layout = elements
        .rounded_layout(node_id(3))
        .expect("view is laid out");
    assert!(
        (layout.size.width - 20.0).abs() < f32::EPSILON,
        "{layout:?}"
    );
    assert!(
        (layout.size.height - 14.0).abs() < f32::EPSILON,
        "{layout:?}"
    );
}

#[test]
fn record_inline_styles_are_resolved_by_name_before_reaching_stylo() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const view = __CreateView(0);
                  __AppendElement(page, view);
                  __SetInlineStyles(view, {
                    paddingLeft: '4px',
                    '--accentColor': 'tomato',
                    color: null,
                    width: undefined,
                    definitelyNotAProperty: 'value',
                    height: 'not-a-length',
                  });
                };
                ",
            "app:///record-style.js",
        )
        .expect("main-thread script");
    let elements = elements.tree();
    let style = elements
        .get(node_id(3))
        .expect("the view is live")
        .attribute("style")
        .expect("valid single-property updates create an inline style");
    assert!(style.contains("padding-left: 4px"), "{style}");
    assert!(style.contains("--accentColor: tomato"), "{style}");
    assert!(!style.contains("definitely"), "{style}");
    assert!(!style.contains("height"), "{style}");
    assert!(
        !style
            .split(';')
            .any(|declaration| declaration.trim_start().starts_with("color:")),
        "{style}"
    );
}

#[test]
fn a_style_record_value_carries_delimiters_and_non_bmp_text_intact() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const view = __CreateView(0);
                  __AppendElement(page, view);
                  __SetInlineStyles(view, {
                    '--separators': 'a:b 3:x 11:y',
                    '--astral': '\u{1F980}',
                    width: '7px',
                  });
                };
                ",
            "app:///delimiter-style.js",
        )
        .expect("main-thread script");

    let elements = elements.tree();
    let style = elements
        .get(node_id(3))
        .expect("the view is live")
        .attribute("style")
        .expect("the record produced an inline style");
    assert!(style.contains("--separators: a:b 3:x 11:y"), "{style}");
    assert!(style.contains("--astral: \u{1F980}"), "{style}");
    assert!(style.contains("width: 7px"), "{style}");
}

#[test]
fn a_style_record_value_cannot_inject_a_second_declaration() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const view = __CreateView(0);
                  __AppendElement(page, view);
                  __SetInlineStyles(view, { width: '5px; height: 9px' });
                };
                ",
            "app:///injection-style.js",
        )
        .expect("main-thread script");

    let elements = elements.tree();
    let view = elements.get(node_id(3)).expect("the view is live");
    let style = view
        .attribute("style")
        .expect("an empty block is still set");
    assert!(!style.contains("height"), "{style}");
    assert!(!style.contains("width"), "{style}");
}

#[test]
fn a_malformed_style_pair_list_is_a_boundary_error_rather_than_a_guess() {
    assert!(
        style_declarations_from_args("bobcat.setInlineStyles", &[HostArgument::String("width")])
            .is_err()
    );
    assert!(
        style_declarations_from_args(
            "bobcat.setInlineStyles",
            &[HostArgument::Number(1.0), HostArgument::String("10px")],
        )
        .is_err()
    );
    assert!(
        style_declarations_from_args(
            "bobcat.setInlineStyles",
            &[HostArgument::String("width"), HostArgument::Number(10.0)],
        )
        .is_err()
    );
}

#[test]
fn style_declarations_read_borrowed_pairs_without_delimiters() {
    let args = [
        HostArgument::String("width"),
        HostArgument::String("10px"),
        HostArgument::String("font-family"),
        HostArgument::String("a;b:c \u{1F980}\0x"),
        HostArgument::String("--empty"),
        HostArgument::String(""),
    ];
    assert_eq!(
        style_declarations_from_args("bobcat.setInlineStyles", &args).expect("well-formed")[..],
        [
            ("width", "10px"),
            ("font-family", "a;b:c \u{1F980}\0x"),
            ("--empty", ""),
        ]
    );
    assert!(
        style_declarations_from_args("bobcat.setInlineStyles", &[])
            .expect("an empty record")
            .is_empty()
    );
}

#[test]
fn a_later_inline_style_record_replaces_the_complete_declaration_block() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const view = __CreateView(0);
                  __AppendElement(page, view);
                  __SetInlineStyles(view, { width: '10px', height: '20px' });
                  __SetInlineStyles(view, { height: '30px' });
                };
                ",
            "app:///replace-record-style.js",
        )
        .expect("main-thread script");

    let elements = elements.tree();
    let view = elements.get(node_id(3)).expect("the view is live");
    let style = view.attribute("style").expect("height remains inline");
    assert!(!style.contains("width"), "{style}");
    assert!(style.contains("height: 30px"), "{style}");
    let layout = elements
        .rounded_layout(node_id(3))
        .expect("the view is laid out");
    assert!((layout.size.width - 393.0).abs() < f32::EPSILON);
    assert!((layout.size.height - 30.0).abs() < f32::EPSILON);
}

#[test]
fn clearing_inline_styles_removes_the_attribute_and_layout_effect() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const view = __CreateView(0);
                  __AppendElement(page, view);
                  __SetInlineStyles(view, 'width:10px');
                  __SetInlineStyles(view, undefined);
                };
                ",
            "app:///clear-style.js",
        )
        .expect("main-thread script");

    let elements = elements.tree();
    let view = elements.get(node_id(3)).expect("the view is live");
    assert_eq!(view.attribute("style").as_deref(), None);
    let layout = elements
        .rounded_layout(node_id(3))
        .expect("the view is laid out");
    assert!(
        (layout.size.width - 393.0).abs() < f32::EPSILON,
        "the cleared width falls back to the page's, got {}",
        layout.size.width
    );
}

#[test]
fn the_published_names_follow_the_realm_registration_counts_crossing_zero() {
    let (mut js_runtime, mut runtime, _elements, mut names) =
        runtime_over_watching_names(ingredients());
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const outer = __CreateView(0);
                  const inner = __CreateView(0);
                  __AppendElement(page, outer);
                  __AppendElement(outer, inner);
                  globalThis.held = [page, outer, inner];
                  globalThis.listener = () => {};
                  // Two handles on one name, and on one of them a second
                  // registration of another kind entirely: still one name.
                  __AddEventListener(outer, 'longpress', globalThis.listener, {});
                  __AddEventListener(inner, 'longpress', globalThis.listener, { capture: true });
                  __AddEvent(inner, 'bindEvent', 'longpress', '3:0:bindlongpress');
                  __AddEvent(outer, 'global-bindEvent', 'swipe', '3:0:swipe');
                };
                ",
            "app:///registration-counts.js",
        )
        .expect("main-thread script");
    assert_eq!(names.names(), ["longpress", "swipe"]);

    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { __AddEvent, __RemoveEventListener } from 'bobcat:element';
                const [, outer, inner] = globalThis.held;
                // `inner` still has its `__AddEvent` handler, and `outer`
                // still has its closure, so neither of these closes `longpress`.
                __RemoveEventListener(inner, 'longpress', globalThis.listener, { capture: true });
                __AddEvent(outer, 'global-bindEvent', 'swipe', null);
                ",
            "app:///partial.mjs",
            "unregistering",
        )
        .expect("unregistration");
    assert_eq!(names.names(), ["longpress"]);

    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { __AddEvent, __RemoveEventListener } from 'bobcat:element';
                const [, outer, inner] = globalThis.held;
                __AddEvent(inner, 'bindEvent', 'longpress', null);
                __RemoveEventListener(outer, 'longpress', globalThis.listener, {});
                ",
            "app:///last.mjs",
            "unregistering",
        )
        .expect("unregistration");
    assert!(
        names.names().is_empty(),
        "removing the last registration unpublishes it"
    );

    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { __AddEventListener, __RemoveEventListener } from 'bobcat:element';
                const [, outer] = globalThis.held;
                __AddEventListener(outer, 'slotchange', globalThis.listener, {});
                __RemoveEventListener(outer, 'slotchange', globalThis.listener, {});
                ",
            "app:///component-name.mjs",
            "registering a component's name",
        )
        .expect("registration");
    runtime.commit_if_dirty();
    assert_eq!(names.names(), [] as [String; 0]);
}

#[test]
fn registering_a_listener_publishes_its_name_to_the_painting_side() {
    let (mut js_runtime, mut runtime, _elements, mut names) =
        runtime_over_watching_names(ingredients());
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const view = __CreateView(0);
                  __AppendElement(page, view);
                  globalThis.held = [page, view];
                  globalThis.listener = () => {};
                  __AddEventListener(view, 'longpress', globalThis.listener, {});
                };
                ",
            "app:///publish.js",
        )
        .expect("main-thread script");
    assert!(names.contains("longpress"));
    assert!(!names.contains("scroll"));

    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { __RemoveEventListener } from 'bobcat:element';
                __RemoveEventListener(globalThis.held[1], 'longpress', globalThis.listener, {});
                ",
            "app:///unpublish.mjs",
            "unpublishing",
        )
        .expect("unregistration");
    assert!(
        !names.contains("longpress"),
        "the last listener for a name unpublishes it"
    );
}

#[test]
fn a_dispatch_runs_the_path_listeners_and_skips_the_steps_with_none() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.seen = [];
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const outer = __CreateView(0);
                  const inner = __CreateView(0);
                  __AppendElement(page, outer);
                  __AppendElement(outer, inner);
                  // A registration is weak by its handle, so an app that wants
                  // its listeners to survive holds its elements. ReactLynx's
                  // snapshot instances do; this stands in for them.
                  globalThis.held = [page, outer, inner];
                  const note = (label) => (event) =>
                    seen.push(label + ':' + event.currentTarget.uid + ':' +
                              event.eventPhase + ':' + event.detail.x);
                  __AddEventListener(page, 'tap', note('page-capture'), { capture: true });
                  __AddEventListener(inner, 'tap', note('inner'), {});
                  // `outer` registers nothing, so the walk must pass over it.
                };
                ",
            "app:///listeners.js",
        )
        .expect("main-thread script");

    let target = 4;
    let delivered = runtime
        .dispatch_for_test(&mut js_runtime, node_id(target), &tap(), event_point())
        .expect("dispatch");
    assert!(delivered);

    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                // The position the host decided reaches every listener as the
                // event's own `detail`, built in the realm from two numbers.
                if (seen.join('|') !== 'page-capture:2:1:12|inner:4:2:12') {
                  throw new Error('unexpected deliveries: ' + seen.join('|'));
                }
                ",
            "app:///verify.js",
            "verifying",
        )
        .expect("verification");
}

#[test]
fn a_key_event_reaches_the_page_with_its_keyboard_members() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.seen = [];
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  globalThis.held = [page];
                  __AddEventListener(page, 'keydown', (event) => {
                    seen.push([event.type, event.key, event.code, event.repeat,
                               event.altKey, event.ctrlKey, event.metaKey,
                               event.shiftKey, JSON.stringify(event.detail)].join(','));
                  }, {});
                };
                ",
            "app:///keys.js",
        )
        .expect("main-thread script");

    let payload = InputEventPayload {
        detail: terminus::link::event::EventDetail::Key {
            key: Arc::from("ArrowLeft"),
            code: Arc::from("ArrowLeft"),
            repeat: true,
            modifiers: terminus::link::input::Modifiers {
                alt: true,
                ..terminus::link::input::Modifiers::default()
            },
            text: None,
        },
        timestamp: 0.0,
    };
    let mut dispatch_failures = Vec::new();
    runtime.dispatch_input_event(
        &mut js_runtime,
        terminus::link::NodeId::DOCUMENT_ELEMENT,
        "keydown",
        &payload,
        None,
        &mut dispatch_failures,
    );
    assert!(
        dispatch_failures.is_empty(),
        "dispatch: {dispatch_failures:?}"
    );
    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                if (seen.join('|') !== 'keydown,ArrowLeft,ArrowLeft,true,true,false,false,false,{}') {
                  throw new Error('unexpected deliveries: ' + seen.join('|'));
                }
                ",
            "app:///verify.js",
            "verifying",
        )
        .expect("verification");
}

#[test]
fn a_click_targets_the_common_ancestor_and_two_make_a_dblclick() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.seen = [];
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const outer = __CreateView(0);
                  const a = __CreateView(0);
                  const b = __CreateView(0);
                  __AppendElement(page, outer);
                  __AppendElement(outer, a);
                  __AppendElement(outer, b);
                  globalThis.held = [page, outer, a, b];
                  const note = (event) => seen.push(event.type + '@' + event.target.uid +
                    ':' + event.button + ':' + event.detail.x);
                  __AddEventListener(page, 'click', note, {});
                  __AddEventListener(page, 'dblclick', note, {});
                };
                ",
            "app:///clicks.js",
        )
        .expect("main-thread script");

    let mut click = |down: u64, release: u64, at: f64| {
        let payload = InputEventPayload {
            detail: terminus::link::event::EventDetail::Pointer {
                position: Point2D::new(7.0, 8.0),
                id: 1,
                device: terminus::link::input::PointerKind::Mouse,
                button: 0,
                buttons: 0,
            },
            timestamp: at,
        };
        let mut dispatch_failures = Vec::new();
        runtime.dispatch_input_event(
            &mut js_runtime,
            node_id(down),
            "click",
            &payload,
            Some(node_id(release)),
            &mut dispatch_failures,
        );
        assert!(
            dispatch_failures.is_empty(),
            "dispatch: {dispatch_failures:?}"
        );
    };
    click(4, 5, 0.0);
    click(5, 4, 300.0);
    click(4, 5, 400.0);
    click(4, 5, 1000.0);
    click(4, 4, 2000.0);
    click(5, 5, 2100.0);
    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                const expected = [
                  'click@3:0:7', 'click@3:0:7', 'dblclick@3:0:7', 'click@3:0:7',
                  'click@3:0:7', 'click@4:0:7', 'click@5:0:7',
                ].join('|');
                if (seen.join('|') !== expected) {
                  throw new Error('unexpected deliveries: ' + seen.join('|'));
                }
                ",
            "app:///verify.js",
            "verifying",
        )
        .expect("verification");
}

#[test]
fn adopted_offsets_queue_scroll_events_only_for_a_name_something_hears() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const scroller = __CreateView(0);
                  __AppendElement(page, scroller);
                  const card = __CreateView(0);
                  __AppendElement(scroller, card);
                  globalThis.held = [page, scroller, card];
                  __SetInlineStyles(scroller, 'display:flex;flex-direction:column;overflow:scroll;width:200px;height:200px');
                  __SetInlineStyles(card, 'flex-shrink:0;width:200px;height:1000px');
                  globalThis.listen = () =>
                    __AddEventListener(scroller, 'scroll', () => {}, {});
                  __FlushElementTree();
                };
                ",
            "app:///scroll-gate.js",
        )
        .expect("main-thread script");
    let scroller = node_id(3);
    let entry = |y: f32| {
        (
            scroller,
            crate::link::ScrollEntry {
                offset: terminus::link::Vector2D::new(0.0, y),
                at: 0.0,
                rest: Some(terminus::link::Vector2D::new(0.0, y)),
                request: None,
                anchor_shift: terminus::link::Vector2D::zero(),
                reach: terminus::link::Vector2D::zero(),
            },
        )
    };

    runtime.adopt_scroll_offsets([entry(40.0)].into_iter());
    assert_eq!(
        elements.tree().scroll_offset(scroller),
        terminus::link::Vector2D::new(0.0, 40.0)
    );
    assert!(!runtime.has_component_events(), "nothing hears either name");

    runtime
        .evaluate_module(
            &mut js_runtime,
            "globalThis.listen();",
            "app:///listen.js",
            "listening",
        )
        .expect("listening");
    runtime.adopt_scroll_offsets([entry(40.0)].into_iter());
    assert!(
        !runtime.has_component_events(),
        "an offset that did not move fires nothing"
    );
    runtime.adopt_scroll_offsets([entry(60.0)].into_iter());
    let queued = runtime.slot.borrow().component_events.take();
    assert_eq!(
        queued,
        [ComponentEvent::Scroll {
            node: scroller,
            name: "scroll",
            delta: terminus::link::Vector2D::new(0.0, 20.0),
        }],
        "one `scroll`, with the change its post made, and no `scrollend` with nothing to \
         hear it"
    );
}

fn scroll_post(
    node: terminus::link::NodeId,
    y: f32,
    rest: bool,
) -> (terminus::link::NodeId, crate::link::ScrollEntry) {
    (
        node,
        crate::link::ScrollEntry {
            offset: terminus::link::Vector2D::new(0.0, y),
            at: 0.0,
            rest: rest.then(|| terminus::link::Vector2D::new(0.0, y)),
            request: None,
            anchor_shift: terminus::link::Vector2D::zero(),
            reach: terminus::link::Vector2D::zero(),
        },
    )
}

fn queued_scroll(node: terminus::link::NodeId, delta_y: f32) -> ComponentEvent {
    ComponentEvent::Scroll {
        node,
        name: "scroll",
        delta: terminus::link::Vector2D::new(0.0, delta_y),
    }
}

type ScrollLog = Rc<RefCell<Vec<String>>>;

struct ScrollProbe {
    log: ScrollLog,
}

impl terminus::link::CustomElement<()> for ScrollProbe {
    fn observed_events(&self) -> &'static [&'static str] {
        &["scroll"]
    }

    fn handle_event(
        &self,
        _document: &mut LynxDocument,
        element: terminus::link::NodeId,
        event: &mut terminus::link::event::ElementEvent<'_>,
    ) {
        self.log.borrow_mut().push(format!(
            "{}:{}",
            event.type_name(),
            event.target() == element
        ));
    }
}

#[test]
fn a_component_observing_scroll_keeps_its_containers_scroll_queued() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  globalThis.held = [__CreatePage('card', 0)];
                };
                ",
            "app:///scroll-probe.js",
        )
        .expect("main-thread script");
    let log = ScrollLog::default();
    runtime.with_document(|document| {
        document.define(
            "x-scroll-probe",
            Box::new(ScrollProbe {
                log: Rc::clone(&log),
            }),
        );
    });
    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import {
                  __AppendElement, __CreateElement, __CreateView, __FlushElementTree,
                  __SetInlineStyles,
                } from 'bobcat:element';
                const [page] = held;
                const probe = __CreateElement('x-scroll-probe', 0);
                __AppendElement(page, probe);
                __SetInlineStyles(probe, 'display:flex;flex-direction:column;overflow:scroll;width:200px;height:200px');
                const card = __CreateView(0);
                __AppendElement(probe, card);
                __SetInlineStyles(card, 'flex-shrink:0;width:200px;height:1000px');
                held.push(probe, card);
                __FlushElementTree();
                ",
            "app:///scroll-probe-tree.js",
            "tree",
        )
        .expect("the probe tree");
    let probe = {
        let tree = elements.tree();
        let page = tree.document_element().id();
        tree.get(page).expect("the page").child_ids()[0]
    };
    runtime.adopt_scroll_offsets([scroll_post(probe, 40.0, true)].into_iter());
    let queued = runtime.slot.borrow().component_events.take();
    assert_eq!(
        queued,
        [queued_scroll(probe, 40.0)],
        "the observed `scroll` is owed; the unheard `scrollend` is not"
    );
    runtime.slot.borrow().component_events.queue_scroll(
        probe,
        "scroll",
        terminus::link::Vector2D::new(0.0, 40.0),
    );
    let failures = runtime.dispatch_component_events(&mut js_runtime);
    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(*log.borrow(), ["scroll:true"]);
}

#[test]
fn a_scroll_view_fires_scrolltolower_from_its_own_scroll() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.seen = [];
                globalThis.runWorklet = (value, params) => value.body(params[0]);
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const scroller = __CreateScrollView(0);
                  __AppendElement(page, scroller);
                  const card = __CreateView(0);
                  __AppendElement(scroller, card);
                  globalThis.held = [page, scroller, card];
                  __SetAttribute(scroller, 'lower-threshold', '50');
                  __SetInlineStyles(scroller, 'width:200px;height:200px');
                  __SetInlineStyles(card, 'flex-shrink:0;width:200px;height:1000px');
                  const note = (label) => ({
                    type: 'worklet',
                    value: {
                      body: (event) =>
                        seen.push(label + ':' + event.type + ':' + JSON.stringify(event.detail)),
                    },
                  });
                  for (const name of ['scrolltoupper', 'scrolltolower']) {
                    __AddEvent(scroller, 'bindEvent', name, note('scroller'));
                    __AddEvent(page, 'bindEvent', name, note('page'));
                  }
                  __FlushElementTree();
                };
                ",
            "app:///scroll-view-edges.js",
        )
        .expect("main-thread script");
    let scroller = {
        let tree = elements.tree();
        let page = tree.document_element().id();
        tree.get(page).expect("the page").child_ids()[0]
    };

    runtime.adopt_scroll_offsets([scroll_post(scroller, 760.0, false)].into_iter());
    assert_eq!(
        runtime.slot.borrow().component_events.take(),
        [queued_scroll(scroller, 760.0)],
        "the component's own `scroll` is owed with no realm listener for it"
    );
    runtime.slot.borrow().component_events.queue_scroll(
        scroller,
        "scroll",
        terminus::link::Vector2D::new(0.0, 760.0),
    );
    let failures = runtime.dispatch_component_events(&mut js_runtime);
    assert!(failures.is_empty(), "{failures:?}");
    assert!(
        runtime.has_component_events(),
        "the `scrolltolower` waits for an entry of its own"
    );
    let failures = runtime.dispatch_component_events(&mut js_runtime);
    assert!(failures.is_empty(), "{failures:?}");
    expect_seen(
        &mut js_runtime,
        &mut runtime,
        "scroller:scrolltolower:{\"scrollTop\":760,\"scrollLeft\":0,\"scrollHeight\":1000,\
         \"scrollWidth\":200,\"deltaX\":0,\"deltaY\":760,\"isDragging\":false}",
    );

    runtime.adopt_scroll_offsets([scroll_post(scroller, 800.0, true)].into_iter());
    let failures = runtime.dispatch_component_events(&mut js_runtime);
    assert!(failures.is_empty(), "{failures:?}");
    assert!(
        !runtime.has_component_events(),
        "a scroll inside the lower zone fires no second `scrolltolower`"
    );
    expect_seen(&mut js_runtime, &mut runtime, "");
}

#[test]
fn an_item_snap_list_fires_snap_when_its_own_scroll_rests() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.seen = [];
                globalThis.runWorklet = (value, params) => value.body(params[0]);
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const list = __CreateElement('list', 0);
                  __SetAttribute(list, 'item-snap', '');
                  __SetInlineStyles(list, 'width:200px;height:200px');
                  __AppendElement(page, list);
                  for (let i = 0; i < 5; i++) {
                    const cell = __CreateElement('list-item', 0);
                    __SetInlineStyles(cell, 'height:100px');
                    __AppendElement(list, cell);
                  }
                  globalThis.held = [page, list];
                  const note = (label) => ({
                    type: 'worklet',
                    value: {
                      body: (event) =>
                        seen.push(label + ':' + event.type + ':' + JSON.stringify(event.detail)),
                    },
                  });
                  __AddEvent(list, 'bindEvent', 'snap', note('list'));
                  __AddEvent(page, 'bindEvent', 'snap', note('page'));
                  __FlushElementTree();
                };
                ",
            "app:///list-snap.js",
        )
        .expect("main-thread script");
    let list = {
        let tree = elements.tree();
        let page = tree.document_element().id();
        tree.get(page).expect("the page").child_ids()[0]
    };

    runtime.adopt_scroll_offsets([scroll_post(list, 200.0, true)].into_iter());
    let rest = ComponentEvent::Scroll {
        node: list,
        name: "scrollend",
        delta: terminus::link::Vector2D::zero(),
    };
    assert_eq!(
        runtime.slot.borrow().component_events.take(),
        [queued_scroll(list, 200.0), rest],
        "the list's own `scroll` and `scrollend` are owed with no realm listener for either"
    );
    {
        let slot = runtime.slot.borrow();
        slot.component_events.queue_scroll(
            list,
            "scroll",
            terminus::link::Vector2D::new(0.0, 200.0),
        );
        slot.component_events
            .queue_scroll(list, "scrollend", terminus::link::Vector2D::zero());
    }
    let failures = runtime.dispatch_component_events(&mut js_runtime);
    assert!(failures.is_empty(), "{failures:?}");
    assert!(
        runtime.has_component_events(),
        "the `snap` waits for an entry of its own"
    );
    let failures = runtime.dispatch_component_events(&mut js_runtime);
    assert!(failures.is_empty(), "{failures:?}");
    expect_seen(
        &mut js_runtime,
        &mut runtime,
        r#"list:snap:{"position":2,"scrollTop":200,"scrollLeft":0}"#,
    );
}

#[test]
fn a_swiper_fires_change_from_its_contents_scroll() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.seen = [];
                globalThis.runWorklet = (value, params) => value.body(params[0]);
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const swiper = __CreateElement('x-swiper', 0);
                  __SetAttribute(swiper, 'vertical', '');
                  __SetInlineStyles(swiper, 'width:100px;height:200px');
                  __AppendElement(page, swiper);
                  for (let i = 0; i < 3; i++) {
                    __AppendElement(swiper, __CreateElement('x-swiper-item', 0));
                  }
                  globalThis.held = [page, swiper];
                  const note = (label) => ({
                    type: 'worklet',
                    value: {
                      body: (event) =>
                        seen.push(label + ':' + event.type + ':' + JSON.stringify(event.detail)),
                    },
                  });
                  __AddEvent(swiper, 'bindEvent', 'change', note('swiper'));
                  __AddEvent(page, 'bindEvent', 'change', note('page'));
                  __FlushElementTree();
                };
                ",
            "app:///swiper-change.js",
        )
        .expect("main-thread script");
    let content = {
        let tree = elements.tree();
        let page = tree.document_element().id();
        let swiper = tree.get(page).expect("the page").child_ids()[0];
        crate::main::tree::swiper::content(&tree, swiper).expect("the swiper's `#content`")
    };

    runtime.adopt_scroll_offsets([scroll_post(content, 210.0, false)].into_iter());
    assert_eq!(
        runtime.slot.borrow().component_events.take(),
        [queued_scroll(content, 210.0)],
        "`#content`'s `scroll` is owed with no realm listener for it"
    );
    runtime.slot.borrow().component_events.queue_scroll(
        content,
        "scroll",
        terminus::link::Vector2D::new(0.0, 210.0),
    );
    let failures = runtime.dispatch_component_events(&mut js_runtime);
    assert!(failures.is_empty(), "{failures:?}");
    assert!(
        runtime.has_component_events(),
        "the `change` waits for an entry of its own"
    );
    let failures = runtime.dispatch_component_events(&mut js_runtime);
    assert!(failures.is_empty(), "{failures:?}");
    expect_seen(
        &mut js_runtime,
        &mut runtime,
        r#"swiper:change:{"current":1,"isDragged":false}"#,
    );
}

fn swiper_with_state_listeners(
    js_runtime: &mut ScriptRuntime,
    runtime: &mut MainThreadRuntime,
    elements: &DocumentProbe,
    current: Option<&str>,
) -> terminus::link::NodeId {
    let set_current = current.map_or_else(String::new, |value| {
        format!("__SetAttribute(swiper, 'current', '{value}');")
    });
    runtime
        .run_main_thread_script(
            js_runtime,
            &format!(
                r"
                globalThis.seen = [];
                globalThis.runWorklet = (value, params) => value.body(params[0]);
                globalThis.renderPage = function () {{
                  const page = __CreatePage('card', 0);
                  const swiper = __CreateElement('x-swiper', 0);
                  __SetAttribute(swiper, 'vertical', '');
                  {set_current}
                  __SetInlineStyles(swiper, 'width:100px;height:200px');
                  __AppendElement(page, swiper);
                  for (let i = 0; i < 3; i++) {{
                    __AppendElement(swiper, __CreateElement('x-swiper-item', 0));
                  }}
                  globalThis.held = [page, swiper];
                  const note = {{
                    type: 'worklet',
                    value: {{
                      body: (event) => seen.push(event.type + ':' + JSON.stringify(event.detail)),
                    }},
                  }};
                  for (const name of ['scrollstart', 'change', 'scrollend']) {{
                    __AddEvent(swiper, 'bindEvent', name, note);
                  }}
                  __FlushElementTree();
                }};
                "
            ),
            "app:///swiper-current.js",
        )
        .expect("main-thread script");
    let tree = elements.tree();
    let page = tree.document_element().id();
    let swiper = tree.get(page).expect("the page").child_ids()[0];
    crate::main::tree::swiper::content(&tree, swiper).expect("the swiper's `#content`")
}

fn deliver_component_events(js_runtime: &mut ScriptRuntime, runtime: &mut MainThreadRuntime) {
    while runtime.has_component_events() {
        let failures = runtime.dispatch_component_events(js_runtime);
        assert!(failures.is_empty(), "{failures:?}");
    }
}

fn rest_after_request(
    runtime: &mut MainThreadRuntime,
    elements: &DocumentProbe,
    container: terminus::link::NodeId,
    offset: terminus::link::Vector2D<f32>,
) {
    let request = elements
        .tree()
        .pending_scroll_request(container)
        .expect("the turn is a scroll request");
    runtime.adopt_scroll_offsets(
        [(
            container,
            crate::link::ScrollEntry {
                offset,
                at: 0.0,
                rest: Some(offset),
                request: Some(request),
                anchor_shift: terminus::link::Vector2D::zero(),
                reach: terminus::link::Vector2D::zero(),
            },
        )]
        .into_iter(),
    );
}

#[test]
fn a_swiper_current_written_later_fires_scrollstart_change_and_scrollend() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    let content = swiper_with_state_listeners(&mut js_runtime, &mut runtime, &elements, None);
    runtime.queue_instant_scroll_events();
    deliver_component_events(&mut js_runtime, &mut runtime);
    expect_seen(&mut js_runtime, &mut runtime, "");

    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { __FlushElementTree, __SetAttribute } from 'bobcat:element';
                __SetAttribute(held[1], 'current', '2');
                __FlushElementTree();
                ",
            "app:///write-current.js",
            "writing current",
        )
        .expect("the write");
    runtime.queue_instant_scroll_events();
    assert_eq!(
        runtime.slot.borrow().component_events.take(),
        [queued_scroll(content, 400.0)],
        "the commit's move to the new target owes `#content`'s `scroll`"
    );
    runtime.slot.borrow().component_events.queue_scroll(
        content,
        "scroll",
        terminus::link::Vector2D::new(0.0, 400.0),
    );
    deliver_component_events(&mut js_runtime, &mut runtime);
    expect_seen(
        &mut js_runtime,
        &mut runtime,
        r#"scrollstart:{"current":0,"isDragged":false}|change:{"current":2,"isDragged":false}"#,
    );

    rest_after_request(
        &mut runtime,
        &elements,
        content,
        terminus::link::Vector2D::new(0.0, 400.0),
    );
    deliver_component_events(&mut js_runtime, &mut runtime);
    expect_seen(&mut js_runtime, &mut runtime, r#"scrollend:{"current":2}"#);
}

#[test]
fn a_swiper_connected_with_current_fires_scrollstart_and_scrollend_and_no_change() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    let content = swiper_with_state_listeners(&mut js_runtime, &mut runtime, &elements, Some("1"));
    runtime.queue_instant_scroll_events();
    deliver_component_events(&mut js_runtime, &mut runtime);
    expect_seen(
        &mut js_runtime,
        &mut runtime,
        r#"scrollstart:{"current":1,"isDragged":false}"#,
    );

    rest_after_request(
        &mut runtime,
        &elements,
        content,
        terminus::link::Vector2D::new(0.0, 200.0),
    );
    deliver_component_events(&mut js_runtime, &mut runtime);
    expect_seen(&mut js_runtime, &mut runtime, r#"scrollend:{"current":1}"#);
}

#[test]
fn a_viewpager_select_index_written_later_fires_offsetchange_and_change() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.seen = [];
                globalThis.runWorklet = (value, params) => value.body(params[0]);
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const pager = __CreateElement('x-viewpager-ng', 0);
                  __SetInlineStyles(pager, 'width:200px;height:100px');
                  __AppendElement(page, pager);
                  for (let i = 0; i < 3; i++) {
                    __AppendElement(pager, __CreateElement('x-viewpager-item-ng', 0));
                  }
                  globalThis.held = [page, pager];
                  const note = {
                    type: 'worklet',
                    value: {
                      body: (event) => seen.push(event.type + ':' + JSON.stringify(event.detail)),
                    },
                  };
                  for (const name of ['offsetchange', 'change']) {
                    __AddEvent(pager, 'bindEvent', name, note);
                  }
                  __FlushElementTree();
                };
                ",
            "app:///pager-select-index.js",
        )
        .expect("main-thread script");
    let pager = {
        let tree = elements.tree();
        let page = tree.document_element().id();
        tree.get(page).expect("the page").child_ids()[0]
    };
    runtime.queue_instant_scroll_events();
    deliver_component_events(&mut js_runtime, &mut runtime);
    expect_seen(&mut js_runtime, &mut runtime, "");

    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { __FlushElementTree, __SetAttribute } from 'bobcat:element';
                __SetAttribute(held[1], 'select-index', '2');
                __FlushElementTree();
                ",
            "app:///write-select-index.js",
            "writing select-index",
        )
        .expect("the write");
    runtime.queue_instant_scroll_events();
    deliver_component_events(&mut js_runtime, &mut runtime);
    expect_seen(
        &mut js_runtime,
        &mut runtime,
        r#"offsetchange:{"offset":2}"#,
    );

    rest_after_request(
        &mut runtime,
        &elements,
        pager,
        terminus::link::Vector2D::new(400.0, 0.0),
    );
    deliver_component_events(&mut js_runtime, &mut runtime);
    expect_seen(
        &mut js_runtime,
        &mut runtime,
        r#"change:{"index":2,"isDragged":false}"#,
    );
}

#[test]
fn a_refresh_view_fires_startrefresh_when_its_container_rests_on_the_header() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.seen = [];
                globalThis.runWorklet = (value, params) => value.body(params[0]);
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const view = __CreateElement('x-refresh-view', 0);
                  __SetInlineStyles(view, 'width:200px;height:400px');
                  __AppendElement(page, view);
                  const header = __CreateElement('x-refresh-header', 0);
                  __SetInlineStyles(header, 'height:50px');
                  const content = __CreateView(0);
                  __SetInlineStyles(content, 'height:100%');
                  const footer = __CreateElement('x-refresh-footer', 0);
                  __SetInlineStyles(footer, 'height:50px');
                  __AppendElement(view, header);
                  __AppendElement(view, content);
                  __AppendElement(view, footer);
                  globalThis.held = [page, view];
                  const note = (label) => ({
                    type: 'worklet',
                    value: {
                      body: (event) =>
                        seen.push(label + ':' + event.type + ':' + JSON.stringify(event.detail)),
                    },
                  });
                  __AddEvent(view, 'bindEvent', 'startrefresh', note('view'));
                  __AddEvent(page, 'bindEvent', 'startrefresh', note('page'));
                  __FlushElementTree();
                };
                ",
            "app:///refresh-view-startrefresh.js",
        )
        .expect("main-thread script");
    let container = {
        let mut tree = elements.tree();
        let page = tree.document_element().id();
        let view = tree.get(page).expect("the page").child_ids()[0];
        let container = crate::main::tree::refresh_view::container(&tree, view)
            .expect("the refresh view's `#container`");
        if let Some(serial) = tree.pending_scroll_request(container) {
            tree.acknowledge_scroll_request(container, serial);
        }
        assert_eq!(
            tree.scroll_offset(container),
            terminus::link::Vector2D::new(0.0, 170.0),
            "opens on `#content`"
        );
        container
    };

    runtime.adopt_scroll_offsets([scroll_post(container, 120.0, true)].into_iter());
    let rest = ComponentEvent::Scroll {
        node: container,
        name: "scrollend",
        delta: terminus::link::Vector2D::zero(),
    };
    assert_eq!(
        runtime.slot.borrow().component_events.take(),
        [queued_scroll(container, -50.0), rest],
        "`#container`'s `scroll` and `scrollend` are owed with no realm listener for either"
    );
    {
        let slot = runtime.slot.borrow();
        slot.component_events.queue_scroll(
            container,
            "scroll",
            terminus::link::Vector2D::new(0.0, -50.0),
        );
        slot.component_events.queue_scroll(
            container,
            "scrollend",
            terminus::link::Vector2D::zero(),
        );
    }
    let failures = runtime.dispatch_component_events(&mut js_runtime);
    assert!(failures.is_empty(), "{failures:?}");
    assert!(
        runtime.has_component_events(),
        "the `startrefresh` waits for an entry of its own"
    );
    let failures = runtime.dispatch_component_events(&mut js_runtime);
    assert!(failures.is_empty(), "{failures:?}");
    expect_seen(
        &mut js_runtime,
        &mut runtime,
        r#"view:startrefresh:{"isManual":true}"#,
    );
}

#[test]
fn a_component_event_with_a_fields_detail_reaches_script_as_numbers_and_booleans() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.seen = [];
                globalThis.runWorklet = (value, params) => value.body(params[0]);
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const swiper = __CreateView(0);
                  __AppendElement(page, swiper);
                  globalThis.held = [page, swiper];
                  __AddEvent(swiper, 'bindEvent', 'change', {
                    type: 'worklet',
                    value: {
                      body: (event) =>
                        seen.push(
                          event.type + ':' + JSON.stringify(event.detail) + ':' +
                          typeof event.detail.current + ',' + typeof event.detail.isDragged,
                        ),
                    },
                  });
                };
                ",
            "app:///fields-detail.js",
        )
        .expect("main-thread script");
    let swiper = {
        let tree = elements.tree();
        let page = tree.document_element().id();
        tree.get(page).expect("the page").child_ids()[0]
    };
    runtime.slot.borrow().component_events.queue_detailed(
        swiper,
        "change",
        ComponentDetail::Fields(smallvec::smallvec![
            ("current", Field::Number(2.0)),
            ("isDragged", Field::Bool(true)),
        ]),
    );
    let failures = runtime.dispatch_component_events(&mut js_runtime);
    assert!(failures.is_empty(), "{failures:?}");
    expect_seen(
        &mut js_runtime,
        &mut runtime,
        r#"change:{"current":2,"isDragged":true}:number,boolean"#,
    );
}

fn with_swiper(names: &[&str]) -> Vec<String> {
    let mut all: Vec<String> = [
        "scroll",
        "scrollend",
        "slotchange",
        "touchcancel",
        "touchend",
        "touchstart",
    ]
    .iter()
    .chain(names)
    .map(|name| (*name).to_owned())
    .collect();
    all.sort();
    all
}

#[test]
fn the_painter_names_pair_click_with_dblclick_and_keep_observed_names() {
    let (mut js_runtime, mut runtime, _elements, mut names) =
        runtime_over_watching_names(ingredients());
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  __AppendElement(page, __CreateElement('x-swiper', 0));
                  globalThis.held = [page];
                };
                globalThis.listener = () => {};
                ",
            "app:///names.js",
        )
        .expect("main-thread script");
    let mut step = |source: &str| {
        let source = format!(
            "import {{ __AddEventListener, __RemoveEventListener }} from 'bobcat:element';
             const [page] = globalThis.held;
             {source}"
        );
        runtime
            .evaluate_module(&mut js_runtime, &source, "app:///step.mjs", "a step")
            .expect("the step runs");
    };

    step("__AddEventListener(page, 'dblclick', globalThis.listener, {});");
    assert_eq!(names.names(), with_swiper(&["click", "dblclick"]));
    step("__AddEventListener(page, 'click', globalThis.listener, {});");
    step("__RemoveEventListener(page, 'dblclick', globalThis.listener, {});");
    assert_eq!(
        names.names(),
        with_swiper(&["click"]),
        "`click` is listened for itself"
    );
    step("__AddEventListener(page, 'dblclick', globalThis.listener, {});");
    step("__RemoveEventListener(page, 'click', globalThis.listener, {});");
    assert_eq!(
        names.names(),
        with_swiper(&["click", "dblclick"]),
        "`dblclick` still needs the `click`s"
    );
    step("__RemoveEventListener(page, 'dblclick', globalThis.listener, {});");
    assert_eq!(names.names(), with_swiper(&[]));

    step(
        "__AddEventListener(page, 'slotchange', globalThis.listener, {});
         __AddEventListener(page, 'swipe', globalThis.listener, {});",
    );
    assert_eq!(names.names(), with_swiper(&["swipe"]));
    step(
        "__RemoveEventListener(page, 'slotchange', globalThis.listener, {});
         __RemoveEventListener(page, 'swipe', globalThis.listener, {});",
    );
    assert_eq!(
        names.names(),
        with_swiper(&[]),
        "the last removal of an observed name keeps it routed; of another, it does not"
    );
}

#[test]
fn scroll_metrics_and_a_load_size_reach_the_lynx_detail_as_extras() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.seen = [];
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const scroller = __CreateView(0);
                  __AppendElement(page, scroller);
                  const card = __CreateView(0);
                  __AppendElement(scroller, card);
                  globalThis.held = [page, scroller, card];
                  __SetInlineStyles(scroller, 'display:flex;flex-direction:column;overflow:scroll;width:200px;height:200px');
                  __SetInlineStyles(card, 'flex-shrink:0;width:200px;height:1000px');
                  const note = (event) =>
                    seen.push(event.type + ' ' + JSON.stringify(event.detail));
                  __AddEventListener(scroller, 'scroll', note, {});
                  __AddEventListener(scroller, 'scrollend', note, {});
                  __AddEventListener(card, 'load', note, {});
                  __FlushElementTree();
                };
                ",
            "app:///extras.js",
        )
        .expect("main-thread script");
    let (scroller, card) = (node_id(3), node_id(4));
    let entry = |y: f32, rest: bool| {
        (
            scroller,
            crate::link::ScrollEntry {
                offset: terminus::link::Vector2D::new(0.0, y),
                at: 0.0,
                rest: rest.then_some(terminus::link::Vector2D::new(0.0, y)),
                request: None,
                anchor_shift: terminus::link::Vector2D::zero(),
                reach: terminus::link::Vector2D::zero(),
            },
        )
    };
    runtime.adopt_scroll_offsets([entry(40.0, false)].into_iter());
    assert!(
        runtime
            .dispatch_component_events(&mut js_runtime)
            .is_empty()
    );
    runtime.adopt_scroll_offsets([entry(65.0, true)].into_iter());
    runtime.slot.borrow().component_events.queue_image(Some(
        crate::main::tree::ImageOutcome::Loaded {
            node: card,
            width: 40,
            height: 20,
        },
    ));
    let failures = runtime.dispatch_component_events(&mut js_runtime);
    assert!(failures.is_empty(), "no listener threw: {failures:?}");
    runtime
        .evaluate_module(
            &mut js_runtime,
            r#"
                const metrics = (top, delta) => JSON.stringify({
                  scrollTop: top, scrollLeft: 0, scrollHeight: 1000, scrollWidth: 200,
                  deltaX: 0, deltaY: delta, isDragging: false,
                });
                const expected = [
                  'scroll ' + metrics(40, 40),
                  'scroll ' + metrics(65, 25),
                  'scrollend ' + metrics(65, 0),
                  'load {"width":40,"height":20}',
                ].join('|');
                if (seen.join('|') !== expected) {
                  throw new Error('unexpected deliveries: ' + seen.join('|'));
                }
                "#,
            "app:///verify.js",
            "verifying",
        )
        .expect("verification");
}

struct StoppingComponent {
    log: Rc<RefCell<Vec<String>>>,
}

impl terminus::link::CustomElement<()> for StoppingComponent {
    fn observed_events(&self) -> &'static [&'static str] {
        &["tap"]
    }

    fn handle_event(
        &self,
        document: &mut LynxDocument,
        _element: terminus::link::NodeId,
        event: &mut terminus::link::event::ElementEvent<'_>,
    ) {
        let x = event.detail().position().map_or(-1.0, |point| point.x);
        self.log
            .borrow_mut()
            .push(format!("{}:{:?}:{x}", event.type_name(), event.phase()));
        document.set_attribute(event.target(), "data-rust", "seen");
        event.stop_propagation();
    }
}

struct ObservingComponent {
    log: Rc<RefCell<Vec<String>>>,
    stop_on_bubble: bool,
    immediate_on_bubble: bool,
}

impl terminus::link::CustomElement<()> for ObservingComponent {
    fn observed_events(&self) -> &'static [&'static str] {
        &["tap"]
    }

    fn handle_event(
        &self,
        document: &mut LynxDocument,
        _element: terminus::link::NodeId,
        event: &mut terminus::link::event::ElementEvent<'_>,
    ) {
        let phase = format!("{:?}", event.phase());
        self.log
            .borrow_mut()
            .push(format!("{}:{phase}", event.type_name()));
        document.set_attribute(event.target(), "data-rust", &phase);
        if event.phase() == terminus::link::event::EventPhase::Bubbling {
            if self.immediate_on_bubble {
                event.stop_immediate_propagation();
            } else if self.stop_on_bubble {
                event.stop_propagation();
            }
        }
    }
}

#[test]
fn component_and_script_interleave_in_w3c_phase_order_with_shared_stop() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.seen = [];
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  globalThis.build = function () {
                    const outer = __CreateElement('x-probe', 0);
                    const inner = __CreateView(0);
                    __AppendElement(page, outer);
                    __AppendElement(outer, inner);
                    globalThis.held = [page, outer, inner];
                    const note = (label) => () =>
                      seen.push(label + ':' + __GetAttributeByName(inner, 'data-rust'));
                    __AddEventListener(inner, 'tap', note('inner'), {});
                    __AddEventListener(outer, 'tap', note('outer'), {});
                  };
                };
                ",
            "app:///rust-walk.js",
        )
        .expect("main-thread script");
    let log = Rc::new(RefCell::new(Vec::new()));
    elements.tree().define(
        "x-probe",
        Box::new(StoppingComponent {
            log: Rc::clone(&log),
        }),
    );
    assert!(elements.tree().observes_event("tap"));
    runtime
        .evaluate_module(
            &mut js_runtime,
            "globalThis.build();",
            "app:///rust-walk-tree.js",
            "building",
        )
        .expect("the tree");

    runtime
        .dispatch_for_test(&mut js_runtime, node_id(4), &tap(), event_point())
        .expect("dispatch");
    assert_eq!(
        *log.borrow(),
        ["tap:Capturing:12"],
        "the component hears the capture step with the dispatch's detail and stops propagation"
    );
    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                // Capture-phase stopPropagation on outer stops inner and outer bubble listeners.
                if (seen.length !== 0) {
                  throw new Error('unexpected deliveries after capture stop: ' + seen.join('|'));
                }
                ",
            "app:///verify.js",
            "verifying",
        )
        .expect("verification");
}

#[test]
fn component_interleaves_with_script_reusing_event_and_honors_same_node_stop() {
    for immediate in [false, true] {
        let (mut js_runtime, mut runtime, elements) = runtime();
        runtime
            .run_main_thread_script(
                &mut js_runtime,
                r"
                    globalThis.seen = [];
                    globalThis.events = [];
                    globalThis.renderPage = function () {
                      const page = __CreatePage('card', 0);
                      globalThis.build = function () {
                        const outer = __CreateElement('x-interleave', 0);
                        const inner = __CreateView(0);
                        __AppendElement(page, outer);
                        __AppendElement(outer, inner);
                        globalThis.held = [page, outer, inner];
                        const note = (label) => (event) => {
                          events.push(event);
                          if (label === 'page-cap') event.marker = 'carried';
                          seen.push(
                            label + ':' + __GetAttributeByName(inner, 'data-rust') + ':' + event.marker
                          );
                        };
                        __AddEventListener(page, 'tap', note('page-cap'), { capture: true });
                        __AddEventListener(inner, 'tap', note('inner'), {});
                        __AddEventListener(outer, 'tap', note('outer-bub'), {});
                        __AddEventListener(page, 'tap', note('page-bub'), {});
                      };
                    };
                    ",
                "app:///interleave.js",
            )
            .expect("main-thread script");
        let log = Rc::new(RefCell::new(Vec::new()));
        elements.tree().define(
            "x-interleave",
            Box::new(ObservingComponent {
                log: Rc::clone(&log),
                stop_on_bubble: true,
                immediate_on_bubble: immediate,
            }),
        );
        runtime
            .evaluate_module(
                &mut js_runtime,
                "globalThis.build();",
                "app:///interleave-tree.js",
                "building",
            )
            .expect("the tree");
        runtime
            .dispatch_for_test(&mut js_runtime, node_id(4), &tap(), event_point())
            .expect("dispatch");
        assert_eq!(*log.borrow(), ["tap:Capturing", "tap:Bubbling"]);
        let expected = if immediate {
            "page-cap:null:carried|inner:Capturing:carried"
        } else {
            "page-cap:null:carried|inner:Capturing:carried|outer-bub:Bubbling:carried"
        };
        runtime
            .evaluate_module(
                &mut js_runtime,
                &format!(
                    r"
                        if (seen.join('|') !== '{expected}') {{
                          throw new Error('unexpected deliveries: ' + seen.join('|'));
                        }}
                        for (let i = 1; i < events.length; i += 1) {{
                          if (events[i] !== events[0]) {{
                            throw new Error('multi-segment split minted a second event object');
                          }}
                        }}
                        "
                ),
                "app:///interleave-verify.js",
                "verifying",
            )
            .expect("verification");
    }
}

#[test]
fn js_capture_stop_stops_descendant_component_and_mid_dispatch_add_replans() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.seen = [];
                globalThis.stopAtPage = true;
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  globalThis.build = function () {
                    const outer = __CreateElement('x-desc', 0);
                    const inner = __CreateView(0);
                    __AppendElement(page, outer);
                    __AppendElement(outer, inner);
                    globalThis.held = [page, outer, inner];
                    __AddEventListener(page, 'tap', (event) => {
                      seen.push('page-cap');
                      if (stopAtPage) {
                        event.stopPropagation();
                      } else {
                        __AddEventListener(page, 'tap', (e) => seen.push('page-added:' + (e === event)), {});
                      }
                    }, { capture: true });
                    __AddEventListener(inner, 'tap', () => seen.push('inner'), {});
                  };
                };
                ",
            "app:///js-stop-replan.js",
        )
        .expect("main-thread script");
    let log = Rc::new(RefCell::new(Vec::new()));
    elements.tree().define(
        "x-desc",
        Box::new(ObservingComponent {
            log: Rc::clone(&log),
            stop_on_bubble: false,
            immediate_on_bubble: false,
        }),
    );
    runtime
        .evaluate_module(
            &mut js_runtime,
            "globalThis.build();",
            "app:///js-stop-replan-tree.js",
            "building",
        )
        .expect("the tree");

    // 1. JS capture stopPropagation prevents descendant component and inner listener.
    runtime
        .dispatch_for_test(&mut js_runtime, node_id(4), &tap(), event_point())
        .expect("first dispatch");
    assert!(log.borrow().is_empty(), "descendant component must not run");
    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                if (seen.join('|') !== 'page-cap') {
                  throw new Error('unexpected first dispatch: ' + seen.join('|'));
                }
                seen.length = 0;
                stopAtPage = false;
                ",
            "app:///js-stop-verify.js",
            "verifying first",
        )
        .expect("first verify");

    // 2. Mid-dispatch __AddEventListener on ancestor triggers OUTCOME_REPLAN and runs on same
    //    event.
    runtime
        .dispatch_for_test(&mut js_runtime, node_id(4), &tap(), event_point())
        .expect("second dispatch");
    assert_eq!(*log.borrow(), ["tap:Capturing", "tap:Bubbling"]);
    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                if (seen.join('|') !== 'page-cap|inner|page-added:true') {
                  throw new Error('unexpected second dispatch: ' + seen.join('|'));
                }
                ",
            "app:///js-replan-verify.js",
            "verifying second",
        )
        .expect("second verify");
}

#[test]
fn add_event_delivers_on_the_real_path_and_a_catch_form_ends_the_walk() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.seen = [];
                // A card's own worklet runtime installs this; `__AddEvent`
                // reaches for it per delivery, since a worklet is the only
                // handler kind that runs in this realm.
                globalThis.runWorklet = (value, params) => value.body(params[0]);
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const outer = __CreateView(0);
                  const inner = __CreateView(0);
                  __AppendElement(page, outer);
                  __AppendElement(outer, inner);
                  globalThis.held = [page, outer, inner];
                  const note = (label) => ({
                    type: 'worklet',
                    value: {
                      body: (event) =>
                        seen.push(label + ':' + event.currentTarget.uid),
                    },
                  });
                  // A catch form on the target, a plain bind on its ancestor:
                  // the second must never be reached, and only the host can
                  // decide that, from the `stopPropagation` the catch causes.
                  __AddEvent(inner, 'catchEvent', 'tap', note('inner-catch'));
                  __AddEvent(outer, 'bindEvent', 'tap', note('outer-bind'));
                  // The same node, same name, other pass: the capture pass
                  // runs it, and the bubble pass must not reach it twice.
                  __AddEvent(page, 'capture-bind', 'tap', note('page-capture'));
                };
                ",
            "app:///handlers.js",
        )
        .expect("main-thread script");

    assert!(
        runtime
            .dispatch_for_test(&mut js_runtime, node_id(4), &tap(), event_point())
            .expect("dispatch")
    );

    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                if (seen.join('|') !== 'page-capture:2|inner-catch:4') {
                  throw new Error('unexpected deliveries: ' + seen.join('|'));
                }
                ",
            "app:///verify.js",
            "verifying",
        )
        .expect("verification");
}

#[test]
fn global_bind_handlers_run_after_the_path_even_when_a_catch_ended_it() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.seen = [];
                globalThis.runWorklet = (value, params) => value.body(params[0]);
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const outer = __CreateView(0);
                  const inner = __CreateView(0);
                  // Off the path from `inner` entirely: a sibling, so only a
                  // delivery that ignores the path can reach it.
                  const aside = __CreateView(0);
                  __AppendElement(page, outer);
                  __AppendElement(outer, inner);
                  __AppendElement(page, aside);
                  globalThis.held = [page, outer, inner, aside];
                  const note = (label) => ({
                    type: 'worklet',
                    value: {
                      body: (event) =>
                        seen.push(
                          label + ':' + event.currentTarget.uid + ':' +
                          event.target.uid + ':' + event.eventPhase,
                        ),
                    },
                  });
                  // A catch on the target ends the walk over the path.
                  __AddEvent(inner, 'catchEvent', 'tap', note('inner-catch'));
                  __AddEvent(outer, 'bindEvent', 'tap', note('outer-bind'));
                  // Both kinds on the one global registration. The string is
                  // published to the background thread, which this realm has
                  // none of, so only the worklet records here — the point of
                  // the pair is that filing one did not clear the other.
                  __AddEvent(aside, 'global-bindEvent', 'tap', 'aside:global');
                  __AddEvent(aside, 'global-bindEvent', 'tap', note('aside-global'));
                };
                ",
            "app:///global-bind.js",
        )
        .expect("main-thread script");

    assert!(
        runtime
            .dispatch_for_test(&mut js_runtime, node_id(4), &tap(), event_point())
            .expect("dispatch")
    );

    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { __GetEvents } from 'bobcat:element';
                // `outer-bind` never ran: the catch ended the path. The
                // global one did, after it, with the event's own target and
                // no phase at all.
                if (seen.join('|') !== 'inner-catch:4:4:2|aside-global:5:4:0') {
                  throw new Error('unexpected deliveries: ' + seen.join('|'));
                }
                const filed = __GetEvents(held[3]);
                if (filed.length !== 2 || filed[0].function !== 'aside:global' ||
                    filed[1].function.type !== 'worklet') {
                  throw new Error('a kind displaced the other: ' + JSON.stringify(filed));
                }
                ",
            "app:///verify.js",
            "verifying",
        )
        .expect("verification");
}

#[test]
fn a_global_only_registration_publishes_its_name_and_is_delivered() {
    let (mut js_runtime, mut runtime, _elements, mut names) =
        runtime_over_watching_names(ingredients());
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.seen = [];
                globalThis.runWorklet = (value, params) => value.body(params[0]);
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const view = __CreateView(0);
                  __AppendElement(page, view);
                  globalThis.held = [page, view];
                  __AddEvent(view, 'global-bindEvent', 'swipe', {
                    type: 'worklet',
                    value: { body: (event) => seen.push(event.currentTarget.uid) },
                  });
                };
                ",
            "app:///global-only.js",
        )
        .expect("main-thread script");
    assert!(names.contains("swipe"));

    assert!(
        runtime
            .dispatch_for_test(
                &mut js_runtime,
                node_id(2),
                &Arc::from("swipe"),
                event_point()
            )
            .expect("dispatch"),
        "a global registration alone is enough to deliver"
    );

    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { __AddEvent } from 'bobcat:element';
                if (seen.join('|') !== '3') {
                  throw new Error('unexpected deliveries: ' + seen.join('|'));
                }
                __AddEvent(held[1], 'global-bindEvent', 'swipe', null);
                ",
            "app:///verify.js",
            "verifying",
        )
        .expect("verification");
    assert!(
        !names.contains("swipe"),
        "removing the last global registration unpublishes its name like any other"
    );

    runtime
        .dispatch_for_test(
            &mut js_runtime,
            node_id(2),
            &Arc::from("swipe"),
            event_point(),
        )
        .expect("dispatch");
    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                if (seen.join('|') !== '3') {
                  throw new Error('a cleared registration was delivered to');
                }
                ",
            "app:///verify-cleared.js",
            "verifying",
        )
        .expect("verification");
}

#[test]
fn the_query_selector_papi_never_answers_the_element_it_was_asked_on() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const outer = __CreateView(0);
                  const inner = __CreateView(0);
                  __SetClasses(outer, 'row');
                  __SetClasses(inner, 'row');
                  __AppendElement(page, outer);
                  __AppendElement(outer, inner);
                  globalThis.held = [page, outer, inner];
                };
                ",
            "app:///query.js",
        )
        .expect("main-thread script");

    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import {
                  __GetElementUniqueID,
                  __GetPageElement,
                  __QuerySelector,
                  __QuerySelectorAll,
                } from 'bobcat:element';
                const [page, outer, inner] = held;
                if (__GetPageElement() !== page) {
                  throw new Error('the page element is not the page handle');
                }
                // `outer` matches `.row` itself and is the root of this
                // query: the answer is its descendant, not itself.
                if (__QuerySelector(outer, '.row', {}) !== inner) {
                  throw new Error('the root answered its own selector');
                }
                const all = __QuerySelectorAll(outer, '.row', {});
                if (all.length !== 1 || all[0] !== inner) {
                  throw new Error(
                    'all: ' + all.map(__GetElementUniqueID).join('|'),
                  );
                }
                // From the page, both rows: the exclusion is of the root
                // alone, not of matching descendants.
                const fromPage = __QuerySelectorAll(page, '.row', {});
                if (fromPage.length !== 2 || fromPage[0] !== outer ||
                    fromPage[1] !== inner) {
                  throw new Error(
                    'fromPage: ' + fromPage.map(__GetElementUniqueID).join('|'),
                  );
                }
                if (__QuerySelector(inner, '.row', {}) !== undefined ||
                    __QuerySelectorAll(inner, '.row', {}).length !== 0) {
                  throw new Error('a leaf answered itself');
                }
                ",
            "app:///verify.js",
            "verifying",
        )
        .expect("verification");
}

#[test]
fn a_dataset_entry_is_matched_by_a_data_attribute_selector() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const added = __CreateView(0);
                  const set = __CreateView(0);
                  const plain = __CreateView(0);
                  __AddDataset(added, 'test', 'x');
                  __SetDataset(set, {test: 'y', count: 7, item: {id: 3}});
                  __AppendElement(page, added);
                  __AppendElement(page, set);
                  __AppendElement(page, plain);
                  globalThis.held = [page, added, set, plain];
                };
                ",
            "app:///dataset-selector.js",
        )
        .expect("main-thread script");

    runtime
        .evaluate_module(
            &mut js_runtime,
            r#"
                import {
                  __AddDataset,
                  __GetDataset,
                  __QuerySelector,
                  __QuerySelectorAll,
                  __SetDataset,
                } from 'bobcat:element';
                const [page, added, set, plain] = held;
                const names = new Map([[added, 'added'], [set, 'set'], [plain, 'plain']]);
                const expectAll = (selector, ...expected) => {
                  const found = __QuerySelectorAll(page, selector, {});
                  const got = found.map(element => names.get(element)).join(',');
                  if (got !== expected.map(element => names.get(element)).join(',')) {
                    throw new Error(selector + ' matched [' + got + ']');
                  }
                };
                expectAll('[data-test]', added, set);
                expectAll('[data-test="x"]', added);
                expectAll('[data-test="y"]', set);
                if (__QuerySelector(page, '[data-test="y"]', {}) !== set) {
                  throw new Error('the first match of [data-test="y"]');
                }
                // A non-string value is matched by its string, an object by
                // its JSON text.
                expectAll('[data-count="7"]', set);
                expectAll('[data-item=\'{"id":3}\']', set);

                // An update is what the selector sees next.
                __AddDataset(added, 'test', 'z');
                __SetDataset(set, {test: 'x'});
                expectAll('[data-test="z"]', added);
                expectAll('[data-test="x"]', set);
                // `__SetDataset` merges: the keys it did not name are still
                // in the dataset, and so still on the node.
                expectAll('[data-count="7"]', set);

                // A null or undefined value has no attribute; the key stays
                // in the typed dataset.
                __AddDataset(added, 'test', undefined);
                __SetDataset(set, {test: null});
                expectAll('[data-test]');
                if (!('test' in __GetDataset(added)) || __GetDataset(set).test !== null) {
                  throw new Error('a removed attribute dropped its dataset key');
                }
                __AddDataset(added, 'test', 'again');
                expectAll('[data-test]', added);

                // An uppercase key is matched under either spelling, as an
                // HTML element's attribute is.
                __AddDataset(plain, 'testId', 'row');
                expectAll('[data-testId="row"]', plain);
                expectAll('[data-testid="row"]', plain);

                const typed = __GetDataset(set);
                if (typed.count !== 7 || typed.item.id !== 3 || typed.test !== null) {
                  throw new Error('typed dataset: ' + JSON.stringify(typed));
                }
                if (__GetDataset(plain).testId !== 'row' || 'testid' in __GetDataset(plain)) {
                  throw new Error('typed dataset key: ' + JSON.stringify(__GetDataset(plain)));
                }
                "#,
            "app:///verify.js",
            "verifying",
        )
        .expect("verification");
}

#[test]
fn a_dataset_write_restyles_an_attribute_selector_rule() {
    use crate::resource::{LoadedSource, StyleSheetSource};
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script_over_sheets(
            &mut js_runtime,
            vec![(
                "app:///index.css",
                LoadedSource::StyleSheet(StyleSheetSource::Text(
                    ".box{width:20px;height:10px} \
                     .box[data-state=\"on\"]{width:90px} \
                     .box[data-wide]{height:40px}"
                        .into(),
                )),
            )],
            r"
                const page = __CreatePage('card', 0);
                const first = __CreateView(0);
                const second = __CreateView(0);
                __SetClasses(first, 'box');
                __SetClasses(second, 'box');
                __AddDataset(first, 'state', 'on');
                __AppendElement(page, first);
                __AppendElement(page, second);
                globalThis.held = [first, second];
            ",
            "app:///main.js",
        )
        .expect("main-thread script");
    let sizes = || {
        let tree = elements.tree();
        [3, 4].map(|id| {
            let size = tree.rounded_layout(node_id(id)).unwrap().size;
            (size.width, size.height)
        })
    };
    assert_eq!(sizes(), [(90.0, 10.0), (20.0, 10.0)]);

    let mut step = |script: &str, name: &str| {
        let source = format!(
            "import {{__AddDataset, __SetDataset, __FlushElementTree}} from 'bobcat:element';
             const [first, second] = held;
             {script}
             __FlushElementTree();"
        );
        runtime
            .evaluate_module(&mut js_runtime, &source, name, "writing a dataset")
            .expect("the dataset write");
    };
    step(
        "__AddDataset(first, 'state', 'off'); __SetDataset(second, {state: 'on', wide: true});",
        "app:///swap.js",
    );
    assert_eq!(sizes(), [(20.0, 10.0), (90.0, 40.0)]);
    step("__SetDataset(second, {state: null});", "app:///clear.js");
    assert_eq!(sizes(), [(20.0, 10.0), (20.0, 40.0)]);
    step("__AddDataset(second, 'wide', false);", "app:///narrow.js");
    assert_eq!(sizes(), [(20.0, 10.0), (20.0, 10.0)]);
}

#[test]
fn invoke_answers_a_bounding_client_rect_carrying_the_elements_id_and_dataset() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const view = __CreateView(0);
                  __SetInlineStyles(view, 'width:100px;height:50px;margin-left:20px');
                  __AppendElement(page, view);
                  globalThis.held = [page, view];
                };
                ",
            "app:///invoke.js",
        )
        .expect("main-thread script");

    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import {
                  __FlushElementTree,
                  __InvokeUIMethod,
                  __SetDataset,
                  __SetID,
                } from 'bobcat:element';
                const [, view] = held;
                // The callback is synchronous and runs exactly once, which is
                // what a card that measures and then acts in one job needs.
                globalThis.measure = (element, method) => {
                  let answer;
                  let calls = 0;
                  __InvokeUIMethod(element, method, {}, result => {
                    answer = result;
                    calls += 1;
                  });
                  if (calls !== 1) throw new Error('the callback ran ' + calls + ' times');
                  return answer;
                };
                __FlushElementTree();
                const measured = measure(view, 'boundingClientRect');
                const expected = {
                  id: '', dataset: {}, left: 20, top: 0,
                  right: 120, bottom: 50, width: 100, height: 50,
                };
                if (measured.code !== 0) throw new Error(JSON.stringify(measured));
                for (const key of Object.keys(expected)) {
                  if (JSON.stringify(measured.data[key]) !== JSON.stringify(expected[key])) {
                    throw new Error(key + ': ' + JSON.stringify(measured.data));
                  }
                }
                __SetID(view, 'target');
                __SetDataset(view, {k: 1});
                const named = measure(view, 'boundingClientRect');
                if (named.data.id !== 'target' || named.data.dataset.k !== 1) {
                  throw new Error(JSON.stringify(named));
                }
                // Neither attribute moved the box, and neither did measuring.
                if (named.data.left !== 20 || named.data.width !== 100) {
                  throw new Error(JSON.stringify(named));
                }
                // Any other method is unknown to the engine: the shared
                // table's code 3, without a throw and without a `data`.
                const unsupported = measure(view, 'requestUIInfo');
                if (unsupported.code !== 3 || unsupported.data !== undefined) {
                  throw new Error(JSON.stringify(unsupported));
                }
                ",
            "app:///measure.js",
            "measuring",
        )
        .expect("measuring");
}

#[test]
#[expect(clippy::too_many_lines, reason = "one scenario over both invoke paths")]
fn select_tab_turns_a_viewpager_through_both_invoke_paths() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const pager = __CreateElement('x-viewpager-ng', 0);
                  __SetID(pager, 'pager');
                  __SetInlineStyles(pager, 'width:200px;height:100px');
                  __AppendElement(page, pager);
                  for (let i = 0; i < 4; i++) {
                    __AppendElement(pager, __CreateElement('x-viewpager-item-ng', 0));
                  }
                  const view = __CreateView(0);
                  __SetID(view, 'plain');
                  __AppendElement(page, view);
                  globalThis.held = [page, pager, view];
                };
                ",
            "app:///pager.js",
        )
        .expect("main-thread script");
    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import {
                  __BobcatQueryNodes,
                  __FlushElementTree,
                  __InvokeUIMethod,
                } from 'bobcat:element';
                __FlushElementTree();
                globalThis.viaPapi = (element, method, params) => {
                  let answer;
                  let calls = 0;
                  __InvokeUIMethod(element, method, params, result => {
                    answer = result;
                    calls += 1;
                  });
                  if (calls !== 1) throw new Error('the callback ran ' + calls + ' times');
                  return answer;
                };
                globalThis.viaQuery = (selector, method, params) => __BobcatQueryNodes({
                  bobcat: 'runtime', method: 'nodeQuery', operation: 'invoke',
                  token: {type: 0, identifier: selector, component_id: '',
                          first_only: true, root_unique_id: undefined},
                  params: {method, params},
                });
                globalThis.expectCode = (answer, code) => {
                  if (answer.code !== code || answer.data !== undefined) {
                    throw new Error('expected ' + code + ', got ' + JSON.stringify(answer));
                  }
                };
                ",
            "app:///helpers.js",
            "helpers",
        )
        .expect("helpers");
    let pager = {
        let tree = elements.tree();
        let page = tree.document_element().id();
        tree.get(page).expect("the page").child_ids()[0]
    };
    let offset = || elements.tree().scroll_offset(pager);
    let request = || {
        let mut tree = elements.tree();
        let frame = tree.commit();
        let slot = frame
            .slot_of(pager)
            .expect("the pager is a scroll container");
        frame.scroll_slots()[slot as usize]
            .request
            .map(|request| (request.target, request.behavior))
    };
    let steps = std::cell::Cell::new(0);
    let run = |runtime: &mut MainThreadRuntime, js_runtime: &mut ScriptRuntime, source: &str| {
        steps.set(steps.get() + 1);
        let name = format!("app:///step-{}.js", steps.get());
        runtime
            .evaluate_module(js_runtime, source, &name, "step")
            .expect("step");
    };

    run(
        &mut runtime,
        &mut js_runtime,
        "expectCode(viaPapi(held[1], 'selectTab', {index: 2, smooth: false}), 0);",
    );
    assert_eq!(
        offset(),
        terminus::link::Vector2D::new(400.0, 0.0),
        "instant: at once"
    );
    assert_eq!(
        request(),
        Some((
            terminus::link::Vector2D::new(400.0, 0.0),
            terminus::link::scroll::ScrollBehavior::Instant
        ))
    );

    run(
        &mut runtime,
        &mut js_runtime,
        "expectCode(viaQuery('#pager', 'selectTab', {index: 1, smooth: true}), 0);",
    );
    assert_eq!(
        offset(),
        terminus::link::Vector2D::new(400.0, 0.0),
        "smooth: the painter's"
    );
    assert_eq!(
        request(),
        Some((
            terminus::link::Vector2D::new(200.0, 0.0),
            terminus::link::scroll::ScrollBehavior::Smooth
        ))
    );

    for source in [
        "expectCode(viaPapi(held[1], 'selectTab', {index: 3}), 0);",
        "expectCode(viaQuery('#pager', 'selectTab', {index: 3}), 0);",
    ] {
        run(&mut runtime, &mut js_runtime, source);
        assert_eq!(
            offset(),
            terminus::link::Vector2D::new(400.0, 0.0),
            "{source}"
        );
        assert_eq!(
            request(),
            Some((
                terminus::link::Vector2D::new(600.0, 0.0),
                terminus::link::scroll::ScrollBehavior::Smooth
            )),
            "{source}"
        );
    }

    let pending = elements.tree().pending_scroll_request(pager);
    run(
        &mut runtime,
        &mut js_runtime,
        r"
            for (const params of [{}, {index: NaN}, {index: Infinity}, {index: '1'},
                                  {smooth: false}, undefined, null]) {
              expectCode(viaPapi(held[1], 'selectTab', params), 4);
              expectCode(viaQuery('#pager', 'selectTab', params), 4);
            }
            ",
    );
    assert_eq!(offset(), terminus::link::Vector2D::new(400.0, 0.0));
    assert_eq!(elements.tree().pending_scroll_request(pager), pending);

    run(
        &mut runtime,
        &mut js_runtime,
        r"
            for (const index of [4, 9, -1]) {
              expectCode(viaPapi(held[1], 'selectTab', {index, smooth: false}), 4);
              expectCode(viaQuery('#pager', 'selectTab', {index, smooth: false}), 4);
            }
            ",
    );
    assert_eq!(offset(), terminus::link::Vector2D::new(400.0, 0.0));
    assert_eq!(elements.tree().pending_scroll_request(pager), pending);

    run(
        &mut runtime,
        &mut js_runtime,
        r"
            // `selectTab` belongs to the pager tags alone.
            expectCode(viaPapi(held[2], 'selectTab', {index: 1}), 3);
            expectCode(viaQuery('#plain', 'selectTab', {index: 1}), 3);
            // And the pager has no other method than the ones every element
            // has. `scrollTo` is the base set's CSSOM-View method, which reads
            // no `index`: it answers 0 and keeps the offset.
            expectCode(viaPapi(held[1], 'scrollTo', {index: 1}), 0);
            expectCode(viaQuery('#pager', 'selectPage', {index: 1}), 3);
            // `boundingClientRect` still answers its rect, params or none.
            for (const answer of [viaPapi(held[1], 'boundingClientRect', {index: 1}),
                                  viaQuery('#pager', 'boundingClientRect', undefined)]) {
              const {code, data} = answer;
              if (code !== 0 || data.id !== 'pager' || data.left !== 0 || data.top !== 0 ||
                  data.width !== 200 || data.height !== 100 || data.right !== 200 ||
                  data.bottom !== 100) {
                throw new Error(JSON.stringify(answer));
              }
            }
            ",
    );
    assert_eq!(offset(), terminus::link::Vector2D::new(400.0, 0.0));
}

#[test]
fn an_autoplaying_swiper_arms_the_pages_deadline_and_turns_when_due() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const swiper = __CreateElement('x-swiper', 0);
                  __SetInlineStyles(swiper, 'width:200px;height:100px');
                  __AppendElement(page, swiper);
                  for (let i = 0; i < 3; i++) {
                    __AppendElement(swiper, __CreateElement('x-swiper-item', 0));
                  }
                  __FlushElementTree();
                  globalThis.swiper = swiper;
                };
                ",
            "app:///autoplay.js",
        )
        .expect("main-thread script");
    assert_eq!(runtime.next_deadline(), None, "no autoplay, nothing armed");

    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { __SetAttribute } from 'bobcat:element';
                __SetAttribute(swiper, 'interval', '20');
                __SetAttribute(swiper, 'autoplay', true);
                ",
            "app:///start.js",
            "starting autoplay",
        )
        .expect("starting autoplay");
    let armed = runtime
        .next_deadline()
        .expect("the swiper's timer is armed");
    let wait = armed.duration_since(ClockInstant::now());
    assert!(
        wait <= std::time::Duration::from_millis(20),
        "one interval away"
    );

    let content = {
        let tree = elements.tree();
        let page = tree.document_element().id();
        let swiper = tree.get(page).expect("the page").child_ids()[0];
        crate::main::tree::swiper::content(&tree, swiper).expect("the swiper's `#content`")
    };
    assert!(
        runtime.run_due_timers(&mut js_runtime).is_empty(),
        "a turn throws nothing"
    );
    assert_eq!(
        elements.tree().pending_scroll_request(content),
        None,
        "not due yet"
    );

    std::thread::sleep(wait + std::time::Duration::from_millis(5));
    assert!(runtime.run_due_timers(&mut js_runtime).is_empty());
    let frame = elements.tree().commit();
    let slot = frame.slot_of(content).expect("the scroller has a slot");
    let request = frame.scroll_slots()[slot as usize]
        .request
        .expect("the turn is a scroll request");
    assert_eq!(
        request.target,
        terminus::link::Vector2D::new(200.0, 0.0),
        "the next item"
    );
    assert_eq!(
        request.behavior,
        terminus::link::scroll::ScrollBehavior::Smooth
    );
    assert!(request.yields_to_pointer);
    assert!(
        runtime.next_deadline().expect("armed again") > armed,
        "the following turn"
    );
}

#[test]
#[expect(clippy::too_many_lines, reason = "one scenario over both invoke paths")]
fn scroll_to_turns_a_swiper_through_both_invoke_paths() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const swiper = __CreateElement('x-swiper', 0);
                  __SetID(swiper, 'swiper');
                  __SetInlineStyles(swiper, 'width:200px;height:100px');
                  __AppendElement(page, swiper);
                  for (let i = 0; i < 4; i++) {
                    __AppendElement(swiper, __CreateElement('x-swiper-item', 0));
                  }
                  const view = __CreateView(0);
                  __SetID(view, 'plain');
                  __AppendElement(page, view);
                  globalThis.held = [page, swiper, view];
                };
                ",
            "app:///swiper.js",
        )
        .expect("main-thread script");
    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import {
                  __BobcatQueryNodes,
                  __FlushElementTree,
                  __InvokeUIMethod,
                } from 'bobcat:element';
                __FlushElementTree();
                globalThis.viaPapi = (element, method, params) => {
                  let answer;
                  let calls = 0;
                  __InvokeUIMethod(element, method, params, result => {
                    answer = result;
                    calls += 1;
                  });
                  if (calls !== 1) throw new Error('the callback ran ' + calls + ' times');
                  return answer;
                };
                globalThis.viaQuery = (selector, method, params) => __BobcatQueryNodes({
                  bobcat: 'runtime', method: 'nodeQuery', operation: 'invoke',
                  token: {type: 0, identifier: selector, component_id: '',
                          first_only: true, root_unique_id: undefined},
                  params: {method, params},
                });
                globalThis.expectCode = (answer, code) => {
                  if (answer.code !== code || answer.data !== undefined) {
                    throw new Error('expected ' + code + ', got ' + JSON.stringify(answer));
                  }
                };
                ",
            "app:///helpers.js",
            "helpers",
        )
        .expect("helpers");
    let scroller = {
        let tree = elements.tree();
        let page = tree.document_element().id();
        let swiper = tree.get(page).expect("the page").child_ids()[0];
        crate::main::tree::swiper::content(&tree, swiper).expect("the swiper's `#content`")
    };
    let offset = || elements.tree().scroll_offset(scroller);
    let request = || {
        let mut tree = elements.tree();
        let frame = tree.commit();
        let slot = frame
            .slot_of(scroller)
            .expect("`#content` is a scroll container");
        frame.scroll_slots()[slot as usize]
            .request
            .map(|request| (request.target, request.behavior))
    };
    let steps = std::cell::Cell::new(0);
    let run = |runtime: &mut MainThreadRuntime, js_runtime: &mut ScriptRuntime, source: &str| {
        steps.set(steps.get() + 1);
        let name = format!("app:///step-{}.js", steps.get());
        runtime
            .evaluate_module(js_runtime, source, &name, "step")
            .expect("step");
    };

    run(
        &mut runtime,
        &mut js_runtime,
        "expectCode(viaPapi(held[1], 'scrollTo', {index: 2, smooth: false}), 0);",
    );
    assert_eq!(
        offset(),
        terminus::link::Vector2D::new(400.0, 0.0),
        "instant: at once"
    );
    assert_eq!(
        request(),
        Some((
            terminus::link::Vector2D::new(400.0, 0.0),
            terminus::link::scroll::ScrollBehavior::Instant
        ))
    );

    run(
        &mut runtime,
        &mut js_runtime,
        "expectCode(viaQuery('#swiper', 'scrollTo', {index: 1, smooth: true}), 0);",
    );
    assert_eq!(
        offset(),
        terminus::link::Vector2D::new(400.0, 0.0),
        "smooth: the painter's"
    );
    assert_eq!(
        request(),
        Some((
            terminus::link::Vector2D::new(200.0, 0.0),
            terminus::link::scroll::ScrollBehavior::Smooth
        ))
    );

    for source in [
        "expectCode(viaPapi(held[1], 'scrollTo', {index: 3}), 0);",
        "expectCode(viaQuery('#swiper', 'scrollTo', {index: 3}), 0);",
    ] {
        run(&mut runtime, &mut js_runtime, source);
        assert_eq!(
            offset(),
            terminus::link::Vector2D::new(400.0, 0.0),
            "{source}"
        );
        assert_eq!(
            request(),
            Some((
                terminus::link::Vector2D::new(600.0, 0.0),
                terminus::link::scroll::ScrollBehavior::Smooth
            )),
            "{source}"
        );
    }

    let pending = elements.tree().pending_scroll_request(scroller);
    run(
        &mut runtime,
        &mut js_runtime,
        r"
            for (const params of [{}, {index: NaN}, {index: Infinity}, {index: '1'},
                                  {smooth: false}, undefined, null]) {
              expectCode(viaPapi(held[1], 'scrollTo', params), 4);
              expectCode(viaQuery('#swiper', 'scrollTo', params), 4);
            }
            ",
    );
    assert_eq!(offset(), terminus::link::Vector2D::new(400.0, 0.0));
    assert_eq!(elements.tree().pending_scroll_request(scroller), pending);

    run(
        &mut runtime,
        &mut js_runtime,
        r"
            for (const index of [4, 9, -1]) {
              expectCode(viaPapi(held[1], 'scrollTo', {index, smooth: false}), 4);
              expectCode(viaQuery('#swiper', 'scrollTo', {index, smooth: false}), 4);
            }
            ",
    );
    assert_eq!(offset(), terminus::link::Vector2D::new(400.0, 0.0));
    assert_eq!(elements.tree().pending_scroll_request(scroller), pending);

    run(
        &mut runtime,
        &mut js_runtime,
        r"
            // On a plain view `scrollTo` is the base set's CSSOM-View method,
            // which does nothing on a box that is no scroll container and
            // answers 0, as web-core's `HTMLElement.scrollTo` does.
            expectCode(viaPapi(held[2], 'scrollTo', {index: 1}), 0);
            expectCode(viaQuery('#plain', 'scrollTo', {index: 1}), 0);
            // And the swiper has no other method than the ones every element has.
            expectCode(viaPapi(held[1], 'selectTab', {index: 1}), 3);
            expectCode(viaQuery('#swiper', 'scrollToNext', undefined), 3);
            // `boundingClientRect` still answers the host's rect.
            for (const answer of [viaPapi(held[1], 'boundingClientRect', {index: 1}),
                                  viaQuery('#swiper', 'boundingClientRect', undefined)]) {
              const {code, data} = answer;
              if (code !== 0 || data.id !== 'swiper' || data.left !== 0 || data.top !== 0 ||
                  data.width !== 200 || data.height !== 100) {
                throw new Error(JSON.stringify(answer));
              }
            }
            ",
    );
    assert_eq!(offset(), terminus::link::Vector2D::new(400.0, 0.0));
}

#[test]
#[expect(clippy::too_many_lines, reason = "one scenario over both invoke paths")]
fn a_refresh_view_answers_its_three_methods_through_both_invoke_paths() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const view = __CreateElement('x-refresh-view', 0);
                  __SetID(view, 'refresh');
                  __SetInlineStyles(view, 'width:200px;height:400px');
                  __AppendElement(page, view);
                  const header = __CreateElement('x-refresh-header', 0);
                  __SetInlineStyles(header, 'height:50px');
                  const content = __CreateView(0);
                  __SetInlineStyles(content, 'height:100%');
                  const footer = __CreateElement('x-refresh-footer', 0);
                  __SetInlineStyles(footer, 'height:50px');
                  __AppendElement(view, header);
                  __AppendElement(view, content);
                  __AppendElement(view, footer);
                  globalThis.held = [page, view];
                };
                ",
            "app:///refresh-view.js",
        )
        .expect("main-thread script");
    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import {
                  __BobcatQueryNodes,
                  __FlushElementTree,
                  __InvokeUIMethod,
                } from 'bobcat:element';
                __FlushElementTree();
                globalThis.viaPapi = (method, params) => {
                  let answer;
                  let calls = 0;
                  __InvokeUIMethod(held[1], method, params, result => {
                    answer = result;
                    calls += 1;
                  });
                  if (calls !== 1) throw new Error('the callback ran ' + calls + ' times');
                  return answer;
                };
                globalThis.viaQuery = (method, params) => __BobcatQueryNodes({
                  bobcat: 'runtime', method: 'nodeQuery', operation: 'invoke',
                  token: {type: 0, identifier: '#refresh', component_id: '',
                          first_only: true, root_unique_id: undefined},
                  params: {method, params},
                });
                globalThis.expectCode = (answer, code) => {
                  if (answer.code !== code || answer.data !== undefined) {
                    throw new Error('expected ' + code + ', got ' + JSON.stringify(answer));
                  }
                };
                ",
            "app:///helpers.js",
            "helpers",
        )
        .expect("helpers");
    let container = {
        let tree = elements.tree();
        let page = tree.document_element().id();
        let view = tree.get(page).expect("the page").child_ids()[0];
        crate::main::tree::refresh_view::container(&tree, view)
            .expect("the refresh view's `#container`")
    };
    let offset = || elements.tree().scroll_offset(container);
    let request = || {
        let mut tree = elements.tree();
        let frame = tree.commit();
        let slot = frame
            .slot_of(container)
            .expect("`#container` is a scroll container");
        frame.scroll_slots()[slot as usize]
            .request
            .map(|request| (request.target, request.behavior))
    };
    let instant = Some((
        terminus::link::Vector2D::new(0.0, 120.0),
        terminus::link::scroll::ScrollBehavior::Instant,
    ));
    let smooth = Some((
        terminus::link::Vector2D::new(0.0, 170.0),
        terminus::link::scroll::ScrollBehavior::Smooth,
    ));
    assert_eq!(
        offset(),
        terminus::link::Vector2D::new(0.0, 170.0),
        "opens on `#content`"
    );
    let steps = std::cell::Cell::new(0);
    let run = |runtime: &mut MainThreadRuntime, js_runtime: &mut ScriptRuntime, source: &str| {
        steps.set(steps.get() + 1);
        let name = format!("app:///step-{}.js", steps.get());
        runtime
            .evaluate_module(js_runtime, source, &name, "step")
            .expect("step");
    };

    for (source, carried) in [
        ("expectCode(viaPapi('autoStartRefresh', {}), 0);", instant),
        (
            "expectCode(viaQuery('finishRefresh', undefined), 0);",
            smooth,
        ),
        (
            "expectCode(viaQuery('autoStartRefresh', undefined), 0);",
            instant,
        ),
        ("expectCode(viaPapi('finishLoadMore', null), 0);", smooth),
        (
            "expectCode(viaPapi('autoStartRefresh', undefined), 0);",
            instant,
        ),
        ("expectCode(viaPapi('finishRefresh', {}), 0);", smooth),
        ("expectCode(viaQuery('finishLoadMore', {}), 0);", smooth),
    ] {
        run(&mut runtime, &mut js_runtime, source);
        assert_eq!(
            offset(),
            terminus::link::Vector2D::new(0.0, 120.0),
            "{source}"
        );
        assert_eq!(request(), carried, "{source}");
    }

    let pending = elements.tree().pending_scroll_request(container);
    run(
        &mut runtime,
        &mut js_runtime,
        r"
            expectCode(viaPapi('selectTab', {index: 1}), 3);
            expectCode(viaQuery('selectTab', {index: 1}), 3);
            expectCode(viaPapi('startRefresh', {}), 3);
            ",
    );
    assert_eq!(elements.tree().pending_scroll_request(container), pending);
    assert_eq!(offset(), terminus::link::Vector2D::new(0.0, 120.0));
}

#[test]
#[expect(clippy::too_many_lines, reason = "one scenario over both invoke paths")]
fn a_foldview_answers_set_fold_expanded_through_both_invoke_paths() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const fold = __CreateElement('x-foldview-ng', 0);
                  __SetID(fold, 'fold');
                  __SetInlineStyles(fold, 'width:200px;height:300px');
                  __AppendElement(page, fold);
                  const toolbar = __CreateElement('x-foldview-toolbar-ng', 0);
                  __SetInlineStyles(toolbar, 'height:20px');
                  const header = __CreateElement('x-foldview-header-ng', 0);
                  __SetInlineStyles(header, 'height:100px');
                  const slot = __CreateElement('x-foldview-slot-ng', 0);
                  __AppendElement(fold, toolbar);
                  __AppendElement(fold, header);
                  __AppendElement(fold, slot);
                  globalThis.held = [page, fold];
                };
                ",
            "app:///foldview.js",
        )
        .expect("main-thread script");
    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import {
                  __BobcatQueryNodes,
                  __FlushElementTree,
                  __InvokeUIMethod,
                } from 'bobcat:element';
                __FlushElementTree();
                globalThis.viaPapi = (method, params) => {
                  let answer;
                  let calls = 0;
                  __InvokeUIMethod(held[1], method, params, result => {
                    answer = result;
                    calls += 1;
                  });
                  if (calls !== 1) throw new Error('the callback ran ' + calls + ' times');
                  return answer;
                };
                globalThis.viaQuery = (method, params) => __BobcatQueryNodes({
                  bobcat: 'runtime', method: 'nodeQuery', operation: 'invoke',
                  token: {type: 0, identifier: '#fold', component_id: '',
                          first_only: true, root_unique_id: undefined},
                  params: {method, params},
                });
                globalThis.expectCode = (answer, code) => {
                  if (answer.code !== code || answer.data !== undefined) {
                    throw new Error('expected ' + code + ', got ' + JSON.stringify(answer));
                  }
                };
                ",
            "app:///helpers.js",
            "helpers",
        )
        .expect("helpers");
    let fold = {
        let tree = elements.tree();
        let page = tree.document_element().id();
        tree.get(page).expect("the page").child_ids()[0]
    };
    assert_eq!(
        elements
            .tree()
            .scroll_box(fold)
            .map(|scroll_box| scroll_box.max_offset()),
        Some(terminus::link::Vector2D::new(0.0, 80.0)),
        "the header height less the toolbar height"
    );
    let offset = || elements.tree().scroll_offset(fold).y;
    let steps = std::cell::Cell::new(0);
    let run = |runtime: &mut MainThreadRuntime, js_runtime: &mut ScriptRuntime, source: &str| {
        steps.set(steps.get() + 1);
        let name = format!("app:///step-{}.js", steps.get());
        runtime
            .evaluate_module(js_runtime, source, &name, "step")
            .expect("step");
    };
    for (source, expected) in [
        (
            "expectCode(viaPapi('setFoldExpanded', {offset: 50, smooth: false}), 0);",
            50.0,
        ),
        (
            "expectCode(viaQuery('setFoldExpanded', {offset: 500, smooth: false}), 0);",
            80.0,
        ),
        (
            "expectCode(viaQuery('setFoldExpanded', {offset: '10px', smooth: false}), 0);",
            10.0,
        ),
        ("expectCode(viaPapi('setFoldExpanded', {}), 4);", 10.0),
        (
            "expectCode(viaQuery('setFoldExpanded', undefined), 4);",
            10.0,
        ),
        ("expectCode(viaPapi('getScrollInfo', {}), 3);", 10.0),
        ("expectCode(viaQuery('getScrollInfo', {}), 3);", 10.0),
        ("expectCode(viaPapi('scrollBy', {offset: 30}), 0);", 10.0),
        ("expectCode(viaQuery('scrollTo', {top: 70}), 0);", 70.0),
        ("expectCode(viaPapi('scrollTo', {top: 10}), 0);", 10.0),
    ] {
        run(&mut runtime, &mut js_runtime, source);
        assert!((offset() - expected).abs() < f32::EPSILON, "{source}");
    }
}

#[test]
fn a_markdown_answers_its_ui_methods_through_invoke() {
    let (mut js_runtime, mut runtime, _elements) = text_runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const markdown = __CreateElement('x-markdown', 0);
                  __SetInlineStyles(markdown, 'font-family:Ahem;font-size:10px;width:300px');
                  __SetAttribute(markdown, 'content-id', 'doc-1');
                  __SetAttribute(markdown, 'content', 'see [docs](https://a.test/) ![i](x.png)');
                  __AppendElement(page, markdown);
                  globalThis.held = [page, markdown];
                };
                ",
            "app:///markdown-methods.js",
        )
        .expect("main-thread script");
    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { __FlushElementTree, __InvokeUIMethod } from 'bobcat:element';
                __FlushElementTree();
                const call = (method, params) => {
                  let answer;
                  __InvokeUIMethod(held[1], method, params, result => { answer = result; });
                  return answer;
                };
                const expectAnswer = (answer, code, data) => {
                  if (answer.code !== code || JSON.stringify(answer.data) !== JSON.stringify(data)) {
                    throw new Error('expected ' + JSON.stringify({code, data}) + ', got ' +
                                    JSON.stringify(answer));
                  }
                };
                expectAnswer(call('getContent', {start: 4, end: 9}), 0, {content: '[docs]'});
                expectAnswer(call('getImages', {}), 0, {images: ['x.png']});
                expectAnswer(call('getParseResult', {tags: ['a', 'img']}), 0, {
                  id: 'doc-1',
                  result: {a: [{start: 4, end: 8}], img: [{start: 0, end: 0}]},
                });
                expectAnswer(call('getParseResult', {}), 4, undefined);
                // 'docs' is rendered 4..8, 40px into the line.
                const box = {left: 40, top: 0, right: 80, bottom: 14, width: 40, height: 14};
                expectAnswer(call('getTextBoundingRect', {start: 4, end: 8}), 0,
                             {boundingRect: box, boxes: [box]});
                expectAnswer(call('getCharIndexByPoint', {x: 45, y: 5}), 0, {index: 4});
                expectAnswer(call('getCharIndexByPoint', {x: 45, y: 5, indexType: 'source'}), 0,
                             {index: 5});
                expectAnswer(call('getSelectedText', {}), 3, undefined);
                ",
            "app:///markdown-method-calls.js",
            "markdown methods",
        )
        .expect("the markdown's methods answer as expected");
}

#[test]
fn a_text_answers_get_text_bounding_rect_through_both_invoke_paths() {
    let (mut js_runtime, mut runtime, _elements) = text_runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const text = __CreateText(0);
                  __SetID(text, 'label');
                  __SetAttribute(text, 'text-selection', 'true');
                  __SetInlineStyles(text,
                    'position:absolute;left:20px;top:30px;padding:5px;' +
                    'font-family:Ahem;font-size:10px');
                  __AppendElement(text, __CreateRawText('abcdef'));
                  __AppendElement(page, text);
                  const view = __CreateView(0);
                  __AppendElement(page, view);
                  globalThis.held = [page, text, view];
                };
                ",
            "app:///text-methods.js",
        )
        .expect("main-thread script");
    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import {
                  __BobcatQueryNodes,
                  __FlushElementTree,
                  __InvokeUIMethod,
                } from 'bobcat:element';
                __FlushElementTree();
                const viaPapi = (element, method, params) => {
                  let answer;
                  let calls = 0;
                  __InvokeUIMethod(element, method, params, result => {
                    answer = result;
                    calls += 1;
                  });
                  if (calls !== 1) throw new Error('the callback ran ' + calls + ' times');
                  return answer;
                };
                const viaQuery = (method, params) => __BobcatQueryNodes({
                  bobcat: 'runtime', method: 'nodeQuery', operation: 'invoke',
                  token: {type: 0, identifier: '#label', component_id: '',
                          first_only: true, root_unique_id: undefined},
                  params: {method, params},
                });
                const expectAnswer = (answer, code, data) => {
                  if (answer.code !== code || JSON.stringify(answer.data) !== JSON.stringify(data)) {
                    throw new Error('expected ' + JSON.stringify({code, data}) + ', got ' +
                                    JSON.stringify(answer));
                  }
                };
                // Units 1 and 2, b and c, at x 10..30 of the paragraph, whose
                // content box starts at (25, 35).
                const box = {left: 35, top: 35, right: 55, bottom: 45, width: 20, height: 10};
                const found = {boundingRect: box, boxes: [box]};
                expectAnswer(viaPapi(held[1], 'getTextBoundingRect', {start: 1, end: 3}), 0, found);
                expectAnswer(viaQuery('getTextBoundingRect', {start: 1, end: 3}), 0, found);
                expectAnswer(viaPapi(held[1], 'getTextBoundingRect', {start: 3, end: 1}), 4,
                             undefined);
                expectAnswer(viaQuery('getTextBoundingRect', {start: 3, end: 1}), 4, undefined);
                expectAnswer(viaPapi(held[1], 'getTextBoundingRect', {start: 0, end: 99}), 8,
                             undefined);
                expectAnswer(viaQuery('getTextBoundingRect', {start: 0, end: 99}), 8, undefined);
                expectAnswer(viaPapi(held[1], 'getSelectedText', {}), 0, {selectedText: ''});
                // Border-box points: 12px into the content is b's left half,
                // 28px c's right half, so units 1..3 again.
                const handles = [{x: 35, y: 45, radius: 50}, {x: 55, y: 45, radius: 50}];
                expectAnswer(viaQuery('setTextSelection',
                                      {startX: 17, startY: 10, endX: 33, endY: 10}), 0,
                             {...found, handles});
                expectAnswer(viaPapi(held[1], 'getSelectedText', {}), 0, {selectedText: 'bc'});
                expectAnswer(viaPapi(held[1], 'setTextSelection',
                                     {startX: 17, startY: 10, endX: 33, endY: 10}), 0,
                             {...found, handles});
                expectAnswer(viaPapi(held[1], 'setTextSelection',
                                     {startX: -1, startY: 0, endX: 0, endY: 0}), 0, undefined);
                expectAnswer(viaQuery('getSelectedText', {}), 0, {selectedText: ''});
                expectAnswer(viaQuery('setTextSelection', {startX: 0}), 4, undefined);
                expectAnswer(viaPapi(held[2], 'getTextBoundingRect', {start: 0, end: 1}), 3,
                             undefined);
                ",
            "app:///text-method-calls.js",
            "text methods",
        )
        .expect("text methods");
}

#[test]
fn a_scroll_view_answers_its_scroll_info_and_what_scroll_by_consumed() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const scroller = __CreateElement('scroll-view', 0);
                  __SetInlineStyles(scroller, 'width:100px;height:100px');
                  __AppendElement(page, scroller);
                  for (let i = 0; i < 5; i++) {
                    const item = __CreateView(0);
                    __SetInlineStyles(item, 'height:40px;flex-shrink:0');
                    __AppendElement(scroller, item);
                  }
                  globalThis.held = [page, scroller];
                };
                ",
            "app:///scroll-view.js",
        )
        .expect("main-thread script");
    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { __FlushElementTree, __InvokeUIMethod } from 'bobcat:element';
                __FlushElementTree();
                const viaPapi = (method, params) => {
                  let answer;
                  __InvokeUIMethod(held[1], method, params, result => { answer = result; });
                  return answer;
                };
                const expectAnswer = (answer, code, data) => {
                  if (answer.code !== code || JSON.stringify(answer.data) !== JSON.stringify(data)) {
                    throw new Error('expected ' + JSON.stringify({code, data}) + ', got ' +
                                    JSON.stringify(answer));
                  }
                };
                expectAnswer(viaPapi('getScrollInfo', undefined), 0,
                             {scrollX: 0, scrollY: 0, scrollRange: 100, maxScrollOffset: 100});
                expectAnswer(viaPapi('scrollBy', {offset: 70}), 0,
                             {consumedX: 0, consumedY: 70, unconsumedX: 70, unconsumedY: 0});
                // The second one reaches the end: 30 consumed, 40 left over.
                expectAnswer(viaPapi('scrollBy', {offset: 70}), 0,
                             {consumedX: 0, consumedY: 30, unconsumedX: 70, unconsumedY: 40});
                expectAnswer(viaPapi('getScrollInfo', {}), 0,
                             {scrollX: 0, scrollY: 100, scrollRange: 100, maxScrollOffset: 100});
                expectAnswer(viaPapi('scrollBy', {}), 4, undefined);
                expectAnswer(viaPapi('scrollTo', {index: 1, offset: '2.5px'}), 0, undefined);
                expectAnswer(viaPapi('scrollTo', {index: 5}), 4, undefined);
                expectAnswer(viaPapi('getScrollInfo', {}), 0,
                             {scrollX: 0, scrollY: 42.5, scrollRange: 100, maxScrollOffset: 100});
                // The painter moves it; the document's offset stays put.
                expectAnswer(viaPapi('autoScroll', {rate: 60, start: true}), 0, undefined);
                expectAnswer(viaPapi('autoScroll', {start: true}), 4, undefined);
                expectAnswer(viaPapi('autoScroll', {start: false}), 0, undefined);
                expectAnswer(viaPapi('takeContentScreenshot', {}), 3, undefined);
                ",
            "app:///scroll-view-methods.js",
            "scroll-view methods",
        )
        .expect("scroll-view methods");
    let scroller = {
        let tree = elements.tree();
        let page = tree.document_element().id();
        tree.get(page).expect("the page").child_ids()[0]
    };
    assert_eq!(
        elements.tree().scroll_offset(scroller),
        terminus::link::Vector2D::new(0.0, 42.5)
    );
}

#[test]
fn a_list_answers_its_methods_and_the_base_set_answers_scroll_to() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const list = __CreateElement('list', 0);
                  __SetInlineStyles(list, 'width:100px;height:100px');
                  __AppendElement(page, list);
                  const cells = [];
                  for (let i = 0; i < 5; i++) {
                    const cell = __CreateElement('list-item', 0);
                    __SetInlineStyles(cell, 'height:40px');
                    __AppendElement(list, cell);
                    cells.push(cell);
                  }
                  __SetAttribute(cells[2], 'item-key', 'a,b');
                  __SetID(cells[4], 'last');
                  __SetAttribute(cells[4], 'item-key', 'k4');
                  globalThis.held = [page, list];
                };
                ",
            "app:///list.js",
        )
        .expect("main-thread script");
    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { __FlushElementTree, __InvokeUIMethod } from 'bobcat:element';
                __FlushElementTree();
                const viaPapi = (method, params) => {
                  let answer;
                  __InvokeUIMethod(held[1], method, params, result => { answer = result; });
                  return answer;
                };
                const expectAnswer = (answer, code, data) => {
                  if (answer.code !== code || JSON.stringify(answer.data) !== JSON.stringify(data)) {
                    throw new Error('expected ' + JSON.stringify({code, data}) + ', got ' +
                                    JSON.stringify(answer));
                  }
                };
                // Cell 2 (80..120) with its end at the 100px port's end: 20.
                expectAnswer(viaPapi('scrollToPosition', {position: 2, alignTo: 'bottom'}), 0,
                             undefined);
                expectAnswer(viaPapi('scrollBy', {offset: 50}), 0,
                             {consumedX: 0, consumedY: 50, unconsumedX: 50, unconsumedY: 0});
                expectAnswer(viaPapi('getScrollContainerInfo', undefined), 0,
                             {scrollTop: 70, scrollLeft: 0, scrollHeight: 200, scrollWidth: 100});
                expectAnswer(viaPapi('getVisibleCells', {}), 0, [
                  {id: '', itemKey: '', index: 1, left: 0, top: -30, right: 100, bottom: 10},
                  {id: '', itemKey: 'a,b', index: 2, left: 0, top: 10, right: 100, bottom: 50},
                  {id: '', itemKey: '', index: 3, left: 0, top: 50, right: 100, bottom: 90},
                  {id: 'last', itemKey: 'k4', index: 4, left: 0, top: 90, right: 100, bottom: 130},
                ]);
                expectAnswer(viaPapi('scrollToPosition', {position: 5}), 4, undefined);
                expectAnswer(viaPapi('scrollBy', {}), 4, undefined);
                expectAnswer(viaPapi('autoScroll', {rate: '60px', start: true, autoStop: false}),
                             0, undefined);
                expectAnswer(viaPapi('autoScroll', {rate: 0, start: true}), 4, undefined);
                expectAnswer(viaPapi('getScrollInfo', {}), 3, undefined);
                // The base set's `scrollTo`, which the list does not shadow.
                expectAnswer(viaPapi('scrollTo', {top: 50}), 0, undefined);
                expectAnswer(viaPapi('getScrollContainerInfo', {}), 0,
                             {scrollTop: 50, scrollLeft: 0, scrollHeight: 200, scrollWidth: 100});
                ",
            "app:///list-methods.js",
            "list methods",
        )
        .expect("list methods");
    let list = {
        let tree = elements.tree();
        let page = tree.document_element().id();
        tree.get(page).expect("the page").child_ids()[0]
    };
    assert_eq!(
        elements.tree().scroll_offset(list),
        terminus::link::Vector2D::new(0.0, 50.0)
    );
}

#[test]
fn scroll_relevance_span_reads_the_region_past_a_cell_and_grows_by_the_reach() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const list = __CreateElement('list', 0);
                  __SetInlineStyles(list, 'width:100px;height:100px');
                  __AppendElement(page, list);
                  const cells = [];
                  for (let i = 0; i < 10; i++) {
                    const cell = __CreateElement('list-item', 0);
                    __SetInlineStyles(cell, 'height:40px');
                    __AppendElement(list, cell);
                    cells.push(cell);
                  }
                  globalThis.held = [page, list, cells];
                };
                ",
            "app:///list.js",
        )
        .expect("main-thread script");
    let span_is = |runtime: &mut MainThreadRuntime, js_runtime: &mut ScriptRuntime, expected| {
        runtime
            .evaluate_module(
                js_runtime,
                &format!(
                    r"
                    import {{ scrollRelevanceSpan }} from 'bobcat-internal:host';
                    import {{ splitRecord }} from 'bobcat:record';
                    import {{ __FlushElementTree, __GetElementUniqueID }} from 'bobcat:element';
                    __FlushElementTree();
                    const list = __GetElementUniqueID(held[1]);
                    const cell = __GetElementUniqueID(held[2][3]);
                    const span = JSON.stringify(splitRecord(scrollRelevanceSpan(list, cell))
                      .map(Number));
                    if (span !== '{expected}') throw new Error('span ' + span);
                    if (scrollRelevanceSpan(cell, cell) !== '')
                      throw new Error('a cell is no scroll container');
                    "
                ),
                "app:///span.js",
                "the span",
            )
            .expect("the span");
    };
    span_is(&mut runtime, &mut js_runtime, "[100,100,80,160]");

    let list = {
        let tree = elements.tree();
        let page = tree.document_element().id();
        tree.get(page).expect("the page").child_ids()[0]
    };
    elements
        .tree()
        .set_scroll_reach(list, terminus::link::Vector2D::new(0.0, 120.0));
    span_is(&mut runtime, &mut js_runtime, "[100,100,200,160]");
    assert_eq!(
        elements.tree().scroll_offset(list),
        terminus::link::Vector2D::zero(),
        "reading the span moved nothing"
    );
}

#[test]
fn every_element_answers_scroll_into_view_and_one_with_no_scroller_above_fails() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const scroller = __CreateElement('scroll-view', 0);
                  __SetInlineStyles(scroller, 'width:100px;height:100px');
                  __AppendElement(page, scroller);
                  const items = [];
                  for (let i = 0; i < 5; i++) {
                    const item = __CreateView(0);
                    __SetInlineStyles(item, 'height:40px;flex-shrink:0');
                    __AppendElement(scroller, item);
                    items.push(item);
                  }
                  globalThis.held = [page, scroller, items];
                };
                ",
            "app:///scroll-into-view.js",
        )
        .expect("main-thread script");
    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { __FlushElementTree, __InvokeUIMethod } from 'bobcat:element';
                __FlushElementTree();
                const viaPapi = (element, params) => {
                  let answer;
                  __InvokeUIMethod(element, 'scrollIntoView', params, result => { answer = result; });
                  return answer;
                };
                const expectAnswer = (answer, code) => {
                  if (answer.code !== code || answer.data !== undefined) {
                    throw new Error('expected ' + code + ', got ' + JSON.stringify(answer));
                  }
                };
                // The fourth child (120..160) at the end of the 100px port.
                expectAnswer(viaPapi(held[2][3], {scrollIntoViewOptions: {block: 'end'}}), 0);
                expectAnswer(viaPapi(held[2][3], {}), 4);
                expectAnswer(viaPapi(held[0], {scrollIntoViewOptions: {}}), 8);
                ",
            "app:///scroll-into-view-methods.js",
            "scrollIntoView",
        )
        .expect("scrollIntoView");
    let scroller = {
        let tree = elements.tree();
        let page = tree.document_element().id();
        tree.get(page).expect("the page").child_ids()[0]
    };
    assert_eq!(
        elements.tree().scroll_offset(scroller),
        terminus::link::Vector2D::new(0.0, 60.0)
    );
}

#[test]
#[expect(clippy::too_many_lines, reason = "one scenario over both invoke paths")]
fn every_element_answers_scroll_to_and_scroll_by_unless_its_kind_has_its_own() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const box = __CreateView(0);
                  __SetID(box, 'box');
                  __SetInlineStyles(box,
                    'width:100px;height:100px;overflow:scroll;flex-shrink:0;margin-left:10px');
                  __AppendElement(page, box);
                  const tall = __CreateView(0);
                  __SetInlineStyles(tall, 'width:100px;height:300px;flex-shrink:0');
                  __AppendElement(box, tall);
                  const scroller = __CreateElement('scroll-view', 0);
                  __SetID(scroller, 'scroller');
                  __SetInlineStyles(scroller, 'width:100px;height:100px;flex-shrink:0');
                  __AppendElement(page, scroller);
                  for (let i = 0; i < 5; i++) {
                    const item = __CreateView(0);
                    __SetInlineStyles(item, 'height:40px;flex-shrink:0');
                    __AppendElement(scroller, item);
                  }
                  globalThis.held = [page, box, scroller];
                };
                ",
            "app:///scroll-to-options.js",
        )
        .expect("main-thread script");
    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import {
                  __BobcatQueryNodes,
                  __FlushElementTree,
                  __InvokeUIMethod,
                } from 'bobcat:element';
                __FlushElementTree();
                globalThis.viaPapi = (element, method, params) => {
                  let answer;
                  __InvokeUIMethod(element, method, params, result => { answer = result; });
                  return answer;
                };
                globalThis.viaQuery = (selector, method, params) => __BobcatQueryNodes({
                  bobcat: 'runtime', method: 'nodeQuery', operation: 'invoke',
                  token: {type: 0, identifier: selector, component_id: '',
                          first_only: true, root_unique_id: undefined},
                  params: {method, params},
                });
                globalThis.expectCode = (answer, code) => {
                  if (answer.code !== code || answer.data !== undefined) {
                    throw new Error('expected ' + code + ', got ' + JSON.stringify(answer));
                  }
                };
                ",
            "app:///helpers.js",
            "helpers",
        )
        .expect("helpers");
    let (scroll_box, scroller) = {
        let tree = elements.tree();
        let page = tree.document_element().id();
        let children = tree.get(page).expect("the page").child_ids();
        (children[0], children[1])
    };
    let offset = |id| elements.tree().scroll_offset(id);
    let steps = std::cell::Cell::new(0);
    let run = |runtime: &mut MainThreadRuntime, js_runtime: &mut ScriptRuntime, source: &str| {
        steps.set(steps.get() + 1);
        let name = format!("app:///step-{}.js", steps.get());
        runtime
            .evaluate_module(js_runtime, source, &name, "step")
            .expect("step");
    };

    run(
        &mut runtime,
        &mut js_runtime,
        "expectCode(viaPapi(held[1], 'scrollTo', {top: 50}), 0);",
    );
    assert_eq!(offset(scroll_box), terminus::link::Vector2D::new(0.0, 50.0));
    run(
        &mut runtime,
        &mut js_runtime,
        "expectCode(viaQuery('#box', 'scrollBy', {top: 30}), 0);
         expectCode(viaPapi(held[1], 'scrollBy', {top: 30}), 0);",
    );
    assert_eq!(
        offset(scroll_box),
        terminus::link::Vector2D::new(0.0, 110.0)
    );
    run(
        &mut runtime,
        &mut js_runtime,
        "expectCode(viaQuery('#box', 'scrollTo', {top: 1e9}), 0);",
    );
    assert_eq!(
        offset(scroll_box),
        terminus::link::Vector2D::new(0.0, 200.0)
    );
    run(
        &mut runtime,
        &mut js_runtime,
        "expectCode(viaPapi(held[1], 'scrollTo', {top: 0, behavior: 'bogus'}), 4);
         expectCode(viaQuery('#box', 'scrollBy', {top: -10, behavior: 1}), 4);
         expectCode(viaPapi(held[1], 'scrollTo', 5), 4);
         expectCode(viaQuery('#box', 'scrollBy', 'top'), 4);
         expectCode(viaPapi(held[1], 'scrollTo', []), 0);",
    );
    assert_eq!(
        offset(scroll_box),
        terminus::link::Vector2D::new(0.0, 200.0)
    );

    run(
        &mut runtime,
        &mut js_runtime,
        "expectCode(viaPapi(held[2], 'scrollTo', {index: 1}), 0);",
    );
    assert_eq!(offset(scroller), terminus::link::Vector2D::new(0.0, 40.0));
    run(
        &mut runtime,
        &mut js_runtime,
        "expectCode(viaQuery('#scroller', 'scrollTo', {top: 50}), 0);",
    );
    assert_eq!(offset(scroller), terminus::link::Vector2D::zero());

    run(
        &mut runtime,
        &mut js_runtime,
        r"
            for (const answer of [viaPapi(held[1], 'boundingClientRect', {top: 1}),
                                  viaQuery('#box', 'boundingClientRect', undefined)]) {
              const {code, data} = answer;
              if (code !== 0 || data.id !== 'box' || data.left !== 10 || data.top !== 0 ||
                  data.width !== 100 || data.height !== 100 || data.right !== 110 ||
                  data.bottom !== 100 || typeof data.dataset !== 'object') {
                throw new Error(JSON.stringify(answer));
              }
            }
            ",
    );
}

#[test]
fn a_method_outcome_answers_its_status_code_or_a_record() {
    let number = |outcome| match method_answer(outcome) {
        HostValue::Number(code) => code,
        other => panic!("a status code, not {other:?}"),
    };
    assert_eq!(number(MethodOutcome::NotFound), 3.0);
    assert_eq!(number(MethodOutcome::Done), 0.0);
    assert_eq!(
        number(MethodOutcome::Failed(MethodError::InvalidParams)),
        4.0
    );
    assert_eq!(
        number(MethodOutcome::Failed(MethodError::InvalidState)),
        7.0
    );
    assert_eq!(number(MethodOutcome::Failed(MethodError::Operation)), 8.0);

    let mut fields = String::new();
    write_record_field(&mut fields, "a,b");
    write_record_field(&mut fields, "\u{1F600}");
    match method_answer(MethodOutcome::Data(fields)) {
        HostValue::String(record) => assert_eq!(record, "1:03:a,b2:\u{1F600}"),
        other => panic!("a record, not {other:?}"),
    }
}

#[test]
#[expect(clippy::too_many_lines, reason = "one scenario over both invoke paths")]
fn a_dialog_opens_closes_and_fires_through_both_invoke_paths() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.seen = [];
                globalThis.runWorklet = (value, params) => value.body(params[0]);
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const outer = __CreateView(0);
                  const dialog = __CreateElement('dialog', 0);
                  __SetID(dialog, 'd');
                  __AppendElement(page, outer);
                  __AppendElement(outer, dialog);
                  globalThis.held = [page, outer, dialog];
                  const note = (label) => ({
                    type: 'worklet',
                    value: {
                      body: (event) =>
                        seen.push(
                          label + ':' + event.currentTarget.uid + ':' +
                          event.type + ':' + JSON.stringify(event.detail),
                        ),
                    },
                  });
                  for (const name of ['close', 'cancel']) {
                    __AddEvent(dialog, 'bindEvent', name, note('dialog'));
                    __AddEvent(outer, 'bindEvent', name, note('outer'));
                    __AddEvent(page, 'capture-bind', name, note('page-capture'));
                  }
                };
                ",
            "app:///dialog.js",
        )
        .expect("main-thread script");
    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import {
                  __BobcatQueryNodes,
                  __FlushElementTree,
                  __GetAttributeByName,
                  __InvokeUIMethod,
                } from 'bobcat:element';
                __FlushElementTree();
                globalThis.openAttribute = element => __GetAttributeByName(element, 'open');
                globalThis.viaPapi = (element, method, params) => {
                  let answer;
                  __InvokeUIMethod(element, method, params, result => { answer = result; });
                  return answer;
                };
                globalThis.viaQuery = (selector, method, params) => __BobcatQueryNodes({
                  bobcat: 'runtime', method: 'nodeQuery', operation: 'invoke',
                  token: {type: 0, identifier: selector, component_id: '',
                          first_only: true, root_unique_id: undefined},
                  params: {method, params},
                });
                globalThis.expectCode = (answer, code) => {
                  if (answer.code !== code || answer.data !== undefined) {
                    throw new Error('expected ' + code + ', got ' + JSON.stringify(answer));
                  }
                };
                ",
            "app:///dialog-helpers.js",
            "helpers",
        )
        .expect("helpers");
    let dialog = {
        let tree = elements.tree();
        let page = tree.document_element().id();
        let outer = tree.get(page).expect("the page").child_ids()[0];
        tree.get(outer).expect("the outer view").child_ids()[0]
    };
    let steps = std::cell::Cell::new(0);
    let run = |runtime: &mut MainThreadRuntime, js_runtime: &mut ScriptRuntime, source: &str| {
        steps.set(steps.get() + 1);
        let name = format!("app:///dialog-step-{}.js", steps.get());
        runtime
            .evaluate_module(js_runtime, source, &name, "step")
            .expect("step");
    };
    let modal = || {
        let tree = elements.tree();
        (
            tree.blocks_document(dialog),
            tree.matches(dialog, ":modal").expect("a valid selector"),
            tree.matches(dialog, ":open").expect("a valid selector"),
        )
    };

    run(
        &mut runtime,
        &mut js_runtime,
        r"
            expectCode(viaPapi(held[2], 'showModal', {}), 0);
            if (openAttribute(held[2]) !== '') throw new Error('open: ' + openAttribute(held[2]));
            ",
    );
    assert_eq!(modal(), (true, true, true));
    run(
        &mut runtime,
        &mut js_runtime,
        r"
            expectCode(viaQuery('#d', 'showModal', undefined), 0);
            expectCode(viaPapi(held[2], 'show', {}), 7);
            expectCode(viaQuery('#d', 'show', {}), 7);
            ",
    );
    assert_eq!(
        modal(),
        (true, true, true),
        "a refused `show` changes nothing"
    );
    assert!(!runtime.has_component_events());

    run(
        &mut runtime,
        &mut js_runtime,
        r"
            expectCode(viaQuery('#d', 'close', {returnValue: 'kept nowhere'}), 0);
            if (openAttribute(held[2]) !== null) throw new Error('still open');
            ",
    );
    assert_eq!(modal(), (false, false, false));
    assert!(
        runtime.has_component_events(),
        "owed to an entry of its own"
    );
    expect_seen(&mut js_runtime, &mut runtime, "");
    assert!(
        runtime
            .dispatch_component_events(&mut js_runtime)
            .is_empty()
    );
    expect_seen(
        &mut js_runtime,
        &mut runtime,
        "page-capture:2:close:{}|dialog:4:close:{}",
    );

    run(
        &mut runtime,
        &mut js_runtime,
        r"
            expectCode(viaPapi(held[2], 'close', {}), 0);
            expectCode(viaPapi(held[2], 'requestClose', {}), 0);
            ",
    );
    assert!(!runtime.has_component_events());

    run(
        &mut runtime,
        &mut js_runtime,
        r"
            expectCode(viaQuery('#d', 'show', {}), 0);
            expectCode(viaQuery('#d', 'showModal', {}), 7);
            expectCode(viaPapi(held[2], 'requestClose', {}), 0);
            ",
    );
    assert_eq!(modal(), (false, false, false));
    assert!(
        runtime
            .dispatch_component_events(&mut js_runtime)
            .is_empty()
    );
    expect_seen(
        &mut js_runtime,
        &mut runtime,
        "page-capture:2:cancel:{}|dialog:4:cancel:{}|page-capture:2:close:{}|dialog:4:close:{}",
    );

    run(
        &mut runtime,
        &mut js_runtime,
        r"
            expectCode(viaPapi(held[1], 'showModal', {}), 3);
            expectCode(viaPapi(held[2], 'selectTab', {index: 0}), 3);
            ",
    );
}

#[test]
#[expect(clippy::too_many_lines, reason = "one scenario: show, rewrite, hide")]
fn an_overlay_shows_and_dismisses_through_set_attribute() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.seen = [];
                globalThis.runWorklet = (value, params) => value.body(params[0]);
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const outer = __CreateView(0);
                  const overlay = __CreateElement('x-overlay-ng', 0);
                  const panel = __CreateView(0);
                  __AppendElement(page, outer);
                  __AppendElement(outer, overlay);
                  __AppendElement(overlay, panel);
                  globalThis.held = [page, outer, overlay, panel];
                  const note = (label) => ({
                    type: 'worklet',
                    value: {
                      body: (event) =>
                        seen.push(
                          label + ':' + event.currentTarget.uid + ':' +
                          event.type + ':' + JSON.stringify(event.detail),
                        ),
                    },
                  });
                  for (const name of ['showoverlay', 'dismissoverlay']) {
                    __AddEvent(overlay, 'bindEvent', name, note('overlay'));
                    __AddEvent(outer, 'bindEvent', name, note('outer'));
                    __AddEvent(page, 'capture-bind', name, note('page-capture'));
                  }
                };
                ",
            "app:///overlay.js",
        )
        .expect("main-thread script");
    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { __FlushElementTree, __SetAttribute } from 'bobcat:element';
                __FlushElementTree();
                globalThis.setVisible = value => __SetAttribute(held[2], 'visible', value);
                ",
            "app:///overlay-helpers.js",
            "helpers",
        )
        .expect("helpers");
    let dialog = {
        let tree = elements.tree();
        let page = tree.document_element().id();
        let outer = tree.get(page).expect("the page").child_ids()[0];
        let overlay = tree.get(outer).expect("the outer view").child_ids()[0];
        overlay_dialog(&tree, overlay)
    };
    let steps = std::cell::Cell::new(0);
    let run = |runtime: &mut MainThreadRuntime, js_runtime: &mut ScriptRuntime, source: &str| {
        steps.set(steps.get() + 1);
        let name = format!("app:///overlay-step-{}.js", steps.get());
        runtime
            .evaluate_module(js_runtime, source, &name, "step")
            .expect("step");
    };
    let shown = || {
        let tree = elements.tree();
        (tree.in_top_layer(dialog), tree.blocks_document(dialog))
    };
    assert_eq!(shown(), (false, false));
    assert!(!runtime.has_component_events());

    run(&mut runtime, &mut js_runtime, "setVisible(true);");
    assert_eq!(shown(), (true, true));
    assert!(
        runtime.has_component_events(),
        "owed to an entry of its own"
    );
    expect_seen(&mut js_runtime, &mut runtime, "");
    assert!(
        runtime
            .dispatch_component_events(&mut js_runtime)
            .is_empty()
    );
    expect_seen(
        &mut js_runtime,
        &mut runtime,
        "page-capture:2:showoverlay:{}|overlay:4:showoverlay:{}",
    );

    run(&mut runtime, &mut js_runtime, "setVisible('');");
    assert_eq!(shown(), (true, true));
    assert!(!runtime.has_component_events(), "still shown: nothing owed");

    run(&mut runtime, &mut js_runtime, "setVisible(false);");
    assert_eq!(shown(), (false, false));
    assert!(
        runtime
            .dispatch_component_events(&mut js_runtime)
            .is_empty()
    );
    expect_seen(
        &mut js_runtime,
        &mut runtime,
        "page-capture:2:dismissoverlay:{}|overlay:4:dismissoverlay:{}",
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario: every shape, with and without its optional key"
)]
fn a_component_event_with_a_string_detail_reaches_script_built_per_shape() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.seen = [];
                globalThis.runWorklet = (value, params) => value.body(params[0]);
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const outer = __CreateView(0);
                  const markdown = __CreateView(0);
                  const aside = __CreateView(0);
                  __AppendElement(page, outer);
                  __AppendElement(outer, markdown);
                  __AppendElement(page, aside);
                  globalThis.held = [page, outer, markdown, aside];
                  const note = (label) => ({
                    type: 'worklet',
                    value: {
                      body: (event) =>
                        seen.push(
                          label + ':' + event.currentTarget.uid + ':' + event.type + ':' +
                          JSON.stringify(event.detail) + ':' +
                          Object.keys(event.detail).join(','),
                        ),
                    },
                  });
                  for (const name of ['parseEnd', 'link', 'imageTap']) {
                    __AddEvent(markdown, 'bindEvent', name, note('markdown'));
                    __AddEvent(outer, 'bindEvent', name, note('outer'));
                    __AddEvent(aside, 'global-bindEvent', name, note('aside-global'));
                  }
                };
                ",
            "app:///string-details.js",
        )
        .expect("main-thread script");
    let markdown = {
        let tree = elements.tree();
        let page = tree.document_element().id();
        let outer = tree.get(page).expect("the page").child_ids()[0];
        tree.get(outer).expect("the outer view").child_ids()[0]
    };
    let text = |value: &str| Some(value.to_owned());
    let image = "https://lynxjs.org/a.png".to_owned();
    for (name, detail) in [
        ("parseEnd", ComponentDetail::Id { id: text("doc-1") }),
        ("parseEnd", ComponentDetail::Id { id: None }),
        (
            "link",
            ComponentDetail::UrlContent {
                url: "https://lynxjs.org/".to_owned(),
                content: "Lynx \u{201c}docs\u{201d}".to_owned(),
                content_id: text("doc-1"),
            },
        ),
        (
            "link",
            ComponentDetail::UrlContent {
                url: String::new(),
                content: String::new(),
                content_id: None,
            },
        ),
        (
            "imageTap",
            ComponentDetail::Url {
                url: image.clone(),
                content_id: text(""),
            },
        ),
        (
            "imageTap",
            ComponentDetail::Url {
                url: image,
                content_id: None,
            },
        ),
    ] {
        runtime
            .slot
            .borrow()
            .component_events
            .queue_detailed(markdown, name, detail);
    }
    assert!(runtime.has_component_events());
    assert!(
        runtime
            .dispatch_component_events(&mut js_runtime)
            .is_empty()
    );
    assert!(!runtime.has_component_events());
    expect_seen(
        &mut js_runtime,
        &mut runtime,
        &[
            r#"markdown:4:parseend:{"id":"doc-1"}:id"#,
            "markdown:4:parseend:{}:",
            "markdown:4:link:{\"url\":\"https://lynxjs.org/\",\"content\":\"Lynx \u{201c}docs\u{201d}\",\"contentId\":\"doc-1\"}:url,content,contentId",
            r#"markdown:4:link:{"url":"","content":""}:url,content"#,
            r#"markdown:4:imagetap:{"url":"https://lynxjs.org/a.png","contentId":""}:url,contentId"#,
            r#"markdown:4:imagetap:{"url":"https://lynxjs.org/a.png"}:url"#,
        ]
        .join("|"),
    );

    {
        let slot = runtime.slot.borrow();
        slot.component_events.queue_detailed(
            markdown,
            "link",
            ComponentDetail::UrlContent {
                url: "https://lynxjs.org/".to_owned(),
                content: "Lynx".to_owned(),
                content_id: None,
            },
        );
        slot.component_events.queue(markdown, "link");
    }
    assert!(
        runtime
            .dispatch_component_events(&mut js_runtime)
            .is_empty()
    );
    expect_seen(
        &mut js_runtime,
        &mut runtime,
        &[
            r#"markdown:4:link:{"url":"https://lynxjs.org/","content":"Lynx"}:url,content"#,
            "markdown:4:link:{}:",
        ]
        .join("|"),
    );
}

type TapLog = Rc<RefCell<Vec<String>>>;

struct TapProbe {
    log: TapLog,
}

impl terminus::link::CustomElement<()> for TapProbe {
    fn observed_events(&self) -> &'static [&'static str] {
        &["tap"]
    }

    fn constructed(&self, document: &mut LynxDocument, element: terminus::link::NodeId) {
        let shadow = document.attach_shadow(element, terminus::link::ShadowRootMode::Open);
        let frame = document.create_element("view", ());
        document.append_child(shadow, frame);
        let text = document.create_element("text", ());
        document.append_child(frame, text);
    }

    fn handle_event(
        &self,
        document: &mut LynxDocument,
        element: terminus::link::NodeId,
        event: &mut terminus::link::event::ElementEvent<'_>,
    ) {
        assert_eq!(event.type_name(), "tap", "the only type it observes");
        let Some(position) = event.detail().position() else {
            panic!("a tap carries a position: {:?}", event.detail());
        };
        let (x, y) = (position.x, position.y);
        let phase = match event.phase() {
            terminus::link::event::EventPhase::Capturing => "capture",
            terminus::link::event::EventPhase::AtTarget => "at-target",
            terminus::link::event::EventPhase::Bubbling => "bubble",
        };
        let tag = document
            .get(event.target())
            .and_then(terminus::link::Node::tag_name)
            .unwrap_or("?")
            .to_owned();
        if event.phase() == terminus::link::event::EventPhase::Bubbling
            && document.shadow_root_of(event.target()) == document.shadow_root(element)
        {
            document.set_attribute(element, "heard", &tag);
        }
        self.log.borrow_mut().push(format!("{phase}:{tag}:{x},{y}"));
    }
}

#[test]
fn a_tap_at_shadow_content_is_heard_by_its_component_before_script() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.seen = [];
                globalThis.renderPage = function () {
                  globalThis.held = [__CreatePage('card', 0)];
                };
                ",
            "app:///tap-probe.js",
        )
        .expect("main-thread script");
    let log = TapLog::default();
    runtime.with_document(|document| {
        document.define(
            "x-tap-probe",
            Box::new(TapProbe {
                log: Rc::clone(&log),
            }),
        );
    });
    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import {
                  __AddEventListener, __AppendElement, __CreateElement, __CreateView,
                  __GetAttributeByName,
                } from 'bobcat:element';
                const [page] = held;
                const probe = __CreateElement('x-tap-probe', 0);
                const light = __CreateView(0);
                __AppendElement(page, probe);
                __AppendElement(probe, light);
                held.push(probe, light);
                __AddEventListener(probe, 'tap', (event) => {
                  seen.push(
                    'script:' + event.currentTarget.uid + ':' + event.target.uid + ':' +
                    __GetAttributeByName(probe, 'heard') + ':' + event.detail.x,
                  );
                }, {});
                ",
            "app:///tap-probe-tree.js",
            "tree",
        )
        .expect("the probe tree");
    let (probe, light, text) = {
        let tree = elements.tree();
        let page = tree.document_element().id();
        let probe = tree.get(page).expect("the page").child_ids()[0];
        let light = tree.get(probe).expect("the probe").child_ids()[0];
        let shadow = tree.shadow_root(probe).expect("the probe's shadow root");
        let frame = tree.get(shadow).expect("the shadow root").child_ids()[0];
        let text = tree.get(frame).expect("the shadow view").child_ids()[0];
        (probe, light, text)
    };

    runtime
        .dispatch_for_test(&mut js_runtime, text, &tap(), event_point())
        .expect("the tap at shadow content");
    assert_eq!(
        std::mem::take(&mut *log.borrow_mut()),
        [
            "capture:text:12,30",
            "bubble:text:12,30",
            "at-target:x-tap-probe:12,30"
        ],
        "the non-composed tap's shadow-root step, in both passes, with the inner \
         node; then the one dispatch's composed tap at the host as itself"
    );
    expect_seen(
        &mut js_runtime,
        &mut runtime,
        &format!("script:{0}:{0}:text:12", probe.to_bits()),
    );

    runtime
        .dispatch_for_test(&mut js_runtime, light, &tap(), event_point())
        .expect("the tap at light content");
    assert_eq!(
        std::mem::take(&mut *log.borrow_mut()),
        ["capture:view:12,30", "bubble:view:12,30"],
        "a light child's tap fires no non-composed tap; the composed one reaches \
         the host as an ancestor, its target outside the host's shadow tree"
    );
    expect_seen(
        &mut js_runtime,
        &mut runtime,
        &format!("script:{}:{}:text:12", probe.to_bits(), light.to_bits()),
    );
}

#[test]
fn a_tap_on_markdown_link_text_reaches_script_as_link() {
    let (mut js_runtime, mut runtime, elements) = text_runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.seen = [];
                globalThis.runWorklet = (value, params) => value.body(params[0]);
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const markdown = __CreateElement('x-markdown', 0);
                  __SetInlineStyles(markdown, 'font-family:Ahem;font-size:10px;width:300px');
                  __SetAttribute(markdown, 'content-id', 'doc-1');
                  __SetAttribute(markdown, 'content', 'see [docs](https://lynxjs.org/) now');
                  __AppendElement(page, markdown);
                  __AddEvent(markdown, 'bindEvent', 'link', {
                    type: 'worklet',
                    value: {
                      body: (event) => seen.push(
                        event.type + ':' + event.currentTarget.uid + ':' +
                        JSON.stringify(event.detail),
                      ),
                    },
                  });
                  globalThis.held = [page, markdown];
                };
                ",
            "app:///markdown-link.js",
        )
        .expect("main-thread script");
    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { __FlushElementTree } from 'bobcat:element';
                __FlushElementTree();
                ",
            "app:///markdown-link-flush.js",
            "flush",
        )
        .expect("the flush");
    assert!(
        runtime
            .dispatch_component_events(&mut js_runtime)
            .is_empty()
    );
    let (markdown, paragraph) = {
        let tree = elements.tree();
        let page = tree.document_element().id();
        let markdown = tree.get(page).expect("the page").child_ids()[0];
        let shadow = tree
            .shadow_root(markdown)
            .expect("the markdown's shadow root");
        let root = tree.get(shadow).expect("the shadow root").child_ids()[0];
        let paragraph = tree.get(root).expect("the markdown root").child_ids()[0];
        assert_eq!(
            tree.get(paragraph).and_then(terminus::link::Node::tag_name),
            Some("p")
        );
        (markdown, paragraph)
    };

    runtime
        .dispatch_for_test(&mut js_runtime, paragraph, &tap(), Point2D::new(45.0, 5.0))
        .expect("the tap on the link text");
    expect_seen(&mut js_runtime, &mut runtime, "");
    assert!(
        runtime.has_component_events(),
        "owed to an entry of its own"
    );
    assert!(
        runtime
            .dispatch_component_events(&mut js_runtime)
            .is_empty()
    );
    expect_seen(
        &mut js_runtime,
        &mut runtime,
        &format!(
            r#"link:{}:{{"url":"https://lynxjs.org/","content":"docs","contentId":"doc-1"}}"#,
            markdown.to_bits()
        ),
    );

    runtime
        .dispatch_for_test(&mut js_runtime, paragraph, &tap(), Point2D::new(5.0, 5.0))
        .expect("the tap on plain text");
    assert!(!runtime.has_component_events());
}

#[test]
fn a_tap_a_component_observes_is_routed_with_no_script_listener() {
    let (mut js_runtime, mut runtime, elements, mut names) =
        runtime_over_watching_names(ingredients());
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  globalThis.held = [__CreatePage('card', 0)];
                  globalThis.listener = () => {};
                };
                ",
            "app:///observed-tap.js",
        )
        .expect("main-thread script");
    assert!(
        !names.contains("tap"),
        "the markdown definition alone, with no element of it, routes nothing"
    );

    let log = TapLog::default();
    elements.tree().define(
        "x-tap-probe",
        Box::new(TapProbe {
            log: Rc::clone(&log),
        }),
    );
    assert!(elements.tree().observes_event("tap"));
    runtime.commit_if_dirty();
    assert!(!names.contains("tap"), "a definition publishes nothing");

    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { __AppendElement, __CreateElement } from 'bobcat:element';
                const [page] = held;
                const probe = __CreateElement('x-tap-probe', 0);
                __AppendElement(page, probe);
                held.push(probe);
                ",
            "app:///observed-tap-tree.js",
            "tree",
        )
        .expect("the probe tree");
    assert!(
        !names.contains("tap"),
        "an element's names cross where the entry's commit does"
    );
    runtime.commit_if_dirty();
    assert!(names.contains("tap"), "the probe element publishes `tap`");
    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { __AddEventListener, __RemoveEventListener } from 'bobcat:element';
                const [, probe] = held;
                __AddEventListener(probe, 'tap', globalThis.listener, {});
                __RemoveEventListener(probe, 'tap', globalThis.listener, {});
                ",
            "app:///observed-tap-listener.js",
            "listening",
        )
        .expect("the listener");
    assert!(
        names.contains("tap"),
        "the realm's last removal does not unpublish an element's name"
    );

    let text = {
        let tree = elements.tree();
        let page = tree.document_element().id();
        let probe = tree.get(page).expect("the page").child_ids()[0];
        let shadow = tree.shadow_root(probe).expect("the probe's shadow root");
        let frame = tree.get(shadow).expect("the shadow root").child_ids()[0];
        tree.get(frame).expect("the shadow view").child_ids()[0]
    };
    runtime
        .dispatch_for_test(&mut js_runtime, text, &tap(), event_point())
        .expect("a tap no script listens for is no error");
    assert_eq!(
        *log.borrow(),
        [
            "capture:text:12,30",
            "bubble:text:12,30",
            "at-target:x-tap-probe:12,30"
        ]
    );
}

#[test]
fn a_markdown_element_routes_tap_while_it_exists() {
    let (mut js_runtime, mut runtime, elements, mut names) =
        runtime_over_watching_names(ingredients());
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  globalThis.held = [__CreatePage('card', 0)];
                  globalThis.listener = () => {};
                };
                ",
            "app:///markdown-tap.js",
        )
        .expect("main-thread script");
    assert!(!names.contains("tap"), "no markdown, no `tap`");
    let mut step = |runtime: &mut MainThreadRuntime, source: &str| {
        let source = format!(
            "import {{
               __AddEventListener, __AppendElement, __CreateElement, __RemoveElement,
               __RemoveEventListener,
             }} from 'bobcat:element';
             // A function's scope, not the module's, which outlives the
             // evaluation and would keep every element it names.
             (() => {{
               const [page] = globalThis.held;
               {source}
             }})();"
        );
        runtime
            .evaluate_module(&mut js_runtime, &source, "app:///step.mjs", "a step")
            .expect("the step runs");
        runtime
            .collect_garbage(&mut js_runtime)
            .expect("collection");
        runtime.commit_if_dirty();
    };

    step(
        &mut runtime,
        "const first = __CreateElement('x-markdown', 0);
         const second = __CreateElement('x-markdown', 0);
         __AppendElement(page, first);
         __AppendElement(page, second);
         globalThis.held.push(first, second);",
    );
    let (first, second) = {
        let tree = elements.tree();
        let page = tree.document_element().id();
        let children = tree.get(page).expect("the page").child_ids();
        (children[0], children[1])
    };
    let freed = |node: terminus::link::NodeId| elements.tree().get(node).is_none();
    assert!(names.contains("tap"), "a markdown element publishes `tap`");

    step(
        &mut runtime,
        "__AddEventListener(page, 'tap', globalThis.listener, {});
         __RemoveEventListener(page, 'tap', globalThis.listener, {});",
    );
    assert!(
        names.contains("tap"),
        "the realm's last removal does not close what a markdown observes"
    );

    step(
        &mut runtime,
        "__RemoveElement(page, globalThis.held[1]);
         globalThis.held.splice(1, 1);",
    );
    assert!(freed(first), "the first markdown is collected");
    assert!(!freed(second));
    assert!(
        names.contains("tap"),
        "the second markdown still observes it"
    );

    step(
        &mut runtime,
        "__AddEventListener(page, 'tap', globalThis.listener, {});
         __RemoveElement(page, globalThis.held.pop());",
    );
    assert!(freed(second), "the second markdown is collected");
    assert!(names.contains("tap"), "script still listens");
    step(
        &mut runtime,
        "__RemoveEventListener(page, 'tap', globalThis.listener, {});",
    );
    assert!(!names.contains("tap"), "neither side wants it");

    step(
        &mut runtime,
        "globalThis.held.push(__CreateElement('x-markdown', 0));",
    );
    assert!(names.contains("tap"), "a new markdown publishes it again");
    step(&mut runtime, "globalThis.held.pop();");
    assert!(
        !names.contains("tap"),
        "freeing the last markdown closes it"
    );
}

#[test]
fn an_event_at_shadow_content_reaches_script_retargeted_to_its_host() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.seen = [];
                globalThis.runWorklet = (value, params) => value.body(params[0]);
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const outer = __CreateView(0);
                  const swiper = __CreateElement('x-swiper', 0);
                  __AppendElement(page, outer);
                  __AppendElement(outer, swiper);
                  __AppendElement(swiper, __CreateElement('x-swiper-item', 0));
                  globalThis.held = [page, outer, swiper];
                  const note = (label) => ({
                    type: 'worklet',
                    value: {
                      body: (event) =>
                        seen.push(
                          label + ':' + event.currentTarget.uid + ':' +
                          event.target.uid + ':' + event.type,
                        ),
                    },
                  });
                  for (const name of ['tap', 'close']) {
                    __AddEvent(swiper, 'bindEvent', name, note('swiper'));
                    __AddEvent(outer, 'bindEvent', name, note('outer'));
                    __AddEvent(page, 'capture-bind', name, note('page-capture'));
                  }
                };
                ",
            "app:///shadow-target.js",
        )
        .expect("main-thread script");
    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { __FlushElementTree } from 'bobcat:element';
                __FlushElementTree();
                ",
            "app:///shadow-target-flush.js",
            "flush",
        )
        .expect("flush");
    let (swiper, content) = {
        let tree = elements.tree();
        let page = tree.document_element().id();
        let outer = tree.get(page).expect("the page").child_ids()[0];
        let swiper = tree.get(outer).expect("the outer view").child_ids()[0];
        let root = tree.shadow_root(swiper).expect("the swiper's shadow root");
        let content = tree.get(root).expect("the shadow root").child_ids()[0];
        (swiper, content)
    };
    let uid = packed_node_id(swiper);

    runtime
        .dispatch_for_test(&mut js_runtime, content, "tap", event_point())
        .expect("a hit on shadow content is delivered");
    expect_seen(
        &mut js_runtime,
        &mut runtime,
        &format!("page-capture:2:{uid}:tap|swiper:{uid}:{uid}:tap|outer:3:{uid}:tap"),
    );

    runtime
        .slot
        .borrow()
        .component_events
        .queue(content, "close");
    assert!(
        runtime
            .dispatch_component_events(&mut js_runtime)
            .is_empty()
    );
    expect_seen(&mut js_runtime, &mut runtime, "");
}

#[test]
fn a_tap_on_an_overlay_outside_its_content_reaches_script_at_the_overlay() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.seen = [];
                globalThis.runWorklet = (value, params) => value.body(params[0]);
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const outer = __CreateView(0);
                  const overlay = __CreateElement('x-overlay-ng', 0);
                  __AppendElement(page, outer);
                  __AppendElement(outer, overlay);
                  __AppendElement(overlay, __CreateView(0));
                  __SetAttribute(overlay, 'visible', true);
                  globalThis.held = [page, outer, overlay];
                  const note = (label) => ({
                    type: 'worklet',
                    value: {
                      body: (event) =>
                        seen.push(
                          label + ':' + event.currentTarget.uid + ':' +
                          event.target.uid + ':' + event.type,
                        ),
                    },
                  });
                  __AddEvent(overlay, 'bindEvent', 'tap', note('overlay'));
                  __AddEvent(outer, 'bindEvent', 'tap', note('outer'));
                  __AddEvent(page, 'capture-bind', 'tap', note('page-capture'));
                };
                ",
            "app:///overlay-tap.js",
        )
        .expect("main-thread script");
    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { __FlushElementTree } from 'bobcat:element';
                __FlushElementTree();
                ",
            "app:///overlay-tap-flush.js",
            "flush",
        )
        .expect("flush");
    let (overlay, dialog) = {
        let tree = elements.tree();
        let page = tree.document_element().id();
        let outer = tree.get(page).expect("the page").child_ids()[0];
        let overlay = tree.get(outer).expect("the outer view").child_ids()[0];
        let dialog = overlay_dialog(&tree, overlay);
        assert!(tree.blocks_document(dialog), "shown, modal");
        (overlay, dialog)
    };
    let uid = packed_node_id(overlay);
    runtime
        .dispatch_for_test(&mut js_runtime, dialog, "tap", event_point())
        .expect("a hit on the shadow dialog is delivered");
    expect_seen(
        &mut js_runtime,
        &mut runtime,
        &format!("page-capture:2:{uid}:tap|overlay:{uid}:{uid}:tap|outer:3:{uid}:tap"),
    );
}

#[test]
fn a_measurement_reports_the_last_pass_until_something_else_flushes() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const view = __CreateView(0);
                  __SetInlineStyles(view, 'width:100px;height:50px;margin-left:20px');
                  __AppendElement(page, view);
                  globalThis.held = [page, view];
                };
                globalThis.left = element => {
                  let answer;
                  __InvokeUIMethod(element, 'boundingClientRect', {}, result => {
                    answer = result;
                  });
                  if (answer.code !== 0) throw new Error(JSON.stringify(answer));
                  if (answer.data.width !== 100) throw new Error(JSON.stringify(answer));
                  return answer.data.left;
                };
                ",
            "app:///no-flush.js",
        )
        .expect("main-thread script");

    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { __FlushElementTree, __SetInlineStyles } from 'bobcat:element';
                const [, view] = held;
                __SetInlineStyles(view, {width: '100px', height: '50px', marginLeft: '40px'});
                if (left(view) !== 20) throw new Error('measuring flushed: ' + left(view));
                __FlushElementTree();
                if (left(view) !== 40) throw new Error('the flush was not seen: ' + left(view));
                __SetInlineStyles(view, {width: '100px', height: '50px', marginLeft: '60px'});
                if (left(view) !== 40) throw new Error('measuring flushed: ' + left(view));
                ",
            "app:///mutate.js",
            "mutating",
        )
        .expect("mutating");

    runtime.commit_if_dirty();

    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                const [, view] = held;
                if (left(view) !== 60) throw new Error('the epilogue did not commit: ' + left(view));
                ",
            "app:///next-entry.js",
            "next entry",
        )
        .expect("next entry");
}

#[test]
fn measuring_or_reading_the_style_of_a_freed_element_fails_the_entry() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                import { dropElement } from 'bobcat-internal:host';
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const gone = __CreateView(0);
                  __AppendElement(page, gone);
                  __RemoveElement(page, gone);
                  // Called directly, where a finalizer would.
                  dropElement(__GetElementUniqueID(gone));
                  globalThis.gone = gone;
                };
                ",
            "app:///freed.js",
        )
        .expect("main-thread script");

    for (source, name) in [
        (
            "import { __InvokeUIMethod } from 'bobcat:element';
                 __InvokeUIMethod(globalThis.gone, 'boundingClientRect', {}, () => {});",
            "app:///measure-freed.js",
        ),
        (
            "import { __GetComputedStyleByKey } from 'bobcat:element';
                 __GetComputedStyleByKey(globalThis.gone, 'width');",
            "app:///style-freed.js",
        ),
    ] {
        let error = runtime
            .evaluate_module(&mut js_runtime, source, name, "reading a freed element")
            .expect_err("a freed element cannot be read");
        assert!(error.source.message.contains("stale element id"), "{error}");
    }
}

#[test]
fn computed_style_by_key_answers_css_names_off_the_last_flush() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const view = __CreateView(0);
                  __SetInlineStyles(view, 'width:100px;height:50px;margin-left:20px');
                  __AppendElement(page, view);
                  globalThis.held = [page, view, __CreateView(0)];
                };
                ",
            "app:///computed.js",
        )
        .expect("main-thread script");

    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { __FlushElementTree, __GetComputedStyleByKey } from 'bobcat:element';
                const [, view, detached] = held;
                __FlushElementTree();
                const answers = {
                  'margin-top': __GetComputedStyleByKey(view, 'margin-top'),
                  'margin-left': __GetComputedStyleByKey(view, 'margin-left'),
                  // An IDL name is not a CSS name, a shorthand is not a
                  // longhand, and neither is a property at all.
                  'marginTop': __GetComputedStyleByKey(view, 'marginTop'),
                  'margin': __GetComputedStyleByKey(view, 'margin'),
                  'not-a-property': __GetComputedStyleByKey(view, 'not-a-property'),
                  // Live, but no pass has ever reached it.
                  'detached': __GetComputedStyleByKey(detached, 'width'),
                };
                const expected = {
                  'margin-top': '0px', 'margin-left': '20px', 'marginTop': '',
                  'margin': '', 'not-a-property': '', 'detached': '',
                };
                for (const key of Object.keys(expected)) {
                  if (answers[key] !== expected[key]) throw new Error(key + ': ' + JSON.stringify(answers));
                }
                ",
            "app:///read-style.js",
            "reading styles",
        )
        .expect("reading styles");
}

#[test]
fn the_computed_style_map_snapshots_every_property_of_a_flushed_element() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const view = __CreateView(0);
                  __SetInlineStyles(view, 'width:100px;height:50px;margin-left:20px');
                  __AppendElement(page, view);
                  globalThis.held = [page, view];
                };
                ",
            "app:///style-map.js",
        )
        .expect("main-thread script");

    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { __BobcatComputedStyleMap, __FlushElementTree } from 'bobcat:element';
                const [, view] = held;
                __FlushElementTree();
                const map = __BobcatComputedStyleMap(view);
                // Computed, not resolved: the declared width verbatim.
                if (String(map.get('width')) !== '100px') {
                  throw new Error('width: ' + map.get('width'));
                }
                if (map.has('--nope') !== false || map.get('--nope') !== undefined) {
                  throw new Error('an absent custom property is present');
                }
                if (!(map.size > 50)) throw new Error('size: ' + map.size);
                let thrown;
                try { map.get('bogus'); } catch (error) { thrown = error; }
                if (!(thrown instanceof TypeError)) throw new Error('bogus: ' + thrown);
                ",
            "app:///read-map.js",
            "reading the style map",
        )
        .expect("reading the style map");
}

#[test]
fn a_replaced_add_event_handler_moves_its_node_between_passes() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.seen = [];
                globalThis.runWorklet = (value, params) => value.body(params[0]);
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const inner = __CreateView(0);
                  __AppendElement(page, inner);
                  globalThis.held = [page, inner];
                  const note = (label) => ({
                    type: 'worklet',
                    value: { body: () => seen.push(label) },
                  });
                  // One name, one entry: the second call replaces the first
                  // outright, which also moves the node's index entry from the
                  // bubble pass to the capture one.
                  __AddEvent(inner, 'bindEvent', 'tap', note('bubble'));
                  __AddEvent(inner, 'capture-bind', 'tap', note('capture'));
                };
                ",
            "app:///handlers.js",
        )
        .expect("main-thread script");

    assert!(
        runtime
            .dispatch_for_test(&mut js_runtime, node_id(3), &tap(), event_point())
            .expect("dispatch")
    );

    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { __AddEvent, __GetEvent } from 'bobcat:element';
                if (seen.join('|') !== 'capture') {
                  throw new Error('unexpected deliveries: ' + seen.join('|'));
                }
                if (__GetEvent(held[1], 'tap', 'bindEvent') !== undefined) {
                  throw new Error('the replaced form must not still answer');
                }
                // Removing it leaves the node with nothing filed, so a
                // further dispatch reaches nobody at all.
                __AddEvent(held[1], 'capture-bind', 'tap', undefined);
                ",
            "app:///verify.js",
            "verifying",
        )
        .expect("verification");

    runtime
        .dispatch_for_test(&mut js_runtime, node_id(3), &tap(), event_point())
        .expect("dispatch");

    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                if (seen.join('|') !== 'capture') {
                  throw new Error('a cleared handler was still delivered to');
                }
                ",
            "app:///verify-cleared.js",
            "verifying",
        )
        .expect("verification");
}

#[test]
fn one_call_is_one_dispatch_with_one_event_object_that_is_reset_at_its_end() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.seen = [];
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const outer = __CreateView(0);
                  const inner = __CreateView(0);
                  __AppendElement(page, outer);
                  __AppendElement(outer, inner);
                  globalThis.held = [page, outer, inner];
                  const record = (where) => (event) => {
                    seen.push({ where, event, phase: event.eventPhase });
                  };
                  __AddEventListener(page, 'tap', record('page'), { capture: true });
                  __AddEventListener(inner, 'tap', record('inner'), {});
                };
                ",
            "app:///listeners.js",
        )
        .expect("main-thread script");

    for _ in 0..2 {
        assert!(
            runtime
                .dispatch_for_test(&mut js_runtime, node_id(4), &tap(), event_point())
                .expect("dispatch")
        );
    }

    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                // Two deliveries per walk: `outer` registered nothing, so it
                // is on the path but never reached.
                const order = seen.map((step) => step.where).join('|');
                if (order !== 'page|inner|page|inner') {
                  throw new Error('deliveries: ' + order);
                }
                // One id, one event object — which is what lets a property one
                // listener writes reach the next.
                if (seen[0].event !== seen[1].event || seen[2].event !== seen[3].event) {
                  throw new Error('a walk minted more than one event');
                }
                if (seen[0].event === seen[2].event) {
                  throw new Error('two walks shared one event');
                }
                // Read while the dispatch was live: capturing at the ancestor,
                // at-target on the target itself.
                const phases = seen.map((step) => step.phase).join('|');
                if (phases !== '1|2|1|2') {
                  throw new Error('phases: ' + phases);
                }
                // Each walk ended in the realm, rather than leaving the kept
                // event still naming whichever node it stopped on.
                for (const { event } of seen) {
                  if (event.eventPhase !== 0 || event.currentTarget !== null) {
                    throw new Error('a dispatch outlived its walk');
                  }
                }
                ",
            "app:///verify.js",
            "verifying",
        )
        .expect("verification");
}

#[test]
fn a_listener_may_mutate_the_tree_it_was_dispatched_on() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const view = __CreateView(0);
                  __AppendElement(page, view);
                  globalThis.held = [page, view];
                  __AddEventListener(view, 'tap', () => {
                    // The document is back in its slot while this runs, which
                    // is the whole reason the path is computed up front.
                    __SetAttribute(view, 'tapped', 'yes');
                  }, {});
                };
                ",
            "app:///mutate.js",
        )
        .expect("main-thread script");

    runtime
        .dispatch_for_test(&mut js_runtime, node_id(3), &tap(), event_point())
        .expect("dispatch");

    assert_eq!(
        elements
            .tree()
            .get(node_id(3))
            .expect("the view is live")
            .attribute("tapped")
            .as_deref(),
        Some("yes")
    );
}

#[test]
fn an_unrelated_element_being_collected_does_not_truncate_the_walk() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.seen = [];
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const view = __CreateView(0);
                  __AppendElement(page, view);
                  // Detached and let go of: this is the element a sweep
                  // collects. Attached, the page's handle would keep it.
                  const doomed = __CreateView(0);
                  __AppendElement(page, doomed);
                  __RemoveElement(page, doomed);
                  globalThis.doomed = __GetElementUniqueID(doomed);
                  globalThis.held = [page, view];
                  __AddEventListener(page, 'tap', () => seen.push('page'), { capture: true });
                  __AddEventListener(view, 'tap', () => seen.push('view'), {});
                };
                ",
            "app:///collect.js",
        )
        .expect("main-thread script");

    runtime.collect_garbage(&mut js_runtime).expect("sweep");

    runtime
        .dispatch_for_test(&mut js_runtime, node_id(3), &tap(), event_point())
        .expect("dispatch");

    runtime
        .evaluate_module(
            &mut js_runtime,
            "if (seen.join('|') !== 'page|view') throw new Error('truncated: ' + seen.join('|'));",
            "app:///verify.js",
            "verifying",
        )
        .expect("verification");
}

#[test]
fn stopping_propagation_ends_the_walk() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.seen = [];
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const view = __CreateView(0);
                  __AppendElement(page, view);
                  globalThis.held = [page, view];
                  __AddEventListener(page, 'tap', (event) => {
                    seen.push('page');
                    __StopPropagation(event);
                  }, { capture: true });
                  __AddEventListener(view, 'tap', () => seen.push('view'), {});
                };
                ",
            "app:///stop.js",
        )
        .expect("main-thread script");

    runtime
        .dispatch_for_test(&mut js_runtime, node_id(3), &tap(), event_point())
        .expect("dispatch");

    runtime
        .evaluate_module(
            &mut js_runtime,
            "if (seen.join('|') !== 'page') throw new Error('got ' + seen.join('|'));",
            "app:///verify.js",
            "verifying",
        )
        .expect("verification");
}

#[test]
fn a_dispatch_with_nothing_registered_calls_no_realm() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  __AppendElement(page, __CreateView(0));
                };
                ",
            "app:///quiet.js",
        )
        .expect("main-thread script");

    assert!(
        !runtime
            .dispatch_for_test(&mut js_runtime, node_id(3), &tap(), event_point())
            .expect("dispatch"),
        "no realm was called"
    );
}

const IMAGE_SOURCE: &str = "app:///a.png";
const IMAGE_PLACEHOLDER: &str = "app:///holding.png";
const IMAGE_PIXELS: (u32, u32) = (40, 20);

fn image_loaded(source: &str) -> terminus::link::ImageEvent {
    terminus::link::ImageEvent::Loaded {
        source: Arc::from(source),
        width: IMAGE_PIXELS.0,
        height: IMAGE_PIXELS.1,
        animated: false,
    }
}

fn image_failed(source: &str) -> terminus::link::ImageEvent {
    terminus::link::ImageEvent::Failed {
        source: Arc::from(source),
    }
}

fn image_page(script_url: &str) -> (ScriptRuntime, MainThreadRuntime, DocumentProbe) {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.seen = [];
                globalThis.runWorklet = (value, params) => value.body(params[0]);
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const outer = __CreateView(0);
                  const image = __CreateImage(0);
                  const aside = __CreateView(0);
                  __AppendElement(page, outer);
                  __AppendElement(outer, image);
                  __AppendElement(page, aside);
                  globalThis.held = [page, outer, image, aside];
                  const note = (label) => ({
                    type: 'worklet',
                    value: {
                      body: (event) =>
                        seen.push(
                          label + ':' + event.currentTarget.uid + ':' +
                          event.type + ':' + JSON.stringify(event.detail),
                        ),
                    },
                  });
                  for (const name of ['load', 'error']) {
                    __AddEvent(image, 'bindEvent', name, note('image'));
                    __AddEvent(outer, 'bindEvent', name, note('outer'));
                    __AddEvent(page, 'capture-bind', name, note('page-capture'));
                    __AddEvent(aside, 'global-bindEvent', name, note('aside-global'));
                  }
                };
                ",
            script_url,
        )
        .expect("main-thread script");
    (js_runtime, runtime, elements)
}

fn overlay_dialog(tree: &LynxDocument, overlay: terminus::link::NodeId) -> terminus::link::NodeId {
    let root = tree
        .shadow_root(overlay)
        .expect("the overlay's shadow root");
    tree.get(root).expect("the shadow root").child_ids()[0]
}

fn expect_seen(js_runtime: &mut ScriptRuntime, runtime: &mut MainThreadRuntime, expected: &str) {
    runtime
        .evaluate_module(
            js_runtime,
            &format!(
                r"
                const actual = seen.join('|');
                seen.length = 0;
                if (actual !== {expected:?}) {{
                  throw new Error('unexpected deliveries: ' + actual);
                }}
                "
            ),
            "app:///verify-images.mjs",
            "verifying the deliveries",
        )
        .expect("the deliveries are what the dispatch owed");
}

#[test]
fn an_image_load_carries_its_intrinsic_size_and_does_not_bubble() {
    let (mut js_runtime, mut runtime, _elements) = image_page("app:///image-load.js");
    js_set_src(&mut js_runtime, &mut runtime, IMAGE_SOURCE);
    expect_seen(&mut js_runtime, &mut runtime, "");

    runtime.apply_image_events(&[image_loaded(IMAGE_SOURCE)]);
    assert!(
        runtime
            .dispatch_component_events(&mut js_runtime)
            .is_empty()
    );

    expect_seen(
        &mut js_runtime,
        &mut runtime,
        r#"page-capture:2:load:{"width":40,"height":20}|image:4:load:{"width":40,"height":20}"#,
    );
}

#[test]
fn an_svg_load_no_listener_hears_lays_nothing_out_while_its_commit_is_held() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const svg = __CreateElement('svg', 0);
                  __SetAttribute(svg, 'src', 'app:///a.svg');
                  __AppendElement(page, svg);
                  globalThis.held = [page, svg];
                };
                ",
            "app:///unheard-svg.js",
        )
        .expect("main-thread script");
    let _ = runtime.settle_entry(&js_runtime);

    runtime.begin_entry(true, &js_runtime);
    runtime.apply_image_events(&[terminus::link::ImageEvent::parse_document(
        Arc::from("app:///a.svg"),
        br#"<svg xmlns="http://www.w3.org/2000/svg" width="30" height="15"/>"#,
        terminus::link::DocumentKind::Svg,
    )]);
    assert!(
        runtime
            .settle_entry(&js_runtime)
            .contains(Deliveries::COMPONENT_EVENTS)
    );
    assert_eq!(
        elements.slot.borrow().commit_policy.hold(),
        CommitHold::Held
    );

    runtime.begin_entry(true, &js_runtime);
    assert!(
        runtime
            .dispatch_component_events(&mut js_runtime)
            .is_empty()
    );
    assert_eq!(
        elements.slot.borrow().commit_policy.hold(),
        CommitHold::HeldLayoutOwed,
        "no listener receives the box a `load` carries, so its delivery laid nothing out"
    );
}

#[test]
fn an_image_error_carries_an_empty_detail() {
    let (mut js_runtime, mut runtime, _elements) = image_page("app:///image-error.js");
    js_set_src(&mut js_runtime, &mut runtime, IMAGE_SOURCE);

    runtime.apply_image_events(&[image_failed(IMAGE_SOURCE)]);
    assert!(
        runtime
            .dispatch_component_events(&mut js_runtime)
            .is_empty()
    );

    expect_seen(
        &mut js_runtime,
        &mut runtime,
        "page-capture:2:error:{}|image:4:error:{}",
    );
}

#[test]
fn a_placeholder_settling_is_nobody_s_event() {
    let (mut js_runtime, mut runtime, _elements) = image_page("app:///image-placeholder.js");
    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { __SetAttribute } from 'bobcat:element';
                __SetAttribute(held[2], 'placeholder', 'app:///holding.png');
                __SetAttribute(held[2], 'src', 'app:///a.png');
                ",
            "app:///sources.mjs",
            "writing both sources",
        )
        .expect("writing both sources");

    for event in [
        image_loaded(IMAGE_PLACEHOLDER),
        image_failed(IMAGE_PLACEHOLDER),
    ] {
        runtime.apply_image_events(&[event]);
        assert!(
            runtime
                .dispatch_component_events(&mut js_runtime)
                .is_empty()
        );
        expect_seen(&mut js_runtime, &mut runtime, "");
    }

    runtime.apply_image_events(&[image_failed(IMAGE_SOURCE), image_failed(IMAGE_SOURCE)]);
    assert!(
        runtime
            .dispatch_component_events(&mut js_runtime)
            .is_empty()
    );
    expect_seen(
        &mut js_runtime,
        &mut runtime,
        "page-capture:2:error:{}|image:4:error:{}",
    );
}

#[test]
fn a_second_mount_of_a_settled_source_is_delivered_after_the_call_that_bound_it() {
    let (mut js_runtime, mut runtime, _elements) = image_page("app:///image-remount.js");
    runtime.apply_image_events(&[image_loaded(IMAGE_SOURCE)]);
    assert!(
        runtime
            .dispatch_component_events(&mut js_runtime)
            .is_empty(),
        "nothing holds the source yet, so the report settles the registry alone"
    );
    expect_seen(&mut js_runtime, &mut runtime, "");

    js_set_src(&mut js_runtime, &mut runtime, IMAGE_SOURCE);
    expect_seen(&mut js_runtime, &mut runtime, "");

    assert!(
        runtime
            .dispatch_component_events(&mut js_runtime)
            .is_empty()
    );
    expect_seen(
        &mut js_runtime,
        &mut runtime,
        r#"page-capture:2:load:{"width":40,"height":20}|image:4:load:{"width":40,"height":20}"#,
    );

    assert!(
        runtime
            .dispatch_component_events(&mut js_runtime)
            .is_empty()
    );
    js_set_src(&mut js_runtime, &mut runtime, IMAGE_SOURCE);
    assert!(
        runtime
            .dispatch_component_events(&mut js_runtime)
            .is_empty()
    );
    expect_seen(&mut js_runtime, &mut runtime, "");
}

#[test]
fn an_element_collected_before_its_load_is_delivered_gets_nothing() {
    let (mut js_runtime, mut runtime, elements) = image_page("app:///image-collected.js");
    js_set_src(&mut js_runtime, &mut runtime, IMAGE_SOURCE);
    runtime.apply_image_events(&[image_loaded(IMAGE_SOURCE)]);

    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { __RemoveElement } from 'bobcat:element';
                __RemoveElement(held[1], held[2]);
                held[2] = undefined;
                ",
            "app:///drop.mjs",
            "dropping the image",
        )
        .expect("dropping the image");
    runtime
        .collect_garbage(&mut js_runtime)
        .expect("collection");
    assert!(
        elements.tree().get(node_id(4)).is_none(),
        "the image is freed before its `load` is delivered"
    );

    assert!(
        runtime
            .dispatch_component_events(&mut js_runtime)
            .is_empty()
    );
    expect_seen(&mut js_runtime, &mut runtime, "");
}

fn playback_notices(
    notices: &mut mpsc::UnboundedReceiver<ViewNotice>,
) -> Vec<terminus::link::PlaybackRequest> {
    std::iter::from_fn(|| notices.try_recv().ok())
        .filter_map(|notice| match notice {
            ViewNotice::Playback(requests) => Some(requests),
            _ => None,
        })
        .flatten()
        .collect()
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario: the load, the loops and the four methods"
)]
fn an_animated_image_plays_its_own_picture_through_the_realm() {
    use terminus::link::{Loops, PlaybackControl, PlaybackReport, PlaybackRequest};

    let (mut js_runtime, mut runtime, _elements, mut far) =
        runtime_over_watching_names(ingredients());
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.seen = [];
                globalThis.runWorklet = (value, params) => value.body(params[0]);
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const image = __CreateImage(0);
                  __AppendElement(page, image);
                  globalThis.held = [page, image];
                  for (const name of [
                    'startplay', 'load', 'currentloopcomplete', 'finalloopcomplete',
                  ]) {
                    __AddEvent(image, 'bindEvent', name, {
                      type: 'worklet',
                      value: {
                        body: (event) =>
                          seen.push(event.type + ':' + JSON.stringify(event.detail)),
                      },
                    });
                    __AddEvent(page, 'bindEvent', name, {
                      type: 'worklet',
                      value: { body: (event) => seen.push('page:' + event.type) },
                    });
                  }
                  __SetAttribute(image, 'src', 'app:///spinner.gif');
                  __SetAttribute(image, 'loop-count', 2);
                };
                ",
            "app:///animated-image.js",
        )
        .expect("main-thread script");
    let _ = runtime.settle_entry(&js_runtime);
    assert!(
        playback_notices(&mut far.0.notices).is_empty(),
        "nothing loaded"
    );

    runtime.apply_image_events(&[terminus::link::ImageEvent::Loaded {
        source: Arc::from("app:///spinner.gif"),
        width: IMAGE_PIXELS.0,
        height: IMAGE_PIXELS.1,
        animated: true,
    }]);
    let _ = runtime.settle_entry(&js_runtime);
    let requests = playback_notices(&mut far.0.notices);
    let [
        PlaybackRequest::Play {
            picture,
            source,
            policy,
        },
    ] = requests.as_slice()
    else {
        panic!("one play: {requests:?}");
    };
    let picture = *picture;
    assert_eq!(&**source, "app:///spinner.gif");
    assert_eq!(policy.loops, Loops::from_plays(2));
    assert!(!policy.paused);
    assert!(
        runtime
            .dispatch_component_events(&mut js_runtime)
            .is_empty()
    );
    expect_seen(
        &mut js_runtime,
        &mut runtime,
        r#"startplay:{}|load:{"width":40,"height":20}"#,
    );

    runtime.apply_image_events(&[
        terminus::link::ImageEvent::Playback {
            picture,
            report: PlaybackReport::LoopComplete,
        },
        terminus::link::ImageEvent::Playback {
            picture,
            report: PlaybackReport::LoopComplete,
        },
        terminus::link::ImageEvent::Playback {
            picture,
            report: PlaybackReport::FinalLoopComplete,
        },
    ]);
    assert!(
        runtime
            .dispatch_component_events(&mut js_runtime)
            .is_empty()
    );
    expect_seen(
        &mut js_runtime,
        &mut runtime,
        "currentloopcomplete:{}|currentloopcomplete:{}|finalloopcomplete:{}",
    );

    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { __InvokeUIMethod } from 'bobcat:element';
                for (const method of [
                  'startAnimate', 'pauseAnimation', 'resumeAnimation', 'stopAnimation',
                ]) {
                  __InvokeUIMethod(held[1], method, {}, (result) =>
                    seen.push(result.code + ':' + result.data));
                }
                ",
            "app:///animate.mjs",
            "calling the animation methods",
        )
        .expect("calling the animation methods");
    expect_seen(
        &mut js_runtime,
        &mut runtime,
        "0:Animation restarted.|0:Animation paused.|0:Animation resumed.|0:Animation stopped.",
    );
    let _ = runtime.settle_entry(&js_runtime);
    assert_eq!(
        playback_notices(&mut far.0.notices),
        [
            PlaybackControl::Restart,
            PlaybackControl::Pause,
            PlaybackControl::Resume,
            PlaybackControl::Stop,
        ]
        .map(|control| PlaybackRequest::Control { picture, control })
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario: the open, the reports and the two methods"
)]
fn a_video_opens_reports_and_answers_its_methods_through_the_realm() {
    use terminus::link::{
        MediaCommand, MediaError, MediaErrorKind, MediaEvent, MediaSettings, PlaybackReport,
        PlaybackRequest,
    };

    let (mut js_runtime, mut runtime, _elements, mut far) =
        runtime_over_watching_names(ingredients());
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.seen = [];
                globalThis.runWorklet = (value, params) => value.body(params[0]);
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const video = __CreateElement('video', 0);
                  const empty = __CreateElement('video', 0);
                  __AppendElement(page, video);
                  __AppendElement(page, empty);
                  globalThis.held = [page, video, empty];
                  for (const target of [video, empty]) {
                    for (const name of ['firstframe', 'ended', 'error']) {
                      __AddEvent(target, 'bindEvent', name, {
                        type: 'worklet',
                        value: {
                          body: (event) =>
                            seen.push(event.type + ':' + JSON.stringify(event.detail)),
                        },
                      });
                    }
                  }
                  __AddEvent(page, 'bindEvent', 'ended', {
                    type: 'worklet',
                    value: { body: (event) => seen.push('page:' + event.type) },
                  });
                  __SetAttribute(video, 'src', 'app:///clip.mp4');
                  __SetAttribute(video, 'muted', true);
                };
                ",
            "app:///video.js",
        )
        .expect("main-thread script");
    let _ = runtime.settle_entry(&js_runtime);
    let requests = playback_notices(&mut far.0.notices);
    let [
        PlaybackRequest::Open {
            picture,
            source,
            settings,
        },
    ] = requests.as_slice()
    else {
        panic!("one open: {requests:?}");
    };
    let picture = *picture;
    assert_eq!(&**source, "app:///clip.mp4");
    assert_eq!(
        *settings,
        MediaSettings {
            looping: false,
            muted: true,
        }
    );

    let report = |event| terminus::link::ImageEvent::Playback {
        picture,
        report: PlaybackReport::Media(event),
    };
    runtime.apply_image_events(&[
        report(MediaEvent::FirstFrame {
            width: 64,
            height: 48,
            duration: std::time::Duration::from_millis(2500),
        }),
        report(MediaEvent::Ended),
        report(MediaEvent::Failed(MediaError::new(
            MediaErrorKind::Playback,
            "play() failed because the user didn't interact with the document first.",
        ))),
    ]);
    assert!(
        runtime
            .dispatch_component_events(&mut js_runtime)
            .is_empty()
    );
    expect_seen(
        &mut js_runtime,
        &mut runtime,
        r#"firstframe:{"duration":2.5}|ended:{}|error:{"errorCode":-2,"errorMsg":"play() failed because the user didn't interact with the document first."}"#,
    );

    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { __InvokeUIMethod } from 'bobcat:element';
                for (const method of ['play', 'pause', 'stop']) {
                  __InvokeUIMethod(held[1], method, {}, (result) =>
                    seen.push(method + ':' + result.code + ':' + JSON.stringify(result.data)));
                }
                __InvokeUIMethod(held[2], 'play', {}, (result) =>
                  seen.push('empty:' + result.code));
                ",
            "app:///play.mjs",
            "calling the video methods",
        )
        .expect("calling the video methods");
    expect_seen(
        &mut js_runtime,
        &mut runtime,
        r#"play:0:{"success":true}|pause:0:{"success":true}|stop:3:undefined|empty:8"#,
    );
    let _ = runtime.settle_entry(&js_runtime);
    assert_eq!(
        playback_notices(&mut far.0.notices),
        [MediaCommand::Play, MediaCommand::Pause]
            .map(|command| PlaybackRequest::Media { picture, command })
    );
    assert!(
        runtime
            .dispatch_component_events(&mut js_runtime)
            .is_empty()
    );
    expect_seen(
        &mut js_runtime,
        &mut runtime,
        r#"error:{"errorCode":-1,"errorMsg":"missing video source"}"#,
    );
}

fn js_set_src(js_runtime: &mut ScriptRuntime, runtime: &mut MainThreadRuntime, source: &str) {
    runtime
        .evaluate_module(
            js_runtime,
            &format!(
                r"
                import {{ __SetAttribute }} from 'bobcat:element';
                __SetAttribute(held[2], 'src', '{source}');
                "
            ),
            "app:///src.mjs",
            "writing the source",
        )
        .expect("writing the source");
}

#[test]
fn a_raw_text_reaches_the_private_document_as_a_laid_out_run() {
    let (mut js_runtime, mut runtime, elements) = text_runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const text = __CreateText(0);
                  __SetInlineStyles(text, 'font-family:Ahem;font-size:20px');
                  __AppendElement(text, __CreateRawText('hello'));
                  __AppendElement(page, text);
                };
                ",
            "app:///raw-text.js",
        )
        .expect("main-thread script");

    let tree = elements.tree();
    let carrier = tree.get(node_id(4)).expect("the raw-text is live");
    assert_eq!(carrier.tag_name(), Some("raw-text"));
    assert_eq!(carrier.attribute("text").as_deref(), Some("hello"));
    assert!(
        carrier.child_ids().is_empty(),
        "generated text is absent from the DOM"
    );

    let measured = tree
        .text_block_size(node_id(3))
        .expect("the text element established a paragraph");
    assert!(
        (measured.width - 100.0).abs() < f32::EPSILON
            && (measured.height - 20.0).abs() < f32::EPSILON,
        "five Ahem em squares at 20px, got {measured:?}"
    );
    assert!(
        tree.rounded_layout(node_id(3))
            .is_some_and(|text| (text.size.height - 20.0).abs() < f32::EPSILON),
        "and the text element is sized by the run it contains"
    );
}

#[test]
fn text_maxline_from_element_papi_limits_the_paragraph_and_its_box() {
    let (mut js_runtime, mut runtime, elements) = text_runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  for (const limited of [false, true]) {
                    const text = __CreateText(0);
                    __SetID(text, limited ? 'limited' : 'unlimited');
                    __SetInlineStyles(text, 'font-family:Ahem;font-size:20px;line-height:21px');
                    __AppendElement(text, __CreateRawText('ab\ncd'));
                    if (limited) __SetAttribute(text, 'text-maxline', '1');
                    __AppendElement(page, text);
                  }
                };
                ",
            "app:///text-maxline.js",
        )
        .expect("main-thread script");

    let tree = elements.tree();
    for (name, height) in [("unlimited", 42.0), ("limited", 21.0)] {
        let id = tree
            .document_element()
            .children()
            .find(|node| node.attribute("id").as_deref() == Some(name))
            .expect("the text element")
            .id();
        assert_eq!(
            tree.text_block_size(id)
                .expect("committed paragraph")
                .height,
            height,
            "{name}: the paragraph must measure only visible lines"
        );
        assert_eq!(
            tree.rounded_layout(id).expect("committed box").size.height,
            height,
            "{name}: the box must use the truncated paragraph's height"
        );
    }
}

#[test]
fn text_limits_from_papi_relayout_after_an_earlier_flush() {
    for (attribute, width) in [("text-maxline", 40.0), ("text-maxlength", 20.0)] {
        let (mut js_runtime, mut runtime, elements) = text_runtime();
        runtime
            .run_main_thread_script(
                &mut js_runtime,
                &format!(
                    r"
                    globalThis.renderPage = function () {{
                      const page = __CreatePage('card', 0);
                      const text = __CreateText(0);
                      __SetInlineStyles(text, 'font-family:Ahem;font-size:20px;line-height:21px');
                      __AppendElement(text, __CreateRawText('ab\ncd'));
                      __AppendElement(page, text);
                      __FlushElementTree();
                      __SetAttribute(text, '{attribute}', '1');
                    }};
                    "
                ),
                "app:///text-limit-update.js",
            )
            .expect("main-thread script");
        let tree = elements.tree();
        let text = tree.document_element().first_child().unwrap().id();
        let paragraph = tree.text_block_size(text).expect("paragraph");
        assert_eq!(paragraph.height, 21.0, "{attribute}");
        assert_eq!(paragraph.width, width, "{attribute}");
        assert_eq!(tree.rounded_layout(text).unwrap().size.height, 21.0);
    }
}

#[test]
fn replacing_inline_styles_preserves_attribute_text_limits() {
    for (attribute, width) in [("text-maxline", 40.0), ("text-maxlength", 20.0)] {
        let (mut js_runtime, mut runtime, elements) = text_runtime();
        runtime
            .run_main_thread_script(
                &mut js_runtime,
                &format!(
                    r"
                    globalThis.renderPage = function () {{
                      const page = __CreatePage('card', 0);
                      for (const flush of [false, true]) {{
                        for (const style of [
                          'font-family:Ahem;font-size:20px;line-height:21px',
                          {{fontFamily:'Ahem',fontSize:'20px',lineHeight:'21px'}},
                        ]) {{
                          const text = __CreateText(0);
                          __SetInlineStyles(text, 'font-family:Ahem;font-size:20px');
                          __SetAttribute(text, '{attribute}', '1');
                          __AppendElement(text, __CreateRawText('ab\ncd'));
                          __AppendElement(page, text);
                          if (flush) __FlushElementTree();
                          __SetInlineStyles(text, style);
                        }}
                      }}
                    }};
                    "
                ),
                "app:///text-limit-style-replacement.js",
            )
            .expect("main-thread script");
        let tree = elements.tree();
        for text in tree.document_element().children() {
            assert_eq!(text.attribute(attribute).as_deref(), Some("1"));
            assert!(!text.attribute("style").unwrap().contains("--lynx-text-"));
            let paragraph = tree.text_block_size(text.id()).expect("paragraph");
            assert_eq!(paragraph.height, 21.0, "{attribute}");
            assert_eq!(paragraph.width, width, "{attribute}");
            assert_eq!(tree.rounded_layout(text.id()).unwrap().size.height, 21.0);
        }
    }
}

#[test]
fn the_text_overflow_attribute_from_papi_reaches_the_paragraph_marker() {
    let (mut js_runtime, mut runtime, elements) = text_runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const texts = ['widened', 'restored'].map((name) => {
                    const text = __CreateText(0);
                    __SetID(text, name);
                    __SetInlineStyles(text, 'font-family:Ahem;font-size:20px;line-height:21px');
                    __SetAttribute(text, 'text-maxlength', '1');
                    __AppendElement(text, __CreateRawText('abc def'));
                    __AppendElement(page, text);
                    return text;
                  });
                  // The clamp is committed with no text-overflow at all first,
                  // so each later write is an update rather than a first pass.
                  __FlushElementTree();
                  for (const text of texts) __SetAttribute(text, 'text-overflow', 'ellipsis');
                  __FlushElementTree();
                  __SetAttribute(texts[1], 'text-overflow', 'clip');
                };
                ",
            "app:///text-overflow-attribute.js",
        )
        .expect("main-thread script");

    let tree = elements.tree();
    for (name, width, attribute) in [("widened", 80.0, "ellipsis"), ("restored", 20.0, "clip")] {
        let text = tree
            .document_element()
            .children()
            .find(|node| node.attribute("id").as_deref() == Some(name))
            .expect("the text element");
        assert_eq!(
            text.attribute("text-overflow").as_deref(),
            Some(attribute),
            "{name}: the attribute reaches the document verbatim"
        );
        let id = text.id();
        assert_eq!(
            tree.text_block_size(id).expect("paragraph").width,
            width,
            "{name}: one em square, plus the three-dot marker under `ellipsis`"
        );
    }
}

#[test]
fn rewriting_the_text_attribute_updates_generated_content() {
    let (mut js_runtime, mut runtime, elements) = text_runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const text = __CreateText(0);
                  __SetInlineStyles(text, 'font-family:Ahem;font-size:20px');
                  const raw = __CreateRawText('hello');
                  __AppendElement(text, raw);
                  __AppendElement(page, text);
                  __SetAttribute(raw, 'text', 'hi');
                };
                ",
            "app:///update-raw-text.js",
        )
        .expect("main-thread script");

    let tree = elements.tree();
    let carrier = tree.get(node_id(4)).expect("carrier");
    assert_eq!(carrier.attribute("text").as_deref(), Some("hi"));
    assert_eq!(carrier.child_ids(), []);
    assert!(
        tree.text_block_size(node_id(3))
            .is_some_and(|size| (size.width - 40.0).abs() < f32::EPSILON),
        "the shorter run is re-measured, not left at its old width"
    );
}

#[test]
fn a_collected_raw_text_releases_its_attribute_content() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const text = __CreateText(0);
                  __AppendElement(page, text);
                  globalThis.raw = __CreateRawText('hello');
                  __AppendElement(text, raw);
                  __RemoveElement(text, raw);
                };
                ",
            "app:///collected-raw-text.js",
        )
        .expect("main-thread script");
    assert_eq!(
        elements
            .tree()
            .get(node_id(4))
            .unwrap()
            .attribute("text")
            .as_deref(),
        Some("hello")
    );
    assert_eq!(elements.tree().get(node_id(4)).unwrap().child_ids(), []);

    runtime
        .evaluate_module(
            &mut js_runtime,
            "globalThis.raw = undefined;",
            "app:///forget-raw-text.js",
            "letting go of the raw text",
        )
        .expect("letting go");
    runtime
        .collect_garbage(&mut js_runtime)
        .expect("collection");

    let tree = elements.tree();
    assert!(tree.get(node_id(4)).is_none(), "the carrier is freed");
    assert!(
        tree.get(node_id(5)).is_none(),
        "generated content never allocated a fifth node"
    );
}

#[test]
fn an_attached_element_s_handle_is_kept_by_its_parent_s() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const wrapper = __CreateView(0);
                  __AppendElement(page, wrapper);
                  let child = __CreateView(0);
                  __AppendElement(wrapper, child);
                  // The snapshot instance that created it lets go; the
                  // wrapper's handle is the one that holds it now.
                  child = undefined;
                  globalThis.wrapper = wrapper;
                };
                ",
            "app:///attached.js",
        )
        .expect("main-thread script");

    runtime
        .collect_garbage(&mut js_runtime)
        .expect("collection");
    assert_eq!(
        elements
            .tree()
            .get(node_id(4))
            .and_then(terminus::link::Node::parent_id),
        Some(node_id(3)),
        "the element script let go of is still attached under its parent"
    );

    runtime
        .evaluate_module(
            &mut js_runtime,
            "import { __CreatePage, __RemoveElement } from 'bobcat:element';
                 __RemoveElement(__CreatePage('card', 0), globalThis.wrapper);",
            "app:///detach.js",
            "detaching",
        )
        .expect("detach");
    let tree = elements.tree();
    assert!(
        tree.get(node_id(4)).is_some(),
        "a removal frees nothing: the wrapper's handle still names both"
    );
    drop(tree);

    runtime
        .evaluate_module(
            &mut js_runtime,
            "globalThis.wrapper = undefined;",
            "app:///let-go.js",
            "letting go",
        )
        .expect("let go");
    runtime
        .collect_garbage(&mut js_runtime)
        .expect("collection");
    let tree = elements.tree();
    assert!(
        tree.get(node_id(3)).is_none(),
        "the detached wrapper goes once its handle does"
    );
    assert!(
        tree.get(node_id(4)).is_none(),
        "and the child with it: the wrapper's handle held the only \
             reference left to the child's"
    );
}

#[test]
fn every_connected_element_survives_a_collection_script_holds_nothing_through() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const a = __CreateView(0);
                  __AppendElement(page, a);
                  const b = __CreateView(0);
                  __InsertElementBefore(page, b, a);
                  // A move: b leaves the page's set for a's.
                  __InsertElementBefore(a, b, null);
                  const c = __CreateView(0);
                  __ReplaceElement(c, b);
                  const d = __CreateView(0);
                  const e = __CreateView(0);
                  __ReplaceElements(a, [d, e], [c]);
                  // Within one parent, then across two.
                  __SwapElement(d, e);
                  const f = __CreateView(0);
                  __AppendElement(page, f);
                  __SwapElement(d, f);
                  const g = __CreateView(0);
                  __AppendElement(page, g);
                  __RemoveElement(page, g);
                };
                ",
            "app:///ownership.js",
        )
        .expect("main-thread script");

    runtime
        .collect_garbage(&mut js_runtime)
        .expect("collection");
    let tree = elements.tree();
    for (id, parent) in [(3, 2), (6, 2), (7, 3), (8, 3)] {
        assert_eq!(
            tree.get(node_id(id))
                .and_then(terminus::link::Node::parent_id),
            Some(node_id(parent)),
            "node {id} is connected, so its handle is reachable from the page's"
        );
    }
    for id in [4, 5, 9] {
        assert!(
            tree.get(node_id(id)).is_none(),
            "node {id} was left detached and unreferenced, so its handle went"
        );
    }
}

#[test]
fn dropping_a_connected_element_is_refused() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    let error = runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                import { dropElement } from 'bobcat-internal:host';
                const page = __CreatePage('card', 0);
                const view = __CreateView(0);
                __AppendElement(page, view);
                dropElement(__GetElementUniqueID(view));
                ",
            "app:///connected-drop.js",
        )
        .expect_err("a connected element cannot be dropped");
    assert!(error.to_string().contains("ownership graph"), "{error}");
    assert!(
        elements.tree().get(node_id(3)).is_some(),
        "and the element is still there"
    );
}

#[test]
fn a_child_of_a_let_go_parent_is_still_attached_for_the_host() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                import { parentNode } from 'bobcat-internal:host';
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const visible = __CreateView(0);
                  __AppendElement(page, visible);
                  globalThis.cell = (function () {
                    const wrapper = __CreateWrapperElement(0);
                    const cell = __CreateView(0);
                    __AppendElement(wrapper, cell);
                    // The wrapper's handle is unreachable from here on, and
                    // no collection has run: its element is still `cell`'s
                    // parent.
                    return cell;
                  })();
                  __SwapElement(globalThis.cell, visible);
                  // Read in the same job as the swap: a collection that the
                  // realm's allocations trigger later frees the wrapper, and
                  // its cleanup, at the job's checkpoint, detaches what the
                  // swap left under it.
                  globalThis.parents = [
                    parentNode(__GetElementUniqueID(globalThis.cell)),
                    parentNode(__GetElementUniqueID(visible)),
                  ];
                };
                ",
            "app:///let-go-parent.js",
        )
        .expect("main-thread script");

    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
            const [cell, visible] = globalThis.parents;
            // The swap moved the cell under the page, and the visible element
            // under the wrapper, rather than deleting it as a replace would
            // have.
            if (cell !== 2 || visible !== 4) {
              throw Error(JSON.stringify(globalThis.parents));
            }
            ",
            "app:///let-go-parent-check.js",
            "reading the parents the swap left",
        )
        .expect("the swap kept both elements attached");
}

#[test]
fn dropping_a_detached_ancestor_leaves_a_still_named_descendant_a_root() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  let outer = __CreateView(0);
                  const inner = __CreateView(0);
                  __AppendElement(page, outer);
                  __AppendElement(outer, inner);
                  __RemoveElement(page, outer);
                  outer = undefined;
                  globalThis.inner = inner;
                };
                ",
            "app:///ancestor.js",
        )
        .expect("main-thread script");

    runtime
        .collect_garbage(&mut js_runtime)
        .expect("collection");
    let tree = elements.tree();
    assert!(
        tree.get(node_id(3)).is_none(),
        "the detached ancestor is freed with its handle"
    );
    let inner = tree
        .get(node_id(4))
        .expect("the descendant script still names stays allocated");
    assert_eq!(inner.parent_id(), None, "as a detached root of its own");
    drop(tree);

    runtime
        .evaluate_module(
            &mut js_runtime,
            "import { __AppendElement, __CreatePage } from 'bobcat:element';
                 __AppendElement(__CreatePage('card', 0), globalThis.inner);",
            "app:///reattach.js",
            "re-attaching",
        )
        .expect("the surviving handle still works");
    assert_eq!(
        elements
            .tree()
            .get(node_id(4))
            .and_then(terminus::link::Node::parent_id),
        Some(node_id(2))
    );
}

#[test]
fn an_unmounted_subtree_is_freed_by_the_collection_that_takes_its_handles() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const root = __CreateView(0);
                  const middle = __CreateText(0);
                  const leaf = __CreateRawText('leaf');
                  __AppendElement(page, root);
                  __AppendElement(root, middle);
                  __AppendElement(middle, leaf);
                  __RemoveElement(page, root);
                  // `__elements` of the unmounted snapshot instance.
                  globalThis.elements = [root, middle, leaf];
                };
                ",
            "app:///unmount.js",
        )
        .expect("main-thread script");
    assert_eq!(
        elements
            .tree()
            .get(node_id(5))
            .and_then(terminus::link::Node::parent_id),
        Some(node_id(4)),
        "before collection the detached subtree is intact"
    );

    runtime
        .evaluate_module(
            &mut js_runtime,
            "delete globalThis.elements;",
            "app:///forget-unmounted.js",
            "letting go of the unmounted subtree",
        )
        .expect("letting go");
    runtime
        .collect_garbage(&mut js_runtime)
        .expect("collection");
    let tree = elements.tree();
    for id in 3..=5 {
        assert!(
            tree.get(node_id(id)).is_none(),
            "node {id} of the unmounted subtree is freed"
        );
    }
}

#[test]
fn a_replaced_element_lives_as_long_as_the_handle_that_names_it() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const holder = __CreateView(0);
                  let inner = __CreateView(0);
                  __AppendElement(page, holder);
                  __AppendElement(holder, inner);
                  inner = undefined;
                  globalThis.holder = holder;
                };
                ",
            "app:///removal.js",
        )
        .expect("main-thread script");
    runtime
        .collect_garbage(&mut js_runtime)
        .expect("collection");
    assert!(elements.tree().get(node_id(4)).is_some());

    runtime
        .evaluate_module(
            &mut js_runtime,
            "import { __CreateView, __ReplaceElement } from 'bobcat:element';
                 __ReplaceElement(__CreateView(0), globalThis.holder);",
            "app:///replace.js",
            "replacing",
        )
        .expect("replace");
    let tree = elements.tree();
    assert_eq!(
        tree.get(node_id(3))
            .and_then(terminus::link::Node::parent_id),
        None,
        "the replaced holder is detached, and live: its handle names it"
    );
    assert!(
        tree.get(node_id(4)).is_some(),
        "and it holds the handle of the child under it"
    );
    drop(tree);

    runtime
        .evaluate_module(
            &mut js_runtime,
            "import { __RemoveElement } from 'bobcat:element';
                 __RemoveElement(null, globalThis.holder);",
            "app:///noop.js",
            "no-op",
        )
        .expect("removing a detached element is a no-op");
    runtime
        .evaluate_module(
            &mut js_runtime,
            "globalThis.holder = undefined;",
            "app:///let-go.js",
            "letting go",
        )
        .expect("let go");
    runtime
        .collect_garbage(&mut js_runtime)
        .expect("collection");
    let tree = elements.tree();
    assert!(tree.get(node_id(3)).is_none() && tree.get(node_id(4)).is_none());
}

#[test]
fn a_drop_frees_the_element_at_once_and_retires_its_id() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                import { dropElement, tagName } from 'bobcat-internal:host';
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const gone = __CreateView(0);
                  __AppendElement(page, gone);
                  __RemoveElement(page, gone);
                  globalThis.goneId = __GetElementUniqueID(gone);
                  if (tagName(goneId) !== 'view') {
                    throw new Error('the detached element is gone before its drop');
                  }
                  // Called directly, where a finalizer would. The handle
                  // is held, so its own finalizer, which would drop the id
                  // a second time, cannot run whenever the collector does.
                  globalThis.goneHandle = gone;
                  dropElement(goneId);
                };
                ",
            "app:///drop.js",
        )
        .expect("main-thread script");
    assert!(elements.tree().get(node_id(3)).is_none());
    runtime
        .evaluate_module(
            &mut js_runtime,
            "import { tagName } from 'bobcat-internal:host';
                 tagName(globalThis.goneId);",
            "app:///after.js",
            "reading a freed id",
        )
        .expect_err("a freed id names nothing");
}

#[test]
fn a_listener_capturing_its_own_element_does_not_keep_it_alive() {
    for (label, registration) in [
        (
            "listener closure",
            "{ const self = view; __AddEventListener(view, 'tap', () => self, {}); }",
        ),
        (
            "worklet handler",
            "__AddEvent(view, 'bindEvent', 'tap', { type: 'worklet', value: { ref: view } });",
        ),
        (
            "list callbacks",
            "{ const self = view; __UpdateListCallbacks(view, () => self, () => self, () => self); }",
        ),
    ] {
        let (mut js_runtime, mut runtime, elements) = runtime();
        runtime
            .run_main_thread_script(
                &mut js_runtime,
                &format!(
                    r"
                    globalThis.renderPage = function () {{
                      const page = __CreatePage('card', 0);
                      let view = __CreateView(0);
                      __AppendElement(page, view);
                      {registration}
                      __RemoveElement(page, view);
                      view = undefined;
                    }};
                    "
                ),
                "app:///self-capture.js",
            )
            .expect("main-thread script");
        runtime
            .collect_garbage(&mut js_runtime)
            .expect("collection");
        runtime
            .collect_garbage(&mut js_runtime)
            .expect("collection");
        let tree = elements.tree();
        assert!(
            tree.get(node_id(3)).is_none(),
            "{label}: the element whose handle only its own registration reached is freed"
        );
    }
}

#[test]
fn ordinary_removals_do_not_stall_synchronously_until_high_watermark() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  globalThis.page = page;
                  globalThis.churn = function (count) {
                    for (let i = 0; i < count; i += 1) {
                      const cell = __CreateView(0);
                      __AppendElement(page, cell);
                      __RemoveElement(page, cell);
                    }
                  };
                };
                ",
            "app:///paced.js",
        )
        .expect("main-thread script");

    let epoch_before = js_runtime.gc_epoch();
    runtime
        .evaluate_module(
            &mut js_runtime,
            "globalThis.churn(200);",
            "app:///normal-batch.js",
            "churning",
        )
        .expect("churn");
    assert_eq!(
        runtime.slot.borrow().removals,
        200,
        "200 removals stay pending for deferred collection instead of stalling synchronously"
    );
    assert_eq!(
        js_runtime.gc_epoch(),
        epoch_before,
        "no synchronous JS_RunGC ran for a 200-element batch"
    );

    let remaining_below = HIGH_WATERMARK_REMOVALS - 200 - 1;
    runtime
        .evaluate_module(
            &mut js_runtime,
            &format!("globalThis.churn({remaining_below});"),
            "app:///below.js",
            "churning",
        )
        .expect("churn");
    assert_eq!(
        runtime.slot.borrow().removals,
        HIGH_WATERMARK_REMOVALS - 1,
        "one below the high watermark, no synchronous safety collection has run"
    );
    assert_eq!(js_runtime.gc_epoch(), epoch_before);

    runtime
        .evaluate_module(
            &mut js_runtime,
            "globalThis.churn(1);",
            "app:///cross.js",
            "churning",
        )
        .expect("churn");
    assert_eq!(
        runtime.slot.borrow().removals,
        0,
        "crossing the high watermark ran the safety collection and reset the count"
    );
    assert_eq!(js_runtime.gc_epoch(), epoch_before + 1);
    let tree = elements.tree();
    for id in 3..3 + u64::from(HIGH_WATERMARK_REMOVALS) {
        assert!(
            tree.get(node_id(id)).is_none(),
            "cell {id}: crossing the high watermark collected and freed it"
        );
    }
}

#[test]
fn an_event_target_no_handle_names_is_an_error_not_a_silent_drop() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const text = __CreateText(0);
                  __AppendElement(page, text);
                  __AppendElement(text, __CreateRawText('hello'));
                  __AddEventListener(text, 'tap', () => {}, {});
                };
                ",
            "app:///run-target.js",
        )
        .expect("main-thread script");
    let run = {
        let mut tree = elements.tree();
        let run = tree.create_text_node("host-owned", ());
        tree.append_child(node_id(3), run);
        run
    };

    let error = runtime
        .dispatch_for_test(&mut js_runtime, run, &tap(), event_point())
        .expect_err("a target no handle names cannot be delivered");
    let error = error
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ");
    assert!(error.contains("ownership graph"), "{error}");
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one batch, one reveal and one removal batch"
)]
fn update_list_info_builds_and_retires_cells_through_the_filed_callbacks() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const list = __CreateList(0, null, null);
                  __SetID(list, 'cells');
                  __SetInlineStyles(list, 'width:100px;height:100px');
                  __AppendElement(page, list);
                  const listId = __GetElementUniqueID(list);
                  const keys = new Map();
                  const cells = [0, 1, 2, 3].map(index => {
                    const cell = __CreateElement('list-item', 0);
                    __SetAttribute(cell, 'item-key', 'cell-' + index);
                    keys.set(__GetElementUniqueID(cell), 'cell-' + index);
                    return cell;
                  });
                  const built = () => __GetChildren(list)
                    .filter(child => keys.has(__GetElementUniqueID(child))).length;
                  const retired = [];
                  const retire = (element, id, sign) =>
                    retired.push(element === list && id === listId
                      ? keys.get(sign) ?? sign
                      : 'wrong-list');

                  // Four cells, each a 10px placeholder until it is revealed.
                  __SetAttribute(list, 'update-list-info', {
                    insertAction: [0, 1, 2, 3].map(position => ({
                      position,
                      'estimated-main-axis-size-px': 10,
                    })),
                    removeAction: [],
                    // Ignored, as web-core's accepted payload ignores it.
                    updateAction: [{ from: 0, to: 0, type: 'x', flush: false }],
                  });
                  // Filed after the write, exactly as the framework files
                  // them: a synchronous service would have missed them.
                  __UpdateListCallbacks(
                    list,
                    (element, id, index, operationID, reuse) => {
                      if (element !== list || id !== listId || operationID !== 0 || reuse !== false)
                        return undefined;
                      __AppendElement(element, cells[index]);
                      return __GetElementUniqueID(cells[index]);
                    },
                    retire,
                    () => { throw Error('componentAtIndexes is never called'); },
                  );
                  Promise.resolve().then(() => {
                    __SetAttribute(list, 'data-placeholders', __GetChildren(list).length);
                    __SetAttribute(list, 'data-built-by-batch', built());
                  });

                  // After the commit and the delivery: old indices 1 and 3
                  // go, and the cell that was at 2 is left between them.
                  setTimeout(() => {
                    __SetAttribute(list, 'data-built', built());
                    __SetAttribute(list, 'update-list-info', {
                      insertAction: [],
                      removeAction: [1, 3],
                    });
                    __UpdateListCallbacks(list, null, retire, null);
                    // Queued after the batch's own microtask, so it reads
                    // what the removals left.
                    Promise.resolve().then(() => {
                      __SetAttribute(list, 'data-retired', retired.join(','));
                    });
                  }, 0);
                };
                ",
            "app:///list.js",
        )
        .expect("the list protocol");
    runtime.commit_if_dirty();
    assert!(
        runtime
            .dispatch_content_visibility_changes(&mut js_runtime)
            .is_empty(),
        "building the revealed cells throws nothing",
    );
    assert!(runtime.run_due_timers(&mut js_runtime).is_empty());

    let tree = elements.tree();
    let list = tree
        .document_element()
        .children()
        .find(|node| node.attribute("id").as_deref() == Some("cells"))
        .expect("the list element");
    assert_eq!(
        list.attribute("data-placeholders").as_deref(),
        Some("4"),
        "every insertAction position has its placeholder"
    );
    assert_eq!(
        list.attribute("data-built-by-batch").as_deref(),
        Some("0"),
        "the batch builds no cell"
    );
    assert_eq!(
        list.attribute("data-built").as_deref(),
        Some("4"),
        "the delivery of the commit's state changes built every revealed cell"
    );
    assert_eq!(
        list.attribute("data-retired").as_deref(),
        Some("cell-1,cell-3"),
        "enqueueComponent is told the list and the sign of each cell removed"
    );
    let keys: Vec<_> = list
        .children()
        .map(|cell| (cell.tag_name(), cell.attribute("item-key")))
        .collect();
    let keys: Vec<_> = keys
        .iter()
        .map(|(tag, key)| (*tag, key.as_deref()))
        .collect();
    assert_eq!(
        keys,
        vec![
            (Some("list-item"), Some("cell-0")),
            (Some("list-item"), Some("cell-2")),
        ],
        "the i-th removal takes the child at `position - i`"
    );
}

#[test]
fn update_list_info_builds_the_run_the_relevance_region_covers() {
    const CELLS: usize = 400;
    const CELL_HEIGHT: f32 = 5.0;
    const PORT: f32 = 100.0;
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            &format!(
                r"
                globalThis.renderPage = function () {{
                  const page = __CreatePage('card', 0);
                  const list = __CreateList(0, null, null);
                  __SetID(list, 'cells');
                  __SetInlineStyles(list, 'width:100px;height:{PORT}px');
                  __AppendElement(page, list);
                  __SetAttribute(list, 'update-list-info', {{
                    insertAction: Array.from({{ length: {CELLS} }}, (_, position) => ({{ position }})),
                    removeAction: [],
                  }});
                  __UpdateListCallbacks(
                    list,
                    (element, id, index) => {{
                      const cell = __CreateElement('list-item', 0);
                      const row = __CreateView(0);
                      __SetInlineStyles(row, 'height:{CELL_HEIGHT}px');
                      __AppendElement(cell, row);
                      __AppendElement(element, cell);
                      return __GetElementUniqueID(cell);
                    }},
                    () => undefined,
                    null,
                  );
                }};
                "
            ),
            "app:///list.js",
        )
        .expect("the list protocol");
    let built = || {
        let tree = elements.tree();
        let list = tree
            .document_element()
            .children()
            .find(|node| node.attribute("id").as_deref() == Some("cells"))
            .expect("the list element");
        list.children()
            .filter(|cell| cell.children().next().is_some())
            .count()
    };
    let mut round = || {
        runtime.commit_if_dirty();
        assert!(
            runtime
                .dispatch_content_visibility_changes(&mut js_runtime)
                .is_empty(),
            "building the revealed cells throws nothing",
        );
        built()
    };
    let first = round();
    let second = round();
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "two small positive whole numbers"
    )]
    let covered = (2.0 * PORT / CELL_HEIGHT) as usize;
    assert!(
        first > 0 && first < covered,
        "the first delivery has no built sibling to count by, so it builds the \
         revealed placeholders alone: {first}"
    );
    assert!(
        second >= covered,
        "the second delivery builds the run the region covers, {covered} cells \
         of {CELL_HEIGHT}px over 0..={}: {second} (first delivery {first})",
        2.0 * PORT,
    );
    assert!(
        second < 2 * covered,
        "a run stops about where the region ends, not at the list's end: {second}"
    );
}

#[test]
fn a_frame_begun_before_the_reveals_are_delivered_builds_what_delivering_first_builds() {
    let built_cells = |tick_first: bool| {
        let (mut js_runtime, mut runtime, elements) = runtime();
        runtime
            .run_main_thread_script(
                &mut js_runtime,
                r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const list = __CreateList(0, null, null);
                  __SetID(list, 'cells');
                  __SetInlineStyles(list, 'width:100px;height:100px');
                  __AppendElement(page, list);
                  __SetAttribute(list, 'update-list-info', {
                    insertAction: Array.from({ length: 15 }, (_, position) => ({ position })),
                    removeAction: [],
                  });
                  __UpdateListCallbacks(
                    list,
                    (element) => {
                      const cell = __CreateElement('list-item', 0);
                      __SetInlineStyles(cell, 'height:60px');
                      __SetAttribute(cell, 'data-built', 'true');
                      __AppendElement(element, cell);
                      return __GetElementUniqueID(cell);
                    },
                    () => undefined,
                    null,
                  );
                };
                ",
                "app:///list.js",
            )
            .expect("the list protocol");
        runtime.commit_if_dirty();
        if tick_first {
            runtime.begin_frame(0.016);
            runtime.commit_if_dirty();
        }
        assert!(
            runtime
                .dispatch_content_visibility_changes(&mut js_runtime)
                .is_empty(),
            "building the revealed cells throws nothing",
        );
        runtime.commit_if_dirty();
        runtime.begin_frame(0.032);
        runtime.commit_if_dirty();
        let tree = elements.tree();
        let list = tree
            .document_element()
            .children()
            .find(|node| node.attribute("id").as_deref() == Some("cells"))
            .expect("the list element");
        list.children()
            .filter(|cell| cell.attribute("data-built").as_deref() == Some("true"))
            .count()
    };
    let delivered_first = built_cells(false);
    assert!(
        delivered_first < 15,
        "the boot commit reveals only the placeholders near the scrollport: {delivered_first}"
    );
    assert_eq!(
        built_cells(true),
        delivered_first,
        "a frame tick that lands before the reveals are delivered must not reveal \
         the placeholders the unbuilt ones collapsed onto"
    );
}

#[test]
fn empty_hydrated_list_item_keeps_its_own_size_without_snapping_to_estimate() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const list = __CreateList(0, null, null);
                  __SetID(list, 'cells');
                  __SetInlineStyles(list, 'width:100px;height:200px');
                  __AppendElement(page, list);
                  __SetAttribute(list, 'update-list-info', {
                    insertAction: [
                      { position: 0, 'item-key': 'sized-empty', 'estimated-main-axis-size-px': 80 },
                      { position: 1, 'item-key': 'bare-empty', 'estimated-main-axis-size-px': 80 },
                    ],
                    removeAction: [],
                  });
                  __UpdateListCallbacks(
                    list,
                    (element, _id, index) => {
                      const cell = __CreateElement('list-item', 0);
                      if (index === 0) {
                        __SetInlineStyles(cell, 'height:12px');
                      }
                      __AppendElement(element, cell);
                      return __GetElementUniqueID(cell);
                    },
                    () => undefined,
                    null,
                  );
                };
                ",
            "app:///empty-cells.js",
        )
        .expect("empty cell script");

    for _ in 0..3 {
        runtime.commit_if_dirty();
        assert!(
            runtime
                .dispatch_content_visibility_changes(&mut js_runtime)
                .is_empty()
        );
    }
    runtime.commit_if_dirty();

    let tree = elements.tree();
    let list = tree
        .document_element()
        .children()
        .find(|node| node.attribute("id").as_deref() == Some("cells"))
        .expect("the list element");
    let cells: Vec<_> = list.children().collect();
    assert_eq!(cells.len(), 2);
    for (index, expected_height) in [(0, 12.0), (1, 0.0)] {
        let cell = cells[index];
        assert!(
            cell.attribute("l-list-placeholder").is_none(),
            "hydrated cell {index} must not carry placeholder marker"
        );
        assert!(cell.children().next().is_none(), "cell {index} is empty");
        assert_eq!(
            tree.computed_style_text(cell.id(), "contain-intrinsic-height", false)
                .as_deref(),
            Some("auto none"),
            "empty hydrated cell {index} must not snap back to estimate or 100cqh"
        );
        let height = tree
            .rounded_layout(cell.id())
            .expect("cell laid out")
            .size
            .height;
        assert!(
            (height - expected_height).abs() < 0.1,
            "cell {index} height {height} != {expected_height}"
        );
    }
}

fn list_children(elements: &DocumentProbe, id: &str) -> Vec<terminus::link::NodeId> {
    let tree = elements.tree();
    tree.document_element()
        .children()
        .find(|node| node.attribute("id").as_deref() == Some(id))
        .expect("the list element")
        .children()
        .map(terminus::link::Node::id)
        .collect()
}

#[test]
fn create_placeholders_places_each_at_its_position_with_its_key() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                import { createPlaceholders } from 'bobcat-internal:host';
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const list = __CreateList(0, null, null);
                  __SetID(list, 'cells');
                  __AppendElement(page, list);
                  for (const key of ['a', 'b']) {
                    const cell = __CreateElement('list-item', 0);
                    __SetAttribute(cell, 'item-key', key);
                    __AppendElement(list, cell);
                  }
                  const listId = __GetElementUniqueID(list);
                  const nonList = __CreateView(0);
                  __AppendElement(page, nonList);
                  const nonListId = __GetElementUniqueID(nonList);
                  const positions = new Float64Array([0, 2, 99, 1.5]).buffer;
                  for (const refused of [
                    () => createPlaceholders(nonListId, new Float64Array([0]).buffer, 'k0'),
                    () => createPlaceholders(listId, positions, 'k0', null, 'k2'),
                    () => createPlaceholders(listId, positions, 'k0', null, 7, undefined),
                    () => createPlaceholders(listId, new ArrayBuffer(12), null),
                  ]) {
                    try {
                      refused();
                    } catch {
                      continue;
                    }
                    throw new Error('a malformed batch was accepted');
                  }
                  const ids = new Float64Array(
                    createPlaceholders(listId, positions, 'k0', null, 'k2', undefined),
                  );
                  __SetAttribute(list, 'data-created', Array.from(ids).join(','));
                };
                ",
            "app:///placeholders.js",
        )
        .expect("the placeholder batch");

    let children = list_children(&elements, "cells");
    let tree = elements.tree();
    let described: Vec<_> = children
        .iter()
        .map(|&child| {
            let node = tree.get(child).expect("a live child");
            (
                node.attribute("l-list-placeholder")
                    .map(std::borrow::Cow::into_owned),
                node.attribute("item-key").map(std::borrow::Cow::into_owned),
            )
        })
        .collect();
    let placeholder = |key: Option<&str>| (Some(String::new()), key.map(str::to_owned));
    let cell = |key: &str| (None, Some(key.to_owned()));
    assert_eq!(
        described,
        vec![
            placeholder(Some("k0")),
            cell("a"),
            placeholder(None),
            cell("b"),
            placeholder(Some("k2")),
            placeholder(None),
        ],
        "each position is an index into the children the placeholders before it left, \
         and one that is no index appends"
    );
    let list = tree
        .document_element()
        .children()
        .find(|node| node.attribute("id").as_deref() == Some("cells"))
        .expect("the list element");
    let created: Vec<_> = [0, 2, 4, 5]
        .iter()
        .map(|&at| packed_node_id(children[at]).to_string())
        .collect();
    assert_eq!(
        list.attribute("data-created").as_deref(),
        Some(created.join(",").as_str()),
        "the answer names the placeholders in the batch's order, and the refused batches \
         created none"
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one batch, two reveals and one removal batch"
)]
fn a_list_frees_the_placeholders_no_handle_names_without_owing_a_collection() {
    const CELLS: usize = 400;
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            &format!(
                r"
                globalThis.renderPage = function () {{
                  const page = __CreatePage('card', 0);
                  const list = __CreateList(0, null, null);
                  __SetID(list, 'cells');
                  __SetInlineStyles(list, 'width:100px;height:100px');
                  __AppendElement(page, list);
                  const file = () => __UpdateListCallbacks(
                    list,
                    (element) => {{
                      const cell = __CreateElement('list-item', 0);
                      const row = __CreateView(0);
                      __SetInlineStyles(row, 'height:5px');
                      __AppendElement(cell, row);
                      __AppendElement(element, cell);
                      return __GetElementUniqueID(cell);
                    }},
                    () => undefined,
                    null,
                  );
                  __SetAttribute(list, 'update-list-info', {{
                    insertAction: Array.from({{ length: {CELLS} }}, (_, position) => ({{ position }})),
                    removeAction: [],
                  }});
                  file();
                  globalThis.clear = () => {{
                    __SetAttribute(list, 'update-list-info', {{
                      insertAction: [],
                      removeAction: Array.from({{ length: {CELLS} }}, (_, position) => position),
                    }});
                    file();
                  }};
                }};
                "
            ),
            "app:///list.js",
        )
        .expect("the list protocol");
    let placeholders = list_children(&elements, "cells");
    assert_eq!(placeholders.len(), CELLS);
    assert_eq!(runtime.slot.borrow().removals, 0);

    let mut round = || {
        runtime.commit_if_dirty();
        assert!(
            runtime
                .dispatch_content_visibility_changes(&mut js_runtime)
                .is_empty(),
            "building the revealed cells throws nothing",
        );
        let children = list_children(&elements, "cells");
        let tree = elements.tree();
        let (freed, handed): (Vec<_>, Vec<_>) = placeholders
            .iter()
            .copied()
            .filter(|placeholder| !children.contains(placeholder))
            .partition(|&placeholder| tree.get(placeholder).is_none());
        (children, freed.len(), handed.len())
    };
    let (_, freed, handed) = round();
    assert!(
        freed == 0 && handed > 0,
        "the first delivery builds each revealed placeholder alone, and a dispatch hands \
         each to script: {freed} freed, {handed} replaced with a handle"
    );
    let (children, freed, handed) = round();
    assert!(
        freed > handed,
        "the run built around a revealed placeholder frees the placeholders it replaced \
         that no handle names: {freed} freed, {handed} replaced with a handle"
    );
    assert_eq!(
        runtime.slot.borrow().removals as usize,
        handed,
        "only a placeholder a dispatch was handed is left for a collection"
    );

    let built = children.len() - children.iter().filter(|c| placeholders.contains(c)).count();
    let removals = runtime.slot.borrow().removals as usize;
    runtime
        .evaluate_module(
            &mut js_runtime,
            "globalThis.clear();",
            "app:///clear.js",
            "clearing",
        )
        .expect("the removal batch");
    assert_eq!(list_children(&elements, "cells"), Vec::new());
    {
        let tree = elements.tree();
        for placeholder in children.iter().filter(|c| placeholders.contains(c)) {
            assert!(
                tree.get(*placeholder).is_none(),
                "a removed placeholder no handle names is freed at once"
            );
        }
    }
    assert_eq!(
        runtime.slot.borrow().removals as usize - removals,
        built,
        "the removed cells alone owe a collection"
    );
}

#[test]
fn a_list_whose_component_at_index_answers_no_number_reveals_past_its_first_region() {
    const CELLS: usize = 400;
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            &format!(
                r"
                globalThis.renderPage = function () {{
                  const page = __CreatePage('card', 0);
                  const list = __CreateList(0, null, null);
                  __SetID(list, 'cells');
                  __SetInlineStyles(list, 'width:100px;height:100px');
                  __AppendElement(page, list);
                  __SetAttribute(list, 'update-list-info', {{
                    insertAction: Array.from({{ length: {CELLS} }}, (_, position) => ({{ position }})),
                    removeAction: [],
                  }});
                  const asked = [];
                  __UpdateListCallbacks(list, (element, id, index) => {{
                    asked.push(index);
                    __SetAttribute(element, 'data-asked', asked.join(','));
                  }}, () => undefined, null);
                }};
                "
            ),
            "app:///unanswered-list.js",
        )
        .expect("the list protocol");
    let placeholders = list_children(&elements, "cells");
    assert_eq!(placeholders.len(), CELLS);
    let list_attribute = |name: &str| {
        elements
            .tree()
            .document_element()
            .children()
            .find(|node| node.attribute("id").as_deref() == Some("cells"))
            .expect("the list element")
            .attribute(name)
            .map(std::borrow::Cow::into_owned)
    };
    assert_eq!(list_attribute("l-list-unanswered"), None);

    runtime.commit_if_dirty();
    assert!(
        runtime
            .dispatch_content_visibility_changes(&mut js_runtime)
            .is_empty(),
        "an answer that is no number throws nothing",
    );
    let asked: Vec<usize> = list_attribute("data-asked")
        .expect("componentAtIndex was asked for the revealed placeholders")
        .split(',')
        .map(|index| index.parse().expect("an index"))
        .collect();
    assert_eq!(
        asked,
        (0..asked.len()).collect::<Vec<_>>(),
        "the first commit reveals the placeholders the region holds at their estimates"
    );
    assert_eq!(
        list_attribute("l-list-unanswered").as_deref(),
        Some(""),
        "the list is marked"
    );
    assert_eq!(list_children(&elements, "cells"), placeholders);

    runtime.commit_if_dirty();
    let revealed: Vec<usize> = elements
        .tree()
        .take_content_visibility_changes()
        .into_iter()
        .filter(|change| !change.skipped)
        .map(|change| {
            placeholders
                .iter()
                .position(|&placeholder| placeholder == change.node)
                .expect("only placeholders change")
        })
        .collect();
    assert!(
        revealed.len() > asked.len(),
        "under the mark each revealed placeholder lays out at 0, so the placeholders after it \
         enter the region, pass after pass: {revealed:?} after {asked:?}"
    );
    assert_eq!(
        revealed,
        (asked.len()..asked.len() + revealed.len()).collect::<Vec<_>>()
    );
    let tree = elements.tree();
    for &index in &asked {
        assert_eq!(
            tree.rounded_layout(placeholders[index])
                .expect("a laid out placeholder")
                .size
                .height,
            0.0,
            "placeholder {index}, revealed by the first commit, collapses in the next"
        );
    }
}

#[test]
fn collecting_a_list_s_handle_frees_the_placeholders_no_handle_names() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  let list = __CreateList(0, null, null);
                  __SetID(list, 'cells');
                  __AppendElement(page, list);
                  __SetAttribute(list, 'update-list-info', {
                    insertAction: [{ position: 0 }, { position: 1 }, { position: 2 }],
                    removeAction: [],
                  });
                  __UpdateListCallbacks(list, () => undefined, () => undefined, null);
                  globalThis.unmount = () => {
                    __RemoveElement(page, list);
                    list = undefined;
                  };
                };
                ",
            "app:///list-drop.js",
        )
        .expect("the list protocol");
    let placeholders = list_children(&elements, "cells");
    assert_eq!(placeholders.len(), 3);
    let list = elements
        .tree()
        .get(placeholders[0])
        .and_then(terminus::link::Node::parent_id)
        .expect("the list");

    runtime
        .evaluate_module(
            &mut js_runtime,
            "globalThis.unmount();",
            "app:///unmount.js",
            "unmounting",
        )
        .expect("the unmount");
    runtime
        .collect_garbage(&mut js_runtime)
        .expect("collection");
    runtime
        .collect_garbage(&mut js_runtime)
        .expect("collection");
    let tree = elements.tree();
    assert!(tree.get(list).is_none(), "the list's handle was collected");
    for placeholder in placeholders {
        assert!(
            tree.get(placeholder).is_none(),
            "a placeholder no handle names goes with its list"
        );
    }
}

#[test]
fn drop_element_frees_the_placeholders_it_names_under_a_nested_page() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                import { createElement, dropElement, framePage, insertBefore } from 'bobcat-internal:host';
                __CreatePage();
                const frame = createElement('frame');
                const page = framePage(frame);
                const placeholder = createElement('list-item');
                insertBefore(page, placeholder, null);
                dropElement(page, new Float64Array([placeholder]).buffer);
                for (const id of [page, placeholder]) {
                  let refused;
                  try {
                    dropElement(id);
                  } catch (error) {
                    refused = error.message;
                  }
                  if (!refused?.includes('stale element id')) {
                    throw new Error(`element ${id} is still live: ${refused}`);
                  }
                }
                dropElement(frame);
                ",
            "app:///nested-page-drop.js",
        )
        .expect("the nested page of a detached frame and its placeholder are freed");
}

#[test]
fn release_element_frees_only_a_placeholder_with_no_element_children() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                import {
                  createElement, dropElement, insertBefore, releaseElement, setAttribute,
                } from 'bobcat-internal:host';
                __CreatePage();
                const placeholder = () => {
                  const item = createElement('list-item');
                  setAttribute(item, 'l-list-placeholder', '');
                  return item;
                };
                const holding = placeholder();
                insertBefore(holding, createElement('view'), null);
                const cell = createElement('list-item');
                const view = createElement('view');
                setAttribute(view, 'l-list-placeholder', '');
                const outcome = (id) => {
                  try {
                    releaseElement(id);
                    return 'released';
                  } catch (error) {
                    return error.message;
                  }
                };
                for (const id of [holding, cell, view]) {
                  const refused = outcome(id);
                  if (!refused.includes('with no element children')) {
                    throw new Error(`element ${id}: ${refused}`);
                  }
                  dropElement(id);
                }
                const empty = placeholder();
                if (outcome(empty) !== 'released') throw new Error('an empty placeholder stayed');
                if (!outcome(empty).includes('stale element id')) {
                  throw new Error('a released placeholder is still live');
                }
                ",
            "app:///release-element.js",
        )
        .expect("releaseElement frees an empty placeholder and refuses every other element");
}

#[test]
fn a_unique_id_query_finds_a_placeholder_and_nothing_for_an_id_the_host_refuses() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  globalThis.list = __CreateList(0, null, null);
                  __AppendElement(page, list);
                  __SetAttribute(list, 'update-list-info', {
                    insertAction: [{ position: 0 }],
                    removeAction: [],
                  });
                  __UpdateListCallbacks(list, () => undefined, () => undefined, null);
                };
                ",
            "app:///list.js",
        )
        .expect("the list protocol");
    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { childElementIds } from 'bobcat-internal:host';
                import { __BobcatQueryNodes, __GetElementUniqueID } from 'bobcat:element';
                const query = (identifier) => __BobcatQueryNodes({
                  bobcat: 'runtime', method: 'nodeQuery', operation: 'invoke',
                  token: {
                    type: 2, identifier, component_id: '', first_only: true,
                    root_unique_id: undefined,
                  },
                  params: { method: 'boundingClientRect', params: {} },
                });
                for (const identifier of ['-1', String(2 ** 32), String(2 ** 60)]) {
                  const answer = query(identifier);
                  if (answer.code !== 2) {
                    throw new Error(`${identifier}: ${JSON.stringify(answer)}`);
                  }
                }
                const [placeholder] = new Float64Array(
                  childElementIds(__GetElementUniqueID(globalThis.list)),
                );
                const found = query(String(placeholder));
                if (found.code !== 0) throw new Error(`the placeholder: ${JSON.stringify(found)}`);
                ",
            "app:///unique-id-query.js",
            "querying by unique id",
        )
        .expect("a query by unique id answers code 2 for an id that names no node");
}

#[test]
fn a_timeout_runs_once_with_the_arguments_it_was_given() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.fired = [];
                globalThis.renderPage = function () {
                  __CreatePage('card', 0);
                  const handle = setTimeout((a, b) => fired.push(a + b), 0, 'x', 'y');
                  if (!handle) throw new Error('a timer id must survive a truth test');
                };
                ",
            "app:///timeout.js",
        )
        .expect("main-thread script");

    assert!(
        runtime.run_due_timers(&mut js_runtime).is_empty(),
        "the callback returned"
    );
    assert!(runtime.run_due_timers(&mut js_runtime).is_empty());
    assert_eq!(runtime.next_timer_deadline(), None);

    runtime
        .evaluate_module(
            &mut js_runtime,
            "if (fired.join('|') !== 'xy') throw new Error(fired.join('|'));",
            "app:///verify.js",
            "verifying",
        )
        .expect("verification");
}

#[test]
fn a_cleared_timeout_never_runs() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.fired = [];
                globalThis.renderPage = function () {
                  __CreatePage('card', 0);
                  clearTimeout(setTimeout(() => fired.push('no'), 0));
                };
                ",
            "app:///cleared.js",
        )
        .expect("main-thread script");

    assert_eq!(runtime.next_timer_deadline(), None, "nothing stays armed");
    assert!(runtime.run_due_timers(&mut js_runtime).is_empty());

    runtime
        .evaluate_module(
            &mut js_runtime,
            "if (fired.length !== 0) throw new Error(fired.join('|'));",
            "app:///verify.js",
            "verifying",
        )
        .expect("verification");
}

#[test]
fn an_interval_runs_every_round_until_its_own_callback_clears_it() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.ticks = 0;
                globalThis.renderPage = function () {
                  __CreatePage('card', 0);
                  const handle = setInterval(() => {
                    ticks += 1;
                    if (ticks === 3) {
                      clearInterval(handle);
                    }
                  }, 0);
                };
                ",
            "app:///interval.js",
        )
        .expect("main-thread script");

    for _ in 0..6 {
        assert!(runtime.run_due_timers(&mut js_runtime).is_empty());
    }

    runtime
        .evaluate_module(
            &mut js_runtime,
            "if (ticks !== 3) throw new Error(String(ticks));",
            "app:///verify.js",
            "verifying",
        )
        .expect("verification");
    assert_eq!(runtime.next_timer_deadline(), None);
}

#[test]
fn a_timer_cleared_by_an_earlier_one_in_the_same_round_does_not_run() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.fired = [];
                globalThis.victim = 0;
                globalThis.renderPage = function () {
                  __CreatePage('card', 0);
                  // Armed first, so it runs first: ids are handed out in
                  // arming order and that is the order they come due in.
                  setTimeout(() => clearTimeout(victim), 0);
                  victim = setTimeout(() => fired.push('victim'), 0);
                };
                ",
            "app:///same-round.js",
        )
        .expect("main-thread script");

    assert!(runtime.run_due_timers(&mut js_runtime).is_empty());

    runtime
        .evaluate_module(
            &mut js_runtime,
            "if (fired.length !== 0) throw new Error(fired.join('|'));",
            "app:///verify.js",
            "verifying",
        )
        .expect("verification");
}

#[test]
fn a_timer_that_throws_is_reported_and_the_next_one_still_runs() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.fired = [];
                globalThis.renderPage = function () {
                  __CreatePage('card', 0);
                  setTimeout(() => { throw new Error('boom'); }, 0);
                  setTimeout(() => fired.push('after'), 0);
                };
                ",
            "app:///throwing.js",
        )
        .expect("main-thread script");

    let failures = runtime.run_due_timers(&mut js_runtime);
    assert_eq!(failures.len(), 1, "one callback threw");
    assert!(failures[0].to_string().contains("boom"), "{}", failures[0]);

    runtime
        .evaluate_module(
            &mut js_runtime,
            "if (fired.join('|') !== 'after') throw new Error(fired.join('|'));",
            "app:///verify.js",
            "verifying",
        )
        .expect("verification");
}

#[test]
fn a_timer_callback_mutates_the_document_the_realm_shares() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const view = __CreateView(0);
                  __AppendElement(page, view);
                  globalThis.held = [page, view];
                  setTimeout(() => __SetAttribute(view, 'ticked', 'yes'), 0);
                };
                ",
            "app:///mutating-timer.js",
        )
        .expect("main-thread script");

    assert!(runtime.run_due_timers(&mut js_runtime).is_empty());

    assert_eq!(
        elements
            .tree()
            .get(node_id(3))
            .expect("the view is live")
            .attribute("ticked")
            .as_deref(),
        Some("yes")
    );
}

#[test]
fn a_chain_of_zero_delay_timers_starts_waiting_once_it_nests_deeply() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.depth = 0;
                globalThis.renderPage = function () {
                  __CreatePage('card', 0);
                  const tick = () => {
                    depth += 1;
                    setTimeout(tick, 0);
                  };
                  setTimeout(tick, 0);
                };
                ",
            "app:///nested.js",
        )
        .expect("main-thread script");

    for level in 1..=5 {
        assert!(runtime.run_due_timers(&mut js_runtime).is_empty());
        let armed = ClockInstant::now();
        let deadline = runtime.next_timer_deadline().expect("the chain goes on");
        assert!(deadline <= armed, "level {level} still asks for no delay");
    }

    let before = ClockInstant::now();
    assert!(runtime.run_due_timers(&mut js_runtime).is_empty());
    let deadline = runtime.next_timer_deadline().expect("the chain goes on");
    assert!(deadline > before, "the sixth link waits");
}

fn preload_url(far: &mut PublishedNames) -> String {
    loop {
        match far.0.notices.try_recv().unwrap() {
            ViewNotice::PreloadSource(crate::resource::SourceRequest::StyleSheet(url)) => {
                return url;
            }
            ViewNotice::RequestSource { .. } => panic!("preload must not request a response"),
            _ => {}
        }
    }
}

fn requested_module(
    notices: &mut mpsc::UnboundedReceiver<ViewNotice>,
) -> (String, crate::resource::SourceCompletion) {
    use crate::link::block_on_deadline;
    let deadline = ClockInstant::now() + std::time::Duration::from_secs(10);
    loop {
        if let ViewNotice::RequestSource {
            request,
            completion,
        } = block_on_deadline(notices.recv(), deadline)
            .flatten()
            .unwrap()
        {
            let crate::resource::SourceRequest::Module(url) = request else {
                panic!("expected a module");
            };
            return (url, completion);
        }
    }
}

fn module_source(source: &str, url: &str) -> crate::resource::LoadedSource {
    crate::resource::LoadedSource::Module {
        source: source.into(),
        url: url.to_owned(),
    }
}

#[test]
fn require_waits_for_its_own_request_and_resolves_against_the_response_url() {
    let (mut js, mut runtime, _elements, far) = runtime_over_watching_names(ingredients());
    let mut notices = far.0.notices;
    let host = std::thread::spawn(move || {
        for (expected, response, source) in [
            (
                "app:///lib/answer.cjs",
                "https://cdn.test/lib/answer.cjs",
                "exports.answer = require('./deep.cjs').answer + 1;\nexports.dir = __dirname;",
            ),
            (
                "https://cdn.test/lib/deep.cjs",
                "https://cdn.test/lib/deep.cjs",
                "exports.answer = 41;",
            ),
            (
                "app:///config.json",
                "app:///config.json",
                r#"{"name": "card"}"#,
            ),
        ] {
            let (url, completion) = requested_module(&mut notices);
            assert_eq!(url, expected);
            completion.complete(Ok(module_source(source, response)));
        }
    });
    runtime
        .evaluate_module(
            &mut js,
            r"
        import { createRequire } from 'bobcat:module';
        const require = createRequire(import.meta.url);
        let jobRan = false;
        Promise.resolve().then(() => { jobRan = true; });
        const lib = require('./lib/answer.cjs');
        if (lib.answer !== 42) throw Error('answer ' + lib.answer);
        if (lib.dir !== 'https://cdn.test/lib/') throw Error('dirname ' + lib.dir);
        if (jobRan) throw Error('require ran JS jobs while waiting');
        const config = require('./config.json');
        if (config.name !== 'card') throw Error('config ' + JSON.stringify(config));
        if (require.resolve('./config.json') !== 'app:///config.json') throw Error('resolve');
        if (require.cache['app:///config.json'].exports !== config) throw Error('cache');
    ",
            "app:///require.js",
            "requiring through the host",
        )
        .unwrap();
    host.join().unwrap();
}

#[test]
fn a_require_that_cannot_load_throws_and_leaves_the_realm_usable() {
    for outcome in ["failure", "dropped", "cancelled"] {
        let (mut js, mut runtime, _elements, far) = runtime_over_watching_names(ingredients());
        let token = far.0.token.clone();
        let mut notices = far.0.notices;
        let host = std::thread::spawn(move || {
            let (url, completion) = requested_module(&mut notices);
            assert_eq!(url, "app:///missing.cjs");
            match outcome {
                "failure" => completion.complete(Err(crate::resource::unanswered_source().into())),
                "dropped" => drop(completion),
                "cancelled" => {
                    token.cancel();
                    return Some(completion);
                }
                _ => unreachable!(),
            }
            None
        });
        runtime
            .evaluate_module(
                &mut js,
                r"
            import { createRequire } from 'bobcat:module';
            const require = createRequire(import.meta.url);
            let message = '';
            try { require('./missing.cjs'); }
            catch (error) { message = String(error); }
            if (!message.includes('app:///missing.cjs')) throw Error('lost the URL: ' + message);
            globalThis.caught = message;
        ",
                "app:///missing.js",
                "a require nobody answers",
            )
            .unwrap();
        if let Some(completion) = host.join().unwrap() {
            assert!(completion.is_cancelled());
        }
        runtime
            .evaluate_module(
                &mut js,
                "if (typeof globalThis.caught !== 'string') throw Error('the realm is broken');",
                "app:///after.js",
                "the realm after a failed require",
            )
            .unwrap();
    }
}

#[test]
fn a_sync_load_resolves_against_the_views_base() {
    let (mut js, mut runtime, _elements, far) = runtime_over_watching_names(ingredients());
    let mut notices = far.0.notices;
    let host = std::thread::spawn(move || {
        for (expected, source) in [
            ("app:///lazy.bundle/x.js", "module.exports = 'x';"),
            ("app:///lazy.bundle/y.js", "module.exports = 'y';"),
        ] {
            let (url, completion) = requested_module(&mut notices);
            assert_eq!(url, expected);
            completion.complete(Ok(module_source(source, &url)));
        }
    });
    runtime
        .evaluate_module(
            &mut js,
            r"
        import { lynx } from 'bobcat:runtime';
        const rooted = lynx.loadScript('x', {bundleName: '/lazy.bundle'});
        const relative = lynx.loadScript('y', {bundleName: 'lazy.bundle'});
        if (rooted !== 'x' || relative !== 'y') throw Error(`${rooted} ${relative}`);
    ",
            "app:///nested/load.js",
            "loading sections through the host",
        )
        .unwrap();
    host.join().unwrap();
}

#[test]
fn an_mts_realms_lynx_requires_no_module_either_way() {
    let (mut js, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js,
            r"
        for (const name of ['requireModule', 'requireModuleAsync'])
            if (typeof lynx[name] !== 'undefined') throw Error(name + ' is a BTS member');
        if (typeof lynx.loadScript !== 'function' || typeof lynx.fetchBundle !== 'function')
            throw Error('the members MTS does have are missing');
        ",
            "app:///no-require-module.js",
        )
        .unwrap();
}

#[test]
fn a_sync_load_that_does_not_resolve_throws_without_a_request() {
    let (mut js, mut runtime, _elements, far) = runtime_over_watching_names(ingredients());
    let mut notices = far.0.notices;
    let (finished, mut finish) = tokio::sync::oneshot::channel::<()>();
    let host = std::thread::spawn(move || {
        let deadline = ClockInstant::now() + std::time::Duration::from_secs(10);
        let mut requested = Vec::new();
        loop {
            let notice = crate::link::block_on_deadline(
                async {
                    tokio::select! {
                        notice = notices.recv() => notice,
                        _ = &mut finish => None,
                    }
                },
                deadline,
            )
            .flatten();
            match notice {
                Some(ViewNotice::RequestSource { request, .. }) => requested.push(request),
                Some(_) => {}
                None => break requested,
            }
        }
    });
    runtime
        .evaluate_module(
            &mut js,
            r"
        import { lynx } from 'bobcat:runtime';
        let failure;
        try { lynx.loadScript('x', {bundleName: 'http://['}); } catch (error) { failure = error; }
        if (failure?.name !== 'Error' || !failure.message.includes('http://[/x.js'))
            throw Error(`${failure}`);
    ",
            "app:///nested/load.js",
            "loading a section whose URL does not resolve",
        )
        .unwrap();
    drop(finished);
    let requested = host.join().unwrap();
    assert!(
        requested.is_empty(),
        "an unresolvable URL reached the host: {requested:?}"
    );
}

#[test]
fn a_fetch_reaches_the_fetcher_as_the_realm_wrote_it() {
    let (mut js, mut runtime, _elements, mut far) = runtime_over_watching_names(ingredients());
    runtime
        .evaluate_module(
            &mut js,
            r"
        import { lynx } from 'bobcat:runtime';
        globalThis.handle = lynx.fetchBundle('/lazy.bundle');
    ",
            "app:///nested/fetch.js",
            "fetching a container",
        )
        .unwrap();
    let url = loop {
        match far.0.notices.try_recv().expect("the fetch was requested") {
            ViewNotice::RequestSource {
                request: crate::resource::SourceRequest::Fetch { url, .. },
                ..
            } => break url,
            ViewNotice::RequestSource { request, .. } => panic!("expected a fetch: {request:?}"),
            _ => {}
        }
    };
    assert_eq!(url, "/lazy.bundle");
}

#[test]
fn an_engine_name_nothing_answers_fails_in_the_realm_without_a_request() {
    let (mut js, mut runtime, _elements, mut far) = runtime_over_watching_names(ingredients());
    runtime
        .evaluate_module(
            &mut js,
            r"
        import { createRequire } from 'bobcat:module';
        const expected = [
            ['bobcat:nope', 'bobcat:nope'],
            ['bobcat-internal:nope', 'bobcat-internal:nope'],
            ['bobcat:worker', 'bobcat-internal:worker'],
            ['bobcat:bts', 'bobcat-internal:worker'],
        ];
        for (const [specifier, named] of expected) {
            let failure;
            try { await import(specifier); } catch (error) { failure = error; }
            if (!(failure instanceof ReferenceError) || !failure.message.includes(`'${named}'`))
                throw Error(`${specifier}: ${failure}`);
        }
        let failure;
        try { createRequire(import.meta.url)('bobcat:nope'); } catch (error) { failure = error; }
        if (!(failure instanceof ReferenceError) || !failure.message.includes(`'bobcat:nope'`))
            throw Error(`require: ${failure}`);
        await import('bobcat:lynx-modules');
        await import('bobcat:selector-query');
        await import('bobcat:global-event-emitter');
        globalThis.finished = true;
    ",
            "app:///engine-names.js",
            "importing engine names",
        )
        .unwrap();
    runtime
        .evaluate_module(
            &mut js,
            "if (globalThis.finished !== true) throw Error('the imports never settled');",
            "app:///after.js",
            "the realm after the imports",
        )
        .unwrap();
    assert_eq!(runtime.take_module_request(), None);
    while let Ok(notice) = far.0.notices.try_recv() {
        assert!(
            !matches!(notice, ViewNotice::RequestSource { .. }),
            "an engine name reached the host"
        );
    }
}

#[test]
fn an_mts_realm_declares_these_host_members() {
    let expected = crate::canvas::host_members_with_canvas(
        &[&MTS_HOST_MEMBERS[..], &[crate::canvas::DOCUMENT_MEMBER]].concat(),
    );
    let native_modules = "invokeNativeModule";
    let (mut js, mut runtime, _elements) = runtime();
    runtime
        .evaluate_module(
            &mut js,
            &format!(
                r"
        const members = Object.keys(await import('bobcat-internal:host')).join(',');
        if (members !== '{expected}') throw Error(members);
        const native = Object.keys(await import('bobcat-internal:native-modules')).join(',');
        if (native !== '{native_modules}') throw Error(native);
        globalThis.finished = true;
    "
            ),
            "app:///members.js",
            "reading the host members",
        )
        .unwrap();
    runtime
        .evaluate_module(
            &mut js,
            "if (globalThis.finished !== true) throw Error('the import never settled');",
            "app:///after.js",
            "the realm after the import",
        )
        .unwrap();
}

#[test]
fn a_frame_realm_declares_the_page_members() {
    let expected = crate::canvas::host_members_with_canvas(
        &[&MTS_HOST_MEMBERS[..], &[crate::canvas::DOCUMENT_MEMBER]].concat(),
    );
    let (mut js, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js,
            &format!(
                r"
        const members = await new Promise(resolve => new ShadowRealm().evaluate(`report => {{
            import('bobcat-internal:host').then(H => report(Object.keys(H).join(',')));
        }}`)(resolve));
        if (members !== '{expected}') throw Error(members);
    "
            ),
            "app:///frame-members.js",
        )
        .unwrap();
}

const MTS_HOST_MEMBERS: [&str; 78] = [
    "adoptStyleSheet",
    "animateElement",
    "attributeNames",
    "bindPipelineTimingFlag",
    "callElementMethod",
    "cancelAnimation",
    "childElementIds",
    "childIndex",
    "clearTimer",
    "closeRealm",
    "connectBackground",
    "createDocument",
    "createElement",
    "createIntersectionObserver",
    "createPage",
    "createPlaceholders",
    "createRawText",
    "createWorker",
    "dispatchEvent",
    "dropElement",
    "dropIntersectionObserver",
    "fetchResource",
    "finishAnimation",
    "flushElementTree",
    "framePage",
    "generatePipelineId",
    "getAttribute",
    "getComputedStyleMap",
    "globalProps",
    "hasStyleSheet",
    "initData",
    "initialProcessor",
    "insertBefore",
    "listenerClosed",
    "listenerErrorStop",
    "listenerOpened",
    "loadModuleSync",
    "logScriptMessage",
    "markLoadTiming",
    "markPipelineTiming",
    "nativeModuleTable",
    "observeIntersection",
    "onPipelineStart",
    "openNativePipeline",
    "parentNode",
    "pauseAnimation",
    "playAnimation",
    "preloadStyleSheet",
    "queryElementIds",
    "releaseAnimation",
    "releaseElement",
    "removeAttribute",
    "removeElement",
    "replaceElement",
    "replaceElements",
    "reportScriptError",
    "requestModule",
    "requestScriptFrame",
    "resetFrame",
    "resolveModuleUrl",
    "resolveUrl",
    "scrollRelevanceSpan",
    "sendWorkerMessage",
    "setAttribute",
    "setCssIds",
    "setInlineStyleProperty",
    "setInlineStyles",
    "setTimer",
    "settleFuture",
    "supportsStyleProperty",
    "swapElement",
    "switchExposure",
    "tagName",
    "takeFuture",
    "terminateWorker",
    "testFuture",
    "timelineMilliseconds",
    "waitFuture",
];

fn first_card_element(elements: &DocumentProbe) -> terminus::link::NodeId {
    elements
        .tree()
        .document_element()
        .first_child()
        .expect("the card rendered its element")
        .id()
}

fn exposure_observer(
    elements: &DocumentProbe,
    node: terminus::link::NodeId,
) -> Option<terminus::link::IntersectionObserverId> {
    elements.slot.borrow().exposure.observer_of(node)
}

#[test]
fn an_rpx_exposure_margin_resolves_against_the_viewport_width() {
    let (mut js, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js,
            r"
        globalThis.renderPage = function () {
          const view = __CreateView(0);
          __AppendElement(__CreatePage('card', 0), view);
          __SetAttribute(view, 'exposure-screen-margin-top', '20rpx');
          __SetAttribute(view, 'exposure-id', 'card');
          globalThis.record = () => {};
          __AddEventListener(view, 'bobcat:exposure', record, {});
          globalThis.view = view;
        };
        ",
            "app:///exposure-rpx.js",
        )
        .expect("main-thread script");
    let view = first_card_element(&elements);
    let observer =
        exposure_observer(&elements, view).expect("the record listener registers the element");
    assert_eq!(
        elements
            .tree()
            .intersection_observer(observer)
            .target_margin()
            .bottom,
        terminus::link::MarginLength::Px(20.0 * 393.0 / 750.0),
    );

    runtime
        .evaluate_module(
            &mut js,
            r"
        import { __SetAttribute } from 'bobcat:element';
        __SetAttribute(globalThis.view, 'exposure-id', null);
        ",
            "app:///exposure-remove.js",
            "removing the exposure id",
        )
        .expect("removing the attribute");
    let rearmed = exposure_observer(&elements, view).expect("the listener keeps it registered");
    assert_eq!(
        rearmed, observer,
        "the attribute write re-armed it on the observer of its options, which it did not change"
    );
    runtime
        .evaluate_module(
            &mut js,
            r"
        import { __RemoveEventListener } from 'bobcat:element';
        __RemoveEventListener(globalThis.view, 'bobcat:exposure', globalThis.record, {});
        ",
            "app:///exposure-unlisten.js",
            "removing the record listener",
        )
        .expect("removing the listener");
    assert_eq!(exposure_observer(&elements, view), None);
}

#[test]
fn the_listener_members_register_exposure_and_switch_exposure_switches_detection() {
    let (mut js, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js,
            r"
        globalThis.renderPage = function () {
          globalThis.view = __CreateView(0);
          __AppendElement(__CreatePage('card', 0), globalThis.view);
        };
        ",
            "app:///exposure-members.js",
        )
        .expect("main-thread script");
    let view = first_card_element(&elements);
    let mut run = |source: &str| {
        runtime
            .evaluate_module(
                &mut js,
                &format!(
                    r"
            import {{ listenerClosed, listenerOpened, switchExposure }} from 'bobcat-internal:host';
            import {{ __GetElementUniqueID }} from 'bobcat:element';
            const view = __GetElementUniqueID(globalThis.view);
            {source}
            "
                ),
                "app:///exposure-call.js",
                "calling an exposure member",
            )
            .expect("the exposure member call");
    };
    assert_eq!(exposure_observer(&elements, view), None);

    run("listenerOpened(view, 'uiappear', 1);");
    assert_eq!(
        exposure_observer(&elements, view),
        None,
        "an element event's row alone registers nothing",
    );
    run("listenerOpened(view, 'bobcat:exposure', 1);");
    let first =
        exposure_observer(&elements, view).expect("the record listener registers the element");
    run(r"
        listenerOpened(view, 'bobcat:exposure', 5);
        listenerOpened(view, 'uiappear', 5);
        listenerOpened(view, 'uidisappear', 2);
    ");
    assert_eq!(exposure_observer(&elements, view), Some(first));
    run(r"
        listenerClosed(view, 'uidisappear');
        if (switchExposure(0, 1, new ArrayBuffer(0)) !== 0) throw Error('an empty list stops nothing');
        if (switchExposure(1, 0, new Float64Array([view]).buffer) !== 0) throw Error('a resume queues nothing');
    ");
    assert_eq!(exposure_observer(&elements, view), Some(first));
    run(
        "if (switchExposure(0, 1, new Float64Array([view]).buffer) !== 0) throw Error('nothing was exposed');",
    );
    assert_eq!(exposure_observer(&elements, view), Some(first));
    run("switchExposure(1, 0, new Float64Array([view]).buffer);");
    let resumed = exposure_observer(&elements, view).expect("resuming observes it again");
    assert_eq!(resumed, first);
    run("listenerClosed(view, 'uiappear');");
    assert_eq!(exposure_observer(&elements, view), Some(resumed));
    run("listenerClosed(view, 'bobcat:exposure');");
    assert_eq!(exposure_observer(&elements, view), None);

    run(r"
        for (const [call, expected] of [
          [() => listenerOpened(view, 'uiappear', 0), 'listenerOpened expects the kinds 1 to 7 for argument 2'],
          [() => listenerOpened(view, 'uiappear', 8), 'listenerOpened expects the kinds 1 to 7 for argument 2'],
          [() => switchExposure(1, 2, new ArrayBuffer(0)), 'switchExposure expects 0 or 1 for argument 1'],
          [() => switchExposure(1, 1), 'switchExposure expects an ArrayBuffer of 8-byte node ids for argument 2'],
          [() => switchExposure(1, 1, view), 'switchExposure expects an ArrayBuffer of 8-byte node ids for argument 2'],
          [() => switchExposure(1, 1, new ArrayBuffer(4)), 'switchExposure expects an ArrayBuffer of 8-byte node ids for argument 2'],
          [() => switchExposure(1, 1, new Float64Array([-1]).buffer), 'switchExposure expects a non-negative integer node id for argument 2'],
          [() => listenerOpened(-1, 'uiappear', 1), 'listenerOpened'],
          [() => listenerClosed(view, 3), 'listenerClosed'],
        ]) {
          let thrown;
          try { call(); } catch (error) { thrown = String(error?.message ?? error); }
          if (thrown === undefined || !thrown.includes(expected)) {
            throw Error(`expected a throw naming ${expected}, got ${thrown}`);
          }
        }
    ");
}

#[test]
fn an_add_event_for_uiappear_arms_and_disarms_exposure() {
    let (mut js, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js,
            r"
        globalThis.renderPage = function () {
          globalThis.view = __CreateView(0);
          __AppendElement(__CreatePage('card', 0), globalThis.view);
        };
        ",
            "app:///exposure-add-event.js",
        )
        .expect("main-thread script");
    let view = first_card_element(&elements);
    let mut run = |source: &str| {
        runtime
            .evaluate_module(
                &mut js,
                &format!(
                    r"
            import {{ __AddEvent }} from 'bobcat:element';
            const view = globalThis.view;
            {source}
            "
                ),
                "app:///exposure-add-event-call.js",
                "filing an exposure handler",
            )
            .expect("the handler call");
    };
    assert_eq!(exposure_observer(&elements, view), None);

    run("__AddEvent(view, 'bindEvent', 'uiappear', '3:0:appear');");
    let armed =
        exposure_observer(&elements, view).expect("a `uiappear` handler registers the element");
    run(r"
        __AddEvent(view, 'bindEvent', 'uidisappear', '3:0:disappear');
        __AddEvent(view, 'bindEvent', 'uiappear', { type: 'worklet', value: {} });
        __AddEvent(view, 'bindEvent', 'uiappear', null);
    ");
    assert_eq!(
        exposure_observer(&elements, view),
        Some(armed),
        "neither a second handler nor removing one of two changes whether the element listens",
    );
    run("__AddEvent(view, 'bindEvent', 'uidisappear', undefined);");
    assert_eq!(
        exposure_observer(&elements, view),
        None,
        "the last handler went, and the registration with it",
    );

    run("__AddEvent(view, 'bindEvent', 'uiappear', { type: 'worklet', value: {} });");
    assert!(exposure_observer(&elements, view).is_some());
}

#[test]
fn a_uiappear_listener_hears_web_cores_exposure_detail() {
    let (mut js, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js,
            r"
        globalThis.renderPage = function () {
          const page = __CreatePage('card', 0);
          const view = __CreateView(0);
          __SetInlineStyles(view, 'width:100px;height:100px');
          __AppendElement(page, view);
          __SetAttribute(view, 'exposure-id', 'card-7');
          __SetAttribute(view, 'exposure-scene', 'feed');
          globalThis.heard = [];
          for (const element of [view, page]) {
            __AddEventListener(element, 'uiappear', (event) => {
              heard.push([event.type, __GetElementUniqueID(element), event.detail]);
            }, {});
          }
          globalThis.view = view;
        };
        ",
            "app:///exposure-detail.js",
        )
        .expect("main-thread script");
    let view = first_card_element(&elements);
    assert!(exposure_observer(&elements, view).is_some());

    assert!(
        runtime.update_intersection_observations(),
        "the first update after an observe queues the element",
    );
    let failures = runtime.notify_intersection_observers(&mut js);
    assert!(
        failures.is_empty(),
        "{:?}",
        failures
            .into_iter()
            .map(|failure| failure.into_script_error().message)
            .collect::<Vec<_>>()
    );
    runtime
        .evaluate_module(
            &mut js,
            r"
        import { __GetElementUniqueID, __GetPageElement } from 'bobcat:element';
        const uid = __GetElementUniqueID(globalThis.view);
        const detail = {
          'unique-id': uid,
          exposureID: 'card-7',
          exposureScene: 'feed',
          'exposure-id': 'card-7',
          'exposure-scene': 'feed',
        };
        // The page is visible too and registered by its own closure, but it
        // has no `exposure-id`: it hears its own `uiappear`, never the view's,
        // because the event does not bubble.
        const page = __GetElementUniqueID(__GetPageElement());
        const pageDetail = {
          'unique-id': page,
          exposureID: null,
          exposureScene: '',
          'exposure-id': null,
          'exposure-scene': '',
        };
        const expected = JSON.stringify([
          ['uiappear', page, pageDetail],
          ['uiappear', uid, detail],
        ]);
        const sorted = globalThis.heard.slice().sort((a, b) => a[1] - b[1]);
        if (JSON.stringify(sorted) !== expected) {
          throw Error(JSON.stringify(globalThis.heard));
        }
        ",
            "app:///exposure-detail-check.js",
            "reading what the listeners heard",
        )
        .expect("the listeners heard web-core's detail");
}

const EXPOSURE_RECORDS: &str = r"
globalThis.seen = [];
globalThis.renderPage = function () {
  const page = __CreatePage('card', 0);
  const views = {};
  for (const name of ['a', 'b', 'bare']) {
    const view = __CreateView(0);
    __SetInlineStyles(view, 'width:100px;height:100px');
    __AppendElement(page, view);
    views[name] = view;
  }
  __SetAttribute(views.a, 'exposure-id', 'id-a');
  __SetAttribute(views.b, 'exposure-id', 'id-b');
  __SetAttribute(views.b, 'exposure-scene', 'feed');
  for (const view of Object.values(views)) {
    __AddEventListener(view, 'bobcat:exposure', (event) => {
      seen.push(`${event.type} ${event.target.uid} ${JSON.stringify(event.detail)}`);
    }, {});
    for (const name of ['uiappear', 'uidisappear']) {
      __AddEventListener(view, name, (event) => {
        seen.push(`${event.type} ${event.target.uid}`);
      }, {});
    }
  }
  globalThis.views = views;
};
";

fn exposure_records() -> (ScriptRuntime, MainThreadRuntime, DocumentProbe, [f64; 3]) {
    let (mut js, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(&mut js, EXPOSURE_RECORDS, "app:///exposure-records.js")
        .expect("main-thread script");
    let ids = {
        let tree = elements.tree();
        let page = tree.document_element();
        let children = page.child_ids();
        [0, 1, 2].map(|index| packed_node_id(children[index]))
    };
    (js, runtime, elements, ids)
}

fn deliver_exposure(js: &mut ScriptRuntime, runtime: &mut MainThreadRuntime) {
    runtime.update_intersection_observations();
    notify_exposure(js, runtime);
}

fn notify_exposure(js: &mut ScriptRuntime, runtime: &mut MainThreadRuntime) {
    let failures = runtime.notify_intersection_observers(js);
    assert!(
        failures.is_empty(),
        "{:?}",
        failures
            .into_iter()
            .map(|failure| failure.into_script_error().message)
            .collect::<Vec<_>>()
    );
}

fn run_exposure_script(js: &mut ScriptRuntime, runtime: &mut MainThreadRuntime, source: &str) {
    runtime
        .evaluate_module(
            js,
            &format!(
                "import {{ __AddEventListener, __AppendElement, __CreateView, __FlushElementTree,
                     __GetPageElement, __RemoveElement, __SetAttribute,
                     __SetInlineStyles }} from 'bobcat:element';
                 import {{ lynx }} from 'bobcat:runtime';
                 import {{ switchExposure }} from 'bobcat-internal:host';
                 const views = globalThis.views;
                 {source}"
            ),
            "app:///exposure-records-step.js",
            "running an exposure step",
        )
        .expect("the exposure step");
}

#[test]
fn a_change_with_an_id_is_the_record_event_at_its_element() {
    let (mut js, mut runtime, _elements, [a, b, bare]) = exposure_records();
    deliver_exposure(&mut js, &mut runtime);
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [
            format!("uiappear {a}"),
            format!("uiappear {b}"),
            format!("uiappear {bare}"),
            format!(
                r#"bobcat:exposure {a} {{"exposureID":"id-a","exposureScene":"","appeared":true}}"#
            ),
            format!(
                r#"bobcat:exposure {b} {{"exposureID":"id-b","exposureScene":"feed","appeared":true}}"#
            ),
        ]
    );

    run_exposure_script(
        &mut js,
        &mut runtime,
        "for (const view of Object.values(views)) {
           __SetInlineStyles(view, 'width:100px;height:100px;margin-top:2000px');
         }
         __FlushElementTree();",
    );
    deliver_exposure(&mut js, &mut runtime);
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [
            format!("uidisappear {a}"),
            format!("uidisappear {b}"),
            format!("uidisappear {bare}"),
            format!(
                r#"bobcat:exposure {a} {{"exposureID":"id-a","exposureScene":"","appeared":false}}"#
            ),
            format!(
                r#"bobcat:exposure {b} {{"exposureID":"id-b","exposureScene":"feed","appeared":false}}"#
            ),
        ]
    );
}

#[test]
fn a_stop_and_an_id_change_send_records_and_no_element_event() {
    let (mut js, mut runtime, _elements, [a, b, bare]) = exposure_records();
    deliver_exposure(&mut js, &mut runtime);
    frame_lines(&mut js, &mut runtime);

    let ids = format!("{a},{b},{bare}");
    run_exposure_script(
        &mut js,
        &mut runtime,
        &format!(
            "if (switchExposure(0, 1, new Float64Array([{ids}]).buffer) !== 2) throw Error('two records are owed');"
        ),
    );
    notify_exposure(&mut js, &mut runtime);
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [
            format!(
                r#"bobcat:exposure {a} {{"exposureID":"id-a","exposureScene":"","appeared":false}}"#
            ),
            format!(
                r#"bobcat:exposure {b} {{"exposureID":"id-b","exposureScene":"feed","appeared":false}}"#
            ),
        ]
    );
    run_exposure_script(
        &mut js,
        &mut runtime,
        &format!("switchExposure(1, 0, new Float64Array([{ids}]).buffer);"),
    );
    deliver_exposure(&mut js, &mut runtime);
    frame_lines(&mut js, &mut runtime);

    run_exposure_script(
        &mut js,
        &mut runtime,
        "__SetAttribute(views.a, 'exposure-id', 'id-a2');",
    );
    notify_exposure(&mut js, &mut runtime);
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [format!(
            r#"bobcat:exposure {a} {{"exposureID":"id-a","exposureScene":"","appeared":false}}"#
        )],
        "the old id leaves before any update, with no `uidisappear`"
    );
}

#[test]
fn the_realms_stop_reaches_what_it_registered_and_what_it_registers_while_stopped() {
    let (mut js, mut runtime, _elements, [a, b, bare]) = exposure_records();
    deliver_exposure(&mut js, &mut runtime);
    frame_lines(&mut js, &mut runtime);
    run_exposure_script(&mut js, &mut runtime, "lynx.stopExposure();");
    notify_exposure(&mut js, &mut runtime);
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [
            format!(
                r#"bobcat:exposure {a} {{"exposureID":"id-a","exposureScene":"","appeared":false}}"#
            ),
            format!(
                r#"bobcat:exposure {b} {{"exposureID":"id-b","exposureScene":"feed","appeared":false}}"#
            ),
        ]
    );

    run_exposure_script(
        &mut js,
        &mut runtime,
        "const late = __CreateView(0);
         __SetInlineStyles(late, 'width:100px;height:100px');
         __AppendElement(__GetPageElement(), late);
         __SetAttribute(late, 'exposure-id', 'id-late');
         __AddEventListener(late, 'bobcat:exposure', (event) => {
           seen.push(`${event.type} ${event.target.uid} ${JSON.stringify(event.detail)}`);
         }, {});
         __AddEventListener(late, 'uiappear', (event) => {
           seen.push(`${event.type} ${event.target.uid}`);
         }, {});
         __FlushElementTree();",
    );
    deliver_exposure(&mut js, &mut runtime);
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        Vec::<String>::new(),
        "nothing of this realm is detected while it is stopped"
    );

    run_exposure_script(&mut js, &mut runtime, "lynx.resumeExposure();");
    deliver_exposure(&mut js, &mut runtime);
    let late = runtime.with_document(|tree| packed_node_id(tree.document_element().child_ids()[3]));
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [
            format!("uiappear {a}"),
            format!("uiappear {b}"),
            format!("uiappear {bare}"),
            format!("uiappear {late}"),
            format!(
                r#"bobcat:exposure {a} {{"exposureID":"id-a","exposureScene":"","appeared":true}}"#
            ),
            format!(
                r#"bobcat:exposure {b} {{"exposureID":"id-b","exposureScene":"feed","appeared":true}}"#
            ),
            format!(
                r#"bobcat:exposure {late} {{"exposureID":"id-late","exposureScene":"","appeared":true}}"#
            ),
        ]
    );
}

#[test]
fn a_detached_element_still_hears_its_record() {
    let (mut js, mut runtime, _elements, [a, _b, _bare]) = exposure_records();
    deliver_exposure(&mut js, &mut runtime);
    frame_lines(&mut js, &mut runtime);

    run_exposure_script(
        &mut js,
        &mut runtime,
        "__RemoveElement(__GetPageElement(), views.a);
         __FlushElementTree();",
    );
    deliver_exposure(&mut js, &mut runtime);
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [
            format!("uidisappear {a}"),
            format!(
                r#"bobcat:exposure {a} {{"exposureID":"id-a","exposureScene":"","appeared":false}}"#
            ),
        ]
    );
}

#[test]
fn one_entrys_records_run_under_one_checkpoint() {
    let (mut js, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js,
            r"
        globalThis.seen = [];
        globalThis.renderPage = function () {
          const page = __CreatePage('card', 0);
          const pending = [];
          for (let index = 0; index < 3; index++) {
            const view = __CreateView(0);
            __SetInlineStyles(view, 'width:100px;height:100px');
            __AppendElement(page, view);
            __SetAttribute(view, 'exposure-id', 'row' + index);
            __AddEventListener(view, 'bobcat:exposure', (event) => {
              if (pending.length === 0) {
                Promise.resolve().then(() => {
                  seen.push('flush ' + pending.join(','));
                  pending.length = 0;
                });
              }
              pending.push(event.detail.exposureID);
            }, {});
          }
        };
        ",
            "app:///exposure-one-checkpoint.js",
        )
        .expect("main-thread script");
    deliver_exposure(&mut js, &mut runtime);
    assert_eq!(frame_lines(&mut js, &mut runtime), ["flush row0,row1,row2"]);
}

const LAYOUT_CHANGE_PAGE: &str = r"
globalThis.seen = [];
globalThis.record = (event) => {
  seen.push(`${event.type} ${JSON.stringify(event.detail)}`);
};
globalThis.renderPage = function () {
  const page = __CreatePage('card', 0);
  const column = __CreateView(0);
  __SetInlineStyles(column, 'display:flex;flex-direction:column');
  const before = __CreateView(0);
  __SetInlineStyles(before, 'width:100px;height:10px');
  const box = __CreateView(0);
  __SetID(box, 'box');
  __AddDataset(box, 'row', 7);
  __SetInlineStyles(box, 'width:100px;height:100px;margin:50px');
  __AppendElement(page, column);
  __AppendElement(column, before);
  __AppendElement(column, box);
  __AddEventListener(box, 'layoutchange', record, {});
  globalThis.views = { column, before, box };
};
";

fn run_layout_script(js: &mut ScriptRuntime, runtime: &mut MainThreadRuntime, source: &str) {
    runtime
        .evaluate_module(
            js,
            &format!(
                "import {{ __AddEvent, __AddEventListener, __AppendElement, __FlushElementTree,
                     __RemoveElement, __RemoveEventListener, __SetAttribute, __SetInlineStyles }}
                     from 'bobcat:element';
                 const views = globalThis.views;
                 {source}"
            ),
            "app:///layout-step.js",
            "running a layout step",
        )
        .expect("the layout step");
    runtime.commit_if_dirty();
}

fn deliver_layout_changes(js: &mut ScriptRuntime, runtime: &mut MainThreadRuntime) -> bool {
    let queued = runtime.update_resize_observations() || runtime.has_pending_resize_notifications();
    if queued {
        let failures = runtime.notify_resize_observers(js);
        assert!(
            failures.is_empty(),
            "{:?}",
            failures
                .into_iter()
                .map(|failure| failure.into_script_error().message)
                .collect::<Vec<_>>()
        );
    }
    queued
}

fn box_layout_change(top: u32, width: u32) -> String {
    format!(
        r#"layoutchange {{"id":"box","dataset":{{"row":7}},"width":{width},"height":100,"left":50,"top":{top},"right":{right},"bottom":{bottom}}}"#,
        right = 50 + width,
        bottom = top + 100,
    )
}

#[test]
fn component_resize_and_exposure_follow_callback_mutations_in_one_delivery() {
    let (mut js, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js,
            r"
        globalThis.renderPage = () => {
          globalThis.seen = [];
          const page = __CreatePage('card', 0);
          const trigger = __CreateView(0);
          const spacer = __CreateView(0);
          const target = __CreateView(0);
          __SetInlineStyles(page, 'display:flex;flex-direction:column;width:320px;height:200px');
          __SetInlineStyles(trigger, 'flex-shrink:0;width:100px;height:20px');
          __SetInlineStyles(spacer, 'flex-shrink:0;width:100px;height:1000px');
          __SetInlineStyles(target, 'flex-shrink:0;width:100px;height:40px');
          for (const node of [trigger, spacer, target]) __AppendElement(page, node);
          __AddEventListener(trigger, 'change', () => {
            seen.push('component');
            __SetInlineStyles(trigger, 'flex-shrink:0;width:140px;height:20px');
          }, {});
          __AddEventListener(trigger, 'layoutchange', e => {
            seen.push('resize:' + e.detail.width);
            if (e.detail.width === 140) {
              __SetInlineStyles(spacer, 'flex-shrink:0;width:100px;height:20px');
            }
          }, {});
          __AddEventListener(target, 'uiappear', () => seen.push('appear'), {});
        };
    ",
            "app:///delivery-mutations.js",
        )
        .unwrap();
    let initial = runtime.settle_entry(&js);
    assert!(runtime.deliver_settled(&mut js, initial).is_empty());
    assert_eq!(frame_lines(&mut js, &mut runtime), ["resize:100"]);
    let trigger = first_card_element(&elements);
    runtime
        .slot
        .borrow()
        .component_events
        .queue(trigger, "change");
    let batch = runtime.settle_entry(&js);
    assert_eq!(batch, Deliveries::COMPONENT_EVENTS);
    assert!(runtime.deliver_settled(&mut js, batch).is_empty());
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        ["component", "resize:140", "appear"]
    );
}

#[test]
fn a_layoutchange_listener_hears_each_size_change_of_its_border_box_and_no_move() {
    let (mut js, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(&mut js, LAYOUT_CHANGE_PAGE, "app:///layoutchange.js")
        .expect("main-thread script");
    assert!(deliver_layout_changes(&mut js, &mut runtime));
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [box_layout_change(60, 100)]
    );
    assert!(
        !deliver_layout_changes(&mut js, &mut runtime),
        "nothing moved since"
    );

    run_layout_script(
        &mut js,
        &mut runtime,
        "__SetInlineStyles(views.box, 'width:140px;height:100px;margin:50px');",
    );
    assert!(deliver_layout_changes(&mut js, &mut runtime));
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [box_layout_change(60, 140)]
    );

    run_layout_script(
        &mut js,
        &mut runtime,
        "__SetInlineStyles(views.before, 'width:100px;height:30px');",
    );
    assert!(
        !deliver_layout_changes(&mut js, &mut runtime),
        "the box moved 20px down and kept its size"
    );
    assert_eq!(frame_lines(&mut js, &mut runtime), Vec::<String>::new());
}

#[test]
fn the_api_bindlauoutchange_card_reports_its_view_at_its_margin_offset() {
    let (mut js, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js,
            r"
        globalThis.seen = [];
        globalThis.renderPage = function () {
          const page = __CreatePage('card', 0);
          const column = __CreateView(0);
          __SetInlineStyles(column, 'display:flex;flex-direction:column');
          const view = __CreateView(0);
          __SetInlineStyles(view, 'width:100px;height:100px;background-color:green;margin:50px');
          const target = __CreateView(0);
          __SetID(target, 'target');
          __SetInlineStyles(target, 'width:100px;height:100px;background-color:pink');
          __AppendElement(page, column);
          __AppendElement(column, view);
          __AppendElement(column, target);
          __AddEventListener(view, 'layoutchange', (event) => {
            const { top, bottom, left, right, width, height } = event.detail;
            seen.push([top, bottom, left, right, width, height].join(','));
          }, {});
        };
        ",
            "app:///api-bindlauoutchange.js",
        )
        .expect("main-thread script");
    assert!(deliver_layout_changes(&mut js, &mut runtime));
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        ["50,150,50,150,100,100"]
    );
}

#[test]
fn every_registration_form_observes_layoutchange_and_the_last_one_leaving_unobserves() {
    let (mut js, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(&mut js, LAYOUT_CHANGE_PAGE, "app:///layoutchange-forms.js")
        .expect("main-thread script");
    let box_ = {
        let tree = elements.tree();
        let column = tree
            .document_element()
            .first_child()
            .expect("the column")
            .id();
        tree.get(column).unwrap().child_ids()[1]
    };
    let observed = |elements: &DocumentProbe| {
        let slot = elements.slot.borrow();
        slot.layout_change
            .is_observed(slot.document.as_ref().unwrap(), box_)
    };
    assert!(observed(&elements), "the closure observes the box");
    deliver_layout_changes(&mut js, &mut runtime);
    frame_lines(&mut js, &mut runtime);

    run_layout_script(
        &mut js,
        &mut runtime,
        "__RemoveEventListener(views.box, 'layoutchange', record, {});",
    );
    assert!(
        !observed(&elements),
        "the closure was the only registration"
    );

    for form in [
        "__AddEvent(views.box, 'bindEvent', 'layoutchange', 'handleLayoutChange');",
        "__AddEvent(views.box, 'catchEvent', 'layoutchange', { type: 'worklet', value: {} });",
        "__AddEvent(views.box, 'capture-bind', 'layoutchange', 'capture');",
        "__AddEvent(views.box, 'capture-catch', 'layoutchange', 'capture');",
        "__AddEvent(views.box, 'global-bindEvent', 'layoutchange', 'global');",
    ] {
        run_layout_script(&mut js, &mut runtime, form);
        assert!(observed(&elements), "{form} observes the box");
        let undo = form
            .replace("'handleLayoutChange'", "null")
            .replace("{ type: 'worklet', value: {} }", "null")
            .replace("'capture'", "null")
            .replace("'global'", "null");
        run_layout_script(&mut js, &mut runtime, &undo);
        assert!(!observed(&elements), "{undo} unobserves it");
    }

    run_layout_script(
        &mut js,
        &mut runtime,
        "__AddEvent(views.box, 'bindEvent', 'layoutchange', 'handleLayoutChange');
         __AddEventListener(views.box, 'layoutchange', record, {});
         __AddEvent(views.box, 'bindEvent', 'layoutchange', null);
         __AddEventListener(views.column, 'layout', record, {});",
    );
    assert!(observed(&elements), "the closure still listens");
    run_layout_script(
        &mut js,
        &mut runtime,
        "__RemoveEventListener(views.box, 'layoutchange', record, {});
         __SetInlineStyles(views.box, 'width:180px;height:100px;margin:50px');",
    );
    assert!(!observed(&elements));
    assert!(
        !deliver_layout_changes(&mut js, &mut runtime),
        "an unobserved box's resize queues nothing"
    );
    assert_eq!(frame_lines(&mut js, &mut runtime), Vec::<String>::new());
}

#[test]
fn a_box_that_stops_being_rendered_reports_a_zero_rect() {
    let (mut js, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(&mut js, LAYOUT_CHANGE_PAGE, "app:///layoutchange-none.js")
        .expect("main-thread script");
    deliver_layout_changes(&mut js, &mut runtime);
    frame_lines(&mut js, &mut runtime);

    run_layout_script(
        &mut js,
        &mut runtime,
        "__SetInlineStyles(views.box, 'display:none;width:100px;height:100px;margin:50px');",
    );
    assert!(deliver_layout_changes(&mut js, &mut runtime));
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [
            r#"layoutchange {"id":"box","dataset":{"row":7},"width":0,"height":0,"left":0,"top":0,"right":0,"bottom":0}"#
        ]
    );

    run_layout_script(
        &mut js,
        &mut runtime,
        "__SetInlineStyles(views.box, 'width:100px;height:100px;margin:50px');",
    );
    assert!(deliver_layout_changes(&mut js, &mut runtime));
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [box_layout_change(60, 100)]
    );
}

#[test]
fn a_freed_element_hears_no_layoutchange() {
    let (mut js, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(&mut js, LAYOUT_CHANGE_PAGE, "app:///layoutchange-freed.js")
        .expect("main-thread script");
    assert!(
        runtime.update_resize_observations(),
        "the first observation is queued"
    );
    let box_ = {
        let tree = elements.tree();
        let column = tree.document_element().first_child().unwrap().id();
        tree.get(column).unwrap().child_ids()[1]
    };
    run_layout_script(
        &mut js,
        &mut runtime,
        "__RemoveElement(views.column, views.box);
         views.box = undefined;",
    );
    runtime.collect_garbage(&mut js).expect("collection");
    assert!(elements.tree().get(box_).is_none(), "the box is freed");
    assert!(
        !runtime.has_pending_resize_notifications(),
        "its queued entry went with it"
    );
    assert!(runtime.notify_resize_observers(&mut js).is_empty());
    assert!(!deliver_layout_changes(&mut js, &mut runtime));
    assert_eq!(frame_lines(&mut js, &mut runtime), Vec::<String>::new());
}

#[test]
fn an_overlay_reports_its_shadow_dialogs_rect_at_the_host() {
    let (mut js, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js,
            r"
        globalThis.seen = [];
        globalThis.renderPage = function () {
          const page = __CreatePage('card', 0);
          const overlay = __CreateElement('x-overlay-ng', 0);
          const panel = __CreateView(0);
          __SetInlineStyles(panel, 'width:100px;height:50px');
          __AppendElement(page, overlay);
          __AppendElement(overlay, panel);
          __SetAttribute(overlay, 'visible', true);
          __AddEventListener(overlay, 'layoutchange', (event) => {
            seen.push(`${event.target.uid} ${event.currentTarget.uid} ${JSON.stringify(event.detail)}`);
          }, {});
          globalThis.views = { overlay };
        };
        ",
            "app:///overlay-layoutchange.js",
        )
        .expect("main-thread script");
    let (overlay, dialog) = {
        let tree = elements.tree();
        let overlay = tree.document_element().first_child().unwrap().id();
        (overlay, overlay_dialog(&tree, overlay))
    };
    {
        let slot = elements.slot.borrow();
        let observer = slot
            .layout_change
            .observer()
            .expect("the listener created the observer");
        let tree = slot.document.as_ref().unwrap();
        let observer = tree.resize_observer(observer).unwrap();
        assert!(
            observer.observed_box(dialog).is_some(),
            "the dialog is observed"
        );
        assert!(observer.observed_box(overlay).is_none(), "the host is not");
    }
    let uid = packed_node_id(overlay);
    assert!(deliver_layout_changes(&mut js, &mut runtime));
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [format!(
            r#"{uid} {uid} {{"id":"","dataset":{{}},"width":393,"height":727,"left":0,"top":0,"right":393,"bottom":727}}"#
        )]
    );

    run_layout_script(
        &mut js,
        &mut runtime,
        "__SetAttribute(views.overlay, 'visible', false);",
    );
    assert!(deliver_layout_changes(&mut js, &mut runtime));
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [format!(
            r#"{uid} {uid} {{"id":"","dataset":{{}},"width":0,"height":0,"left":0,"top":0,"right":0,"bottom":0}}"#
        )]
    );
}

fn text_layout_page(style: &str, maxline: Option<&str>, listen: bool) -> String {
    let maxline = maxline.map_or_else(String::new, |lines| {
        format!("__SetAttribute(text, 'text-maxline', '{lines}');")
    });
    let listen = if listen {
        "__AddEventListener(text, 'layout', record, {});"
    } else {
        ""
    };
    format!(
        r"
        globalThis.seen = [];
        globalThis.record = (event) => {{
          seen.push(`${{event.type}} ${{JSON.stringify(event.detail)}}`);
        }};
        globalThis.renderPage = function () {{
          const page = __CreatePage('card', 0);
          const text = __CreateText(0);
          __SetInlineStyles(text, 'font-family:Ahem;font-size:20px;line-height:21px;{style}');
          {maxline}
          __AppendElement(text, __CreateRawText('abcde fghij'));
          __AppendElement(page, text);
          const view = __CreateView(0);
          __AppendElement(page, view);
          __AddEventListener(view, 'layout', record, {{}});
          {listen}
          globalThis.views = {{ page, text, view }};
        }};
        "
    )
}

fn deliver_text_layouts(js: &mut ScriptRuntime, runtime: &mut MainThreadRuntime) {
    runtime.queue_text_layout_events();
    let failures = runtime.dispatch_component_events(js);
    assert!(
        failures.is_empty(),
        "{:?}",
        failures
            .into_iter()
            .map(|failure| failure.into_script_error().message)
            .collect::<Vec<_>>()
    );
}

#[test]
fn a_maxline_text_reports_its_cut_and_its_content_box() {
    let (mut js, mut runtime, elements) = text_runtime();
    runtime
        .run_main_thread_script(
            &mut js,
            &text_layout_page(
                "width:110px;padding:2px 3px;border:1px solid black;text-overflow:ellipsis",
                Some("1"),
                true,
            ),
            "app:///text-layout-maxline.js",
        )
        .expect("main-thread script");
    let (width, height) = {
        let tree = elements.tree();
        let text = tree.document_element().first_child().unwrap().id();
        let layout = tree.rounded_layout(text).expect("a committed box");
        (
            layout.size.width
                - layout.padding.left
                - layout.padding.right
                - layout.border.left
                - layout.border.right,
            layout.size.height
                - layout.padding.top
                - layout.padding.bottom
                - layout.border.top
                - layout.border.bottom,
        )
    };
    assert!(
        (width - 102.0).abs() < f32::EPSILON && (height - 21.0).abs() < f32::EPSILON,
        "the content box of a border-box 110px text with 3px and 1px sides, one 21px line: \
         {width}×{height}"
    );
    deliver_text_layouts(&mut js, &mut runtime);
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [
            r#"layout {"lineCount":1,"lines":[{"start":0,"end":5,"ellipsisCount":3}],"size":{"width":102,"height":21}}"#
        ]
    );
}

#[test]
fn a_layout_listener_filed_after_the_first_layout_hears_the_next_relayout_only() {
    let (mut js, mut runtime, _elements) = text_runtime();
    runtime
        .run_main_thread_script(
            &mut js,
            &text_layout_page("width:100px", None, false),
            "app:///text-layout-late.js",
        )
        .expect("main-thread script");
    deliver_text_layouts(&mut js, &mut runtime);
    assert_eq!(frame_lines(&mut js, &mut runtime), Vec::<String>::new());

    run_layout_script(
        &mut js,
        &mut runtime,
        "__AddEventListener(views.text, 'layout', record, {});
         __FlushElementTree();",
    );
    deliver_text_layouts(&mut js, &mut runtime);
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        Vec::<String>::new(),
        "registering lays nothing out"
    );

    run_layout_script(
        &mut js,
        &mut runtime,
        "__SetInlineStyles(views.text, 'font-family:Ahem;font-size:20px;line-height:21px;width:300px');",
    );
    deliver_text_layouts(&mut js, &mut runtime);
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [
            r#"layout {"lineCount":1,"lines":[{"start":0,"end":11,"ellipsisCount":0}],"size":{"width":300,"height":21}}"#
        ]
    );
}

fn requested_stylesheet(
    notices: &mut mpsc::UnboundedReceiver<ViewNotice>,
) -> (String, crate::resource::SourceCompletion) {
    use crate::link::block_on_deadline;
    let deadline = ClockInstant::now() + std::time::Duration::from_secs(10);
    loop {
        if let ViewNotice::RequestSource {
            request,
            completion,
        } = block_on_deadline(notices.recv(), deadline)
            .flatten()
            .unwrap()
        {
            let crate::resource::SourceRequest::StyleSheet(url) = request else {
                panic!("expected a stylesheet");
            };
            return (url, completion);
        }
    }
}

fn sheet_source(text: bool, width: &str) -> crate::resource::LoadedSource {
    use crate::resource::{LoadedSource, StyleSheetSource};
    LoadedSource::StyleSheet(if text {
        StyleSheetSource::Text(format!("\u{feff}.box{{width:{width}}}"))
    } else {
        StyleSheetSource::Preparsed(Arc::new(crate::PreparsedStyleSheet {
            rules: vec![crate::PreparsedRule::Style {
                selectors: ".box".into(),
                declarations: vec![crate::PreparsedDeclaration {
                    property: "width".into(),
                    value: width.into(),
                    important: false,
                }],
            }],
        }))
    })
}

#[test]
fn every_adoption_requests_its_url_and_mounts_the_fetchers_response() {
    use crate::resource::StyleSheetSource;
    for text in [true, false] {
        let (mut js, mut runtime, elements, mut far) = runtime_over_watching_names(ingredients());
        runtime
            .run_main_thread_script_over_sheets(
                &mut js,
                vec![(
                    "app:///index.css",
                    crate::resource::LoadedSource::StyleSheet(StyleSheetSource::Text(
                        ".box{width:20px;height:10px} #strong{width:90px} .important{width:95px!important}"
                            .into(),
                    )),
                )],
                r"
            const page = __CreatePage();
            for (let i = 0; i !== 3; ++i) {
                const element = __CreateView(0);
                __SetClasses(element, i === 2 ? 'box important' : 'box');
                if (i === 1) __SetID(element, 'strong');
                __AppendElement(page, element);
            }
            if (__Card__ !== 'app:///main.js') throw Error('entry URL');
            globalThis.a = __LoadStyleSheet('CSS', '__Card__');
            globalThis.b = __LoadStyleSheet('CSS', 'https://cdn.test/bundle');
        ",
                "app:///main.js",
            )
            .unwrap();
        let widths = || {
            let tree = elements.tree();
            [3, 4, 5].map(|id| tree.rounded_layout(node_id(id)).unwrap().size.width)
        };
        let url_a = preload_url(&mut far);
        let url_b = preload_url(&mut far);
        assert_eq!(url_a, "app:///main.js/custom_section/CSS.css");
        assert_eq!(url_b, "https://cdn.test/bundle/custom_section/CSS.css");
        assert_eq!(widths(), [20.0, 90.0, 95.0], "preloading does not adopt");
        let mut notices = far.0.notices;
        let host = std::thread::spawn(move || {
            for (expected, width) in [
                (&url_b, "80px"),
                (&url_a, "40px"),
                (&url_b, "80px"),
                (&url_a, "50px"),
            ] {
                let (url, completion) = requested_stylesheet(&mut notices);
                assert_eq!(&url, expected);
                completion.complete(Ok(sheet_source(text, width)));
            }
        });
        runtime
            .evaluate_module(
                &mut js,
                r"
            import {__AdoptStyleSheet} from 'bobcat:runtime';
            import {__FlushElementTree} from 'bobcat:element';
            __AdoptStyleSheet(b); __FlushElementTree();
        ",
                "app:///adopt-b.js",
                "adopting B before A",
            )
            .unwrap();
        assert_eq!(widths(), [80.0, 90.0, 95.0]);
        runtime
            .evaluate_module(
                &mut js,
                r"
            import {__AdoptStyleSheet} from 'bobcat:runtime';
            import {__FlushElementTree} from 'bobcat:element';
            __AdoptStyleSheet(a); __AdoptStyleSheet(b); __AdoptStyleSheet(a);
            __FlushElementTree(); delete globalThis.a; delete globalThis.b;
        ",
                "app:///adopt-aba.js",
                "adopting A, B, A",
            )
            .unwrap();
        host.join().unwrap();
        assert_eq!(
            widths(),
            [50.0, 90.0, 95.0],
            "each call uses the fetcher's current response"
        );
        runtime.collect_garbage(&mut js).unwrap();
        assert_eq!(
            widths(),
            [50.0, 90.0, 95.0],
            "mounted styles outlive JS handles"
        );
    }
}

#[test]
fn adopt_waits_for_its_own_request_and_reports_errors_synchronously() {
    for outcome in ["success", "failure", "dropped", "cancelled"] {
        let (mut js, mut runtime, elements, mut far) = runtime_over_watching_names(ingredients());
        runtime
            .run_main_thread_script(
                &mut js,
                r"
            const page = __CreatePage();
            const box = __CreateView(0);
            __SetClasses(box, 'box'); __AppendElement(page, box);
            globalThis.sheet = __LoadStyleSheet('CSS', '__Card__');
        ",
                "app:///main.js",
            )
            .unwrap();
        assert_eq!(
            preload_url(&mut far),
            "app:///main.js/custom_section/CSS.css"
        );
        let token = far.0.token.clone();
        let mut notices = far.0.notices;
        let host = std::thread::spawn(move || {
            let (_, completion) = requested_stylesheet(&mut notices);
            match outcome {
                "success" => completion.complete(Ok(sheet_source(true, "40px"))),
                "failure" => completion.complete(Err(crate::resource::unanswered_source().into())),
                "dropped" => drop(completion),
                "cancelled" => {
                    token.cancel();
                    return Some(completion);
                }
                _ => unreachable!(),
            }
            None
        });
        let expected_failure = outcome != "success";
        runtime
            .evaluate_module(
                &mut js,
                &format!(
                    r"
            import {{__AdoptStyleSheet}} from 'bobcat:runtime';
            import {{__FlushElementTree}} from 'bobcat:element';
            let jobRan = false;
            Promise.resolve().then(() => {{ jobRan = true; }});
            let failed = false;
            try {{ __AdoptStyleSheet(sheet); }}
            catch (error) {{
                failed = true;
                if (!String(error).includes('app:///main.js/custom_section/CSS.css')) throw error;
            }}
            if (failed !== {expected_failure}) throw Error('adopt failure was not synchronous');
            if (jobRan) throw Error('adopt ran JS jobs while waiting');
            __FlushElementTree();
        "
                ),
                "app:///adopt.js",
                "synchronous adoption",
            )
            .unwrap();
        if let Some(completion) = host.join().unwrap() {
            assert!(completion.is_cancelled());
        }
        if !expected_failure {
            assert_eq!(
                elements
                    .tree()
                    .rounded_layout(node_id(3))
                    .unwrap()
                    .size
                    .width,
                40.0
            );
        }
    }
}

#[test]
fn collecting_a_js_style_handle_sends_no_native_release_or_load_request() {
    let (mut js, mut runtime, _elements, mut far) = runtime_over_watching_names(ingredients());
    runtime
        .run_main_thread_script(
            &mut js,
            "globalThis.sheet = __LoadStyleSheet('CSS', '__Card__');",
            "app:///main.js",
        )
        .unwrap();
    assert_eq!(
        preload_url(&mut far),
        "app:///main.js/custom_section/CSS.css"
    );
    runtime
        .evaluate_module(
            &mut js,
            "delete globalThis.sheet;",
            "app:///release.js",
            "collect handle",
        )
        .unwrap();
    runtime.collect_garbage(&mut js).unwrap();
    while let Ok(notice) = far.0.notices.try_recv() {
        assert!(!matches!(
            notice,
            ViewNotice::PreloadSource(_) | ViewNotice::RequestSource { .. }
        ));
    }
}

#[test]
fn load_style_sheet_answers_null_for_a_sheet_the_fetcher_does_not_hold() {
    let asked = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let probe: crate::resource::StyleSheetProbe = {
        let asked = Arc::clone(&asked);
        Arc::new(move |url: &str| {
            asked.lock().unwrap().push(url.to_owned());
            url.starts_with("https://cdn.test/with-css.bundle/")
        })
    };
    let (mut js, mut runtime, _elements, mut far) =
        runtime_over_watching_names_probing(ingredients(), Some(probe));
    runtime
        .run_main_thread_script(
            &mut js,
            r"
            const missing = __LoadStyleSheet('CSS', 'https://cdn.test/no-css.bundle');
            if (missing !== null) throw Error('a missing sheet is null, got ' + JSON.stringify(missing));
            const held = __LoadStyleSheet('CSS', 'https://cdn.test/with-css.bundle');
            if (held === null || held.url !== 'https://cdn.test/with-css.bundle/custom_section/CSS.css')
                throw Error('a held sheet is its handle, got ' + JSON.stringify(held));
        ",
            "app:///main.js",
        )
        .unwrap();
    assert_eq!(
        *asked.lock().unwrap(),
        [
            "https://cdn.test/no-css.bundle/custom_section/CSS.css",
            "https://cdn.test/with-css.bundle/custom_section/CSS.css",
        ]
    );
    let mut preloads = Vec::new();
    while let Ok(notice) = far.0.notices.try_recv() {
        match notice {
            ViewNotice::PreloadSource(crate::resource::SourceRequest::StyleSheet(url)) => {
                preloads.push(url);
            }
            ViewNotice::RequestSource { request, .. } => {
                panic!("no stylesheet may be requested: {request:?}")
            }
            _ => {}
        }
    }
    assert_eq!(
        preloads,
        ["https://cdn.test/with-css.bundle/custom_section/CSS.css"]
    );
}

#[test]
fn one_mts_future_times_out_then_settles_as_a_promise_and_refuses_a_later_wait() {
    let mut engine = crate::test_support::TestViewSpec::new(
        r"
        import { Future } from 'bobcat:future';
        import { testFuture } from 'bobcat-internal:host';

        const slow = new Future(testFuture(200, 'late', false));
        try {
          slow.wait(20);
          console.log('mts the wait answered');
        } catch (error) {
          console.log('mts wait ' + error.name);
        }
        console.log('mts then ' + await slow);
        try {
          slow.wait();
          console.log('mts the third read answered');
        } catch (error) {
          console.log('mts after ' + error.name);
        }
        try {
          await new Future(testFuture(1, 'why', true));
          console.log('mts the rejection resolved');
        } catch (error) {
          console.log('mts catch ' + (error instanceof Error) + ' ' + error.message);
        }
        console.log('mts now ' + new Future(testFuture(1, 'now', false)).wait());
        __CreatePage();
    ",
    )
    .create(Arc::new(NoWakeup));

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut logged = Vec::new();
    while logged.len() < 5 {
        for event in engine.pump() {
            match event {
                crate::EngineEvent::ConsoleMessage { message, .. } => logged.push(message),
                crate::EngineEvent::StartupFailed(error) => panic!("boot failed: {error}"),
                crate::EngineEvent::ScriptRunError(error) | crate::EngineEvent::Panicked(error) => {
                    panic!("the realm failed: {}", error.message)
                }
                _ => {}
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the realm read its Future both ways: {logged:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(
        logged,
        [
            "mts wait TimeoutError",
            "mts then late",
            "mts after TypeError",
            "mts catch true why",
            "mts now now",
        ]
    );
}

#[test]
fn the_main_thread_realm_has_shadow_realms() {
    let (mut js, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js,
            r"
        if (typeof ShadowRealm !== 'function') throw Error('no ShadowRealm: ' + typeof ShadowRealm);
        const realm = new ShadowRealm();
        if (realm.evaluate('1 + 1') !== 2) throw Error('evaluate');
        globalThis.marker = 'parent';
        realm.evaluate('globalThis.marker = \'child\'');
        if (globalThis.marker !== 'parent') throw Error('the child shares the parent global');
        let refused;
        try { realm.evaluate('({})'); } catch (error) { refused = error; }
        if (!(refused instanceof TypeError)) throw Error('an object crossed: ' + refused);
        if (realm.evaluate('f => f(21)')(x => x * 2) !== 42) throw Error('wrapped callback');
        if (typeof realm.evaluate('typeof ShadowRealm') !== 'string'
            || realm.evaluate('typeof ShadowRealm') !== 'function') throw Error('no nested ShadowRealm');
    ",
            "app:///shadow-realm.js",
        )
        .unwrap();
    assert_eq!(runtime.child_realms(), 1);
}

const FRAME_REALM: &str = r"
async function frameRealm() {
    const realm = new ShadowRealm();
    await new Promise((resolve, reject) => realm.evaluate(`(resolve, reject) => {
        import('bobcat:runtime').then(() => Promise.all([
            import('bobcat:element'),
            import('bobcat-internal:host'),
        ])).then(
            ([element, host]) => { globalThis.E = element; globalThis.H = host; resolve(); },
            error => reject(String(error && error.message || error)),
        );
    }`)(resolve, reject));
    return realm;
}
";

#[test]
fn the_main_thread_realm_and_a_frame_child_have_abort_controllers() {
    let (mut js, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js,
            &format!(
                r"{FRAME_REALM}
        const controller = new AbortController();
        let heard = '';
        controller.signal.onabort = () => {{ heard = controller.signal.reason.name; }};
        controller.abort();
        if (heard !== 'AbortError') throw Error('main thread: ' + heard);
        if (Object.keys(globalThis).includes('AbortSignal')) throw Error('an enumerable global');
        const realm = await frameRealm();
        if (realm.evaluate('AbortSignal.abort(7).reason') !== 7) throw Error('frame child');
    "
            ),
            "app:///abort.js",
        )
        .unwrap();
}

#[test]
fn a_shadow_realm_links_the_document_built_ins() {
    let (mut js, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js,
            &format!(
                r"{FRAME_REALM}
        import {{ createPage }} from 'bobcat-internal:host';
        const realm = await frameRealm();
        const run = await realm.importValue('bobcat:timers', '__BobcatRunTimer');
        if (typeof run !== 'function') throw Error('bobcat:timers did not link: ' + typeof run);
        if (realm.evaluate('typeof setTimeout') !== 'function') throw Error('no child setTimeout');
        if (realm.evaluate('H.createPage()') !== createPage()) throw Error('two createPages');
        for (const name of ['initData', 'globalProps', 'initialProcessor', 'nativeModuleTable']) {{
            if (realm.evaluate(`H.${{name}}()`) !== undefined) throw Error(name + ' answered');
        }}
        for (const name of ['createWorker', 'sendWorkerMessage', 'terminateWorker', 'resolveUrl']) {{
            if (realm.evaluate(`typeof H.${{name}}`) !== 'function') throw Error(name + ' missing');
        }}
        const worker = await realm.importValue('bobcat-internal', '__BobcatDispatchWorkerEvent');
        if (typeof worker !== 'function') throw Error('bobcat-internal did not link: ' + typeof worker);
        let failed;
        try {{
            await realm.importValue('bobcat:native-modules', 'callNativeModule');
        }} catch (error) {{
            failed = error;
        }}
        if (!(failed instanceof TypeError)) throw Error('native modules linked: ' + failed);
    "
            ),
            "app:///shadow-realm-imports.js",
        )
        .unwrap();
}

#[test]
fn the_page_realm_cannot_close_itself() {
    let (mut js, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js,
            r"
        import { closeRealm, createPage } from 'bobcat-internal:host';
        let refused;
        try { closeRealm(); } catch (error) { refused = error.message; }
        if (refused !== 'the page realm cannot close itself') throw Error(refused);
        if (__GetElementUniqueID(__CreatePage()) !== createPage()) throw Error('two pages');
        globalThis.page = createPage();
    ",
            "app:///page-closes-nothing.js",
        )
        .unwrap();
    assert_eq!(elements.tree().document_element().id(), node_id(2));
}

fn first_frame(tree: &LynxDocument) -> terminus::link::NodeId {
    tree.document_element()
        .children()
        .find(|child| child.tag_name() == Some("frame"))
        .map(terminus::link::Node::id)
        .expect("the page holds a frame")
}

fn frame_page_of(tree: &LynxDocument, frame: terminus::link::NodeId) -> terminus::link::NodeId {
    let page = nested_page(tree, frame).expect("a frame holds its nested page");
    let node = tree.get(page).expect("live");
    assert_eq!(node.tag_name(), Some("page"));
    assert_eq!(node.attribute("part").as_deref(), Some("page"));
    page
}

#[test]
fn a_child_renders_under_the_nested_page_it_was_handed() {
    let (mut js, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js,
            &format!(
                r"{FRAME_REALM}
        const page = __CreatePage();
        const spacer = __CreateView(0);
        __SetInlineStyles(spacer, 'height:20px');
        __AppendElement(page, spacer);
        const frame = __CreateElement('frame', 0);
        __SetInlineStyles(frame, 'width:100px;height:50px');
        __AppendElement(page, frame);
        __FlushElementTree();
        globalThis.realm = await frameRealm();
        const nested = realm.evaluate(`frame => {{
            const page = H.framePage(frame);
            if (H.framePage(frame) !== page) throw Error('framePage moved');
            E.__BobcatUsePageRoot(page);
            const own = E.__CreatePage();
            if (E.__GetElementUniqueID(own) !== page) throw Error('createPage is not the nested page');
            if (E.__CreatePage() !== own) throw Error('two page handles');
            let again;
            try {{ E.__BobcatUsePageRoot(page); }} catch (error) {{ again = error.message; }}
            if (!again.includes('already chosen')) throw Error('chosen twice: ' + again);
            const text = E.__CreateText(0);
            E.__AppendElement(text, E.__CreateRawText('hi'));
            E.__AppendElement(own, text);
            E.__FlushElementTree();
            return page;
        }}`)(__GetElementUniqueID(frame));
        if (typeof nested !== 'number') throw Error('framePage answered ' + nested);
    "
            ),
            "app:///frame-page.js",
        )
        .unwrap();
    let tree = elements.tree();
    let frame = first_frame(&tree);
    let page = frame_page_of(&tree, frame);
    let text = tree
        .get(page)
        .and_then(|page| page.children().find(|child| child.is_element()))
        .map(terminus::link::Node::id)
        .expect("the child's text is under the nested page");
    assert_eq!(
        tree.get(text).and_then(terminus::link::Node::tag_name),
        Some("text")
    );

    let frame_box = tree
        .bounding_client_rect(frame)
        .expect("the frame has a box");
    assert_eq!(
        (
            frame_box.origin.y,
            frame_box.size.width,
            frame_box.size.height
        ),
        (20.0, 100.0, 50.0)
    );
    assert_eq!(
        tree.bounding_client_rect(page).expect("laid out"),
        frame_box,
        "the nested page fills the frame"
    );
    let text_box = tree.bounding_client_rect(text).expect("the text has a box");
    assert!(
        frame_box.contains_rect(&text_box) && text_box.size.height > 0.0,
        "the child's text lays out inside the frame: {text_box:?} in {frame_box:?}"
    );
    assert!(
        !tree.needs_render(),
        "the child's flush committed what it built"
    );
}

#[test]
fn frame_page_refuses_what_is_no_frame() {
    let (mut js, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js,
            r"
        import { createElement, dropElement, framePage } from 'bobcat-internal:host';
        const view = __CreateView(0);
        __AppendElement(__CreatePage(), view);
        const gone = createElement('frame');
        dropElement(gone);
        const outcomes = [__GetElementUniqueID(view), gone, 2 ** 50].map(id => {
            try { return String(framePage(id)); } catch (error) { return 'refused: ' + error.message; }
        });
        const expected = ['requires a frame element', 'stale element id', 'is no element id'];
        expected.forEach((message, index) => {
            if (!outcomes[index].startsWith('refused: ') || !outcomes[index].includes(message))
                throw Error(index + ': ' + outcomes[index]);
        });
        // A detached frame has its nested page already.
        if (!(framePage(createElement('frame')) > 0)) throw Error('a detached frame has no page');
    ",
            "app:///frame-page-refusals.js",
        )
        .unwrap();
}

#[test]
fn frame_page_refuses_past_eight_frames_deep() {
    let (mut js, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js,
            r"
        import { createElement, framePage, insertBefore } from 'bobcat-internal:host';
        const frames = [__CreateElement('frame', 0)];
        __AppendElement(__CreatePage(), frames[0]);
        let parent = framePage(__GetElementUniqueID(frames[0]));
        const ids = [__GetElementUniqueID(frames[0])];
        for (let depth = 2; depth <= 9; ++depth) {
            const frame = createElement('frame');
            insertBefore(parent, frame, undefined);
            ids.push(frame);
            if (depth < 9) parent = framePage(frame);
        }
        let refused;
        try { framePage(ids[8]); } catch (error) { refused = error.message; }
        if (!refused || !refused.includes('frames nest at most 8 deep')) throw Error(refused);
    ",
            "app:///nested-frames.js",
        )
        .unwrap();
}

#[test]
fn a_frames_sheet_styles_its_shadow_tree_alone_until_the_frame_is_reset() {
    for text in [true, false] {
        let (mut js, mut runtime, elements, far) = runtime_over_watching_names(ingredients());
        let mut notices = far.0.notices;
        let host = std::thread::spawn(move || {
            let (url, completion) = requested_stylesheet(&mut notices);
            assert_eq!(url, "app:///frame.css");
            completion.complete(Ok(sheet_source(text, "40px")));
        });
        runtime
            .run_main_thread_script(
                &mut js,
                &format!(
                    r"{FRAME_REALM}
            const page = __CreatePage();
            const box = __CreateView(0);
            __SetClasses(box, 'box');
            __SetInlineStyles(box, 'height:10px');
            __AppendElement(page, box);
            const frame = __CreateElement('frame', 0);
            __SetInlineStyles(frame, 'width:100px;height:50px');
            __AppendElement(page, frame);
            __FlushElementTree();
            globalThis.frame = frame;
            const realm = await frameRealm();
            globalThis.realm = realm;
            realm.evaluate(`frame => {{
                const page = H.framePage(frame);
                E.__BobcatUsePageRoot(page);
                let refused;
                try {{ H.adoptStyleSheet('app:///frame.css', page); }}
                catch (error) {{ refused = error.message; }}
                if (!refused.includes('is not a live shadow root')) throw Error(refused);
                const inner = E.__CreateView(0);
                E.__SetClasses(inner, 'box');
                E.__SetInlineStyles(inner, 'height:10px');
                E.__AppendElement(E.__CreatePage(), inner);
                H.adoptStyleSheet('app:///frame.css', H.parentNode(page));
                E.__FlushElementTree();
            }}`)(__GetElementUniqueID(frame));
        "
                ),
                "app:///frame-sheet.js",
            )
            .unwrap();
        host.join().unwrap();
        let (page, inner) = {
            let tree = elements.tree();
            let frame = first_frame(&tree);
            let page = frame_page_of(&tree, frame);
            let inner = tree.get(page).unwrap().child_ids()[0];
            let outer = node_id(3);
            assert_eq!(
                tree.rounded_layout(inner).unwrap().size.width,
                40.0,
                "text {text}"
            );
            assert_eq!(
                tree.rounded_layout(outer).unwrap().size.width,
                393.0,
                "the host's .box is outside the frame's sheet: text {text}"
            );
            (page, inner)
        };

        runtime
            .evaluate_module(
                &mut js,
                r"
                import { __FlushElementTree, __GetElementUniqueID } from 'bobcat:element';
                import {
                    createElement, framePage, insertBefore, resetFrame, setAttribute,
                } from 'bobcat-internal:host';
                // In the order `bobcat:frame` lets go of a card: the child
                // first, so its handles' drops are silent, then the frame.
                globalThis.realm.evaluate('H.closeRealm()');
                const frameId = __GetElementUniqueID(globalThis.frame);
                resetFrame(frameId);
                // A box the next card would build, through the host alone,
                // under the page the next card's `framePage` reads.
                const next = createElement('view');
                setAttribute(next, 'class', 'box');
                setAttribute(next, 'style', 'height:10px');
                insertBefore(framePage(frameId), next, undefined);
                globalThis.next = next;
                __FlushElementTree();
            ",
                "app:///reset-frame.js",
                "resetting the frame",
            )
            .unwrap();
        let tree = elements.tree();
        assert!(tree.get(inner).is_none(), "the child's box was freed");
        assert!(tree.get(page).is_none(), "and its nested page with it");
        let fresh = frame_page_of(&tree, first_frame(&tree));
        assert_ne!(fresh, page, "the next card's page is a fresh one");
        let next = tree.get(fresh).unwrap().child_ids()[0];
        assert_eq!(
            tree.rounded_layout(next).unwrap().size.width,
            100.0,
            "the frame's sheet is gone with the card: text {text}"
        );
    }
}

#[test]
fn close_realm_retires_the_child_and_silences_its_drops() {
    let (mut js, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js,
            &format!(
                r"{FRAME_REALM}
        globalThis.realm = await frameRealm();
        const before = realm.evaluate(`(() => {{
            try {{ H.dropElement(2 ** 50); return 'dropped'; }} catch (error) {{ return error.message; }}
        }})()`);
        if (!before.includes('is no element id')) throw Error(before);
        realm.evaluate('H.closeRealm()');
        const after = realm.evaluate(`(() => {{
            try {{ return String(H.dropElement(2 ** 50)); }} catch (error) {{ return error.message; }}
        }})()`);
        if (after !== 'undefined') throw Error(after);
    "
            ),
            "app:///close-realm.js",
        )
        .unwrap();
    assert_eq!(runtime.core().children.release_unneeded(), 1);
    assert_eq!(runtime.child_realms(), 0);
}

#[test]
fn dropping_a_frame_frees_its_nested_page() {
    let (mut js, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js,
            r"
        import { createElement, framePage, insertBefore } from 'bobcat-internal:host';
        const page = __CreatePage();
        globalThis.frame = __CreateElement('frame', 0);
        __AppendElement(page, frame);
        insertBefore(framePage(__GetElementUniqueID(frame)), createElement('view'), undefined);
        __RemoveElement(page, frame);
    ",
            "app:///dropped-frame.js",
        )
        .unwrap();
    let (nested, inner) = {
        let tree = elements.tree();
        let page = frame_page_of(&tree, node_id(3));
        (page, tree.get(page).unwrap().child_ids()[0])
    };
    runtime
        .evaluate_module(
            &mut js,
            "globalThis.frame = undefined;",
            "app:///forget-frame.js",
            "letting go of the frame",
        )
        .unwrap();
    runtime.collect_garbage(&mut js).unwrap();
    let tree = elements.tree();
    assert!(tree.get(node_id(3)).is_none(), "the frame was dropped");
    assert!(tree.get(nested).is_none(), "and its nested page with it");
    assert!(tree.get(inner).is_none(), "and what was under the page");
}

#[test]
fn a_frame_realm_closes_only_its_own_listener_names() {
    let (mut js, mut runtime, _elements, mut names) = runtime_over_watching_names(ingredients());
    runtime
        .run_main_thread_script(
            &mut js,
            &format!(
                r"{FRAME_REALM}
        const page = __CreatePage();
        const view = __CreateView(0);
        __AppendElement(page, view);
        __AddEvent(view, 'bindEvent', 'tap', '3:0:bindtap');
        const frame = __CreateElement('frame', 0);
        __AppendElement(page, frame);
        globalThis.realm = await frameRealm();
        realm.evaluate(`frame => {{
            E.__BobcatUsePageRoot(H.framePage(frame));
            const inner = E.__CreateView(0);
            E.__AppendElement(E.__CreatePage(), inner);
            E.__AddEvent(inner, 'bindEvent', 'tap', 'child');
            E.__AddEvent(inner, 'bindEvent', 'tap', null);
            E.__AddEvent(inner, 'bindEvent', 'scroll', 'child');
        }}`)(__GetElementUniqueID(frame));
    "
            ),
            "app:///frame-names.js",
        )
        .unwrap();
    assert!(names.contains("tap"), "the page's tap stays published");
    assert!(names.contains("scroll"), "the child's scroll is published");
    runtime
        .evaluate_module(
            &mut js,
            "globalThis.realm.evaluate('H.closeRealm()');",
            "app:///close-names.js",
            "closing the frame's realm",
        )
        .unwrap();
    assert!(
        !names.contains("scroll"),
        "a closed child's names are unpublished with it, before the release step"
    );
    assert!(names.contains("tap"));
    assert_eq!(runtime.core().children.release_unneeded(), 1);
    assert!(!names.contains("scroll"));
    assert!(
        names.contains("tap"),
        "freeing the child closes nothing more"
    );
}

#[test]
fn segmented_walk_emits_only_listening_steps_and_innermost_target_pairs() {
    let page_realm = RealmId::Page.listener_key();
    let (mut js, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(&mut js, "__CreatePage();", "app:///path-encoding.js")
        .unwrap();
    let (outer, inner, host, shadowed, loose, detached) = {
        let mut document = elements.tree();
        let page = document.document_element().id();
        let outer = document.create_element("view", ());
        let inner = document.create_element("view", ());
        document.append_child(page, outer);
        document.append_child(outer, inner);
        let host = document.create_element("view", ());
        document.append_child(inner, host);
        let shadow = document.attach_shadow(host, terminus::link::ShadowRootMode::Open);
        let shadowed = document.create_element("view", ());
        document.append_child(shadow, shadowed);
        let loose = document.create_element("view", ());
        let detached = document.create_element("view", ());
        document.append_child(loose, detached);
        for node in [outer, loose] {
            document.add_listener(node, "tap", ListenerKinds::PATH_CAPTURE, page_realm);
        }
        (outer, inner, host, shadowed, loose, detached)
    };
    let mut slot = elements.slot.borrow_mut();
    let document = slot.document.as_mut().unwrap();
    for (target, expected_node, expected_target) in [
        (inner, outer, inner),
        (detached, loose, detached),
        (shadowed, outer, host),
    ] {
        assert!(hears_dispatch(document, target, "tap", true, true));
        let steps = document.event_steps(target, true, true);
        let targets = collect_target_pairs(document, &steps);
        assert_eq!(targets[0].0, target, "innermost target comes first");
        assert!(
            steps
                .steps()
                .iter()
                .filter(|step| document.get(step.node).unwrap().is_shadow_root())
                .all(|step| !targets.iter().any(|&(id, _)| id == step.node)),
            "no shadow root in target pairs"
        );
        let mut walk = document.event_walk(&steps, "tap", &EventDetail::None, 0.0);
        let seg = document.advance_segment(&mut walk).expect("one segment");
        assert_eq!(seg.key, page_realm);
        assert_eq!(
            seg.steps
                .iter()
                .map(|s| (s.node, s.target, s.capture))
                .collect::<Vec<_>>(),
            [(expected_node, expected_target, true)]
        );
        assert!(document.advance_segment(&mut walk).is_none());
    }
    let non_composed = document.event_steps(shadowed, true, false);
    let mut non_composed_walk = document.event_walk(&non_composed, "tap", &EventDetail::None, 0.0);
    assert!(
        document.advance_segment(&mut non_composed_walk).is_none(),
        "a non-composed path inside a shadow tree emits no segment for outer realms"
    );
}

#[test]
fn an_event_nothing_on_its_path_listens_for_calls_no_realm() {
    let (mut js, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js,
            r"
        const page = __CreatePage();
        const listening = __CreateView(0);
        const quiet = __CreateView(0);
        __AppendElement(page, listening);
        __AppendElement(page, quiet);
        globalThis.held = [listening, quiet];
        globalThis.runs = 0;
        __AddEventListener(listening, 'tap', () => { runs += 1; }, {});
    ",
            "app:///nothing-on-the-path.js",
        )
        .unwrap();
    let (listening, quiet) = {
        let tree = elements.tree();
        let children = tree.document_element().child_ids().to_vec();
        (children[0], children[1])
    };
    assert!(elements.tree().hears("tap"));
    assert!(
        !runtime
            .dispatch_for_test(&mut js, quiet, &tap(), event_point())
            .expect("dispatch"),
        "no realm was called"
    );
    assert!(
        runtime
            .dispatch_for_test(&mut js, listening, &tap(), event_point())
            .expect("dispatch")
    );
    runtime
        .evaluate_module(
            &mut js,
            "if (globalThis.runs !== 1) throw Error('ran ' + globalThis.runs);",
            "app:///nothing-on-the-path-verify.js",
            "verifying",
        )
        .unwrap();
}

#[test]
fn a_global_registration_alone_calls_its_realm() {
    let (mut js, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js,
            r"
        globalThis.runWorklet = (value, params) => value.body(params[0]);
        globalThis.seen = [];
        const page = __CreatePage();
        const registered = __CreateView(0);
        const elsewhere = __CreateView(0);
        __AppendElement(page, registered);
        __AppendElement(page, elsewhere);
        globalThis.held = [registered, elsewhere];
        __AddEvent(registered, 'global-bindEvent', 'tap', { type: 'worklet', value: {
            body: (e) => seen.push(e.target.uid + '@' + e.currentTarget.uid),
        } });
    ",
            "app:///global-alone.js",
        )
        .unwrap();
    let (registered, elsewhere) = {
        let tree = elements.tree();
        let children = tree.document_element().child_ids().to_vec();
        (children[0], children[1])
    };
    assert!(
        runtime
            .dispatch_for_test(&mut js, elsewhere, &tap(), event_point())
            .expect("dispatch")
    );
    runtime
        .evaluate_module(
            &mut js,
            &format!(
                "if (seen.join('|') !== '{}@{}') throw Error(seen.join('|'));",
                packed_node_id(elsewhere),
                packed_node_id(registered)
            ),
            "app:///global-alone-verify.js",
            "verifying",
        )
        .unwrap();
}

const FRAME_CALLS: &str = r"
globalThis.runWorklet = (value, params) => value.body(params[0]);
globalThis.seen = [];
globalThis.report = (line) => { seen.push(line); };
const line = (label, e) => label + ' ' + e.type + ' ' + e.target.uid +
    (e.detail && e.detail.x !== undefined ? ' ' + e.detail.x + ',' + e.detail.y : '');
const log = (label) => ({ type: 'worklet', value: { body: (e) => report(line(label, e)) } });
const page = __CreatePage();
const spacer = __CreateView(0);
__SetInlineStyles(spacer, 'height:20px');
__AppendElement(page, spacer);
const frame = __CreateElement('frame', 0);
__SetInlineStyles(frame, 'width:100px;height:50px');
__AppendElement(page, frame);
__AddEvent(frame, 'capture-bind', 'tap', log('page-frame'));
__AddEvent(page, 'bindEvent', 'keydown', log('page-key'));
__FlushElementTree();
globalThis.realm = await frameRealm();
realm.evaluate(`(frame, report) => {
    globalThis.runWorklet = (value, params) => value.body(params[0]);
    const line = (label, e) => label + ' ' + e.type + ' ' + e.target.uid +
        (e.detail && e.detail.x !== undefined ? ' ' + e.detail.x + ',' + e.detail.y : '');
    const log = (label) => ({ type: 'worklet', value: { body: (e) => report(line(label, e)) } });
    E.__BobcatUsePageRoot(H.framePage(frame));
    const inner = E.__CreateView(0);
    E.__SetInlineStyles(inner, 'width:100px;height:50px');
    E.__AppendElement(E.__CreatePage(), inner);
    E.__AddEvent(inner, 'bindEvent', 'tap', log('card-inner'));
    E.__AddEvent(inner, 'global-bindEvent', 'keydown', log('card-key'));
    E.__FlushElementTree();
}`)(__GetElementUniqueID(frame), (text) => report(text));
";

fn frame_calls() -> (
    ScriptRuntime,
    MainThreadRuntime,
    DocumentProbe,
    terminus::link::NodeId,
    terminus::link::NodeId,
) {
    let (js, runtime, elements, _, frame, inner) = frame_calls_watching();
    (js, runtime, elements, frame, inner)
}

fn frame_calls_watching() -> (
    ScriptRuntime,
    MainThreadRuntime,
    DocumentProbe,
    PublishedNames,
    terminus::link::NodeId,
    terminus::link::NodeId,
) {
    let (mut js, mut runtime, elements, far) = runtime_over_watching_names(ingredients());
    runtime
        .run_main_thread_script(
            &mut js,
            &format!("{FRAME_REALM}{FRAME_CALLS}"),
            "app:///frame-calls.js",
        )
        .unwrap();
    let (frame, inner) = {
        let tree = elements.tree();
        let frame = first_frame(&tree);
        let page = frame_page_of(&tree, frame);
        (frame, tree.get(page).unwrap().child_ids()[0])
    };
    (js, runtime, elements, far, frame, inner)
}

fn frame_lines(js: &mut ScriptRuntime, runtime: &mut MainThreadRuntime) -> Vec<String> {
    runtime
        .evaluate_module(
            js,
            "import { __SetAttribute, __CreatePage } from 'bobcat:element';
             __SetAttribute(__CreatePage(), 'data-seen', seen.join('|'));
             seen.length = 0;",
            "app:///frame-lines.js",
            "reading what the realms reported",
        )
        .unwrap();
    let probe = runtime.with_document(|tree| {
        tree.document_element()
            .attribute("data-seen")
            .map(std::borrow::Cow::into_owned)
            .unwrap_or_default()
    });
    if probe.is_empty() {
        return Vec::new();
    }
    probe.split('|').map(str::to_owned).collect()
}

fn file_ping_listeners(
    js: &mut ScriptRuntime,
    runtime: &mut MainThreadRuntime,
    frame: terminus::link::NodeId,
    inner: terminus::link::NodeId,
    page_extra: &str,
    card_extra: &str,
) {
    runtime
        .evaluate_module(
            js,
            &format!(
                r"
import {{ __AddEvent, __AddEventListener, __BobcatHandleOf, __CreatePage, __GetChildren }}
    from 'bobcat:element';
const pingLine = (label, e) =>
    label + ' ' + e.type + ' ' + e.target.uid + ' ' + JSON.stringify(e.detail);
globalThis.pingLine = pingLine;
globalThis.spacerHandle = __GetChildren(__CreatePage())[0];
__AddEventListener(__BobcatHandleOf({frame}), 'ping', (e) => {{
    report(pingLine('page-frame', e));
    {page_extra}
}}, {{}});
__AddEvent(spacerHandle, 'global-bindEvent', 'ping', {{
    type: 'worklet',
    value: {{ body: (e) => report(pingLine('page-global', e)) }},
}});
globalThis.realm.evaluate(`(report) => {{
    const pingLine = (label, e) =>
        label + ' ' + e.type + ' ' + e.target.uid + ' ' + JSON.stringify(e.detail);
    globalThis.pingLine = pingLine;
    globalThis.innerHandle = E.__BobcatHandleOf({inner});
    E.__AddEventListener(innerHandle, 'ping', (e) => report(pingLine('card-inner', e)), {{}});
    const details = {{
        plain: () => ({{ n: 5, list: [1, 2] }}),
        refused: () => ({{ n: 1, f() {{}} }}),
    }};
    globalThis.dispatchAt = (uid, name, composed, detail) => {{
        try {{
            return String(E.__DispatchEvent(
                E.__BobcatHandleOf(uid),
                E.__CreateEvent(0, name, {{ bubbles: true, composed }}, details[detail]()),
            ));
        }} catch (error) {{
            return error.constructor.name + ': ' + error.message;
        }}
    }};
    {card_extra}
}}`)((text) => report(text));
",
                frame = packed_node_id(frame),
                inner = packed_node_id(inner),
            ),
            "app:///ping-listeners.js",
            "filing the ping listeners",
        )
        .unwrap();
}

fn card_pings(
    js: &mut ScriptRuntime,
    runtime: &mut MainThreadRuntime,
    inner: terminus::link::NodeId,
    composed: bool,
    detail: &str,
) {
    runtime
        .evaluate_module(
            js,
            &format!(
                "report('card-answer ' + globalThis.realm.evaluate(
                     'dispatchAt({inner}, \"ping\", {composed}, \"{detail}\")'));",
                inner = packed_node_id(inner),
            ),
            "app:///card-pings.js",
            "dispatching the card's ping",
        )
        .unwrap();
}

fn listener_failures(far: &mut PublishedNames) -> Vec<String> {
    std::iter::from_fn(|| far.0.notices.try_recv().ok())
        .filter_map(|notice| match notice {
            ViewNotice::Engine(crate::EngineEvent::ListenerFailed(error)) => {
                Some(error.message.to_string())
            }
            _ => None,
        })
        .collect()
}

#[test]
fn a_cards_composed_synthetic_event_bubbles_from_card_to_page() {
    let (mut js, mut runtime, _elements, mut far, frame, inner) = frame_calls_watching();
    file_ping_listeners(&mut js, &mut runtime, frame, inner, "", "");
    card_pings(&mut js, &mut runtime, inner, true, "plain");
    let detail = r#"{"n":5,"list":[1,2]}"#;
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [
            format!("card-inner ping {} {detail}", packed_node_id(inner)),
            format!("page-frame ping {} {detail}", packed_node_id(frame)),
            format!("page-global ping {} {detail}", packed_node_id(frame)),
            "card-answer true".to_owned(),
        ]
    );
    assert_eq!(listener_failures(&mut far), [] as [String; 0]);
}

#[test]
fn a_cards_non_composed_synthetic_event_stays_in_the_card() {
    let (mut js, mut runtime, _elements, frame, inner) = frame_calls();
    file_ping_listeners(&mut js, &mut runtime, frame, inner, "", "");
    card_pings(&mut js, &mut runtime, inner, false, "plain");
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [
            format!(
                "card-inner ping {} {}",
                packed_node_id(inner),
                r#"{"n":5,"list":[1,2]}"#
            ),
            "card-answer true".to_owned(),
        ]
    );
}

#[test]
fn a_pages_synthetic_event_outside_a_frame_does_not_call_its_card() {
    let (mut js, mut runtime, elements, frame, inner) = frame_calls();
    file_ping_listeners(
        &mut js,
        &mut runtime,
        frame,
        inner,
        "",
        "E.__AddEvent(innerHandle, 'global-bindEvent', 'ping', {
             type: 'worklet', value: { body: (e) => report(pingLine('card-global', e)) },
         });",
    );
    let spacer = elements.tree().document_element().child_ids()[0];
    runtime
        .evaluate_module(
            &mut js,
            "import { __CreateEvent, __DispatchEvent } from 'bobcat:element';
             report('page-answer ' + __DispatchEvent(
                 spacerHandle, __CreateEvent(0, 'ping', { bubbles: true, composed: true }, {})));",
            "app:///page-pings.js",
            "dispatching the page's ping",
        )
        .unwrap();
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [
            format!("page-global ping {} {{}}", packed_node_id(spacer)),
            "page-answer true".to_owned(),
        ]
    );
}

#[test]
fn a_throwing_listener_of_another_realm_is_reported_and_the_dispatch_goes_on() {
    let (mut js, mut runtime, _elements, mut far, frame, inner) = frame_calls_watching();
    file_ping_listeners(
        &mut js,
        &mut runtime,
        frame,
        inner,
        "throw new Error('the page listener failed');",
        "",
    );
    card_pings(&mut js, &mut runtime, inner, true, "plain");
    let detail = r#"{"n":5,"list":[1,2]}"#;
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [
            format!("card-inner ping {} {detail}", packed_node_id(inner)),
            format!("page-frame ping {} {detail}", packed_node_id(frame)),
            "card-answer true".to_owned(),
        ]
    );
    let failures = listener_failures(&mut far);
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(
        failures[0].contains("delivering an event")
            && failures[0].contains("the page listener failed"),
        "{failures:?}"
    );
}

#[test]
fn a_listener_of_another_realm_dispatches_into_the_dispatching_realm_again() {
    let (mut js, mut runtime, _elements, mut far, frame, inner) = frame_calls_watching();
    file_ping_listeners(
        &mut js,
        &mut runtime,
        frame,
        inner,
        "const { __CreateEvent, __DispatchEvent } = globalThis.papi;
         __DispatchEvent(spacerHandle, __CreateEvent(0, 'keyup', { bubbles: true }, { k: 1 }));",
        &format!(
            "E.__AddEventListener(innerHandle, 'pong', (e) => report(pingLine('card-pong', e)), {{}});
             E.__AddEvent(innerHandle, 'global-bindEvent', 'keyup', {{
                 type: 'worklet',
                 value: {{ body: (e) => {{
                     report(pingLine('card-keyup', e));
                     report('card-pong-answer ' + dispatchAt({inner}, 'pong', false, 'plain'));
                 }} }},
             }});",
            inner = packed_node_id(inner)
        ),
    );
    runtime
        .evaluate_module(
            &mut js,
            "import * as papi from 'bobcat:element'; globalThis.papi = papi;",
            "app:///papi-global.js",
            "exposing the PAPI",
        )
        .unwrap();
    card_pings(&mut js, &mut runtime, inner, true, "plain");
    let detail = r#"{"n":5,"list":[1,2]}"#;
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [
            format!("card-inner ping {} {detail}", packed_node_id(inner)),
            format!("page-frame ping {} {detail}", packed_node_id(frame)),
            format!("card-keyup keyup {} {{\"k\":1}}", packed_node_id(inner)),
            format!("card-pong pong {} {detail}", packed_node_id(inner)),
            "card-pong-answer true".to_owned(),
            format!("page-global ping {} {detail}", packed_node_id(frame)),
            "card-answer true".to_owned(),
        ]
    );
    assert_eq!(listener_failures(&mut far), [] as [String; 0]);
}

#[test]
fn a_synthetic_detail_the_clone_refuses_throws_at_the_dispatch() {
    let (mut js, mut runtime, _elements, frame, inner) = frame_calls();
    file_ping_listeners(&mut js, &mut runtime, frame, inner, "", "");
    card_pings(&mut js, &mut runtime, inner, true, "refused");
    let lines = frame_lines(&mut js, &mut runtime);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].starts_with("card-answer TypeError"), "{lines:?}");
}

#[test]
fn a_realm_closed_or_released_before_its_call_is_skipped() {
    let (mut js, mut runtime, _elements, mut far, _frame, inner) = frame_calls_watching();
    runtime
        .evaluate_module(
            &mut js,
            &format!(
                r"
import {{ __AddEvent, __CreatePage }} from 'bobcat:element';
{FRAME_REALM}
__AddEvent(__CreatePage(), 'global-bindEvent', 'keyup', {{
    type: 'worklet',
    value: {{ body: () => {{
        report('page-keyup');
        if (!globalThis.closed) {{
            globalThis.closed = true;
            globalThis.realm.evaluate('H.closeRealm()');
        }}
    }} }},
}});
globalThis.realm.evaluate(`(report) => {{
    E.__AddEvent(E.__BobcatHandleOf({inner}), 'global-bindEvent', 'keyup', {{
        type: 'worklet', value: {{ body: () => report('card-keyup') }},
    }});
}}`)((text) => report(text));
globalThis.other = await frameRealm();
other.evaluate(`(report) => {{
    globalThis.runWorklet = (value, params) => value.body(params[0]);
    const own = E.__CreateView(0);
    E.__AddEvent(own, 'global-bindEvent', 'keyup', {{
        type: 'worklet', value: {{ body: () => report('other-keyup') }},
    }});
    globalThis.keyup = () => String(E.__DispatchEvent(own, E.__CreateEvent(0, 'keyup', {{ bubbles: true }}, {{}})));
}}`)((text) => report(text));
",
                inner = packed_node_id(inner)
            ),
            "app:///closing-keyup.js",
            "filing the keyup handlers",
        )
        .unwrap();
    let keyup = |js: &mut ScriptRuntime, runtime: &mut MainThreadRuntime| {
        runtime
            .evaluate_module(
                js,
                "report('other-answer ' + globalThis.other.evaluate('keyup()'));",
                "app:///other-keyup.js",
                "dispatching the other child's keyup",
            )
            .unwrap();
        frame_lines(js, runtime)
    };
    let expected = ["page-keyup", "other-keyup", "other-answer true"];
    assert_eq!(keyup(&mut js, &mut runtime), expected);
    assert_eq!(
        runtime.core().children.release_unneeded(),
        1,
        "the closed card is freed"
    );
    assert_eq!(keyup(&mut js, &mut runtime), expected);
    assert_eq!(listener_failures(&mut far), [] as [String; 0]);
}

#[test]
fn a_throwing_listener_of_the_dispatching_realm_is_reported_and_the_dispatch_answers_true() {
    let (mut js, mut runtime, _elements, mut far, frame, inner) = frame_calls_watching();
    file_ping_listeners(
        &mut js,
        &mut runtime,
        frame,
        inner,
        "",
        "E.__AddEventListener(innerHandle, 'ping', () => { throw new Error('the card listener failed'); }, {});",
    );
    card_pings(&mut js, &mut runtime, inner, true, "plain");
    let detail = r#"{"n":5,"list":[1,2]}"#;
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [
            format!("card-inner ping {} {detail}", packed_node_id(inner)),
            format!("page-frame ping {} {detail}", packed_node_id(frame)),
            format!("page-global ping {} {detail}", packed_node_id(frame)),
            "card-answer true".to_owned(),
        ]
    );
    let failures = listener_failures(&mut far);
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(
        failures[0].contains("delivering an event")
            && failures[0].contains("the card listener failed"),
        "{failures:?}"
    );
}

#[test]
fn a_dispatch_reaches_a_card_whose_timer_callback_is_running() {
    let (mut js, mut runtime, _elements, mut far, frame, inner) = frame_calls_watching();
    file_ping_listeners(
        &mut js,
        &mut runtime,
        frame,
        inner,
        "const { __CreateEvent, __DispatchEvent } = globalThis.papi;
         __DispatchEvent(spacerHandle, __CreateEvent(0, 'keyup', { bubbles: true }, { k: 1 }));",
        &format!(
            "E.__AddEvent(innerHandle, 'global-bindEvent', 'keyup', {{
                 type: 'worklet',
                 value: {{ body: (e) => report(pingLine('card-keyup', e)) }},
             }});
             setTimeout(() => report('card-answer ' + dispatchAt({inner}, 'ping', true, 'plain')), 0);",
            inner = packed_node_id(inner)
        ),
    );
    runtime
        .evaluate_module(
            &mut js,
            "import * as papi from 'bobcat:element'; globalThis.papi = papi;",
            "app:///papi-global.js",
            "exposing the PAPI",
        )
        .unwrap();
    assert!(runtime.run_due_timers(&mut js).is_empty());
    let detail = r#"{"n":5,"list":[1,2]}"#;
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [
            format!("card-inner ping {} {detail}", packed_node_id(inner)),
            format!("page-frame ping {} {detail}", packed_node_id(frame)),
            format!("card-keyup keyup {} {{\"k\":1}}", packed_node_id(inner)),
            format!("page-global ping {} {detail}", packed_node_id(frame)),
            "card-answer true".to_owned(),
        ]
    );
    assert_eq!(listener_failures(&mut far), [] as [String; 0]);
}

#[test]
fn a_nested_synthetic_dispatch_walks_its_own_object_and_keeps_the_outer_one() {
    let (mut js, mut runtime, _elements, mut far, frame, inner) = frame_calls_watching();
    file_ping_listeners(
        &mut js,
        &mut runtime,
        frame,
        inner,
        "",
        &format!(
            "const ping = E.__CreateEvent(0, 'ping', {{ bubbles: true }}, {{}});
             const pong = E.__CreateEvent(0, 'pong', {{ bubbles: true }}, {{}});
             const nested = E.__CreatePage();
             E.__AddEventListener(nested, 'ping', (e) => report('ping-capture ' + (e === ping)),
                 {{ capture: true }});
             E.__AddEventListener(innerHandle, 'pong', (e) => report('pong-inner ' + (e === pong)), {{}});
             E.__AddEventListener(innerHandle, 'ping', (e) => {{
                 report('ping-own ' + (e === ping));
                 E.__DispatchEvent(innerHandle, pong);
                 E.__StopPropagation(ping);
             }}, {{}});
             E.__AddEventListener(nested, 'ping', () => report('ping-bubble'), {{}});
             globalThis.dispatchPing = () =>
                 String(E.__DispatchEvent(E.__BobcatHandleOf({inner}), ping));",
            inner = packed_node_id(inner)
        ),
    );
    runtime
        .evaluate_module(
            &mut js,
            "report('card-answer ' + globalThis.realm.evaluate('dispatchPing()'));",
            "app:///card-pings-own.js",
            "dispatching the card's own ping",
        )
        .unwrap();
    let detail = "{}";
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [
            "ping-capture true".to_owned(),
            format!("card-inner ping {} {detail}", packed_node_id(inner)),
            "ping-own true".to_owned(),
            "pong-inner true".to_owned(),
            "card-answer true".to_owned(),
        ]
    );
    assert_eq!(listener_failures(&mut far), [] as [String; 0]);
}

#[test]
fn a_synthetic_event_no_realm_hears_still_reaches_the_components() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  globalThis.build = function () {
                    const outer = __CreateElement('x-synthetic', 0);
                    const inner = __CreateView(0);
                    __AppendElement(page, outer);
                    __AppendElement(outer, inner);
                    __SetID(inner, 'inner');
                    globalThis.held = [page, outer, inner];
                  };
                };
                ",
            "app:///synthetic-unheard.js",
        )
        .expect("main-thread script");
    let log = Rc::new(RefCell::new(Vec::new()));
    let events = runtime.slot.borrow().component_events.clone();
    elements.tree().define(
        "x-synthetic",
        Box::new(SyntheticEventProbe {
            log: Rc::clone(&log),
            events,
        }),
    );
    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { __CreateEvent, __DispatchEvent } from 'bobcat:element';
                globalThis.build();
                const event = __CreateEvent(0, 'custom', { bubbles: true }, { item: 7 });
                if (__DispatchEvent(held[2], event) !== true) {
                  throw new Error('a dispatch nothing cancels answers true');
                }
                if (event.target !== null) {
                  throw new Error('no walk of this realm set a target');
                }
                ",
            "app:///synthetic-unheard-dispatch.js",
            "dispatching",
        )
        .expect("the dispatch");
    assert_eq!(*log.borrow(), ["custom:Capturing:inner:true"]);
}

#[test]
fn a_routed_events_realm_calls_each_end_in_that_realms_checkpoint() {
    let (mut js, mut runtime, _elements, frame, inner) = frame_calls();
    runtime
        .evaluate_module(
            &mut js,
            &format!(
                "import {{ __AddEventListener, __BobcatHandleOf }} from 'bobcat:element';
                 __AddEventListener(__BobcatHandleOf({frame}), 'tap', () => {{
                     Promise.resolve().then(() => report('page-job'));
                 }}, {{ capture: true }});",
                frame = packed_node_id(frame)
            ),
            "app:///page-job.js",
            "filing the page's job",
        )
        .unwrap();
    assert!(
        runtime
            .dispatch_for_test(&mut js, inner, &tap(), Point2D::new(30.0, 40.0))
            .expect("dispatch")
    );
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [
            format!("page-frame tap {} 30,40", packed_node_id(frame)),
            "page-job".to_owned(),
            format!("card-inner tap {} 30,20", packed_node_id(inner)),
        ]
    );
}

#[test]
fn a_cards_bindtap_is_called_in_its_own_realm_after_the_pages_walk() {
    let (mut js, mut runtime, _elements, frame, inner) = frame_calls();
    assert!(
        runtime
            .dispatch_for_test(&mut js, inner, &tap(), Point2D::new(30.0, 40.0))
            .expect("dispatch")
    );
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [
            format!("page-frame tap {} 30,40", packed_node_id(frame)),
            format!("card-inner tap {} 30,20", packed_node_id(inner)),
        ]
    );
}

#[test]
fn a_key_calls_every_realm_that_registered_it() {
    let (mut js, mut runtime, _elements, _frame, inner) = frame_calls();
    let payload = InputEventPayload {
        detail: terminus::link::event::EventDetail::Key {
            key: Arc::from("a"),
            code: Arc::from("KeyA"),
            repeat: false,
            modifiers: terminus::link::input::Modifiers::default(),
            text: None,
        },
        timestamp: 0.0,
    };
    let mut dispatch_failures = Vec::new();
    runtime.dispatch_input_event(
        &mut js,
        terminus::link::NodeId::DOCUMENT_ELEMENT,
        "keydown",
        &payload,
        None,
        &mut dispatch_failures,
    );
    assert!(
        dispatch_failures.is_empty(),
        "dispatch: {dispatch_failures:?}"
    );
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [
            format!(
                "page-key keydown {}",
                packed_node_id(terminus::link::NodeId::DOCUMENT_ELEMENT)
            ),
            format!("card-key keydown {}", packed_node_id(inner)),
        ]
    );
}

#[test]
fn a_cards_global_registration_does_not_hear_a_tap_outside_its_frame() {
    let (mut js, mut runtime, elements, _frame, inner) = frame_calls();
    runtime
        .evaluate_module(
            &mut js,
            &format!(
                "globalThis.realm.evaluate(`(report) => {{
                    const inner = E.__BobcatHandleOf({inner});
                    E.__AddEvent(inner, 'global-bindEvent', 'tap', {{ type: 'worklet', value: {{
                        body: (e) => report('card-global ' + e.type + ' ' + e.target.uid),
                    }} }});
                }}`)((text) => report(text));",
                inner = packed_node_id(inner)
            ),
            "app:///card-global-tap.js",
            "filing the card's global tap",
        )
        .unwrap();
    let spacer = elements.tree().document_element().child_ids()[0];
    assert!(
        !runtime
            .dispatch_for_test(&mut js, spacer, &tap(), Point2D::new(5.0, 5.0))
            .expect("dispatch"),
        "no realm was called"
    );
    assert_eq!(frame_lines(&mut js, &mut runtime), Vec::<String>::new());

    runtime
        .dispatch_for_test(&mut js, inner, &tap(), Point2D::new(30.0, 40.0))
        .expect("dispatch");
    assert_eq!(
        frame_lines(&mut js, &mut runtime).last(),
        Some(&format!("card-global tap {}", packed_node_id(inner)))
    );
}

#[test]
fn a_page_global_registration_hears_a_tap_inside_a_card() {
    let (mut js, mut runtime, elements, frame, inner) = frame_calls();
    let spacer = elements.tree().document_element().child_ids()[0];
    runtime
        .evaluate_module(
            &mut js,
            &format!(
                "import {{ __AddEvent, __BobcatHandleOf }} from 'bobcat:element';
                 __AddEvent(__BobcatHandleOf({spacer}), 'global-bindEvent', 'tap', {{
                     type: 'worklet',
                     value: {{ body: (e) => report('page-global ' + e.type + ' ' + e.target.uid) }},
                 }});",
                spacer = packed_node_id(spacer)
            ),
            "app:///page-global-tap.js",
            "filing the page's global tap",
        )
        .unwrap();
    runtime
        .dispatch_for_test(&mut js, inner, &tap(), Point2D::new(30.0, 40.0))
        .expect("dispatch");
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [
            format!("page-frame tap {} 30,40", packed_node_id(frame)),
            format!("card-inner tap {} 30,20", packed_node_id(inner)),
            format!("page-global tap {}", packed_node_id(frame)),
        ]
    );
}

#[test]
fn close_realm_clears_the_childs_rows() {
    let (mut js, mut runtime, elements, frame, inner) = frame_calls();
    let child = RealmId::Child(runtime.core().children.keys()[0]).listener_key();
    let card_rows = |elements: &DocumentProbe| {
        let tree = elements.tree();
        let steps = tree.event_steps(inner, true, true);
        (
            tree.listeners_on_path(&steps, "tap").contains(&child),
            tree.global_registrants("keydown").contains(&child),
        )
    };
    assert_eq!(card_rows(&elements), (true, true));
    runtime
        .evaluate_module(
            &mut js,
            "globalThis.realm.evaluate('H.closeRealm()');",
            "app:///close-frame-calls.js",
            "closing the card's realm",
        )
        .unwrap();
    assert_eq!(card_rows(&elements), (false, false));

    runtime
        .dispatch_for_test(&mut js, inner, &tap(), Point2D::new(30.0, 40.0))
        .expect("dispatch");
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [format!("page-frame tap {} 30,40", packed_node_id(frame))]
    );
}

fn frame_calls_with_a_next_card() -> (
    ScriptRuntime,
    MainThreadRuntime,
    DocumentProbe,
    PublishedNames,
    terminus::link::NodeId,
    terminus::link::NodeId,
) {
    let (mut js, mut runtime, elements, names) = runtime_over_watching_names(ingredients());
    runtime
        .run_main_thread_script(
            &mut js,
            &format!(
                "{FRAME_REALM}{FRAME_CALLS}
const global = `(label, report) => ({{ type: 'worklet', value: {{ body: (e) => report(
    label + ' ' + e.type + ' ' +
    (e.target.uid === e.currentTarget.uid ? 'own' : e.target.uid)) }} }})`;
realm.evaluate(`(report) => {{
    const global = ${{global}};
    E.__AddEvent(E.__CreatePage(), 'bindEvent', 'longpress', {{ type: 'worklet', value: {{}} }});
    E.__AddEvent(E.__CreatePage(), 'global-bindEvent', 'tap', global('old-global', report));
}}`)((text) => report(text));
globalThis.next = await frameRealm();
next.evaluate(`(report) => {{
    globalThis.runWorklet = (value, params) => value.body(params[0]);
    globalThis.report = report;
    globalThis.global = ${{global}};
}}`)((text) => report(text));
"
            ),
            "app:///reset-frame-rows.js",
        )
        .unwrap();
    let (frame, nested) = {
        let tree = elements.tree();
        let frame = first_frame(&tree);
        (frame, frame_page_of(&tree, frame))
    };
    (js, runtime, elements, names, frame, nested)
}

#[test]
fn reset_frame_frees_the_old_cards_page_and_its_rows_with_it() {
    let (mut js, mut runtime, elements, mut names, frame, nested) = frame_calls_with_a_next_card();
    let inner = elements.tree().get(nested).unwrap().child_ids()[0];
    let keys = runtime.core().children.keys();
    let (old, next) = (
        RealmId::Child(keys[0]).listener_key(),
        RealmId::Child(keys[1]).listener_key(),
    );
    assert!(
        names.contains("longpress"),
        "the old card's own name is published"
    );
    let tap_rows = |key| {
        let tree = elements.tree();
        let steps = tree.event_steps(inner, true, true);
        (
            tree.listeners_on_path(&steps, "tap").contains(&key),
            tree.global_registrants("tap").contains(&key),
        )
    };
    assert_eq!(tap_rows(old), (true, true));
    assert_eq!(tap_rows(next), (false, false));

    runtime
        .evaluate_module(
            &mut js,
            &format!(
                "import {{ resetFrame }} from 'bobcat-internal:host';
                 import {{ __FlushElementTree }} from 'bobcat:element';
                 resetFrame({});
                 __FlushElementTree();",
                packed_node_id(frame)
            ),
            "app:///reset-frame.js",
            "resetting the frame",
        )
        .unwrap();
    for name in ["tap", "keydown", "longpress"] {
        let tree = elements.tree();
        assert!(
            !tree.has_listener(inner, name)
                && !tree.has_listener(nested, name)
                && !tree.global_registrants(name).contains(&old),
            "{name}"
        );
    }
    assert!(
        !names.contains("longpress"),
        "a name only the old card held is no longer routed by the painter"
    );
    assert!(names.contains("tap"), "the page's own stays");
    let fresh = {
        let tree = elements.tree();
        assert!(tree.get(nested).is_none(), "the old card's page was freed");
        assert!(tree.get(inner).is_none(), "and what was under it");
        frame_page_of(&tree, frame)
    };
    assert_ne!(fresh, nested, "the next card gets a page of its own");
    assert_eq!(
        runtime.core().children.release_unneeded(),
        0,
        "the old card's realm is neither closed nor freed"
    );

    runtime
        .dispatch_for_test(&mut js, fresh, &tap(), Point2D::new(30.0, 40.0))
        .expect("dispatch");
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [format!("page-frame tap {} 30,40", packed_node_id(frame))]
    );

    runtime
        .evaluate_module(
            &mut js,
            &format!(
                "globalThis.next.evaluate(`frame => {{
                     E.__BobcatUsePageRoot(H.framePage(frame));
                     report('next-page ' + E.__GetElementUniqueID(E.__CreatePage()));
                     E.__AddEvent(E.__CreatePage(), 'global-bindEvent', 'tap',
                         global('next-global', report));
                 }}`)({});",
                packed_node_id(frame)
            ),
            "app:///next-page.js",
            "booting the next card's page",
        )
        .unwrap();
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [format!("next-page {}", packed_node_id(fresh))]
    );
    runtime
        .dispatch_for_test(&mut js, fresh, &tap(), Point2D::new(30.0, 40.0))
        .expect("dispatch");
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [
            format!("page-frame tap {} 30,40", packed_node_id(frame)),
            "next-global tap own".to_owned(),
        ]
    );
}

#[test]
fn a_realm_whose_steps_an_earlier_listener_freed_is_not_called() {
    let (mut js, mut runtime, elements, frame, inner) = frame_calls();
    let child = RealmId::Child(runtime.core().children.keys()[0]).listener_key();
    runtime
        .evaluate_module(
            &mut js,
            &format!(
                "import {{ __AddEventListener, __BobcatHandleOf }} from 'bobcat:element';
                 const free = globalThis.realm.evaluate(`id => {{
                     E.__RemoveElement(E.__CreatePage(), E.__BobcatHandleOf(id));
                     H.dropElement(id);
                 }}`);
                 __AddEventListener(__BobcatHandleOf({frame}), 'tap', () => free({inner}),
                     {{ capture: true }});",
                frame = packed_node_id(frame),
                inner = packed_node_id(inner),
            ),
            "app:///free-on-tap.js",
            "filing a listener that frees the card's view",
        )
        .unwrap();
    runtime
        .dispatch_for_test(&mut js, inner, &tap(), Point2D::new(30.0, 40.0))
        .expect("nothing fails");
    assert!(
        elements.tree().get(inner).is_none(),
        "the listener freed it"
    );
    let tree = elements.tree();
    assert!(
        !tree.has_listener(inner, "tap") && !tree.global_registrants("tap").contains(&child),
        "the card's rows went with its node"
    );
    drop(tree);
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [format!("page-frame tap {} 30,40", packed_node_id(frame))]
    );
}

#[test]
fn a_throw_preserves_stop_and_never_reopens_a_failed_realm() {
    for stop in [
        "",
        "event.stopPropagation()",
        "event.stopImmediatePropagation()",
    ] {
        let (mut js, mut runtime, _elements, frame, inner) = frame_calls();
        runtime.evaluate_module(&mut js, &format!(
            r"import {{ __AddEventListener, __AddEvent, __BobcatHandleOf }} from 'bobcat:element';
            const frame = __BobcatHandleOf({});
            __AddEventListener(frame, 'tap', event => {{
              {stop};
              throw Error('capture failed');
            }}, {{capture: true}});
            __AddEventListener(frame, 'tap', () => report('page bubble'), {{}});
            __AddEvent(frame, 'global-bindEvent', 'tap', {{
              type: 'worklet', value: {{body: () => report('page global')}}
            }});", packed_node_id(frame)), "app:///stop-throw.js", "adding listeners").unwrap();
        let errors = runtime
            .dispatch_for_test(&mut js, inner, &tap(), Point2D::new(30.0, 40.0))
            .expect_err("the original exception must still be reported");
        assert_eq!(errors.len(), 1);
        assert!(errors[0].to_string().contains("capture failed"));
        let mut expected = vec![format!("page-frame tap {} 30,40", packed_node_id(frame))];
        if stop.is_empty() {
            expected.push(format!("card-inner tap {} 30,20", packed_node_id(inner)));
        }
        assert_eq!(frame_lines(&mut js, &mut runtime), expected);
    }
}

#[test]
fn a_stop_still_runs_a_newly_registered_global_on_the_same_event() {
    let (mut js, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js,
            r"
        globalThis.seen = [];
        globalThis.runWorklet = (value, params) => value.body(params[0]);
        globalThis.renderPage = () => {
          const page = __CreatePage('card', 0);
          const child = __CreateView(0);
          __AppendElement(page, child);
          __AddEventListener(child, 'tap', event => {
            event.stopPropagation();
            __AddEvent(page, 'global-bindEvent', 'tap', {
              type: 'worklet', value: {body: e => seen.push(e === event ? 'same' : 'new')}
            });
          }, {});
          __AddEventListener(page, 'tap', () => seen.push('bubble'), {});
        };
    ",
            "app:///stop-open-global.js",
        )
        .unwrap();
    runtime
        .dispatch_for_test(
            &mut js,
            first_card_element(&elements),
            &tap(),
            event_point(),
        )
        .unwrap();
    assert_eq!(frame_lines(&mut js, &mut runtime), ["same"]);
}

#[test]
fn folded_segment_does_not_run_a_global_from_a_different_tree() {
    let (mut js, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js,
            r"
        globalThis.seen = [];
        globalThis.runWorklet = (value, params) => value.body(params[0]);
        globalThis.renderPage = () => {
          const page = __CreatePage('card', 0);
          globalThis.detached = __CreateView(0);
          __AddEvent(page, 'global-bindEvent', 'ping', {
            type: 'worklet', value: {body: () => seen.push('global')}
          });
          __AddEventListener(detached, 'ping', () => seen.push('local'), {});
        };
    ",
            "app:///detached-global.js",
        )
        .unwrap();
    runtime
        .evaluate_module(
            &mut js,
            r"
        import { __CreateEvent, __DispatchEvent } from 'bobcat:element';
        __DispatchEvent(detached, __CreateEvent(0, 'ping', { bubbles: true }, {}));
    ",
            "app:///detached-dispatch.js",
            "dispatching",
        )
        .unwrap();
    assert_eq!(frame_lines(&mut js, &mut runtime), ["local"]);
}

#[test]
fn a_realm_that_throws_does_not_keep_the_next_from_hearing_the_event() {
    let (mut js, mut runtime, _elements, frame, inner) = frame_calls();
    runtime
        .evaluate_module(
            &mut js,
            "import { __AddEventListener, __GetElementUniqueID } from 'bobcat:element';
             import { __BobcatHandleOf } from 'bobcat:element';
             const frame = __BobcatHandleOf(FRAME);
             __AddEventListener(frame, 'tap', () => { throw Error('page listener'); },
                 { capture: true });"
                .replace("FRAME", &packed_node_id(frame).to_string())
                .as_str(),
            "app:///throwing-page.js",
            "filing a throwing listener",
        )
        .unwrap();
    let failed = runtime
        .dispatch_for_test(&mut js, inner, &tap(), Point2D::new(30.0, 40.0))
        .expect_err("the page listener threw");
    let failures: Vec<MainThreadError> = failed;
    assert_eq!(failures.len(), 1);
    assert!(
        failures[0].to_string().contains("page listener"),
        "{}",
        failures[0]
    );
    let lines = frame_lines(&mut js, &mut runtime);
    assert!(
        lines.contains(&format!("card-inner tap {} 30,20", packed_node_id(inner))),
        "{lines:?}"
    );
}

#[test]
fn exposure_follows_every_realms_rows_for_an_element() {
    let (mut js, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js,
            &format!(
                r"{FRAME_REALM}
        const page = __CreatePage();
        const view = __CreateView(0);
        __AppendElement(page, view);
        globalThis.view = view;
        globalThis.listener = () => {{}};
        __AddEventListener(view, 'bobcat:exposure', listener, {{}});
        globalThis.realm = await frameRealm();
        realm.evaluate(`id => H.listenerOpened(id, 'bobcat:exposure', 4)`)(__GetElementUniqueID(view));
        __RemoveEventListener(view, 'bobcat:exposure', listener, {{}});
    "
            ),
            "app:///exposure-two-realms.js",
        )
        .unwrap();
    let view = first_card_element(&elements);
    assert!(
        exposure_observer(&elements, view).is_some(),
        "the child's row keeps the element registered"
    );
    runtime
        .evaluate_module(
            &mut js,
            "import { __GetElementUniqueID } from 'bobcat:element';
             globalThis.realm.evaluate(`id => H.listenerClosed(id, 'bobcat:exposure')`)(
                 __GetElementUniqueID(globalThis.view));",
            "app:///exposure-two-realms-close.js",
            "closing the child's row",
        )
        .unwrap();
    assert_eq!(exposure_observer(&elements, view), None);
}

#[test]
fn each_realm_hears_only_its_own_elements_records() {
    let (mut js, mut runtime, _elements, frame, inner) = frame_calls();
    runtime
        .evaluate_module(
            &mut js,
            &format!(
                "import {{ __AddEventListener, __BobcatHandleOf, __SetAttribute }}
                     from 'bobcat:element';
                 const record = (label) => (event) => report(
                     `${{label}} ${{event.target.uid}} ${{event.detail.exposureID}} ${{event.detail.appeared}}`);
                 const frame = __BobcatHandleOf({frame});
                 __SetAttribute(frame, 'exposure-id', 'frame');
                 __AddEventListener(frame, 'bobcat:exposure', record('page'), {{}});
                 realm.evaluate(`(inner, report) => {{
                     const handle = E.__BobcatHandleOf(inner);
                     E.__SetAttribute(handle, 'exposure-id', 'inner');
                     E.__AddEventListener(handle, 'bobcat:exposure', (event) => report(
                         'card ' + event.target.uid + ' ' + event.detail.exposureID + ' ' + event.detail.appeared), {{}});
                 }}`)({inner}, (text) => report(text));",
                frame = packed_node_id(frame),
                inner = packed_node_id(inner),
            ),
            "app:///exposure-two-realm-records.js",
            "filing a record listener in each realm",
        )
        .unwrap();
    runtime.update_intersection_observations();
    let failures = runtime.notify_intersection_observers(&mut js);
    assert!(failures.is_empty());
    assert_eq!(
        frame_lines(&mut js, &mut runtime),
        [
            format!("page {} frame true", packed_node_id(frame)),
            format!("card {} inner true", packed_node_id(inner)),
        ]
    );
}

#[test]
fn a_freed_elements_last_registration_unpublishes_its_name_at_the_next_flush() {
    let (mut js, mut runtime, _elements, mut names) = runtime_over_watching_names(ingredients());
    runtime
        .run_main_thread_script(
            &mut js,
            r"
        import { dropElement } from 'bobcat-internal:host';
        const page = __CreatePage();
        const view = __CreateView(0);
        __AppendElement(page, view);
        __AddEventListener(view, 'longpress', () => {}, {});
        globalThis.view = view;
    ",
            "app:///freed-registration.js",
        )
        .unwrap();
    assert!(names.contains("longpress"));
    runtime
        .evaluate_module(
            &mut js,
            "import { dropElement } from 'bobcat-internal:host';
             import { __CreatePage, __FlushElementTree, __GetElementUniqueID, __RemoveElement }
                 from 'bobcat:element';
             __RemoveElement(__CreatePage(), globalThis.view);
             dropElement(__GetElementUniqueID(globalThis.view));
             __FlushElementTree();",
            "app:///free-the-registration.js",
            "freeing the registered element",
        )
        .unwrap();
    assert!(!names.contains("longpress"));
}

#[test]
fn a_reset_cards_page_takes_its_exposure_registration_with_it() {
    let (mut js, mut runtime, elements, frame, _inner) = frame_calls();
    let nested = frame_page_of(&elements.tree(), frame);
    runtime
        .evaluate_module(
            &mut js,
            &format!(
                "import {{ framePage, listenerOpened }} from 'bobcat-internal:host';
                 globalThis.realm.evaluate(
                     `() => E.__AddEventListener(E.__CreatePage(), 'bobcat:exposure', () => {{}}, {{}})`,
                 )();
                 listenerOpened(framePage({frame}), 'bobcat:exposure', 1);",
                frame = packed_node_id(frame)
            ),
            "app:///expose-the-root.js",
            "listening on the card's page",
        )
        .unwrap();
    assert!(
        exposure_observer(&elements, nested).is_some(),
        "the record listener registers the page for exposure detection"
    );
    runtime
        .evaluate_module(
            &mut js,
            &format!(
                "import {{ resetFrame }} from 'bobcat-internal:host';
                 import {{ __FlushElementTree }} from 'bobcat:element';
                 resetFrame({});
                 __FlushElementTree();",
                packed_node_id(frame)
            ),
            "app:///reset-exposing-frame.js",
            "resetting the frame",
        )
        .unwrap();
    assert!(elements.tree().get(nested).is_none(), "the page was freed");
    assert_eq!(
        exposure_observer(&elements, nested),
        None,
        "and its exposure registration with it"
    );
    let fresh = frame_page_of(&elements.tree(), frame);
    assert!(!elements.tree().has_listener(fresh, "bobcat:exposure"));
    assert_eq!(exposure_observer(&elements, fresh), None);
}

fn routed(names: &mut PublishedNames) -> Vec<String> {
    let mut routed = names.names();
    routed.retain(|name| {
        ["click", "keydown", "keyup"].contains(&name.as_str()) || name.starts_with("pointer")
    });
    routed
}

fn mouse(button: i16, buttons: u16) -> InputEventPayload {
    InputEventPayload {
        detail: EventDetail::Pointer {
            position: Point2D::new(10.0, 10.0),
            id: 1,
            device: terminus::link::input::PointerKind::Mouse,
            button,
            buttons,
        },
        timestamp: 0.0,
    }
}

#[test]
fn an_editing_host_routes_its_names_by_state() {
    let (mut js_runtime, mut runtime, elements, mut names) =
        runtime_over_watching_names(ingredients());
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const host = __CreateView(0);
                  __AppendElement(page, host);
                  globalThis.held = [page, host];
                  __SetInlineStyles(host, 'width:200px;height:40px');
                  __AddEventListener(page, 'pointercancel', () => {}, {});
                  __FlushElementTree();
                };
                ",
            "app:///editing-routes.js",
        )
        .expect("main-thread script");
    runtime.sync_editing_routes();
    assert_eq!(
        routed(&mut names),
        ["click", "pointercancel", "pointerdown"],
        "the page routes the press and the tap with no host yet"
    );

    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { __SetAttribute, __FlushElementTree } from 'bobcat:element';
                __SetAttribute(held[1], 'contenteditable', 'true');
                __FlushElementTree();
                ",
            "app:///editable.js",
            "editing",
        )
        .expect("an attribute write");
    runtime.sync_editing_routes();
    assert_eq!(
        routed(&mut names),
        ["click", "pointercancel", "pointerdown"],
        "an unfocused host adds nothing"
    );

    let host = elements
        .tree()
        .document_element()
        .first_child()
        .expect("the host")
        .id();
    assert!(
        runtime
            .deliver_input_event(&mut js_runtime, host, "pointerdown", &mouse(0, 1), None)
            .is_empty()
    );
    assert_eq!(
        elements.tree().focused(),
        Some(host),
        "the press focused it"
    );
    assert_eq!(
        routed(&mut names),
        [
            "click",
            "pointercancel",
            "pointerdown",
            "pointermove",
            "pointerup"
        ],
        "the press opened the drag at once, inside its own job"
    );
    runtime.sync_editing_routes();
    assert!(names.contains("keydown"), "the focus opens the key");

    assert!(
        runtime
            .deliver_input_event(&mut js_runtime, host, "pointerup", &mouse(0, 0), None)
            .is_empty()
    );
    assert_eq!(
        routed(&mut names),
        ["click", "keydown", "pointercancel", "pointerdown"],
        "the release closed the drag, all but the realm's own name"
    );

    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { __SetAttribute } from 'bobcat:element';
                __SetAttribute(held[1], 'contenteditable', 'false');
                ",
            "app:///uneditable.js",
            "editing",
        )
        .expect("an attribute write");
    runtime.sync_editing_routes();
    assert_eq!(
        routed(&mut names),
        ["click", "pointercancel", "pointerdown"],
        "the last host and the focus it held close the key alone"
    );
}

struct SyntheticEventProbe {
    log: Rc<RefCell<Vec<String>>>,
    events: ComponentEvents,
}

impl terminus::link::CustomElement<()> for SyntheticEventProbe {
    fn observed_events(&self) -> &'static [&'static str] {
        &["custom"]
    }

    fn handle_event(
        &self,
        document: &mut LynxDocument,
        _element: terminus::link::NodeId,
        event: &mut terminus::link::event::ElementEvent<'_>,
    ) {
        let target = event.target();
        let id = document
            .get(target)
            .and_then(|node| node.attribute("id"))
            .map(std::borrow::Cow::into_owned)
            .unwrap_or_default();
        self.log.borrow_mut().push(format!(
            "{}:{:?}:{id}:{}",
            event.type_name(),
            event.phase(),
            matches!(event.detail(), EventDetail::None),
        ));
        document.set_attribute(target, "data-rust", "seen");
        self.events.queue(target, "queued");
        event.stop_propagation();
    }
}

#[test]
fn a_synthetic_event_interleaves_components_and_script_in_w3c_order() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.seen = [];
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  // Built later, once the test has defined the tag: a
                  // definition never reaches an element created before it.
                  globalThis.build = function () {
                    const outer = __CreateElement('x-synthetic', 0);
                    const inner = __CreateView(0);
                    __AppendElement(page, outer);
                    __AppendElement(outer, inner);
                    __SetID(inner, 'inner');
                    globalThis.held = [page, outer, inner];
                    const note = (label) => (event) =>
                      seen.push(
                        label + ':' + event.eventPhase + ':' +
                          __GetAttributeByName(inner, 'data-rust') + ':' + event.detail.item,
                      );
                    __AddEventListener(inner, 'custom', note('inner'), {});
                    __AddEventListener(outer, 'custom', note('outer'), {});
                    __AddEventListener(inner, 'queued', () => seen.push('queued'), {});
                  };
                };
                ",
            "app:///synthetic.js",
        )
        .expect("main-thread script");
    let log = Rc::new(RefCell::new(Vec::new()));
    let events = runtime.slot.borrow().component_events.clone();
    elements.tree().define(
        "x-synthetic",
        Box::new(SyntheticEventProbe {
            log: Rc::clone(&log),
            events,
        }),
    );
    runtime
        .evaluate_module(
            &mut js_runtime,
            "globalThis.build();",
            "app:///synthetic-tree.js",
            "building",
        )
        .expect("the tree");

    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                import { __CreateEvent, __DispatchEvent } from 'bobcat:element';
                const event = __CreateEvent(0, 'Custom', { bubbles: true }, { item: 7 });
                if (__DispatchEvent(held[2], event) !== true) {
                  throw new Error('a dispatch nothing cancels answers true');
                }
                ",
            "app:///synthetic-dispatch.js",
            "dispatching",
        )
        .expect("the dispatch");
    assert_eq!(
        *log.borrow(),
        ["custom:Capturing:inner:true"],
        "the component hears the capture step with no detail, and its stop ends propagation \
         before inner or outer bubble listeners run"
    );
    assert!(
        runtime.has_component_events(),
        "the component's queued event waits for its entry"
    );
    let failures = runtime.dispatch_component_events(&mut js_runtime);
    assert!(failures.is_empty(), "{failures:?}");
    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                // Capture-phase stop_propagation on outer stopped inner and outer bubble;
                // only the queued event reached the realm afterwards.
                const expected = 'queued';
                if (seen.join('|') !== expected) {
                  throw new Error('unexpected deliveries: ' + seen.join('|'));
                }
                ",
            "app:///synthetic-verify.js",
            "verifying",
        )
        .expect("verification");
    let marked = elements.tree().document_element().children().any(|outer| {
        outer
            .children()
            .any(|inner| inner.attribute("data-rust").as_deref() == Some("seen"))
    });
    assert!(marked, "the component marked the target during capture");
}

#[test]
fn the_dispatch_event_member_answers_nothing_and_refuses_what_is_not_its_shape() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
        import {
          createElement, dispatchEvent, dropElement, framePage, insertBefore, parentNode,
        } from 'bobcat-internal:host';
        const pageHandle = __CreatePage('card', 0);
        const outerHandle = __CreateView(0);
        const innerHandle = __CreateView(0);
        const frameHandle = __CreateFrame(0);
        __AppendElement(pageHandle, outerHandle);
        __AppendElement(outerHandle, innerHandle);
        __AppendElement(pageHandle, frameHandle);
        globalThis.held = [pageHandle, outerHandle, innerHandle, frameHandle];
        const [page, outer, inner, frame] = held.map(__GetElementUniqueID);
        const documentNode = parentNode(page);
        const check = (actual, expected, what) => {
          if (actual !== expected) throw Error(`${what}: ${actual}, not ${expected}`);
        };

        for (const [bubbles, composed] of [[true, true], [false, true], [true, false]]) {
          check(
            dispatchEvent(inner, 'nothing-hears-this', bubbles, composed, 0, undefined),
            undefined,
            `an event with bubbles ${bubbles} and composed ${composed}`,
          );
        }
        // An element of the frame's shadow tree, under its nested page.
        const nested = framePage(frame);
        const deep = createElement('view');
        insertBefore(nested, deep, null);
        check(dispatchEvent(deep, 'custom', true, true, 0, { item: 1 }), undefined, 'a composed one');

        const gone = createElement('view');
        dropElement(gone);
        for (const [call, expected] of [
          [() => dispatchEvent(gone, 'custom', true, true, 0), 'stale element id'],
          [() => dispatchEvent(documentNode, 'custom', true, true, 0), 'requires a live element id'],
          [() => dispatchEvent(inner, 'custom', 1, true, 0), 'expects a boolean for argument 2'],
          [() => dispatchEvent(inner, 'custom', true, 0, 0), 'expects a boolean for argument 3'],
          [() => dispatchEvent(inner, 'custom', true, true, NaN), 'expects a finite number for argument 4'],
          [() => dispatchEvent(inner, 'custom', true, true), 'expects a finite number for argument 4'],
        ]) {
          let thrown;
          try { call(); } catch (error) { thrown = String(error?.message ?? error); }
          if (thrown === undefined || !thrown.includes(expected)) {
            throw Error(`expected a throw naming ${expected}, got ${thrown}`);
          }
        }
    ",
            "app:///dispatch-event-member.js",
        )
        .expect("main-thread script");
}

#[test]
fn timeline_milliseconds_answers_what_the_last_frame_or_vsync_set() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            "__CreatePage('card', 0);",
            "app:///timeline.js",
        )
        .expect("main-thread script");
    let expect_timeline =
        |js_runtime: &mut ScriptRuntime, runtime: &mut MainThreadRuntime, milliseconds: f64| {
            runtime
                .evaluate_module(
                    js_runtime,
                    &format!(
                        r"
                    import {{ timelineMilliseconds }} from 'bobcat-internal:host';
                    import {{ __CreateEvent }} from 'bobcat:element';
                    if (timelineMilliseconds() !== {milliseconds}) {{
                      throw new Error('the timeline reads ' + timelineMilliseconds());
                    }}
                    const stamp = __CreateEvent(0, 'custom', {{}}, {{}}).timestamp;
                    if (stamp !== {milliseconds}) {{
                      throw new Error('the event is stamped ' + stamp);
                    }}
                    "
                    ),
                    "app:///timeline-read.js",
                    "reading the timeline",
                )
                .expect("the timeline read");
        };
    expect_timeline(&mut js_runtime, &mut runtime, 0.0);
    runtime.begin_frame(1.25);
    expect_timeline(&mut js_runtime, &mut runtime, 1250.0);
    runtime
        .vsync(&mut js_runtime, 2000.5)
        .expect("the animation-frame callbacks");
    expect_timeline(&mut js_runtime, &mut runtime, 2000.5);
}

#[test]
fn a_timing_flag_attribute_binds_the_next_flush_to_its_commit() {
    let (mut js, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js,
            r"
        globalThis.renderPage = function () {
            const page = __CreatePage('card', 0);
            globalThis.view = __CreateView(0);
            __AppendElement(page, view);
        };
    ",
            "app:///timing-flag.js",
        )
        .unwrap();
    let registry = Arc::clone(elements.slot.borrow().outbox.registry());
    let records = registry.records_for_test();
    assert!(
        records
            .iter()
            .any(|record| record.load && record.commit_id.is_some()),
        "{records:?}"
    );
    let flagged = || -> Vec<_> {
        registry
            .records_for_test()
            .into_iter()
            .filter(|record| !record.load)
            .collect()
    };
    let before = elements
        .tree()
        .last_commit_timing()
        .map(|timing| timing.commit_id);
    let step = |runtime: &mut MainThreadRuntime, js: &mut ScriptRuntime, source: &str| {
        runtime
            .evaluate_module(
                js,
                &format!("{}{source}", crate::esm::MTS_CHUNK_PREAMBLE),
                "app:///timing-step.js",
                "a timing step",
            )
            .unwrap();
    };
    step(
        &mut runtime,
        &mut js,
        "__SetInlineStyles(view, 'width:5px;height:5px'); __FlushElementTree();",
    );
    assert!(flagged().is_empty());
    assert_eq!(
        elements
            .tree()
            .last_commit_timing()
            .map(|timing| timing.commit_id),
        before,
        "an unflagged flush takes no timing"
    );
    step(
        &mut runtime,
        &mut js,
        "__SetAttribute(view, '__lynx_timing_flag', 'f1'); \
         __SetInlineStyles(view, 'width:6px;height:5px'); __FlushElementTree();",
    );
    let committed = elements
        .tree()
        .committed_frame()
        .expect("the flush committed")
        .commit_id();
    let [record] = flagged().try_into().expect("one flagged record");
    assert_eq!(record.flags, ["f1"]);
    assert_eq!(
        record.origin,
        crate::performance::PipelineOrigin::UpdateTriggeredByNative
    );
    assert_eq!(record.commit_id, Some(committed));
    let timing = record.timing.expect("the flush timed its commit");
    assert_eq!(timing.commit_id, committed);
    assert!(timing.style_start <= timing.style_end);
    assert!(timing.frame_build_start <= timing.frame_build_end);
}

fn type_sheet(lynx_tag: &str) -> crate::resource::LoadedSource {
    use crate::resource::{LoadedSource, StyleSheetSource};
    let rule = |selectors: &str, property: &'static str, value: &str| crate::PreparsedRule::Style {
        selectors: selectors.into(),
        declarations: vec![crate::PreparsedDeclaration {
            property: property.into(),
            value: value.into(),
            important: false,
        }],
    };
    let tag = crate::document_tag(lynx_tag);
    LoadedSource::StyleSheet(StyleSheetSource::Preparsed(Arc::new(
        crate::PreparsedStyleSheet {
            rules: vec![
                rule(tag, "width", "30px"),
                rule(tag, "height", "20px"),
                rule(&format!("view > {tag}"), "height", "25px"),
            ],
        },
    )))
}

#[test]
fn the_lynx_svg_tag_is_lynx_svg_in_the_document_and_svg_to_the_page() {
    use terminus::link::stylo::values::computed::Display;

    let (mut js, mut runtime, elements, _far) = runtime_over_watching_names(ingredients());
    runtime
        .run_main_thread_script_over_sheets(
            &mut js,
            vec![("app:///index.css", type_sheet("svg"))],
            r"
        const page = __CreatePage();
        const holder = __CreateView(0);
        const svg = __CreateElement('svg', 0);
        const own = __CreateElement('lynx-svg', 0);
        const inside = __CreateView(0);
        __SetClasses(svg, 'icon');
        __SetClasses(own, 'icon');
        __AppendElement(page, holder);
        __AppendElement(holder, svg);
        __AppendElement(page, own);
        __AppendElement(svg, inside);
        globalThis.held = [page, holder, svg, own, inside];
    ",
            "app:///main.js",
        )
        .unwrap();
    runtime
        .evaluate_module(
            &mut js,
            r"
            import {
              __FlushElementTree,
              __GetTag,
              __QuerySelector,
              __QuerySelectorAll,
            } from 'bobcat:element';
            const [page, holder, svg, own] = held;
            if (__GetTag(svg) !== 'svg' || __GetTag(own) !== 'svg') {
              throw new Error('tags: ' + __GetTag(svg) + ', ' + __GetTag(own));
            }
            if (__GetTag(holder) !== 'view') throw new Error('another tag mapped');
            if (__QuerySelector(page, 'svg', {}) !== undefined ||
                __QuerySelectorAll(page, 'svg', {}).length !== 0) {
              throw new Error('a query selector was mapped');
            }
            for (const selector of ['lynx-svg', '.icon']) {
              const all = __QuerySelectorAll(page, selector, {});
              if (all.length !== 2 || all[0] !== svg || all[1] !== own) {
                throw new Error(selector + ' matched ' + all.length);
              }
            }
            __FlushElementTree();
            ",
            "app:///verify-svg.js",
            "verifying",
        )
        .expect("verification");

    let mut tree = elements.tree();
    let page = tree.document_element().id();
    let found = tree.query_selector_all(page, "lynx-svg").unwrap();
    assert_eq!(found.len(), 2, "both elements are lynx-svg in the document");
    tree.layout();
    let size = |tree: &LynxDocument, node| {
        let layout = tree.rounded_layout(node).unwrap();
        (layout.size.width, layout.size.height)
    };
    assert_eq!(size(&tree, found[0]), (30.0, 25.0));
    assert_eq!(size(&tree, found[1]), (30.0, 20.0));
    let inside = tree.get(found[0]).unwrap().child_ids()[0];
    assert_eq!(
        crate::main::tree::test_support::display(&tree, inside),
        Display::None,
        "the component's `lynx-svg > *` rule"
    );
}

#[test]
fn the_lynx_input_and_textarea_tags_are_the_fields_in_the_document() {
    for (lynx, document, ng) in [
        ("input", "x-input", "x-input-ng"),
        ("textarea", "x-textarea", "x-textarea-ng"),
    ] {
        let (mut js, mut runtime, elements, _far) = runtime_over_watching_names(ingredients());
        runtime
            .run_main_thread_script_over_sheets(
                &mut js,
                vec![("app:///index.css", type_sheet(lynx))],
                &format!(
                    r"
        const page = __CreatePage();
        const holder = __CreateView(0);
        const mapped = __CreateElement('{lynx}', 0);
        const own = __CreateElement('{document}', 0);
        const ng = __CreateElement('{ng}', 0);
        __AppendElement(page, holder);
        __AppendElement(holder, mapped);
        __AppendElement(page, own);
        __AppendElement(page, ng);
        globalThis.held = [page, holder, mapped, own, ng];
    "
                ),
                "app:///main.js",
            )
            .unwrap();
        runtime
            .evaluate_module(
                &mut js,
                &format!(
                    r"
            import {{
              __FlushElementTree,
              __GetTag,
              __QuerySelector,
              __QuerySelectorAll,
            }} from 'bobcat:element';
            const [page, holder, mapped, own, ng] = held;
            if (__GetTag(mapped) !== '{lynx}' || __GetTag(own) !== '{lynx}') {{
              throw new Error('tags: ' + __GetTag(mapped) + ', ' + __GetTag(own));
            }}
            if (__GetTag(ng) !== '{ng}') throw new Error('the alias mapped: ' + __GetTag(ng));
            if (__QuerySelector(page, '{lynx}', {{}}) !== undefined ||
                __QuerySelectorAll(page, '{lynx}', {{}}).length !== 0) {{
              throw new Error('a query selector was mapped');
            }}
            const all = __QuerySelectorAll(page, '{document}', {{}});
            if (all.length !== 2 || all[0] !== mapped || all[1] !== own) {{
              throw new Error('{document} matched ' + all.length);
            }}
            __FlushElementTree();
            "
                ),
                "app:///verify-field.js",
                "verifying",
            )
            .expect("verification");

        let mut tree = elements.tree();
        let page = tree.document_element().id();
        let found = tree.query_selector_all(page, document).unwrap();
        assert_eq!(
            found.len(),
            2,
            "both elements are {document} in the document"
        );
        assert!(
            tree.shadow_root(found[0]).is_some(),
            "the Lynx `{lynx}` is the text field"
        );
        tree.layout();
        let size = |tree: &LynxDocument, node| {
            let layout = tree.rounded_layout(node).unwrap();
            (layout.size.width, layout.size.height)
        };
        assert_eq!(size(&tree, found[0]), (30.0, 25.0), "{lynx}");
        assert_eq!(size(&tree, found[1]), (30.0, 20.0), "{lynx}");
    }
}

#[test]
fn canvas_entries_live_until_dropped_and_draws_are_settled_per_entry() {
    let (mut js, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js,
            r"
        import * as H from 'bobcat-internal:host';
        __CreatePage();
        globalThis.kept = H.canvasCreate(8, 8);
        globalThis.dropped = [
            H.canvasCreate(2, 2),
            H.canvasPathFromSvg('M0 0 h1'),
            H.canvasLinearGradient(0, 0, 1, 1),
        ];
        H.canvasFillRect(kept, 0, 0, 4, 4);
        globalThis.bitmap = H.canvasTransferToBitmap(kept);
        H.canvasFillRect(kept, 0, 0, 4, 4);
    ",
            "app:///canvas.js",
        )
        .unwrap();
    let canvases = Rc::clone(&runtime.core().canvases);
    assert_eq!(canvases.census(), [2, 1, 1, 0, 1]);
    assert!(canvases.has_pending_draws(), "nothing has read the draw");
    runtime.core().settle_drawn_canvases();
    assert!(!canvases.has_pending_draws());
    assert_eq!(canvases.settled.get(), 1, "the one canvas drawn");
    runtime.core().settle_drawn_canvases();
    assert_eq!(canvases.settled.get(), 1);

    runtime.core().engine.collect_garbage(&mut js).unwrap();
    assert_eq!(
        canvases.census(),
        [2, 1, 1, 0, 1],
        "a collection drops no entry"
    );
    let drop = |runtime: &mut MainThreadRuntime, js: &mut ScriptRuntime, ids: &str| {
        let script = format!(
            "import {{ canvasDrop }} from 'bobcat-internal:host';\nfor (const id of {ids}) canvasDrop(id);"
        );
        runtime
            .evaluate_module(js, &script, "app:///drop.js", "dropping")
            .unwrap();
    };
    drop(&mut runtime, &mut js, "dropped");
    assert_eq!(canvases.census(), [1, 0, 0, 0, 1]);
    drop(&mut runtime, &mut js, "[bitmap]");
    assert_eq!(canvases.census(), [1, 0, 0, 0, 0]);
}

#[test]
fn a_realm_keeps_the_canvas_replay_state_while_it_holds_a_canvas() {
    let (mut js, mut runtime, _elements) = runtime();
    let canvases = Rc::clone(&runtime.core().canvases);
    assert!(!canvases.keeps_replay_state(), "no canvas yet");
    runtime
        .run_main_thread_script(
            &mut js,
            r"
        import * as H from 'bobcat-internal:host';
        __CreatePage();
        globalThis.first = H.canvasCreate(4, 4);
        globalThis.second = H.canvasCreate(4, 4);
        const pixels = new Uint8Array(4);
        globalThis.bitmap = H.canvasBitmapFromPixels(pixels.buffer, 0, 4, 1, 1);
    ",
            "app:///canvas.js",
        )
        .unwrap();
    assert_eq!(canvases.census(), [2, 0, 0, 0, 1]);
    assert!(canvases.keeps_replay_state());

    let drop = |runtime: &mut MainThreadRuntime, js: &mut ScriptRuntime, name: &str| {
        let script =
            format!("import {{ canvasDrop }} from 'bobcat-internal:host';\ncanvasDrop({name});");
        runtime
            .evaluate_module(js, &script, "app:///drop.js", "dropping")
            .unwrap();
    };
    drop(&mut runtime, &mut js, "first");
    assert_eq!(canvases.census(), [1, 0, 0, 0, 1]);
    assert!(canvases.keeps_replay_state(), "a canvas is left");
    drop(&mut runtime, &mut js, "second");
    assert_eq!(canvases.census(), [0, 0, 0, 0, 1], "the bitmap is left");
    assert!(!canvases.keeps_replay_state());
}

#[test]
fn the_canvas_replay_state_follows_the_last_canvas_out_and_in() {
    let (mut js, mut runtime, _elements) = runtime();
    let canvases = Rc::clone(&runtime.core().canvases);
    let run = |runtime: &mut MainThreadRuntime, js: &mut ScriptRuntime, script: &str| {
        let script = format!("import * as H from 'bobcat-internal:host';\n{script}");
        runtime
            .evaluate_module(js, &script, "app:///hand-over.js", "handing over")
            .unwrap();
    };
    run(
        &mut runtime,
        &mut js,
        "const canvas = H.canvasCreate(4, 4);
        H.canvasFillRect(canvas, 0, 0, 4, 4);
        globalThis.bitmap = H.canvasBitmapFromPixels(new Uint8Array(4).buffer, 0, 4, 1, 1);
        globalThis.canvasToken = H.canvasDetach(canvas);",
    );
    assert_eq!(canvases.census(), [0, 0, 0, 0, 1]);
    assert!(!canvases.keeps_replay_state(), "the last canvas left");
    runtime.core().settle_drawn_canvases();
    assert_eq!(
        canvases.settled.get(),
        0,
        "a detached canvas leaves the drawn list"
    );

    run(
        &mut runtime,
        &mut js,
        "globalThis.bitmapToken = H.canvasDetach(bitmap);",
    );
    assert_eq!(canvases.census(), [0, 0, 0, 0, 0]);
    run(&mut runtime, &mut js, "H.canvasAttach(bitmapToken);");
    assert!(
        !canvases.keeps_replay_state(),
        "a bitmap takes no replay state"
    );

    run(&mut runtime, &mut js, "H.canvasAttach(canvasToken);");
    assert_eq!(canvases.census(), [1, 0, 0, 0, 1]);
    assert!(canvases.keeps_replay_state(), "an attached canvas takes it");
    assert!(canvases.has_pending_draws());
    runtime.core().settle_drawn_canvases();
    assert_eq!(canvases.settled.get(), 1, "its recorded draws are settled");
    assert!(!canvases.has_pending_draws());
}

fn pointer_payload(device: terminus::link::input::PointerKind) -> InputEventPayload {
    InputEventPayload {
        detail: terminus::link::event::EventDetail::Pointer {
            position: Point2D::new(7.0, 8.0),
            id: 1,
            device,
            button: -1,
            buttons: 0,
        },
        timestamp: 10.0,
    }
}

#[test]
fn a_boundary_change_dispatches_the_pointer_events_then_a_mouse_its_mouse_events() {
    use terminus::link::input::PointerKind;

    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.seen = [];
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const outer = __CreateView(0);
                  const a = __CreateView(0);
                  const inner = __CreateView(0);
                  const b = __CreateView(0);
                  __AppendElement(page, outer);
                  __AppendElement(outer, a);
                  __AppendElement(a, inner);
                  __AppendElement(outer, b);
                  globalThis.held = [page, outer, a, inner, b];
                  const names = ['pointerover', 'pointerout', 'pointerenter', 'pointerleave',
                    'mouseover', 'mouseout', 'mouseenter', 'mouseleave'];
                  for (const [element, label] of [[outer, 'outer'], [a, 'a'], [inner, 'inner'],
                    [b, 'b']]) {
                    for (const name of names) {
                      __AddEventListener(element, name, (event) => {
                        if (event.pointerType !== undefined && !name.startsWith('pointer')) {
                          throw new Error('a mouse event with a pointerType');
                        }
                        seen.push(event.type + '@' + label);
                      }, {});
                    }
                  }
                };
                ",
            "app:///boundaries.js",
        )
        .expect("main-thread script");

    let mut deliver = |from: Option<u64>, to: Option<u64>, device| {
        let failures = runtime.deliver_boundary(
            &mut js_runtime,
            from.map(node_id),
            to.map(node_id),
            &pointer_payload(device),
        );
        assert!(failures.is_empty(), "delivery: {failures:?}");
    };
    deliver(None, Some(5), PointerKind::Mouse);
    deliver(Some(5), Some(4), PointerKind::Mouse);
    deliver(Some(4), Some(6), PointerKind::Mouse);
    deliver(Some(6), None, PointerKind::Mouse);
    deliver(None, Some(5), PointerKind::Touch);
    deliver(Some(5), None, PointerKind::Touch);
    runtime
        .evaluate_module(
            &mut js_runtime,
            r"
                const into = (kind) => [
                  `${kind}over@inner`, `${kind}over@a`, `${kind}over@outer`,
                  `${kind}enter@outer`, `${kind}enter@a`, `${kind}enter@inner`,
                ];
                const up = (kind) => [
                  `${kind}out@inner`, `${kind}out@a`, `${kind}out@outer`, `${kind}leave@inner`,
                  `${kind}over@a`, `${kind}over@outer`,
                ];
                const across = (kind) => [
                  `${kind}out@a`, `${kind}out@outer`, `${kind}leave@a`,
                  `${kind}over@b`, `${kind}over@outer`, `${kind}enter@b`,
                ];
                const away = (kind) => [
                  `${kind}out@b`, `${kind}out@outer`, `${kind}leave@b`, `${kind}leave@outer`,
                ];
                const away_from_inner = (kind) => [
                  `${kind}out@inner`, `${kind}out@a`, `${kind}out@outer`,
                  `${kind}leave@inner`, `${kind}leave@a`, `${kind}leave@outer`,
                ];
                const expected = [
                  ...into('pointer'), ...into('mouse'),
                  ...up('pointer'), ...up('mouse'),
                  ...across('pointer'), ...across('mouse'),
                  ...away('pointer'), ...away('mouse'),
                  ...into('pointer'), ...away_from_inner('pointer'),
                ].join('|');
                if (seen.join('|') !== expected) {
                  throw new Error('unexpected deliveries: ' + seen.join('|'));
                }
                ",
            "app:///verify.js",
            "verifying",
        )
        .expect("verification");
}

#[test]
fn the_painter_names_route_pointer_state_only_for_a_rule_or_a_boundary_listener() {
    let (mut js_runtime, mut runtime, _elements, mut names) =
        runtime_over_watching_names(ingredients());
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  __AppendElement(page, __CreateView(0));
                  globalThis.held = [page];
                };
                globalThis.listener = () => {};
                ",
            "app:///names.js",
        )
        .expect("main-thread script");
    let _ = runtime.settle_entry(&js_runtime);
    let routed = |names: &mut PublishedNames| {
        [crate::link::ACTIVE_ROUTE, crate::link::BOUNDARY_ROUTE].map(|name| names.contains(name))
    };
    assert_eq!(
        routed(&mut names),
        [false, false],
        "no rule selects on :active or :hover and nothing listens: nothing would cross"
    );

    let mut step = |source: &str| {
        let source = format!(
            "import {{ __AddEventListener, __RemoveEventListener }} from 'bobcat:element';
             const [page] = globalThis.held;
             {source}"
        );
        runtime
            .evaluate_module(&mut js_runtime, &source, "app:///step.mjs", "a step")
            .expect("the step runs");
        let _ = runtime.settle_entry(&js_runtime);
    };
    step("__AddEventListener(page, 'mouseleave', globalThis.listener, {});");
    assert_eq!(routed(&mut names), [false, true]);
    step("__AddEventListener(page, 'pointerover', globalThis.listener, {});");
    step("__RemoveEventListener(page, 'mouseleave', globalThis.listener, {});");
    assert_eq!(routed(&mut names), [false, true], "listened for itself");
    step("__RemoveEventListener(page, 'pointerover', globalThis.listener, {});");
    assert_eq!(routed(&mut names), [false, false]);
}

#[test]
fn set_css_ids_batches_and_validates_all_ids_before_mutating() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                import { setCssIds } from 'bobcat-internal:host';
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const a = __CreateView(0);
                  const b = __CreateView(0);
                  __AppendElement(page, a);
                  __AppendElement(page, b);
                  __SetCSSId([a, b], 7);
                  const idA = __GetElementUniqueID(a);
                  const idB = __GetElementUniqueID(b);
                  for (const [call, expected] of [
                    [() => setCssIds('not-bytes', 1), 'expects an ArrayBuffer'],
                    [() => setCssIds(new ArrayBuffer(4), 1), 'ArrayBuffer of 8-byte node ids'],
                    [() => setCssIds(new Float64Array([idA, 999999]).buffer, 9), 'stale element id'],
                    [() => setCssIds(new Float64Array([idA, -1]).buffer, 9), 'non-negative integer node id'],
                    [() => setCssIds(new Float64Array([idA, idB]).buffer, 1.5), '32-bit integer cssId'],
                  ]) {
                    let message;
                    try { call(); } catch (err) { message = String(err?.message ?? err); }
                    if (!message || !message.includes(expected)) {
                      throw new Error(`expected '${expected}', got '${message}'`);
                    }
                  }
                  if (__GetAttributeByName(a, 'l-css-id') !== '7' || __GetAttributeByName(b, 'l-css-id') !== '7') {
                    throw new Error('failed setCssIds mutated earlier element');
                  }
                  __SetCSSId([a, b], 0);
                };
                ",
            "app:///set-css-ids.js",
        )
        .expect("setCssIds test script");

    let tree = elements.tree();
    let a = tree.get(node_id(3)).expect("view a");
    let b = tree.get(node_id(4)).expect("view b");
    assert_eq!(a.attribute("l-css-id"), None);
    assert_eq!(b.attribute("l-css-id"), None);
}

#[test]
fn create_raw_text_and_replace_elements_work_in_single_host_calls() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                import { createRawText } from 'bobcat-internal:host';
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  let threw = false;
                  try { createRawText(42); } catch { threw = true; }
                  if (!threw) throw new Error('non-string createRawText must throw');
                  const raw = __CreateRawText('hello');
                  const a = __CreateView(0);
                  const b = __CreateView(0);
                  const c = __CreateView(0);
                  __ReplaceElements(page, [a, b]);
                  __ReplaceElements(page, [raw, c], [a, b]);
                  const children = __GetChildren(page);
                  if (children.length !== 2 || children[0] !== raw || children[1] !== c) {
                    throw new Error('unexpected children after __ReplaceElements');
                  }
                };
                ",
            "app:///coalesced-calls.js",
        )
        .expect("coalesced host calls");

    let tree = elements.tree();
    let raw = tree
        .get(node_id(3))
        .expect("raw-text is node 3 (no leaked node)");
    assert_eq!(raw.tag_name(), Some("raw-text"));
    assert_eq!(raw.attribute("text").as_deref(), Some("hello"));
    let children: Vec<_> = tree
        .document_element()
        .children()
        .map(terminus::link::Node::id)
        .collect();
    assert_eq!(children, [node_id(3), node_id(6)]);
}

#[test]
fn replace_elements_is_atomic_on_validation_failure_and_ignores_parent_with_old_children() {
    let (mut js_runtime, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const outer = __CreateView(0);
                  const parent = __CreateView(0);
                  const otherParent = __CreateView(0);
                  const oldA = __CreateView(0);
                  const oldB = __CreateView(0);
                  const newA = __CreateView(0);
                  const newB = __CreateView(0);
                  __AppendElement(page, outer);
                  __AppendElement(outer, parent);
                  __AppendElement(page, otherParent);
                  __AppendElement(parent, oldA);
                  __AppendElement(parent, oldB);
                  __AppendElement(otherParent, newA);

                  let threw = false;
                  try {
                    __ReplaceElements(parent, [newA, newB, outer], [oldA, oldB]);
                  } catch {
                    threw = true;
                  }
                  if (!threw) throw new Error('expected cycle error');

                  threw = false;
                  try {
                    __ReplaceElements(parent, [newA, newB, {}], [oldA, oldB]);
                  } catch {
                    threw = true;
                  }
                  if (!threw) throw new Error('expected foreign-handle error');

                  threw = false;
                  try {
                    __ReplaceElements(parent, [newA, newB], [oldA, oldA]);
                  } catch {
                    threw = true;
                  }
                  if (!threw) throw new Error('expected duplicate old id error');

                  const parentChildren = __GetChildren(parent);
                  const otherChildren = __GetChildren(otherParent);
                  if (parentChildren.length !== 2 || parentChildren[0] !== oldA || parentChildren[1] !== oldB) {
                    throw new Error('partial mutation under parent');
                  }
                  if (otherChildren.length !== 1 || otherChildren[0] !== newA) {
                    throw new Error('partial mutation under otherParent');
                  }

                  __ReplaceElements(null, [newA, newB], [oldA, oldB]);
                  const afterNullParent = __GetChildren(parent);
                  if (afterNullParent.length !== 2 || afterNullParent[0] !== newA || afterNullParent[1] !== newB) {
                    throw new Error('expected non-handle parent with oldChildren to succeed');
                  }
                  if (__GetChildren(otherParent).length !== 0) {
                    throw new Error('expected newA to be adopted under parent');
                  }

                  const detached = __CreateView(0);
                  const replacement = __CreateView(0);
                  __ReplaceElements({}, [replacement], [detached]);
                  const afterDetached = __GetChildren(parent);
                  if (afterDetached.length !== 2 || afterDetached[0] !== newA || afterDetached[1] !== newB) {
                    throw new Error('detached oldChildren[0] should be a no-op');
                  }
                };
                ",
            "app:///replace-elements-atomic.js",
        )
        .expect("atomic replaceElements script");

    let tree = elements.tree();
    let parent = tree.get(node_id(4)).expect("parent");
    let parent_children: Vec<_> = parent.children().map(terminus::link::Node::id).collect();
    assert_eq!(parent_children, [node_id(8), node_id(9)]);
    let other_parent = tree.get(node_id(5)).expect("otherParent");
    assert!(other_parent.children().next().is_none());
}

#[test]
fn child_element_ids_and_query_element_ids_return_packed_f64_buffers() {
    let (mut js_runtime, mut runtime, _elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js_runtime,
            r"
                import { childElementIds, queryElementIds } from 'bobcat-internal:host';
                globalThis.renderPage = function () {
                  const page = __CreatePage('card', 0);
                  const a = __CreateView(0);
                  const b = __CreateView(0);
                  __SetClasses(a, 'hit');
                  __SetClasses(b, 'hit');
                  __AppendElement(page, a);
                  __AppendElement(page, b);
                  const pageId = __GetElementUniqueID(page);
                  const childBuf = childElementIds(pageId);
                  if (!(childBuf instanceof ArrayBuffer) || childBuf.byteLength !== 16) {
                    throw new Error('unexpected childElementIds buffer: ' + childBuf?.byteLength);
                  }
                  const childIds = new Float64Array(childBuf);
                  if (childIds[0] !== __GetElementUniqueID(a) || childIds[1] !== __GetElementUniqueID(b)) {
                    throw new Error('unexpected childIds: ' + Array.from(childIds));
                  }
                  const emptyBuf = childElementIds(__GetElementUniqueID(a));
                  if (!(emptyBuf instanceof ArrayBuffer) || emptyBuf.byteLength !== 0) {
                    throw new Error('expected empty ArrayBuffer');
                  }
                  const qBuf = queryElementIds(pageId, '.hit', 0, 0);
                  if (!(qBuf instanceof ArrayBuffer) || qBuf.byteLength !== 16) {
                    throw new Error('unexpected queryElementIds buffer');
                  }
                  const qIds = new Float64Array(qBuf);
                  if (qIds[0] !== __GetElementUniqueID(a) || qIds[1] !== __GetElementUniqueID(b)) {
                    throw new Error('unexpected qIds');
                  }
                };
                ",
            "app:///binary-ids.js",
        )
        .expect("binary id buffers");
}

#[test]
fn element_animate_runs_a_script_animation_on_the_document_timeline() {
    let (mut js, mut runtime, elements) = runtime();
    runtime
        .run_main_thread_script(
            &mut js,
            r"
        globalThis.renderPage = () => {
            const page = __CreatePage('card', 0);
            const view = __CreateView(0);
            __SetInlineStyles(view, 'width:10px;height:10px');
            __AppendElement(page, view);
            const peak = __CreateView(0);
            __SetInlineStyles(peak, 'width:10px;height:10px');
            __AppendElement(page, peak);
            __FlushElementTree();
            __ElementAnimate(peak, [0, 'peak', {opacity: [0, 1, 0], offset: [0, 0.2, 1]}, {duration: 1000}]);
            const slide = [{transform: 'translateX(0px)'}, {transform: 'translateX(100px)'}];
            __ElementAnimate(view, [0, 'slide', slide, {duration: 1000, iterationCount: 'infinite'}]);
            let refused;
            try { __ElementAnimate(view, [4, 'slide']); } catch (error) { refused = error.name; }
            if (refused !== 'InvalidStateError') throw Error('finish refused as ' + refused);
            let typed = false;
            try {
                __ElementAnimate(view, [0, 'bad', slide, {duration: 1, timingFunction: 'nope'}]);
            } catch (error) { typed = error instanceof TypeError; }
            if (!typed) throw Error('an invalid easing threw no TypeError');
            for (const offset of [[0.5, 0.2], [0, 1.5]]) {
                typed = false;
                try {
                    __ElementAnimate(view, [0, 'bad', {opacity: [0, 1], offset}, {duration: 1}]);
                } catch (error) { typed = error instanceof TypeError; }
                if (!typed) throw Error('offsets ' + offset + ' threw no TypeError');
            }
            __ElementAnimate(view, [2, 'slide']);
            __ElementAnimate(view, [1, 'slide']);
        };
        ",
            "app:///element-animate.js",
        )
        .expect("main-thread script");
    let mut tree = elements.tree();
    let view = node_id(3);
    let peak = node_id(4);
    let value = |tree: &LynxDocument, node, property| {
        tree.computed_style_entries(node, &[property], false)
            .pop()
            .map(|(_, value)| value)
    };
    assert_eq!(
        value(&tree, view, "transform").as_deref(),
        Some("translateX(0px)")
    );
    assert_eq!(value(&tree, peak, "opacity").as_deref(), Some("0"));
    let start = tree.animation_clock();
    tree.advance_animations(start);
    tree.advance_animations(start + 0.1);
    assert_eq!(value(&tree, peak, "opacity").as_deref(), Some("0.5"));
    tree.advance_animations(start + 0.2);
    assert_eq!(
        value(&tree, peak, "opacity").as_deref(),
        Some("1"),
        "the property-indexed offset list puts the peak at 20 %"
    );
    tree.advance_animations(start + 0.25);
    assert_eq!(
        value(&tree, view, "transform").as_deref(),
        Some("translateX(25px)")
    );
    assert!(tree.has_active_animations());
}

#[test]
fn a_document_created_after_activation_is_observed() {
    let (mut js, mut runtime, elements, mut far) = runtime_over_watching_names(ingredients());
    let home = crate::observer::ObserverHome::default();
    runtime.set_accessibility_active(Some(home.link().expect("the observer thread starts")));
    assert!(elements.slot.borrow().document.is_none());
    runtime
        .run_main_thread_script(
            &mut js,
            r"
            globalThis.renderPage = function () {
                const page = __CreatePage('card', 0);
                const view = __CreateView(0);
                __SetAttribute(view, 'aria-label', 'Made late');
                __AppendElement(page, view);
                __FlushElementTree();
            };
            ",
            "app:///late-document.js",
        )
        .expect("main-thread script");
    assert!(elements.tree().is_observed());
    let (reply, answer) = std::sync::mpsc::channel();
    runtime.observer_sync(reply);
    let _ = runtime.settle_entry(&js);
    assert!(
        answer
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the observer answers")
    );
    let updates: Vec<_> = std::iter::from_fn(|| far.0.notices.try_recv().ok())
        .filter_map(|notice| match notice {
            ViewNotice::AccessibilityUpdate(update) => Some(update),
            _ => None,
        })
        .collect();
    assert_eq!(updates.len(), 1);
    assert!(updates[0].tree.is_some());
    assert!(
        updates[0]
            .nodes
            .iter()
            .any(|(_, node)| node.label() == Some("Made late"))
    );
}
