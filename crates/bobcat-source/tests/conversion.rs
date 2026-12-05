// These tests build the native resource system, which wasm32 has no default
// platform for; the wasm32 run covers `decode_web_bundle` and `zip_source`.
#![cfg(not(target_arch = "wasm32"))]

use bobcat_source::native::{ConvertError, convert};
use bobcat_source::web::css_property::{CssPropertyId, token_types};

const SCREEN: bobcat_core::ScreenMetrics =
    bobcat_core::ScreenMetrics::for_viewport(32.0, 24.0, 1.0);
const DEVICE: bobcat_core::DeviceSize = bobcat_core::DeviceSize::new(32.0, 24.0);

const SECTION_ROUTE: u8 = 10;
const SECTION_CONFIG: u8 = 6;
const SECTION_ROOT_LEPUS: u8 = 11;
const SECTION_JS_BYTECODE: u8 = 14;
const SECTION_CUSTOM: u8 = 16;

const VALUE_NIL: u8 = 0;
const VALUE_STRING: u8 = 3;
const VALUE_TABLE: u8 = 4;
const VALUE_ARRAY: u8 = 5;
const VALUE_INT32: u8 = 9;
const VALUE_UINT32: u8 = 11;
const VALUE_BYTE_ARRAY: u8 = 18;

const EMPTY_ROOT_LEPUS: &[u8] = &[
    1, 0, 13, 0, 6, 0, 158, 1, 0, 1, 0, 1, 0, 0, 2, 1, 160, 1, 0, 0, 0, 194, 40, 94, 1, 12, 0, 0,
    128, 128, 128, 144, 128, 128, 128, 128, 128, 1,
];

fn web_page(native: &[u8], entry: &str) -> Vec<u8> {
    web_page_renaming(native, &[(entry, "root")])
}

fn web_page_renaming(native: &[u8], renames: &[(&str, &str)]) -> Vec<u8> {
    let mut bytes = convert(native).unwrap();
    let mut scripts = bobcat_source::web::decode(&bytes).unwrap().lepus_code;
    for (from, to) in renames {
        let source = scripts.remove(*from).unwrap();
        scripts.insert((*to).to_owned(), source);
    }
    let mut payload = Vec::new();
    u32_value(&mut payload, scripts.len());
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

fn default_page(native: &[u8], web: bool) -> bobcat_source::PageSource {
    let input = url::Url::parse("app:///page.bundle").unwrap();
    if web {
        bobcat_source::PageSource::from_bytes(&input, &web_page(native, "entry__main-thread"))
    } else {
        bobcat_source::PageSource::from_native_bundle(&input, native, "entry__main-thread")
    }
    .unwrap()
}

#[test]
fn native_boolean_flags_keep_their_types_through_web_conversion() {
    for key in ["enableQueryComponentSync", "enableJSDataProcessor"] {
        for (value, expected) in [
            ("true", true),
            ("false", false),
            ("\"true\"", false),
            ("1", false),
            ("null", false),
        ] {
            let mut config = Vec::new();
            string(&mut config, &format!("{{\"{key}\":{value}}}"));
            let native = native_bundle(vec![
                (SECTION_CONFIG, config),
                custom_section(vec![CustomSection::source("entry__main-thread", "void 0")]),
            ]);
            for template in [
                bobcat_source::native::decode(&native).unwrap(),
                bobcat_source::web::decode(&convert(&native).unwrap()).unwrap(),
            ] {
                assert_eq!(template.config_flag(key), expected, "{key}={value}");
            }
        }
    }
}

#[test]
fn named_source_contents_survive_conversion_without_inventing_a_root() {
    let native = native_bundle(vec![custom_section(vec![
        CustomSection::source("background", "({init(){return 42}})"),
        CustomSection::source("main-thread", "value => value + 1"),
        CustomSection::source("__proto__", "'中文'"),
    ])]);
    for template in [
        bobcat_source::native::decode(&native).unwrap(),
        bobcat_source::web::decode(&convert(&native).unwrap()).unwrap(),
    ] {
        let sections = template.custom_sections.unwrap();
        assert_eq!(sections["background"]["content"], "({init(){return 42}})");
        assert_eq!(sections["main-thread"]["content"], "value => value + 1");
        assert_eq!(sections["__proto__"]["content"], "'中文'");
        assert!(!template.lepus_code.contains_key("root"));
    }
}

#[test]
fn converts_source_scripts_and_css_to_a_decodable_web_bundle() {
    let native = native_bundle(vec![
        empty_root_lepus(),
        custom_section(vec![
            CustomSection::source("library", "globalThis.background = true;"),
            CustomSection::source("library__main-thread", "globalThis.mainThread = true;"),
            CustomSection::css("library:CSS", &css_fragment()),
        ]),
    ]);

    let web = convert(&native).expect("source native bundle should convert");
    let decoded = bobcat_source::web::decode(&web).expect("output should be a web bundle");

    assert_eq!(decoded.version, 1);
    assert_eq!(decoded.config_str("cardType"), Some("react"));
    assert_eq!(decoded.config_str("isLazy"), Some("true"));
    assert_eq!(decoded.config_str("targetSdkVersion"), Some("3.5"));
    assert!(decoded.config_flag("enableCSSSelector"));
    assert_eq!(
        decoded
            .lepus_code
            .get("library__main-thread")
            .map(String::as_str),
        Some("globalThis.mainThread = true;")
    );
    assert_eq!(
        decoded.manifest.get("/library").map(String::as_str),
        Some("globalThis.background = true;")
    );
    let sections = decoded.custom_sections.as_ref().unwrap();
    assert_eq!(
        sections["library"]["content"],
        "globalThis.background = true;"
    );
    assert_eq!(
        sections["library__main-thread"]["content"],
        "globalThis.mainThread = true;"
    );
    assert!(sections.get("library:CSS").is_none(), "{sections}");
    assert_eq!(
        decoded
            .custom_sections_style_info
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["library:CSS"]
    );
    let named = &decoded.custom_sections_style_info["library:CSS"];
    assert_eq!(
        named
            .css_id_to_style_sheet
            .keys()
            .copied()
            .collect::<Vec<_>>(),
        [0],
        "a section is one sheet, under css id 0"
    );
    let named_rules = &named.css_id_to_style_sheet[&0].rules;
    assert_eq!(named_rules.len(), 1);
    assert_eq!(named_rules[0].prelude.selectors[0].to_css_string(), ".box");

    let style_info = decoded.style_info.expect("StyleInfo section");
    let sheet = style_info
        .css_id_to_style_sheet
        .get(&7)
        .expect("native CSS id should be preserved");
    assert_eq!(sheet.rules.len(), 1);
    let rule = &sheet.rules[0];
    assert_eq!(rule.prelude.selectors[0].to_css_string(), ".box");
    assert_eq!(rule.declaration_block.declarations.len(), 3);

    let width = &rule.declaration_block.declarations[0];
    assert_eq!(width.property.id, CssPropertyId::Width);
    assert_eq!(width.value_text(), "calc(100rpx - 2px)");
    assert!(width.value_tokens.iter().any(|token| {
        token.token_type == token_types::DIMENSION_TOKEN && token.value == "100rpx"
    }));

    let background = &rule.declaration_block.declarations[1];
    assert_eq!(background.property.id, CssPropertyId::BackgroundColor);
    assert_eq!(background.value_text(), "var(--accent, blue)");

    let variable = &rule.declaration_block.declarations[2];
    assert_eq!(variable.property.id, CssPropertyId::Unknown);
    assert_eq!(variable.property.name(), "--accent");
    assert_eq!(variable.value_text(), "#123456");
}

fn web_labels(bytes: &[u8]) -> Vec<u32> {
    let mut labels = Vec::new();
    let mut offset = 12;
    while offset < bytes.len() {
        labels.push(u32::from_le_bytes(
            bytes[offset..offset + 4].try_into().unwrap(),
        ));
        let len = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap()) as usize;
        offset += 8 + len;
    }
    labels
}

#[test]
fn the_custom_sections_style_info_section_is_written_only_for_css_sections() {
    use bobcat_source::web::SectionLabel;
    let scripts = || CustomSection::source("library", "globalThis.background = true;");
    let without = convert(&native_bundle(vec![custom_section(vec![scripts()])])).unwrap();
    assert!(
        !web_labels(&without).contains(&(SectionLabel::CustomSectionsStyleInfo as u32)),
        "{:?}",
        web_labels(&without)
    );
    let with = convert(&native_bundle(vec![custom_section(vec![
        scripts(),
        CustomSection::css("CSS", &css_fragment()),
    ])]))
    .unwrap();
    assert_eq!(
        web_labels(&with).last(),
        Some(&(SectionLabel::CustomSectionsStyleInfo as u32))
    );
}

#[test]
fn rejects_a_bytecode_custom_section_as_code_cache() {
    let native = native_bundle_with_selector(
        vec![custom_section(vec![CustomSection::code_cache(
            "library__main-thread",
        )])],
        false,
    );

    assert!(matches!(
        convert(&native),
        Err(ConvertError::CodeCacheBundle { section })
            if section == "library__main-thread"
    ));
}

#[test]
fn rejects_a_top_level_bytecode_section_as_code_cache() {
    let native = native_bundle(vec![(SECTION_JS_BYTECODE, Vec::new())]);

    assert!(matches!(
        convert(&native),
        Err(ConvertError::CodeCacheBundle { section }) if section == "JS_BYTECODE"
    ));
}

#[test]
fn rejects_a_nonempty_root_program_as_code_cache() {
    let native = native_bundle(vec![
        root_lepus(&[1, 2, 3]),
        custom_section(vec![CustomSection::source("library", "source")]),
    ]);

    assert!(matches!(
        convert(&native),
        Err(ConvertError::CodeCacheBundle { section }) if section == "ROOT_LEPUS"
    ));
}

#[test]
fn latest_compiler_empty_root_is_accepted_only_as_an_exact_inert_program() {
    let empty = [
        9, 204, 1, 176, 202, 3, 0, 0, 0, 0, 13, 0, 6, 0, 158, 1, 0, 1, 0, 1, 0, 0, 2, 0, 194, 40,
        94, 1, 0,
    ];
    let bundle = |root: &[u8]| {
        native_bundle(vec![
            root_lepus(root),
            custom_section(vec![CustomSection::source("library", "source")]),
        ])
    };
    assert!(convert(&bundle(&empty)).is_ok());
    for index in 0..empty.len() {
        let mut changed = empty;
        changed[index] ^= 1;
        assert!(
            matches!(convert(&bundle(&changed)),
            Err(ConvertError::CodeCacheBundle { section }) if section == "ROOT_LEPUS"),
            "changing byte {index} must invalidate the empty-program fingerprint"
        );
    }
    let mut extended = empty.to_vec();
    extended.push(0);
    assert!(matches!(convert(&bundle(&extended)),
        Err(ConvertError::CodeCacheBundle { section }) if section == "ROOT_LEPUS"));
}

#[test]
fn rejects_a_mismatched_native_size() {
    let mut native = native_bundle(Vec::new());
    native[0..4].copy_from_slice(&0_u32.to_le_bytes());
    assert!(matches!(
        convert(&native),
        Err(ConvertError::SizeMismatch { .. })
    ));
}

#[derive(Debug)]
struct CustomSection {
    name: &'static str,
    encoding: i32,
    content: Vec<u8>,
}

impl CustomSection {
    fn source(name: &'static str, source: &str) -> Self {
        let mut content = Vec::new();
        lepus_string(&mut content, source);
        Self {
            name,
            encoding: 0,
            content,
        }
    }

    fn css(name: &'static str, fragment: &[u8]) -> Self {
        let mut content = vec![VALUE_BYTE_ARRAY];
        content.extend_from_slice(&(fragment.len() as u64).to_le_bytes());
        content.extend_from_slice(fragment);
        Self {
            name,
            encoding: 2,
            content,
        }
    }

    fn code_cache(name: &'static str) -> Self {
        Self {
            name,
            encoding: 1,
            content: vec![0xde, 0xad, 0xbe, 0xef],
        }
    }
}

fn native_bundle(sections: Vec<(u8, Vec<u8>)>) -> Vec<u8> {
    native_bundle_with_selector(sections, true)
}

fn native_bundle_with_selector(sections: Vec<(u8, Vec<u8>)>, enable_css_selector: bool) -> Vec<u8> {
    let mut output = vec![0; 4];
    output.extend_from_slice(&0x0024_1922_u32.to_le_bytes());
    string(&mut output, "0.2.0.0");
    string(&mut output, "test");
    string(&mut output, "3.5");
    string(&mut output, "3.5");
    header_fields(&mut output, enable_css_selector);
    output.push(VALUE_NIL);
    string(&mut output, "DynamicComponent");
    output.push(0);

    output.push(SECTION_ROUTE);
    u32_value(&mut output, sections.len());
    let mut relative_offset = 0_usize;
    for (section_type, content) in &sections {
        output.push(*section_type);
        u32_value(&mut output, relative_offset);
        relative_offset += content.len() + 1;
        u32_value(&mut output, relative_offset);
    }
    for (section_type, content) in sections {
        output.push(section_type);
        output.extend_from_slice(&content);
    }

    let size = u32::try_from(output.len()).expect("test bundle size");
    output[0..4].copy_from_slice(&size.to_le_bytes());
    output
}

fn header_fields(output: &mut Vec<u8>, enable_css_selector: bool) {
    let selector = [u8::from(enable_css_selector)];
    let fields: &[(u8, u8, &[u8])] = &[
        (0, 0, b"3.5"),
        (1, 1, &[0]),
        (1, 4, &[1]),
        (1, 6, &[1]),
        (1, 25, &[1]),
        (1, 27, &[1]),
        (1, 29, &selector),
        (1, 31, &[1]),
    ];
    let total_size = 12 + fields.iter().map(|field| 4 + field.2.len()).sum::<usize>();
    u32_value(output, total_size);
    output.extend_from_slice(&0x494e_464f_u32.to_le_bytes());
    u32_value(output, fields.len());
    for (field_type, key, payload) in fields {
        output.push(*field_type);
        output.push(*key);
        let length = u16::try_from(payload.len()).expect("field payload size");
        output.extend_from_slice(&length.to_le_bytes());
        output.extend_from_slice(payload);
    }
}

fn custom_section(sections: Vec<CustomSection>) -> (u8, Vec<u8>) {
    let mut descriptor = Vec::new();
    u32_value(&mut descriptor, sections.len());
    let mut offset = 0_usize;
    for section in &sections {
        string(&mut descriptor, section.name);
        if section.encoding == 0 {
            descriptor.push(VALUE_TABLE);
            u32_value(&mut descriptor, 0);
        } else {
            descriptor.push(VALUE_TABLE);
            u32_value(&mut descriptor, 1);
            string(&mut descriptor, "encoding");
            descriptor.push(VALUE_INT32);
            descriptor.extend_from_slice(&section.encoding.to_le_bytes());
        }
        u32_value(&mut descriptor, offset);
        offset += section.content.len();
        u32_value(&mut descriptor, offset);
    }
    for section in sections {
        descriptor.extend_from_slice(&section.content);
    }
    (SECTION_CUSTOM, descriptor)
}

fn empty_root_lepus() -> (u8, Vec<u8>) {
    root_lepus(EMPTY_ROOT_LEPUS)
}

fn root_lepus(bytecode: &[u8]) -> (u8, Vec<u8>) {
    let mut content = Vec::new();
    content.extend_from_slice(&(bytecode.len() as u64).to_le_bytes());
    content.extend_from_slice(bytecode);
    (SECTION_ROOT_LEPUS, content)
}

fn css_fragment() -> Vec<u8> {
    let mut output = Vec::new();
    u32_value(&mut output, 7);
    u32_value(&mut output, 0);
    u32_value(&mut output, 1);
    u32_value(&mut output, 1);

    output.push(VALUE_ARRAY);
    u32_value(&mut output, 3);
    output.push(VALUE_UINT32);
    output.extend_from_slice(&((3_u32 << 4) | (1 << 16) | (1 << 17)).to_le_bytes());
    output.push(VALUE_UINT32);
    output.extend_from_slice(&0_u32.to_le_bytes());
    lepus_string(&mut output, "box");

    u32_value(&mut output, 2);
    css_declaration(
        &mut output,
        CssPropertyId::Width,
        "calc(100rpx - 2px)",
        None,
    );
    css_declaration(
        &mut output,
        CssPropertyId::BackgroundColor,
        "{{--accent}}",
        Some(("--accent", "blue")),
    );
    u32_value(&mut output, 1);
    string(&mut output, "--accent");
    string(&mut output, "#123456");
    u32_value(&mut output, 0);
    output
}

fn css_declaration(
    output: &mut Vec<u8>,
    property: CssPropertyId,
    value: &str,
    fallback: Option<(&str, &str)>,
) {
    output.extend_from_slice(&(property as u32).to_le_bytes());
    lepus_string(output, value);
    output.extend_from_slice(&0_u32.to_le_bytes());
    string(output, "");
    match fallback {
        Some((name, value)) => {
            output.push(VALUE_TABLE);
            u32_value(output, 1);
            string(output, name);
            lepus_string(output, value);
        }
        None => output.push(VALUE_NIL),
    }
}

fn lepus_string(output: &mut Vec<u8>, value: &str) {
    output.push(VALUE_STRING);
    string(output, value);
}

fn string(output: &mut Vec<u8>, value: &str) {
    u32_value(output, value.len());
    output.extend_from_slice(value.as_bytes());
}

fn u32_value(output: &mut Vec<u8>, value: usize) {
    output.extend_from_slice(
        &u32::try_from(value)
            .expect("test value should fit in u32")
            .to_le_bytes(),
    );
}

#[test]
fn direct_native_decode_preserves_named_modules_without_inventing_a_root() {
    let bytes = native_bundle(vec![custom_section(vec![
        CustomSection::source("library__main-thread", "export {};"),
        CustomSection::css("library:CSS", &css_fragment()),
    ])]);
    let direct = bobcat_source::native::decode(&bytes).unwrap();
    let roundtrip = bobcat_source::web::decode(&convert(&bytes).unwrap()).unwrap();
    assert_eq!(direct.config, roundtrip.config);
    assert_eq!(direct.lepus_code, roundtrip.lepus_code);
    assert_eq!(direct.manifest, roundtrip.manifest);
    assert!(!direct.lepus_code.contains_key("root"));
    assert_eq!(
        direct.style_info.unwrap().css_id_to_style_sheet[&7].rules[0]
            .prelude
            .selectors[0]
            .to_css_string(),
        ".box"
    );
}

#[test]
fn external_page_entry_must_be_selected_explicitly() {
    let bytes = native_bundle(vec![custom_section(vec![CustomSection::source(
        "library__main-thread",
        "export {};",
    )])]);
    let url = url::Url::parse("file:///tmp/library.lynx.bundle").unwrap();
    assert!(matches!(
        bobcat_source::PageSource::from_bytes(&url, &bytes),
        Err(bobcat_source::SourceError::MissingNativeEntry { .. })
    ));
    let page = bobcat_source::PageSource::from_native_bundle(&url, &bytes, "library__main-thread")
        .unwrap();
    assert!(page.config().enable_css_selector);
    assert_ne!(page.view_sources(SCREEN, DEVICE, "en-US").entry, "");
}

#[test]
fn rejects_overlapping_custom_payloads() {
    let (kind, mut content) = custom_section(vec![
        CustomSection::source("a", "same"),
        CustomSection::source("b", "same"),
    ]);
    let second_start = 4 + (4 + 1 + 1 + 4 + 8) + (4 + 1 + 1 + 4);
    let first_end = u32::from_le_bytes(content[18..22].try_into().unwrap());
    content[second_start..second_start + 4].copy_from_slice(&0_u32.to_le_bytes());
    content[second_start + 4..second_start + 8].copy_from_slice(&first_end.to_le_bytes());
    assert!(
        matches!(bobcat_source::native::decode(&native_bundle(vec![(kind, content)])), Err(ConvertError::InvalidNative { reason, .. }) if reason.contains("overlap"))
    );
}

#[test]
fn truncated_native_inputs_and_mutated_lengths_do_not_panic() {
    let seed = native_bundle(vec![
        empty_root_lepus(),
        custom_section(vec![
            CustomSection::source("library__main-thread", "export {};"),
            CustomSection::css("library:CSS", &css_fragment()),
        ]),
    ]);
    for end in 8..seed.len() {
        let mut bytes = seed[..end].to_vec();
        bytes[..4].copy_from_slice(&u32::try_from(end).unwrap().to_le_bytes());
        assert!(bobcat_source::native::decode(&bytes).is_err());
    }
    for offset in 8..seed.len() {
        for value in [0, 0xff] {
            let mut bytes = seed.clone();
            bytes[offset] = value;
            let _ = bobcat_source::native::decode(&bytes);
        }
    }
}

#[test]
fn native_keyframes_and_font_faces_share_the_web_rule_model() {
    let mut fragment = css_fragment();
    fragment.truncate(fragment.len() - 4);
    fragment.extend_from_slice(&(1_u32 << 16).to_le_bytes());
    string(&mut fragment, "fade");
    u32_value(&mut fragment, 1);
    string(&mut fragment, "50%");
    u32_value(&mut fragment, 1);
    css_declaration(&mut fragment, CssPropertyId::Opacity, "0.5", None);
    fragment.push(1);
    u32_value(&mut fragment, 1);
    u32_value(&mut fragment, 1);
    u32_value(&mut fragment, 2);
    string(&mut fragment, "font-family");
    string(&mut fragment, "Example");
    string(&mut fragment, "src");
    string(&mut fragment, "url(font.woff2)");
    let bytes = native_bundle(vec![custom_section(vec![CustomSection::css(
        "library:CSS",
        &fragment,
    )])]);
    let decoded = bobcat_source::web::decode(&convert(&bytes).unwrap()).unwrap();
    let style = decoded.style_info.unwrap();
    let named = &decoded.custom_sections_style_info["library:CSS"];
    for rules in [
        &style.css_id_to_style_sheet[&7].rules,
        &named.css_id_to_style_sheet[&0].rules,
    ] {
        assert_eq!(rules.len(), 3);
        assert_eq!(
            rules[1].kind,
            bobcat_source::web::style_info::RuleKind::Keyframes
        );
        assert_eq!(rules[1].prelude.selectors[0].to_css_string(), "fade");
        assert_eq!(
            rules[1].children[0].prelude.selectors[0].to_css_string(),
            "50%"
        );
        assert_eq!(
            rules[1].children[0].declaration_block.declarations[0].value_text(),
            "0.5"
        );
        assert_eq!(
            rules[2].kind,
            bobcat_source::web::style_info::RuleKind::FontFace
        );
        assert_eq!(
            rules[2].declaration_block.declarations[1].value_text(),
            "url(font.woff2)"
        );
    }
}

#[test]
fn legacy_lepus_is_rejected_as_bytecode() {
    let mut bytes = native_bundle(Vec::new());
    bytes[4..8].copy_from_slice(&0xdd73_7199_u32.to_le_bytes());
    assert!(matches!(
        bobcat_source::native::decode(&bytes),
        Err(ConvertError::CodeCacheBundle { .. })
    ));
}

#[tokio::test]
async fn named_lepus_chunks_load_and_run_on_every_call() {
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    struct Wake(mpsc::Sender<()>);
    impl bobcat_core::EventRequester for Wake {
        fn request_event(&self) {
            let _ = self.0.send(());
        }
    }
    let native = native_bundle(vec![custom_section(vec![
        CustomSection::source(
            "entry__main-thread",
            r"
            if (globalThis.count !== undefined)
                throw Error('a chunk ran before it was asked for');
            if (!__LoadLepusChunk('chunk', {})
                || !__LoadLepusChunk('chunk', {}))
                throw Error('chunk missing');
            if (globalThis.count !== 2)
                throw Error('a chunk runs on every call: ' + globalThis.count);
            if (globalThis.runtimeIdentity !== lynx || globalThis.papiIdentity !== __CreateView)
                throw Error('entry runtime/PAPI bindings lost');
            if (__LoadLepusChunk('missing', {}) || typeof chunkLocal !== 'undefined')
                throw Error('chunk lookup or scope');
            if (__LoadLepusChunk('chunk', {dynamicComponentEntry: 'other'}))
                throw Error('a foreign entry was answered');
        ",
        ),
        CustomSection::source(
            "chunk__main-thread",
            r"
            globalThis.count = (globalThis.count ?? 0) + 1;
            var chunkLocal = true;
            globalThis.runtimeIdentity = lynx;
            globalThis.papiIdentity = __CreateView;
        ",
        ),
    ])]);
    let input = "app:///chunks.web.bundle".parse().unwrap();
    let page = bobcat_source::PageSource::from_bytes(
        &input,
        &web_page_renaming(
            &native,
            &[
                ("entry__main-thread", "root"),
                ("chunk__main-thread", "chunk"),
            ],
        ),
    )
    .unwrap();
    let (wake, events) = mpsc::channel();
    let group =
        bobcat_core::LynxGroup::new(Arc::new(Wake(wake)), bobcat_core::StyleThreads::Sequential)
            .await
            .unwrap();
    let resources = bobcat_resources::Resources::new(
        bobcat_resources::ResourcesConfig {
            worker_threads: 1,
            log_to_stderr: false,
            ..Default::default()
        },
        || {},
    );
    page.register_with(&resources);
    let mut view = group
        .create_lynx_view(
            32.0,
            24.0,
            1.0,
            resources.builder(),
            Vec::new(),
            page.view_sources(SCREEN, DEVICE, "en-US"),
        )
        .unwrap();
    let mut painter =
        bobcat_core::Painter::new(bobcat_core::DrawTarget::Offscreen, 32.0, 24.0, 1.0)
            .await
            .unwrap();
    painter.attach(&view).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        events
            .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            .unwrap();
        for event in view.pump() {
            match event {
                bobcat_core::EngineEvent::ScriptFinished => return,
                bobcat_core::EngineEvent::StartupFailed(error) => panic!("{error}"),
                bobcat_core::EngineEvent::ScriptRunError(error)
                | bobcat_core::EngineEvent::Panicked(error) => panic!("{error}"),
                bobcat_core::EngineEvent::ScriptReported { message, .. } => panic!("{message}"),
                _ => {}
            }
        }
    }
}

#[tokio::test]
async fn named_css_is_loaded_by_url_after_native_web_conversion() {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use bobcat_core::{DrawTarget, EngineEvent, LynxGroup, NoWakeup, Painter, StyleThreads};
    use bobcat_resources::{Resources, ResourcesConfig};

    let group = LynxGroup::new(Arc::new(NoWakeup), StyleThreads::Sequential)
        .await
        .unwrap();
    for name in ["CSS", "A &/中"] {
        let main = format!(
            r"
            const page = __CreatePage();
            const box = __CreateView(0);
            __SetClasses(box, 'box');
            __SetInlineStyles(box, 'width:20px;height:20px');
            __AppendElement(page, box);
            const first = __LoadStyleSheet('{name}', '__Card__');
            const second = __LoadStyleSheet('{name}', __Card__);
            if (first === second) throw Error('stylesheet handles were reused');
            __AdoptStyleSheet(first);
            __AdoptStyleSheet(first);
        "
        );
        let native = native_bundle(vec![custom_section(vec![
            CustomSection::source("entry__main-thread", &main),
            CustomSection::css(name, &css_fragment()),
        ])]);
        for web in [false, true] {
            let page = default_page(&native, web);
            let mut sources = page.view_sources(SCREEN, DEVICE, "en-US");
            sources.style_sheets.clear();
            let resources = Resources::new(ResourcesConfig::default(), || {});
            page.register_with(&resources);
            let mut view = group
                .create_lynx_view(32.0, 24.0, 1.0, resources.builder(), Vec::new(), sources)
                .unwrap();
            let mut painter = Painter::new(DrawTarget::Offscreen, 32.0, 24.0, 1.0)
                .await
                .unwrap();
            painter.attach(&view).unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut booted = false;
            loop {
                for event in view.pump() {
                    match event {
                        EngineEvent::ScriptFinished => booted = true,
                        EngineEvent::StartupFailed(error) => panic!("{error}"),
                        EngineEvent::ScriptRunError(error) | EngineEvent::Panicked(error) => {
                            panic!("{error}")
                        }
                        EngineEvent::ScriptReported { message, .. } => panic!("{message}"),
                        _ => {}
                    }
                }
                if booted {
                    let screenshot = painter.capture().unwrap();
                    let offset = (5 * screenshot.size.width as usize + 5) * 4;
                    if screenshot.pixels[offset..offset + 4] == [0x12, 0x34, 0x56, 255] {
                        break;
                    }
                }
                assert!(
                    Instant::now() < deadline,
                    "named CSS never reached the painted view: {name}, web={web}"
                );
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
    }
}

#[test]
fn native_js_data_processor_requires_a_boolean_and_survives_web_conversion() {
    for (value, expected) in [
        ("true", true),
        ("false", false),
        ("\"true\"", false),
        ("1", false),
        ("null", false),
    ] {
        let mut encoded = Vec::new();
        string(
            &mut encoded,
            &format!(r#"{{"enableJSDataProcessor":{value}}}"#),
        );
        let native = native_bundle(vec![
            (SECTION_CONFIG, encoded),
            custom_section(vec![CustomSection::source("entry__main-thread", "void 0")]),
        ]);
        for web in [false, true] {
            assert_eq!(
                default_page(&native, web)
                    .view_sources(SCREEN, DEVICE, "en-US")
                    .config
                    .enable_js_data_processor,
                expected,
                "config={value}, web={web}"
            );
        }
    }
}

#[test]
fn native_container_direct_css_matches_web_conversion_bit_for_bit() {
    let mut fragment = Vec::new();
    u32_value(&mut fragment, 0);
    u32_value(&mut fragment, 0);
    u32_value(&mut fragment, 200);

    for rule_index in 0..200 {
        u32_value(&mut fragment, 1);
        fragment.push(VALUE_ARRAY);
        u32_value(&mut fragment, 3);
        fragment.push(VALUE_UINT32);
        fragment.extend_from_slice(&((3_u32 << 4) | (1 << 16) | (1 << 17)).to_le_bytes());
        fragment.push(VALUE_UINT32);
        fragment.extend_from_slice(&0_u32.to_le_bytes());
        lepus_string(&mut fragment, &format!("item-{rule_index}"));

        u32_value(&mut fragment, 10);
        for decl_index in 0..10 {
            let (prop, value, fallback) = match decl_index % 5 {
                0 => (CssPropertyId::Width, "calc(100rpx - 2px)", None),
                1 => (
                    CssPropertyId::BackgroundColor,
                    "{{--bg}}",
                    Some(("--bg", "{{--inner}}")),
                ),
                2 => (CssPropertyId::Color, "#123456 !important", None),
                3 => (CssPropertyId::MarginTop, "8px /* keep */ ! IMPORTANT", None),
                _ => (CssPropertyId::PaddingLeft, "calc(10px !important)", None),
            };
            css_declaration(&mut fragment, prop, value, fallback);
        }
        u32_value(&mut fragment, 1);
        string(&mut fragment, "--inner");
        string(&mut fragment, "rebeccapurple");
    }

    // Keyframes + FontFace trailer
    fragment.extend_from_slice(&(1_u32 << 16).to_le_bytes());
    string(&mut fragment, "pulse");
    u32_value(&mut fragment, 1);
    string(&mut fragment, "to");
    u32_value(&mut fragment, 1);
    css_declaration(&mut fragment, CssPropertyId::Opacity, "0.25", None);
    fragment.push(1);
    u32_value(&mut fragment, 1);
    u32_value(&mut fragment, 1);
    u32_value(&mut fragment, 2);
    string(&mut fragment, "font-family");
    string(&mut fragment, "CardFont");
    string(&mut fragment, "src");
    string(&mut fragment, "url(card.woff2)");

    let native = native_bundle(vec![custom_section(vec![
        CustomSection::source("library", "globalThis.x = 1;"),
        CustomSection::css("library:CSS", &fragment),
    ])]);
    let web = convert(&native).expect("convert large native stylesheet");
    let url = url::Url::parse("https://cdn.test/lib/card.lynx.bundle").unwrap();
    let from_native = bobcat_source::ContainerSources::from_bytes(&url, &native)
        .expect("direct native container decode");
    let from_web = bobcat_source::ContainerSources::from_bytes(&url, &web)
        .expect("converted web container decode");

    assert_eq!(from_native.style_sheets(), from_web.style_sheets());
    assert_eq!(from_native.config(), from_web.config());
    let (_, plain_arc) = from_native
        .scripts()
        .iter()
        .find(|(script_url, _)| script_url.as_str().ends_with("/library"))
        .expect("manifest alias");
    let (_, js_arc) = from_native
        .scripts()
        .iter()
        .find(|(script_url, _)| script_url.as_str().ends_with("/library.js"))
        .expect("section alias");
    assert!(
        std::sync::Arc::ptr_eq(plain_arc, js_arc),
        "native custom section and manifest alias must share one Arc<str>"
    );
}
