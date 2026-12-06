//! Resident heap measurement for `SVG_UA_CACHE_PIN` and the SVG UA cache.

#![allow(
    unsafe_code,
    reason = "a counting global allocator forwards to the system allocator"
)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Arc;
use std::sync::atomic::{AtomicIsize, Ordering};

use terminus::link::{Device, Document, DocumentKind, ImageEvent, Size2D, StylesheetOrigin};

struct Counting;

static LIVE: AtomicIsize = AtomicIsize::new(0);

#[allow(clippy::cast_possible_wrap, reason = "an allocation fits in isize")]
// SAFETY: every call forwards to `System` with the caller's own arguments.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(layout.size() as isize, Ordering::SeqCst);
        // SAFETY: forwarded unchanged.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size() as isize, Ordering::SeqCst);
        // SAFETY: forwarded unchanged.
        unsafe { System.dealloc(pointer, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(layout.size() as isize, Ordering::SeqCst);
        // SAFETY: forwarded unchanged.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: forwarded unchanged.
        let moved = unsafe { System.realloc(pointer, layout, new_size) };
        if !moved.is_null() {
            LIVE.fetch_add(new_size as isize - layout.size() as isize, Ordering::SeqCst);
        }
        moved
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const STATIC_ICON: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16"><rect width="16" height="16" fill="black"/></svg>"#;

fn device() -> Device {
    Device::new(100.0, 100.0, 1.0, Size2D::new(100.0, 100.0))
}

#[test]
fn svg_ua_cache_pin_residency_is_bounded_and_constant() {
    {
        let mut warm = Document::new(device(), "svg-image", ());
        warm.add_stylesheet(
            "*:not(svg) { transform-origin: 0 0; }",
            StylesheetOrigin::Author,
        );
        let root = warm.document_element().id();
        let svg = warm.create_svg_element("svg", ());
        warm.set_attribute(svg, "width", "16");
        warm.set_attribute(svg, "height", "16");
        warm.set_attribute(svg, "viewBox", "0 0 16 16");
        let rect = warm.create_svg_element("rect", ());
        warm.set_attribute(rect, "width", "16");
        warm.set_attribute(rect, "height", "16");
        warm.set_attribute(rect, "fill", "black");
        warm.append_child(svg, rect);
        warm.append_child(root, svg);
        warm.render();
    }

    let event = ImageEvent::parse_document(
        Arc::from("app:///pin-probe.svg"),
        STATIC_ICON,
        DocumentKind::Svg,
    );

    let before_pin = LIVE.load(Ordering::SeqCst);
    {
        let mut doc = Document::new(device(), "page", ());
        doc.apply_image_events(std::slice::from_ref(&event));
    }
    let after_first = LIVE.load(Ordering::SeqCst);
    let first_retained = after_first - before_pin;

    for _ in 0..16 {
        let mut doc = Document::new(device(), "page", ());
        doc.apply_image_events(std::slice::from_ref(&event));
    }
    let after_repeats = LIVE.load(Ordering::SeqCst);
    let repeat_growth = after_repeats - after_first;

    eprintln!(
        "SVG_UA_CACHE_PIN + SVG/IMAGE UA sheets retained: {first_retained} bytes; 16 repeats growth: {repeat_growth} bytes"
    );
    assert!(
        first_retained > 0 && first_retained <= 32 * 1024,
        "expected small bounded SVG UA pin residency, got {first_retained} bytes"
    );
    assert_eq!(
        repeat_growth, 0,
        "subsequent IsolatedSvg::build calls must retain 0 additional process bytes, got {repeat_growth}"
    );
}
