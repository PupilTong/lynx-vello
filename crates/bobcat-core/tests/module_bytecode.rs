//! Module bytecode end to end: a fetcher answering
//! [`LoadedSource::ModuleBytecode`] with bytecode this engine's compiler
//! wrote ([`ModuleBytecode::compile`]), on a real view's main-thread realm
//! and its background Worker realm. Each realm boots from a bytecode entry,
//! `import()`s a bytecode module, statically imports one through a
//! `require`d module, and `require`s one from its running entry body. A
//! module whose inner name is not the URL it answers fails its import with
//! an error the realm catches.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bobcat_core::resource::{
    LoadedSource, ResourceError, ResourceErrorKind, ResourceErrorPhase, ResourceFetcher,
    RetryAdvice, SourceCompletion, SourceRequest,
};
use bobcat_core::{
    DrawTarget, EngineEvent, LynxGroup, MTS_CHUNK_PREAMBLE, ModuleBytecode, NoWakeup, Painter,
    StyleThreads, ViewSources,
};

const SCREEN: bobcat_core::ScreenMetrics =
    bobcat_core::ScreenMetrics::for_viewport(32.0, 24.0, 1.0);
const DEVICE: bobcat_core::DeviceSize = bobcat_core::DeviceSize::new(32.0, 24.0);

const MAIN_URL: &str = "app:///main.js";
const BACKGROUND_URL: &str = "app:///background.js";

const MAIN_BODY: &str = r"
import { createRequire } from 'bobcat:module';
const require = createRequire(import.meta.url);
const dep = require('./dep.js');
console.log(['main', dep.value, dep.url].join(' '));
import('./lazy.js').then(
  (module) => console.log('main import ' + module.value),
  (error) => console.log('main import failed ' + error.message));
import('./misnamed.js').then(
  () => console.log('main misnamed loaded'),
  (error) => console.log('main misnamed ' + error.name + ': ' + error.message));
globalThis.renderPage = function () {
  __AppendElement(__CreatePage('card', 0), __CreateView(0));
};
";

const BACKGROUND_BODY: &str = r"
import { console } from 'bobcat:bts-runtime';
import { createRequire } from 'bobcat:module';
const require = createRequire(import.meta.url);
const dep = require('./bts/dep.js');
console.log(['background', dep.value].join(' '));
import('./bts/lazy.js').then(
  (module) => console.log('background import ' + module.value),
  (error) => console.log('background import failed ' + error.message));
";

struct Served {
    answers: Arc<HashMap<String, ModuleBytecode>>,
}

impl bobcat_core::FrameImages for Served {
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

impl ResourceFetcher for Served {
    fn request_source(&self, request: SourceRequest, completion: SourceCompletion) {
        let url = match &request {
            SourceRequest::Module(url)
            | SourceRequest::StyleSheet(url)
            | SourceRequest::Font { url }
            | SourceRequest::Fetch { url, .. } => url.clone(),
        };
        let answer = match (&request, self.answers.get(&url)) {
            (SourceRequest::Module(_), Some(module)) => Ok(LoadedSource::ModuleBytecode {
                module: module.clone(),
                url: url.clone(),
            }),
            _ => Err(ResourceError {
                kind: ResourceErrorKind::NotFound,
                phase: ResourceErrorPhase::Resolve,
                locator: Some(Arc::from(url.as_str())),
                message: "this page has no such file".into(),
                retry: RetryAdvice::Never,
            }
            .into()),
        };
        completion.complete(answer);
    }
}

fn compiled(name: &str, source: &str) -> ModuleBytecode {
    let runtime = quickjs_rust_bridge::Runtime::new().unwrap();
    let compiler = runtime.create_context().unwrap();
    ModuleBytecode::compile(&compiler, name, source).unwrap()
}

async fn logs_of(
    main: &str,
    background: Option<&str>,
    answers: HashMap<String, ModuleBytecode>,
    expected: usize,
) -> Vec<String> {
    let group = LynxGroup::new(Arc::new(NoWakeup), StyleThreads::Sequential)
        .await
        .expect("the group starts");
    let mut sources = ViewSources::new("app:///", main, SCREEN, DEVICE, "en-US");
    sources.background_entry = background.map(str::to_owned);
    let answers = Arc::new(answers);
    let mut view = group
        .create_lynx_view(
            32.0,
            24.0,
            1.0,
            move |_reports| Served { answers },
            Vec::new(),
            sources,
        )
        .expect("the view is built");
    let mut painter = Painter::new(DrawTarget::Offscreen, 32.0, 24.0, 1.0)
        .await
        .expect("the painter is built");
    painter.attach(&view).expect("a fresh view takes a painter");

    let deadline = Instant::now() + Duration::from_secs(30);
    let mut logged = Vec::new();
    let mut booted = false;
    while !booted || logged.len() < expected {
        for event in view.pump() {
            match event {
                EngineEvent::ConsoleMessage { message, .. } => logged.push(message),
                EngineEvent::ScriptFinished => booted = true,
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
        assert!(
            Instant::now() < deadline,
            "the realms logged everything: {logged:?}"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    logged.sort();
    logged
}

#[tokio::test]
async fn both_realms_load_module_bytecode_on_every_path() {
    let mut answers = HashMap::new();
    answers.insert(
        MAIN_URL.to_owned(),
        compiled(MAIN_URL, &format!("{MTS_CHUNK_PREAMBLE}{MAIN_BODY}")),
    );
    answers.insert(
        "app:///dep.js".to_owned(),
        compiled(
            "app:///dep.js",
            "import { base } from './base.js';\n\
             export const value = base + 1;\n\
             export const url = import.meta.url;",
        ),
    );
    answers.insert(
        "app:///base.js".to_owned(),
        compiled("app:///base.js", "export const base = 41;"),
    );
    answers.insert(
        "app:///lazy.js".to_owned(),
        compiled("app:///lazy.js", "export const value = 7;"),
    );
    answers.insert(
        "app:///misnamed.js".to_owned(),
        compiled("app:///elsewhere.js", "export const value = 0;"),
    );
    answers.insert(
        BACKGROUND_URL.to_owned(),
        compiled(BACKGROUND_URL, BACKGROUND_BODY),
    );
    answers.insert(
        "app:///bts/dep.js".to_owned(),
        compiled("app:///bts/dep.js", "export const value = 43;"),
    );
    answers.insert(
        "app:///bts/lazy.js".to_owned(),
        compiled("app:///bts/lazy.js", "export const value = 8;"),
    );

    assert_eq!(
        logs_of(MAIN_URL, Some(BACKGROUND_URL), answers, 5).await,
        [
            "background 43",
            "background import 8",
            "main 42 app:///dep.js",
            "main import 7",
            "main misnamed TypeError: module 'app:///misnamed.js' cannot be read from the \
             bytecode it was supplied as",
        ]
    );
}
