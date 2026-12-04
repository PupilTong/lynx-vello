//! A `.web.bundle` whose scripts are module bytecode (section label 8): a
//! page booted from it through `BytecodeBundles::defer`, a Lepus chunk and a
//! background script supplied as bytecode, a fetched lazy bundle installed by
//! `BytecodeBundles`, and every refusal: the default entry points, a frame
//! of another engine build, a duplicate path, a URL a source script also
//! has, and a module compiled under another name.
#![cfg(not(target_arch = "wasm32"))]

use std::sync::Arc;
use std::time::{Duration, Instant};

use bobcat_core::{
    BTS_CHUNK_PREAMBLE, EngineEvent, LynxGroup, MTS_CHUNK_PREAMBLE, ModuleBytecode, NoWakeup,
    StyleThreads,
};
use bobcat_resources::{Resources, ResourcesConfig};
use bobcat_source::web::{DecodeError, SectionLabel};
use bobcat_source::{
    BundleInstaller, BytecodeBundles, ContainerSources, DeferredPage, PageSource, SourceError,
    script_url,
};
use url::Url;
use vant::registry::ContainerInstaller;

const SCREEN: bobcat_core::ScreenMetrics =
    bobcat_core::ScreenMetrics::for_viewport(200.0, 200.0, 1.0);
const DEVICE: bobcat_core::DeviceSize = bobcat_core::DeviceSize::new(200.0, 200.0);

fn vouched() -> BytecodeBundles {
    #[expect(unsafe_code, reason = "the tests vouch for the bundles they write")]
    // SAFETY: every module these tests put in a bundle was compiled by this build's
    // compiler in this process; the one altered frame is refused by the frame check.
    unsafe {
        BytecodeBundles::new()
    }
}

fn compile(name: &Url, source: &str) -> ModuleBytecode {
    let runtime = quickjs_rust_bridge::Runtime::new().unwrap();
    let context = runtime.create_context().unwrap();
    ModuleBytecode::compile(&context, name.as_str(), source).unwrap()
}

fn mts(body: &str) -> String {
    format!("{MTS_CHUNK_PREAMBLE}{body}")
}

fn chunk(body: &str) -> String {
    mts(&format!("export default function () {{\n{body}\n}}"))
}

fn mts_value(expression: &str) -> String {
    mts(&format!("export default ({expression});"))
}

fn bts_value(expression: &str) -> String {
    format!("{BTS_CHUNK_PREAMBLE}export default ({expression});")
}

fn push(bytes: &mut Vec<u8>, field: &[u8]) {
    bytes.extend_from_slice(&u32::try_from(field.len()).unwrap().to_le_bytes());
    bytes.extend_from_slice(field);
}

fn web_bundle(root: Option<&str>, modules: &[(&str, &[u8])]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for word in [bobcat_source::web::MAGIC_0, bobcat_source::web::MAGIC_1, 1] {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    if let Some(root) = root {
        let mut lepus = 1u32.to_le_bytes().to_vec();
        push(&mut lepus, b"root");
        push(&mut lepus, root.as_bytes());
        bytes.extend_from_slice(&(SectionLabel::LepusCode as u32).to_le_bytes());
        push(&mut bytes, &lepus);
    }
    if !modules.is_empty() {
        let mut section = u32::try_from(modules.len()).unwrap().to_le_bytes().to_vec();
        for (path, framed) in modules {
            push(&mut section, path.as_bytes());
            push(&mut section, framed);
        }
        bytes.extend_from_slice(&(SectionLabel::ModuleBytecode as u32).to_le_bytes());
        push(&mut bytes, &section);
    }
    bytes
}

fn url(text: &str) -> Url {
    Url::parse(text).unwrap()
}

const PAGE: &str = "https://cdn.test/cards/page.web.bundle?v=1";

const ROOT: &str = "(function () {
  globalThis.__runs = [];
  var first = __LoadLepusChunk('counter', {});
  var second = __LoadLepusChunk('counter', {});
  var result = 'chunk ' + first + ',' + second + ' ' + globalThis.__runs.join(',');
  var page = __CreatePage('0', 0);
  var text = __CreateText(__GetElementUniqueID(page));
  __AppendElement(text, __CreateRawText(result));
  __AppendElement(page, text);
  __FlushElementTree();
  console.log(result);
})();";

const COUNTER: &str = "globalThis.__count = (globalThis.__count || 0) + 1;
globalThis.__runs.push('run' + globalThis.__count + (this === globalThis ? '' : ' with another this'));";

const APP_SERVICE: &str = "{ init: function () {
  console.log('background ' + [1, 2, 3].map(function (n) { return n * 2; }).join(','));
} }";

fn bytecode_page() -> Vec<u8> {
    let page = url(PAGE);
    let root = compile(&script_url(&page, "root.js"), &mts(ROOT));
    let counter = compile(&script_url(&page, "counter.js"), &chunk(COUNTER));
    let app = compile(
        &script_url(&page, "/app-service.js"),
        &bts_value(APP_SERVICE),
    );
    web_bundle(
        None,
        &[
            ("root.js", root.framed()),
            ("counter.js", counter.framed()),
            ("/app-service.js", app.framed()),
        ],
    )
}

#[tokio::test]
async fn a_bytecode_page_boots_deferred_and_runs_its_chunk_twice_and_its_background_script() {
    let page = vouched().defer(&url(PAGE), bytecode_page()).unwrap();
    let sources = page.view_sources(SCREEN, DEVICE, "en-US");
    assert_eq!(
        sources.entry,
        "https://cdn.test/cards/page.web.bundle/root.js?v=1"
    );
    run(
        "page",
        &page,
        &[],
        Arc::new(BundleInstaller),
        &["chunk true,true run1,run2", "background 2,4,6"],
    )
    .await;
}

#[test]
fn the_default_entry_points_refuse_a_bytecode_bundle() {
    let input = url(PAGE);
    let bytes = bytecode_page();
    for result in [
        PageSource::defer(&input, bytes.clone()).map(drop),
        PageSource::from_bytes(&input, &bytes).map(drop),
        ContainerSources::from_bytes(&input, &bytes).map(drop),
    ] {
        assert!(
            matches!(
                result,
                Err(SourceError::DecodeWebBundle {
                    source: DecodeError::ModuleBytecodeRefused,
                    ..
                })
            ),
            "{result:?}"
        );
    }
    assert!(bobcat_source::web::decode(&bytes).is_err());
    let error = PageSource::from_bytes(&input, &bytes).unwrap_err();
    assert!(error.to_string().contains("module bytecode"), "{error}");
}

fn refusal(bytes: &[u8]) -> String {
    let error = vouched()
        .container_from_bytes(&url(PAGE), bytes)
        .unwrap_err();
    assert!(
        matches!(
            error,
            SourceError::DecodeWebBundle { .. } | SourceError::ConflictingSection { .. }
        ),
        "{error}"
    );
    error.to_string()
}

#[test]
fn a_vouched_bundle_is_still_checked_entry_by_entry() {
    let page = url(PAGE);
    let root = compile(&script_url(&page, "root.js"), &mts("console.log(1);"));

    let mut other_engine = root.framed().to_vec();
    other_engine[0] ^= 0xFF;
    let message = refusal(&web_bundle(None, &[("root.js", &other_engine)]));
    assert!(
        message.contains("`root.js`") && message.contains("another engine build"),
        "{message}"
    );

    let message = refusal(&web_bundle(
        None,
        &[("root.js", root.framed()), ("root.js", root.framed())],
    ));
    assert!(message.contains("`root.js` occurs twice"), "{message}");

    let message = refusal(&web_bundle(
        Some("console.log(1);"),
        &[("/root.js", root.framed())],
    ));
    assert!(
        message.contains("names `https://cdn.test/cards/page.web.bundle/root.js")
            && message.contains("twice"),
        "{message}"
    );

    let lib = web_bundle(None, &[("lib.js", root.framed())]);
    assert!(matches!(
        vouched().defer(&page, lib.clone()),
        Err(SourceError::MissingRoot(_))
    ));
    let container = vouched().container_from_bytes(&page, &lib).unwrap();
    assert!(container.entry().is_none() && container.scripts().is_empty());

    let page_source = vouched()
        .page_from_bytes(&page, &web_bundle(None, &[("/root.js", root.framed())]))
        .unwrap();
    assert_eq!(
        page_source.view_sources(SCREEN, DEVICE, "en-US").entry,
        "https://cdn.test/cards/page.web.bundle/root.js?v=1"
    );
}

const LAZY_PAGE: &str = "https://cdn.test/cards/lazy.web.bundle";
const LAZY: &str = "https://cdn.test/cards/lazy-bundle/lazy.web.bundle";

const LAZY_ROOT: &str = "(function () {
  var url = __Card__.slice(0, __Card__.lastIndexOf('/') + 1) + 'lazy-bundle/lazy.web.bundle';
  var page = __CreatePage('0', 0);
  __FlushElementTree();
  lynx.fetchBundle(url, {}).then(function (info) {
    var result;
    if (info.code === 0) {
      try {
        result = 'lazy loaded ' + lynx.loadScript('main-thread', { bundleName: url })();
      } catch (error) {
        result = 'lazy load-failed ' + (error && error.name);
      }
    } else {
      result = 'lazy code:' + info.code;
      console.log('lazy error_msg ' + info.error_msg);
    }
    console.log(result);
  });
})();";

fn lazy_bundle(name: &Url) -> Vec<u8> {
    let module = compile(name, &mts_value("function () { return 1; }"));
    web_bundle(None, &[("main-thread.js", module.framed())])
}

#[tokio::test]
async fn a_fetched_bytecode_bundle_follows_its_installer() {
    let page = PageSource::defer(&url(LAZY_PAGE), web_bundle(Some(LAZY_ROOT), &[])).unwrap();
    let lazy = url(LAZY);
    let named = lazy_bundle(&script_url(&lazy, "main-thread.js"));
    run(
        "lazy vouched",
        &page,
        &named,
        Arc::new(vouched()),
        &["lazy loaded 1"],
    )
    .await;

    let lines = run(
        "lazy refused",
        &page,
        &named,
        Arc::new(BundleInstaller),
        &["lazy code:-1"],
    )
    .await;
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("lazy error_msg") && line.contains("module bytecode")),
        "{lines:?}"
    );

    let misnamed = lazy_bundle(&url("https://cdn.test/elsewhere/main-thread.js"));
    run(
        "lazy misnamed",
        &page,
        &misnamed,
        Arc::new(vouched()),
        &["lazy load-failed TypeError"],
    )
    .await;
}

async fn run(
    label: &str,
    page: &DeferredPage,
    lazy: &[u8],
    installer: Arc<dyn ContainerInstaller<bobcat_core::PreparsedStyleSheet, ModuleBytecode>>,
    expected: &[&str],
) -> Vec<String> {
    let resources = Resources::new(
        ResourcesConfig {
            base_url: Some(page.input_url().clone()),
            container_installer: Some(installer),
            ..ResourcesConfig::default()
        },
        || {},
    );
    page.register_in_background(&resources);
    if !lazy.is_empty() {
        resources.register(LAZY, lazy.to_vec(), None).unwrap();
    }
    let sources = page.view_sources(SCREEN, DEVICE, "en-US");
    let group = LynxGroup::new(Arc::new(NoWakeup), StyleThreads::Auto)
        .await
        .unwrap();
    let mut view = group
        .create_lynx_view(200.0, 200.0, 1.0, resources.builder(), Vec::new(), sources)
        .unwrap();
    let mut painter =
        bobcat_core::Painter::new(bobcat_core::DrawTarget::Offscreen, 200.0, 200.0, 1.0)
            .await
            .unwrap();
    painter.attach(&view).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut lines = Vec::new();
    loop {
        for event in view.pump() {
            match event {
                EngineEvent::ScriptFinished => {}
                EngineEvent::ConsoleMessage { message, .. } => {
                    eprintln!("{label}: {message}");
                    lines.push(message);
                }
                other => panic!("{label}: unexpected runtime event: {other:?}"),
            }
        }
        painter.pump().unwrap();
        if expected
            .iter()
            .all(|line| lines.iter().any(|seen| seen == line))
        {
            return lines;
        }
        assert!(Instant::now() < deadline, "{label}: only {lines:?}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}
