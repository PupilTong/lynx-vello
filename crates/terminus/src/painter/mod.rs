//! The presenting painter: input routing, scrolling, composition, and one
//! draw target, over the frames a document commits.
//!
//! A [`Painter`] is `!Send` by construction, which makes the thread that
//! builds it the painting thread for its whole life; everything it owns is
//! touched from that thread alone. It knows nothing of how frames reach it
//! or where what it decides goes: its owner adopts frames into it, hands
//! it input, and delivers what it decides.
//!
//! The frame is baked unscrolled, as fragments plus a compose program, and
//! the painter composes it flat at its own offsets, so a scroll recomposes
//! and re-hit-tests without a commit.
//!
//! Becoming visible asks for a frame only after being occluded: a host
//! reports the occlusion state on every change of it, showing a window
//! included, and a window that was never occluded held no frame back.
//!
//! A window frame whose compose key and animation samples equal those the
//! window presented twice in a row (`Shown::Twice`) takes no swap-chain image
//! and renders nothing: it only samples. One present does not let a frame
//! skip, because wgpu drops a present's status: a present Vulkan rejects as
//! out of date shows only at the next acquire, which reports `Outdated`,
//! `Suboptimal` or `Lost`. So the first unchanged frame after a composition's
//! first present acquires and presents it again, and only the unchanged
//! frames after that one skip: an animation's delay or a `steps()` hold
//! renders its first two frames and skips the rest, and a plateau (the
//! unchanged frames after a change) shorter than two frames saves nothing, so
//! a composition that changes every second vsync renders on every vsync. A
//! running animation changes its composition every frame and never reaches
//! `Twice`, so its frames do not sample for the check. Leaving an acquired
//! image unpresented would not take the place of a skip, because wgpu's
//! Vulkan swap chain keeps a discarded image acquired. The check reads the
//! clock without waiting on the swap chain, and is skipped while a scroll
//! moves, since that frame's own ticks change the key; a frame that renders
//! acquires first and reads the clock after. The exception is a frame
//! `begin_draw` handed out without an image whose key changed before
//! `finish_draw` (a gesture tick that scrolls, for example): `finish_draw`
//! acquires then and renders at the clock read before that acquire. What a
//! capture composes counts as not presented. A redraw for a drawable that may
//! be lost or stale renders the composed list again, since the window keeps
//! no copy of what it presented, and so does a capture. `refresh` and the end
//! of an occlusion take one present, and so does a resize that keeps the
//! physical size. A resize to a new physical size recomposes, and so do lost
//! pixels, after which the next adoption describes the frame's bitmaps again
//! under a new revision: each takes the present of the change and, when a
//! later frame is drawn, its confirming present, as an attach does, which
//! drops the composition. A window that owes no further frame presents once
//! and stays at `Once`. The painter owns the surface and learns no present's
//! outcome, so a window host calls `refresh` when it learns of an output,
//! adapter, display-mode or HDR change.

mod gesture;
mod graphics;
mod images;
mod inertia;
mod motion;

use std::cell::Cell;
use std::fmt;
use std::marker::PhantomData;
use std::num::NonZeroU64;
use std::rc::Rc;
use std::sync::Arc;

use euclid::default::Vector2D;
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

pub use self::gesture::{
    ActiveChange, BoundaryChange, Emission, EmitEvent, GesturePolicy, GestureRouter, InputDecision,
    InputDecisions, RouterHost,
};
pub use self::graphics::WindowTarget;
use self::graphics::{AcquiredFrame, FrameAcquisition, WindowGraphics};
use self::inertia::{AutoScroll, Axis, BounceBack, ChainOutcome, DragTrack, Fling, Glide};
use self::motion::{ElasticStep, Motion, resolve_elastic_step, stretch_of, unwind_stretch};
use crate::clock::ClockInstant;
use crate::input::{InputEvent, InputKind, PointerId};
use crate::paint::display_list::{DisplayList, ImageRef, Texture};
use crate::peniko::Color;
use crate::render::gpu::{Headless, SharedGpu};
use crate::render::image::FrameImages;
use crate::scroll::{
    AutoScrollRequest, ChainLink, ScrollAxes, ScrollBehavior, ScrollRequest, drive_chain,
    settle_offset,
};
use crate::style::device::Device;
use crate::tree::document::NodeId;
use crate::visual::container_timing::{ContainerPaint, ContainerTimer};
use crate::visual::frame::SampledAnimations;
use crate::visual::{CommittedFrame, HitTarget};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    pub width: f32,
    pub height: f32,
    pub device_pixel_ratio: f32,
}

impl Viewport {
    #[must_use]
    pub const fn new(width: f32, height: f32) -> Self {
        Self {
            width,
            height,
            device_pixel_ratio: 1.0,
        }
    }

    #[must_use]
    pub const fn with_device_pixel_ratio(mut self, device_pixel_ratio: f32) -> Self {
        self.device_pixel_ratio = device_pixel_ratio;
        self
    }

    #[must_use]
    pub fn device(self, device_size: euclid::default::Size2D<f32>) -> Device {
        Device::new(
            self.width,
            self.height,
            self.device_pixel_ratio,
            device_size,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameSize {
    pub width: u32,
    pub height: u32,
}

impl FrameSize {
    pub fn for_viewport(
        width: f32,
        height: f32,
        device_pixel_ratio: f32,
    ) -> Result<Self, PainterError> {
        if !width.is_finite()
            || !height.is_finite()
            || !device_pixel_ratio.is_finite()
            || width <= 0.0
            || height <= 0.0
            || device_pixel_ratio <= 0.0
        {
            return Err(PainterError::Viewport(format!(
                "CSS size and device-pixel ratio must be finite and positive, got \
                 {width}\u{d7}{height} at {device_pixel_ratio}\u{d7}"
            )));
        }

        let physical_width = f64::from(width) * f64::from(device_pixel_ratio);
        let physical_height = f64::from(height) * f64::from(device_pixel_ratio);
        if physical_width > f64::from(MAX_RENDER_DIMENSION)
            || physical_height > f64::from(MAX_RENDER_DIMENSION)
        {
            return Err(PainterError::Viewport(format!(
                "the physical render target may not exceed \
                 {MAX_RENDER_DIMENSION}\u{d7}{MAX_RENDER_DIMENSION}, got \
                 {physical_width:.0}\u{d7}{physical_height:.0}"
            )));
        }

        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "finite positive values were bounded to the device texture limit immediately above"
        )]
        Ok(Self {
            width: physical_width.round().max(1.0) as u32,
            height: physical_height.round().max(1.0) as u32,
        })
    }
}

pub enum DrawTarget {
    Window(WindowTarget),
    Offscreen,
}

impl DrawTarget {
    #[must_use]
    pub fn window(target: impl Into<WindowTarget>) -> Self {
        Self::Window(target.into())
    }
}

impl fmt::Debug for DrawTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Window(_) => "DrawTarget::Window",
            Self::Offscreen => "DrawTarget::Offscreen",
        })
    }
}

const MAX_RENDER_DIMENSION: u32 = SharedGpu::LIMITS.max_texture_dimension_2d;

#[derive(Clone)]
pub struct Screenshot {
    pub size: FrameSize,
    pub pixels: Vec<u8>,
}

impl fmt::Debug for Screenshot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Screenshot")
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

type ComposeKey = (u64, u64, u64);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PainterError {
    Viewport(String),
    Gpu(String),
    Render(String),
}

impl fmt::Display for PainterError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Viewport(message) => write!(formatter, "invalid viewport: {message}"),
            Self::Gpu(message) => write!(formatter, "GPU operation failed: {message}"),
            Self::Render(message) => write!(formatter, "rendering failed: {message}"),
        }
    }
}

impl std::error::Error for PainterError {}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollEntry {
    pub offset: Vector2D<f32>,
    pub at: f64,
    pub rest: Option<Vector2D<f32>>,
    pub request: Option<NonZeroU64>,
    pub anchor_shift: Vector2D<f32>,
    pub reach: Vector2D<f32>,
}

#[derive(Debug)]
pub struct FrameClock {
    epoch: ClockInstant,
    #[cfg(any(test, feature = "painter-test-utils"))]
    pinned: Option<f64>,
}

impl FrameClock {
    #[must_use]
    pub fn new() -> Self {
        Self {
            epoch: ClockInstant::now(),
            #[cfg(any(test, feature = "painter-test-utils"))]
            pinned: None,
        }
    }

    pub fn rebase(&mut self, epoch: ClockInstant) {
        self.epoch = epoch;
    }

    #[must_use]
    pub fn now_seconds(&self) -> f64 {
        #[cfg(any(test, feature = "painter-test-utils"))]
        if let Some(seconds) = self.pinned {
            return seconds;
        }
        self.epoch.elapsed().as_secs_f64()
    }

    #[cfg(any(test, feature = "painter-test-utils"))]
    #[doc(hidden)]
    pub fn pin(&mut self, seconds: f64) {
        self.pinned = Some(seconds.max(0.0));
    }
}

impl Default for FrameClock {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod clock_tests {
    use super::FrameClock;

    #[test]
    fn the_clock_starts_near_zero_and_never_goes_back() {
        let clock = FrameClock::new();
        let first = clock.now_seconds();
        let second = clock.now_seconds();
        assert!((0.0..1.0).contains(&first), "the epoch is clock creation");
        assert!(second >= first, "and time only moves forward");
    }

    #[test]
    fn a_pinned_clock_holds_the_instant_a_test_named() {
        let mut clock = FrameClock::new();
        clock.pin(1.5);
        assert!((clock.now_seconds() - 1.5).abs() < 1e-9);
        clock.pin(1.75);
        assert!((clock.now_seconds() - 1.75).abs() < 1e-9);
    }

    #[test]
    fn a_pinned_clock_never_reports_negative_time() {
        let mut clock = FrameClock::new();
        clock.pin(-5.0);
        assert!((clock.now_seconds() - 0.0).abs() < f64::EPSILON);
    }
}

#[cfg(test)]
mod frame_size_tests {
    use super::{FrameSize, MAX_RENDER_DIMENSION};

    #[test]
    fn the_render_target_is_bounded_by_the_device_texture_limit() {
        assert_eq!(MAX_RENDER_DIMENSION, 8192);
        let edge = FrameSize::for_viewport(4096.0, 100.0, 2.0).expect("at the limit");
        assert_eq!((edge.width, edge.height), (8192, 200));
        let tall = FrameSize::for_viewport(100.0, 8192.0, 1.0).expect("at the limit");
        assert_eq!(tall.height, 8192);
        for (width, height, ratio) in [(8193.0, 100.0, 1.0), (100.0, 4097.0, 2.0)] {
            let error = FrameSize::for_viewport(width, height, ratio).unwrap_err();
            assert!(error.to_string().contains("8192"), "{error}");
        }
    }
}

const CANVAS: Color = Color::WHITE;

enum Output {
    #[cfg(feature = "painter-test-utils")]
    None,
    #[cfg_attr(
        target_arch = "wasm32",
        allow(
            dead_code,
            reason = "a browser view is refused this target at construction"
        )
    )]
    Offscreen(Box<Headless>),
    Window(Box<WindowGraphics>),
}

impl Output {
    async fn build(target: DrawTarget, frame_size: FrameSize) -> Result<Self, PainterError> {
        match target {
            DrawTarget::Window(target) => Ok(Self::Window(Box::new(
                WindowGraphics::new(target, frame_size).await?,
            ))),
            DrawTarget::Offscreen => Self::offscreen(),
        }
    }

    fn forget(&mut self) {
        match self {
            #[cfg(feature = "painter-test-utils")]
            Self::None => {}
            Self::Offscreen(gpu) => gpu.forget(),
            Self::Window(graphics) => graphics.forget_target(),
        }
    }

    fn forget_filters(&mut self) {
        match self {
            #[cfg(feature = "painter-test-utils")]
            Self::None => {}
            Self::Offscreen(gpu) => gpu.forget_filters(),
            Self::Window(graphics) => graphics.forget_filters(),
        }
    }

    #[cfg_attr(
        not(feature = "painter-test-utils"),
        expect(
            clippy::unnecessary_wraps,
            reason = "only the test-only target has no stack"
        )
    )]
    fn gpu(&self) -> Option<&Arc<SharedGpu>> {
        match self {
            #[cfg(feature = "painter-test-utils")]
            Self::None => None,
            Self::Offscreen(gpu) => Some(gpu.gpu()),
            Self::Window(graphics) => Some(graphics.gpu()),
        }
    }

    fn lost_pixels(&self) -> u64 {
        match self {
            #[cfg(feature = "painter-test-utils")]
            Self::None => 0,
            Self::Offscreen(gpu) => gpu.lost_pixels(),
            Self::Window(graphics) => graphics.lost_pixels(),
        }
    }

    fn prepare_vectors(
        &mut self,
        frame: &CommittedFrame,
        out: &mut Vec<Option<Texture>>,
    ) -> Result<(), PainterError> {
        out.clear();
        let baked = match self {
            #[cfg(feature = "painter-test-utils")]
            Self::None => return Ok(()),
            Self::Offscreen(gpu) => gpu
                .prepare_vectors(frame)
                .map_err(|error| PainterError::Gpu(error.to_string()))?,
            Self::Window(graphics) => graphics.prepare_vectors(frame)?,
        };
        out.extend(baked.iter().copied());
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one bake pre-step's full inputs: the frame, its two pixel tables, the three \
                  compose readings, and the table it fills"
    )]
    fn prepare_filters(
        &mut self,
        frame: &CommittedFrame,
        images: &[Option<ImageRef>],
        vectors: &[Option<Texture>],
        offset_of: &dyn Fn(&crate::visual::ScrollSlot) -> Option<Vector2D<f32>>,
        scroll_generation: u64,
        animation_now: Option<f64>,
        out: &mut Vec<Option<Texture>>,
    ) -> Result<(), PainterError> {
        out.clear();
        let baked = match self {
            #[cfg(feature = "painter-test-utils")]
            Self::None => return Ok(()),
            Self::Offscreen(gpu) => gpu
                .prepare_filters(
                    frame,
                    images,
                    vectors,
                    offset_of,
                    scroll_generation,
                    animation_now,
                    CANVAS,
                )
                .map_err(|error| PainterError::Gpu(error.to_string()))?,
            Self::Window(graphics) => graphics.prepare_filters(
                frame,
                images,
                vectors,
                offset_of,
                scroll_generation,
                animation_now,
            )?,
        };
        out.extend(baked.iter().copied());
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the fragment bake's full inputs: the frame, the target size, the filter table, \
                  the two compose readings, the frame time, and the plan it fills"
    )]
    fn prepare_fragments(
        &mut self,
        frame: &CommittedFrame,
        target: (u32, u32),
        filtered: &[Option<Texture>],
        offset_of: &dyn Fn(&crate::visual::ScrollSlot) -> Option<Vector2D<f32>>,
        animations: &SampledAnimations,
        now: f64,
        out: &mut crate::render::fragment_textures::OwnedFragmentPlan,
    ) -> Result<(), PainterError> {
        out.clear();
        let baked = match self {
            #[cfg(feature = "painter-test-utils")]
            Self::None => return Ok(()),
            Self::Offscreen(gpu) => gpu
                .prepare_fragments(frame, target, filtered, offset_of, animations, now)
                .map_err(|error| PainterError::Gpu(error.to_string()))?,
            Self::Window(graphics) => {
                graphics.prepare_fragments(frame, target, filtered, offset_of, animations, now)?
            }
        };
        out.copy_from(baked);
        Ok(())
    }

    fn render(&mut self, scene: &DisplayList, size: FrameSize) -> Result<(), PainterError> {
        match self {
            #[cfg(feature = "painter-test-utils")]
            Self::None => Ok(()),
            Self::Offscreen(gpu) => gpu
                .render_frame(scene, size.width, size.height, CANVAS)
                .map_err(|error| PainterError::Gpu(error.to_string())),
            Self::Window(_) => Ok(()),
        }
    }

    fn offscreen() -> Result<Self, PainterError> {
        #[cfg(target_arch = "wasm32")]
        return Err(PainterError::Gpu(
            "an offscreen target blocks the thread that builds it on a device \
             request; a browser Worker is the thread that would answer it"
                .to_owned(),
        ));
        #[cfg(not(target_arch = "wasm32"))]
        {
            let gpu = Headless::new().map_err(|error| PainterError::Gpu(error.to_string()))?;
            Ok(Self::Offscreen(Box::new(gpu)))
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct PresentedFrame {
    pub commit_id: u64,
    pub compose_start: ClockInstant,
    pub compose_end: ClockInstant,
    pub presented: ClockInstant,
}

#[derive(Clone, Copy)]
struct ComposeSpan {
    start: ClockInstant,
    end: ClockInstant,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Shown {
    Not,
    Once,
    Twice,
}

#[derive(Clone, Copy)]
struct Rendered {
    span: Option<ComposeSpan>,
}

#[derive(Clone, Copy, Debug)]
struct PaintTiming {
    enabled: bool,
    last_presented: Option<PresentedFrame>,
    first_paint: Option<PresentedFrame>,
    first_contentful_paint: Option<PresentedFrame>,
}

impl Default for PaintTiming {
    fn default() -> Self {
        Self {
            enabled: true,
            last_presented: None,
            first_paint: None,
            first_contentful_paint: None,
        }
    }
}

impl PaintTiming {
    fn forget(&mut self) {
        *self = Self {
            enabled: self.enabled,
            ..Self::default()
        };
    }

    fn note(&mut self, frame: &CommittedFrame, span: ComposeSpan, presented: ClockInstant) {
        let record = PresentedFrame {
            commit_id: frame.commit_id(),
            compose_start: span.start,
            compose_end: span.end,
            presented,
        };
        self.last_presented = Some(record);
        if self.first_paint.is_none() {
            self.first_paint = Some(record);
        }
        if self.first_contentful_paint.is_none() && frame.paints_content() {
            self.first_contentful_paint = Some(record);
        }
    }
}

pub struct Painter {
    viewport: Viewport,
    frame_size: FrameSize,
    output: Output,
    occluded: bool,
    render_failed: bool,
    frame: Option<Arc<CommittedFrame>>,
    redraw_pending: Cell<bool>,
    gesture: GestureRouter,
    clock: FrameClock,
    scroll_intents: ScrollIntents,
    composed: Option<(ComposeKey, FrameSize)>,
    composed_animations: Option<SampledAnimations>,
    shown: Cell<Shown>,
    composed_uses_frame_scene: bool,
    composed_scene: DisplayList,
    composed_filters: Vec<Option<Texture>>,
    composed_vectors: Vec<Option<Texture>>,
    composed_fragments: crate::render::fragment_textures::OwnedFragmentPlan,
    images: images::PainterImages,
    lost_pixels: u64,
    paint_timing: PaintTiming,
    container_timer: ContainerTimer,
    thread_bound: PhantomData<Rc<()>>,
}

impl fmt::Debug for Painter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Painter")
            .field("viewport", &self.viewport)
            .field("frame_size", &self.frame_size)
            .finish_non_exhaustive()
    }
}

#[must_use = "a window frame is presented by `Painter::finish_draw`"]
pub struct WindowFrame {
    acquired: Option<AcquiredFrame>,
    frame: Arc<CommittedFrame>,
    now: f64,
}

impl WindowFrame {
    #[must_use]
    pub const fn now(&self) -> f64 {
        self.now
    }
}

impl fmt::Debug for WindowFrame {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WindowFrame")
            .field("commit", &self.frame.commit_id())
            .field("now", &self.now)
            .finish_non_exhaustive()
    }
}

#[doc(hidden)]
#[cfg_attr(
    not(feature = "painter-test-utils"),
    expect(
        unreachable_pub,
        reason = "the link names it only for the test surface; a field of `Painter` otherwise"
    )
)]
#[derive(Debug)]
pub struct ScrollIntents {
    offsets: FxHashMap<NodeId, Vector2D<f32>>,
    rebased_commit: Option<u64>,
    snapped: FxHashMap<NodeId, Snapped>,
    generation: u64,
    gesture_origins: FxHashMap<(PointerId, NodeId), Vector2D<f32>>,
    flings: SmallVec<[Fling; 1]>,
    bounce_backs: SmallVec<[BounceBack; 2]>,
    glides: SmallVec<[Glide; 2]>,
    auto_scrolls: Vec<AutoScroll>,
    handled: FxHashMap<NodeId, NonZeroU64>,
    anchor_shifts: FxHashMap<NodeId, Vector2D<f32>>,
    drags: FxHashMap<PointerId, DragTrack>,
    wheel_steps: SmallVec<[(NodeId, f64); 1]>,
    changed: SmallVec<[NodeId; 2]>,
    posting: SmallVec<[(NodeId, ScrollEntry); 2]>,
}

#[derive(Debug, Clone, Copy)]
struct Snapped {
    x: Option<NodeId>,
    y: Option<NodeId>,
}

impl ScrollIntents {
    fn new() -> Self {
        Self {
            offsets: FxHashMap::default(),
            rebased_commit: None,
            snapped: FxHashMap::default(),
            generation: 0,
            gesture_origins: FxHashMap::default(),
            flings: SmallVec::new(),
            bounce_backs: SmallVec::new(),
            glides: SmallVec::new(),
            auto_scrolls: Vec::new(),
            handled: FxHashMap::default(),
            anchor_shifts: FxHashMap::default(),
            drags: FxHashMap::default(),
            wheel_steps: SmallVec::new(),
            changed: SmallVec::new(),
            posting: SmallVec::new(),
        }
    }

    fn leave(&mut self, frame: &CommittedFrame) {
        if self.rebased_commit != Some(frame.commit_id()) {
            return;
        }
        self.snapped.clear();
        for slot in frame.scroll_slots() {
            let (snap_x, snap_y) = frame.snap_axes(slot);
            if snap_x.is_none() && snap_y.is_none() {
                continue;
            }
            let offset = self.offsets.get(&slot.node).copied().unwrap_or(slot.offset);
            let x = snap_x.and_then(|snap| snap.snapped_area(offset.x));
            let y = snap_y.and_then(|snap| snap.snapped_area(offset.y));
            if x.is_some() || y.is_some() {
                self.snapped.insert(slot.node, Snapped { x, y });
            }
        }
    }

    fn rebase(&mut self, frame: &CommittedFrame, now: f64) {
        if self.rebased_commit == Some(frame.commit_id()) {
            return;
        }
        self.rebased_commit = Some(frame.commit_id());
        let mut shifts: SmallVec<[(NodeId, Vector2D<f32>); 2]> = SmallVec::new();
        for slot in frame.scroll_slots() {
            let applied = self
                .anchor_shifts
                .entry(slot.node)
                .or_insert(slot.anchor_shift);
            let shift = slot.anchor_shift - *applied;
            *applied = slot.anchor_shift;
            if shift != Vector2D::zero()
                && let Some(offset) = self.offsets.get_mut(&slot.node)
            {
                *offset += shift;
                shifts.push((slot.node, shift));
            }
        }
        self.anchor_shifts
            .retain(|node, _| frame.slot_of(*node).is_some());
        let changed = &mut self.changed;
        self.offsets.retain(|node, offset| {
            let Some(slot) = frame.slot_of(*node) else {
                return false;
            };
            let slot = &frame.scroll_slots()[slot as usize];
            let (period_x, period_y) = slot.wrap_period();
            let wrapped = slot.wrap(*offset);
            let axis = |value: f32,
                        wrapped: f32,
                        max: f32,
                        extent: f32,
                        bounces: bool,
                        period: Option<f32>| {
                match period {
                    Some(_) => wrapped,
                    None => clamp_intent_axis(value, max, extent, bounces),
                }
            };
            let brought = Vector2D::new(
                axis(
                    offset.x,
                    wrapped.x,
                    slot.max_offset.x,
                    slot.scrollport.width,
                    slot.bounce.x,
                    period_x,
                ),
                axis(
                    offset.y,
                    wrapped.y,
                    slot.max_offset.y,
                    slot.scrollport.height,
                    slot.bounce.y,
                    period_y,
                ),
            );
            if brought != *offset {
                let shift = |value: f32, brought: f32, period: Option<f32>| {
                    if period.is_some() && value.is_finite() {
                        brought - value
                    } else {
                        0.0
                    }
                };
                let shift = Vector2D::new(
                    shift(offset.x, brought.x, period_x),
                    shift(offset.y, brought.y, period_y),
                );
                if shift != Vector2D::zero() {
                    shifts.push((*node, shift));
                }
                *offset = brought;
                note_changed(changed, *node);
            }
            *offset != slot.offset
        });
        self.gesture_origins
            .retain(|(_, node), _| frame.slot_of(*node).is_some());
        for (node, shift) in shifts {
            self.shift_motion(node, shift);
        }
        self.retain_motion(frame);
        self.apply_requests(frame, now);
        self.settle_at_rest(frame);
    }

    fn apply_requests(&mut self, frame: &CommittedFrame, now: f64) {
        if !self.handled.is_empty() {
            self.handled
                .retain(|node, _| frame.slot_of(*node).is_some());
        }
        let auto_scrolls: SmallVec<[(NodeId, AutoScrollRequest); 1]> = frame
            .auto_scroll_requests()
            .iter()
            .filter(|(node, request)| {
                self.handled
                    .get(node)
                    .is_none_or(|handled| *handled < request.serial)
            })
            .copied()
            .collect();
        for slot in frame.scroll_slots() {
            let Some(request) = slot.request else {
                continue;
            };
            if self
                .handled
                .get(&slot.node)
                .is_some_and(|handled| *handled >= request.serial)
            {
                continue;
            }
            self.handled.insert(slot.node, request.serial);
            self.apply_request(frame, slot, request, now);
        }
        for (node, request) in auto_scrolls {
            let handled = self.handled.entry(node).or_insert(request.serial);
            *handled = (*handled).max(request.serial);
            self.apply_auto_scroll(node, request);
        }
    }

    fn apply_request(
        &mut self,
        frame: &CommittedFrame,
        slot: &crate::visual::ScrollSlot,
        request: ScrollRequest,
        now: f64,
    ) {
        let node = slot.node;
        if request.yields_to_pointer && self.is_held(node) {
            note_changed(&mut self.changed, node);
            return;
        }
        self.stop_flings_and_bounces_on(frame, node, now);
        self.snapped.remove(&node);
        let live = self.offsets.get(&node).copied().unwrap_or(slot.offset);
        match request.behavior {
            ScrollBehavior::Instant => {
                self.stop_glides(node);
                for ((_, held), origin) in &mut self.gesture_origins {
                    if *held == node {
                        *origin = request.target;
                    }
                }
                if request.target == slot.offset {
                    self.offsets.remove(&node);
                } else {
                    self.offsets.insert(node, request.target);
                }
            }
            ScrollBehavior::Smooth => {
                let (snap_x, snap_y) = frame.snap_axes(slot);
                let target = settle_offset(
                    request.target,
                    request.target,
                    slot.scrollport,
                    snap_x,
                    snap_y,
                );
                let target = nearest_copy(slot, live, target);
                self.glide_to_or_keep(frame, node, live, target, now);
            }
        }
        note_changed(&mut self.changed, node);
        self.generation += 1;
    }

    fn settle_at_rest(&mut self, frame: &CommittedFrame) {
        let mut snapped = std::mem::take(&mut self.snapped);
        for slot in frame.scroll_slots() {
            if self.is_held(slot.node)
                || self.is_bouncing(slot.node)
                || self.is_gliding(slot.node)
                || self.has_auto_scroll(slot.node)
            {
                continue;
            }
            if let Some(snapped) = snapped.get(&slot.node) {
                self.follow_snapped(frame, slot, *snapped);
            }
            self.settle_node_at_rest(frame, slot);
        }
        snapped.clear();
        self.snapped = snapped;
    }

    fn follow_snapped(
        &mut self,
        frame: &CommittedFrame,
        slot: &crate::visual::ScrollSlot,
        snapped: Snapped,
    ) {
        let (snap_x, snap_y) = frame.snap_axes(slot);
        let offset = self.offsets.get(&slot.node).copied().unwrap_or(slot.offset);
        let axis =
            |area: Option<NodeId>, snap: Option<crate::scroll::SnapAxis<'_>>, offset: f32| {
                area.zip(snap)
                    .and_then(|(area, snap)| snap.position_of(area, offset))
                    .unwrap_or(offset)
            };
        let followed = slot.wrap(Vector2D::new(
            axis(snapped.x, snap_x, offset.x),
            axis(snapped.y, snap_y, offset.y),
        ));
        if followed != offset {
            self.write(slot.node, followed);
            self.generation += 1;
        }
    }

    fn settle_node_at_rest(&mut self, frame: &CommittedFrame, slot: &crate::visual::ScrollSlot) {
        let (snap_x, snap_y) = frame.snap_axes(slot);
        if snap_x.is_none() && snap_y.is_none() {
            return;
        }
        let offset = self.offsets.get(&slot.node).copied().unwrap_or(slot.offset);
        let settled = settle_stretch_aware(offset, offset, slot, snap_x, snap_y);
        if settled != offset {
            self.write(slot.node, settled);
            self.generation += 1;
        }
    }

    fn settle(&mut self, frame: &CommittedFrame, pointer: PointerId, now: f64) {
        self.rebase(frame, now);
        let held: SmallVec<[(NodeId, Vector2D<f32>); 2]> = self
            .gesture_origins
            .iter()
            .filter(|((held_by, _), _)| *held_by == pointer)
            .map(|((_, node), origin)| (*node, *origin))
            .collect();
        for (node, origin) in held {
            self.gesture_origins.remove(&(pointer, node));
            let Some(index) = frame.slot_of(node) else {
                continue;
            };
            note_changed(&mut self.changed, node);
            let slot = &frame.scroll_slots()[index as usize];
            let (snap_x, snap_y) = frame.snap_axes(slot);
            let offset = self.offsets.get(&node).copied().unwrap_or(slot.offset);
            let settled = settle_stretch_aware(origin, offset, slot, snap_x, snap_y);
            self.glide_to(frame, node, offset, settled, now);
        }
    }

    fn chain(
        &mut self,
        frame: &CommittedFrame,
        from: NodeId,
        delta: Vector2D<f32>,
        motion: Motion,
        pointer: Option<PointerId>,
        at: f64,
    ) -> ChainOutcome {
        self.rebase(frame, at);
        if motion == Motion::Drag
            && let Some(pointer) = pointer
        {
            self.track_drag(frame, pointer, from, delta, at);
        }
        let slots = frame.scroll_slots();
        let Some(start) = frame.slot_of(from) else {
            return ChainOutcome::default();
        };
        let mut indices: SmallVec<[u32; 4]> = SmallVec::new();
        let mut links: SmallVec<[ChainLink; 4]> = SmallVec::new();
        let mut current = Some(start);
        while let Some(index) = current {
            let slot = &slots[index as usize];
            indices.push(index);
            links.push(slot.link());
            current = slot.parent;
        }
        let mut stretched = ScrollAxes::NONE;
        let mut unwound = Vector2D::zero();
        let mut delta = delta;
        for axis in Axis::BOTH {
            if axis.of(delta) == 0.0 {
                continue;
            }
            for &index in &indices {
                let slot = &slots[index as usize];
                if !axis.flag(slot.bounce) {
                    continue;
                }
                let offset = self.offsets.get(&slot.node).copied().unwrap_or(slot.offset);
                let (applied, absorbed) = unwind_stretch(
                    motion,
                    axis.of(offset),
                    axis.of(delta),
                    axis.of(slot.max_offset),
                    axis.extent(slot.scrollport),
                );
                if absorbed == 0.0 {
                    continue;
                }
                let mut moved = offset;
                axis.set(&mut moved, applied);
                if let Some(pointer) = pointer {
                    self.gesture_origins
                        .entry((pointer, slot.node))
                        .or_insert(offset);
                }
                if motion == Motion::Wheel {
                    self.stop_glides(slot.node);
                    self.note_wheel_step(slot.node, at);
                } else {
                    self.end_wheel_steps(slot.node);
                }
                self.write(slot.node, moved);
                if stretch_of(applied, axis.of(slot.max_offset)) != 0.0 {
                    axis.raise(&mut stretched);
                }
                axis.set(&mut unwound, absorbed);
                let remaining = axis.of(delta) - absorbed;
                axis.set(&mut delta, remaining);
                break;
            }
        }
        let consumed = drive_chain(&links, delta, |link, admitted| {
            let slot = &slots[indices[link] as usize];
            let offset = self.offsets.get(&slot.node).copied().unwrap_or(slot.offset);
            let step = slot_step(frame, slot, motion, offset, admitted);
            stretched.x |= step.stretched.x;
            stretched.y |= step.stretched.y;
            if step.applied != offset {
                if let Some(pointer) = pointer {
                    self.gesture_origins
                        .entry((pointer, slot.node))
                        .or_insert(offset);
                }
                if motion == Motion::Wheel {
                    self.stop_glides(slot.node);
                    self.note_wheel_step(slot.node, at);
                } else {
                    self.end_wheel_steps(slot.node);
                }
                self.write(slot.node, step.applied);
            }
            step.absorbed
        });
        let outcome = ChainOutcome {
            absorbed: unwound + consumed.map_or_else(Vector2D::zero, |(_, absorbed)| absorbed),
            stretched,
        };
        if outcome.consumed() {
            self.generation += 1;
            self.retain_motion(frame);
        }
        outcome
    }

    #[must_use]
    fn offset_for(&self, node: NodeId) -> Option<Vector2D<f32>> {
        self.offsets.get(&node).copied()
    }

    fn write(&mut self, node: NodeId, offset: Vector2D<f32>) {
        self.offsets.insert(node, offset);
        note_changed(&mut self.changed, node);
    }

    fn drain_changed(
        &mut self,
        frame: Option<&CommittedFrame>,
        at: f64,
    ) -> smallvec::Drain<'_, [(NodeId, ScrollEntry); 2]> {
        let mut posting = std::mem::take(&mut self.posting);
        if let Some(frame) = frame {
            for &node in &self.changed {
                let Some(index) = frame.slot_of(node) else {
                    continue;
                };
                let slot = &frame.scroll_slots()[index as usize];
                let live = slot.wrap(self.offsets.get(&node).copied().unwrap_or(slot.offset));
                let wrap = wrap_axes(slot);
                let axis = |value: f32, max: f32, wraps: bool| {
                    if wraps {
                        value
                    } else {
                        clamp_scroll_axis(value, max)
                    }
                };
                let offset = Vector2D::new(
                    axis(live.x, slot.max_offset.x, wrap.x),
                    axis(live.y, slot.max_offset.y, wrap.y),
                );
                let moving = self.is_held(node)
                    || self.is_flinging(frame, node)
                    || self.is_bouncing(node)
                    || self.is_gliding(node)
                    || self.is_auto_scrolling_node(frame, node)
                    || self.is_wheeling(node);
                posting.push((
                    node,
                    ScrollEntry {
                        offset,
                        at,
                        rest: (!moving).then_some(offset),
                        request: self.handled.get(&node).copied(),
                        anchor_shift: self
                            .anchor_shifts
                            .get(&node)
                            .copied()
                            .unwrap_or(slot.anchor_shift),
                        reach: self.reach_of(frame, slot, offset),
                    },
                ));
            }
        }
        self.changed.clear();
        self.posting = posting;
        self.posting.drain(..)
    }
}

fn note_changed(changed: &mut SmallVec<[NodeId; 2]>, node: NodeId) {
    if !changed.contains(&node) {
        changed.push(node);
    }
}

fn clamp_scroll_axis(value: f32, max: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, max)
    } else {
        0.0
    }
}

fn slot_step(
    frame: &CommittedFrame,
    slot: &crate::visual::ScrollSlot,
    motion: Motion,
    offset: Vector2D<f32>,
    admitted: Vector2D<f32>,
) -> ElasticStep {
    let (snap_x, snap_y) = frame.snap_axes(slot);
    resolve_elastic_step(
        motion,
        offset,
        admitted,
        slot.max_offset,
        slot.scrollport,
        slot.bounce,
        wrap_axes(slot),
        snap_x,
        snap_y,
    )
}

fn nearest_copy(
    slot: &crate::visual::ScrollSlot,
    live: Vector2D<f32>,
    target: Vector2D<f32>,
) -> Vector2D<f32> {
    let (period_x, period_y) = slot.wrap_period();
    let axis = |live: f32, target: f32, period: Option<f32>| match period {
        Some(period) if target - live > period / 2.0 => target - period,
        Some(period) if target - live < -period / 2.0 => target + period,
        _ => target,
    };
    Vector2D::new(
        axis(live.x, target.x, period_x),
        axis(live.y, target.y, period_y),
    )
}

fn wrap_axes(slot: &crate::visual::ScrollSlot) -> ScrollAxes {
    let (x, y) = slot.wrap_period();
    ScrollAxes {
        x: x.is_some(),
        y: y.is_some(),
    }
}

fn clamp_intent_axis(value: f32, max: f32, extent: f32, bounces: bool) -> f32 {
    if !value.is_finite() {
        return 0.0;
    }
    if bounces {
        value.clamp(-extent, max + extent)
    } else {
        value.clamp(0.0, max)
    }
}

fn settle_stretch_aware(
    start: Vector2D<f32>,
    offset: Vector2D<f32>,
    slot: &crate::visual::ScrollSlot,
    snap_x: Option<crate::scroll::SnapAxis<'_>>,
    snap_y: Option<crate::scroll::SnapAxis<'_>>,
) -> Vector2D<f32> {
    let wrap = wrap_axes(slot);
    let start_axis = |value: f32, max: f32, wraps: bool| {
        if wraps && value.is_finite() {
            value
        } else {
            clamp_scroll_axis(value, max)
        }
    };
    let start = Vector2D::new(
        start_axis(start.x, slot.max_offset.x, wrap.x),
        start_axis(start.y, slot.max_offset.y, wrap.y),
    );
    let stretched_x = !wrap.x && stretch_of(offset.x, slot.max_offset.x) != 0.0;
    let stretched_y = !wrap.y && stretch_of(offset.y, slot.max_offset.y) != 0.0;
    let settled = settle_offset(
        start,
        Vector2D::new(
            if stretched_x { start.x } else { offset.x },
            if stretched_y { start.y } else { offset.y },
        ),
        slot.scrollport,
        snap_x,
        snap_y,
    );
    Vector2D::new(
        if stretched_x { offset.x } else { settled.x },
        if stretched_y { offset.y } else { settled.y },
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "one frame's whole path to a display list: the target's bake caches, the three \
              compose buffers, the frame, and the pixel table it draws from"
)]
fn prepare_and_compose(
    output: &mut Output,
    buffer: &mut DisplayList,
    filtered: &mut Vec<Option<Texture>>,
    vectors: &mut Vec<Option<Texture>>,
    fragments: &mut crate::render::fragment_textures::OwnedFragmentPlan,
    intents: &ScrollIntents,
    frame: &CommittedFrame,
    images: &[Option<ImageRef>],
    size: FrameSize,
    now: f64,
    animation_now: Option<f64>,
    sampled: Option<&SampledAnimations>,
) -> Result<bool, PainterError> {
    if frame.draws_vectors() {
        output.prepare_vectors(frame, vectors)?;
    } else {
        vectors.clear();
    }
    output.prepare_filters(
        frame,
        images,
        vectors,
        &|slot| intents.offset_for(slot.node),
        intents.generation,
        animation_now,
        filtered,
    )?;
    if intents.offsets.is_empty() && animation_now.is_none() && frame.scene().is_some() {
        fragments.clear();
        Ok(true)
    } else {
        let offset_of = |slot: &crate::visual::ScrollSlot| intents.offset_for(slot.node);
        let owned_sampled;
        let sampled = if let Some(sampled) = sampled {
            sampled
        } else {
            owned_sampled = frame.sample_composed_animations(&offset_of, animation_now);
            &owned_sampled
        };
        output.prepare_fragments(
            frame,
            (size.width, size.height),
            filtered,
            &offset_of,
            sampled,
            now,
            fragments,
        )?;
        buffer.reset();
        frame.compose_target_with_fragments_into(
            buffer,
            (size.width, size.height),
            images,
            filtered,
            vectors,
            fragments.as_ref(),
            &offset_of,
            sampled,
        );
        Ok(false)
    }
}

fn cached_scene<'a>(
    uses_frame_scene: bool,
    composed_scene: &'a DisplayList,
    frame: &'a CommittedFrame,
) -> &'a DisplayList {
    if uses_frame_scene {
        frame.scene().expect("cached compose used frame.scene()")
    } else {
        composed_scene
    }
}

fn route_published(
    frame: Option<&CommittedFrame>,
    intents: &ScrollIntents,
    event: &InputEvent,
    animation_now: Option<f64>,
) -> Option<HitTarget> {
    if matches!(event.kind, InputKind::Key { .. }) {
        return None;
    }
    let finite = event.position.x.is_finite()
        && event.position.y.is_finite()
        && match event.kind {
            InputKind::Wheel { delta } => delta.x.is_finite() && delta.y.is_finite(),
            _ => true,
        };
    if !finite {
        debug_assert!(false, "host input events must be finite, got {event:?}");
        return None;
    }
    frame?.hit(
        event.position,
        &|slot| intents.offset_for(slot.node),
        animation_now,
    )
}

impl Painter {
    pub async fn new(
        target: DrawTarget,
        width: f32,
        height: f32,
        device_pixel_ratio: f32,
        gestures: GesturePolicy,
    ) -> Result<Self, PainterError> {
        let frame_size = FrameSize::for_viewport(width, height, device_pixel_ratio)?;
        let viewport = Viewport::new(width, height).with_device_pixel_ratio(device_pixel_ratio);
        let output = Output::build(target, frame_size).await?;
        Ok(Self::with_output(viewport, frame_size, output, gestures))
    }

    fn with_output(
        viewport: Viewport,
        frame_size: FrameSize,
        output: Output,
        gestures: GesturePolicy,
    ) -> Self {
        Self {
            viewport,
            frame_size,
            output,
            occluded: false,
            render_failed: false,
            frame: None,
            redraw_pending: Cell::new(false),
            gesture: GestureRouter::new(gestures),
            clock: FrameClock::new(),
            scroll_intents: ScrollIntents::new(),
            composed: None,
            composed_animations: None,
            shown: Cell::new(Shown::Not),
            composed_uses_frame_scene: false,
            composed_scene: DisplayList::new(),
            composed_filters: Vec::new(),
            composed_vectors: Vec::new(),
            composed_fragments: crate::render::fragment_textures::OwnedFragmentPlan::default(),
            images: images::PainterImages::default(),
            lost_pixels: 0,
            paint_timing: PaintTiming::default(),
            container_timer: ContainerTimer::default(),
            thread_bound: PhantomData,
        }
    }

    #[must_use]
    pub const fn viewport(&self) -> Viewport {
        self.viewport
    }

    #[must_use]
    pub const fn frame_size(&self) -> FrameSize {
        self.frame_size
    }

    #[must_use]
    pub const fn presents_to_window(&self) -> bool {
        matches!(self.output, Output::Window(_))
    }

    #[must_use]
    pub const fn is_offscreen(&self) -> bool {
        matches!(self.output, Output::Offscreen(_))
    }

    #[must_use]
    pub const fn has_failed(&self) -> bool {
        self.render_failed
    }

    #[must_use]
    pub const fn is_occluded(&self) -> bool {
        self.occluded
    }

    pub fn rebase_clock(&mut self, epoch: ClockInstant) {
        self.clock.rebase(epoch);
    }

    #[must_use]
    pub fn now_seconds(&self) -> f64 {
        self.clock.now_seconds()
    }

    #[must_use]
    pub fn frame(&self) -> Option<&Arc<CommittedFrame>> {
        self.frame.as_ref()
    }

    pub fn adopt<S>(&mut self, frame: Option<Arc<CommittedFrame>>, store: Option<&S>) -> bool
    where
        S: FrameImages + ?Sized,
    {
        self.images.bind(self.output.gpu());
        let commit = frame.as_ref().map(|frame| frame.commit_id());
        let mut described = false;
        if commit != self.frame.as_ref().map(|frame| frame.commit_id()) {
            if let Some(incoming) = frame.as_deref()
                && !self.images.holds(incoming.commit_id())
            {
                let Some(store) = store else {
                    self.images.orphan();
                    self.images.release_held(None::<&S>);
                    return false;
                };
                self.images.resolve(incoming, store);
                described = true;
            }
            if let Some(outgoing) = self.frame.as_deref() {
                self.scroll_intents.leave(outgoing);
            }
            self.redraw_pending.set(true);
        } else if self.images.is_stale()
            && let Some(store) = store
            && let Some(current) = frame.as_deref()
        {
            self.images.resolve(current, store);
            described = true;
            self.output.forget_filters();
            self.redraw_pending.set(true);
        }
        self.frame = frame;
        match store {
            Some(store) if !described && self.images.refresh(store) => {
                self.redraw_pending.set(true);
            }
            Some(_) => {}
            None => self.images.orphan(),
        }
        self.images.release_held(store);
        true
    }

    #[must_use]
    pub fn awaits_pictures(&self) -> bool {
        self.images.awaits()
    }

    pub fn forget_view(&mut self) {
        self.frame = None;
        self.scroll_intents = ScrollIntents::new();
        self.gesture = GestureRouter::new(self.gesture.policy());
        self.images.forget();
        self.paint_timing.forget();
        self.container_timer.forget();
    }

    pub fn set_presentation_timing(&mut self, enabled: bool) {
        self.paint_timing.enabled = enabled;
    }

    #[must_use]
    pub const fn presentation_timing(&self) -> bool {
        self.paint_timing.enabled
    }

    #[must_use]
    pub const fn last_presented(&self) -> Option<PresentedFrame> {
        self.paint_timing.last_presented
    }

    #[must_use]
    pub const fn first_paint(&self) -> Option<PresentedFrame> {
        self.paint_timing.first_paint
    }

    #[must_use]
    pub const fn first_contentful_paint(&self) -> Option<PresentedFrame> {
        self.paint_timing.first_contentful_paint
    }

    pub fn forget_target(&mut self) {
        self.invalidate_composed();
        self.composed_filters.clear();
        self.composed_vectors.clear();
        self.output.forget();
    }

    #[must_use]
    pub fn is_animating(&self, frame_demand: impl FnOnce() -> bool) -> bool {
        self.frame
            .as_ref()
            .is_some_and(|frame| frame.animations_active())
            || frame_demand()
            || self.gesture.needs_frame()
            || self.scroll_intents.is_animating()
            || self
                .frame
                .as_ref()
                .is_some_and(|frame| self.scroll_intents.is_auto_scrolling(frame))
    }

    #[must_use]
    pub fn owes_frame(&self, frame_demand: impl FnOnce() -> bool) -> bool {
        if self.render_failed || self.occluded || !self.presents_to_window() {
            return false;
        }
        self.is_animating(frame_demand) || self.redraw_pending.get()
    }

    pub fn route_input(
        &mut self,
        event: &InputEvent,
        host: &impl RouterHost,
        emits: &mut Vec<Emission>,
    ) -> f64 {
        let at = self.clock.now_seconds();
        let mut decisions = InputDecisions::new();
        if matches!(event.kind, InputKind::Key { .. }) {
            self.gesture.on_input(event, None, at, host, &mut decisions);
            self.apply_decisions(&mut decisions, None, at, emits);
            return at;
        }
        let adopted = self.frame.clone();
        if let Some(frame) = &adopted {
            self.scroll_intents.rebase(frame, at);
        }
        let generation = self.scroll_intents.generation;
        let frame = adopted.as_deref();
        let animation_now = frame.and_then(|frame| frame.has_exported_curves().then_some(at));
        let target = route_published(frame, &self.scroll_intents, event, animation_now);
        self.gesture
            .on_input(event, target, at, host, &mut decisions);
        self.apply_decisions(&mut decisions, frame, at, emits);
        if self.gesture.needs_frame() || self.scroll_intents.generation != generation {
            self.redraw_pending.set(true);
        }
        at
    }

    pub fn apply_decisions(
        &mut self,
        decisions: &mut InputDecisions,
        frame: Option<&CommittedFrame>,
        at_seconds: f64,
        emits: &mut Vec<Emission>,
    ) {
        let Self {
            gesture,
            scroll_intents,
            ..
        } = self;
        for decision in decisions.drain(..) {
            match decision {
                InputDecision::Scroll {
                    pointer,
                    from,
                    delta,
                } => {
                    let motion = match pointer {
                        Some(_) => Motion::Drag,
                        None => Motion::Wheel,
                    };
                    let consumed = frame.is_some_and(|frame| {
                        scroll_intents
                            .chain(frame, from, delta, motion, pointer, at_seconds)
                            .consumed()
                    });
                    if consumed
                        && let Some(pointer) = pointer
                        && let Some(change) = gesture.note_scroll_consumed(pointer)
                    {
                        emits.push(Emission::Active(change));
                    }
                }
                InputDecision::ScrollEnd { pointer } => {
                    if let Some(frame) = frame {
                        scroll_intents.end_drag(frame, pointer, at_seconds);
                    }
                }
                InputDecision::Emit(event) => emits.push(Emission::Event(event)),
                InputDecision::Active(change) => emits.push(Emission::Active(change)),
                InputDecision::Boundary(change) => emits.push(Emission::Boundary(change)),
            }
        }
    }

    pub fn tick_gestures(&mut self, now: f64, host: &impl RouterHost, emits: &mut Vec<Emission>) {
        let adopted = self.frame.clone();
        let mut decisions = InputDecisions::new();
        self.gesture.on_tick(now, host, &mut decisions);
        self.apply_decisions(&mut decisions, adopted.as_deref(), now, emits);
    }

    pub fn tick_scroll(&mut self, now: f64) {
        if let Some(frame) = &self.frame {
            self.scroll_intents.tick(frame, now);
        }
    }

    pub fn rebase_scroll(&mut self, now: f64) {
        if let Some(frame) = &self.frame {
            self.scroll_intents.rebase(frame, now);
        }
    }

    #[must_use]
    pub fn scroll_changed(&self) -> bool {
        !self.scroll_intents.changed.is_empty()
    }

    pub fn discard_changed(&mut self) {
        self.scroll_intents.changed.clear();
    }

    pub fn drain_changed(&mut self, at: f64) -> impl Iterator<Item = (NodeId, ScrollEntry)> + '_ {
        self.scroll_intents.drain_changed(self.frame.as_deref(), at)
    }

    pub fn refresh(&self) {
        if self.shown.get() == Shown::Twice {
            self.shown.set(Shown::Once);
        }
        self.redraw_pending.set(true);
    }

    pub fn take_redraw(&self) -> bool {
        self.redraw_pending.replace(false)
    }

    pub fn set_occluded(&mut self, occluded: bool) {
        let shown = self.occluded && !occluded;
        self.occluded = occluded;
        if shown {
            self.refresh();
        }
    }

    pub fn resize(
        &mut self,
        width: f32,
        height: f32,
        device_pixel_ratio: f32,
    ) -> Result<bool, PainterError> {
        let next_size = FrameSize::for_viewport(width, height, device_pixel_ratio)?;
        let moved = self.viewport.width.to_bits() != width.to_bits()
            || self.viewport.height.to_bits() != height.to_bits()
            || self.viewport.device_pixel_ratio.to_bits() != device_pixel_ratio.to_bits();
        if !moved {
            return Ok(false);
        }
        self.viewport = Viewport::new(width, height).with_device_pixel_ratio(device_pixel_ratio);
        self.frame_size = next_size;
        self.refresh();
        Ok(true)
    }

    fn invalidate_composed(&mut self) {
        self.composed = None;
        self.composed_animations = None;
        self.shown.set(Shown::Not);
        self.composed_uses_frame_scene = false;
    }

    fn sync_lost_pixels(&mut self) {
        let lost = self.output.lost_pixels();
        if lost != self.lost_pixels {
            self.lost_pixels = lost;
            if !self.images.is_stale() {
                self.images.mark_stale();
                self.refresh();
            }
        }
    }

    fn render_frame(
        &mut self,
        frame: &CommittedFrame,
        key: ComposeKey,
        now: f64,
        force: bool,
    ) -> Result<Option<Rendered>, PainterError> {
        self.render_frame_with(frame, key, now, force, None)
    }

    fn render_frame_with(
        &mut self,
        frame: &CommittedFrame,
        key: ComposeKey,
        now: f64,
        force: bool,
        acquired: Option<AcquiredFrame>,
    ) -> Result<Option<Rendered>, PainterError> {
        let size = self.frame_size;
        let animation_now = frame.has_live_curves().then_some(now);
        let cache_hit = self.composed == Some((key, size)) && !force;
        let sampled = animation_now.map(|now| {
            frame.sample_composed_animations(
                &|slot| self.scroll_intents.offset_for(slot.node),
                Some(now),
            )
        });
        let unchanged = cache_hit
            && match &sampled {
                None => true,
                Some(sampled) => self.composed_animations.as_ref() == Some(sampled),
            };
        if unchanged {
            return match acquired {
                Some(acquired) => self.present_composed(frame, acquired),
                None => Ok(None),
            };
        }
        let start = self.paint_timing.enabled.then(ClockInstant::now);
        let Self {
            output,
            composed_scene,
            composed_filters,
            composed_vectors,
            composed_fragments,
            scroll_intents,
            images,
            ..
        } = &mut *self;
        let composed = prepare_and_compose(
            output,
            composed_scene,
            composed_filters,
            composed_vectors,
            composed_fragments,
            scroll_intents,
            frame,
            images.resolved(),
            size,
            now,
            animation_now,
            sampled.as_ref(),
        );
        let uses_frame_scene = match composed {
            Ok(uses_frame_scene) => uses_frame_scene,
            Err(error) => {
                self.sync_lost_pixels();
                self.invalidate_composed();
                return Err(error);
            }
        };
        let scene = cached_scene(uses_frame_scene, composed_scene, frame);
        let presents = acquired.is_some();
        let rendered = match acquired {
            Some(acquired) => {
                let Output::Window(graphics) = output else {
                    unreachable!("a window frame is only begun on a window");
                };
                graphics.render_and_present(scene, acquired)
            }
            None => output.render(scene, size),
        };
        self.sync_lost_pixels();
        match rendered {
            Ok(()) => {
                let span = start.map(|start| ComposeSpan {
                    start,
                    end: ClockInstant::now(),
                });
                self.composed = Some((key, size));
                self.composed_animations = sampled;
                self.shown
                    .set(if presents { Shown::Once } else { Shown::Not });
                self.composed_uses_frame_scene = uses_frame_scene;
                Ok(Some(Rendered { span }))
            }
            Err(error) => {
                self.invalidate_composed();
                Err(error)
            }
        }
    }

    fn present_composed(
        &mut self,
        frame: &CommittedFrame,
        acquired: AcquiredFrame,
    ) -> Result<Option<Rendered>, PainterError> {
        let start = self.paint_timing.enabled.then(ClockInstant::now);
        let Output::Window(graphics) = &mut self.output else {
            unreachable!("a window frame is only begun on a window");
        };
        let scene = cached_scene(self.composed_uses_frame_scene, &self.composed_scene, frame);
        let rendered = graphics.render_and_present(scene, acquired);
        self.shown.set(match (&rendered, self.shown.get()) {
            (Err(_), _) => Shown::Not,
            (Ok(()), Shown::Not) => Shown::Once,
            (Ok(()), Shown::Once | Shown::Twice) => Shown::Twice,
        });
        self.sync_lost_pixels();
        rendered?;
        let recorded = self
            .paint_timing
            .last_presented
            .is_some_and(|last| last.commit_id == frame.commit_id());
        Ok((!recorded).then(|| Rendered {
            span: start.map(|start| ComposeSpan {
                start,
                end: ClockInstant::now(),
            }),
        }))
    }

    fn key_of(&self, frame: &CommittedFrame) -> ComposeKey {
        (
            frame.commit_id(),
            self.scroll_intents.generation,
            self.images.revision(),
        )
    }

    fn shows(&self, frame: &CommittedFrame, now: f64) -> bool {
        if self.shown.get() != Shown::Twice
            || self.composed != Some((self.key_of(frame), self.frame_size))
        {
            return false;
        }
        !frame.has_live_curves()
            || self.composed_animations.as_ref()
                == Some(&frame.sample_composed_animations(
                    &|slot| self.scroll_intents.offset_for(slot.node),
                    Some(now),
                ))
    }

    fn acquire(&mut self) -> Result<Option<AcquiredFrame>, PainterError> {
        let size = self.frame_size;
        let Output::Window(graphics) = &mut self.output else {
            return Ok(None);
        };
        match graphics.acquire(size) {
            Ok(FrameAcquisition::Ready(acquired)) => Ok(Some(acquired)),
            Ok(FrameAcquisition::Retry) => {
                self.refresh();
                Ok(None)
            }
            Err(error) => {
                self.render_failed = true;
                Err(error)
            }
        }
    }

    pub fn begin_draw(&mut self) -> Result<Option<WindowFrame>, PainterError> {
        if self.occluded || !self.presents_to_window() {
            return Ok(None);
        }
        let Some(frame) = self.frame.clone() else {
            return Ok(None);
        };
        if !self.scroll_intents.moves(&frame) {
            let now = self.clock.now_seconds();
            if self.shows(&frame, now) {
                return Ok(Some(WindowFrame {
                    acquired: None,
                    frame,
                    now,
                }));
            }
        }
        let Some(acquired) = self.acquire()? else {
            return Ok(None);
        };
        let now = self.clock.now_seconds();
        Ok(Some(WindowFrame {
            acquired: Some(acquired),
            frame,
            now,
        }))
    }

    pub fn finish_draw(&mut self, window_frame: WindowFrame) -> Result<(), PainterError> {
        let WindowFrame {
            acquired,
            frame,
            now,
        } = window_frame;
        let key = self.key_of(&frame);
        let acquired = match acquired {
            Some(acquired) => acquired,
            None if self.shown.get() == Shown::Twice
                && self.composed == Some((key, self.frame_size)) =>
            {
                return Ok(());
            }
            None => match self.acquire()? {
                Some(acquired) => acquired,
                None => return Ok(()),
            },
        };
        let rendered = match self.render_frame_with(&frame, key, now, false, Some(acquired)) {
            Ok(rendered) => rendered,
            Err(error) => {
                self.render_failed = true;
                return Err(error);
            }
        };
        if let Some(rendered) = rendered {
            self.note_presented(&frame, rendered);
        }
        Ok(())
    }

    pub fn draw_offscreen(&mut self, now: f64, force: bool) -> Result<bool, PainterError> {
        if !self.is_offscreen() {
            return Ok(false);
        }
        let Some(frame) = self.frame.clone() else {
            return Ok(false);
        };
        let key = self.key_of(&frame);
        let Some(rendered) = self.render_frame(&frame, key, now, force)? else {
            return Ok(false);
        };
        let Output::Offscreen(gpu) = &self.output else {
            unreachable!("the offscreen output was just checked");
        };
        gpu.wait_idle()
            .map_err(|error| PainterError::Gpu(error.to_string()))?;
        self.note_presented(&frame, rendered);
        Ok(true)
    }

    fn note_presented(&mut self, frame: &CommittedFrame, rendered: Rendered) {
        let containers = frame.paints_under_containers();
        if rendered.span.is_none() && !containers {
            return;
        }
        let presented = ClockInstant::now();
        if let Some(span) = rendered.span {
            self.paint_timing.note(frame, span, presented);
        }
        if containers {
            self.container_timer.note(frame, presented);
        }
    }

    pub fn take_container_paints(&mut self) -> Vec<ContainerPaint> {
        self.container_timer.take()
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn capture(&mut self, now: f64) -> Result<Screenshot, PainterError> {
        #[cfg(feature = "painter-test-utils")]
        if matches!(self.output, Output::None) {
            return Err(PainterError::Render(
                "this painter has no draw target to capture".to_owned(),
            ));
        }
        let size = self.frame_size;
        let awaited = || {
            PainterError::Render(
                "a picture this frame draws has not arrived yet; take the host's turns until \
                 `awaits_pictures` is false"
                    .to_owned(),
            )
        };
        if self.images.awaits() {
            return Err(awaited());
        }
        if let Some(frame) = self.frame.clone() {
            let key = self.key_of(&frame);
            self.render_frame(&frame, key, now, false)?;
        }
        if self.images.awaits() {
            return Err(awaited());
        }
        if !self.composed.is_some_and(|(_, rendered)| rendered == size) {
            return Err(PainterError::Render(
                "no frame has been rendered to capture".to_owned(),
            ));
        }
        let lost = self.lost_pixels;
        let pixels = match &mut self.output {
            #[cfg(feature = "painter-test-utils")]
            Output::None => unreachable!("a painter with no target was refused above"),
            Output::Offscreen(gpu) => gpu
                .read_pixels()
                .map_err(|error| PainterError::Gpu(error.to_string()))?,
            Output::Window(graphics) => {
                let Some(frame) = self.frame.as_deref() else {
                    return Err(PainterError::Render(
                        "the window has no adopted frame to capture".to_owned(),
                    ));
                };
                let scene =
                    cached_scene(self.composed_uses_frame_scene, &self.composed_scene, frame);
                graphics.capture_frame(scene, size)?
            }
        };
        self.sync_lost_pixels();
        if self.lost_pixels != lost {
            return Err(awaited());
        }
        Ok(Screenshot { size, pixels })
    }
}

#[cfg(feature = "painter-test-utils")]
impl Painter {
    #[doc(hidden)]
    #[must_use]
    pub fn without_output(
        width: f32,
        height: f32,
        device_pixel_ratio: f32,
        gestures: GesturePolicy,
    ) -> Self {
        let frame_size = FrameSize::for_viewport(width, height, device_pixel_ratio)
            .expect("a test painter is built at a valid size");
        let viewport = Viewport::new(width, height).with_device_pixel_ratio(device_pixel_ratio);
        Self::with_output(viewport, frame_size, Output::None, gestures)
    }

    #[doc(hidden)]
    #[must_use]
    pub const fn has_target(&self) -> bool {
        !matches!(self.output, Output::None)
    }

    #[doc(hidden)]
    pub fn clock_mut(&mut self) -> &mut FrameClock {
        &mut self.clock
    }

    #[doc(hidden)]
    #[must_use]
    pub const fn gesture(&self) -> &GestureRouter {
        &self.gesture
    }

    #[doc(hidden)]
    #[must_use]
    pub const fn scroll_intents(&self) -> &ScrollIntents {
        &self.scroll_intents
    }

    #[doc(hidden)]
    pub fn scroll_intents_mut(&mut self) -> &mut ScrollIntents {
        &mut self.scroll_intents
    }

    #[doc(hidden)]
    pub fn set_frame_size(&mut self, size: FrameSize) {
        self.frame_size = size;
    }

    #[doc(hidden)]
    #[must_use]
    pub fn redraw_pending(&self) -> bool {
        self.redraw_pending.get()
    }
}

#[cfg(feature = "painter-test-utils")]
#[doc(hidden)]
pub trait ScrollIntentsTestUtils {
    fn rebase(&mut self, frame: &CommittedFrame, now: f64);
    fn tick(&mut self, frame: &CommittedFrame, now: f64);
    fn write(&mut self, node: NodeId, offset: Vector2D<f32>);
    fn start_bounce_backs(&mut self, frame: &CommittedFrame, now: f64);
    #[must_use]
    fn is_animating(&self) -> bool;
    #[must_use]
    fn is_wheeling(&self, node: NodeId) -> bool;
    #[must_use]
    fn is_auto_scrolling(&self, frame: &CommittedFrame) -> bool;
    #[must_use]
    fn has_auto_scroll(&self, node: NodeId) -> bool;
    #[must_use]
    fn is_held(&self, node: NodeId) -> bool;
    #[must_use]
    fn is_flinging(&self, frame: &CommittedFrame, node: NodeId) -> bool;
    #[must_use]
    fn is_bouncing(&self, node: NodeId) -> bool;
    #[must_use]
    fn is_gliding(&self, node: NodeId) -> bool;
    #[must_use]
    fn offset_for(&self, node: NodeId) -> Option<Vector2D<f32>>;
    #[must_use]
    fn has_live_offsets(&self) -> bool;
    fn drag_origins(&self, node: NodeId) -> impl Iterator<Item = Vector2D<f32>> + '_;
}

#[cfg(feature = "painter-test-utils")]
impl ScrollIntentsTestUtils for ScrollIntents {
    fn rebase(&mut self, frame: &CommittedFrame, now: f64) {
        Self::rebase(self, frame, now);
    }

    fn tick(&mut self, frame: &CommittedFrame, now: f64) {
        Self::tick(self, frame, now);
    }

    fn write(&mut self, node: NodeId, offset: Vector2D<f32>) {
        Self::write(self, node, offset);
    }

    fn start_bounce_backs(&mut self, frame: &CommittedFrame, now: f64) {
        Self::start_bounce_backs(self, frame, now);
    }

    fn is_animating(&self) -> bool {
        Self::is_animating(self)
    }

    fn is_wheeling(&self, node: NodeId) -> bool {
        Self::is_wheeling(self, node)
    }

    fn is_auto_scrolling(&self, frame: &CommittedFrame) -> bool {
        Self::is_auto_scrolling(self, frame)
    }

    fn has_auto_scroll(&self, node: NodeId) -> bool {
        Self::has_auto_scroll(self, node)
    }

    fn is_held(&self, node: NodeId) -> bool {
        Self::is_held(self, node)
    }

    fn is_flinging(&self, frame: &CommittedFrame, node: NodeId) -> bool {
        Self::is_flinging(self, frame, node)
    }

    fn is_bouncing(&self, node: NodeId) -> bool {
        Self::is_bouncing(self, node)
    }

    fn is_gliding(&self, node: NodeId) -> bool {
        Self::is_gliding(self, node)
    }

    fn offset_for(&self, node: NodeId) -> Option<Vector2D<f32>> {
        Self::offset_for(self, node)
    }

    fn has_live_offsets(&self) -> bool {
        !self.offsets.is_empty()
    }

    fn drag_origins(&self, node: NodeId) -> impl Iterator<Item = Vector2D<f32>> + '_ {
        self.gesture_origins
            .iter()
            .filter(move |((_, held), _)| *held == node)
            .map(|(_, origin)| *origin)
    }
}

#[cfg(feature = "painter-test-utils")]
#[doc(hidden)]
pub const WHEEL_REST_SECONDS: f64 = inertia::WHEEL_REST_SECONDS;

#[cfg(feature = "painter-test-utils")]
#[doc(hidden)]
pub const AUTO_SCROLL_MIN_INTERVAL_SECONDS: f64 = inertia::AUTO_SCROLL_MIN_INTERVAL_SECONDS;

#[cfg(all(test, feature = "painter-test-utils"))]
#[cfg_attr(coverage_nightly, coverage(off))]
mod painter_tests {
    use super::{GesturePolicy, Painter};
    use crate::render::image::NoImages;
    use crate::tree::document::Document;
    use crate::tree::document::tests::device;

    const POLICY: GesturePolicy = GesturePolicy {
        tap_slop: 50.0,
        long_press_move_slop: 8.0,
        drag_slop: 8.0,
        long_press_seconds: 0.5,
        tap_event: "press",
        long_press_event: "hold",
    };

    fn painter() -> Painter {
        Painter::without_output(800.0, 600.0, 1.0, POLICY)
    }

    #[test]
    fn un_occluding_asks_for_the_frame_held_back() {
        let mut painter = painter();
        painter.set_occluded(true);
        assert!(painter.is_occluded());
        assert!(!painter.redraw_pending(), "occluding asks for nothing");
        painter.set_occluded(false);
        assert!(!painter.is_occluded());
        assert!(painter.take_redraw(), "un-occluding asks for a frame");
    }

    #[test]
    fn a_visible_report_for_a_window_never_occluded_asks_for_nothing() {
        let mut painter = painter();
        painter.set_occluded(false);
        assert!(!painter.is_occluded());
        assert!(!painter.redraw_pending(), "nothing was held back");
        painter.set_occluded(true);
        painter.set_occluded(false);
        assert!(painter.take_redraw(), "the transition asks for a frame");
        painter.set_occluded(false);
        assert!(
            !painter.redraw_pending(),
            "a repeated report asks for nothing"
        );
    }

    #[test]
    fn an_occluded_painter_owes_no_frame() {
        let mut painter = painter();
        painter.set_occluded(true);
        painter.refresh();
        assert!(painter.redraw_pending());
        assert!(
            !painter.owes_frame(|| true),
            "neither a pending redraw nor the document's demand"
        );
    }

    #[test]
    fn a_painter_without_output_begins_no_draw() {
        let mut document: Document<()> = Document::new(device(), "page", ());
        let frame = document.commit();
        let mut painter = painter();
        assert!(painter.adopt(Some(frame), Some(&NoImages)));
        assert!(painter.frame().is_some(), "a frame is adopted");
        assert!(matches!(painter.begin_draw(), Ok(None)));
    }

    #[test]
    fn unchanged_animation_samples_skip_recompose_and_render() {
        let mut document: Document<()> = Document::new(device(), "page", ());
        document.add_stylesheet(
            "page { width: 200px; height: 200px; }
             .mover { position: absolute; left: 0; top: 0; width: 40px; height: 40px;
                      background-color: blue;
                      animation: step-slide 2s steps(2, end) 1s infinite; }
             @keyframes step-slide {
                 from { transform: translateX(20px); }
                 to { transform: translateX(100px); }
             }",
            crate::style::engine::StylesheetOrigin::Author,
        );
        let root = document.document_element().id();
        let mover = document.create_element("view", ());
        document.add_class(mover, "mover");
        document.append_child(root, mover);
        document.render();
        document.advance_animations(0.0);
        let frame = document.commit();
        assert!(frame.has_live_curves());

        let mut painter = painter();
        assert!(painter.adopt(Some(frame.clone()), Some(&NoImages)));
        let key = (
            frame.commit_id(),
            painter.scroll_intents.generation,
            painter.images.revision(),
        );

        assert!(
            painter
                .render_frame(&frame, key, 0.1, false)
                .expect("first delay frame renders")
                .is_some(),
            "initial compose renders"
        );
        assert!(
            painter
                .render_frame(&frame, key, 0.8, false)
                .expect("second delay frame succeeds")
                .is_none(),
            "delay plateau with identical samples skips re-compose and render"
        );

        assert!(
            painter
                .render_frame(&frame, key, 1.1, false)
                .expect("step 0 renders")
                .is_some(),
            "entering step 0 produces a new sample and renders"
        );
        assert!(
            painter
                .render_frame(&frame, key, 1.8, false)
                .expect("step 0 hold succeeds")
                .is_none(),
            "step 0 plateau skips re-compose and render"
        );

        assert!(
            painter
                .render_frame(&frame, key, 2.1, false)
                .expect("step 1 renders")
                .is_some(),
            "step 1 transition renders"
        );
        assert!(
            painter
                .render_frame(&frame, key, 2.8, false)
                .expect("step 1 hold succeeds")
                .is_none(),
            "step 1 plateau skips re-compose and render"
        );
        assert!(
            painter
                .render_frame(&frame, key, 2.8, true)
                .expect("forced render succeeds")
                .is_some(),
            "force = true still renders"
        );
    }

    #[test]
    fn clamped_scroll_timeline_with_held_clock_curve_skips_until_scroll_or_step_changes() {
        let mut document: Document<()> = Document::new(device(), "page", ());
        document.add_stylesheet(
            "page { display: flex; width: 200px; height: 200px; }
             .scroller { display: flex; overflow: scroll; width: 100px; height: 100px;
                         scroll-timeline-name: --track; }
             .filler { flex-shrink: 0; width: 100px; height: 300px; }
             .bar { width: 50px; height: 20px; background-color: green;
                    animation: bar-move 1s linear both;
                    animation-timeline: --track; }
             .clock { width: 20px; height: 20px; background-color: red;
                      animation: clock-step 2s steps(2, end) infinite; }
             @keyframes bar-move {
                 from { transform: translateX(0px); }
                 to { transform: translateX(50px); }
             }
             @keyframes clock-step {
                 from { opacity: 0.2; }
                 to { opacity: 1.0; }
             }",
            crate::style::engine::StylesheetOrigin::Author,
        );
        let root = document.document_element().id();
        let scroller = document.create_element("view", ());
        document.add_class(scroller, "scroller");
        document.append_child(root, scroller);
        let filler = document.create_element("view", ());
        document.add_class(filler, "filler");
        document.append_child(scroller, filler);
        let bar = document.create_element("view", ());
        document.add_class(bar, "bar");
        document.append_child(scroller, bar);
        let clock = document.create_element("view", ());
        document.add_class(clock, "clock");
        document.append_child(root, clock);
        document.render();
        document.advance_animations(0.0);
        let frame = document.commit();
        assert!(frame.has_live_curves());

        let mut painter = painter();
        assert!(painter.adopt(Some(frame.clone()), Some(&NoImages)));
        let key = |painter: &Painter| {
            (
                frame.commit_id(),
                painter.scroll_intents.generation,
                painter.images.revision(),
            )
        };

        assert!(
            painter
                .render_frame(&frame, key(&painter), 0.1, false)
                .expect("initial render")
                .is_some()
        );
        assert!(
            painter
                .render_frame(&frame, key(&painter), 0.8, false)
                .expect("plateau render")
                .is_none(),
            "clamped scroll timeline + step hold skips redundant render"
        );

        painter
            .scroll_intents
            .write(scroller, euclid::default::Vector2D::new(0.0, 100.0));
        painter.scroll_intents.generation += 1;
        assert!(
            painter
                .render_frame(&frame, key(&painter), 0.9, false)
                .expect("scroll update renders")
                .is_some(),
            "changing scroll generation invalidates compose key and renders"
        );
    }

    #[cfg(target_os = "macos")]
    fn window_painter(layer: &objc2_quartz_core::CAMetalLayer, size: super::FrameSize) -> Painter {
        use objc2_quartz_core::CAMetalLayer;

        use super::graphics::WindowGraphics;
        use super::{Output, Viewport};
        use crate::render::gpu::SharedGpu;

        let shared = SharedGpu::offscreen().expect("a usable GPU adapter is mandatory");
        let instance = shared.instance().clone();
        #[expect(
            unsafe_code,
            reason = "wgpu takes a bare CAMetalLayer as a raw pointer"
        )]
        // SAFETY: `layer` outlives the returned painter, which owns the surface.
        let surface = unsafe {
            instance.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::CoreAnimationLayer(
                std::ptr::from_ref::<CAMetalLayer>(layer).cast_mut().cast(),
            ))
        }
        .expect("wgpu builds a surface over a CAMetalLayer");
        let gpu = pollster::block_on(SharedGpu::presenting(Some(shared), instance, &surface))
            .expect("the shared adapter presents to the layer");
        let graphics = WindowGraphics::from_surface_for_test(gpu, surface, size)
            .expect("the window stack builds over the layer");
        #[expect(
            clippy::cast_precision_loss,
            reason = "a test window is a few hundred pixels wide"
        )]
        let viewport = Viewport::new(size.width as f32, size.height as f32);
        Painter::with_output(viewport, size, Output::Window(Box::new(graphics)), POLICY)
    }

    #[cfg(target_os = "macos")]
    fn presents(painter: &Painter) -> u64 {
        match &painter.output {
            super::Output::Window(graphics) => graphics.presents,
            _ => unreachable!("a window painter"),
        }
    }

    #[cfg(target_os = "macos")]
    fn acquires(painter: &Painter) -> u64 {
        match &painter.output {
            super::Output::Window(graphics) => graphics.acquires,
            _ => unreachable!("a window painter"),
        }
    }

    #[cfg(target_os = "macos")]
    fn draw(painter: &mut Painter) {
        let window_frame = painter
            .begin_draw()
            .expect("begin_draw succeeds")
            .expect("a window frame");
        painter
            .finish_draw(window_frame)
            .expect("finish_draw succeeds");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_window_presents_a_plateau_twice_then_acquires_nothing_and_a_stale_drawable_still_draws() {
        use objc2_quartz_core::CAMetalLayer;

        use super::FrameSize;

        const BOTH: (bool, bool) = (true, true);
        const NEITHER: (bool, bool) = (false, false);

        let mut document: Document<()> = Document::new(device(), "page", ());
        document.add_stylesheet(
            "page { width: 200px; height: 200px; }
             .mover { position: absolute; left: 0; top: 0; width: 40px; height: 40px;
                      background-color: blue;
                      animation: step-slide 2s steps(2, end) 1s infinite; }
             @keyframes step-slide {
                 from { transform: translateX(20px); }
                 to { transform: translateX(100px); }
             }",
            crate::style::engine::StylesheetOrigin::Author,
        );
        let root = document.document_element().id();
        let mover = document.create_element("view", ());
        document.add_class(mover, "mover");
        document.append_child(root, mover);
        document.render();
        document.advance_animations(0.0);
        let frame = document.commit();
        assert!(frame.has_live_curves());

        let size = FrameSize {
            width: 200,
            height: 200,
        };
        let layer = CAMetalLayer::new();
        let mut painter = window_painter(&layer, size);
        assert!(painter.adopt(Some(frame), Some(&NoImages)));
        let draws_at = |painter: &mut Painter, at: f64| {
            painter.clock_mut().pin(at);
            let (acquired, presented) = (acquires(painter), presents(painter));
            draw(painter);
            (acquires(painter) > acquired, presents(painter) > presented)
        };
        assert_eq!(draws_at(&mut painter, 0.1), BOTH, "the first frame draws");
        assert_eq!(
            draws_at(&mut painter, 0.5),
            BOTH,
            "the first frame of the delay acquires, so a rejected present is seen, and presents \
             the composition once more"
        );
        assert_eq!(
            draws_at(&mut painter, 0.6),
            NEITHER,
            "later frames of the delay neither acquire nor present"
        );
        painter.refresh();
        assert_eq!(
            draws_at(&mut painter, 0.7),
            BOTH,
            "refresh draws on a plateau"
        );
        assert_eq!(draws_at(&mut painter, 0.8), NEITHER);
        assert_eq!(
            draws_at(&mut painter, 1.1),
            BOTH,
            "a skipping window still samples, so entering step 0 draws"
        );
        assert_eq!(
            draws_at(&mut painter, 1.2),
            BOTH,
            "the first frame of the step 0 hold presents it once more"
        );
        assert_eq!(
            draws_at(&mut painter, 1.5),
            NEITHER,
            "then the hold neither acquires nor presents"
        );
        painter.set_occluded(true);
        painter.set_occluded(false);
        assert_eq!(
            draws_at(&mut painter, 1.6),
            BOTH,
            "the end of an occlusion draws"
        );
        assert_eq!(draws_at(&mut painter, 1.65), NEITHER);
        assert!(painter.resize(100.0, 100.0, 2.0).expect("a valid viewport"));
        assert_eq!(
            painter.frame_size(),
            size,
            "the same physical size, so the compose key is unchanged"
        );
        assert_eq!(
            draws_at(&mut painter, 1.7),
            BOTH,
            "a resize draws though its compose key and samples are unchanged"
        );
        assert_eq!(draws_at(&mut painter, 1.8), NEITHER);
        assert_eq!(draws_at(&mut painter, 2.1), BOTH, "entering step 1 draws");
        drop(painter);
        drop(layer);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_capture_before_the_first_draw_leaves_that_draw_to_present_and_record_the_commit() {
        use objc2_quartz_core::CAMetalLayer;

        use super::FrameSize;

        let size = FrameSize {
            width: 80,
            height: 60,
        };
        let mut document: Document<()> = Document::new(device(), "page", ());
        document.add_stylesheet(
            "page { display: block; width: 80px; height: 60px; background-color: rgb(20, 140, 220); }",
            crate::style::engine::StylesheetOrigin::Author,
        );
        document.render();
        let frame = document.commit();

        let layer = CAMetalLayer::new();
        let mut painter = window_painter(&layer, size);
        assert!(painter.adopt(Some(frame.clone()), Some(&NoImages)));
        let shot = painter
            .capture(0.0)
            .expect("a capture composes the adopted frame and renders it");
        assert_eq!(shot.pixels[..4], [20, 140, 220, 255]);
        assert_eq!(presents(&painter), 0, "a capture presents nothing");
        assert!(painter.first_paint().is_none());

        draw(&mut painter);
        assert_eq!(
            presents(&painter),
            1,
            "the first draw presents what the capture composed"
        );
        assert_eq!(
            painter.first_paint().map(|paint| paint.commit_id),
            Some(frame.commit_id()),
            "and records the first paint"
        );
        let presented = painter.last_presented().expect("a present is recorded");
        draw(&mut painter);
        assert_eq!(
            (acquires(&painter), presents(&painter)),
            (2, 2),
            "the window had not presented what the capture composed, so its first present \
             does not let the next frame skip"
        );
        draw(&mut painter);
        assert_eq!(
            (acquires(&painter), presents(&painter)),
            (2, 2),
            "a second present in a row does"
        );
        painter.refresh();
        draw(&mut painter);
        assert_eq!(presents(&painter), 3);
        assert_eq!(
            painter.last_presented().map(|paint| paint.presented),
            Some(presented.presented),
            "a commit's present is recorded once"
        );

        let again = painter.capture(0.0).expect("a capture after the draw");
        assert!(again.pixels == shot.pixels, "the two captures differ");
        drop(painter);
        drop(layer);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_window_redraws_and_captures_its_composition_and_forget_view_leaves_none() {
        use objc2_quartz_core::CAMetalLayer;

        use super::FrameSize;

        let size = FrameSize {
            width: 80,
            height: 60,
        };
        let mut document: Document<()> = Document::new(device(), "page", ());
        document.add_stylesheet(
            "page { display: block; width: 80px; height: 60px; background-color: rgb(20, 140, 220); }",
            crate::style::engine::StylesheetOrigin::Author,
        );
        document.render();
        let frame = document.commit();

        let layer_a = CAMetalLayer::new();
        let mut attached = window_painter(&layer_a, size);
        assert!(attached.adopt(Some(frame.clone()), Some(&NoImages)));
        draw(&mut attached);
        let presented = attached
            .last_presented()
            .expect("the first frame presented");
        assert_eq!(presents(&attached), 1);
        draw(&mut attached);
        assert_eq!(
            presents(&attached),
            2,
            "the first unchanged frame presents the composition once more"
        );
        draw(&mut attached);
        assert_eq!(
            presents(&attached),
            2,
            "a later unchanged frame draws nothing"
        );
        attached.refresh();
        draw(&mut attached);
        assert_eq!(presents(&attached), 3, "a refresh redraws");
        assert_eq!(
            attached.last_presented().map(|frame| frame.presented),
            Some(presented.presented),
            "a redraw of an unchanged composition records no present"
        );
        for _ in 0..2 {
            let shot = attached
                .capture(0.0)
                .expect("a capture renders the composition into a texture of its own");
            assert_eq!(shot.size, size);
            assert_eq!(shot.pixels[..4], [20, 140, 220, 255]);
        }
        drop(attached);
        drop(layer_a);

        let layer_b = CAMetalLayer::new();
        let mut detached = window_painter(&layer_b, size);
        assert!(detached.adopt(Some(frame), Some(&NoImages)));
        draw(&mut detached);
        detached.forget_view();
        assert!(
            matches!(
                detached.capture(0.0),
                Err(super::PainterError::Render(message)) if message.contains("no adopted frame")
            ),
            "a window with no frame has nothing to render a capture from"
        );
        drop(detached);
        drop(layer_b);
    }
}
