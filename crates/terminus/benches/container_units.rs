//! css-contain-3 container-unit benchmarks: what `cqw`/`cqh` over a
//! `container-type` query container cost inside one `Document::layout` call.
//!
//! A query container's content box is a cascade input only layout can
//! produce, so a reader is cascaded, laid out, and possibly re-cascaded and
//! laid out again. The machinery is gated on a document bit set when a style
//! resolved a container unit, so a page with containers and no `cqw`/`cqh`
//! should pay only that test; the `px` cases measure that baseline.
//!
//! Every case lays out the same page shape, so an `args` value names only
//! where the containers and the units are, never how many elements there are;
//! throughput is per element under a container. The `mixed` cases, with one
//! reader per group, are the ones that separate re-cascading a resized
//! container's whole subtree from re-cascading only its readers: in the
//! all-`cqw` shapes every element is a reader, so both strategies mark the
//! same set. `vw_leaves` carries no containers, so it is a reference for the
//! viewport-unit path and not a unit-for-unit comparison with the `px` case.
//!
//! What remains of the gap between `cqw` and `px` on first layout is the
//! cascade a reader pays twice, once against the viewport fallback and once
//! against its container, which only leaving a container's subtree out of the
//! first flush could remove.

use divan::black_box;
use divan::counter::ItemsCount;
use euclid::{Scale, Size2D};
use stylo::device::servo::FontMetricsProvider;
use stylo::font_metrics::FontMetrics;
use stylo::media_queries::MediaType;
use stylo::properties::ComputedValues;
use stylo::properties::style_structs::Font;
use stylo::queries::values::PrefersColorScheme;
use stylo::servo::media_features::PointerCapabilities;
use stylo::values::computed::font::GenericFontFamily;
use stylo::values::computed::{CSSPixelLength, Length};
use stylo::values::specified::font::{FONT_MEDIUM_PX, QueryFontMetricsFlags};
use stylo_traits::{CSSPixel, DevicePixel};
use terminus::link::{Document, NodeId, StylesheetOrigin};

const GROUPS: usize = 30;
const LEAVES_PER_GROUP: usize = 100;

const LEAVES: usize = GROUPS * LEAVES_PER_GROUP;

const VIEWPORT_WIDTH: f32 = 400.0;
const VIEWPORT_HEIGHT: f32 = 600.0;

const RESIZED_VIEWPORT_WIDTH: f32 = 380.0;

const RESIZED_CONTAINER: &str = "width: 250px";

#[derive(Debug)]
struct BenchFontMetricsProvider;

impl FontMetricsProvider for BenchFontMetricsProvider {
    fn query_font_metrics(
        &self,
        _vertical: bool,
        _font: &Font,
        base_size: CSSPixelLength,
        _flags: QueryFontMetricsFlags,
    ) -> FontMetrics {
        FontMetrics {
            ascent: Length::new(base_size.px()),
            ..FontMetrics::default()
        }
    }

    fn base_size_for_generic(&self, _generic: GenericFontFamily) -> Length {
        Length::new(FONT_MEDIUM_PX)
    }
}

fn device() -> terminus::link::Device {
    terminus::link::standards_device(
        MediaType::screen(),
        Size2D::<f32, CSSPixel>::new(VIEWPORT_WIDTH, VIEWPORT_HEIGHT),
        Size2D::<f32, CSSPixel>::new(VIEWPORT_WIDTH, VIEWPORT_HEIGHT),
        Scale::<f32, CSSPixel, DevicePixel>::new(1.0),
        Box::new(BenchFontMetricsProvider),
        ComputedValues::initial_values_with_font_override(Font::initial_values()),
        PrefersColorScheme::Light,
        PointerCapabilities::empty(),
        PointerCapabilities::empty(),
    )
}

const PX_LEAVES_IN_CONTAINERS: &str = "
page { display: flex; flex-direction: column; width: 400px; height: 600px; }
.group { display: flex; flex-direction: column; container-type: size; width: 300px; }
.leaf { display: flex; height: 2px; width: 10px; }
";

const CQW_LEAVES_IN_CONTAINERS: &str = "
page { display: flex; flex-direction: column; width: 400px; height: 600px; }
.group { display: flex; flex-direction: column; container-type: size; width: 300px; }
.leaf { display: flex; height: 2px; width: 10cqw; }
";

const CQW_LEAVES_ROOT_CONTAINER: &str = "
page { display: flex; flex-direction: column; container-type: size;
       width: 400px; height: 600px; }
.group { display: flex; flex-direction: column; width: 300px; }
.leaf { display: flex; height: 2px; width: 10cqw; }
";

const MIXED_LEAVES_IN_CONTAINERS: &str = "
page { display: flex; flex-direction: column; width: 400px; height: 600px; }
.group { display: flex; flex-direction: column; container-type: size; width: 300px; }
.leaf { display: flex; height: 2px; width: 10px; }
.reader { display: flex; height: 2px; width: 10cqw; }
";

const VW_LEAVES: &str = "
page { display: flex; flex-direction: column; width: 400px; height: 600px; }
.group { display: flex; flex-direction: column; width: 300px; }
.leaf { display: flex; height: 2px; width: 10vw; }
";

const FIRST_LAYOUT_SHAPES: [&str; 5] = [
    "px_leaves_in_containers",
    "cqw_leaves_in_containers",
    "mixed_leaves_in_containers",
    "cqw_leaves_root_container",
    "vw_leaves",
];

const RESIZE_SHAPES: [&str; 3] = ["px_leaves", "cqw_leaves", "mixed_leaves"];

fn shape_css(shape: &str) -> &'static str {
    match shape {
        "px_leaves_in_containers" | "px_leaves" => PX_LEAVES_IN_CONTAINERS,
        "cqw_leaves_in_containers" | "cqw_leaves" => CQW_LEAVES_IN_CONTAINERS,
        "mixed_leaves_in_containers" | "mixed_leaves" => MIXED_LEAVES_IN_CONTAINERS,
        "cqw_leaves_root_container" => CQW_LEAVES_ROOT_CONTAINER,
        "vw_leaves" => VW_LEAVES,
        other => panic!("no page shape named {other}"),
    }
}

fn has_reader_leaf(shape: &str) -> bool {
    shape.starts_with("mixed")
}

fn settled_leaf_width(shape: &str) -> f32 {
    match shape {
        "px_leaves_in_containers" | "px_leaves" => 10.0,
        "cqw_leaves_in_containers"
        | "cqw_leaves"
        | "mixed_leaves_in_containers"
        | "mixed_leaves" => 30.0,
        "cqw_leaves_root_container" | "vw_leaves" => 40.0,
        other => panic!("no page shape named {other}"),
    }
}

struct Page {
    doc: Document<()>,
    groups: Vec<NodeId>,
    leaf: NodeId,
}

fn page(shape: &str) -> Page {
    let mut doc = Document::new(device(), "page", ());
    doc.add_stylesheet(shape_css(shape), StylesheetOrigin::Author);
    let root = doc.document_element().id();
    let mut groups = Vec::with_capacity(GROUPS);
    let mut last_leaf = None;
    for _ in 0..GROUPS {
        let group = doc.create_element("view", ());
        doc.add_class(group, "group");
        doc.append_child(root, group);
        for index in 0..LEAVES_PER_GROUP {
            let leaf = doc.create_element("view", ());
            doc.add_class(leaf, "leaf");
            if has_reader_leaf(shape) && index + 1 == LEAVES_PER_GROUP {
                doc.add_class(leaf, "reader");
            }
            doc.append_child(group, leaf);
            last_leaf = Some(leaf);
        }
        groups.push(group);
    }
    Page {
        doc,
        groups,
        leaf: last_leaf.expect("every page shape has leaves"),
    }
}

fn laid_out_page(shape: &str) -> Page {
    let mut page = page(shape);
    page.doc.layout();
    let width = page
        .doc
        .rounded_layout(page.leaf)
        .expect("the leaf is live")
        .size
        .width;
    assert!(
        (width - settled_leaf_width(shape)).abs() < f32::EPSILON,
        "{shape}: a leaf settled at {width}px, not {}px",
        settled_leaf_width(shape)
    );
    page
}

#[divan::bench(args = FIRST_LAYOUT_SHAPES)]
fn first_layout(bencher: divan::Bencher, shape: &str) {
    drop(laid_out_page(shape));
    bencher
        .with_inputs(|| page(shape))
        .counter(ItemsCount::new(LEAVES))
        .bench_local_values(|mut page| {
            page.doc.layout();
            black_box(page)
        });
}

#[divan::bench(args = RESIZE_SHAPES)]
fn container_resize(bencher: divan::Bencher, shape: &str) {
    bencher
        .with_inputs(|| laid_out_page(shape))
        .counter(ItemsCount::new(LEAVES))
        .bench_local_values(|mut page| {
            for &group in &page.groups {
                page.doc.set_inline_style(group, RESIZED_CONTAINER);
            }
            page.doc.layout();
            black_box(page)
        });
}

#[divan::bench(args = RESIZE_SHAPES)]
fn viewport_resize(bencher: divan::Bencher, shape: &str) {
    bencher
        .with_inputs(|| laid_out_page(shape))
        .counter(ItemsCount::new(LEAVES))
        .bench_local_values(|mut page| {
            page.doc
                .set_viewport(RESIZED_VIEWPORT_WIDTH, VIEWPORT_HEIGHT);
            page.doc.layout();
            black_box(page)
        });
}
