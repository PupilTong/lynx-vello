//! The two canvas members that take pixel bytes from JavaScript,
//! `canvasPutImageData` and `canvasBitmapFromPixels`, called from a realm's
//! JavaScript through `bobcat-internal:host` and reaching the real canvas
//! table and 2D context, `CodSpeed`-compatible.
//!
//! The bridge's own benchmarks time handing an `ArrayBuffer` to a host
//! member with a handler that only reads its length. These time the same
//! hand-over inside a whole member call, so the share the argument's bytes
//! take of it can be read at the sizes a card uses: what changes between
//! the cases is the image size, how much of the buffer the member reads,
//! and how many calls one step makes. The cases call the members by name
//! with the arguments `canvas-host.d.ts` declares, so they build and run the
//! same against a tree where the members copy their argument.
//!
//! Every case is a step of the shared setup (`steps.rs`): one timer entry,
//! as an animation's frame callback is, and all but `put_sprites_per_step`
//! make one call in it. The buffer, its pixels and the canvas are made in
//! the untimed module evaluation, which also runs the step once, so the
//! timed call never creates the canvas's texture. The pixels are one
//! constant with an alpha that is neither 0 nor 255, since
//! `putImageData` premultiplies each one.
//!
//! `putImageData` writes the premultiplied pixels to the canvas's texture as
//! it is called: natively that is the GPU queue's texture write, issued in
//! the call, and the timed region includes it. No case renders: a step
//! records no draw, so the replay a view's epilogue runs after an entry
//! would have nothing to replay (the harness's timer entry does not run
//! it), and no GPU work is submitted. The device keeps a queued write until
//! its next submission, so the setup reads one pixel back, which submits
//! what earlier iterations queued. A canvas holds the shared device only
//! while it lives, and every iteration's realm is dropped with its input, so
//! each `putImageData` case keeps one other canvas for its whole run, as a
//! view's painter keeps the device: the device is built once per case, not
//! once per sample. On a host with no GPU adapter the write is not issued,
//! and each call also makes a failed adapter request, which is then what
//! the case measures.
//!
//! `canvasBitmapFromPixels` keeps the pixels it reads in a new image bitmap
//! and uses no device. Its step keeps the bitmap in a global, so the bitmap
//! is released when the realm is, outside the timed region.

use bobcat_core::bench_support::ScriptHarness;
use divan::counter::{BytesCount, ItemsCount};

use crate::steps::harness_with_step;

const PIXEL: &str = "0xc8204080";

const FRAME: u32 = 1024;

const SPRITE: u32 = 64;

const SPRITES: u32 = 64;

fn rgba_bytes(width: u32, height: u32) -> u32 {
    width * height * 4
}

fn put_harness(buffer: u32, canvas: [u32; 2], body: &str) -> ScriptHarness {
    let [width, height] = canvas;
    harness_with_step(
        "",
        &format!(
            r"
            import {{
              canvasCreate, canvasPutImageData, canvasGetImageData,
            }} from 'bobcat-internal:host';
            const pixels = new ArrayBuffer({buffer});
            new Uint32Array(pixels).fill({PIXEL});
            const canvas = canvasCreate({width}, {height});
            function check(answer) {{
              if (answer !== undefined) {{
                throw new Error('canvasPutImageData answered ' + answer);
              }}
            }}
            function step() {{
              {body}
            }}
            step();
            canvasGetImageData(canvas, 0, 0, 1, 1);
            "
        ),
    )
}

fn device_holder() -> ScriptHarness {
    let mut harness = ScriptHarness::new();
    harness.boot("");
    harness.evaluate(
        r"
        import { canvasCreate, canvasPutImageData } from 'bobcat-internal:host';
        globalThis.held = canvasCreate(1, 1);
        canvasPutImageData(held, new ArrayBuffer(4), 0, 4, 1, 1, 0, 0);
        ",
    );
    harness
}

#[divan::bench(args = [64, 256, 1024])]
fn put_full_image(bencher: divan::Bencher, side: u32) {
    let _device = device_holder();
    let bytes = rgba_bytes(side, side);
    bencher
        .counter(BytesCount::new(bytes))
        .with_inputs(|| {
            put_harness(
                bytes,
                [side, side],
                &format!(
                    "check(canvasPutImageData(canvas, pixels, 0, {bytes}, {side}, {side}, 0, 0));"
                ),
            )
        })
        .bench_local_refs(ScriptHarness::run_due_timers);
}

#[divan::bench]
fn put_dirty_rect_of_frame(bencher: divan::Bencher) {
    let _device = device_holder();
    let bytes = rgba_bytes(FRAME, FRAME);
    let at = (FRAME - 32) / 2;
    bencher
        .with_inputs(|| {
            put_harness(
                bytes,
                [FRAME, FRAME],
                &format!("check(canvasPutImageData(canvas, pixels, 0, {bytes}, {FRAME}, {FRAME}, 0, 0, {at}, {at}, 32, 32));"),
            )
        })
        .bench_local_refs(ScriptHarness::run_due_timers);
}

#[divan::bench]
fn put_tile_from_frame_buffer(bencher: divan::Bencher) {
    let _device = device_holder();
    let tile = 256;
    let bytes = rgba_bytes(tile, tile);
    let offset = rgba_bytes(FRAME, FRAME / 2);
    bencher
        .counter(BytesCount::new(bytes))
        .with_inputs(|| {
            put_harness(
                rgba_bytes(FRAME, FRAME),
                [tile, tile],
                &format!("check(canvasPutImageData(canvas, pixels, {offset}, {bytes}, {tile}, {tile}, 0, 0));"),
            )
        })
        .bench_local_refs(ScriptHarness::run_due_timers);
}

#[divan::bench]
fn put_sprites_per_step(bencher: divan::Bencher) {
    let _device = device_holder();
    let bytes = rgba_bytes(SPRITE, SPRITE);
    let columns = 8;
    let side = SPRITE * columns;
    bencher
        .counter(ItemsCount::new(SPRITES))
        .with_inputs(|| {
            put_harness(
                bytes,
                [side, side],
                &format!(
                    r"
                    for (let i = 0; i < {SPRITES}; i += 1) {{
                      const x = (i % {columns}) * {SPRITE};
                      const y = Math.floor(i / {columns}) * {SPRITE};
                      check(canvasPutImageData(canvas, pixels, 0, {bytes}, {SPRITE}, {SPRITE}, x, y));
                    }}
                    "
                ),
            )
        })
        .bench_local_refs(ScriptHarness::run_due_timers);
}

#[divan::bench(args = [64, 1024])]
fn bitmap_from_pixels(bencher: divan::Bencher, side: u32) {
    let bytes = rgba_bytes(side, side);
    bencher
        .counter(BytesCount::new(bytes))
        .with_inputs(|| {
            harness_with_step(
                "",
                &format!(
                    r"
                    import {{ canvasBitmapFromPixels, canvasDrop }} from 'bobcat-internal:host';
                    const pixels = new ArrayBuffer({bytes});
                    new Uint32Array(pixels).fill({PIXEL});
                    function step() {{
                      const bitmap = canvasBitmapFromPixels(pixels, 0, {bytes}, {side}, {side});
                      if (typeof bitmap !== 'number') {{
                        throw new Error('canvasBitmapFromPixels answered ' + bitmap);
                      }}
                      globalThis.bitmap = bitmap;
                    }}
                    step();
                    canvasDrop(bitmap);
                    "
                ),
            )
        })
        .bench_local_refs(ScriptHarness::run_due_timers);
}
