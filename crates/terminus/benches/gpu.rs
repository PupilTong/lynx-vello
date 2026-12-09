//! Frame costs that reach the GPU, which `paint.rs` stops short of,
//! `CodSpeed`-compatible. Every case ends with `wait_idle`, so the GPU's own
//! work is inside the timed region, not only its encoding.
//!
//! `bitmap_upload` draws one bitmap the GPU has not seen, in each pixel format
//! and alpha type a decoder hands over. Since #628 the BGRA swizzle and the
//! straight-alpha premultiply run as a GPU pass after the upload instead of on
//! the CPU before it, so the four cases read as what each conversion adds to
//! an RGBA premultiplied upload. Each iteration's bitmap is a new blob, made
//! outside the timed region, because the bitmap table keys on the blob.
//!
//! `scroll_frame` repaints one commit of a scrolled card list through the
//! offscreen `Painter`, the path #636's per-target fragment textures serve: from
//! the second render of a commit the list is drawn from baked tiles rather
//! than replayed. Each iteration moves the scroller between two offsets, so it
//! never drifts, and forces the draw, since writing an offset directly does
//! not bump the generation a draw keys its reuse on.
//!
//! A host with no GPU adapter, as the hosted runners that take the memory
//! benchmarks are, times an empty body: every shard keeps the same benchmark
//! ids, and those numbers mean nothing there.

use std::sync::Arc;

use divan::counter::BytesCount;
use terminus::link::DisplayList;
use terminus::link::kurbo::{Affine, Rect};
use terminus::link::peniko::{
    Blob, Color, Fill, ImageAlphaType, ImageBrush, ImageData, ImageFormat, ImageSampler,
};
use terminus::link::render::gpu::Headless;

const UPLOAD_SIDE: u32 = 512;

const UPLOADS: [&str; 4] = [
    "rgba8-premultiplied",
    "bgra8-premultiplied",
    "rgba8-straight",
    "bgra8-straight",
];

fn upload_kind(kind: &str) -> (ImageFormat, ImageAlphaType) {
    match kind {
        "rgba8-premultiplied" => (ImageFormat::Rgba8, ImageAlphaType::AlphaPremultiplied),
        "bgra8-premultiplied" => (ImageFormat::Bgra8, ImageAlphaType::AlphaPremultiplied),
        "rgba8-straight" => (ImageFormat::Rgba8, ImageAlphaType::Alpha),
        "bgra8-straight" => (ImageFormat::Bgra8, ImageAlphaType::Alpha),
        other => unreachable!("no upload case {other}"),
    }
}

fn bitmap_scene(texels: &[u8], format: ImageFormat, alpha_type: ImageAlphaType) -> DisplayList {
    let image = ImageData {
        data: Blob::new(Arc::new(texels.to_vec())),
        format,
        alpha_type,
        width: UPLOAD_SIDE,
        height: UPLOAD_SIDE,
    };
    let side = f64::from(UPLOAD_SIDE);
    let mut scene = DisplayList::new();
    scene.fill(
        Fill::NonZero,
        Affine::IDENTITY,
        ImageBrush {
            image: &image,
            sampler: ImageSampler::default(),
        },
        None,
        &Rect::new(0.0, 0.0, side, side),
    );
    scene
}

#[divan::bench(args = UPLOADS)]
fn bitmap_upload(bencher: divan::Bencher<'_, '_>, kind: &str) {
    let Ok(mut gpu) = Headless::new() else {
        bencher.bench_local(|| ());
        return;
    };
    let (format, alpha_type) = upload_kind(kind);
    let texels = [64_u8, 128, 192, 128].repeat((UPLOAD_SIDE * UPLOAD_SIDE) as usize);
    gpu.render_frame(
        &bitmap_scene(&texels, format, alpha_type),
        UPLOAD_SIDE,
        UPLOAD_SIDE,
        Color::WHITE,
    )
    .expect("the first upload renders");
    bencher
        .counter(BytesCount::new(texels.len()))
        .with_inputs(|| bitmap_scene(&texels, format, alpha_type))
        .bench_local_values(|scene| {
            gpu.render_frame(&scene, UPLOAD_SIDE, UPLOAD_SIDE, Color::WHITE)
                .expect("an upload renders");
            gpu.wait_idle().expect("the GPU finishes the frame");
        });
}

#[cfg(feature = "painter-test-utils")]
mod scroll {
    use terminus::link::painter::{
        DrawTarget, GesturePolicy, Painter, ScrollIntentsTestUtils as _,
    };
    use terminus::link::{NoImages, Vector2D};

    use crate::paint::page_document;

    const SIDE: f32 = 400.0;

    const OFFSETS: [f32; 2] = [16.0, 48.0];

    const POLICY: GesturePolicy = GesturePolicy {
        tap_slop: 50.0,
        long_press_move_slop: 8.0,
        drag_slop: 8.0,
        long_press_seconds: 0.5,
        tap_event: "tap",
        long_press_event: "longpress",
    };

    const LIST_CSS: &str =
        "page { display: flex; flex-direction: column; width: 400px; height: 400px;
                background: white; }
         .scroller { display: flex; flex-direction: column; width: 400px; height: 400px;
                     overflow-y: scroll; }
         .card { display: flex; flex-direction: row; width: 380px; height: 60px; margin: 4px 10px;
                 border-radius: 8px; background: #e2e8f0; align-items: center; padding: 8px;
                 flex-shrink: 0; }
         .badge { width: 32px; height: 32px; border-radius: 16px; background: #2563eb;
                  margin-right: 12px; }
         .bar { width: 240px; height: 14px; border-radius: 4px; background: #0f172a; }";

    #[divan::bench(args = [30, 120])]
    fn scroll_frame(bencher: divan::Bencher<'_, '_>, cards: usize) {
        let Ok(mut painter) =
            pollster::block_on(Painter::new(DrawTarget::Offscreen, SIDE, SIDE, 1.0, POLICY))
        else {
            bencher.bench_local(|| ());
            return;
        };
        let mut dom = page_document(LIST_CSS);
        let root = dom.document_element().id();
        let scroller = dom.create_element("view", ());
        dom.add_class(scroller, "scroller");
        dom.append_child(root, scroller);
        for _ in 0..cards {
            let card = dom.create_element("view", ());
            dom.add_class(card, "card");
            dom.append_child(scroller, card);
            for class in ["badge", "bar"] {
                let part = dom.create_element("view", ());
                dom.add_class(part, class);
                dom.append_child(card, part);
            }
        }
        dom.render();
        assert!(painter.adopt(Some(dom.commit()), Some(&NoImages)));
        let now = painter.now_seconds();
        for offset in OFFSETS {
            painter
                .scroll_intents_mut()
                .write(scroller, Vector2D::new(0.0, offset));
            assert!(
                painter.draw_offscreen(now, true).expect("a warm-up draw"),
                "a forced draw renders"
            );
        }
        let mut phase = 0;
        bencher.bench_local(|| {
            phase ^= 1;
            painter
                .scroll_intents_mut()
                .write(scroller, Vector2D::new(0.0, OFFSETS[phase]));
            painter
                .draw_offscreen(now, true)
                .expect("a scroll frame draws")
        });
    }
}
