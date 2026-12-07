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
use terminus::link::{Document, NodeId, Point2D, StylesheetOrigin, Vector2D};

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
        Size2D::<f32, CSSPixel>::new(800.0, 600.0),
        Size2D::<f32, CSSPixel>::new(800.0, 600.0),
        Scale::<f32, CSSPixel, DevicePixel>::new(1.0),
        Box::new(BenchFontMetricsProvider),
        ComputedValues::initial_values_with_font_override(Font::initial_values()),
        PrefersColorScheme::Light,
        PointerCapabilities::empty(),
        PointerCapabilities::empty(),
    )
}

const ITEM_COUNT: usize = 1_024;

const CSS: &str = "
page { display: flex; flex-direction: column; width: 800px; height: 600px; }
.scroller { display: flex; flex-direction: column; overflow: scroll; width: 800px; height: 600px; }
.persp { display: flex; flex-direction: column; perspective: 400px; }
.row { display: flex; flex-shrink: 0; width: 200px; height: 24px; }
.rot { transform: rotate(12deg); }
.tilted { transform: rotateX(20deg); }
";

fn el(dom: &mut Document<()>, parent: NodeId, classes: &[&str]) -> NodeId {
    let node = dom.create_element("view", ());
    for class in classes {
        dom.add_class(node, class);
    }
    dom.append_child(parent, node);
    node
}

fn build_page(warm: bool) -> Document<()> {
    let mut dom = Document::new(device(), "page", ());
    dom.add_stylesheet(CSS, StylesheetOrigin::Author);
    let root = dom.document_element().id();
    let scroller = el(&mut dom, root, &["scroller"]);
    let persp = el(&mut dom, scroller, &["persp"]);
    for i in 0..ITEM_COUNT {
        match i % 4 {
            0 => {
                el(&mut dom, scroller, &["row", "rot"]);
            }
            1 => {
                el(&mut dom, persp, &["row", "tilted"]);
            }
            _ => {
                el(&mut dom, scroller, &["row"]);
            }
        }
    }
    dom.layout();
    dom.scroll_to(scroller, Vector2D::new(0.0, 2_400.0));
    dom.render();
    if warm {
        black_box(dom.elements_from_point(Point2D::new(80.0, 120.0)));
    }
    dom
}

fn viewport_grid() -> Vec<Point2D<f32>> {
    let mut points = Vec::with_capacity(64);
    for row in 0_u16..8 {
        for col in 0_u16..8 {
            points.push(Point2D::new(
                f32::from(col) * 96.0 + 24.0,
                f32::from(row) * 72.0 + 18.0,
            ));
        }
    }
    points
}

#[divan::bench]
fn hit_test_cold_first_query(bencher: divan::Bencher<'_, '_>) {
    bencher
        .counter(ItemsCount::new(ITEM_COUNT))
        .with_inputs(|| build_page(false))
        .bench_local_values(|dom| {
            black_box(dom.elements_from_point(Point2D::new(80.0, 120.0)));
            dom
        });
}

#[divan::bench]
fn hit_test_warm_queries(bencher: divan::Bencher<'_, '_>) {
    let dom = build_page(true);
    let grid = viewport_grid();
    bencher
        .counter(ItemsCount::new(grid.len()))
        .bench_local(|| {
            black_box(dom.elements_from_points(&grid));
        });
}
