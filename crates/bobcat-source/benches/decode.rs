//! Decode benchmarks over the compiled fixture sources, tracked by
//! `CodSpeed` (walltime mode on the macOS CI runner).
//!
//! The page cases time the decode a deferred web page runs later — including
//! `page_source_shared_scoped_css`, a multi-fragment bundle whose 48-rule
//! shared component stylesheet is imported by 16 scoped fragments — and the
//! defer cases the section scan a page load runs up front. `selectors_to_css`
//! is measured because the native `.lynx.bundle` path serializes a
//! pseudo-class's nested selector list with it; its owned template is built
//! outside the timed region, since no product path builds one.
//!
//! One reported value is a batch of calls, and the page and defer cases keep
//! every result of the batch until the timed call returns, so a peak-memory
//! value is that of the whole batch, not of one call.
//!
//! The registered-script cases time what a container's script section costs
//! once it is a view's entry: the section is registered from the decoded
//! container through `ContainerSources::register_with`, and each call creates
//! a view over `bobcat-resources`' `ViewResources`, whose startup request for
//! the entry is a `SourceRequest::Module` that `sources.rs` serves from the
//! registry, and waits for the entry's first statement to log. The script is
//! one statement followed by a comment that makes up the size, so the compile
//! (a code-cache hit after the first call) is a scan rather than a parse. No
//! painter is attached: boot parks at its first flush, after the entry ran, and
//! the view is dropped outside the timed region. The cases live here because
//! `bobcat-resources` has no bench target, and this binary already depends on
//! it and on the decoder that builds the container.

use std::sync::{Arc, mpsc};
use std::time::Duration;

use bobcat_source::web::SectionLabel;
use bobcat_source::web::style_info::{
    CssProperty, DeclarationBlock, ParsedDeclaration, Rule, RuleKind, RulePrelude, Selector,
    SimpleSelector, SimpleSelectorKind, StyleInfo, StyleSheet, ValueToken, token_types,
};
use divan::black_box;
use divan::counter::ItemsCount;

fn main() {
    divan::main();
}

#[path = "../../../packages/reactlynx-test-fixtures/fixtures.rs"]
mod fixtures;

const BATCH_SIZE: usize = 256;

fn bench_page_source(bencher: divan::Bencher<'_, '_>, bytes: &[u8]) {
    let url = url::Url::parse("https://example.com/card/main.web.bundle").unwrap();
    bencher
        .counter(ItemsCount::new(BATCH_SIZE))
        .with_inputs(|| Vec::with_capacity(BATCH_SIZE))
        .bench_local_values(|mut pages| {
            for _ in 0..BATCH_SIZE {
                pages.push(bobcat_source::PageSource::from_bytes(&url, black_box(bytes)).unwrap());
            }
            pages
        });
}

fn shared_scoped_bundle() -> Vec<u8> {
    use SimpleSelectorKind::{Attribute, Class, Combinator, PseudoClass, Type};
    let make_rule = |components: Vec<(SimpleSelectorKind, String)>| Rule {
        kind: RuleKind::Style,
        prelude: RulePrelude {
            selectors: vec![Selector {
                components: components
                    .into_iter()
                    .map(|(kind, value)| SimpleSelector { kind, value })
                    .collect(),
            }],
        },
        declaration_block: DeclarationBlock {
            declarations: vec![ParsedDeclaration {
                property: CssProperty::from_name("color"),
                value_tokens: vec![ValueToken {
                    token_type: token_types::IDENT_TOKEN,
                    value: "red".to_owned(),
                }],
                is_important: false,
            }],
        },
        children: Vec::new(),
    };
    let mut shared_rules = Vec::with_capacity(48);
    for i in 0..12 {
        shared_rules.push(make_rule(vec![(Class, format!("c{i}"))]));
        shared_rules.push(make_rule(vec![
            (Class, "card".to_owned()),
            (Combinator, " ".to_owned()),
            (Class, format!("c{i}")),
        ]));
        shared_rules.push(make_rule(vec![
            (Class, "row".to_owned()),
            (Combinator, ">".to_owned()),
            (Type, "view".to_owned()),
            (Class, format!("c{i}")),
        ]));
        shared_rules.push(make_rule(vec![
            (Attribute, "[data-active]".to_owned()),
            (Class, format!("c{i}")),
            (PseudoClass, "hover".to_owned()),
        ]));
    }
    let mut sheets = std::collections::HashMap::with_capacity(18);
    sheets.insert(
        0,
        StyleSheet {
            imports: Vec::new(),
            rules: Vec::new(),
        },
    );
    sheets.insert(
        100,
        StyleSheet {
            imports: Vec::new(),
            rules: shared_rules,
        },
    );
    for css_id in 1..=16 {
        sheets.insert(
            css_id,
            StyleSheet {
                imports: vec![0, 100],
                rules: Vec::new(),
            },
        );
    }
    let style_info = StyleInfo {
        css_id_to_style_sheet: sheets,
        style_text_size_hint: 0,
    };
    let mut lepus = Vec::new();
    lepus.extend_from_slice(&1u32.to_le_bytes());
    for field in ["root", "globalThis.renderPage=()=>{};"] {
        lepus.extend_from_slice(&u32::try_from(field.len()).unwrap().to_le_bytes());
        lepus.extend_from_slice(field.as_bytes());
    }
    let push_section = |bytes: &mut Vec<u8>, label: SectionLabel, content: &[u8]| {
        bytes.extend_from_slice(&(label as u32).to_le_bytes());
        bytes.extend_from_slice(&u32::try_from(content.len()).unwrap().to_le_bytes());
        bytes.extend_from_slice(content);
    };
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&bobcat_source::web::MAGIC_0.to_le_bytes());
    bytes.extend_from_slice(&bobcat_source::web::MAGIC_1.to_le_bytes());
    bytes.extend_from_slice(&1u32.to_le_bytes());
    push_section(&mut bytes, SectionLabel::LepusCode, &lepus);
    push_section(
        &mut bytes,
        SectionLabel::StyleInfo,
        &rkyv::to_bytes::<_, 4096>(&style_info).unwrap(),
    );
    bytes
}

#[divan::bench]
fn page_source_shared_scoped_css(bencher: divan::Bencher<'_, '_>) {
    let bytes = shared_scoped_bundle();
    bench_page_source(bencher, &bytes);
}

#[divan::bench]
fn page_source_small_card(bencher: divan::Bencher<'_, '_>) {
    bench_page_source(bencher, fixtures::fixture("basic-class-selector").page);
}

#[divan::bench]
fn page_source_large_style_info(bencher: divan::Bencher<'_, '_>) {
    bench_page_source(
        bencher,
        fixtures::fixture("basic-performance-large-css").page,
    );
}

#[divan::bench]
fn page_source_large_script(bencher: divan::Bencher<'_, '_>) {
    bench_page_source(bencher, fixtures::fixture("react-svg").page);
}

fn bench_defer(bencher: divan::Bencher<'_, '_>, bytes: &'static [u8]) {
    let url = url::Url::parse("https://example.com/card/main.web.bundle").unwrap();
    bencher
        .counter(ItemsCount::new(BATCH_SIZE))
        .with_inputs(|| Vec::with_capacity(BATCH_SIZE))
        .bench_local_values(|mut pages| {
            for _ in 0..BATCH_SIZE {
                pages.push(bobcat_source::PageSource::defer(&url, black_box(bytes)).unwrap());
            }
            pages
        });
}

#[divan::bench]
fn defer_small_card(bencher: divan::Bencher<'_, '_>) {
    bench_defer(bencher, fixtures::fixture("basic-class-selector").page);
}

#[divan::bench]
fn defer_large_style_info(bencher: divan::Bencher<'_, '_>) {
    bench_defer(
        bencher,
        fixtures::fixture("basic-performance-large-css").page,
    );
}

#[divan::bench]
fn selectors_to_css(bencher: divan::Bencher<'_, '_>) {
    let template =
        bobcat_source::web::decode(fixtures::fixture("basic-performance-large-css").page).unwrap();
    let style_info = template.style_info.unwrap();
    bencher.counter(ItemsCount::new(BATCH_SIZE)).bench(|| {
        let mut total = 0usize;
        for _ in 0..BATCH_SIZE {
            for sheet in black_box(&style_info).css_id_to_style_sheet.values() {
                for rule in &sheet.rules {
                    for selector in &rule.prelude.selectors {
                        total += selector.to_css_string().len();
                    }
                }
            }
        }
        total
    });
}

const SCRIPT_CONTAINER: &str = "app:///bench/script.web.bundle";
const SCRIPT_LOADED: &str = "bench:entry-loaded";

struct Wake(mpsc::Sender<()>);

impl bobcat_core::EventRequester for Wake {
    fn request_event(&self) {
        let _ = self.0.send(());
    }
}

fn script_container(script_bytes: usize) -> Vec<u8> {
    let mut content = format!("console.log({SCRIPT_LOADED:?}) /*");
    content.extend(std::iter::repeat_n(
        'a',
        script_bytes.saturating_sub(content.len() + 2),
    ));
    content.push_str("*/");
    let sections = serde_json::json!({
        "main-thread": { "type": "js", "content": content },
    })
    .to_string();
    let payload: Vec<u8> = sections.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut bytes = Vec::with_capacity(payload.len() + 20);
    for word in [bobcat_source::web::MAGIC_0, bobcat_source::web::MAGIC_1, 1] {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    bytes.extend_from_slice(
        &(bobcat_source::web::SectionLabel::CustomSections as u32).to_le_bytes(),
    );
    bytes.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_le_bytes());
    bytes.extend_from_slice(&payload);
    bytes
}

fn bench_registered_script_entry(bencher: divan::Bencher<'_, '_>, script_bytes: usize) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (wake, woken) = mpsc::channel();
    let group = runtime
        .block_on(bobcat_core::LynxGroup::new(
            Arc::new(Wake(wake)),
            bobcat_core::StyleThreads::Sequential,
        ))
        .unwrap();
    let resources = bobcat_resources::Resources::new(
        bobcat_resources::ResourcesConfig {
            base_url: Some(url::Url::parse("app:///bench/").unwrap()),
            log_to_stderr: false,
            ..bobcat_resources::ResourcesConfig::default()
        },
        || {},
    );
    let container = url::Url::parse(SCRIPT_CONTAINER).unwrap();
    bobcat_source::ContainerSources::from_bytes(&container, &script_container(script_bytes))
        .unwrap()
        .register_with(&resources);
    let entry = format!("{SCRIPT_CONTAINER}/main-thread.js");
    let screen = bobcat_core::ScreenMetrics::for_viewport(32.0, 24.0, 1.0);
    let device = bobcat_core::DeviceSize::new(32.0, 24.0);
    bencher.bench_local(|| {
        let mut view = group
            .create_lynx_view(
                32.0,
                24.0,
                1.0,
                resources.builder(),
                Vec::new(),
                bobcat_core::ViewSources::new("app:///bench/", &entry, screen, device, "en-US"),
            )
            .unwrap();
        loop {
            let loaded = view.pump().into_iter().any(|event| match event {
                bobcat_core::EngineEvent::ConsoleMessage { message, .. } => {
                    message == SCRIPT_LOADED
                }
                bobcat_core::EngineEvent::StartupFailed(error) => panic!("{error}"),
                bobcat_core::EngineEvent::ScriptRunError(error)
                | bobcat_core::EngineEvent::Panicked(error) => panic!("{}", error.message),
                _ => false,
            });
            if loaded {
                break view;
            }
            woken
                .recv_timeout(Duration::from_secs(30))
                .expect("the entry logs before the deadline");
        }
    });
    drop(group);
}

#[divan::bench]
fn registered_script_entry_256_kib(bencher: divan::Bencher<'_, '_>) {
    bench_registered_script_entry(bencher, 256 * 1024);
}

#[divan::bench]
fn registered_script_entry_2_mib(bencher: divan::Bencher<'_, '_>) {
    bench_registered_script_entry(bencher, 2 * 1024 * 1024);
}
