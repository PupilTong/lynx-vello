//! `.lynx.bundle`s whose scripts the encoder wrote as bytecode, through the
//! `ScriptDecoder` hook with stand-in decoders: which section is offered at
//! which URL with which module shape, refusals, conflicts, and the
//! hand-written cards booted with `Source` and `Module` answers against
//! their source twins.
#![cfg(not(target_arch = "wasm32"))]

#[path = "../../../packages/reactlynx-test-fixtures/bytecode.rs"]
mod bytecode;

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io::{Cursor, Write as _};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bobcat_core::{
    BTS_CHUNK_IMPORTS, BTS_CHUNK_UNDEFINED, EngineEvent, LynxGroup, MTS_CHUNK_IMPORTS,
    ModuleBytecode, NoWakeup, StyleThreads, ViewSources,
};
use bobcat_resources::{Resources, ResourcesConfig};
use bobcat_source::native::ConvertError;
use bobcat_source::{
    BundleDecoder, Completion, ContainerSources, DecodedScript, EncodedScript, PageSource,
    ScriptDecoder, SectionKind, SourceError, ZipSource,
};
use bytecode::Card;
use url::Url;

const SCREEN: bobcat_core::ScreenMetrics =
    bobcat_core::ScreenMetrics::for_viewport(200.0, 200.0, 1.0);
const DEVICE: bobcat_core::DeviceSize = bobcat_core::DeviceSize::new(200.0, 200.0);

fn source_of(card: &Card, name: &str) -> Result<&'static str, String> {
    card.sources
        .iter()
        .find(|(section, _)| *section == name)
        .map(|(_, source)| *source)
        .ok_or_else(|| format!("no source for section {name}"))
}

#[derive(Debug)]
struct SourceTable(&'static Card);

impl ScriptDecoder for SourceTable {
    fn decode(&self, script: &EncodedScript<'_>) -> Result<DecodedScript, String> {
        source_of(self.0, script.name).map(|source| DecodedScript::Source(source.to_owned()))
    }
}

fn module_text(script: &EncodedScript<'_>, body: &str) -> Result<String, String> {
    let mut text = String::new();
    for (specifier, names) in script.module.imports {
        let _ = write!(
            text,
            "import {{ {} }} from {specifier:?}; ",
            names.join(", ")
        );
    }
    if !script.module.undefined_names.is_empty() {
        let names: Vec<String> = script
            .module
            .undefined_names
            .iter()
            .map(|name| format!("{name} = undefined"))
            .collect();
        let _ = write!(text, "const {}; ", names.join(", "));
    }
    match script.module.completion {
        Completion::Discard => text.push_str(body),
        Completion::DefaultExport => {
            let expression = body.trim_end();
            let expression = expression.strip_suffix(';').unwrap_or(expression);
            let _ = write!(text, "export default (\n{expression}\n);");
        }
        Completion::ExportScript => {
            let _ = write!(text, "export default function () {{\n{body}\n}}");
        }
        completion => return Err(format!("no module text for {completion:?}")),
    }
    Ok(text)
}

fn compile(name: &str, text: &str) -> Result<ModuleBytecode, String> {
    let runtime = quickjs_rust_bridge::Runtime::new().map_err(|error| error.to_string())?;
    let context = runtime
        .create_context()
        .map_err(|error| error.to_string())?;
    ModuleBytecode::compile(&context, name, text).map_err(|error| error.to_string())
}

#[derive(Debug)]
struct ModuleTable {
    card: &'static Card,
    misnamed: bool,
}

impl ScriptDecoder for ModuleTable {
    fn decode(&self, script: &EncodedScript<'_>) -> Result<DecodedScript, String> {
        let text = module_text(script, source_of(self.card, script.name)?)?;
        let name = if self.misnamed {
            "app:///misnamed.js"
        } else {
            script.module.name
        };
        compile(name, &text).map(DecodedScript::Module)
    }
}

#[derive(Debug)]
struct Refusing;

impl ScriptDecoder for Refusing {
    fn decode(&self, _script: &EncodedScript<'_>) -> Result<DecodedScript, String> {
        Err("this format has no decoder here".to_owned())
    }
}

#[derive(Debug)]
struct Long;
impl ScriptDecoder for Long {
    fn decode(&self, _script: &EncodedScript<'_>) -> Result<DecodedScript, String> {
        Err("x".repeat(10_000))
    }
}

#[derive(Debug)]
struct Mixed(&'static Card);
impl ScriptDecoder for Mixed {
    fn decode(&self, script: &EncodedScript<'_>) -> Result<DecodedScript, String> {
        if script.section == SectionKind::RootLepus {
            SourceTable(self.0).decode(script)
        } else {
            ModuleTable {
                card: self.0,
                misnamed: false,
            }
            .decode(script)
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct Offer {
    kind: SectionKind,
    name: String,
    module_name: String,
    shape: &'static str,
    completion: Completion,
    bytes: usize,
}

#[derive(Debug)]
struct Recording<D> {
    inner: D,
    offers: Mutex<Vec<Offer>>,
}

impl<D: ScriptDecoder> Recording<D> {
    const fn new(inner: D) -> Self {
        Self {
            inner,
            offers: Mutex::new(Vec::new()),
        }
    }

    fn take(&self) -> Vec<Offer> {
        std::mem::take(&mut self.offers.lock().unwrap())
    }
}

impl<D: ScriptDecoder> ScriptDecoder for Recording<D> {
    fn decode(&self, script: &EncodedScript<'_>) -> Result<DecodedScript, String> {
        let shape = match (script.module.imports, script.module.undefined_names) {
            (imports, []) if imports == MTS_CHUNK_IMPORTS => "mts",
            (imports, undefined)
                if imports == BTS_CHUNK_IMPORTS && undefined == BTS_CHUNK_UNDEFINED =>
            {
                "bts"
            }
            _ => "other",
        };
        self.offers.lock().unwrap().push(Offer {
            kind: script.section,
            name: script.name.to_owned(),
            module_name: script.module.name.to_owned(),
            shape,
            completion: script.module.completion,
            bytes: script.bytes.len(),
        });
        self.inner.decode(script)
    }
}

fn offer(
    kind: SectionKind,
    name: &str,
    at: &str,
    shape: &'static str,
    completion: Completion,
) -> Offer {
    Offer {
        kind,
        name: name.to_owned(),
        module_name: at.to_owned(),
        shape,
        completion,
        bytes: 0,
    }
}

fn page_url(card: &Card) -> Url {
    Url::parse(&format!(
        "https://cdn.test/cards/{}.lynx.bundle?v=1",
        card.name
    ))
    .unwrap()
}

fn under(card: &str, tail: &str) -> String {
    format!("https://cdn.test/cards/{card}.lynx.bundle/{tail}?v=1")
}

fn page_offers(card: &str, js_bytecode: bool) -> Vec<Offer> {
    use Completion::{DefaultExport, Discard, ExportScript};
    use SectionKind::{CustomSection, JsBytecode, LepusChunk, RootLepus};
    let at = |tail: &str| under(card, tail);
    let mut offers = vec![offer(RootLepus, "root", &at("root.js"), "mts", Discard)];
    match card {
        "chunk-twice" => offers.push(offer(
            LepusChunk,
            "counter",
            &at("counter.js"),
            "mts",
            ExportScript,
        )),
        "custom-section-bytecode" => offers.push(offer(
            CustomSection,
            "answer__main-thread",
            &at("answer__main-thread.js"),
            "mts",
            DefaultExport,
        )),
        "background-bytecode-min" if js_bytecode => offers.push(offer(
            JsBytecode,
            "/app-service.js",
            &at("app-service.js"),
            "bts",
            DefaultExport,
        )),
        _ => {}
    }
    offers
}

fn recorded<D: ScriptDecoder>(decoder: &Recording<D>) -> Vec<Offer> {
    let offers = decoder.take();
    assert!(offers.iter().all(|offer| offer.bytes > 0), "{offers:?}");
    offers
        .into_iter()
        .map(|offer| Offer { bytes: 0, ..offer })
        .collect()
}

#[test]
fn every_section_is_offered_once_per_url_with_the_shape_its_role_needs() {
    for card in bytecode::CARDS {
        for (js_bytecode, bytes) in [(false, card.page), (true, card.js_bytecode_page)] {
            let name = card.name;
            let decoder = Arc::new(Recording::new(SourceTable(card)));
            let container = BundleDecoder::new()
                .with_scripts(decoder.clone())
                .container_from_bytes(&page_url(card), bytes)
                .unwrap();
            let offers = recorded(&decoder);
            assert_eq!(
                offers,
                page_offers(name, js_bytecode),
                "{name} js_bytecode={js_bytecode}"
            );
            let urls: BTreeSet<&str> = offers
                .iter()
                .map(|offer| offer.module_name.as_str())
                .collect();
            assert_eq!(urls.len(), offers.len(), "{name}: one offer per URL");
            assert!(
                container.module_bytecode().is_empty(),
                "{name}: Source answers are text"
            );
            assert_eq!(
                container.entry().map(Url::as_str),
                Some(under(name, "root.js").as_str())
            );
        }
    }
}

#[test]
fn a_lazy_bundle_offers_its_main_thread_section_and_no_placeholder_root() {
    let card = bytecode::card("lazy-bundle");
    let (path, bytes) = card.chunks[0];
    let lazy = Url::parse(&format!("https://cdn.test/cards/{path}")).unwrap();
    let decoder = Arc::new(Recording::new(SourceTable(card)));
    let container = BundleDecoder::new()
        .with_scripts(decoder.clone())
        .container_from_bytes(&lazy, bytes)
        .unwrap();
    assert_eq!(
        recorded(&decoder),
        [offer(
            SectionKind::CustomSection,
            "main-thread",
            &format!("{lazy}/main-thread.js"),
            "mts",
            Completion::DefaultExport
        )],
        "the empty ROOT_LEPUS of an external layout is not offered"
    );
    assert!(container.entry().is_none());
}

#[test]
fn an_explicit_entry_is_offered_again_at_root() {
    let card = bytecode::card("chunk-twice");
    let decoder = Arc::new(Recording::new(SourceTable(card)));
    let error = BundleDecoder::new()
        .with_scripts(decoder.clone())
        .container_from_native_bundle(&page_url(card), card.page, "counter")
        .unwrap_err();
    let offers = decoder.take();
    let at_root: Vec<(SectionKind, &str, Completion)> = offers
        .iter()
        .filter(|offer| offer.module_name.ends_with("/root.js?v=1"))
        .map(|offer| (offer.kind, offer.name.as_str(), offer.completion))
        .collect();
    assert_eq!(
        at_root,
        [
            (SectionKind::RootLepus, "root", Completion::Discard),
            (SectionKind::LepusChunk, "counter", Completion::Discard),
        ]
    );
    assert!(
        matches!(&error, SourceError::ConflictingSection { url, .. } if url.ends_with("/root.js")),
        "two texts at root.js: {error}"
    );
}

#[test]
fn without_a_decoder_a_bytecode_bundle_is_refused_as_before() {
    for card in bytecode::CARDS {
        let input = page_url(card);
        for bytes in [card.page, card.js_bytecode_page] {
            for result in [
                PageSource::from_bytes(&input, bytes).map(drop),
                BundleDecoder::new()
                    .page_from_bytes(&input, bytes)
                    .map(drop),
                PageSource::defer(&input, bytes).map(drop),
                ContainerSources::from_bytes(&input, bytes).map(drop),
            ] {
                assert!(
                    matches!(
                        result,
                        Err(SourceError::DecodeNativeBundle {
                            source: ConvertError::CodeCacheBundle { .. },
                            ..
                        })
                    ),
                    "{}: {result:?}",
                    card.name
                );
            }
            let decoded = BundleDecoder::new().with_scripts(Arc::new(SourceTable(card)));
            decoded.page_from_bytes(&input, bytes).unwrap();
            assert!(matches!(
                bobcat_source::native::convert(bytes),
                Err(ConvertError::CodeCacheBundle { .. })
            ));
            assert!(matches!(
                bobcat_source::native::decode(bytes),
                Err(ConvertError::CodeCacheBundle { .. })
            ));
        }
    }
}

#[test]
fn a_decoder_error_refuses_the_container_and_names_the_section() {
    let card = bytecode::card("lazy-bundle");
    let (path, bytes) = card.chunks[0];
    let url = Url::parse(&format!("https://user:secret@cdn.test/{path}?token=1")).unwrap();
    let error = BundleDecoder::new()
        .with_scripts(Arc::new(Refusing))
        .container_from_bytes(&url, bytes)
        .unwrap_err();
    let SourceError::DecodeScript {
        input,
        section,
        kind,
        reason,
    } = &error
    else {
        panic!("not a decoder refusal: {error}");
    };
    assert_eq!(input, &format!("https://cdn.test/{path}"));
    assert_eq!(section, "main-thread");
    assert_eq!(*kind, SectionKind::CustomSection);
    assert_eq!(reason, "this format has no decoder here");
    let message = error.to_string();
    assert!(
        message.contains("`main-thread`")
            && message.contains("JsBytecode custom")
            && message.contains("no decoder here")
            && !message.contains("secret"),
        "{message}"
    );

    let error = BundleDecoder::new()
        .with_scripts(Arc::new(Long))
        .container_from_bytes(&url, bytes)
        .unwrap_err();
    assert!(error.to_string().len() < 1024, "a reason is bounded");
}

#[test]
fn module_answers_are_registered_as_module_bytecode_and_text_beside_them_conflicts() {
    let card = bytecode::card("background-bytecode-min");
    let input = page_url(card);
    let container = BundleDecoder::new()
        .with_scripts(Arc::new(ModuleTable {
            card,
            misnamed: false,
        }))
        .container_from_bytes(&input, card.js_bytecode_page)
        .unwrap();
    let modules: Vec<&str> = container
        .module_bytecode()
        .iter()
        .map(|(url, _)| url.as_str())
        .collect();
    assert_eq!(
        modules,
        [
            "https://cdn.test/cards/background-bytecode-min.lynx.bundle/app-service.js?v=1",
            "https://cdn.test/cards/background-bytecode-min.lynx.bundle/root.js?v=1",
        ]
    );
    for (url, _) in container.scripts() {
        assert!(
            !modules.contains(&url.as_str()),
            "{url} is text and bytecode"
        );
    }
    assert!(
        container
            .scripts()
            .iter()
            .any(|(url, _)| url.fragment() == Some("background-thread")),
        "the BTS boot is written for a JS_BYTECODE `/app-service.js` too"
    );

    let card = bytecode::card("chunk-twice");
    let error = BundleDecoder::new()
        .with_scripts(Arc::new(Mixed(card)))
        .container_from_native_bundle(&page_url(card), card.page, "counter")
        .unwrap_err();
    assert!(
        matches!(&error, SourceError::ConflictingSection { url, .. } if url.ends_with("/root.js")),
        "text and module bytecode at root.js: {error}"
    );
}

#[test]
fn every_decode_entry_point_takes_the_decoder() {
    let card = bytecode::card("chunk-twice");
    let input = page_url(card);
    let decoder = BundleDecoder::new().with_scripts(Arc::new(SourceTable(card)));
    let page = decoder
        .page_from_native_bundle(&input, card.page, "root")
        .unwrap();
    assert_eq!(
        page.view_sources(SCREEN, DEVICE, "en-US").entry,
        "https://cdn.test/cards/chunk-twice.lynx.bundle/root.js?v=1"
    );
    let deferred = decoder.defer(&input, card.page).unwrap();
    assert_eq!(
        deferred.view_sources(SCREEN, DEVICE, "en-US").entry,
        "https://cdn.test/cards/chunk-twice.lynx.bundle/root.js?v=1"
    );

    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    writer
        .start_file(
            "cards/chunk-twice.lynx.bundle",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
    writer.write_all(card.page).unwrap();
    let archive = ZipSource::from_bytes(&writer.finish().unwrap().into_inner()).unwrap();
    let entry = Url::parse("https://cdn.test/cards/chunk-twice.lynx.bundle").unwrap();
    assert!(archive.page(&entry).is_err());
    decoder.archive_page(&archive, &entry).unwrap();
}

fn module_decoder(card: &'static Card) -> BundleDecoder {
    BundleDecoder::new().with_scripts(Arc::new(ModuleTable {
        card,
        misnamed: false,
    }))
}

fn source_decoder(card: &'static Card) -> BundleDecoder {
    BundleDecoder::new().with_scripts(Arc::new(SourceTable(card)))
}

#[tokio::test]
async fn cards_run_from_decoded_sections_as_their_source_twins_do() {
    for card in bytecode::CARDS {
        let input =
            Url::parse(&format!("https://cdn.test/cards/{}.lynx.bundle", card.name)).unwrap();
        let source = &card.source;
        let twin_input =
            Url::parse(&format!("https://cdn.test/cards/{}.web.bundle", card.name)).unwrap();
        let twin = if source.lepus_chunks.is_empty() {
            PageSource::from_native_bundle(&twin_input, source.page, source.entry).unwrap()
        } else {
            let mut renames = vec![(source.entry, "root")];
            renames.extend(source.lepus_chunks.iter().copied());
            PageSource::from_bytes(&twin_input, &web_page_renaming(source.page, &renames)).unwrap()
        };
        let twin_lines = run(
            &format!("{} source twin", card.name),
            &twin_input,
            &twin,
            source.chunks,
            BundleDecoder::new(),
            card.expected,
        )
        .await;
        let twin_lines: BTreeSet<String> = twin_lines.into_iter().collect();

        for (answer, decoder) in [
            ("source", source_decoder(card)),
            ("module", module_decoder(card)),
        ] {
            for (form, bytes) in [("page", card.page), ("js-bytecode", card.js_bytecode_page)] {
                let label = format!("{} {form} {answer}", card.name);
                let page = decoder.page_from_bytes(&input, bytes).unwrap();
                let lines = run(
                    &label,
                    &input,
                    &page,
                    card.chunks,
                    decoder.clone(),
                    card.expected,
                )
                .await;
                let lines: BTreeSet<String> = lines.into_iter().collect();
                assert_eq!(lines, twin_lines, "{label}");
            }
        }
    }
}

#[tokio::test]
async fn a_fetched_bytecode_container_follows_its_installers_decoder() {
    let card = bytecode::card("lazy-bundle");
    let input = Url::parse("https://cdn.test/cards/lazy-bundle.lynx.bundle").unwrap();
    let page = source_decoder(card)
        .page_from_bytes(&input, card.page)
        .unwrap();

    let lines = run(
        "lazy without a decoder",
        &input,
        &page,
        card.chunks,
        BundleDecoder::new(),
        &["lazy-bundle code:-1"],
    )
    .await;
    let reason = error_msg(&lines);
    assert!(
        reason.contains("code-cache") && reason.contains("main-thread"),
        "{reason}"
    );

    let refusing = BundleDecoder::new().with_scripts(Arc::new(Refusing));
    let lines = run(
        "lazy refused",
        &input,
        &page,
        card.chunks,
        refusing,
        &["lazy-bundle code:-1"],
    )
    .await;
    let reason = error_msg(&lines);
    assert!(
        reason.contains("`main-thread`") && reason.contains("no decoder here"),
        "{reason}"
    );

    let misnamed = BundleDecoder::new().with_scripts(Arc::new(ModuleTable {
        card,
        misnamed: true,
    }));
    run(
        "lazy misnamed",
        &input,
        &page,
        card.chunks,
        misnamed,
        &["lazy-bundle load-failed TypeError"],
    )
    .await;
}

fn error_msg(lines: &[String]) -> &str {
    lines
        .iter()
        .find_map(|line| line.strip_prefix("lazy-bundle error_msg "))
        .unwrap_or_else(|| panic!("no error_msg in {lines:?}"))
}

async fn run(
    label: &str,
    input: &Url,
    page: &PageSource,
    chunks: &[(&str, &'static [u8])],
    installer: BundleDecoder,
    expected: &[&str],
) -> Vec<String> {
    let resources = Resources::new(
        ResourcesConfig {
            base_url: Some(input.clone()),
            container_installer: Some(Arc::new(installer)),
            ..ResourcesConfig::default()
        },
        || {},
    );
    page.register_with(&resources);
    for (path, bytes) in chunks {
        resources
            .register(input.join(path).unwrap().as_str(), *bytes, None)
            .unwrap();
    }
    let sources: ViewSources = page.view_sources(SCREEN, DEVICE, "en-US");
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
            let settle = Instant::now() + Duration::from_millis(50);
            while Instant::now() < settle {
                for event in view.pump() {
                    if let EngineEvent::ConsoleMessage { message, .. } = event {
                        lines.push(message);
                    }
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            return lines;
        }
        assert!(Instant::now() < deadline, "{label}: only {lines:?}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn web_page_renaming(native: &[u8], renames: &[(&str, &str)]) -> Vec<u8> {
    fn string(output: &mut Vec<u8>, value: &str) {
        output.extend_from_slice(&u32::try_from(value.len()).unwrap().to_le_bytes());
        output.extend_from_slice(value.as_bytes());
    }
    let mut bytes = bobcat_source::native::convert(native).unwrap();
    let mut scripts = bobcat_source::web::decode(&bytes).unwrap().lepus_code;
    for (from, to) in renames {
        let source = scripts.remove(*from).unwrap();
        scripts.insert((*to).to_owned(), source);
    }
    let mut payload = Vec::new();
    payload.extend_from_slice(&u32::try_from(scripts.len()).unwrap().to_le_bytes());
    for (name, source) in scripts {
        string(&mut payload, &name);
        string(&mut payload, &source);
    }
    let mut offset = 12;
    loop {
        let tag = u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
        let len = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap()) as usize;
        if tag == bobcat_source::web::SectionLabel::LepusCode as u32 {
            bytes[offset + 4..offset + 8]
                .copy_from_slice(&u32::try_from(payload.len()).unwrap().to_le_bytes());
            bytes.splice(offset + 8..offset + 8 + len, payload);
            return bytes;
        }
        offset += 8 + len;
    }
}

#[test]
fn a_damaged_bytecode_bundle_is_an_error_and_never_a_panic() {
    #[derive(Debug)]
    struct Empty;
    impl ScriptDecoder for Empty {
        fn decode(&self, _script: &EncodedScript<'_>) -> Result<DecodedScript, String> {
            Ok(DecodedScript::Source(String::new()))
        }
    }
    let decoder = BundleDecoder::new().with_scripts(Arc::new(Empty));
    let url = Url::parse("https://cdn.test/cards/damaged.lynx.bundle").unwrap();
    for card in bytecode::CARDS {
        for bytes in [card.page, card.js_bytecode_page]
            .into_iter()
            .chain(card.chunks.iter().map(|(_, bytes)| *bytes))
        {
            let step = (bytes.len() / 500).max(1);
            for at in (0..bytes.len()).step_by(step) {
                let _ = decoder.container_from_bytes(&url, &bytes[..at]);
                let mut flipped = bytes.to_vec();
                flipped[at] ^= 0xA5;
                let _ = decoder.container_from_bytes(&url, &flipped);
            }
        }
    }
}
