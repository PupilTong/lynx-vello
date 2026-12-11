//! What a view is, past the document: readiness, its own clock, and a goodbye
//! that is the channels themselves.
//!
//! The painters here are never pumped and draw nowhere. One is attached
//! wherever a test waits for `ScriptFinished`, because a view reports its
//! boot only once a painter has bound it and its first frame is out.

use std::time::{Duration, Instant};

use super::*;
use crate::Painter;
use crate::resource::{LoadedSource, SourceCompletion};
use crate::test_support::TestViewSpec;

#[test]
fn dropping_the_view_ends_its_task_and_cancels_its_sources() {
    let view = TestViewSpec::new(
        r"
        globalThis.renderPage = function () {
          __CreatePage('card', 0);
        };
        ",
    )
    .create_view(Arc::new(NoWakeup));
    let (completion, answer) = SourceCompletion::new(view.cancel().clone());
    drop(view);
    assert!(
        completion.is_cancelled(),
        "the flag is set before the view releases the host's fetcher"
    );
    completion.complete(Ok(LoadedSource::Module {
        source: "throw new Error('a cancelled source must not run')".into(),
        url: "app:///late.js".into(),
    }));
    assert!(
        answer.blocking_recv().is_err(),
        "and a late answer reaches nobody"
    );
}

#[test]
fn a_view_runs_its_own_timers_with_no_host_call_behind_them() {
    let mut engine = TestViewSpec::new(
        r"
        globalThis.renderPage = function () {
          const page = __CreatePage('card', 0);
          const box = __CreateView(0);
          __AppendElement(page, box);
          globalThis.held = [page, box];
          setTimeout(() => {
            __SetAttribute(box, 'ticked', 'yes');
            __FlushElementTree();
          }, 20);
          __FlushElementTree();
        };
        ",
    )
    .create(Arc::new(NoWakeup));

    let deadline = Instant::now() + Duration::from_secs(30);
    let mut booted = false;
    while !booted {
        for event in engine.pump() {
            match event {
                EngineEvent::ScriptFinished => booted = true,
                EngineEvent::StartupFailed(error) => panic!("the view did not boot: {error}"),
                EngineEvent::ScriptRunError(error) => panic!("the entry failed: {error}"),
                EngineEvent::Panicked(error) => panic!("the engine panicked: {error}"),
                _ => {}
            }
        }
        assert!(Instant::now() < deadline, "the view never booted");
        std::thread::yield_now();
    }
    let booted_commit = engine
        .published_frame()
        .expect("boot's flush published a frame")
        .commit_id();

    loop {
        let commit = engine
            .published_frame()
            .expect("a frame stays published")
            .commit_id();
        if commit != booted_commit {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the timer never came due on the engine's own clock"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        engine
            .probe_document(|tree| {
                let page = tree.document_element().id();
                let box_id = tree.get(page).expect("the page is live").child_ids()[0];
                tree.get(box_id)
                    .and_then(|live| live.attribute("ticked").map(std::borrow::Cow::into_owned))
            })
            .expect("the view's task answers probes")
            .as_deref(),
        Some("yes"),
        "and the entry the timer ran in committed its mutation"
    );
}

#[test]
fn a_view_boots_and_publishes_before_the_host_takes_a_turn() {
    let mut engine = TestViewSpec::new(
        r"
        globalThis.renderPage = function () {
          const page = __CreatePage('card', 0);
          __AppendElement(page, __CreateView(0));
        };
        ",
    )
    .create(Arc::new(NoWakeup));

    let deadline = Instant::now() + Duration::from_secs(30);
    while engine.published_frame().is_none() {
        assert!(
            Instant::now() < deadline,
            "boot never published a frame without a host turn"
        );
        std::thread::sleep(Duration::from_millis(1));
    }

    let mut booted = false;
    while !booted {
        for event in engine.pump() {
            match event {
                EngineEvent::ScriptFinished => booted = true,
                EngineEvent::StartupFailed(error) => panic!("the view did not boot: {error}"),
                EngineEvent::ScriptRunError(error) => panic!("the entry failed: {error}"),
                EngineEvent::Panicked(error) => panic!("the engine panicked: {error}"),
                _ => {}
            }
        }
        assert!(
            Instant::now() < deadline,
            "the first turn never reported the boot it found finished"
        );
        std::thread::yield_now();
    }
}

#[test]
fn global_events_require_observed_readiness_and_rejected_events_are_not_replayed() {
    let mut engine = TestViewSpec::new(
        r"
        import {Worker} from 'bobcat-internal';
        const post = Worker.prototype.postMessage;
        Worker.prototype.postMessage = function (message) {
            if (message.method === 'sendGlobalEvent') console.log(message.args);
            return post.call(this, message);
        };
        __CreatePage();
    ",
    )
    .create(Arc::new(NoWakeup));
    assert!(!engine.view.is_ready());
    assert!(matches!(
        engine
            .view
            .send_global_event("event", r#"["early"]"#.into()),
        Err(EngineError::NotReady)
    ));
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut messages = Vec::new();
    loop {
        let events = engine.pump();
        for event in &events {
            if let EngineEvent::ConsoleMessage { message, .. } = event {
                messages.push(message.clone());
            }
        }
        if events
            .iter()
            .any(|event| matches!(event, EngineEvent::ScriptFinished))
        {
            assert!(
                engine.view.is_ready(),
                "pump records readiness before returning the event"
            );
            break;
        }
        assert!(!engine.view.is_ready());
        assert!(
            Instant::now() < deadline,
            "view never became ready: {events:?}"
        );
        std::thread::yield_now();
    }
    assert!(
        messages.is_empty(),
        "rejected event was replayed during boot"
    );
    engine
        .view
        .send_global_event("event", r#"["accepted"]"#.into())
        .unwrap();
    while messages.is_empty() {
        for event in engine.pump() {
            if let EngineEvent::ConsoleMessage { message, .. } = event {
                messages.push(message);
            }
        }
        assert!(
            Instant::now() < deadline,
            "accepted event did not reach the Worker"
        );
        std::thread::yield_now();
    }
    assert_eq!(messages, [r#"["accepted"]"#]);
    engine.view.cancel.cancel();
    assert!(!engine.view.is_ready());
    assert!(matches!(
        engine.view.send_global_event("event", "[]".into()),
        Err(EngineError::NotReady)
    ));
}

#[test]
fn failed_startup_never_makes_a_view_ready() {
    let mut view = TestViewSpec::new("__CreatePage();")
        .with_missing_style_sheet()
        .create_view(Arc::new(NoWakeup));
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let events = view.pump();
        assert!(!view.is_ready());
        assert!(matches!(
            view.send_global_event("event", "[]".into()),
            Err(EngineError::NotReady)
        ));
        if let Some(error) = events.iter().find_map(|event| match event {
            EngineEvent::StartupFailed(error) => Some(error),
            _ => None,
        }) {
            assert!(matches!(error, LynxViewError::Script(_)), "{error}");
            break;
        }
        assert!(Instant::now() < deadline, "startup never failed");
        std::thread::yield_now();
    }
}

#[test]
fn an_entry_that_throws_is_reported_and_the_view_still_becomes_ready() {
    let mut engine = TestViewSpec::new(
        r"
        globalThis.renderPage = function () {
          __AppendElement(__CreatePage('card', 0), __CreateView(0));
        };
        throw Error('the entry threw');
        ",
    )
    .create(Arc::new(NoWakeup));
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut events = Vec::new();
    while !events
        .iter()
        .any(|event| matches!(event, EngineEvent::ScriptFinished) || event.is_fatal())
    {
        events.extend(engine.pump());
        assert!(
            Instant::now() < deadline,
            "the view never booted: {events:?}"
        );
        std::thread::yield_now();
    }
    let [
        EngineEvent::ScriptRunError(error),
        EngineEvent::ScriptFinished,
    ] = events.as_slice()
    else {
        panic!("one ScriptRunError, then ScriptFinished: {events:?}");
    };
    assert!(error.message.contains("the entry threw"), "{error}");
    assert!(engine.view.is_ready());
    engine
        .view
        .send_global_event("event", "[]".into())
        .expect("a ready view takes page updates");
}

#[test]
fn only_fatal_events_end_the_view() {
    let error = || crate::threads::platform_script_error("failed".to_owned());
    let background = || ScriptSource::Worker {
        id: WorkerId::from(WorkerKey::new(1)),
        url: "bobcat:bts".into(),
    };
    let events = [
        (EngineEvent::ScriptFinished, false),
        (
            EngineEvent::StartupFailed(LynxViewError::Script(error())),
            true,
        ),
        (EngineEvent::ScriptRunError(error()), false),
        (EngineEvent::Panicked(error()), true),
        (EngineEvent::ListenerFailed(error()), false),
        (EngineEvent::TimerFailed(error()), false),
        (
            EngineEvent::WorkerThrew {
                source: background(),
                error: error(),
            },
            false,
        ),
        (
            EngineEvent::WorkerEnded {
                source: background(),
                error: error(),
            },
            false,
        ),
        (
            EngineEvent::ScriptReported {
                source: background(),
                level: "fatal".to_owned(),
                message: "reported".to_owned(),
            },
            false,
        ),
        (
            EngineEvent::ConsoleMessage {
                source: ScriptSource::Main,
                level: "log".to_owned(),
                message: "logged".to_owned(),
            },
            false,
        ),
    ];
    for (event, fatal) in events {
        assert_eq!(event.is_fatal(), fatal, "{event:?}");
    }
}

#[test]
fn preloading_fonts_is_idempotent_from_any_thread() {
    preload_system_fonts();
    std::thread::spawn(preload_system_fonts)
        .join()
        .expect("the preloading thread finishes");
    preload_system_fonts();
}

#[test]
fn a_group_preloads_the_scripts_its_host_names() {
    let group =
        crate::test_support::block_on(LynxGroup::new(Arc::new(NoWakeup), StyleThreads::Sequential))
            .expect("the group starts");
    assert!(matches!(
        group.preload_text("not a tag", &["Hani"]),
        Err(LynxViewError::Engine(EngineError::InvalidLocale(tag))) if tag == "not a tag"
    ));
    assert!(matches!(
        group.preload_text("zh-Hant", &["Hani", "Han"]),
        Err(LynxViewError::Engine(EngineError::UnknownScript(script))) if script == "Han"
    ));
    group.preload_text("en-US", &[]).expect("nothing to refuse");
    group
        .preload_text("zh-Hant", &["Hani", "Latn"])
        .expect("a language tag and two scripts");
    group
        .preload_text("zh-Hant", &["Hani"])
        .expect("a second call");
}

#[test]
fn a_view_with_a_locale_boots() {
    let mut engine = TestViewSpec::new(
        r"
        globalThis.renderPage = function () {
          const page = __CreatePage('card', 0);
          const text = __CreateText(0);
          __AppendElement(text, __CreateRawText('繁體中文 and Latin'));
          __AppendElement(page, text);
        };
        ",
    )
    .with_locale("zh-Hant")
    .create(Arc::new(NoWakeup));

    let deadline = Instant::now() + Duration::from_secs(30);
    while engine.published_frame().is_none() {
        assert!(
            Instant::now() < deadline,
            "boot never published a frame with a locale set"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let mut booted = false;
    while !booted {
        for event in engine.pump() {
            match event {
                EngineEvent::ScriptFinished => booted = true,
                EngineEvent::StartupFailed(error) => panic!("the view did not boot: {error}"),
                EngineEvent::ScriptRunError(error) => panic!("the entry failed: {error}"),
                EngineEvent::Panicked(error) => panic!("the engine panicked: {error}"),
                _ => {}
            }
        }
        assert!(Instant::now() < deadline, "the view never finished booting");
        std::thread::yield_now();
    }
}

#[test]
fn a_locale_is_validated_with_the_fonts_before_anything_is_requested() {
    let error = stage_text_context(Vec::new(), None, Vec::new(), "not a tag")
        .expect_err("a tag with a space is not a language");
    assert!(
        matches!(&error, LynxViewError::Engine(EngineError::InvalidLocale(tag)) if tag == "not a tag"),
        "{error:?}"
    );

    let context =
        stage_text_context(Vec::new(), None, Vec::new(), "zh-Hant").expect("a well-formed tag");
    assert_eq!(
        context.locale().map(|locale| locale.as_str().to_owned()),
        Some("zh-Hant".to_owned())
    );
}

#[test]
fn a_source_prints_as_main_or_as_a_workers_id_and_url() {
    let worker = |key, url: &str| ScriptSource::Worker {
        id: WorkerId::from(WorkerKey::new(key)),
        url: url.into(),
    };
    assert_eq!(ScriptSource::Main.to_string(), "main");
    assert_eq!(worker(1, "bobcat:bts").to_string(), "worker 1 bobcat:bts");
    assert_eq!(
        worker(4, "app:///nested/worker.js").to_string(),
        "worker 4 app:///nested/worker.js"
    );
    assert_eq!(
        worker(5, "app:///nested/worker.js").to_string(),
        "worker 5 app:///nested/worker.js",
        "a second worker over the same URL"
    );
}

#[test]
fn both_group_threads_align_their_clocks_as_they_start() {
    let patience = Duration::from_secs(30);
    let (workers, workers_alignment) = WorkerHome::start_aligned_for_test();
    let (attach, attachments) = mpsc::unbounded_channel();
    let (ready, started) = oneshot::channel();
    let (clock, clock_end) = alignment_channel();
    let home = spawn_group(
        GroupStylePool::PerGroup(StyleThreads::Sequential),
        GroupLink {
            attach: attachments,
            requester: Arc::new(NoWakeup),
            ready,
            workers: workers.commands(),
            workers_trapped: workers.trapped(),
            clock: clock_end,
        },
    )
    .expect("bobcat-main starts");
    let main_alignment = crate::link::block_on_deadline(
        clock.answer(patience),
        crate::clock::ClockInstant::now() + patience,
    )
    .expect("bobcat-main runs");
    assert!(
        matches!(started.blocking_recv(), Ok(Ok(()))),
        "bobcat-main reports startup after aligning"
    );
    drop(attach);
    drop(home);
    drop(workers);
    for (thread, alignment) in [
        ("bobcat-workers", workers_alignment),
        ("bobcat-main", main_alignment),
    ] {
        let alignment = alignment.unwrap_or_else(|| panic!("{thread} aligned its clock"));
        let error = i64::try_from(alignment.round_trip().as_nanos() / 2).unwrap() + 1;
        assert!(
            alignment.offset_nanos().abs() <= error,
            "{thread}: one process clock, so the offset is within half the round trip: {alignment:?}"
        );
        assert!(alignment.round_trip() < patience);
    }
}

#[test]
fn sequential_groups_reuse_one_shared_style_pool() {
    let pool = SharedStylePool::new(StyleThreads::Fixed(
        NonZeroUsize::new(2).expect("a positive worker count"),
    ))
    .expect("shared style pool starts");
    assert_eq!(pool.thread_count(), 2);

    for index in 0..3 {
        let script = format!(
            r"
            globalThis.renderPage = function () {{
              const page = __CreatePage('card', 0);
              for (let i = 0; i < 64; i += 1) {{
                const box = __CreateView(0);
                __SetInlineStyles(box, 'width: 10px; height: 10px; background-color: #112233;');
                __AppendElement(page, box);
              }}
              page.dataset = {{ navigation: {index} }};
            }};
            "
        );
        let mut engine = TestViewSpec::new(&script)
            .with_style_pool(pool.clone())
            .create(Arc::new(NoWakeup));
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut booted = false;
        while !booted {
            assert!(
                Instant::now() < deadline,
                "navigation {index} never booted on shared style pool"
            );
            for event in engine.pump() {
                match event {
                    EngineEvent::ScriptFinished => booted = true,
                    EngineEvent::StartupFailed(error) => {
                        panic!("navigation {index} failed to boot: {error}")
                    }
                    EngineEvent::ScriptRunError(error) => {
                        panic!("navigation {index} script error: {error}")
                    }
                    EngineEvent::Panicked(error) => {
                        panic!("navigation {index} panicked: {error}")
                    }
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            engine.published_frame().is_some(),
            "navigation {index} published a styled frame"
        );
    }
}

#[test]
fn wait_idle_drains_dropped_views_and_clears_worker_shared_object() {
    let group =
        crate::test_support::block_on(LynxGroup::new(Arc::new(NoWakeup), StyleThreads::Sequential))
            .expect("the group starts");
    assert!(
        crate::test_support::block_on(group.wait_idle()),
        "a fresh group is immediately idle"
    );

    let run_view = |background: &str| -> Vec<String> {
        let mut view =
            TestViewSpec::new("globalThis.renderPage = function () { __CreatePage('card', 0); };")
                .with_background_entry(background)
                .create_view_in(&group);
        let mut painter = Painter::without_output(393.0, 727.0, 1.0);
        painter.attach(&view).expect("painter attaches");

        let deadline = Instant::now() + Duration::from_secs(30);
        let mut messages = Vec::new();
        while messages.is_empty() {
            for event in view.pump() {
                match event {
                    EngineEvent::StartupFailed(error) => panic!("startup failed: {error}"),
                    EngineEvent::Panicked(error) => panic!("panicked: {error}"),
                    EngineEvent::ConsoleMessage { message, .. } => messages.push(message),
                    _ => {}
                }
            }
            assert!(Instant::now() < deadline, "BTS never logged");
            std::thread::sleep(Duration::from_millis(1));
        }
        painter.detach();
        drop(view);
        messages
    };

    let first = run_view(
        "import { lynx, console } from 'bobcat:bts-runtime'; \
         lynx.setSharedData('secret', 'from-first'); \
         console.log(String(lynx.getSharedData('secret')));",
    );
    assert_eq!(first, ["from-first"]);
    assert!(
        crate::test_support::block_on(group.wait_idle()),
        "wait_idle waits for the dropped view and its BTS worker to finish"
    );

    let second = run_view(
        "import { lynx, console } from 'bobcat:bts-runtime'; \
         console.log(String(lynx.getSharedData('secret')));",
    );
    assert_eq!(
        second,
        ["undefined"],
        "after wait_idle, the previous view's BTS sharedObject is cleared"
    );
}

#[test]
fn wait_idle_returns_false_when_workers_trap() {
    let group =
        crate::test_support::block_on(LynxGroup::new(Arc::new(NoWakeup), StyleThreads::Sequential))
            .expect("the group starts");
    group
        .inner
        .workers
        .commands()
        .send(crate::background::WorkerCommand::Panic)
        .expect("send panic");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !group.inner.workers.trapped().load(Ordering::Acquire) {
        assert!(Instant::now() < deadline, "worker thread never trapped");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        !crate::test_support::block_on(group.wait_idle()),
        "a trapped worker thread reports unhealthy from wait_idle"
    );
}
