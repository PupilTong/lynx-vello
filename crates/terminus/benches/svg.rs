//! Static SVG icon build benchmark for `terminus`, tracked by `CodSpeed`.
//!
//! Feeds a pre-parsed [`terminus::link::ImageEvent`] into
//! [`terminus::link::Document::apply_image_events`], isolating
//! `IsolatedSvg::build` and its `SVG_UA_CACHE_PIN` stylo UA cascade reuse
//! from XML parsing.

use std::sync::Arc;

use divan::black_box;
use divan::counter::ItemsCount;
use terminus::link::{Device, Document, DocumentKind, ImageEvent, Size2D};

const BATCH: usize = 32;

const STATIC_ICON: &[u8] =
    br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24">
  <style>
    .accent { fill: #2563eb; }
    .ring { fill: none; stroke: #1e293b; stroke-width: 1.5; }
  </style>
  <rect x="2" y="2" width="20" height="20" rx="4" fill="#eff6ff"/>
  <circle class="ring" cx="12" cy="12" r="7"/>
  <path class="accent" d="M9 12.5 L11 14.5 L15.5 9.5"/>
  <circle cx="18" cy="6" r="1.5" fill="#dc2626"/>
</svg>"##;

fn device() -> Device {
    Device::new(800.0, 600.0, 1.0, Size2D::new(800.0, 600.0))
}

fn parsed_icon(source: &str) -> ImageEvent {
    ImageEvent::parse_document(Arc::from(source), STATIC_ICON, DocumentKind::Svg)
}

#[divan::bench]
fn static_icon_build(bencher: divan::Bencher) {
    let events: Vec<ImageEvent> = (0..BATCH)
        .map(|i| parsed_icon(&format!("app:///static-icon-{i}.svg")))
        .collect();
    bencher
        .counter(ItemsCount::new(BATCH))
        .with_inputs(|| Document::<()>::new(device(), "page", ()))
        .bench_local_values(|mut doc| {
            for event in &events {
                let applied = doc.apply_image_events(black_box(std::slice::from_ref(event)));
                black_box(applied);
            }
            doc
        });
}
