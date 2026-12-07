//! Replications of web-core's CSS encoder tests, run against this crate's
//! decoder and its lowering into the engine's pre-parsed stylesheet contract.
//!
//! Upstream these are *encoder* tests. lynx-vello never produces that section
//! — it only consumes it — so every case inverts: what upstream proves the
//! encoder emits becomes the shape this decoder must accept and carry to the
//! engine without rewriting it.
//!
//! Each case observes one of two real seams: the wire, read through exactly
//! the accessors `lower_style.rs` reads it through, so no test re-serializes
//! CSS itself; and the engine's stylesheet hand-off, the registered sheet
//! under the URL `bobcat-core` asks for at view startup. A test outside
//! `bobcat-core` cannot read the lowered rules back, so every block-level
//! step of the lowering is exercised only by `lower_style.rs`'s own tests.
//!
//! Every wire fixture was derived by running the upstream authored CSS
//! through web-core's serializer and encoder and tokenizer. Not obvious from
//! the authored CSS and relied on here: the serializer re-emits every `url()`
//! single-quoted, so it rides as a function token; `var()` fallbacks are
//! restored on the encoder side; and declarations come before custom
//! properties.
//!
//! Dropped deliberately: the `:not([l-e-name])` suffix, the double-bracketed
//! attribute selector and the separate `fontFace` channel belong to the
//! browser decoder rather than to the format, and no lazy bundle's
//! `StyleInfo` is mounted here. The computed value of a `var()` and stylo's
//! handling of `var()` in `@font-face` belong in `crates/terminus` tests.
//!
//! The `@font-face` cases stop at the wire: no `src:` URL is ever fetched and
//! a card that ships its own face renders in the default family. That gap is
//! carried by an ignored test in
//! `crates/terminus/tests/web_text_replication.rs`.
//! Read the green count here as "the wire and the lowering", never as
//! "`@font-face` works".
// These tests build the native resource system, which wasm32 has no default
// platform for; the wasm32 run covers `decode_web_bundle` and `zip_source`.
#![cfg(not(target_arch = "wasm32"))]

use bobcat_resources::{Resources, ResourcesConfig};
use bobcat_source::PageSource;
use bobcat_source::web::style_info::{
    CssProperty, DeclarationBlock, ParsedDeclaration, Rule, RuleKind, RulePrelude, Selector,
    SimpleSelector, SimpleSelectorKind, StyleInfo, StyleSheet, ValueToken, token_types,
};
use bobcat_source::web::{SectionLabel, decode};
use url::Url;

const SCREEN: bobcat_core::ScreenMetrics =
    bobcat_core::ScreenMetrics::for_viewport(32.0, 24.0, 1.0);
const DEVICE: bobcat_core::DeviceSize = bobcat_core::DeviceSize::new(32.0, 24.0);

fn one_token(property: &str, token_type: u8, value: &str) -> ParsedDeclaration {
    tokenized(property, &[(token_type, value)])
}

fn ident(property: &str, value: &str) -> ParsedDeclaration {
    one_token(property, token_types::IDENT_TOKEN, value)
}

fn dimension(property: &str, value: &str) -> ParsedDeclaration {
    one_token(property, token_types::DIMENSION_TOKEN, value)
}

fn quoted_url(property: &str, path: &str) -> ParsedDeclaration {
    tokenized(
        property,
        &[
            (token_types::FUNCTION_TOKEN, "url("),
            (token_types::STRING_TOKEN, &format!("'{path}'")),
            (token_types::RIGHT_PARENTHESES_TOKEN, ")"),
        ],
    )
}

fn var_no_fallback(property: &str, name: &str) -> ParsedDeclaration {
    tokenized(
        property,
        &[
            (token_types::FUNCTION_TOKEN, "var("),
            (token_types::IDENT_TOKEN, name),
            (token_types::RIGHT_PARENTHESES_TOKEN, ")"),
        ],
    )
}

fn tokenized(property: &str, tokens: &[(u8, &str)]) -> ParsedDeclaration {
    ParsedDeclaration {
        property: CssProperty::from_name(property),
        value_tokens: tokens
            .iter()
            .map(|(token_type, value)| ValueToken {
                token_type: *token_type,
                value: (*value).to_owned(),
            })
            .collect(),
        is_important: false,
    }
}

fn selector(components: &[(SimpleSelectorKind, &str)]) -> Selector {
    Selector {
        components: components
            .iter()
            .map(|(kind, value)| SimpleSelector {
                kind: *kind,
                value: (*value).to_owned(),
            })
            .collect(),
    }
}

fn style_rule(
    components: &[(SimpleSelectorKind, &str)],
    declarations: Vec<ParsedDeclaration>,
) -> Rule {
    Rule {
        kind: RuleKind::Style,
        prelude: RulePrelude {
            selectors: vec![selector(components)],
        },
        declaration_block: DeclarationBlock { declarations },
        children: Vec::new(),
    }
}

fn font_face_rule(declarations: Vec<ParsedDeclaration>) -> Rule {
    Rule {
        kind: RuleKind::FontFace,
        prelude: RulePrelude {
            selectors: Vec::new(),
        },
        declaration_block: DeclarationBlock { declarations },
        children: Vec::new(),
    }
}

fn keyframes_rule(name: &str, blocks: Vec<(&str, Vec<ParsedDeclaration>)>) -> Rule {
    Rule {
        kind: RuleKind::Keyframes,
        prelude: RulePrelude {
            selectors: vec![selector(&[(SimpleSelectorKind::UnknownText, name)])],
        },
        declaration_block: DeclarationBlock {
            declarations: Vec::new(),
        },
        children: blocks
            .into_iter()
            .map(|(key, declarations)| {
                style_rule(&[(SimpleSelectorKind::UnknownText, key)], declarations)
            })
            .collect(),
    }
}

fn style_info(rules: Vec<Rule>) -> StyleInfo {
    style_info_at(0, rules)
}

fn style_info_at(css_id: i32, rules: Vec<Rule>) -> StyleInfo {
    StyleInfo {
        css_id_to_style_sheet: [(
            css_id,
            StyleSheet {
                imports: Vec::new(),
                rules,
            },
        )]
        .into_iter()
        .collect(),
        style_text_size_hint: 0,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Lowerable {
    Style {
        selectors: Vec<String>,
        declarations: Vec<Declaration>,
    },
    FontFace {
        descriptors: Vec<(String, String)>,
    },
    Keyframes {
        name: Vec<String>,
        blocks: Vec<(Vec<String>, Vec<Declaration>)>,
    },
}

type Declaration = (String, String, bool);

fn declaration(property: &str, value: &str) -> Declaration {
    (property.to_owned(), value.to_owned(), false)
}

fn important(property: &str, value: &str) -> Declaration {
    (property.to_owned(), value.to_owned(), true)
}

fn expect_style(selectors: &[&str], declarations: Vec<Declaration>) -> Lowerable {
    Lowerable::Style {
        selectors: selectors.iter().map(|text| (*text).to_owned()).collect(),
        declarations,
    }
}

fn expect_font_face(descriptors: &[(&str, &str)]) -> Lowerable {
    Lowerable::FontFace {
        descriptors: descriptors
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect(),
    }
}

fn expect_keyframes(name: &str, blocks: Vec<(&str, Vec<Declaration>)>) -> Lowerable {
    Lowerable::Keyframes {
        name: vec![name.to_owned()],
        blocks: blocks
            .into_iter()
            .map(|(selector, declarations)| (vec![selector.to_owned()], declarations))
            .collect(),
    }
}

fn push_section(bytes: &mut Vec<u8>, label: SectionLabel, content: &[u8]) {
    bytes.extend_from_slice(&(label as u32).to_le_bytes());
    bytes
        .extend_from_slice(&(u32::try_from(content.len()).expect("a small section")).to_le_bytes());
    bytes.extend_from_slice(content);
}

fn bundle(style_info: &StyleInfo) -> Vec<u8> {
    let mut lepus = Vec::new();
    lepus.extend_from_slice(&1u32.to_le_bytes());
    for field in ["root", "// no card script\n"] {
        lepus.extend_from_slice(
            &u32::try_from(field.len())
                .expect("a small field")
                .to_le_bytes(),
        );
        lepus.extend_from_slice(field.as_bytes());
    }

    let mut bytes = Vec::new();
    bytes.extend_from_slice(&bobcat_source::web::MAGIC_0.to_le_bytes());
    bytes.extend_from_slice(&bobcat_source::web::MAGIC_1.to_le_bytes());
    bytes.extend_from_slice(&1u32.to_le_bytes());
    push_section(&mut bytes, SectionLabel::LepusCode, &lepus);
    push_section(
        &mut bytes,
        SectionLabel::StyleInfo,
        &rkyv::to_bytes::<_, 4096>(style_info).expect("the wire model serializes"),
    );
    bytes
}

fn decoded(style_info: &StyleInfo) -> StyleInfo {
    decode(&bundle(style_info))
        .expect("the bundle decodes")
        .style_info
        .expect("the StyleInfo section is present")
}

fn fragment(style_info: &StyleInfo, css_id: i32) -> &[Rule] {
    &style_info.css_id_to_style_sheet[&css_id].rules
}

fn declarations(rule: &Rule) -> Vec<Declaration> {
    rule.declaration_block
        .declarations
        .iter()
        .map(|declaration| {
            let (value, important) = declaration.value_and_importance();
            (declaration.property.name().to_owned(), value, important)
        })
        .collect()
}

fn descriptors(rule: &Rule) -> Vec<(String, String)> {
    assert_eq!(rule.kind, RuleKind::FontFace, "descriptors of a font-face");
    rule.declaration_block
        .declarations
        .iter()
        .map(|declaration| {
            let mut value = String::new();
            declaration.write_value_text(&mut value);
            (declaration.property.name().to_owned(), value)
        })
        .collect()
}

fn selectors(prelude: &RulePrelude) -> Vec<String> {
    prelude
        .selectors
        .iter()
        .map(Selector::to_css_string)
        .collect()
}

fn page_source(style_info: &StyleInfo) -> PageSource {
    let url = Url::parse("bobcat-test://card/app.web.bundle").expect("a valid URL");
    PageSource::from_bytes(&url, &bundle(style_info)).expect("the card decodes")
}

fn lowerable_rules(style_info: &StyleInfo, css_id: i32) -> Vec<Lowerable> {
    fragment(&decoded(style_info), css_id)
        .iter()
        .map(lowerable)
        .collect()
}

fn lowerable(rule: &Rule) -> Lowerable {
    match rule.kind {
        RuleKind::Style => Lowerable::Style {
            selectors: selectors(&rule.prelude),
            declarations: declarations(rule),
        },
        RuleKind::FontFace => {
            assert!(
                rule.prelude.selectors.is_empty(),
                "a font-face rule has no prelude"
            );
            Lowerable::FontFace {
                descriptors: descriptors(rule),
            }
        }
        RuleKind::Keyframes => Lowerable::Keyframes {
            name: selectors(&rule.prelude),
            blocks: rule
                .children
                .iter()
                .map(|block| (selectors(&block.prelude), declarations(block)))
                .collect(),
        },
    }
}

fn registered_style_sheet(style_info: &StyleInfo) -> Option<String> {
    let card = page_source(style_info);
    let resources = Resources::new(
        ResourcesConfig {
            worker_threads: 1,
            log_to_stderr: false,
            ..ResourcesConfig::default()
        },
        || {},
    );
    card.register_with(&resources);

    let url = card
        .view_sources(SCREEN, DEVICE, "en-US")
        .style_sheets
        .first()
        .cloned();
    if let Some(url) = url.as_deref() {
        assert!(
            resources.unregister(url),
            "the lowered sheet is registered under the URL the view asks for"
        );
    }
    url
}

#[test]
fn raw_style_info_carries_a_font_face_rule_kind() {
    let info = style_info_at(
        1,
        vec![font_face_rule(vec![ident("font-family", "MyFont")])],
    );

    assert_eq!(
        lowerable_rules(&info, 1),
        vec![expect_font_face(&[("font-family", "MyFont")])]
    );
    assert!(
        registered_style_sheet(&info).is_some(),
        "the rule reaches the engine as a registered sheet"
    );
}

#[test]
fn font_face_with_a_src_url_survives_the_bundle() {
    let info = style_info(vec![font_face_rule(vec![
        one_token("font-family", token_types::STRING_TOKEN, "\"MyFont\""),
        quoted_url("src", "myfont.woff"),
    ])]);

    assert_eq!(
        lowerable_rules(&info, 0),
        vec![expect_font_face(&[
            ("font-family", "\"MyFont\""),
            ("src", "url('myfont.woff')"),
        ])]
    );
    assert!(registered_style_sheet(&info).is_some());
}

#[test]
fn font_face_descriptors_decode_in_authored_order_and_form() {
    let info = style_info(vec![font_face_rule(vec![
        one_token("font-family", token_types::STRING_TOKEN, "\"MyFont\""),
        quoted_url("src", "myfont.woff"),
    ])]);

    assert_eq!(
        lowerable_rules(&info, 0),
        vec![expect_font_face(&[
            ("font-family", "\"MyFont\""),
            ("src", "url('myfont.woff')"),
        ])],
        "the descriptors are the snapshot's, in the snapshot's order"
    );
    assert!(registered_style_sheet(&info).is_some());
}

#[test]
fn font_face_var_fallback_decodes_verbatim() {
    let info = style_info(vec![font_face_rule(vec![
        tokenized(
            "font-family",
            &[
                (token_types::FUNCTION_TOKEN, "var("),
                (token_types::IDENT_TOKEN, "--font-family"),
                (token_types::COMMA_TOKEN, ","),
                (token_types::WHITESPACE_TOKEN, " "),
                (token_types::STRING_TOKEN, "\"MyFont\""),
                (token_types::RIGHT_PARENTHESES_TOKEN, ")"),
            ],
        ),
        quoted_url("src", "myfont.woff"),
    ])]);

    assert_eq!(
        lowerable_rules(&info, 0),
        vec![expect_font_face(&[
            ("font-family", "var(--font-family, \"MyFont\")"),
            ("src", "url('myfont.woff')"),
        ])]
    );
    assert!(registered_style_sheet(&info).is_some());
}

#[test]
fn color_var_fallback_decodes_verbatim() {
    let info = style_info(vec![style_rule(
        &[(SimpleSelectorKind::Class, "foo")],
        vec![tokenized(
            "color",
            &[
                (token_types::FUNCTION_TOKEN, "var("),
                (token_types::IDENT_TOKEN, "--Text-TextQuaternary"),
                (token_types::COMMA_TOKEN, ","),
                (token_types::WHITESPACE_TOKEN, " "),
                (token_types::FUNCTION_TOKEN, "rgba("),
                (token_types::NUMBER_TOKEN, "22"),
                (token_types::COMMA_TOKEN, ","),
                (token_types::NUMBER_TOKEN, "24"),
                (token_types::COMMA_TOKEN, ","),
                (token_types::NUMBER_TOKEN, "35"),
                (token_types::COMMA_TOKEN, ","),
                (token_types::NUMBER_TOKEN, ".6"),
                (token_types::RIGHT_PARENTHESES_TOKEN, ")"),
                (token_types::RIGHT_PARENTHESES_TOKEN, ")"),
            ],
        )],
    )]);

    assert_eq!(
        lowerable_rules(&info, 0),
        vec![expect_style(
            &[".foo"],
            vec![declaration(
                "color",
                "var(--Text-TextQuaternary, rgba(22,24,35,.6))"
            )]
        )]
    );
    assert!(registered_style_sheet(&info).is_some());
}

#[test]
fn non_ascii_content_string_decodes_byte_exactly() {
    let info = style_info(vec![style_rule(
        &[
            (SimpleSelectorKind::Class, "class145"),
            (SimpleSelectorKind::Attribute, "[data-status=\"complete\"]"),
            (SimpleSelectorKind::PseudoClass, "before"),
        ],
        vec![one_token(
            "content",
            token_types::STRING_TOKEN,
            "\"\u{2713} \"",
        )],
    )]);
    let decoded = decoded(&info);
    let value = &declarations(&fragment(&decoded, 0)[0])[0].1;
    assert_eq!(value.as_bytes(), "\"\u{2713} \"".as_bytes());

    assert_eq!(
        lowerable_rules(&info, 0),
        vec![expect_style(
            &[".class145[data-status=\"complete\"]:before"],
            vec![declaration("content", "\"\u{2713} \"")]
        )]
    );
    assert!(registered_style_sheet(&info).is_some());
}

#[test]
fn encoder_corpus_stylesheets_decode_to_their_rules() {
    let corpus = text_and_font_corpus();
    for (name, info, expected) in &corpus {
        assert_eq!(&lowerable_rules(info, 0), expected, "corpus entry `{name}`");
        assert!(
            registered_style_sheet(info).is_some(),
            "corpus entry `{name}` reaches the engine as a registered sheet"
        );
    }

    let important = decoded(&corpus[1].1);
    let width = &fragment(&important, 0)[0].declaration_block.declarations[0];
    assert!(!width.is_important, "the wire flag stays false");
    assert_eq!(
        width.value_and_importance(),
        ("100vw".to_owned(), true),
        "the marker is split back out of the value tokens"
    );
}

#[expect(
    clippy::too_many_lines,
    reason = "one literal entry per corpus stylesheet; splitting the table hides the corpus"
)]
fn text_and_font_corpus() -> Vec<(&'static str, StyleInfo, Vec<Lowerable>)> {
    vec![
        (
            "variables",
            style_info(vec![
                style_rule(
                    &[(SimpleSelectorKind::PseudoClass, "root")],
                    vec![
                        dimension("font-size", "14px"),
                        one_token("--accent", token_types::HASH_TOKEN, "#f00"),
                    ],
                ),
                style_rule(
                    &[(SimpleSelectorKind::Class, "t")],
                    vec![var_no_fallback("color", "--accent")],
                ),
            ]),
            vec![
                expect_style(
                    &[":root"],
                    vec![
                        declaration("font-size", "14px"),
                        declaration("--accent", "#f00"),
                    ],
                ),
                expect_style(&[".t"], vec![declaration("color", "var(--accent)")]),
            ],
        ),
        (
            "important",
            style_info(vec![style_rule(
                &[(SimpleSelectorKind::Class, "a")],
                vec![
                    tokenized(
                        "width",
                        &[
                            (token_types::DIMENSION_TOKEN, "100vw"),
                            (token_types::WHITESPACE_TOKEN, " "),
                            (token_types::DELIM_TOKEN, "!"),
                            (token_types::IDENT_TOKEN, "important"),
                        ],
                    ),
                    dimension("height", "50vh"),
                    dimension("font-size", "10rpx"),
                ],
            )]),
            vec![expect_style(
                &[".a"],
                vec![
                    important("width", "100vw"),
                    declaration("height", "50vh"),
                    declaration("font-size", "10rpx"),
                ],
            )],
        ),
        (
            "fontFace",
            style_info(vec![font_face_rule(vec![
                ident("font-family", "X"),
                quoted_url("src", "a.woff2"),
            ])]),
            vec![expect_font_face(&[
                ("font-family", "X"),
                ("src", "url('a.woff2')"),
            ])],
        ),
        (
            "fontFaceVar",
            style_info(vec![font_face_rule(vec![
                ident("font-family", "X"),
                quoted_url("src", "a.woff2"),
                var_no_fallback("font-weight", "--fw"),
            ])]),
            vec![expect_font_face(&[
                ("font-family", "X"),
                ("src", "url('a.woff2')"),
                ("font-weight", "var(--fw)"),
            ])],
        ),
        (
            "keyframesVar",
            style_info(vec![keyframes_rule(
                "k",
                vec![
                    ("from", vec![var_no_fallback("color", "--c")]),
                    ("to", vec![ident("color", "blue")]),
                ],
            )]),
            vec![expect_keyframes(
                "k",
                vec![
                    ("from", vec![declaration("color", "var(--c)")]),
                    ("to", vec![declaration("color", "blue")]),
                ],
            )],
        ),
        (
            "plain",
            style_info(vec![style_rule(
                &[(SimpleSelectorKind::Class, "a")],
                vec![ident("color", "red"), dimension("padding", "1rem")],
            )]),
            vec![expect_style(
                &[".a"],
                vec![declaration("color", "red"), declaration("padding", "1rem")],
            )],
        ),
        (
            "selectors",
            style_info(vec![
                style_rule(
                    &[
                        (SimpleSelectorKind::Class, "a"),
                        (SimpleSelectorKind::Combinator, " "),
                        (SimpleSelectorKind::Class, "b"),
                        (SimpleSelectorKind::Combinator, ">"),
                        (SimpleSelectorKind::Class, "c"),
                        (SimpleSelectorKind::Combinator, "+"),
                        (SimpleSelectorKind::Class, "d"),
                        (SimpleSelectorKind::Combinator, "~"),
                        (SimpleSelectorKind::Class, "e"),
                    ],
                    vec![ident("color", "red")],
                ),
                style_rule(
                    &[
                        (SimpleSelectorKind::Id, "id"),
                        (SimpleSelectorKind::Attribute, "[data-x=\"1\"]"),
                        (SimpleSelectorKind::PseudoClass, "hover"),
                        (SimpleSelectorKind::PseudoElement, "before"),
                    ],
                    vec![ident("color", "blue")],
                ),
                style_rule(
                    &[(SimpleSelectorKind::Type, "*")],
                    vec![one_token("margin", token_types::NUMBER_TOKEN, "0")],
                ),
                style_rule(
                    &[(SimpleSelectorKind::Type, "div")],
                    vec![one_token("padding", token_types::NUMBER_TOKEN, "0")],
                ),
            ]),
            vec![
                expect_style(&[".a .b > .c + .d ~ .e"], vec![declaration("color", "red")]),
                expect_style(
                    &["#id[data-x=\"1\"]:hover::before"],
                    vec![declaration("color", "blue")],
                ),
                expect_style(&["*"], vec![declaration("margin", "0")]),
                expect_style(&["div"], vec![declaration("padding", "0")]),
            ],
        ),
    ]
}

#[test]
fn a_card_carries_keyframes_and_font_face() {
    let info = style_info(vec![
        keyframes_rule(
            "spin",
            vec![
                (
                    "from",
                    vec![one_token("opacity", token_types::NUMBER_TOKEN, "0")],
                ),
                (
                    "to",
                    vec![one_token("opacity", token_types::NUMBER_TOKEN, "1")],
                ),
            ],
        ),
        font_face_rule(vec![
            ident("font-family", "CardFont"),
            quoted_url("src", "a.woff2"),
        ]),
    ]);

    assert_eq!(
        lowerable_rules(&info, 0),
        vec![
            expect_keyframes(
                "spin",
                vec![
                    ("from", vec![declaration("opacity", "0")]),
                    ("to", vec![declaration("opacity", "1")]),
                ],
            ),
            expect_font_face(&[("font-family", "CardFont"), ("src", "url('a.woff2')"),]),
        ]
    );
    assert!(registered_style_sheet(&info).is_some());
}

#[test]
fn a_range_keyframe_selector_survives_the_bundle() {
    let info = style_info(vec![keyframes_rule(
        "reveal",
        vec![
            (
                "entry 0%",
                vec![one_token("opacity", token_types::NUMBER_TOKEN, "0")],
            ),
            (
                "entry 100%",
                vec![one_token("opacity", token_types::NUMBER_TOKEN, "1")],
            ),
        ],
    )]);

    assert_eq!(
        lowerable_rules(&info, 0),
        vec![expect_keyframes(
            "reveal",
            vec![
                ("entry 0%", vec![declaration("opacity", "0")]),
                ("entry 100%", vec![declaration("opacity", "1")]),
            ],
        )]
    );
    assert!(registered_style_sheet(&info).is_some());
}

#[test]
fn a_lynx_xml_envelope_carries_its_style_section_verbatim() {
    const STYLE: &str = "@keyframes spin{from{opacity:0}to{opacity:1}}\
                         @font-face{font-family:CardFont;src:url(a.woff2)}";
    let source = format!(
        "<!doctype lynx>\n\
         <lynx engine-version=\"4.2\">\n\
         <style>{STYLE}</style>\n\
         <script thread=\"main\">// main</script>\n\
         <script thread=\"background\">// background</script>\n\
         </lynx>\n"
    );

    let parsed = bobcat_source::xml::parse(&source).expect("the card parses");
    assert_eq!(
        parsed.style,
        Some(STYLE),
        "the style section is carried verbatim"
    );

    let url = Url::parse("bobcat-test://card/app.lynx.xml").expect("a valid URL");
    let card = PageSource::from_bytes(&url, source.as_bytes()).expect("the card decodes");
    assert_eq!(
        card.view_sources(SCREEN, DEVICE, "en-US")
            .style_sheets
            .len(),
        1,
        "the card registers its author stylesheet"
    );
}
