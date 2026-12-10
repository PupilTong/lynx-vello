//! The painter's window presentation stack.
//!
//! Built on the thread that owns the window, because creating a surface
//! from a window handle is a main-thread-only call on macOS; that thread
//! also draws, so the stack is never handed anywhere. A new scene renders
//! straight into the acquired swap-chain image, which saves one full-size
//! texture and one blit per frame; the retained target is built only when an
//! unchanged frame is presented again or read back.
//!
//! A frame acquires its swap-chain image first. On `PresentMode::AutoVsync`
//! the swap chain hands over an image only once one is free, so acquiring
//! is where back-pressure lands; waiting up front puts the whole frame, the
//! clock reading included, on the near side of that pipeline, so what is
//! sampled is the frame being produced for the next refresh.
//!
//! The surface is created on the instance of the process's [`SharedGpu`]
//! and drawn with its device, so a window renders on the features and limits
//! a headless target does. The window takes the renderer for its surface
//! format when it is built, so its first draw compiles no shader; the
//! `Rgba8Unorm` renderer of its bakes and of its retained target is taken at
//! their first use. A window whose surface the shared adapter cannot present
//! to gets a stack of its own.

use std::sync::Arc;

use euclid::default::Vector2D;

use super::{CANVAS, FrameSize, PainterError};
use crate::paint::display_list::{DisplayList, ImageRef, Texture};
use crate::render::blur::FilterTextures;
use crate::render::fragment_textures::{FragmentPlan, FragmentTextures};
use crate::render::gpu::SharedGpu;
#[cfg(not(target_arch = "wasm32"))]
use crate::render::gpu::read_texture;
use crate::render::raster::Raster;
use crate::render::vector_textures::VectorTextures;
use crate::visual::frame::SampledAnimations;
use crate::visual::{CommittedFrame, ScrollSlot};

pub type WindowTarget = wgpu::SurfaceTarget<'static>;

pub(super) struct AcquiredFrame {
    texture: wgpu::SurfaceTexture,
    reconfigure_after: bool,
}

pub(super) enum FrameAcquisition {
    Ready(AcquiredFrame),
    Retry,
}

pub(super) struct WindowGraphics {
    gpu: Arc<SharedGpu>,
    surface: WindowSurface,
    target: Option<RetainedTarget>,
    retained_valid: bool,
    raster: Raster,
    filters: FilterTextures,
    vectors: VectorTextures,
    fragments: FragmentTextures,
}

struct WindowSurface {
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    blitter: Option<wgpu::util::TextureBlitter>,
}

struct RetainedTarget {
    width: u32,
    height: u32,
    #[cfg_attr(
        target_arch = "wasm32",
        expect(dead_code, reason = "read only by a capture, which Wasm has none of")
    )]
    texture: wgpu::Texture,
    view: wgpu::TextureView,
}

impl RetainedTarget {
    const USAGE: wgpu::TextureUsages = {
        let usage = Raster::TARGET_USAGE.union(wgpu::TextureUsages::TEXTURE_BINDING);
        if cfg!(target_arch = "wasm32") {
            usage
        } else {
            usage.union(wgpu::TextureUsages::COPY_SRC)
        }
    };

    fn new(device: &wgpu::Device, width: u32, height: u32) -> Self {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("painter window target"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: Self::USAGE,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        Self {
            width,
            height,
            texture,
            view,
        }
    }
}

impl std::fmt::Debug for WindowGraphics {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WindowGraphics")
            .field("surface", &self.surface.surface)
            .field("config", &self.surface.config)
            .finish_non_exhaustive()
    }
}

impl WindowGraphics {
    pub(super) async fn new(
        target: impl Into<WindowTarget>,
        size: FrameSize,
    ) -> Result<Self, PainterError> {
        let (gpu, surface) = SharedGpu::for_surface(target.into())
            .await
            .map_err(PainterError::Render)?;
        Self::from_surface(gpu, surface, size)
    }

    fn from_surface(
        gpu: Arc<SharedGpu>,
        surface: wgpu::Surface<'static>,
        size: FrameSize,
    ) -> Result<Self, PainterError> {
        let format = surface
            .get_capabilities(gpu.adapter())
            .formats
            .into_iter()
            .find(|format| {
                matches!(
                    format,
                    wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Bgra8Unorm
                )
            })
            .ok_or_else(|| {
                PainterError::Render(
                    "the window surface offers neither an RGBA8 nor a BGRA8 format".to_owned(),
                )
            })?;
        let (width, height) = (size.width.max(1), size.height.max(1));
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width,
            height,
            present_mode: wgpu::PresentMode::AutoVsync,
            color_space: wgpu::SurfaceColorSpace::Auto,
            desired_maximum_frame_latency: 2,
            alpha_mode: wgpu::CompositeAlphaMode::Auto,
            view_formats: vec![],
        };
        gpu.configure(&surface, &config);
        let raster = Raster::new(&gpu, format);
        Ok(Self {
            gpu,
            surface: WindowSurface {
                surface,
                config,
                blitter: None,
            },
            target: None,
            retained_valid: false,
            raster,
            filters: FilterTextures::default(),
            vectors: VectorTextures::default(),
            fragments: FragmentTextures::default(),
        })
    }

    fn configure_for(&mut self, size: FrameSize) {
        if size.width != 0
            && size.height != 0
            && (self.surface.config.width != size.width
                || self.surface.config.height != size.height)
        {
            self.target = None;
            self.retained_valid = false;
            self.surface.config.width = size.width;
            self.surface.config.height = size.height;
            self.gpu
                .configure(&self.surface.surface, &self.surface.config);
        }
    }

    fn reconfigure(&self) {
        self.gpu
            .configure(&self.surface.surface, &self.surface.config);
    }

    pub(super) fn acquire(&mut self, size: FrameSize) -> Result<FrameAcquisition, PainterError> {
        self.configure_for(size);
        let (texture, reconfigure_after) = match self.surface.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(texture) => (texture, false),
            wgpu::CurrentSurfaceTexture::Suboptimal(texture) => (texture, true),
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                return Ok(FrameAcquisition::Retry);
            }
            wgpu::CurrentSurfaceTexture::Outdated => {
                self.reconfigure();
                return Ok(FrameAcquisition::Retry);
            }
            wgpu::CurrentSurfaceTexture::Lost => {
                return Err(PainterError::Render(
                    "the window surface was lost".to_owned(),
                ));
            }
            wgpu::CurrentSurfaceTexture::Validation => {
                return Err(PainterError::Render(
                    "surface acquisition raised a wgpu validation error".to_owned(),
                ));
            }
        };
        Ok(FrameAcquisition::Ready(AcquiredFrame {
            texture,
            reconfigure_after,
        }))
    }

    pub(super) fn has_retained_target(&self, size: FrameSize) -> bool {
        let (width, height) = (size.width.max(1), size.height.max(1));
        self.retained_valid
            && self
                .target
                .as_ref()
                .is_some_and(|target| target.width == width && target.height == height)
    }

    pub(super) fn render_to_target(
        &mut self,
        scene: &DisplayList,
        size: FrameSize,
    ) -> Result<(), PainterError> {
        self.configure_for(size);
        let (width, height) = (size.width.max(1), size.height.max(1));
        let needs_target = self
            .target
            .as_ref()
            .is_none_or(|target| target.width != width || target.height != height);
        if needs_target {
            self.target = Some(RetainedTarget::new(&self.gpu.device, width, height));
        }
        self.retained_valid = false;
        let target = self
            .target
            .as_ref()
            .expect("the retained target was ensured above");
        self.raster
            .render_to_texture(scene, &target.view, target.width, target.height, CANVAS)
            .map_err(|error| PainterError::Render(error.to_string()))?;
        self.retained_valid = true;
        Ok(())
    }

    pub(super) fn render_and_present(
        &mut self,
        scene: &DisplayList,
        acquired: AcquiredFrame,
    ) -> Result<(), PainterError> {
        let AcquiredFrame {
            texture: surface_texture,
            reconfigure_after,
        } = acquired;
        let (width, height) = (
            surface_texture.texture.width(),
            surface_texture.texture.height(),
        );
        let output_view = surface_texture
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        self.retained_valid = false;
        self.raster
            .render_to_texture(scene, &output_view, width, height, CANVAS)
            .map_err(|error| PainterError::Render(error.to_string()))?;
        self.gpu.present(surface_texture);
        if reconfigure_after {
            self.reconfigure();
        }
        Ok(())
    }

    pub(super) fn prepare_vectors(
        &mut self,
        frame: &CommittedFrame,
    ) -> Result<&[Option<Texture>], PainterError> {
        let Self {
            gpu,
            raster,
            vectors,
            ..
        } = self;
        vectors
            .prepare(frame, raster, gpu)
            .map_err(|error| PainterError::Gpu(error.to_string()))
    }

    pub(super) fn prepare_filters(
        &mut self,
        frame: &CommittedFrame,
        images: &[Option<ImageRef>],
        vectors: &[Option<Texture>],
        offset_of: &dyn Fn(&ScrollSlot) -> Option<Vector2D<f32>>,
        scroll_generation: u64,
        animation_now: Option<f64>,
    ) -> Result<&[Option<Texture>], PainterError> {
        let Self {
            gpu,
            raster,
            filters,
            ..
        } = self;
        filters
            .prepare(
                raster,
                gpu,
                frame,
                images,
                vectors,
                offset_of,
                scroll_generation,
                animation_now,
                CANVAS,
            )
            .map_err(|error| PainterError::Gpu(error.to_string()))
    }

    pub(super) fn prepare_fragments(
        &mut self,
        frame: &CommittedFrame,
        target: (u32, u32),
        filtered: &[Option<Texture>],
        offset_of: &dyn Fn(&ScrollSlot) -> Option<Vector2D<f32>>,
        animations: &SampledAnimations,
    ) -> Result<FragmentPlan<'_>, PainterError> {
        let Self {
            gpu,
            raster,
            fragments,
            ..
        } = self;
        fragments
            .prepare(raster, gpu, frame, target, filtered, offset_of, animations)
            .map_err(|error| PainterError::Gpu(error.to_string()))
    }

    pub(super) fn gpu(&self) -> &Arc<SharedGpu> {
        &self.gpu
    }

    pub(super) fn lost_pixels(&self) -> u64 {
        self.raster.lost_pixels()
    }

    pub(super) fn forget_filters(&mut self) {
        self.filters.forget();
        self.fragments.forget(&mut self.raster);
    }

    #[cfg(all(test, target_os = "macos", feature = "painter-test-utils"))]
    pub(super) fn from_surface_for_test(
        gpu: Arc<SharedGpu>,
        surface: wgpu::Surface<'static>,
        size: FrameSize,
    ) -> Result<Self, PainterError> {
        Self::from_surface(gpu, surface, size)
    }

    pub(super) fn forget_target(&mut self) {
        self.filters.forget();
        self.fragments.forget(&mut self.raster);
        self.raster.forget();
        self.target = None;
        self.retained_valid = false;
    }

    pub(super) fn present(&mut self, acquired: AcquiredFrame) {
        let AcquiredFrame {
            texture: surface_texture,
            reconfigure_after,
        } = acquired;
        let target = self
            .target
            .as_ref()
            .filter(|_| self.retained_valid)
            .expect("present requires a rendered retained target");
        let device = &self.gpu.device;
        let output_view = surface_texture
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("painter window blit"),
        });
        let format = self.surface.config.format;
        let blitter = self
            .surface
            .blitter
            .get_or_insert_with(|| wgpu::util::TextureBlitter::new(device, format));
        blitter.copy(device, &mut encoder, &target.view, &output_view);
        self.gpu.submit([encoder.finish()]);
        self.gpu.present(surface_texture);
        if reconfigure_after {
            self.reconfigure();
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn capture_frame(&mut self, size: FrameSize) -> Result<Vec<u8>, PainterError> {
        let Some(target) = self.target.as_ref().filter(|_| self.retained_valid) else {
            return Err(PainterError::Render(
                "the window target has no retained frame to capture".to_owned(),
            ));
        };
        if target.width != size.width || target.height != size.height {
            return Err(PainterError::Render(format!(
                "the window target is {}\u{d7}{}, not the {}\u{d7}{} being captured",
                target.width, target.height, size.width, size.height
            )));
        }
        read_texture(&self.gpu, &target.texture, size.width, size.height)
            .map_err(|error| PainterError::Gpu(error.to_string()))
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use std::sync::Arc;

    use objc2_quartz_core::CAMetalLayer;

    use super::{FrameAcquisition, WindowGraphics};
    use crate::kurbo::{Affine, Circle, Point, Rect, RoundedRect, Stroke};
    use crate::paint::display_list::DisplayList;
    use crate::painter::{CANVAS, FrameSize};
    use crate::peniko::{Color, Fill, Gradient, Mix};
    use crate::render::gpu::{Headless, SharedGpu};

    fn scene(size: FrameSize) -> DisplayList {
        let (width, height) = (f64::from(size.width), f64::from(size.height));
        let mut scene = DisplayList::new();
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::from_rgb8(20, 120, 220),
            None,
            &Rect::new(8.0, 8.0, width / 2.0, height / 2.0),
        );
        let gradient = Gradient::new_linear(Point::new(0.0, 0.0), Point::new(width, height))
            .with_stops([Color::from_rgb8(250, 60, 30), Color::from_rgb8(30, 200, 90)]);
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            &gradient,
            None,
            &RoundedRect::new(width / 4.0, height / 4.0, width - 6.0, height - 6.0, 12.0),
        );
        scene.push_layer(
            Fill::NonZero,
            Mix::Normal,
            0.6,
            Affine::IDENTITY,
            &Circle::new((width / 2.0, height / 2.0), width.min(height) / 3.0),
        );
        scene.fill(
            Fill::NonZero,
            Affine::rotate(0.3),
            Color::from_rgb8(240, 200, 20),
            None,
            &Rect::new(width / 3.0, 0.0, width, height / 2.0),
        );
        scene.pop_layer();
        scene.stroke(
            &Stroke::new(3.0),
            Affine::IDENTITY,
            Color::BLACK,
            None,
            &Circle::new((width / 3.0, height * 0.7), 14.5),
        );
        scene
    }

    fn present_and_capture(window: &mut WindowGraphics, size: FrameSize) -> Vec<u8> {
        let acquired = loop {
            match window
                .acquire(size)
                .expect("the layer's swap chain hands out images")
            {
                FrameAcquisition::Ready(acquired) => break acquired,
                FrameAcquisition::Retry => {}
            }
        };
        window
            .render_to_target(&scene(size), size)
            .expect("the window target renders");
        window.present(acquired);
        window
            .capture_frame(size)
            .expect("the window target reads back")
    }

    fn window_over(layer: &CAMetalLayer, size: FrameSize) -> WindowGraphics {
        let shared = SharedGpu::offscreen().expect("a usable GPU adapter is mandatory");
        let instance = shared.instance().clone();
        #[expect(
            unsafe_code,
            reason = "wgpu takes a bare CAMetalLayer as a raw pointer"
        )]
        // SAFETY: the pointer is to a live `CAMetalLayer`, the one kind of
        // object this target variant names, and every caller holds `layer`
        // past the window, which owns the surface (wgpu's Metal backend also
        // retains the layer for itself).
        let surface = unsafe {
            instance.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::CoreAnimationLayer(
                std::ptr::from_ref::<CAMetalLayer>(layer).cast_mut().cast(),
            ))
        }
        .expect("wgpu builds a surface over a CAMetalLayer");
        let gpu = pollster::block_on(SharedGpu::presenting(Some(shared), instance, &surface))
            .expect("the shared adapter presents to the layer");
        WindowGraphics::from_surface(gpu, surface, size)
            .expect("the window stack builds over the layer")
    }

    #[test]
    fn a_window_frame_reads_back_as_the_headless_render_of_its_scene() {
        let layer = CAMetalLayer::new();
        let first = FrameSize {
            width: 96,
            height: 72,
        };
        let mut window = window_over(&layer, first);
        let mut headless = Headless::new().expect("a usable GPU adapter is mandatory");
        assert!(
            Arc::ptr_eq(&window.gpu, headless.gpu()),
            "the window and the headless target share one stack"
        );

        let second = FrameSize {
            width: 130,
            height: 50,
        };
        for size in [first, second] {
            let captured = present_and_capture(&mut window, size);
            let expected = headless
                .render(&scene(size), size.width, size.height, CANVAS)
                .expect("the headless render succeeds");
            assert_eq!(
                captured.len(),
                expected.len(),
                "{}x{}: both read back the whole target",
                size.width,
                size.height
            );
            assert!(
                captured
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|&pixel| pixel != [255; 4]),
                "{}x{}: the scene drew something to compare",
                size.width,
                size.height
            );
            assert!(
                captured == expected,
                "{}x{}: the window capture differs from the headless render",
                size.width,
                size.height
            );
        }
        drop(window);
        drop(layer);
    }

    #[test]
    fn a_direct_window_present_skips_retained_target_until_capture_or_re_present() {
        let layer = CAMetalLayer::new();
        let size = FrameSize {
            width: 80,
            height: 60,
        };
        let mut window = window_over(&layer, size);
        let mut headless = Headless::new().expect("a usable GPU adapter is mandatory");

        let acquired = loop {
            match window
                .acquire(size)
                .expect("the layer's swap chain hands out images")
            {
                FrameAcquisition::Ready(acquired) => break acquired,
                FrameAcquisition::Retry => {}
            }
        };
        window
            .render_and_present(&scene(size), acquired)
            .expect("direct swapchain render succeeds");
        assert!(
            window.target.is_none(),
            "direct render allocates no intermediate retained target"
        );
        assert!(
            !window.has_retained_target(size),
            "direct render leaves retained target unpopulated"
        );
        assert!(
            window.surface.blitter.is_none(),
            "direct render builds no texture blitter"
        );

        let captured = present_and_capture(&mut window, size);
        assert!(window.has_retained_target(size));
        let expected = headless
            .render(&scene(size), size.width, size.height, CANVAS)
            .expect("the headless render succeeds");
        assert_eq!(captured, expected);

        drop(window);
        drop(layer);
    }
    struct Stop<'a>(&'a std::sync::atomic::AtomicBool);

    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(false, std::sync::atomic::Ordering::Relaxed);
        }
    }

    #[test]
    fn a_window_resizes_while_another_target_renders_on_its_stack() {
        let layer = CAMetalLayer::new();
        let mut window = window_over(
            &layer,
            FrameSize {
                width: 40,
                height: 40,
            },
        );
        let rendering = std::sync::atomic::AtomicBool::new(true);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut headless = Headless::new().expect("a usable GPU adapter is mandatory");
                let size = FrameSize {
                    width: 64,
                    height: 64,
                };
                while rendering.load(std::sync::atomic::Ordering::Relaxed) {
                    headless
                        .render_frame(&scene(size), size.width, size.height, CANVAS)
                        .expect("the headless render succeeds");
                }
            });
            let _stop = Stop(&rendering);
            for step in 0..24 {
                let size = FrameSize {
                    width: 40 + step * 3,
                    height: 60 - step,
                };
                let _ = present_and_capture(&mut window, size);
            }
        });
        drop(window);
        drop(layer);
    }

    #[test]
    fn a_window_resizes_while_another_window_presents() {
        let layer = CAMetalLayer::new();
        let mut window = window_over(
            &layer,
            FrameSize {
                width: 40,
                height: 40,
            },
        );
        let presenting = std::sync::atomic::AtomicBool::new(true);
        let presents = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let size = FrameSize {
                    width: 64,
                    height: 64,
                };
                let layer = CAMetalLayer::new();
                let mut other = window_over(&layer, size);
                other
                    .render_to_target(&scene(size), size)
                    .expect("the second window target renders");
                while presenting.load(std::sync::atomic::Ordering::Relaxed) {
                    let acquired = match other
                        .acquire(size)
                        .expect("the layer's swap chain hands out images")
                    {
                        FrameAcquisition::Ready(acquired) => acquired,
                        FrameAcquisition::Retry => continue,
                    };
                    other.present(acquired);
                    presents.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                drop(other);
                drop(layer);
            });
            let _stop = Stop(&presenting);
            for step in 0..200 {
                let size = FrameSize {
                    width: 4 + step % 9,
                    height: 12 - step % 7,
                };
                let _ = present_and_capture(&mut window, size);
            }
        });
        assert!(
            presents.load(std::sync::atomic::Ordering::Relaxed) > 0,
            "the second window presented while the first resized"
        );
        drop(window);
        drop(layer);
    }

    #[test]
    fn a_window_resizes_while_another_target_uploads_straight_alpha_bitmaps() {
        use crate::peniko::{Blob, BrushRef, ImageAlphaType, ImageBrush, ImageData, ImageFormat};

        let layer = CAMetalLayer::new();
        let mut window = window_over(
            &layer,
            FrameSize {
                width: 40,
                height: 40,
            },
        );
        let uploading = std::sync::atomic::AtomicBool::new(true);
        let uploads = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut headless = Headless::new().expect("a usable GPU adapter is mandatory");
                let size = FrameSize {
                    width: 64,
                    height: 64,
                };
                while uploading.load(std::sync::atomic::Ordering::Relaxed) {
                    let image = ImageData {
                        data: Blob::new(Arc::new([200_u8, 100, 50, 128].repeat(32 * 32))),
                        format: ImageFormat::Rgba8,
                        alpha_type: ImageAlphaType::Alpha,
                        width: 32,
                        height: 32,
                    };
                    let brush = ImageBrush::new(image);
                    let mut list = DisplayList::new();
                    list.fill(
                        Fill::NonZero,
                        Affine::IDENTITY,
                        BrushRef::Image((&brush).into()),
                        None,
                        &Rect::new(0.0, 0.0, 32.0, 32.0),
                    );
                    headless
                        .render_frame(&list, size.width, size.height, CANVAS)
                        .expect("the headless straight-alpha upload succeeds");
                    uploads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            });
            let _stop = Stop(&uploading);
            for step in 0..24 {
                let size = FrameSize {
                    width: 40 + step * 3,
                    height: 60 - step,
                };
                let _ = present_and_capture(&mut window, size);
            }
        });
        assert!(
            uploads.load(std::sync::atomic::Ordering::Relaxed) > 0,
            "the worker uploaded straight-alpha bitmaps while the window resized"
        );
        drop(window);
        drop(layer);
    }

    #[test]
    fn a_window_resizes_while_another_target_fills_its_glyph_atlas() {
        use crate::paint::display_list::Glyph;
        use crate::peniko::{Blob, FontData};

        const ROBOTO: &[u8] = include_bytes!("../../../seldon/tests/fixtures/Roboto-Regular.ttf");
        let layer = CAMetalLayer::new();
        let mut window = window_over(
            &layer,
            FrameSize {
                width: 40,
                height: 40,
            },
        );
        let drawing = std::sync::atomic::AtomicBool::new(true);
        let runs = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut headless = Headless::new().expect("a usable GPU adapter is mandatory");
                let font = FontData::new(Blob::from(ROBOTO.to_vec()), 0);
                let mut run = 0_u16;
                while drawing.load(std::sync::atomic::Ordering::Relaxed) {
                    let mut list = DisplayList::new();
                    list.draw_glyphs(&font)
                        .font_size(8.0 + f32::from(run % 400) * 0.25)
                        .transform(Affine::translate((4.0, 48.0)))
                        .brush(Color::BLACK)
                        .draw(
                            Fill::NonZero,
                            (0..8_u16).map(|index| Glyph {
                                id: 36 + u32::from(index),
                                x: f32::from(index) * 6.0,
                                y: 0.0,
                            }),
                        );
                    headless
                        .render_frame(&list, 64, 64, CANVAS)
                        .expect("the headless glyph render succeeds");
                    run = run.wrapping_add(1);
                    runs.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            });
            let _stop = Stop(&drawing);
            for step in 0..24 {
                let size = FrameSize {
                    width: 40 + step * 3,
                    height: 60 - step,
                };
                let _ = present_and_capture(&mut window, size);
            }
        });
        assert!(
            runs.load(std::sync::atomic::Ordering::Relaxed) > 0,
            "the worker drew new glyph sizes while the window resized"
        );
        drop(window);
        drop(layer);
    }
}
