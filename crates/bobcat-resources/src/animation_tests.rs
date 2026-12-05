//! The animated store end to end: a real `Resources` over a platform whose
//! decoder reads APNG frames with the `png` crate, so the same answers come
//! back on every operating system, with the playheads' clock driven by the
//! test.

use std::io::Cursor;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use bobcat_core::resource::ResourceFetcher;
use bobcat_core::{
    ClockInstant, FrameImage, FrameImages, ImageEvent, ImageInbox, ImageSizeHint, PictureId,
    PictureKey, PlayPolicy, PlaybackControl, PlaybackReport, PlaybackRequest,
};
use terminus::link::PictureFrame;
use vant::image::animation::{ImageFrames, Loops};
use vant::image::{Bitmap, DecodeError};
use vant::{ImageDecoder, NoStore, Parts, Platform};

use crate::image_header::ImageHeader;
use crate::mime::ImageFormat;
use crate::{NativeFetch, Resources, ResourcesConfig, ViewResources};

const RED: [u8; 4] = [255, 0, 0, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];
const WHITE: [u8; 4] = [255, 255, 255, 255];
const BLACK: [u8; 4] = [0, 0, 0, 255];

const fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

fn apng(plays: u32, frames: &[([u8; 4], u16)]) -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, 8, 8);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .set_animated(u32::try_from(frames.len()).expect("a few"), plays)
            .expect("animated");
        let mut writer = encoder.write_header().expect("header");
        for &(colour, millis) in frames {
            writer.set_frame_delay(millis, 1000).expect("delay");
            writer.write_image_data(&colour.repeat(64)).expect("frame");
        }
        writer.finish().expect("finish");
    }
    bytes
}

fn still_png() -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, 8, 8);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("header");
        writer.write_image_data(&WHITE.repeat(64)).expect("pixels");
    }
    bytes
}

fn read_apng(bytes: &[u8]) -> Result<(Vec<Vec<u8>>, ImageFrames), DecodeError> {
    let malformed = |error: png::DecodingError| DecodeError::Malformed(error.to_string());
    let mut reader = png::Decoder::new(Cursor::new(bytes))
        .read_info()
        .map_err(malformed)?;
    let control = reader.info().animation_control;
    let count = control.map_or(1, |control| control.num_frames as usize);
    let mut buffer = vec![0; reader.output_buffer_size().unwrap_or(0)];
    let (mut pixels, mut delays) = (Vec::new(), Vec::new());
    for _ in 0..count {
        reader.next_frame(&mut buffer).map_err(malformed)?;
        let delay = reader.info().frame_control.map_or(Duration::ZERO, |frame| {
            Duration::from_secs_f64(f64::from(frame.delay_num) / f64::from(frame.delay_den.max(1)))
        });
        pixels.push(buffer.clone());
        delays.push(delay);
    }
    let loops = control.map_or(Loops::ONCE, |control| Loops::from_plays(control.num_plays));
    Ok((pixels, ImageFrames::new(delays, loops)))
}

#[derive(Clone, Default)]
struct PngFrames {
    decoded: Arc<Mutex<Vec<usize>>>,
    gate: Arc<(Mutex<Vec<usize>>, Condvar)>,
    broken: Arc<Mutex<Vec<usize>>>,
    forgotten: Arc<AtomicUsize>,
}

impl PngFrames {
    fn close(&self, frame: usize) {
        self.gate.0.lock().expect("gate").push(frame);
    }

    fn open(&self) {
        self.gate.0.lock().expect("gate").clear();
        self.gate.1.notify_all();
    }

    fn decoded(&self) -> Vec<usize> {
        self.decoded.lock().expect("log").clone()
    }
}

impl ImageDecoder for PngFrames {
    type Frame = std::convert::Infallible;

    fn decode_blocking(
        &self,
        bytes: &[u8],
        _format: ImageFormat,
        _header: Option<ImageHeader>,
        _max: (u32, u32),
    ) -> Result<Bitmap, DecodeError> {
        self.frame(bytes, 0)
    }

    fn available(&self) -> Result<(), DecodeError> {
        Ok(())
    }

    fn frames_blocking(
        &self,
        bytes: &[u8],
        _format: ImageFormat,
        _header: Option<ImageHeader>,
    ) -> Result<ImageFrames, DecodeError> {
        read_apng(bytes).map(|(_, frames)| frames)
    }

    fn decode_frame_blocking(
        &self,
        bytes: &bytes::Bytes,
        _format: ImageFormat,
        _header: Option<ImageHeader>,
        index: usize,
        _max: (u32, u32),
    ) -> Result<Bitmap, DecodeError> {
        self.frame(bytes, index)
    }

    fn forget_frames(&self, _bytes: &bytes::Bytes) {
        self.forgotten.fetch_add(1, Ordering::SeqCst);
    }
}

impl PngFrames {
    fn frame(&self, bytes: &[u8], index: usize) -> Result<Bitmap, DecodeError> {
        {
            let (closed, opened) = &*self.gate;
            let mut closed = closed.lock().expect("gate");
            while closed.contains(&index) {
                closed = opened.wait(closed).expect("gate");
            }
        }
        self.decoded.lock().expect("log").push(index);
        if self.broken.lock().expect("broken").contains(&index) {
            return Err(DecodeError::Malformed(format!("frame {index} is broken")));
        }
        let (mut pixels, _) = read_apng(bytes)?;
        if index >= pixels.len() {
            return Err(DecodeError::Malformed(format!("no frame {index}")));
        }
        Ok(Bitmap {
            width: 8,
            height: 8,
            source_width: 8,
            source_height: 8,
            premultiplied: false,
            rgba: pixels.swap_remove(index),
        })
    }
}

struct PngPlatform(PngFrames);

impl Platform for PngPlatform {
    type Fetch = NativeFetch;
    type Store = NoStore;
    type AsyncStore = NoStore;
    type Decoder = PngFrames;
    type Media = vant::media::NoMedia;
    type Sockets = vant::NoSockets;

    fn into_parts(self) -> Parts<NativeFetch, NoStore, NoStore, PngFrames> {
        Parts {
            fetch: NativeFetch,
            decoder: self.0,
            media: vant::media::NoMedia,
            sockets: vant::NoSockets,
            bytes: None,
            artifacts: None,
        }
    }
}

struct Rig {
    resources: Resources<PngPlatform>,
    decoder: PngFrames,
    clock: Arc<Mutex<ClockInstant>>,
    wakeups: Arc<AtomicUsize>,
    start: ClockInstant,
}

impl Rig {
    fn new() -> Self {
        let decoder = PngFrames::default();
        let wakeups = Arc::new(AtomicUsize::new(0));
        let resources = Resources::with_platform(
            ResourcesConfig {
                worker_threads: 2,
                log_to_stderr: false,
                ..ResourcesConfig::default()
            },
            PngPlatform(decoder.clone()),
            Vec::new(),
            {
                let wakeups = Arc::clone(&wakeups);
                move || {
                    wakeups.fetch_add(1, Ordering::SeqCst);
                }
            },
        );
        let start = ClockInstant::now();
        let clock = Arc::new(Mutex::new(start));
        resources.shared.set_clock_hook(Arc::new({
            let clock = Arc::clone(&clock);
            move || *clock.lock().expect("clock")
        }));
        Self {
            resources,
            decoder,
            clock,
            wakeups,
            start,
        }
    }

    fn set(&self, at: Duration) {
        *self.clock.lock().expect("clock") = self.start + at;
    }

    fn view(&self) -> (ViewResources<PngPlatform>, ImageInbox) {
        let (reports, inbox) = ImageInbox::new();
        (self.resources.for_view(reports), inbox)
    }

    fn load(
        &self,
        view: &ViewResources<PngPlatform>,
        inbox: &ImageInbox,
        source: &str,
        bytes: Vec<u8>,
    ) {
        self.resources
            .register(source, bytes, Some("image/png"))
            .expect("register");
        bobcat_core::resource::ResourceFetcher::request_image(view, source);
        self.settle("the load never reported", || !inbox.drain().is_empty());
    }

    fn settle(&self, what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            crate::images::service(&self.resources);
            if done() {
                return;
            }
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(ms(2));
        }
    }

    fn settle_held(&self, source: &str, frames: &[usize]) {
        self.settle(&format!("{source} never held {frames:?}"), || {
            self.resources.local.borrow().animations.held_frames(source) == frames
        });
    }

    fn position(&self, source: &str) -> (usize, u32, bool) {
        self.resources
            .local
            .borrow()
            .animations
            .position(source)
            .expect("an animated source")
    }

    fn held(&self, source: &str) -> Vec<usize> {
        self.resources.local.borrow().animations.held_frames(source)
    }
}

fn url(source: &str) -> PictureKey {
    PictureKey::Url(Arc::from(source))
}

const HINT: ImageSizeHint = ImageSizeHint::new(8, 8);

fn colour(image: &FrameImage) -> [u8; 4] {
    let pixels = image
        .pixels
        .as_ref()
        .and_then(PictureFrame::pixels)
        .expect("pixels");
    pixels.data.data()[..4].try_into().expect("four")
}

fn six() -> Vec<u8> {
    apng(
        0,
        &[
            (RED, 100),
            (GREEN, 100),
            (BLUE, 100),
            (WHITE, 100),
            (BLACK, 100),
            (RED, 100),
        ],
    )
}

#[test]
fn frames_advance_at_their_delays() {
    let rig = Rig::new();
    let (view, inbox) = rig.view();
    rig.load(
        &view,
        &inbox,
        "app:///a.png",
        apng(0, &[(RED, 100), (GREEN, 200), (BLUE, 300)]),
    );
    let source = url("app:///a.png");

    let first = view.describe(&source, HINT).expect("drawn");
    assert_eq!(colour(&first), RED);
    assert_eq!(first.generation, 0);
    assert_eq!(first.next_change, Some(rig.start + ms(100)));
    rig.settle_held("app:///a.png", &[1, 2]);

    rig.set(ms(99));
    assert_eq!(view.describe(&source, HINT).expect("drawn").generation, 0);
    for (at, expected, generation, next) in [
        (100, GREEN, 1, 300),
        (300, BLUE, 2, 600),
        (600, RED, 3, 700),
    ] {
        rig.set(ms(at));
        let image = view.describe(&source, HINT).expect("drawn");
        assert_eq!(
            (colour(&image), image.generation, image.next_change),
            (expected, generation, Some(rig.start + ms(next))),
            "at {at} ms"
        );
    }
    assert_eq!(rig.position("app:///a.png"), (0, 1, true));
}

#[test]
fn two_draws_share_one_playhead() {
    let rig = Rig::new();
    let (first, first_inbox) = rig.view();
    let (second, second_inbox) = rig.view();
    rig.load(&first, &first_inbox, "app:///a.png", six());
    bobcat_core::resource::ResourceFetcher::request_image(&second, "app:///a.png");
    rig.settle("the second view was never told", || {
        !second_inbox.drain().is_empty()
    });
    let source = url("app:///a.png");
    first.retain(std::slice::from_ref(&source));
    second.retain(std::slice::from_ref(&source));
    assert_eq!(first.describe(&source, HINT).expect("drawn").generation, 0);
    rig.settle_held("app:///a.png", &[1, 2]);

    rig.set(ms(100));
    let moved = first.describe(&source, HINT).expect("drawn");
    let seen = second.describe(&source, HINT).expect("drawn");
    assert_eq!((moved.generation, seen.generation), (1, 1));
    assert_eq!(moved.descriptor, seen.descriptor, "one bitmap for both");

    first.retain(&[]);
    rig.settle_held("app:///a.png", &[1, 2, 3]);
    rig.set(ms(200));
    assert_eq!(second.describe(&source, HINT).expect("drawn").generation, 2);
    assert_eq!(rig.position("app:///a.png"), (2, 0, true));
}

#[test]
fn a_picture_not_drawn_stops_and_resumes_on_the_same_frame() {
    let rig = Rig::new();
    let (view, inbox) = rig.view();
    rig.load(&view, &inbox, "app:///a.png", six());
    let source = url("app:///a.png");
    view.retain(std::slice::from_ref(&source));
    view.describe(&source, HINT).expect("drawn");
    rig.settle_held("app:///a.png", &[1, 2]);
    rig.set(ms(100));
    assert_eq!(view.describe(&source, HINT).expect("drawn").generation, 1);
    rig.settle_held("app:///a.png", &[1, 2, 3]);

    rig.set(ms(160));
    view.retain(&[]);
    assert_eq!(rig.position("app:///a.png"), (1, 0, false));
    assert!(
        rig.held("app:///a.png").is_empty(),
        "its frames are dropped"
    );
    let held = rig.resources.memory_used_bytes();

    rig.set(ms(60_000));
    crate::images::service(&rig.resources);
    assert_eq!(rig.position("app:///a.png"), (1, 0, false));
    assert_eq!(rig.resources.memory_used_bytes(), held);

    view.retain(std::slice::from_ref(&source));
    let resumed = view.describe(&source, HINT).expect("drawn");
    assert_eq!(resumed.generation, 1, "the same frame");
    assert_eq!(
        resumed.next_change,
        Some(rig.start + ms(60_040)),
        "the 40 ms frame 1 had left"
    );
    assert!(resumed.pixels.is_none());
    assert_eq!(
        rig.decoder.forgotten.load(Ordering::SeqCst),
        1,
        "the decoder was told its frames are not asked for while it stopped"
    );
}

#[test]
fn a_frame_not_decoded_when_due_is_waited_for() {
    let rig = Rig::new();
    rig.decoder.close(1);
    let (view, inbox) = rig.view();
    rig.load(&view, &inbox, "app:///a.png", six());
    let source = url("app:///a.png");
    view.describe(&source, HINT).expect("drawn");

    rig.set(ms(250));
    let waiting = view.describe(&source, HINT).expect("drawn");
    assert_eq!(waiting.generation, 0, "still the first frame");
    assert_eq!(waiting.next_change, Some(rig.start + ms(100)));

    let before = rig.wakeups.load(Ordering::SeqCst);
    rig.decoder.open();
    rig.settle("frame 1 never arrived", || {
        rig.held("app:///a.png").contains(&1)
    });
    assert!(
        rig.wakeups.load(Ordering::SeqCst) > before,
        "its decode woke the host"
    );
    let shown = view.describe(&source, HINT).expect("drawn");
    assert_eq!((colour(&shown), shown.generation), (GREEN, 1));
    assert_eq!(shown.next_change, Some(rig.start + ms(350)));
    assert_eq!(
        rig.decoder
            .decoded()
            .iter()
            .filter(|&&frame| frame == 1)
            .count(),
        1
    );
}

#[test]
fn the_timer_wakes_the_host_once_per_change() {
    let rig = Rig::new();
    let (view, inbox) = rig.view();
    rig.load(
        &view,
        &inbox,
        "app:///a.png",
        apng(0, &[(RED, 60), (GREEN, 60), (BLUE, 60)]),
    );
    let source = url("app:///a.png");
    view.describe(&source, HINT).expect("drawn");
    rig.settle_held("app:///a.png", &[1, 2]);

    let mut at = 0;
    for generation in 1..=4 {
        let before = rig.wakeups.load(Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(30);
        while rig.wakeups.load(Ordering::SeqCst) == before {
            assert!(Instant::now() < deadline, "the timer never woke the host");
            std::thread::sleep(ms(5));
        }
        std::thread::sleep(ms(150));
        assert_eq!(
            rig.wakeups.load(Ordering::SeqCst),
            before + 1,
            "one wake for change {generation}"
        );
        at += 60;
        rig.set(ms(at));
        crate::images::service(&rig.resources);
        assert_eq!(
            view.describe(&source, HINT).expect("drawn").generation,
            generation
        );
    }
    assert!(
        rig.decoder.decoded().len() <= 3,
        "{:?}",
        rig.decoder.decoded()
    );
}

#[test]
fn after_the_stated_loops_the_last_frame_stays() {
    let rig = Rig::new();
    let (view, inbox) = rig.view();
    let fixture = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/animated/rgb-twice.png"),
    )
    .expect("the APNG fixture");
    rig.load(&view, &inbox, "app:///rgb.png", fixture);
    let source = url("app:///rgb.png");
    let mut image = view.describe(&source, HINT).expect("drawn");
    rig.settle_held("app:///rgb.png", &[1, 2]);
    let mut changes = Vec::new();
    while let Some(next) = image.next_change {
        *rig.clock.lock().expect("clock") = next;
        crate::images::service(&rig.resources);
        image = view.describe(&source, HINT).expect("drawn");
        changes.push((next.duration_since(rig.start).as_millis(), image.generation));
    }
    assert_eq!(
        changes,
        [(100, 1), (300, 2), (600, 3), (700, 4), (900, 5), (1200, 5)]
    );
    assert_eq!(colour(&image), BLUE, "the last frame stays shown");
    assert_eq!(rig.position("app:///rgb.png"), (2, 2, true));
    std::thread::sleep(ms(600));
    crate::images::service(&rig.resources);
    let before = rig.wakeups.load(Ordering::SeqCst);
    assert!(
        view.describe(&source, HINT)
            .expect("drawn")
            .next_change
            .is_none()
    );
    std::thread::sleep(ms(400));
    crate::images::service(&rig.resources);
    assert_eq!(rig.wakeups.load(Ordering::SeqCst), before, "no timer");
}

#[test]
fn a_drawn_source_holds_a_bounded_window_of_frames() {
    let rig = Rig::new();
    let (view, inbox) = rig.view();
    rig.load(&view, &inbox, "app:///a.png", six());
    let source = url("app:///a.png");
    view.retain(std::slice::from_ref(&source));
    view.describe(&source, HINT).expect("drawn");
    rig.settle_held("app:///a.png", &[1, 2]);
    for (frame, window) in [(1_u64, [1, 2, 3]), (2, [2, 3, 4]), (3, [3, 4, 5])] {
        rig.set(ms(100 * frame));
        assert!(
            view.describe(&source, HINT)
                .expect("drawn")
                .pixels
                .is_some()
        );
        rig.settle_held("app:///a.png", &window);
        view.release(std::slice::from_ref(&source));
        assert_eq!(
            rig.held("app:///a.png"),
            window[1..],
            "the frame shown is let go once uploaded"
        );
        assert!(
            view.describe(&source, HINT)
                .expect("drawn")
                .pixels
                .is_none(),
            "and described without pixels"
        );
    }
    assert!(
        rig.resources.memory_used_bytes()
            <= 3 * 8 * 8 * 4 + rig.resources.local.borrow().residency.encoded_bytes() + 8 * 8 * 4
    );
    let decodes = rig.decoder.decoded().len();
    view.want(&source, HINT);
    rig.settle("frame 3 was never decoded again", || {
        rig.held("app:///a.png").contains(&3)
    });
    assert_eq!(rig.decoder.decoded().len(), decodes + 1);
    assert_eq!(rig.decoder.decoded().last(), Some(&3));
}

#[test]
fn a_frame_that_fails_to_decode_stops_the_playhead() {
    let rig = Rig::new();
    rig.decoder.broken.lock().expect("broken").push(2);
    let (view, inbox) = rig.view();
    rig.load(&view, &inbox, "app:///a.png", six());
    let source = url("app:///a.png");
    view.describe(&source, HINT).expect("drawn");
    rig.settle("frame 2 never failed", || {
        rig.resources
            .take_notes()
            .iter()
            .any(|note| note.contains("frame 2 of image `app:///a.png` could not be decoded"))
    });
    rig.set(ms(100));
    let image = view.describe(&source, HINT).expect("drawn");
    assert_eq!(image.generation, 0, "stopped on the frame it was on");
    assert_eq!(image.next_change, None, "and names no next change");
    assert_eq!(colour(&image), RED);
}

#[test]
fn a_still_image_is_untouched() {
    let rig = Rig::new();
    let (view, inbox) = rig.view();
    rig.load(&view, &inbox, "app:///still.png", still_png());
    let image = view
        .describe(&url("app:///still.png"), HINT)
        .expect("drawn");
    assert_eq!((image.generation, image.next_change), (0, None));
    assert!(
        rig.resources
            .local
            .borrow()
            .animations
            .position("app:///still.png")
            .is_none()
    );
    assert_eq!(rig.decoder.decoded(), [0]);
}

#[test]
fn a_painter_draws_two_frames_of_one_file_with_no_commit_between() {
    use terminus::link::painter::{DrawTarget, GesturePolicy, Painter};
    use terminus::link::{Device, Document, StylesheetOrigin};

    const SRC: &str = "app:///rgb.png";
    let rig = Rig::new();
    let (view, inbox) = rig.view();
    let fixture = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/animated/rgb-twice.png"),
    )
    .expect("the APNG fixture");
    rig.resources
        .register(SRC, fixture, Some("image/png"))
        .expect("register");

    let mut document = Document::new(
        Device::new(48.0, 32.0, 1.0, terminus::link::Size2D::new(48.0, 32.0)),
        "page",
        (),
    );
    document.add_stylesheet(
        "image { position: absolute; top: 8px; width: 16px; height: 16px; } \
         .left { left: 6px; } .right { left: 26px; }",
        StylesheetOrigin::Author,
    );
    let root = document.document_element().id();
    let mut images = Vec::new();
    for class in ["left", "right"] {
        let image = document.create_element("image", ());
        document.append_child(root, image);
        document.set_classes(image, class);
        images.push(image);
    }
    bobcat_core::resource::ResourceFetcher::request_image(&view, SRC);
    let mut events = Vec::new();
    rig.settle("the APNG never loaded", || {
        events.extend(inbox.drain());
        !events.is_empty()
    });
    let _settled = document.apply_image_events(&events);
    let natural = document.request_image(SRC).natural_size();
    for &image in &images {
        document.set_picture(image, Some((url(SRC), natural)));
    }

    let mut painter = pollster::block_on(Painter::new(
        DrawTarget::Offscreen,
        48.0,
        32.0,
        1.0,
        GesturePolicy {
            tap_slop: 50.0,
            long_press_move_slop: 8.0,
            drag_slop: 8.0,
            long_press_seconds: 0.5,
            tap_event: "tap",
            long_press_event: "longpress",
        },
    ))
    .expect("a GPU adapter is mandatory for the render tests");
    let capture = |painter: &mut Painter| {
        let screenshot = painter.capture(0.0).expect("capture");
        prime_radiant::Image::from_rgba8(
            screenshot.size.width,
            screenshot.size.height,
            screenshot.pixels,
        )
        .expect("an RGBA8 capture")
    };
    let goldens = prime_radiant::screenshots_in(env!("CARGO_MANIFEST_DIR"));

    assert!(painter.adopt(Some(document.commit()), Some(&view)));
    goldens.assert_matches(&["animated", "first-frame"], &capture(&mut painter));
    let commit = painter.frame().map(|frame| frame.commit_id());
    rig.settle_held(SRC, &[1, 2]);

    let _ = painter.take_redraw();
    for _ in 0..3 {
        crate::images::service(&rig.resources);
        let current = painter.frame().cloned();
        assert!(painter.adopt(current, Some(&view)));
        assert!(!painter.take_redraw(), "nothing it draws changed");
        assert!(
            !painter.awaits_pictures(),
            "between frames, nothing is awaited"
        );
    }
    goldens.assert_matches(&["animated", "first-frame"], &capture(&mut painter));

    rig.set(ms(100));
    crate::images::service(&rig.resources);
    let current = painter.frame().cloned();
    assert!(painter.adopt(current, Some(&view)));
    assert!(painter.take_redraw(), "the new frame owes one frame");
    assert!(!painter.awaits_pictures(), "nothing is waited for");
    assert_eq!(
        painter.frame().map(|frame| frame.commit_id()),
        commit,
        "no commit"
    );
    goldens.assert_matches(&["animated", "second-frame"], &capture(&mut painter));
}

fn rgb_forever() -> Vec<u8> {
    apng(0, &[(RED, 100), (GREEN, 200), (BLUE, 300)])
}

fn policy(plays: u32, paused: bool) -> PlayPolicy {
    PlayPolicy {
        loops: Loops::from_plays(plays),
        paused,
    }
}

fn play(view: &ViewResources<PngPlatform>, source: &str, policy: PlayPolicy) -> PictureId {
    let picture = PictureId::new();
    view.request_playback(PlaybackRequest::Play {
        picture,
        source: Arc::from(source),
        policy,
    });
    picture
}

impl Rig {
    fn picture_position(&self, picture: PictureId) -> (usize, usize, u32, bool) {
        self.resources
            .local
            .borrow()
            .animations
            .picture_position(picture)
            .expect("a playing picture")
    }
}

fn adopt(view: &ViewResources<PngPlatform>, picture: PictureId) -> (Option<[u8; 4]>, FrameImage) {
    let image = view
        .describe(&PictureKey::Id(picture), HINT)
        .expect("a published frame");
    let taken = view.take_frame(picture).map(|taken| {
        assert_eq!(taken.generation, image.generation);
        let PictureFrame::Pixels(pixels) = taken.frame;
        pixels.data.data()[..4].try_into().expect("four")
    });
    (taken, image)
}

fn reports(inbox: &ImageInbox) -> Vec<(PictureId, PlaybackReport)> {
    inbox
        .drain()
        .into_iter()
        .filter_map(|event| match event {
            ImageEvent::Playback { picture, report } => Some((picture, report)),
            _ => None,
        })
        .collect()
}

#[test]
fn an_id_picture_plays_its_own_count_and_reports_every_loop() {
    let rig = Rig::new();
    let (view, inbox) = rig.view();
    rig.load(&view, &inbox, "app:///a.png", rgb_forever());
    let wakeups = rig.wakeups.load(Ordering::SeqCst);
    let picture = play(&view, "app:///a.png", policy(2, false));
    assert!(
        rig.wakeups.load(Ordering::SeqCst) > wakeups,
        "the first frame's publish wakes the host"
    );
    view.retain(&[PictureKey::Id(picture)]);
    let (first, image) = adopt(&view, picture);
    assert_eq!(first, Some(RED));
    assert!(image.pixels.is_none(), "an `Id` picture's frames are taken");
    assert_eq!(image.next_change, Some(rig.start + ms(100)));
    rig.settle_held("app:///a.png", &[1, 2]);

    let mut shown = Vec::new();
    let mut events = Vec::new();
    for at in [100, 300, 600, 700, 900, 1200, 5000] {
        rig.set(ms(at));
        crate::images::service(&rig.resources);
        let (taken, image) = adopt(&view, picture);
        shown.push((at, taken, image.next_change.map(|next| next - rig.start)));
        events.extend(reports(&inbox).into_iter().map(|(_, report)| (at, report)));
    }
    assert_eq!(
        shown,
        [
            (100, Some(GREEN), Some(ms(300))),
            (300, Some(BLUE), Some(ms(600))),
            (600, Some(RED), Some(ms(700))),
            (700, Some(GREEN), Some(ms(900))),
            (900, Some(BLUE), Some(ms(1200))),
            (1200, None, None),
            (5000, None, None),
        ],
        "the last frame stays shown, published once"
    );
    assert_eq!(
        events,
        [
            (600, PlaybackReport::LoopComplete),
            (1200, PlaybackReport::LoopComplete),
            (1200, PlaybackReport::FinalLoopComplete),
        ]
    );
    assert_eq!(rig.picture_position(picture), (2, 2, 2, true));
    assert_eq!(
        rig.position("app:///a.png"),
        (0, 0, false),
        "the URL's playhead was never drawn"
    );
}

#[test]
fn two_pictures_of_one_url_play_apart_over_one_set_of_frames() {
    let rig = Rig::new();
    let (view, inbox) = rig.view();
    rig.load(&view, &inbox, "app:///a.png", six());
    let playing = play(&view, "app:///a.png", policy(0, false));
    let paused = play(&view, "app:///a.png", policy(0, true));
    view.retain(&[PictureKey::Id(playing), PictureKey::Id(paused)]);
    assert_eq!(adopt(&view, playing).0, Some(RED));
    let (first, image) = adopt(&view, paused);
    assert_eq!(first, Some(RED), "autoplay off shows the first frame");
    assert_eq!(image.next_change, None, "and does not play");
    rig.settle_held("app:///a.png", &[1, 2]);
    for (frame, colour) in [(1_usize, GREEN), (2, BLUE), (3, WHITE)] {
        rig.settle("the next frame never arrived", || {
            rig.held("app:///a.png").contains(&frame)
        });
        rig.set(ms(100 * frame as u64));
        assert_eq!(adopt(&view, playing).0, Some(colour));
        assert_eq!(adopt(&view, paused).0, None, "the paused picture stays");
    }
    assert_eq!(rig.picture_position(paused), (0, 0, 0, true));
    let decoded = rig.decoder.decoded();
    let mut unique = decoded.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(
        decoded.len(),
        unique.len(),
        "no frame decoded twice: {decoded:?}"
    );
    assert_eq!(reports(&inbox), []);
}

#[test]
fn controls_drive_the_pictures_playhead() {
    let rig = Rig::new();
    let (view, inbox) = rig.view();
    rig.load(&view, &inbox, "app:///a.png", rgb_forever());
    let picture = play(&view, "app:///a.png", policy(1, false));
    view.retain(&[PictureKey::Id(picture)]);
    adopt(&view, picture);
    rig.settle_held("app:///a.png", &[1, 2]);
    let control = |control| {
        view.request_playback(PlaybackRequest::Control { picture, control });
    };

    rig.set(ms(100));
    assert_eq!(adopt(&view, picture).0, Some(GREEN));
    rig.set(ms(150));
    control(PlaybackControl::Pause);
    rig.set(ms(10_000));
    let (taken, image) = adopt(&view, picture);
    assert_eq!((taken, image.next_change), (None, None), "paused on green");
    control(PlaybackControl::Resume);
    let (_, image) = adopt(&view, picture);
    assert_eq!(
        image.next_change,
        Some(rig.start + ms(10_150)),
        "green had 150 ms left"
    );

    rig.set(ms(10_050));
    let wakeups = rig.wakeups.load(Ordering::SeqCst);
    control(PlaybackControl::Stop);
    assert!(
        rig.wakeups.load(Ordering::SeqCst) > wakeups,
        "a control wakes the host"
    );
    let (taken, image) = adopt(&view, picture);
    assert_eq!(taken, None, "a stop keeps the frame shown");
    assert_eq!(image.next_change, None);
    assert_eq!(rig.picture_position(picture), (1, 0, 0, true));
    rig.set(ms(20_000));
    control(PlaybackControl::Resume);
    let (taken, image) = adopt(&view, picture);
    assert_eq!(
        taken,
        Some(RED),
        "a resume after a stop shows the first frame"
    );
    assert_eq!(image.next_change, Some(rig.start + ms(20_100)));

    for at in [20_100, 20_300, 20_600] {
        rig.set(ms(at));
        crate::images::service(&rig.resources);
        rig.settle("the next frame never arrived", || {
            let (_, image) = adopt(&view, picture);
            image
                .next_change
                .is_none_or(|next| next > rig.start + ms(at))
        });
    }
    assert_eq!(
        reports(&inbox),
        [
            (picture, PlaybackReport::LoopComplete),
            (picture, PlaybackReport::FinalLoopComplete),
        ],
        "one loop, then its end"
    );
    control(PlaybackControl::Resume);
    assert_eq!(
        adopt(&view, picture).0,
        Some(RED),
        "after the final loop, again"
    );
    control(PlaybackControl::Pause);
    adopt(&view, picture);
    rig.set(ms(30_000));
    control(PlaybackControl::Restart);
    let (taken, image) = adopt(&view, picture);
    assert_eq!(taken, None, "already on the first frame");
    assert_eq!(
        image.next_change,
        Some(rig.start + ms(30_100)),
        "and playing"
    );
    assert!(reports(&inbox).is_empty(), "no control reports a loop");
}

#[test]
fn a_picture_not_drawn_waits_and_one_that_ends_lets_go() {
    let rig = Rig::new();
    let (view, inbox) = rig.view();
    rig.load(&view, &inbox, "app:///a.png", six());
    let picture = play(&view, "app:///a.png", policy(1, false));
    view.retain(&[PictureKey::Id(picture)]);
    adopt(&view, picture);
    rig.settle_held("app:///a.png", &[1, 2]);
    rig.set(ms(50));
    view.retain(&[]);
    assert_eq!(rig.picture_position(picture), (0, 0, 0, false));
    assert!(
        rig.held("app:///a.png").is_empty(),
        "its frames are dropped"
    );
    rig.set(ms(60_000));
    crate::images::service(&rig.resources);
    assert_eq!(rig.picture_position(picture), (0, 0, 0, false));
    assert_eq!(reports(&inbox), []);

    view.retain(&[PictureKey::Id(picture)]);
    let (_, image) = adopt(&view, picture);
    assert_eq!(
        image.next_change,
        Some(rig.start + ms(60_050)),
        "the 50 ms the first frame had left"
    );
    rig.settle_held("app:///a.png", &[1, 2]);
    let forgotten = rig.decoder.forgotten.load(Ordering::SeqCst);
    view.request_playback(PlaybackRequest::End { picture });
    assert!(
        rig.held("app:///a.png").is_empty(),
        "nothing is held for it"
    );
    assert_eq!(
        rig.decoder.forgotten.load(Ordering::SeqCst),
        forgotten + 1,
        "no playhead of the source is drawn any more"
    );
    assert!(view.describe(&PictureKey::Id(picture), HINT).is_none());
    assert!(view.take_frame(picture).is_none());
    view.retain(&[PictureKey::Id(picture)]);
    assert_eq!(rig.held("app:///a.png"), [] as [usize; 0]);
}

#[test]
fn a_view_that_goes_ends_its_pictures() {
    let rig = Rig::new();
    let (view, inbox) = rig.view();
    rig.load(&view, &inbox, "app:///a.png", six());
    let picture = play(&view, "app:///a.png", policy(0, false));
    view.retain(&[PictureKey::Id(picture)]);
    adopt(&view, picture);
    drop(view);
    assert!(
        rig.resources
            .local
            .borrow()
            .animations
            .picture_position(picture)
            .is_none()
    );
}

#[test]
fn a_still_source_plays_nothing() {
    let rig = Rig::new();
    let (view, inbox) = rig.view();
    rig.load(&view, &inbox, "app:///still.png", still_png());
    let picture = play(&view, "app:///still.png", policy(0, false));
    assert!(view.describe(&PictureKey::Id(picture), HINT).is_none());
    assert_eq!(rig.decoder.decoded(), [0]);
}

struct SleepTracker {
    spawned: AtomicUsize,
    live: Arc<AtomicUsize>,
    dropped: Mutex<Vec<Arc<AtomicBool>>>,
}

impl SleepTracker {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            spawned: AtomicUsize::new(0),
            live: Arc::new(AtomicUsize::new(0)),
            dropped: Mutex::new(Vec::new()),
        })
    }

    fn install(self: &Arc<Self>, rig: &Rig) {
        let tracker = Arc::clone(self);
        rig.resources.shared.set_sleep_hook(Arc::new(move |wait| {
            let dropped = Arc::new(AtomicBool::new(false));
            tracker.spawned.fetch_add(1, Ordering::SeqCst);
            tracker.live.fetch_add(1, Ordering::SeqCst);
            tracker.dropped.lock().unwrap().push(Arc::clone(&dropped));
            Box::pin(TrackedSleep {
                inner: Box::pin(tokio::time::sleep(wait)),
                live: Arc::clone(&tracker.live),
                dropped,
            })
        }));
    }

    fn wait_for(&self, what: &str, mut cond: impl FnMut(&Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !cond(self) {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn is_dropped(&self, index: usize) -> bool {
        self.dropped.lock().unwrap()[index].load(Ordering::SeqCst)
    }

    fn spawned(&self) -> usize {
        self.spawned.load(Ordering::SeqCst)
    }

    fn live(&self) -> usize {
        self.live.load(Ordering::SeqCst)
    }
}

struct TrackedSleep {
    inner: std::pin::Pin<Box<tokio::time::Sleep>>,
    live: Arc<AtomicUsize>,
    dropped: Arc<AtomicBool>,
}

impl Future for TrackedSleep {
    type Output = ();

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<()> {
        self.inner.as_mut().poll(cx)
    }
}

impl Drop for TrackedSleep {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
        self.live.fetch_sub(1, Ordering::SeqCst);
    }
}

#[test]
fn pausing_stopping_or_replacing_an_id_picture_timer_aborts_pending_sleep_immediately() {
    let rig = Rig::new();
    let tracker = SleepTracker::new();
    tracker.install(&rig);
    let (view, inbox) = rig.view();
    let slow = apng(0, &[(RED, 10_000), (GREEN, 20_000), (BLUE, 15_000)]);
    rig.load(&view, &inbox, "app:///slow.png", slow);

    let picture = play(&view, "app:///slow.png", policy(0, false));
    view.retain(&[PictureKey::Id(picture)]);
    assert_eq!(adopt(&view, picture).0, Some(RED));
    tracker.wait_for("first timer never spawned", |t| t.spawned() == 1);
    assert_eq!(tracker.live(), 1);
    assert!(!tracker.is_dropped(0));

    // Pause aborts the pending 10s sleep immediately and emits no spurious wakeups.
    let wakeups_before_pause = rig.wakeups.load(Ordering::SeqCst);
    view.request_playback(PlaybackRequest::Control {
        picture,
        control: PlaybackControl::Pause,
    });
    tracker.wait_for("paused timer never dropped", |t| t.is_dropped(0));
    assert_eq!(tracker.live(), 0);
    std::thread::sleep(Duration::from_millis(30));
    crate::images::service(&rig.resources);
    assert_eq!(
        rig.wakeups.load(Ordering::SeqCst),
        wakeups_before_pause + 1,
        "only the control wakeup fires; no spurious timer wakeup arrives"
    );

    // Resume arms a replacement timer, then Stop aborts it immediately.
    view.request_playback(PlaybackRequest::Control {
        picture,
        control: PlaybackControl::Resume,
    });
    adopt(&view, picture);
    tracker.wait_for("resumed timer never spawned", |t| t.spawned() == 2);
    assert_eq!(tracker.live(), 1);
    let wakeups_before_stop = rig.wakeups.load(Ordering::SeqCst);
    view.request_playback(PlaybackRequest::Control {
        picture,
        control: PlaybackControl::Stop,
    });
    tracker.wait_for("stopped timer never dropped", |t| t.is_dropped(1));
    assert_eq!(tracker.live(), 0);
    std::thread::sleep(Duration::from_millis(30));
    crate::images::service(&rig.resources);
    assert_eq!(
        rig.wakeups.load(Ordering::SeqCst),
        wakeups_before_stop + 1,
        "stopping emits no spurious timer wakeup"
    );

    // Restart while playing aborts the previous timer before arming the new one.
    view.request_playback(PlaybackRequest::Control {
        picture,
        control: PlaybackControl::Resume,
    });
    adopt(&view, picture);
    tracker.wait_for("third timer never spawned", |t| t.spawned() == 3);
    assert_eq!(tracker.live(), 1);
    rig.set(ms(500));
    view.request_playback(PlaybackRequest::Control {
        picture,
        control: PlaybackControl::Restart,
    });
    tracker.wait_for("restarted timer never dropped old sleep", |t| {
        t.is_dropped(2)
    });
    assert_eq!(tracker.live(), 0);
    adopt(&view, picture);
    tracker.wait_for("fourth timer never spawned", |t| t.spawned() == 4);
    assert_eq!(tracker.live(), 1);

    // End immediately aborts the active timer with zero wakeups.
    let wakeups_before_end = rig.wakeups.load(Ordering::SeqCst);
    view.request_playback(PlaybackRequest::End { picture });
    tracker.wait_for("ended timer never dropped", |t| t.is_dropped(3));
    assert_eq!(tracker.live(), 0);
    std::thread::sleep(Duration::from_millis(30));
    crate::images::service(&rig.resources);
    assert_eq!(rig.wakeups.load(Ordering::SeqCst), wakeups_before_end);

    // Dropping the view aborts any remaining picture timer with zero wakeups.
    let picture2 = play(&view, "app:///slow.png", policy(0, false));
    view.retain(&[PictureKey::Id(picture2)]);
    adopt(&view, picture2);
    tracker.wait_for("fifth timer never spawned", |t| t.spawned() == 5);
    assert_eq!(tracker.live(), 1);
    let wakeups_before_drop = rig.wakeups.load(Ordering::SeqCst);
    drop(view);
    tracker.wait_for("dropped-view timer never dropped", |t| t.is_dropped(4));
    assert_eq!(tracker.live(), 0);
    std::thread::sleep(Duration::from_millis(30));
    crate::images::service(&rig.resources);
    assert_eq!(rig.wakeups.load(Ordering::SeqCst), wakeups_before_drop);
}

#[test]
fn hiding_or_advancing_a_shared_url_animation_aborts_the_previous_sleep_immediately() {
    let rig = Rig::new();
    let tracker = SleepTracker::new();
    tracker.install(&rig);
    let (view, inbox) = rig.view();
    let slow = apng(0, &[(RED, 10_000), (GREEN, 20_000), (BLUE, 15_000)]);
    rig.load(&view, &inbox, "app:///slow.png", slow);

    let source = url("app:///slow.png");
    view.retain(std::slice::from_ref(&source));
    view.describe(&source, HINT).expect("drawn");
    tracker.wait_for("shared URL timer never spawned", |t| t.spawned() == 1);
    assert_eq!(tracker.live(), 1);
    rig.settle_held("app:///slow.png", &[1, 2]);

    // Advancing to the next frame replaces the armed timer and drops the previous one.
    rig.set(ms(10_000));
    view.describe(&source, HINT).expect("advanced to green");
    tracker.wait_for("old shared timer never dropped on advance", |t| {
        t.is_dropped(0) && t.spawned() == 2
    });
    assert_eq!(tracker.live(), 1);

    // Stopping draws of the URL aborts the pending 20s sleep immediately with zero wakeups.
    let wakeups_before_hide = rig.wakeups.load(Ordering::SeqCst);
    view.retain(&[]);
    tracker.wait_for("undrawn shared timer never dropped", |t| t.is_dropped(1));
    assert_eq!(tracker.live(), 0);
    std::thread::sleep(Duration::from_millis(30));
    crate::images::service(&rig.resources);
    assert_eq!(rig.wakeups.load(Ordering::SeqCst), wakeups_before_hide);
}
