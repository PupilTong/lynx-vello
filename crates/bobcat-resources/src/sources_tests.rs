use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::Duration;

use bobcat_core::ModuleBytecode;

use super::*;
use crate::ResourcesConfig;

static FLUSHES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn compiled_module(name: &str, source: &str) -> ModuleBytecode {
    let runtime = quickjs_rust_bridge::Runtime::new().unwrap();
    let compiler = runtime.create_context().unwrap();
    ModuleBytecode::compile(&compiler, name, source).unwrap()
}

fn chunk_module() -> ModuleBytecode {
    compiled_module("app:///page/card.web.bundle/chunk.js", "export default 3;")
}

fn resources() -> Resources {
    Resources::new(
        ResourcesConfig {
            base_url: Some(Url::parse("app:///page/main.js").unwrap()),
            log_to_stderr: false,
            ..ResourcesConfig::default()
        },
        || panic!("stylesheet loads do not wake the image host"),
    )
}

async fn result(mut response: CachedStyle) -> SourceResult {
    tokio::time::timeout(Duration::from_secs(10), response.wait_for(Option::is_some))
        .await
        .expect("stylesheet load finishes")
        .expect("loader answers")
        .as_ref()
        .unwrap()
        .clone()
}

async fn text(response: CachedStyle) -> String {
    match result(response).await.unwrap() {
        LoadedSource::StyleSheet(StyleSheetSource::Text(text)) => text,
        source => panic!("expected CSS text, got {source:?}"),
    }
}

fn load(resources: &Resources, url: &str, kind: SourceKind) -> CachedStyle {
    let url = Url::parse(url).expect("a URL");
    let (sender, response) = watch::channel(None);
    if kind == SourceKind::Fetch {
        request_fetch(resources, url, false, Destination::Cache(sender));
    } else {
        start(
            resources,
            url,
            kind,
            LoadSink::Source(Destination::Cache(sender)),
        );
    }
    response
}

struct TestFetch(CachedStyle);

impl TestFetch {
    fn is_pending(&self) -> bool {
        self.0.borrow().is_none()
    }

    async fn finish(self) -> SourceResult {
        result(self.0).await
    }
}

fn start_test_fetch(resources: &Resources, url: Url, timed: bool) -> TestFetch {
    let (sender, receiver) = watch::channel(None);
    request_fetch(resources, url, timed, Destination::Cache(sender));
    TestFetch(receiver)
}

fn load_specifier_fetch(resources: &Resources, specifier: &str, timed: bool) -> TestFetch {
    let url = resources
        .shared
        .transports
        .resolve(specifier, resources.base_url().as_ref())
        .expect("a fetch URL");
    start_test_fetch(resources, url, timed)
}

async fn font(resources: &Resources, url: &str) -> Vec<u8> {
    match result(load(resources, url, SourceKind::Font))
        .await
        .unwrap()
    {
        LoadedSource::Font(blob) => blob.as_ref().to_vec(),
        source => panic!("expected font bytes, got {source:?}"),
    }
}

const AHEM: &[u8] = include_bytes!("../../seldon/tests/fixtures/Ahem.ttf");

#[tokio::test]
async fn a_font_source_is_served_from_disk_without_utf8_validation() {
    let resources = resources();
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../seldon/tests/fixtures/Ahem.ttf"
    );

    let bytes = font(&resources, &format!("file://{path}")).await;

    assert_eq!(bytes, AHEM, "the face arrives byte for byte");
    assert!(std::str::from_utf8(&bytes).is_err());
}

#[tokio::test]
async fn every_view_loading_one_font_file_is_handed_the_same_mapping() {
    let resources = resources();
    let url = format!(
        "file://{}",
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../seldon/tests/fixtures/Ahem.ttf"
        )
    );
    let blob = async |resources: &Resources| match result(load(resources, &url, SourceKind::Font))
        .await
        .unwrap()
    {
        LoadedSource::Font(blob) => blob,
        source => panic!("expected font bytes, got {source:?}"),
    };

    let first = blob(&resources).await;
    let second = blob(&resources.new_scope()).await;

    assert_eq!(first.as_ref(), AHEM);
    assert_eq!(first.as_ref().as_ptr(), second.as_ref().as_ptr());
}

#[tokio::test]
async fn a_font_source_is_served_from_a_data_url() {
    let resources = resources();

    let bytes = font(&resources, "data:font/ttf;base64,AAEAAAA=").await;

    assert_eq!(bytes, [0x00, 0x01, 0x00, 0x00, 0x00]);
}

#[tokio::test]
async fn normalized_preloads_and_reads_share_pending_and_completed_work() {
    let resources = resources();
    let url = resources
        .register(
            "app:///page/a.css",
            ".box { width: 40px; }",
            Some("text/css"),
        )
        .unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let (started, pending) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let gate = Mutex::new(gate);
    resources.shared.set_fetch_hook(Arc::new({
        let reads = Arc::clone(&reads);
        move |_| {
            reads.fetch_add(1, Ordering::SeqCst);
            started.send(()).unwrap();
            gate.lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
        }
    }));
    preload(&resources, SourceRequest::StyleSheet("./a.css".into()));
    pending.recv_timeout(Duration::from_secs(10)).unwrap();
    preload(
        &resources,
        SourceRequest::StyleSheet("./sub/../a.css".into()),
    );
    let first = cached_style(&resources, url.clone());
    let second = cached_style(&resources.clone(), url.clone());
    assert!(first.borrow().is_none());
    release.send(()).unwrap();
    assert_eq!(text(first).await, ".box { width: 40px; }");
    assert_eq!(text(second).await, ".box { width: 40px; }");
    assert_eq!(
        text(cached_style(&resources, url)).await,
        ".box { width: 40px; }"
    );
    assert_eq!(reads.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn cached_failures_and_registration_changes_keep_their_source_semantics() {
    let resources = resources();
    let url = Url::parse("app:///page/a.css").unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    resources.shared.set_fetch_hook(Arc::new({
        let reads = Arc::clone(&reads);
        move |_| {
            reads.fetch_add(1, Ordering::SeqCst);
        }
    }));
    for _ in 0..2 {
        let Err(LynxViewError::Resource(error)) =
            result(cached_style(&resources, url.clone())).await
        else {
            panic!("unregistered app URL must preserve its resource error");
        };
        assert_eq!(error.kind, ResourceErrorKind::UnsupportedScheme);
    }
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    for css in [".box { width: 40px; }", ".box { width: 80px; }"] {
        resources
            .register(url.as_str(), css, Some("text/css"))
            .unwrap();
        assert_eq!(text(cached_style(&resources, url.clone())).await, css);
    }
    assert!(resources.unregister(url.as_str()));
    assert!(result(cached_style(&resources, url.clone())).await.is_err());
    resources
        .register(url.as_str(), ".box {}", Some("text/css"))
        .unwrap();
    assert_eq!(text(cached_style(&resources, url.clone())).await, ".box {}");
    resources.clear_registered();
    assert!(result(cached_style(&resources, url.clone())).await.is_err());
    resources
        .register_style_sheet(
            url.as_str(),
            Arc::new(bobcat_core::PreparsedStyleSheet::default()),
        )
        .unwrap();
    preload(&resources, SourceRequest::StyleSheet(url.to_string()));
    assert!(
        !resources.style_cache.borrow().contains_key(&url),
        "registered preparsed CSS needs no cache load"
    );
}

#[tokio::test]
async fn replacement_scope_and_registration_ignore_retired_load_results() {
    let resources = resources();
    let url = resources
        .register("app:///page/a.css", ".old {}", Some("text/css"))
        .unwrap();
    let retired = cached_style(&resources, url.clone());
    assert_eq!(text(retired.clone()).await, ".old {}");
    resources
        .register(url.as_str(), ".new {}", Some("text/css"))
        .unwrap();
    assert_eq!(text(cached_style(&resources, url.clone())).await, ".new {}");
    assert_eq!(text(retired).await, ".old {}");
    assert_eq!(text(cached_style(&resources, url.clone())).await, ".new {}");
    let replacement = resources.new_scope();
    assert!(
        result(cached_style(&replacement, url.clone()))
            .await
            .is_err()
    );
    replacement
        .register(url.as_str(), ".replacement {}", Some("text/css"))
        .unwrap();
    assert_eq!(
        text(cached_style(&replacement, url.clone())).await,
        ".replacement {}"
    );
    assert_eq!(text(cached_style(&resources, url)).await, ".new {}");
}

#[derive(Debug)]
struct ScriptInstaller {
    installed: Mutex<Vec<Url>>,
}

impl crate::ContainerInstaller<bobcat_core::PreparsedStyleSheet, bobcat_core::ModuleBytecode>
    for ScriptInstaller
{
    fn install(
        &self,
        url: &Url,
        bytes: &[u8],
        registrar: &crate::Registrar,
    ) -> Result<bool, String> {
        self.installed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(url.clone());
        if bytes == b"not a container" {
            return Err("these bytes are not a container".to_owned());
        }
        if bytes == b"an ordinary file" {
            return Ok(false);
        }
        registrar
            .register(
                &format!("{url}/x.js"),
                bytes.to_vec(),
                Some("text/javascript"),
            )
            .map_err(|error| error.to_string())?;
        Ok(true)
    }
}

fn installing(installer: Arc<ScriptInstaller>) -> Resources {
    Resources::new(
        ResourcesConfig {
            base_url: Some(Url::parse("app:///page/main.js").unwrap()),
            log_to_stderr: false,
            container_installer: Some(installer),
            ..ResourcesConfig::default()
        },
        || panic!("container loads do not wake the image host"),
    )
}

#[tokio::test]
async fn a_fetch_completes_where_the_host_installs_no_containers() {
    let resources = resources();
    resources
        .register("app:///page/lazy.bundle", b"payload".to_vec(), None)
        .unwrap();

    assert!(matches!(
        result(load(
            &resources,
            "app:///page/lazy.bundle",
            SourceKind::Fetch
        ))
        .await,
        Ok(LoadedSource::Fetched(_))
    ));
}

#[tokio::test]
async fn an_unrecognized_body_completes_the_fetch_and_registers_nothing() {
    let installer = Arc::new(ScriptInstaller {
        installed: Mutex::new(Vec::new()),
    });
    let resources = installing(Arc::clone(&installer));
    resources
        .register("app:///page/photo.png", b"an ordinary file".to_vec(), None)
        .unwrap();

    assert!(matches!(
        result(load(&resources, "app:///page/photo.png", SourceKind::Fetch)).await,
        Ok(LoadedSource::Fetched(_))
    ));
    assert_eq!(installer.installed.lock().unwrap().len(), 1);
    assert!(
        result(load(
            &resources,
            "app:///page/photo.png/x.js",
            SourceKind::Script
        ))
        .await
        .is_err()
    );
}

#[tokio::test]
async fn an_installed_container_answers_the_module_requests_it_registered() {
    let installer = Arc::new(ScriptInstaller {
        installed: Mutex::new(Vec::new()),
    });
    let resources = installing(Arc::clone(&installer));
    resources
        .register(
            "app:///lazy-bundle/child.bundle",
            b"export default 1;".to_vec(),
            None,
        )
        .unwrap();

    assert!(matches!(
        result(load(
            &resources,
            "app:///lazy-bundle/child.bundle",
            SourceKind::Fetch
        ))
        .await,
        Ok(LoadedSource::Fetched(_))
    ));

    let Ok(LoadedSource::Module { source, url }) = result(load(
        &resources,
        "app:///lazy-bundle/child.bundle/x.js",
        SourceKind::Script,
    ))
    .await
    else {
        panic!("the section the installer registered answers a module request");
    };
    assert_eq!(&*source, "export default 1;");
    assert_eq!(url, "app:///lazy-bundle/child.bundle/x.js");
    assert_eq!(
        installer
            .installed
            .lock()
            .unwrap()
            .iter()
            .map(Url::to_string)
            .collect::<Vec<_>>(),
        ["app:///lazy-bundle/child.bundle"]
    );
}

#[test]
fn a_rooted_container_specifier_resolves_at_the_pages_origin_root() {
    let resources = resources();
    resources
        .register("app:///lazy-bundle/child.bundle", b"body".to_vec(), None)
        .unwrap();

    let resolved = resources
        .shared
        .transports
        .resolve("/lazy-bundle/child.bundle", resources.base_url().as_ref())
        .expect("a rooted specifier resolves against the page");

    assert_eq!(resolved.as_str(), "app:///lazy-bundle/child.bundle");
}

#[tokio::test]
async fn an_installer_that_refuses_the_bytes_reports_its_own_message() {
    let installer = Arc::new(ScriptInstaller {
        installed: Mutex::new(Vec::new()),
    });
    let resources = installing(installer);
    resources
        .register("app:///page/bad.bundle", b"not a container".to_vec(), None)
        .unwrap();

    let Err(LynxViewError::Resource(error)) = result(load(
        &resources,
        "app:///page/bad.bundle",
        SourceKind::Fetch,
    ))
    .await
    else {
        panic!("the installer's refusal fails the request");
    };

    assert_eq!(error.kind, ResourceErrorKind::ResponseBody);
    assert!(error.message.contains("not a container"));
}

#[tokio::test]
async fn a_completed_fetch_is_what_the_probe_answers_true_for() {
    let installer = Arc::new(ScriptInstaller {
        installed: Mutex::new(Vec::new()),
    });
    let resources = installing(Arc::clone(&installer));
    resources
        .register(
            "app:///lazy-bundle/child.bundle",
            b"export default 1;".to_vec(),
            None,
        )
        .unwrap();
    let (reports, _inbox) = bobcat_core::ImageInbox::new();
    let probe = bobcat_core::resource::ResourceFetcher::fetch_probe(&resources.for_view(reports))
        .expect("the reference fetcher always offers a probe");

    assert!(!probe("app:///lazy-bundle/child.bundle"));

    assert!(matches!(
        result(load(
            &resources,
            "app:///lazy-bundle/child.bundle",
            SourceKind::Fetch
        ))
        .await,
        Ok(LoadedSource::Fetched(_))
    ));

    assert!(probe("app:///lazy-bundle/child.bundle"));
    assert!(probe("/lazy-bundle/child.bundle"));
    assert!(!probe("app:///lazy-bundle/other.bundle"));
    assert!(!probe("::not a url::"));
}

#[tokio::test]
async fn a_failed_fetch_and_every_other_kind_leave_the_probe_false() {
    let resources = resources();
    resources
        .register("app:///page/sheet.css", b".a {}".to_vec(), Some("text/css"))
        .unwrap();
    resources
        .register(
            "app:///page/module.js",
            b"export default 1;".to_vec(),
            Some("text/javascript"),
        )
        .unwrap();
    let (reports, _inbox) = bobcat_core::ImageInbox::new();
    let probe = bobcat_core::resource::ResourceFetcher::fetch_probe(&resources.for_view(reports))
        .expect("the reference fetcher always offers a probe");

    assert!(
        result(load(
            &resources,
            "app:///page/gone.bundle",
            SourceKind::Fetch
        ))
        .await
        .is_err()
    );
    assert!(!probe("app:///page/gone.bundle"));

    assert!(
        result(load(
            &resources,
            "app:///page/sheet.css",
            SourceKind::StyleSheet
        ))
        .await
        .is_ok()
    );
    assert!(
        result(load(
            &resources,
            "app:///page/module.js",
            SourceKind::Script
        ))
        .await
        .is_ok()
    );
    assert!(!probe("app:///page/sheet.css"));
    assert!(!probe("app:///page/module.js"));
}

#[tokio::test]
async fn a_script_that_starts_with_bmp_magic_decodes_with_replacement() {
    let resources = resources();
    resources
        .register(
            "app:///page/map.js",
            b"BMap.x = '\xFF';".to_vec(),
            Some("text/javascript"),
        )
        .unwrap();

    match result(load(&resources, "app:///page/map.js", SourceKind::Script))
        .await
        .unwrap()
    {
        LoadedSource::Module { source, .. } => assert_eq!(&*source, "BMap.x = '\u{FFFD}';"),
        source => panic!("expected a module, got {source:?}"),
    }
}

#[test]
fn the_style_sheet_probe_answers_from_the_registry_alone() {
    let resources = resources();
    resources
        .register_style_sheet(
            "app:///page/child.bundle/custom_section/CSS.css",
            Arc::new(bobcat_core::PreparsedStyleSheet { rules: Vec::new() }),
        )
        .unwrap();
    resources
        .register("app:///page/text.css", b".a {}".to_vec(), Some("text/css"))
        .unwrap();
    let (reports, _inbox) = bobcat_core::ImageInbox::new();
    let probe =
        bobcat_core::resource::ResourceFetcher::style_sheet_probe(&resources.for_view(reports))
            .expect("the reference fetcher always offers a probe");

    assert!(probe("app:///page/child.bundle/custom_section/CSS.css"));
    assert!(probe("child.bundle/custom_section/CSS.css"));
    assert!(probe("/page/text.css"));
    assert!(!probe("app:///page/other.bundle/custom_section/CSS.css"));
    assert!(!probe(
        "https://cdn.test/child.bundle/custom_section/CSS.css"
    ));
    assert!(!probe("::not a url::"));
    assert!(resources.unregister("app:///page/text.css"));
    assert!(!probe("app:///page/text.css"));
}

fn install_held(
    resources: &Resources,
    container: &str,
    outcome: Result<(), String>,
) -> mpsc::Sender<()> {
    let (release, released) = mpsc::channel::<()>();
    let container = Url::parse(container).unwrap();
    let section = format!("{container}/root.js");
    let sheet = format!("{container}/style-info.css");
    let bytecode = format!("{container}/chunk.js");
    resources.register_in_background(&container, move |registrar| {
        released.recv().expect("the test lets the install go");
        registrar
            .register(
                &section,
                b"export default 2;".to_vec(),
                Some("text/javascript"),
            )
            .unwrap();
        registrar
            .register_style_sheet(
                &sheet,
                Arc::new(bobcat_core::PreparsedStyleSheet::default()),
            )
            .unwrap();
        registrar
            .register_module_bytecode(&bytecode, chunk_module())
            .unwrap();
        outcome
    });
    release
}

#[tokio::test]
async fn a_load_under_a_container_being_registered_waits_for_it() {
    let resources = resources();
    let release = install_held(&resources, "app:///page/card.web.bundle", Ok(()));

    let mut module = load(
        &resources,
        "app:///page/card.web.bundle/root.js",
        SourceKind::Script,
    );
    let sheet = load(
        &resources,
        "app:///page/card.web.bundle/style-info.css",
        SourceKind::StyleSheet,
    );
    resources
        .shared
        .transports
        .resolve(
            "/page/card.web.bundle/root.js",
            resources.base_url().as_ref(),
        )
        .expect("a held URL resolves");
    assert!(
        tokio::time::timeout(Duration::from_millis(50), module.changed())
            .await
            .is_err(),
        "the load waits while the install runs"
    );

    let bytecode = load(
        &resources,
        "app:///page/card.web.bundle/chunk.js",
        SourceKind::Script,
    );
    release.send(()).unwrap();
    let Ok(LoadedSource::Module { source, .. }) = result(module).await else {
        panic!("the held load answers what the install registered");
    };
    assert_eq!(&*source, "export default 2;");
    let Ok(LoadedSource::ModuleBytecode { module, url }) = result(bytecode).await else {
        panic!("the held load answers the module bytecode the install registered");
    };
    assert_eq!(module, chunk_module());
    assert_eq!(url, "app:///page/card.web.bundle/chunk.js");
    assert!(matches!(
        result(sheet).await,
        Ok(LoadedSource::StyleSheet(StyleSheetSource::Preparsed(_)))
    ));
    assert!(
        resources
            .shared
            .transports
            .installs
            .install_covering(&Url::parse("app:///page/card.web.bundle/root.js").unwrap())
            .is_none()
    );
}

#[tokio::test]
async fn a_load_past_an_ended_install_answers_its_pre_parsed_stylesheet() {
    let resources = resources();
    let sheet = Url::parse("app:///page/card.web.bundle/style-info.css").unwrap();
    resources
        .register_style_sheet(
            sheet.as_str(),
            Arc::new(bobcat_core::PreparsedStyleSheet::default()),
        )
        .unwrap();
    assert!(
        resources
            .shared
            .transports
            .installs
            .install_covering(&sheet)
            .is_none()
    );

    assert!(matches!(
        after_install(&resources.shared, &sheet, SourceKind::StyleSheet).await,
        Some(Ok(LoadedSource::StyleSheet(StyleSheetSource::Preparsed(_))))
    ));
    let script = Url::parse("app:///page/card.web.bundle/root.js").unwrap();
    assert!(
        after_install(&resources.shared, &script, SourceKind::Script)
            .await
            .is_none()
    );
}

#[tokio::test]
async fn a_failed_install_fails_the_loads_it_held() {
    let resources = resources();
    let release = install_held(
        &resources,
        "app:///page/card.web.bundle",
        Err("the bundle would not decode".to_owned()),
    );
    let module = load(
        &resources,
        "app:///page/card.web.bundle/root.js",
        SourceKind::Script,
    );
    release.send(()).unwrap();

    let Err(LynxViewError::Resource(error)) = result(module).await else {
        panic!("the install's failure is the load's");
    };
    assert_eq!(error.kind, ResourceErrorKind::ResponseBody);
    assert!(
        error.message.contains("would not decode"),
        "{}",
        error.message
    );
    assert!(
        resources
            .take_notes()
            .iter()
            .any(|note| note.contains("would not decode"))
    );
}

#[test]
fn an_install_holds_its_container_path_and_nothing_beside_it() {
    let resources = resources();
    let release = install_held(&resources, "app:///page/card.web.bundle?v=1", Ok(()));
    let held = |url: &str| {
        resources
            .shared
            .transports
            .installs
            .install_covering(&Url::parse(url).unwrap())
            .is_some()
    };
    assert!(held("app:///page/card.web.bundle?v=1"));
    assert!(held("app:///page/card.web.bundle?v=1#background-thread"));
    assert!(held("app:///page/card.web.bundle/root.js?v=1"));
    assert!(held(
        "app:///page/card.web.bundle/custom_section/CSS.css?v=1"
    ));
    assert!(!held("app:///page/card.web.bundle2/root.js"));
    assert!(!held("app:///page/other.js"));
    assert!(!held("other:///page/card.web.bundle/root.js"));
    drop(release);
}

mod code_cache {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicU64;

    use bytes::Bytes;
    use vant::artifact::{
        ArtifactCache, ArtifactConfig, ArtifactKey, Artifacts, SourceDigest, Variant,
    };

    use super::*;
    use crate::{DiskCacheConfig, NativePlatform, flush_code_cache};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "bobcat-resources-code-cache-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&path);
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn disk(dir: &Path) -> DiskCacheConfig {
        DiskCacheConfig {
            dir: dir.to_owned(),
            budget_bytes: 1 << 20,
            code_budget_bytes: 1 << 20,
        }
    }

    fn disk_resources(dir: &Path) -> (Resources, Vec<String>) {
        let (platform, notes) = NativePlatform::new(Some(&disk(dir)));
        let resources = Resources::with_platform(
            ResourcesConfig {
                base_url: Some(Url::parse("app:///page/main.js").unwrap()),
                log_to_stderr: false,
                ..ResourcesConfig::default()
            },
            platform,
            notes.clone(),
            || {},
        );
        (resources, notes)
    }

    fn script_text(test: &str) -> String {
        format!(
            "globalThis.{} = true;\n{}",
            test.replace('-', "_"),
            "// padding\n".repeat(128)
        )
    }

    fn key_of(text: &str, variant: &str) -> ArtifactKey {
        ArtifactKey {
            source: SourceDigest::of(text.as_bytes()),
            variant: Variant::of(&[b"test", variant.as_bytes()]),
        }
    }

    async fn deliver(resources: &Resources, url: &str, text: &str) {
        resources
            .register(url, text.to_owned(), Some("text/javascript"))
            .unwrap();
        match result(load(resources, url, SourceKind::Script))
            .await
            .unwrap()
        {
            LoadedSource::Module { source, .. } => assert_eq!(&*source, text),
            source => panic!("expected a script, got {source:?}"),
        }
    }

    fn plant(dir: &Path, key: ArtifactKey, artifact: &'static [u8]) {
        let memory = Arc::new(Artifacts::new(1 << 20));
        memory.insert(
            bobcat_core::script_engine_id(),
            key,
            Bytes::from_static(artifact),
        );
        let cache = ArtifactCache::open(
            memory,
            crate::FsStore::open(dir.join("code")).unwrap(),
            bobcat_core::script_engine_id(),
            ArtifactConfig::default(),
            std::time::SystemTime::now(),
        );
        assert_eq!(cache.flush(std::time::SystemTime::now()), 1);
    }

    fn stored(dir: &Path, key: ArtifactKey) -> bool {
        let memory = Arc::new(Artifacts::new(1 << 20));
        let cache = ArtifactCache::open(
            Arc::clone(&memory),
            crate::FsStore::open(dir.join("code")).unwrap(),
            bobcat_core::script_engine_id(),
            ArtifactConfig::default(),
            std::time::SystemTime::now(),
        );
        cache.preload(key.source, std::time::SystemTime::now());
        memory.contains(bobcat_core::script_engine_id(), key)
    }

    #[tokio::test]
    async fn a_scripts_bytecode_survives_into_a_second_resource_system_over_the_same_cache_directory()
     {
        let _flushes = FLUSHES.lock().await;
        let dir = TempDir::new();
        let text = script_text("survives-into-a-second-system");
        let key = key_of(&text, "survives");
        let engine = bobcat_core::script_engine_id();
        let global = Artifacts::global();
        {
            let (resources, _) = disk_resources(&dir.0);
            deliver(&resources, "app:///page/big.js", &text).await;
            global.insert(engine, key, Bytes::from_static(b"compiled"));
            flush_code_cache(&resources);
            let code = resources.shared.code.as_ref().expect("a code cache");
            tokio::time::timeout(Duration::from_secs(10), async {
                while code.flushing.load(Ordering::Acquire) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the flush ends");
            assert!(stored(&dir.0, key), "the flush wrote the artifact");
        }
        global.remove(engine, key);

        let (resources, _) = disk_resources(&dir.0);
        assert!(!global.contains(engine, key));
        deliver(&resources, "app:///page/big.js", &text).await;
        assert_eq!(
            global.get(engine, key).as_deref(),
            Some(&b"compiled"[..]),
            "delivering the text preloaded its artifact"
        );
        global.remove(engine, key);
    }

    #[tokio::test]
    async fn only_the_delivered_texts_artifacts_are_preloaded() {
        let _flushes = FLUSHES.lock().await;
        let dir = TempDir::new();
        let delivered = script_text("only-the-delivered-text-delivered");
        let other = script_text("only-the-delivered-text-other");
        let (delivered_key, other_key) = (key_of(&delivered, "a"), key_of(&other, "a"));
        plant(&dir.0, delivered_key, b"delivered");
        plant(&dir.0, other_key, b"other");
        let engine = bobcat_core::script_engine_id();

        let (resources, _) = disk_resources(&dir.0);
        deliver(&resources, "app:///page/delivered.js", &delivered).await;
        assert!(Artifacts::global().contains(engine, delivered_key));
        assert!(!Artifacts::global().contains(engine, other_key));
        Artifacts::global().remove(engine, delivered_key);
    }

    #[tokio::test]
    async fn a_script_under_the_threshold_is_not_preloaded() {
        let _flushes = FLUSHES.lock().await;
        let dir = TempDir::new();
        let text = "globalThis.a_script_under_the_threshold = true;";
        assert!(text.len() < bobcat_core::MIN_CACHED_SOURCE_BYTES);
        let key = key_of(text, "small");
        plant(&dir.0, key, b"small");

        let (resources, _) = disk_resources(&dir.0);
        deliver(&resources, "app:///page/small.js", text).await;
        assert!(!Artifacts::global().contains(bobcat_core::script_engine_id(), key));
    }

    #[tokio::test]
    async fn without_a_disk_cache_there_is_no_code_store_and_delivery_is_unchanged() {
        let resources = resources();
        assert!(resources.shared.code.is_none());
        let text = script_text("without-a-disk-cache");
        deliver(&resources, "app:///page/plain.js", &text).await;
        flush_code_cache(&resources);
    }

    #[tokio::test]
    async fn a_code_directory_that_cannot_be_opened_is_a_note_and_the_system_runs() {
        let dir = TempDir::new();
        std::fs::create_dir_all(&dir.0).unwrap();
        std::fs::write(dir.0.join("code"), b"not a directory").unwrap();

        let (resources, notes) = disk_resources(&dir.0);
        assert!(
            notes.iter().any(|note| note.contains("the code cache at")),
            "{notes:?}"
        );
        assert!(
            !notes.iter().any(|note| note.contains("the disk cache at")),
            "the byte tier opened: {notes:?}"
        );
        assert!(resources.shared.code.is_none());
        let text = script_text("a-code-directory-that-cannot-be-opened");
        deliver(&resources, "app:///page/runs.js", &text).await;
    }

    mod async_store {
        use std::collections::HashMap;
        use std::time::SystemTime;

        use vant::{
            ArtifactStore, AsyncStore, Estimate, Meta, NoStore, Parts, Platform, StoreError, Tier,
            Volatility,
        };

        use super::*;
        use crate::{NativeDecoder, NativeFetch};

        #[derive(Clone)]
        struct MemAsyncStore {
            entries: Arc<Mutex<HashMap<String, (Meta, Bytes)>>>,
            list_open: watch::Sender<bool>,
            puts_open: watch::Sender<bool>,
            puts: Arc<AtomicUsize>,
        }

        impl MemAsyncStore {
            fn with_list_open(list_open: bool) -> Self {
                Self {
                    entries: Arc::default(),
                    list_open: watch::Sender::new(list_open),
                    puts_open: watch::Sender::new(true),
                    puts: Arc::default(),
                }
            }

            fn new() -> Self {
                Self::with_list_open(true)
            }

            fn new_gated() -> Self {
                Self::with_list_open(false)
            }

            fn plant(&self, key: ArtifactKey, artifact: &[u8]) {
                let engine = bobcat_core::script_engine_id();
                let entry = vant::artifact::encode(engine, key, artifact);
                let key_name = name(key);
                self.entries.lock().unwrap().insert(
                    key_name.clone(),
                    (
                        Meta {
                            key: key_name,
                            len: entry.len() as u64,
                            last_used: SystemTime::now(),
                            record: serde_json::json!({
                                "engine": format!("{:016x}", engine.0),
                                "source": format!("{:032x}", key.source.0),
                                "variant": format!("{:016x}", key.variant.0),
                            }),
                        },
                        Bytes::from(entry),
                    ),
                );
            }

            fn holds(&self, name: &str) -> bool {
                self.entries.lock().unwrap().contains_key(name)
            }
        }

        impl AsyncStore for MemAsyncStore {
            fn scan(&self) -> impl Future<Output = Result<Vec<Meta>, StoreError>> + Send {
                let store = self.clone();
                let mut open = self.list_open.subscribe();
                async move {
                    let _ = open.wait_for(|open| *open).await;
                    let metas = store
                        .entries
                        .lock()
                        .unwrap()
                        .values()
                        .map(|(meta, _)| meta.clone())
                        .collect();
                    Ok(metas)
                }
            }

            fn get(
                &self,
                key: &str,
            ) -> impl Future<Output = Result<Option<(Meta, Bytes)>, StoreError>> + Send
            {
                std::future::ready(Ok(self.entries.lock().unwrap().get(key).cloned()))
            }

            fn put(
                &self,
                meta: &Meta,
                body: Bytes,
            ) -> impl Future<Output = Result<(), StoreError>> + Send {
                let (store, meta) = (self.clone(), meta.clone());
                let mut open = self.puts_open.subscribe();
                async move {
                    let _ = open.wait_for(|open| *open).await;
                    store.puts.fetch_add(1, Ordering::Relaxed);
                    store
                        .entries
                        .lock()
                        .unwrap()
                        .insert(meta.key.clone(), (meta, body));
                    Ok(())
                }
            }

            fn delete(&self, key: &str) -> impl Future<Output = Result<(), StoreError>> + Send {
                self.entries.lock().unwrap().remove(key);
                std::future::ready(Ok(()))
            }

            fn touch(
                &self,
                key: &str,
                now: SystemTime,
            ) -> impl Future<Output = Result<(), StoreError>> + Send {
                if let Some(entry) = self.entries.lock().unwrap().get_mut(key) {
                    entry.0.last_used = now;
                }
                std::future::ready(Ok(()))
            }

            fn estimate(&self) -> impl Future<Output = Estimate> + Send {
                std::future::ready(Estimate::default())
            }

            fn volatility(&self) -> Volatility {
                Volatility::EvictableAnytime
            }
        }

        struct AsyncPlatform(MemAsyncStore);

        impl Platform for AsyncPlatform {
            type Fetch = NativeFetch;
            type Store = NoStore;
            type AsyncStore = MemAsyncStore;
            type Decoder = NativeDecoder;
            type Media = vant::media::NoMedia;
            type Sockets = vant::NoSockets;

            fn into_parts(self) -> Parts<NativeFetch, NoStore, MemAsyncStore, NativeDecoder> {
                Parts {
                    fetch: NativeFetch,
                    decoder: NativeDecoder,
                    media: vant::media::NoMedia,
                    sockets: vant::NoSockets,
                    bytes: None,
                    artifacts: Some(Tier {
                        store: ArtifactStore::Async(self.0),
                        budget: 1 << 20,
                    }),
                }
            }
        }

        fn async_resources(store: &MemAsyncStore) -> Resources<AsyncPlatform> {
            Resources::with_platform(
                ResourcesConfig {
                    base_url: Some(Url::parse("app:///page/main.js").unwrap()),
                    log_to_stderr: false,
                    ..ResourcesConfig::default()
                },
                AsyncPlatform(store.clone()),
                Vec::new(),
                || {},
            )
        }

        async fn deliver(resources: &Resources<AsyncPlatform>, url: &str, text: &str) {
            resources
                .register(url, text.to_owned(), Some("text/javascript"))
                .unwrap();
            let (sender, response) = watch::channel(None);
            start(
                resources,
                Url::parse(url).unwrap(),
                SourceKind::Script,
                LoadSink::Source(Destination::Cache(sender)),
            );
            match result(response).await.unwrap() {
                LoadedSource::Module { source, .. } => assert_eq!(&*source, text),
                source => panic!("expected a script, got {source:?}"),
            }
        }

        async fn flush_ended(resources: &Resources<AsyncPlatform>) {
            let code = resources.shared.code.as_ref().expect("a code cache");
            tokio::time::timeout(Duration::from_secs(10), async {
                while code.flushing.load(Ordering::Acquire) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the flush ends");
        }

        fn name(key: ArtifactKey) -> String {
            format!(
                "{:016x}/{:032x}/{:016x}",
                bobcat_core::script_engine_id().0,
                key.source.0,
                key.variant.0
            )
        }

        #[tokio::test]
        async fn bytecode_a_flush_wrote_is_admitted_before_the_script_is_delivered() {
            let _flushes = FLUSHES.lock().await;
            let store = MemAsyncStore::new();
            let text = script_text("async-store-admitted-before-delivery");
            let key = key_of(&text, "async");
            let engine = bobcat_core::script_engine_id();
            let global = Artifacts::global();
            {
                let resources = async_resources(&store);
                deliver(&resources, "app:///page/async.js", &text).await;
                global.insert(engine, key, Bytes::from_static(b"compiled"));
                flush_code_cache(&resources);
                flush_ended(&resources).await;
                assert!(store.holds(&name(key)), "the flush wrote the artifact");
            }
            global.remove(engine, key);

            let resources = async_resources(&store);
            deliver(&resources, "app:///page/async.js", &text).await;
            assert_eq!(
                global.get(engine, key).as_deref(),
                Some(&b"compiled"[..]),
                "the preload ran before the completion was delivered"
            );
            global.remove(engine, key);
        }

        #[tokio::test]
        async fn registered_text_admits_async_code_cache_artifact_without_fetch() {
            let _flushes = FLUSHES.lock().await;
            let store = MemAsyncStore::new();
            let text: Arc<str> = Arc::from(script_text("async-store-registered-text"));
            let key = key_of(&text, "async-text");
            let engine = bobcat_core::script_engine_id();
            let global = Artifacts::global();
            {
                let resources = async_resources(&store);
                let url = resources
                    .register_text(
                        "app:///page/async-text.js",
                        Arc::clone(&text),
                        Some("text/javascript"),
                    )
                    .unwrap();
                let handle = resources.executor.handle();
                match fast_answer(&resources, &url, SourceKind::Script) {
                    Some(FastAnswer::Immediate(answer)) => {
                        let LoadedSource::Module { source, .. } = answer.unwrap() else {
                            panic!("expected Module");
                        };
                        assert!(Arc::ptr_eq(&source, &text));
                    }
                    Some(FastAnswer::Preload { url, answer, plan }) => {
                        let delivered =
                            preload_registered(&resources.shared, &handle, &url, answer, plan)
                                .await
                                .unwrap();
                        let LoadedSource::Module { source, .. } = delivered else {
                            panic!("expected Module");
                        };
                        assert!(Arc::ptr_eq(&source, &text));
                    }
                    None => {
                        panic!("registered text should answer immediately or schedule preload");
                    }
                }

                global.insert(engine, key, Bytes::from_static(b"compiled-async"));
                flush_code_cache(&resources);
                flush_ended(&resources).await;
                assert!(store.holds(&name(key)));
            }
            global.remove(engine, key);

            let resources = async_resources(&store);
            resources
                .shared
                .set_fetch_hook(Arc::new(|url| panic!("unexpected fetch_job for {url}")));
            let url = resources
                .register_text(
                    "app:///page/async-text.js",
                    Arc::clone(&text),
                    Some("text/javascript"),
                )
                .unwrap();
            let handle = resources.executor.handle();
            let answer = match fast_answer(&resources, &url, SourceKind::Script) {
                Some(FastAnswer::Preload { url, answer, plan }) => {
                    preload_registered(&resources.shared, &handle, &url, answer, plan)
                        .await
                        .unwrap()
                }
                other => panic!("expected Preload for warm async store, got {other:?}"),
            };
            let LoadedSource::Module { source, .. } = answer else {
                panic!("expected Module");
            };
            assert!(Arc::ptr_eq(&source, &text));
            assert_eq!(
                global.get(engine, key).as_deref(),
                Some(&b"compiled-async"[..])
            );
            global.remove(engine, key);
        }

        #[tokio::test]
        async fn registered_text_schedules_preload_while_async_store_open_is_in_flight() {
            let _flushes = FLUSHES.lock().await;
            let store = MemAsyncStore::new_gated();
            let text: Arc<str> = Arc::from(script_text("async-store-gated-open"));
            let key = key_of(&text, "async-gated");
            let engine = bobcat_core::script_engine_id();
            let global = Artifacts::global();
            global.remove(engine, key);
            store.plant(key, b"compiled-gated");

            let resources = async_resources(&store);
            resources
                .shared
                .set_fetch_hook(Arc::new(|url| panic!("unexpected fetch_job for {url}")));
            let url = resources
                .register_text(
                    "app:///page/gated.js",
                    Arc::clone(&text),
                    Some("text/javascript"),
                )
                .unwrap();
            let handle = resources.executor.handle();
            let Some(FastAnswer::Preload { url, answer, plan }) =
                fast_answer(&resources, &url, SourceKind::Script)
            else {
                panic!("gated async store open must schedule preload");
            };
            store.list_open.send_replace(true);
            let delivered = preload_registered(&resources.shared, &handle, &url, answer, plan)
                .await
                .unwrap();
            let LoadedSource::Module { source, .. } = delivered else {
                panic!("expected Module");
            };
            assert!(Arc::ptr_eq(&source, &text));
            assert_eq!(
                global.get(engine, key).as_deref(),
                Some(&b"compiled-gated"[..])
            );
            global.remove(engine, key);
        }

        #[tokio::test]
        async fn a_turn_starts_no_flush_while_one_is_in_flight() {
            let _flushes = FLUSHES.lock().await;
            let store = MemAsyncStore::new();
            let engine = bobcat_core::script_engine_id();
            let global = Artifacts::global();
            let resources = async_resources(&store);
            let (first, second) = (
                key_of(&script_text("async-store-one-flush-first"), "async"),
                key_of(&script_text("async-store-one-flush-second"), "async"),
            );

            store.puts_open.send_replace(false);
            global.insert(engine, first, Bytes::from_static(b"first"));
            flush_code_cache(&resources);
            let code = resources.shared.code.as_ref().unwrap();
            assert!(code.flushing.load(Ordering::Acquire));
            tokio::time::timeout(Duration::from_secs(10), async {
                while global.has_pending() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the flush takes the queue");
            global.insert(engine, second, Bytes::from_static(b"second"));
            for _ in 0..3 {
                flush_code_cache(&resources);
            }
            assert!(global.has_pending(), "the second artifact is still queued");
            store.puts_open.send_replace(true);
            flush_ended(&resources).await;
            assert_eq!(store.puts.load(Ordering::Relaxed), 1);
            assert!(store.holds(&name(first)) && !store.holds(&name(second)));

            flush_code_cache(&resources);
            flush_ended(&resources).await;
            assert_eq!(store.puts.load(Ordering::Relaxed), 2);
            assert!(store.holds(&name(second)));
            global.remove(engine, first);
            global.remove(engine, second);
        }
    }
}

#[tokio::test]
async fn registered_module_bytecode_answers_only_a_module_request() {
    let resources = resources();
    let url = "app:///page/compiled.js";
    let compiled = compiled_module(url, "export default 1;");
    let registered = resources
        .register_module_bytecode(url, compiled.clone())
        .unwrap();
    assert_eq!(registered.as_str(), url);

    let Ok(LoadedSource::ModuleBytecode {
        module,
        url: answered,
    }) = result(load(&resources, url, SourceKind::Script)).await
    else {
        panic!("a module request reads module bytecode");
    };
    assert_eq!(module, compiled);
    assert_eq!(answered, url);

    for (kind, name) in [
        (SourceKind::StyleSheet, "stylesheet"),
        (SourceKind::Font, "font"),
        (SourceKind::Fetch, "fetch"),
    ] {
        let Err(LynxViewError::Resource(error)) = result(load(&resources, url, kind)).await else {
            panic!("a {name} request does not read module bytecode");
        };
        assert_eq!(
            error.kind,
            ResourceErrorKind::UnsupportedOperation,
            "{name}"
        );
        assert!(
            error.message.contains("module bytecode"),
            "{}",
            error.message
        );
    }
}

#[tokio::test]
async fn a_later_registration_replaces_module_bytecode_and_is_replaced_by_it() {
    let resources = resources();
    let url = "app:///page/replaced.js";
    resources
        .register(
            url,
            b"export default 'text';".to_vec(),
            Some("text/javascript"),
        )
        .unwrap();
    let compiled = compiled_module(url, "export default 'bytecode';");
    resources
        .register_module_bytecode(url, compiled.clone())
        .unwrap();
    let Ok(LoadedSource::ModuleBytecode { module, .. }) =
        result(load(&resources, url, SourceKind::Script)).await
    else {
        panic!("the bytecode replaced the text");
    };
    assert_eq!(module, compiled);

    let other = compiled_module(url, "export default 'other';");
    resources
        .register_module_bytecode(url, other.clone())
        .unwrap();
    let Ok(LoadedSource::ModuleBytecode { module, .. }) =
        result(load(&resources, url, SourceKind::Script)).await
    else {
        panic!("the second bytecode replaced the first");
    };
    assert_eq!(module, other);

    resources
        .register(
            url,
            b"export default 'text';".to_vec(),
            Some("text/javascript"),
        )
        .unwrap();
    let Ok(LoadedSource::Module { source, .. }) =
        result(load(&resources, url, SourceKind::Script)).await
    else {
        panic!("the text replaced the bytecode");
    };
    assert_eq!(&*source, "export default 'text';");
}

mod registered_text {
    use super::*;

    #[test]
    fn registered_text_script_answers_synchronously_without_copy_or_fetch() {
        let resources = resources();
        resources
            .shared
            .set_fetch_hook(Arc::new(|url| panic!("unexpected fetch_job for {url}")));
        let text: Arc<str> = Arc::from("export default 42;");
        let url = resources
            .register_text(
                "app:///page/fast.js",
                Arc::clone(&text),
                Some("text/javascript; charset=utf-8"),
            )
            .unwrap();

        let Some(FastAnswer::Immediate(Ok(LoadedSource::Module {
            source,
            url: answered,
        }))) = fast_answer(&resources, &url, SourceKind::Script)
        else {
            panic!("expected synchronous Immediate answer for Registered::Text script");
        };
        assert!(Arc::ptr_eq(&source, &text));
        assert_eq!(answered, url.as_str());
    }

    #[tokio::test]
    async fn registered_text_stylesheet_answers_synchronously_and_invalidates_style_cache() {
        let resources = resources();
        let reads = Arc::new(AtomicUsize::new(0));
        resources.shared.set_fetch_hook(Arc::new({
            let reads = Arc::clone(&reads);
            move |_| {
                reads.fetch_add(1, Ordering::SeqCst);
            }
        }));

        let url = resources
            .register("app:///page/style.css", ".old {}", Some("text/css"))
            .unwrap();
        assert_eq!(SuperText::read(&resources, &url).await, ".old {}");
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        assert!(resources.style_cache.borrow().contains_key(&url));

        resources
            .register_text(url.as_str(), ".new {}", Some("text/css; charset=utf-8"))
            .unwrap();
        assert!(
            !resources.style_cache.borrow().contains_key(&url),
            "register_text must invalidate stale style_cache entry"
        );

        preload(&resources, SourceRequest::StyleSheet(url.to_string()));
        assert!(
            !resources.style_cache.borrow().contains_key(&url),
            "Registered::Text stylesheet needs no style_cache task"
        );

        let Some(FastAnswer::Immediate(Ok(LoadedSource::StyleSheet(StyleSheetSource::Text(css))))) =
            fast_answer(&resources, &url, SourceKind::StyleSheet)
        else {
            panic!("expected synchronous Immediate stylesheet answer for Registered::Text");
        };
        assert_eq!(css, ".new {}");
        assert_eq!(reads.load(Ordering::SeqCst), 1);
    }

    struct SuperText;
    impl SuperText {
        async fn read(resources: &Resources, url: &Url) -> String {
            text(cached_style(resources, url.clone())).await
        }
    }

    #[tokio::test]
    async fn registered_text_waits_for_background_install_hold_without_fetch_hop() {
        let resources = resources();
        resources
            .shared
            .set_fetch_hook(Arc::new(|url| panic!("unexpected fetch_job for {url}")));
        let container = Url::parse("app:///page/card.web.bundle").unwrap();
        let script_url = Url::parse("app:///page/card.web.bundle/root.js").unwrap();
        resources
            .register_text(script_url.as_str(), "export default 'stale';", None)
            .unwrap();

        let (release, released) = mpsc::channel::<()>();
        let replacement: Arc<str> = Arc::from("export default 'fresh';");
        let replacement_for_install = Arc::clone(&replacement);
        resources.register_in_background(&container, move |registrar| {
            released.recv().unwrap();
            registrar
                .register_text(
                    "app:///page/card.web.bundle/root.js",
                    replacement_for_install,
                    Some("text/javascript; charset=utf-8"),
                )
                .unwrap();
            Ok(())
        });

        assert!(
            fast_answer(&resources, &script_url, SourceKind::Script).is_none(),
            "in-flight install must suppress fast_answer even when an older entry exists"
        );

        let mut held = load(&resources, script_url.as_str(), SourceKind::Script);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), held.changed())
                .await
                .is_err(),
            "load waits while background install runs"
        );

        release.send(()).unwrap();
        let Ok(LoadedSource::Module { source, url }) = result(held).await else {
            panic!("expected Module after install release");
        };
        assert!(Arc::ptr_eq(&source, &replacement));
        assert_eq!(url, script_url.as_str());
    }

    #[tokio::test]
    async fn registered_text_skips_fetch_and_preloads_code_cache_when_warm() {
        use vant::artifact::{
            ArtifactCache, ArtifactConfig, ArtifactKey, Artifacts, SourceDigest, Variant,
        };

        let _flushes = FLUSHES.lock().await;

        let dir = std::env::temp_dir().join(format!(
            "bobcat-resources-text-code-cache-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let text: Arc<str> = Arc::from(format!(
            "globalThis.text_code_cache = true;\n{}",
            "// padding\n".repeat(128)
        ));
        assert!(text.len() >= bobcat_core::MIN_CACHED_SOURCE_BYTES);
        let key = ArtifactKey {
            source: SourceDigest::of(text.as_bytes()),
            variant: Variant::of(&[b"test", b"text-fast"]),
        };
        let engine = bobcat_core::script_engine_id();

        let open_disk = || {
            let config = crate::DiskCacheConfig {
                dir: dir.clone(),
                budget_bytes: 1 << 20,
                code_budget_bytes: 1 << 20,
            };
            let (platform, notes) = crate::NativePlatform::new(Some(&config));
            Resources::with_platform(
                ResourcesConfig {
                    base_url: Some(Url::parse("app:///page/main.js").unwrap()),
                    log_to_stderr: false,
                    ..ResourcesConfig::default()
                },
                platform,
                notes,
                || {},
            )
        };

        let cold = open_disk();
        cold.shared
            .set_fetch_hook(Arc::new(|url| panic!("unexpected fetch_job for {url}")));
        let script_url = cold
            .register_text(
                "app:///page/cold.js",
                Arc::clone(&text),
                Some("text/javascript"),
            )
            .unwrap();
        assert!(matches!(
            fast_answer(&cold, &script_url, SourceKind::Script),
            Some(FastAnswer::Immediate(Ok(LoadedSource::Module { .. })))
        ));

        {
            let memory = Arc::new(Artifacts::new(1 << 20));
            memory.insert(engine, key, bytes::Bytes::from_static(b"compiled-text"));
            let cache = ArtifactCache::open(
                memory,
                crate::FsStore::open(dir.join("code")).unwrap(),
                engine,
                ArtifactConfig::default(),
                std::time::SystemTime::now(),
            );
            assert_eq!(cache.flush(std::time::SystemTime::now()), 1);
        }
        Artifacts::global().remove(engine, key);

        let warm = open_disk();
        warm.shared
            .set_fetch_hook(Arc::new(|url| panic!("unexpected fetch_job for {url}")));
        warm.register_text(
            script_url.as_str(),
            Arc::clone(&text),
            Some("text/javascript"),
        )
        .unwrap();
        let Some(FastAnswer::Preload { url, answer, plan }) =
            fast_answer(&warm, &script_url, SourceKind::Script)
        else {
            panic!("expected FastAnswer::Preload when warm artifact is absent from memory");
        };
        let handle = warm.executor.handle();
        let preloaded = preload_registered(&warm.shared, &handle, &url, answer, plan)
            .await
            .expect("preload succeeds");
        let LoadedSource::Module { source, .. } = preloaded else {
            panic!("expected Module");
        };
        assert!(Arc::ptr_eq(&source, &text));
        assert!(matches!(
            fast_answer(&warm, &script_url, SourceKind::Script),
            Some(FastAnswer::Immediate(Ok(LoadedSource::Module { .. })))
        ));
        for _ in 0..2 {
            assert_eq!(
                Artifacts::global().get(engine, key).as_deref(),
                Some(&b"compiled-text"[..])
            );
        }
        let read_again = fast_answer(&warm, &script_url, SourceKind::Script);
        assert!(matches!(read_again, Some(FastAnswer::Preload { .. })));

        Artifacts::global().remove(engine, key);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn registered_text_still_answers_plain_fetch_requests() {
        let installer = Arc::new(ScriptInstaller {
            installed: Mutex::new(Vec::new()),
        });
        let resources = installing(Arc::clone(&installer));
        let text: Arc<str> = Arc::from("export default 99;");
        resources
            .register_text(
                "app:///lazy-bundle/child.bundle",
                Arc::clone(&text),
                Some("text/javascript"),
            )
            .unwrap();

        assert!(matches!(
            result(load(
                &resources,
                "app:///lazy-bundle/child.bundle",
                SourceKind::Fetch
            ))
            .await,
            Ok(LoadedSource::Fetched(_))
        ));
        let Ok(LoadedSource::Module { source, .. }) = result(load(
            &resources,
            "app:///lazy-bundle/child.bundle/x.js",
            SourceKind::Script,
        ))
        .await
        else {
            panic!("installer registered child script");
        };
        assert_eq!(&*source, "export default 99;");
    }
}

mod style_retry {
    use std::collections::VecDeque;

    use bytes::Bytes;
    use http::header::CONTENT_TYPE;
    use http::{HeaderMap, HeaderValue};
    use vant::error::{Failure, RetryAdvice};
    use vant::{Fetch, NoStore, Parts, Platform, Request, Response};

    use super::*;
    use crate::NativeDecoder;

    type ScriptedStep = Box<dyn FnOnce() -> Result<Response, Failure> + Send>;

    #[derive(Clone, Default)]
    struct ScriptedFetch {
        calls: Arc<AtomicUsize>,
        steps: Arc<Mutex<VecDeque<ScriptedStep>>>,
    }

    impl ScriptedFetch {
        fn push(&self, step: impl FnOnce() -> Result<Response, Failure> + Send + 'static) {
            self.steps.lock().unwrap().push_back(Box::new(step));
        }
    }

    impl Fetch for ScriptedFetch {
        type Stream = vant::NoStream;

        fn fetch_blocking(&self, _request: &Request) -> Option<Result<Response, Failure>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let step = self
                .steps
                .lock()
                .unwrap()
                .pop_front()
                .expect("a scripted fetch step");
            Some(step())
        }

        fn fetch(&self, request: Request) -> impl Future<Output = Result<Response, Failure>> {
            std::future::ready(
                self.fetch_blocking(&request)
                    .expect("blocking step is always present"),
            )
        }

        fn owns_http_cache(&self) -> bool {
            false
        }
    }

    struct ScriptedPlatform(ScriptedFetch);

    impl Platform for ScriptedPlatform {
        type Fetch = ScriptedFetch;
        type Store = NoStore;
        type AsyncStore = NoStore;
        type Decoder = NativeDecoder;
        type Media = vant::media::NoMedia;
        type Sockets = vant::NoSockets;

        fn into_parts(self) -> Parts<ScriptedFetch, NoStore, NoStore, NativeDecoder> {
            Parts {
                fetch: self.0,
                decoder: NativeDecoder,
                media: vant::media::NoMedia,
                sockets: vant::NoSockets,
                bytes: None,
                artifacts: None,
            }
        }
    }

    fn scripted_resources(fetch: &ScriptedFetch) -> Resources<ScriptedPlatform> {
        Resources::with_platform(
            ResourcesConfig {
                base_url: Some(Url::parse("https://cards.test/page/main.js").unwrap()),
                log_to_stderr: false,
                ..ResourcesConfig::default()
            },
            ScriptedPlatform(fetch.clone()),
            Vec::new(),
            || panic!("stylesheet loads do not wake the image host"),
        )
    }

    fn cached_style_for<P: Platform>(resources: &Resources<P>, url: Url) -> CachedStyle {
        cached_style(resources, url)
    }

    fn ok_css(url: &Url, body: &'static [u8]) -> Response {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/css"));
        Response {
            url: url.clone(),
            status: 200,
            headers,
            body: Bytes::from_static(body),
        }
    }

    fn status_response(url: &Url, status: u16) -> Response {
        Response {
            url: url.clone(),
            status,
            headers: HeaderMap::new(),
            body: Bytes::new(),
        }
    }

    #[tokio::test]
    async fn transient_style_failures_coalesce_in_flight_and_do_not_poison_the_cache() {
        let fetch = ScriptedFetch::default();
        let resources = scripted_resources(&fetch);
        let url = Url::parse("https://cards.test/page/style.css").unwrap();

        let (started, in_flight) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        fetch.push({
            let url = url.clone();
            move || {
                started.send(()).unwrap();
                gate.recv_timeout(Duration::from_secs(10)).unwrap();
                Ok(status_response(&url, 503))
            }
        });
        fetch.push(|| {
            Err(vant::error::Failure::new(
                ResourceErrorKind::Io,
                ResourceErrorPhase::ReadBody,
                "timed out",
            )
            .with_retry(RetryAdvice::After(Duration::from_secs(1))))
        });
        fetch.push(|| {
            Err(vant::error::Failure::new(
                ResourceErrorKind::Connect,
                ResourceErrorPhase::Connect,
                "connection reset",
            )
            .with_retry(RetryAdvice::Immediate))
        });
        fetch.push({
            let url = url.clone();
            move || Ok(ok_css(&url, b".box { width: 42px; }"))
        });

        let first = cached_style_for(&resources, url.clone());
        in_flight.recv_timeout(Duration::from_secs(10)).unwrap();
        let second = cached_style_for(&resources.clone(), url.clone());
        assert_eq!(
            fetch.calls.load(Ordering::SeqCst),
            1,
            "concurrent callers coalesce onto the in-flight attempt"
        );

        release.send(()).unwrap();
        for waiter in [first, second] {
            let Err(LynxViewError::Resource(error)) = result(waiter).await else {
                panic!("joined in-flight callers must receive the 503 failure");
            };
            assert_eq!(error.kind, ResourceErrorKind::Unavailable);
            assert!(matches!(error.retry, RetryAdvice::After(_)));
        }

        let Err(LynxViewError::Resource(timeout)) =
            result(cached_style_for(&resources, url.clone())).await
        else {
            panic!("retry after 503 should hit the network and see the timeout");
        };
        assert_eq!(timeout.kind, ResourceErrorKind::Io);
        assert!(matches!(timeout.retry, RetryAdvice::After(_)));
        assert_eq!(fetch.calls.load(Ordering::SeqCst), 2);

        let Err(LynxViewError::Resource(reset)) =
            result(cached_style_for(&resources, url.clone())).await
        else {
            panic!("retry after timeout should hit the network and see the connect error");
        };
        assert_eq!(reset.kind, ResourceErrorKind::Connect);
        assert_eq!(reset.retry, RetryAdvice::Immediate);
        assert_eq!(fetch.calls.load(Ordering::SeqCst), 3);

        assert_eq!(
            text(cached_style_for(&resources, url.clone())).await,
            ".box { width: 42px; }"
        );
        assert_eq!(fetch.calls.load(Ordering::SeqCst), 4);

        assert_eq!(
            text(cached_style_for(&resources, url)).await,
            ".box { width: 42px; }"
        );
        assert_eq!(
            fetch.calls.load(Ordering::SeqCst),
            4,
            "successful response is cached"
        );
    }

    #[tokio::test]
    async fn terminal_style_failures_stay_cached() {
        let fetch = ScriptedFetch::default();
        let resources = scripted_resources(&fetch);

        let missing = Url::parse("https://cards.test/page/missing.css").unwrap();
        fetch.push({
            let url = missing.clone();
            move || Ok(status_response(&url, 404))
        });
        for _ in 0..2 {
            let Err(LynxViewError::Resource(error)) =
                result(cached_style_for(&resources, missing.clone())).await
            else {
                panic!("404 must fail");
            };
            assert_eq!(error.kind, ResourceErrorKind::NotFound);
            assert_eq!(error.retry, RetryAdvice::Never);
        }
        assert_eq!(
            fetch.calls.load(Ordering::SeqCst),
            1,
            "HTTP 404 is terminal and remains cached"
        );

        let invalid_utf8 = Url::parse("https://cards.test/page/bad-utf8.css").unwrap();
        fetch.push({
            let url = invalid_utf8.clone();
            move || {
                let mut headers = HeaderMap::new();
                headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/wasm"));
                Ok(Response {
                    url,
                    status: 200,
                    headers,
                    body: Bytes::from_static(&[0x80, 0x81, 0xff]),
                })
            }
        });
        for _ in 0..2 {
            assert!(matches!(
                result(cached_style_for(&resources, invalid_utf8.clone())).await,
                Err(LynxViewError::InvalidStyleSheetEncoding { .. })
            ));
        }
        assert_eq!(
            fetch.calls.load(Ordering::SeqCst),
            2,
            "invalid UTF-8 is terminal and remains cached"
        );
    }
}

#[tokio::test]
async fn concurrent_fetches_coalesce_transport_and_container_install_and_update_probe_first() {
    let installer = Arc::new(ScriptInstaller {
        installed: Mutex::new(Vec::new()),
    });
    let resources = installing(Arc::clone(&installer));
    resources
        .register(
            "app:///lazy-bundle/child.bundle",
            b"export default 42;".to_vec(),
            None,
        )
        .unwrap();
    let (reports, _inbox) = bobcat_core::ImageInbox::new();
    let probe = bobcat_core::resource::ResourceFetcher::fetch_probe(&resources.for_view(reports))
        .expect("the reference fetcher always offers a probe");

    let reads = Arc::new(AtomicUsize::new(0));
    let (started, pending) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let gate = Mutex::new(gate);
    resources.shared.set_fetch_hook(Arc::new({
        let reads = Arc::clone(&reads);
        move |_| {
            reads.fetch_add(1, Ordering::SeqCst);
            started.send(()).unwrap();
            gate.lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
        }
    }));

    let first = load_specifier_fetch(&resources, "/lazy-bundle/child.bundle", false);
    pending.recv_timeout(Duration::from_secs(10)).unwrap();
    let second = load_specifier_fetch(&resources, "/page/../lazy-bundle/child.bundle", false);
    assert!(first.is_pending());
    assert!(second.is_pending());

    release.send(()).unwrap();

    assert!(matches!(
        first.finish().await,
        Ok(LoadedSource::Fetched(outcome)) if outcome == FetchOutcome::default()
    ));
    assert!(
        probe("app:///lazy-bundle/child.bundle"),
        "FetchIndex is updated before waiters settle"
    );
    assert!(matches!(
        second.finish().await,
        Ok(LoadedSource::Fetched(outcome)) if outcome == FetchOutcome::default()
    ));
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    assert_eq!(installer.installed.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn concurrent_fetches_report_timestamps_only_to_timed_initiator() {
    let installer = Arc::new(ScriptInstaller {
        installed: Mutex::new(Vec::new()),
    });
    let resources = installing(Arc::clone(&installer));
    let payload = b"export default 7;";
    resources
        .register("app:///lazy-bundle/timed.bundle", payload.to_vec(), None)
        .unwrap();
    resources
        .register(
            "app:///lazy-bundle/timed-initiator.bundle",
            payload.to_vec(),
            None,
        )
        .unwrap();

    let (started, pending) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let gate = Mutex::new(gate);
    resources.shared.set_fetch_hook(Arc::new(move |_| {
        started.send(()).unwrap();
        gate.lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
    }));

    let untimed = load_specifier_fetch(&resources, "/lazy-bundle/timed.bundle", false);
    pending.recv_timeout(Duration::from_secs(10)).unwrap();
    let timed_joiner = load_specifier_fetch(&resources, "/lazy-bundle/timed.bundle", true);

    release.send(()).unwrap();

    assert!(matches!(
        untimed.finish().await,
        Ok(LoadedSource::Fetched(outcome)) if outcome == FetchOutcome::default()
    ));
    let Ok(LoadedSource::Fetched(joiner_outcome)) = timed_joiner.finish().await else {
        panic!("timed waiter succeeds");
    };
    assert_eq!(joiner_outcome.size_bytes, Some(payload.len() as u64));
    assert!(joiner_outcome.received.is_none());
    assert!(joiner_outcome.installed.is_none());

    let late_timed = load_specifier_fetch(&resources, "/lazy-bundle/timed.bundle", true);
    let Ok(LoadedSource::Fetched(late_outcome)) = late_timed.finish().await else {
        panic!("late timed waiter hits FetchIndex");
    };
    assert_eq!(late_outcome, joiner_outcome);

    let timed_initiator =
        load_specifier_fetch(&resources, "/lazy-bundle/timed-initiator.bundle", true);
    pending.recv_timeout(Duration::from_secs(10)).unwrap();
    let second_timed_joiner =
        load_specifier_fetch(&resources, "/lazy-bundle/timed-initiator.bundle", true);
    release.send(()).unwrap();

    let Ok(LoadedSource::Fetched(initiator_outcome)) = timed_initiator.finish().await else {
        panic!("timed initiator succeeds");
    };
    assert_eq!(initiator_outcome.size_bytes, Some(payload.len() as u64));
    assert!(initiator_outcome.received.is_some());
    assert!(initiator_outcome.installed.is_some());

    let Ok(LoadedSource::Fetched(second_joiner_outcome)) = second_timed_joiner.finish().await
    else {
        panic!("second timed joiner succeeds");
    };
    assert_eq!(second_joiner_outcome.size_bytes, Some(payload.len() as u64));
    assert!(second_joiner_outcome.received.is_none());
    assert!(second_joiner_outcome.installed.is_none());

    let second_late_timed =
        load_specifier_fetch(&resources, "/lazy-bundle/timed-initiator.bundle", true);
    let Ok(LoadedSource::Fetched(second_late_outcome)) = second_late_timed.finish().await else {
        panic!("late timed caller hits FetchIndex");
    };
    assert_eq!(second_late_outcome, second_joiner_outcome);
}

#[tokio::test]
async fn failed_coalesced_fetch_notifies_all_waiters_and_clears_in_flight_entry_for_retry() {
    let installer = Arc::new(ScriptInstaller {
        installed: Mutex::new(Vec::new()),
    });
    let resources = installing(Arc::clone(&installer));
    resources
        .register(
            "app:///page/retry.bundle",
            b"not a container".to_vec(),
            None,
        )
        .unwrap();
    let (reports, _inbox) = bobcat_core::ImageInbox::new();
    let probe = bobcat_core::resource::ResourceFetcher::fetch_probe(&resources.for_view(reports))
        .expect("the reference fetcher always offers a probe");

    let reads = Arc::new(AtomicUsize::new(0));
    let (started, pending) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let gate = Mutex::new(gate);
    resources.shared.set_fetch_hook(Arc::new({
        let reads = Arc::clone(&reads);
        move |_| {
            reads.fetch_add(1, Ordering::SeqCst);
            let _ = started.send(());
            let _ = gate.lock().unwrap().recv_timeout(Duration::from_secs(10));
        }
    }));

    let first = load_specifier_fetch(&resources, "/page/retry.bundle", false);
    pending.recv_timeout(Duration::from_secs(10)).unwrap();
    let second = load_specifier_fetch(&resources, "/page/retry.bundle", true);
    release.send(()).unwrap();

    assert!(first.finish().await.is_err());
    assert!(second.finish().await.is_err());
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    assert!(!probe("app:///page/retry.bundle"));
    assert!(resources.shared.in_flight_fetches.is_empty());

    resources
        .register(
            "app:///page/retry.bundle",
            b"export default 99;".to_vec(),
            None,
        )
        .unwrap();
    release.send(()).unwrap();
    let third = load_specifier_fetch(&resources, "/page/retry.bundle", false);
    assert!(matches!(third.finish().await, Ok(LoadedSource::Fetched(_))));
    assert_eq!(reads.load(Ordering::SeqCst), 2);
    assert!(probe("app:///page/retry.bundle"));
}

fn drain_view_events(
    view: &mut bobcat_core::LynxView<crate::ViewResources>,
    logged: &mut Vec<String>,
) {
    for event in view.pump() {
        match event {
            bobcat_core::EngineEvent::ConsoleMessage { message, .. } => logged.push(message),
            bobcat_core::EngineEvent::StartupFailed(error) => panic!("startup failed: {error}"),
            bobcat_core::EngineEvent::ScriptRunError(error)
            | bobcat_core::EngineEvent::ListenerFailed(error)
            | bobcat_core::EngineEvent::TimerFailed(error)
            | bobcat_core::EngineEvent::Panicked(error)
            | bobcat_core::EngineEvent::WorkerThrew { error, .. }
            | bobcat_core::EngineEvent::WorkerEnded { error, .. } => {
                panic!(
                    "unexpected runtime error: {} (logged={logged:?})",
                    error.message
                );
            }
            _ => {}
        }
    }
}

async fn pump_until(
    view: &mut bobcat_core::LynxView<crate::ViewResources>,
    logged: &mut Vec<String>,
    what: &str,
    mut ready: impl FnMut(&[String]) -> bool,
) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            drain_view_events(view, logged);
            if ready(logged) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect(what);
}

fn cancel_view(
    group: &bobcat_core::LynxGroup,
    resources: &Resources,
) -> bobcat_core::LynxView<crate::ViewResources> {
    let sources = bobcat_core::ViewSources::new(
        "app:///page/",
        "app:///page/main.js",
        bobcat_core::ScreenMetrics::for_viewport(32.0, 24.0, 1.0),
        bobcat_core::DeviceSize::new(32.0, 24.0),
        "en-US",
    );
    group
        .create_lynx_view(32.0, 24.0, 1.0, resources.builder(), Vec::new(), sources)
        .expect("view starts")
}

fn register_cancel_test_assets(resources: &Resources) {
    resources
        .register(
            "app:///page/cancel.bundle",
            b"export default 1;".to_vec(),
            None,
        )
        .unwrap();
    resources
        .register(
            "app:///page/main.js",
            [
                bobcat_core::MTS_CHUNK_PREAMBLE,
                r"
                await new Promise(function (resolve) {
                    lynx.fetchBundle('/page/cancel.bundle', {}).then(function (info) {
                        if (info.code !== 0) {
                            throw new Error('fetch failed: ' + info.error_msg);
                        }
                        console.log('cancel-fetch-ok:' + info.code);
                        resolve();
                    });
                });
                ",
            ]
            .concat(),
            Some("text/javascript"),
        )
        .unwrap();
}

#[tokio::test]
async fn cancelling_all_fetch_waiters_aborts_before_install_and_clears_entry() {
    let _flushes = FLUSHES.lock().await;
    let installer = Arc::new(ScriptInstaller {
        installed: Mutex::new(Vec::new()),
    });
    let resources = installing(Arc::clone(&installer));
    register_cancel_test_assets(&resources);
    let (reports, _inbox) = bobcat_core::ImageInbox::new();
    let probe = bobcat_core::resource::ResourceFetcher::fetch_probe(&resources.for_view(reports))
        .expect("the reference fetcher always offers a probe");
    let cancel_url = Url::parse("app:///page/cancel.bundle").unwrap();

    let reads = Arc::new(AtomicUsize::new(0));
    let (started, pending) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let gate = Mutex::new(gate);
    resources.shared.set_fetch_hook(Arc::new({
        let cancel_url = cancel_url.clone();
        let reads = Arc::clone(&reads);
        move |url| {
            if *url == cancel_url {
                reads.fetch_add(1, Ordering::SeqCst);
                let _ = started.send(());
                let _ = gate.lock().unwrap().recv_timeout(Duration::from_secs(10));
            }
        }
    }));

    let group = bobcat_core::LynxGroup::new(
        Arc::new(bobcat_core::NoWakeup),
        bobcat_core::StyleThreads::Sequential,
    )
    .await
    .expect("group starts");

    let mut view = cancel_view(&group, &resources);
    let mut logged = Vec::new();
    pump_until(
        &mut view,
        &mut logged,
        "phase 1 view starts cancel.bundle fetch",
        |_| pending.try_recv().is_ok(),
    )
    .await;
    drop(view);
    release.send(()).unwrap();

    tokio::time::timeout(Duration::from_secs(10), async {
        while !resources.shared.in_flight_fetches.is_empty() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("in-flight fetch cleans up after view cancellation");
    assert!(installer.installed.lock().unwrap().is_empty());
    assert!(!probe("app:///page/cancel.bundle"));
    assert_eq!(reads.load(Ordering::SeqCst), 1);

    let mut view_a = cancel_view(&group, &resources);
    let mut logged_a = Vec::new();
    pump_until(
        &mut view_a,
        &mut logged_a,
        "view_a starts cancel.bundle fetch",
        |_| pending.try_recv().is_ok(),
    )
    .await;

    let mut view_b = cancel_view(&group, &resources);
    let mut logged_b = Vec::new();
    pump_until(
        &mut view_b,
        &mut logged_b,
        "view_b joins in-flight cancel.bundle fetch",
        |_| resources.shared.in_flight_fetches.waiter_count(&cancel_url) == 2,
    )
    .await;

    drop(view_a);
    release.send(()).unwrap();

    pump_until(
        &mut view_b,
        &mut logged_b,
        "surviving view_b completes coalesced fetch",
        |logged| logged.iter().any(|line| line == "cancel-fetch-ok:0"),
    )
    .await;
    assert!(resources.shared.in_flight_fetches.is_empty());
    assert_eq!(installer.installed.lock().unwrap().len(), 1);
    assert!(probe("app:///page/cancel.bundle"));
    assert_eq!(reads.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn new_scope_isolates_in_flight_fetches() {
    let installer = Arc::new(ScriptInstaller {
        installed: Mutex::new(Vec::new()),
    });
    let resources = installing(Arc::clone(&installer));
    resources
        .register(
            "app:///page/shared.bundle",
            b"export default 1;".to_vec(),
            None,
        )
        .unwrap();

    let (started, pending) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let gate = Mutex::new(gate);
    resources.shared.set_fetch_hook(Arc::new(move |_| {
        let _ = started.send(());
        let _ = gate.lock().unwrap().recv_timeout(Duration::from_secs(10));
    }));

    let old = load_specifier_fetch(&resources, "/page/shared.bundle", false);
    pending.recv_timeout(Duration::from_secs(10)).unwrap();

    let replacement = resources.new_scope();
    replacement
        .register(
            "app:///page/shared.bundle",
            b"export default 2;".to_vec(),
            None,
        )
        .unwrap();
    let new_scope = load_specifier_fetch(&replacement, "app:///page/shared.bundle", false);
    assert!(matches!(
        new_scope.finish().await,
        Ok(LoadedSource::Fetched(_))
    ));
    let Ok(LoadedSource::Module { source, .. }) = result(load(
        &replacement,
        "app:///page/shared.bundle/x.js",
        SourceKind::Script,
    ))
    .await
    else {
        panic!("replacement scope installs its own bundle");
    };
    assert_eq!(&*source, "export default 2;");

    release.send(()).unwrap();
    assert!(matches!(old.finish().await, Ok(LoadedSource::Fetched(_))));
    assert_eq!(installer.installed.lock().unwrap().len(), 2);
}
