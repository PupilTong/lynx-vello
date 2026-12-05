//! Decode benchmarks over the compiled fixture sources, tracked by
//! `CodSpeed` (walltime mode on the macOS CI runner).
//!
//! - `page_source_*` time `PageSource::from_bytes`, which decodes a whole container: for a web
//!   bundle it calls `ContainerSources::from_bytes`, the same decode a deferred web page runs later
//!   (`register_web_page` in `src/page.rs`), and that is `ContainerSources::from_web_bundle`, which
//!   lowers the archived `StyleInfo` in place, with no owned template.
//! - `defer_*` time `PageSource::defer`, which scans a web bundle's sections, reads its page config
//!   and keeps the bytes for a later decode.
//! - `selectors_to_css` times `Selector::to_css_string` on the owned selectors of a decoded
//!   `StyleInfo`. Its one product caller is the native `.lynx.bundle` path:
//!   `ContainerSources::from_bytes` and `from_native_bundle` decode through `native::decode`, whose
//!   selector conversion serializes a pseudo-class's nested selector list with it (`format_pseudo`
//!   in `src/native/style.rs`). The owned template the benchmark reads is built by
//!   `bobcat_source::web::decode` outside the timed region; no product path calls that function.
//!
//! One reported value is a batch of `BATCH_SIZE` (256) calls. In `page_source_*`
//! and `defer_*` the results of all 256 calls are kept in one vector until the
//! timed call returns, so a peak-memory value is that of 256 results, not of
//! one. `selectors_to_css` keeps only the summed length.

use divan::black_box;
use divan::counter::ItemsCount;

fn main() {
    divan::main();
}

#[path = "../../../packages/reactlynx-test-fixtures/fixtures.rs"]
mod fixtures;

const BATCH_SIZE: usize = 256;

fn bench_page_source(bencher: divan::Bencher<'_, '_>, bytes: &'static [u8]) {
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
