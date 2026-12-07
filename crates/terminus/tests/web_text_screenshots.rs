//! Golden screenshots for the `lynx-stack` text cases whose own oracle was a
//! picture.
//!
//! The metric replicas of those cases assert advances, frames and sampled
//! pixels, which is the right oracle for layout and says nothing about what
//! the paragraph looks like. This file restores the originals' visual oracle
//! for the cases whose claim is visual; every test names the metric sibling
//! it doubles and makes no claim not already made there. The reference is
//! web-core, not native Lynx (`AGENTS.md`'s compatibility target).
//!
//! `crates/terminus` holds no Lynx element vocabulary and no UA sheet, so a
//! `<text>` is spelled with `support/html.rs`'s `text-block` class and a
//! stacking container says `display: flex; flex-direction: column`. Fixtures
//! shape vendored Roboto, because a golden exists to be looked at and a host
//! face could not have a committed golden; widths are chosen so each line
//! still fits. The one case whose subject is where a cut falls shapes Ahem,
//! so a reviewer can count em squares. The fixture importer drops
//! whitespace-only text nodes, so a space a fixture relies on is written
//! inside the preceding run.
//!
//! A golden is committed only where the frame is right. A case whose whole
//! frame is wrong today gets no test here at all: an `#[ignore]`d screenshot
//! test would be self-healing, because `assert_golden` writes a missing PNG
//! and fails only on that first run, so the second run would pass against a
//! golden of the defect. Those claims are carried by `#[ignore]`d metric
//! siblings; add the golden here when they close.

#[path = "support/html.rs"]
mod html;
mod paint_common;
#[path = "support/screenshot.rs"]
mod screenshot;

use prime_radiant::Image;

const RAW_TEXT_SHEET: &str =
    ".raw-text { display: contents; white-space-collapse: preserve-breaks; }";

fn assert_web_text_golden(case: &str, actual: &Image) {
    screenshot::assert_golden(&["web-text", case], actual);
}

fn capture_with_sheet(
    test: &str,
    css: &str,
    origin: terminus::link::StylesheetOrigin,
    font: &'static [u8],
    fragment: &str,
    width: f32,
    height: f32,
) -> Image {
    let mut doc = html::parse(fragment, width, height);
    doc.dom.add_stylesheet(css, origin);
    assert_eq!(
        doc.dom
            .register_fonts(terminus::link::FontBlob::from_static(font)),
        1,
        "the vendored fixture face must register exactly one face"
    );
    screenshot::capture_prebuilt_document(test, &mut doc.dom, &terminus::link::NoImages)
}

fn capture_with_ua_css(test: &str, ua_css: &str, fragment: &str, width: f32, height: f32) -> Image {
    capture_with_sheet(
        test,
        ua_css,
        terminus::link::StylesheetOrigin::UserAgent,
        screenshot::ROBOTO,
        fragment,
        width,
        height,
    )
}

fn capture_ahem_with_ua_css(
    test: &str,
    ua_css: &str,
    fragment: &str,
    width: f32,
    height: f32,
) -> Image {
    capture_with_sheet(
        test,
        ua_css,
        terminus::link::StylesheetOrigin::UserAgent,
        screenshot::AHEM,
        fragment,
        width,
        height,
    )
}

fn capture_with_author_css(
    test: &str,
    author_css: &str,
    fragment: &str,
    width: f32,
    height: f32,
) -> Image {
    capture_with_sheet(
        test,
        author_css,
        terminus::link::StylesheetOrigin::Author,
        screenshot::ROBOTO,
        fragment,
        width,
        height,
    )
}

#[test]
fn a_nested_run_wears_its_own_colour_on_the_parent_s_line() {
    const FRAGMENT: &str = r#"
<div style="display: flex; width: 400px; height: 70px; padding: 10px; box-sizing: border-box; background-color: white; font-family: Roboto">
  <div class="text-block" style="width: 380px; font-size: 24px; font-weight: bold">I am bold <span class="text-block" style="font-size: 24px; color: red">and red</span></div>
</div>
"#;
    let actual = screenshot::capture(
        "a_nested_run_wears_its_own_colour_on_the_parent_s_line",
        FRAGMENT,
        400.0,
        70.0,
    );
    assert_web_text_golden("inline-text", &actual);
}

#[test]
fn adjacent_runs_written_without_whitespace_draw_one_unbroken_word() {
    const FRAGMENT: &str = r#"
<div style="display: flex; width: 360px; height: 60px; padding: 10px; box-sizing: border-box; background-color: white; font-family: Roboto">
  <div class="text-block" style="width: 340px; font-size: 28px">helloworld<span class="text-block">lynxweb</span>hello</div>
</div>
"#;
    let actual = screenshot::capture(
        "adjacent_runs_written_without_whitespace_draw_one_unbroken_word",
        FRAGMENT,
        360.0,
        60.0,
    );
    assert_web_text_golden("text-inline-no-whitespace", &actual);
}

#[test]
fn a_small_and_a_large_run_stand_on_one_baseline() {
    const FRAGMENT: &str = r#"
<div style="display: flex; flex-direction: column; width: 400px; height: 220px; padding: 10px; box-sizing: border-box; background-color: white; font-family: Roboto">
  <div style="display: flex; flex-direction: column">
    <div class="text-block" style="font-size: 20px">hello world</div>
    <div class="text-block" style="font-size: 30px">111</div>
  </div>
  <div style="display: flex; flex-direction: row">
    <div class="text-block" style="font-size: 20px">hello world</div>
    <div class="text-block" style="font-size: 30px">111</div>
  </div>
  <div style="display: flex; flex-direction: column">
    <div class="text-block" style="width: 380px">
      <span class="text-block" style="font-size: 20px">hello world </span>
      <span class="text-block" style="font-size: 30px">111</span>
    </div>
  </div>
  <div style="display: flex; flex-direction: column">
    <div class="text-block" style="width: 380px">
      <span class="text-block" style="font-size: 20px">hello world </span>
      <span class="text-block" style="font-size: 30px">111</span>
    </div>
  </div>
</div>
"#;
    let actual = screenshot::capture(
        "a_small_and_a_large_run_stand_on_one_baseline",
        FRAGMENT,
        400.0,
        220.0,
    );
    assert_web_text_golden("text-baseline-alignment", &actual);
}

#[test]
fn a_view_child_of_a_text_is_drawn_as_an_atomic_box() {
    const FRAGMENT: &str = r#"
<div style="display: flex; width: 240px; height: 220px; padding: 10px; box-sizing: border-box; background-color: white; font-family: Roboto">
  <div class="text-block" style="width: 220px">
    <div style="display: flex; flex-direction: column; width: 200px; height: 200px; background-color: green">
      <div style="display: flex; width: 50px; height: 20px; background-color: yellow; border: 1px solid red"></div>
      <div style="display: flex; width: 50px; height: 20px; background-color: yellow; border: 1px solid red"></div>
      <div style="display: flex; width: 50px; height: 20px; background-color: yellow; border: 1px solid red"></div>
    </div>
  </div>
</div>
"#;
    let actual = screenshot::capture(
        "a_view_child_of_a_text_is_drawn_as_an_atomic_box",
        FRAGMENT,
        240.0,
        220.0,
    );
    assert_web_text_golden("view-in-text", &actual);
}

#[test]
fn a_flex_view_atom_is_drawn_after_the_run_on_the_same_line() {
    const FRAGMENT: &str = r#"
<div style="display: flex; width: 420px; height: 70px; padding: 10px; box-sizing: border-box; background-color: white; font-family: Roboto">
  <div class="text-block" style="width: 400px; font-size: 20px">this is text <span style="display: flex; flex-direction: row">
      <span style="display: flex; width: 50px; height: 20px; border: 1px solid red; margin: 2px; background-color: yellow"></span>
      <span style="display: flex; width: 50px; height: 20px; border: 1px solid red; margin: 2px; background-color: yellow"></span>
      <span style="display: flex; width: 50px; height: 20px; border: 1px solid red; margin: 2px; background-color: yellow"></span>
    </span></div>
</div>
"#;
    let actual = screenshot::capture(
        "a_flex_view_atom_is_drawn_after_the_run_on_the_same_line",
        FRAGMENT,
        420.0,
        70.0,
    );
    assert_web_text_golden("view-flex-in-text", &actual);
}

#[test]
fn a_padded_rounded_view_atom_draws_its_border_and_its_inner_ramp() {
    const FRAGMENT: &str = r#"
<div style="display: flex; width: 640px; height: 90px; padding: 10px; box-sizing: border-box; background-color: white; font-family: Roboto">
  <div class="text-block" style="width: 620px; font-size: 20px">hello world<span style="display: flex; padding: 10px; border: 1px solid red; border-radius: 20px"><span class="text-block" style="font-size: 30px; color: linear-gradient(green, yellow)">sub text</span></span>other text content</div>
</div>
"#;
    let actual = screenshot::capture(
        "a_padded_rounded_view_atom_draws_its_border_and_its_inner_ramp",
        FRAGMENT,
        640.0,
        90.0,
    );
    assert_web_text_golden("nest-view", &actual);
}

#[test]
fn a_literal_newline_breaks_the_line_where_it_is_written() {
    const FRAGMENT: &str = r#"
<div style="display: flex; flex-direction: column; width: 360px; height: 130px; padding: 10px; gap: 8px; box-sizing: border-box; background-color: white; font-family: Roboto; font-size: 28px">
  <div class="text-block" style="width: 340px"><span class="raw-text">hello
world!</span></div>
  <div class="text-block" style="width: 340px"><span class="raw-text">hello world!</span></div>
</div>
"#;
    let actual = capture_with_ua_css(
        "a_literal_newline_breaks_the_line_where_it_is_written",
        RAW_TEXT_SHEET,
        FRAGMENT,
        360.0,
        130.0,
    );
    assert_web_text_golden("with-new-line", &actual);
}

#[test]
fn the_later_class_rule_s_gradient_and_size_reach_the_ink() {
    const AUTHOR_CSS: &str = ".a { color: red; font-size: 16px }\n\
                              .b { color: linear-gradient(green, #ff0); font-size: 80px }";
    const FRAGMENT: &str = r#"
<div style="display: flex; width: 440px; height: 140px; padding: 10px; box-sizing: border-box; background-color: white; font-family: Roboto">
  <div class="text-block a b" style="display: flex; width: 420px">hello lynx</div>
</div>
"#;
    let actual = capture_with_author_css(
        "the_later_class_rule_s_gradient_and_size_reach_the_ink",
        AUTHOR_CSS,
        FRAGMENT,
        440.0,
        140.0,
    );
    assert_web_text_golden("color", &actual);
}

#[test]
fn a_gradient_color_runs_down_real_letterforms() {
    const FRAGMENT: &str = r#"
<div style="display: flex; width: 400px; height: 110px; padding: 10px; box-sizing: border-box; background-color: white; font-family: Roboto">
  <div class="text-block" style="width: 380px; font-size: 80px; color: linear-gradient(green, yellow)">sub text</div>
</div>
"#;
    let actual = screenshot::capture(
        "a_gradient_color_runs_down_real_letterforms",
        FRAGMENT,
        400.0,
        110.0,
    );
    assert_web_text_golden("text-with-linear-gradient", &actual);
}

#[test]
fn a_block_s_gradient_reaches_the_run_that_inherits_it() {
    const FRAGMENT: &str = r#"
<div style="display: flex; flex-direction: column; width: 400px; height: 140px; padding: 10px; gap: 10px; box-sizing: border-box; background-color: white; font-family: Roboto; font-size: 48px">
  <div class="text-block" style="width: 380px; color: linear-gradient(green, yellow)">gradient block</div>
  <div class="text-block" style="width: 380px; color: linear-gradient(green, yellow)"><span class="text-block">inherited run</span></div>
</div>
"#;
    let actual = screenshot::capture(
        "a_block_s_gradient_reaches_the_run_that_inherits_it",
        FRAGMENT,
        400.0,
        140.0,
    );
    assert_web_text_golden("linear-gradient-color", &actual);
}

const TRUNCATION_SHEET: &str = r#"
@property --lynx-text-maxline { syntax: "<integer>"; inherits: false; initial-value: 0; }
@property --lynx-inline-truncation { syntax: "<integer>"; inherits: false; initial-value: 0; }
:not(.text-block) > inline-truncation { display: none; }
.text-block > inline-truncation { --lynx-inline-truncation: 1; }
"#;

#[test]
fn a_custom_truncation_marker_is_laid_in_at_the_clamp_in_its_own_colour() {
    const FRAGMENT: &str = r#"
<div style="display: flex; flex-direction: column; width: 200px; height: 100px; padding: 10px; gap: 10px; box-sizing: border-box; background-color: white; font-family: Ahem; font-size: 20px; line-height: 20px; color: black">
  <div class="text-block" style="width: 100px; word-break: break-all; --lynx-text-maxline: 2">HHHHHHHHHHHHHHHHHHHHHHHHHHHHHH<inline-truncation style="color: red">H</inline-truncation></div>
  <div class="text-block" style="width: 100px; word-break: break-all">HHHHH<inline-truncation style="color: red">H</inline-truncation></div>
</div>
"#;
    let actual = capture_ahem_with_ua_css(
        "a_custom_truncation_marker_is_laid_in_at_the_clamp_in_its_own_colour",
        TRUNCATION_SHEET,
        FRAGMENT,
        200.0,
        100.0,
    );
    assert_web_text_golden("text-maxline-with-custom-truncation", &actual);
}

#[test]
fn a_nested_scope_paints_a_background_behind_its_own_line_fragments() {
    const FRAGMENT: &str = r#"
<div style="display: flex; flex-direction: column; gap: 16px; width: 400px; height: 200px; padding: 10px; box-sizing: border-box; background-color: white; font-family: Roboto">
  <div class="text-block" style="width: 380px; font-size: 24px; line-height: 40px; font-weight: bold">I am bold <span class="text-block" style="color: red; background-color: #ffe08a">and red</span> again</div>
  <div class="text-block" style="width: 200px; font-size: 24px; line-height: 36px">go <span class="text-block" style="background-image: linear-gradient(90deg, #4a90e2, #e94e77); border-radius: 6px; color: white">over two whole lines of it</span> now</div>
</div>
"#;
    let actual = screenshot::capture(
        "a_nested_scope_paints_a_background_behind_its_own_line_fragments",
        FRAGMENT,
        400.0,
        200.0,
    );
    assert_web_text_golden("inline-text-background", &actual);
}
