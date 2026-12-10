//! Exercises the interactive headless CLI end to end.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

#[test]
fn a_file_bundle_supports_debugger_style_screenshots() {
    let gpu = prime_radiant::headless("a_file_bundle_supports_debugger_style_screenshots");
    drop(gpu);

    let root = std::env::temp_dir().join(format!(
        "bobcat-cli-e2e-{}-{}",
        std::process::id(),
        NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&root).unwrap();
    let bundle_path = root.join("minimal.web.bundle");
    let screenshot_path = root.join("capture.png");
    std::fs::write(&bundle_path, minimal_bundle()).unwrap();
    let input = url::Url::from_file_path(&bundle_path)
        .expect("absolute temporary path")
        .to_string();

    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_bobcat"))
        .args([
            "-i",
            &input,
            "--headless",
            "--viewport",
            "32x24",
            "--vsync",
            "75",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start interactive bobcat");
    write!(
        child.stdin.take().expect("piped stdin"),
        "screenshot {}\npause\nset vsync 30\nshow vsync\nframe\nquit\n",
        screenshot_path.display()
    )
    .unwrap();
    let output = child
        .wait_with_output()
        .expect("wait for interactive bobcat");
    assert!(
        output.status.success(),
        "interactive bobcat failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    for expected in [
        "Frame clock paused.",
        "Headless vsync is now 30 Hz.",
        "Headless vsync is 30 Hz.",
        "Rendered one frame.",
        "Saved screenshot",
    ] {
        assert!(
            stdout.contains(expected),
            "missing `{expected}` in:\n{stdout}"
        );
    }
    let image = prime_radiant::Image::read_png(&screenshot_path).unwrap();
    assert_eq!((image.width(), image.height()), (32, 24));
    assert!(
        image
            .pixels()
            .as_chunks::<4>()
            .0
            .iter()
            .any(|&pixel| pixel != [255, 255, 255, 255]),
        "the screenshot-first command must wait for the script's non-white frame"
    );

    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn author_css_from_the_style_info_section_renders() {
    let gpu = prime_radiant::headless("author_css_from_the_style_info_section_renders");
    drop(gpu);

    let root = std::env::temp_dir().join(format!(
        "bobcat-cli-e2e-{}-{}",
        std::process::id(),
        NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&root).unwrap();
    let bundle_path = root.join("styled.web.bundle");
    let screenshot_path = root.join("styled.png");
    std::fs::write(&bundle_path, styled_bundle()).unwrap();
    let input = url::Url::from_file_path(&bundle_path)
        .expect("absolute temporary path")
        .to_string();

    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_bobcat"))
        .args(["-i", &input, "--headless", "--viewport", "32x24"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start interactive bobcat");
    write!(
        child.stdin.take().expect("piped stdin"),
        "screenshot {}\nquit\n",
        screenshot_path.display()
    )
    .unwrap();
    let output = child
        .wait_with_output()
        .expect("wait for interactive bobcat");
    assert!(
        output.status.success(),
        "interactive bobcat failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let image = prime_radiant::Image::read_png(&screenshot_path).unwrap();
    assert_eq!((image.width(), image.height()), (32, 24));
    let red = image
        .pixels()
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|&&pixel| pixel == [255, 0, 0, 255])
        .count();
    assert_eq!(
        red,
        16 * 12,
        "the 16x12 box sized and coloured by the bundle's author CSS must be painted"
    );

    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn author_css_from_raw_lynx_xml_renders() {
    let gpu = prime_radiant::headless("author_css_from_raw_lynx_xml_renders");
    drop(gpu);

    let root = std::env::temp_dir().join(format!(
        "bobcat-cli-e2e-{}-{}",
        std::process::id(),
        NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&root).unwrap();
    let xml_path = root.join("styled.lynx.xml");
    let screenshot_path = root.join("xml-styled.png");
    std::fs::write(&xml_path, styled_lynx_xml()).unwrap();
    let input = url::Url::from_file_path(&xml_path)
        .expect("absolute temporary path")
        .to_string();

    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_bobcat"))
        .args(["-i", &input, "--headless", "--viewport", "32x24"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start interactive bobcat");
    write!(
        child.stdin.take().expect("piped stdin"),
        "screenshot {}\nquit\n",
        screenshot_path.display()
    )
    .unwrap();
    let output = child
        .wait_with_output()
        .expect("wait for interactive bobcat");
    assert!(
        output.status.success(),
        "interactive bobcat failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let image = prime_radiant::Image::read_png(&screenshot_path).unwrap();
    assert_eq!((image.width(), image.height()), (32, 24));
    let red = image
        .pixels()
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|&&pixel| pixel == [255, 0, 0, 255])
        .count();
    assert_eq!(
        red,
        16 * 12,
        "the 16x12 box sized and coloured by raw XML CSS must be painted"
    );

    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn the_editing_commands_type_compose_and_commit_into_a_host() {
    let gpu = prime_radiant::headless("the_editing_commands_type_compose_and_commit_into_a_host");
    drop(gpu);

    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("editable.lynx.xml");
    let input = url::Url::from_file_path(&fixture)
        .expect("absolute fixture path")
        .to_string();
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_bobcat"))
        .args(["-i", &input, "--headless", "--viewport", "320x80"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start interactive bobcat");
    write!(
        child.stdin.take().expect("piped stdin"),
        "frame\ntap 40 30\nframe\nshow text-input\nkey a a\nkey b b\ncompose x 1 1\nframe\n\
         show text-input\ncommit y\nframe\nshow text-input\nquit\n"
    )
    .unwrap();
    let output = child
        .wait_with_output()
        .expect("wait for interactive bobcat");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "interactive bobcat failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let states: Vec<&str> = stdout
        .lines()
        .filter_map(|line| line.split_once("text-input: ").map(|(_, state)| state))
        .collect();
    assert_eq!(states.len(), 3, "three states in:\n{stdout}");
    assert!(
        states[0].starts_with(r#"value="" selection=0..0 composition=none"#),
        "the tap focused the empty host: {stdout}"
    );
    assert!(
        states[1].starts_with(r#"value="abx" selection=3..3 composition=2..3"#),
        "the keys typed ab and the composition x follows: {stdout}"
    );
    assert!(
        states[2].starts_with(r#"value="aby" selection=3..3 composition=none"#),
        "the commit replaced the composition: {stdout}"
    );
    let events: Vec<&str> = stderr
        .lines()
        .filter_map(|line| line.split_once("editing: ").map(|(_, event)| event))
        .collect();
    assert_eq!(
        events,
        [
            "focus",
            r#"keydown "a""#,
            r#"beforeinput insertText "a""#,
            r#"input insertText "a""#,
            r#"keydown "b""#,
            r#"beforeinput insertText "b""#,
            r#"input insertText "b""#,
            r#"compositionstart """#,
            r#"beforeinput insertCompositionText "x""#,
            r#"compositionupdate "x""#,
            r#"input insertCompositionText "x""#,
            r#"beforeinput insertCompositionText "y""#,
            r#"compositionupdate "y""#,
            r#"input insertCompositionText "y""#,
            r#"compositionend "y""#,
        ],
        "stderr:\n{stderr}"
    );
}

#[test]
fn the_measurement_commands_time_frames_and_turn_the_wheel() {
    let gpu = prime_radiant::headless("the_measurement_commands_time_frames_and_turn_the_wheel");
    drop(gpu);

    let root = std::env::temp_dir().join(format!(
        "bobcat-cli-e2e-{}-{}",
        std::process::id(),
        NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&root).unwrap();
    let xml_path = root.join("measured.lynx.xml");
    std::fs::write(&xml_path, styled_lynx_xml()).unwrap();
    let input = url::Url::from_file_path(&xml_path)
        .expect("absolute temporary path")
        .to_string();

    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_bobcat"))
        .args(["-i", &input, "--headless", "--viewport", "32x24"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start interactive bobcat");
    write!(
        child.stdin.take().expect("piped stdin"),
        "frames 3\nwheel 16 12 0 10\nframe\nshow memory steady\nshow memory a=b\nframes 0\nquit\n"
    )
    .unwrap();
    let output = child
        .wait_with_output()
        .expect("wait for interactive bobcat");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "interactive bobcat failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let frames: Vec<&str> = stdout
        .lines()
        .filter(|line| line.starts_with("frames "))
        .collect();
    assert_eq!(frames.len(), 1, "one frames line in:\n{stdout}");
    let fields: Vec<(&str, u128)> = frames[0]
        .split_whitespace()
        .skip(1)
        .map(|field| {
            let (key, value) = field.split_once('=').expect("key=value field");
            (key, value.parse().expect("integer value"))
        })
        .collect();
    let keys: Vec<&str> = fields.iter().map(|(key, _)| *key).collect();
    assert_eq!(
        keys,
        [
            "count",
            "draw_us_median",
            "draw_us_min",
            "draw_us_max",
            "turn_us_median",
            "turn_us_min",
            "turn_us_max",
        ]
    );
    assert_eq!(fields[0].1, 3);
    assert!(fields[2].1 <= fields[1].1 && fields[1].1 <= fields[3].1);
    assert!(fields[5].1 <= fields[4].1 && fields[4].1 <= fields[6].1);
    assert!(fields[3].1 <= fields[6].1, "a draw is part of its turn");
    assert!(
        stdout.contains("Rendered one frame."),
        "the frame after the wheel turn: {stdout}"
    );
    assert_eq!(
        stdout
            .lines()
            .filter(|line| line.starts_with("memory: this binary has no memory probe"))
            .count(),
        1,
        "the probe-less reading in:\n{stdout}"
    );
    assert!(
        stderr.contains("usage: show memory [LABEL]") && stderr.contains("usage: frames N"),
        "the invalid label and count are refused: {stderr}"
    );

    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn show_accessibility_prints_the_tree_and_an_action_changes_it() {
    let gpu =
        prime_radiant::headless("show_accessibility_prints_the_tree_and_an_action_changes_it");
    drop(gpu);

    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("accessible.lynx.xml");
    let input = url::Url::from_file_path(&fixture)
        .expect("absolute fixture path")
        .to_string();
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_bobcat"))
        .args(["-i", &input, "--headless", "--viewport", "320x400"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start interactive bobcat");
    let mut stdin = child.stdin.take().expect("piped stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
    writeln!(stdin, "show accessibility").unwrap();
    let first = read_accessibility(&mut stdout);
    assert_eq!(
        first
            .iter()
            .map(|(_, line)| line.as_str())
            .collect::<Vec<_>>(),
        [
            "Document at 0,0 320x400",
            "  Label value=\"Hello\" at 0,0 320x20",
            "  Label value=\"World\" at 0,20 320x20",
            "  Image label=\"Logo\" at 0,40 32x32",
            "  Button label=\"Send\" at 0,72 120x32",
            "  Group label=\"Tap me\" actions=click at 0,104 200x32",
            "  ScrollView at 0,136 200x60",
            "    Label value=\"Item 0\" actions=scroll-into-view at 0,136 44x40",
            "    Label value=\"Item 1\" actions=scroll-into-view at 0,176 44x40",
            "    Label value=\"Item 2\" actions=scroll-into-view at 0,216 44x40",
            "  TextInput value=\"\" actions=focus at 0,202 200x16",
            "  Label value=\"Name\" at 0,202 200x16",
        ],
    );
    let (tappable, _) = first
        .iter()
        .find(|(_, line)| line.contains("label=\"Tap me\""))
        .expect("the tappable view");
    writeln!(stdin, "accessibility click {tappable}").unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        writeln!(stdin, "show accessibility").unwrap();
        let tree = read_accessibility(&mut stdout);
        if tree
            .iter()
            .any(|(_, line)| line == "  Group label=\"Tapped\" actions=click at 0,104 200x32")
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the tap listener did not relabel the view: {tree:#?}"
        );
    }
    writeln!(stdin, "quit").unwrap();
    drop(stdin);
    let mut rest = String::new();
    stdout.read_to_string(&mut rest).unwrap();
    let status = child.wait().expect("wait for interactive bobcat");
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .expect("piped stderr")
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(status.success(), "interactive bobcat failed:\n{stderr}");
}

fn read_accessibility(stdout: &mut impl BufRead) -> Vec<(u64, String)> {
    let mut line = String::new();
    let count = loop {
        line.clear();
        assert_ne!(
            stdout.read_line(&mut line).unwrap(),
            0,
            "bobcat ended early"
        );
        if let Some(count) = line
            .trim_end()
            .strip_prefix("accessibility: ")
            .and_then(|rest| rest.strip_suffix(" nodes"))
        {
            break count.parse::<usize>().expect("a node count");
        }
    };
    (0..count)
        .map(|_| {
            line.clear();
            assert_ne!(
                stdout.read_line(&mut line).unwrap(),
                0,
                "bobcat ended early"
            );
            let line = line.trim_end();
            let indent = line.len() - line.trim_start().len();
            let (id, rest) = line
                .trim_start()
                .split_once(' ')
                .expect("an id before the role");
            (
                id.parse().expect("a numeric node id"),
                format!("{:indent$}{rest}", ""),
            )
        })
        .collect()
}

fn styled_lynx_xml() -> String {
    concat!(
        "\u{feff}\n",
        "<lynx engine-version=\"4.2\">\n",
        "<style><![CDATA[\n",
        "page { display: linear; }\n",
        ".xml-styled { width: 16px; height: 12px; background-color: #ff0000; }\n",
        "]]></style>\n",
        "<script thread=\"main\"><![CDATA[\n",
        "lynx.getEngine().addEventListener('__RenderPage', function renderPage() {\n",
        "  const page = __CreatePage('card', 0);\n",
        "  const view = __CreateView(0);\n",
        "  __SetClasses(view, 'xml-styled');\n",
        "  __AppendElement(page, view);\n",
        "});\n",
        "]]></script>\n",
        "<script thread=\"background\"><![CDATA[]]></script>\n",
        "</lynx>\n",
    )
    .to_owned()
}

fn styled_bundle() -> Vec<u8> {
    use bobcat_source::web::style_info::{
        CssProperty, CssPropertyId, DeclarationBlock, ParsedDeclaration, Rule, RuleKind,
        RulePrelude, Selector, SimpleSelector, SimpleSelectorKind, StyleInfo, StyleSheet,
        ValueToken, token_types,
    };

    let declaration = |id: CssPropertyId, token_type: u8, value: &str| ParsedDeclaration {
        property: CssProperty {
            id,
            unknown_name: None,
        },
        value_tokens: vec![ValueToken {
            token_type,
            value: value.to_owned(),
        }],
        is_important: false,
    };
    let style_info = StyleInfo {
        css_id_to_style_sheet: std::collections::HashMap::from([(
            0,
            StyleSheet {
                imports: vec![],
                rules: vec![Rule {
                    kind: RuleKind::Style,
                    prelude: RulePrelude {
                        selectors: vec![Selector {
                            components: vec![SimpleSelector {
                                kind: SimpleSelectorKind::Class,
                                value: "styled".to_owned(),
                            }],
                        }],
                    },
                    declaration_block: DeclarationBlock {
                        declarations: vec![
                            declaration(CssPropertyId::Width, token_types::DIMENSION_TOKEN, "16px"),
                            declaration(
                                CssPropertyId::Height,
                                token_types::DIMENSION_TOKEN,
                                "12px",
                            ),
                            declaration(
                                CssPropertyId::BackgroundColor,
                                token_types::HASH_TOKEN,
                                "#ff0000",
                            ),
                        ],
                    },
                    children: vec![],
                }],
            },
        )]),
        style_text_size_hint: 0,
    };
    let style_info = rkyv::to_bytes::<_, 1024>(&style_info).expect("serialize StyleInfo");

    let script = r"
        globalThis.renderPage = function renderPage() {
            const page = __CreatePage('card', 0);
            const view = __CreateView(0);
            __SetClasses(view, 'styled');
            __AppendElement(page, view);
        };
    ";
    let mut bytes = bundle_header();
    push_lepus_section(&mut bytes, script);
    push_section(
        &mut bytes,
        bobcat_source::web::SectionLabel::StyleInfo as u32,
        &style_info,
    );
    bytes
}

fn bundle_header() -> Vec<u8> {
    let config = r#"{
        "defaultDisplayLinear": "true",
        "defaultOverflowVisible": "true",
        "enableCSSSelector": "true"
    }"#;
    let mut bytes = Vec::new();
    push_u32(&mut bytes, bobcat_source::web::MAGIC_0);
    push_u32(&mut bytes, bobcat_source::web::MAGIC_1);
    push_u32(&mut bytes, 1);
    let config: Vec<u8> = config.encode_utf16().flat_map(u16::to_le_bytes).collect();
    push_section(
        &mut bytes,
        bobcat_source::web::SectionLabel::Configurations as u32,
        &config,
    );
    bytes
}

fn push_lepus_section(bytes: &mut Vec<u8>, script: &str) {
    let mut lepus = Vec::new();
    push_u32(&mut lepus, 1);
    push_string(&mut lepus, "root");
    push_string(&mut lepus, script);
    push_section(
        bytes,
        bobcat_source::web::SectionLabel::LepusCode as u32,
        &lepus,
    );
}

fn minimal_bundle() -> Vec<u8> {
    let config = r#"{
        "defaultDisplayLinear": "true",
        "defaultOverflowVisible": "true",
        "enableCSSSelector": "true"
    }"#;
    let script = r"
        const deadline = Date.now() + 200;
        while (Date.now() < deadline) {}
        globalThis.renderPage = function renderPage() {
            const page = __CreatePage('card', 0);
            const view = __CreateView(0);
            __SetInlineStyles(
                view,
                'width:32px;height:24px;background-color:#ff0000'
            );
            __AppendElement(page, view);
        };
    ";

    let mut bytes = Vec::new();
    push_u32(&mut bytes, bobcat_source::web::MAGIC_0);
    push_u32(&mut bytes, bobcat_source::web::MAGIC_1);
    push_u32(&mut bytes, 1);

    let config: Vec<u8> = config.encode_utf16().flat_map(u16::to_le_bytes).collect();
    push_section(
        &mut bytes,
        bobcat_source::web::SectionLabel::Configurations as u32,
        &config,
    );

    let mut lepus = Vec::new();
    push_u32(&mut lepus, 1);
    push_string(&mut lepus, "root");
    push_string(&mut lepus, script);
    push_section(
        &mut bytes,
        bobcat_source::web::SectionLabel::LepusCode as u32,
        &lepus,
    );
    bytes
}

fn push_section(bytes: &mut Vec<u8>, label: u32, content: &[u8]) {
    push_u32(bytes, label);
    push_u32(
        bytes,
        u32::try_from(content.len()).expect("tiny test section"),
    );
    bytes.extend_from_slice(content);
}

fn push_string(bytes: &mut Vec<u8>, value: &str) {
    push_u32(bytes, u32::try_from(value.len()).expect("tiny test string"));
    bytes.extend_from_slice(value.as_bytes());
}

fn push_u32(bytes: &mut Vec<u8>, value: u32) {
    bytes.extend_from_slice(&value.to_le_bytes());
}
