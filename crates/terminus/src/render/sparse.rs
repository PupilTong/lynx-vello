//! The rasterizer: a [`DisplayList`] replayed into a `vello_gpu::Scene` and
//! rendered by sparse strips on `vello_gpu`'s wgpu backend.
//!
//! The replay is the CPU half of a render: every path is flattened and
//! turned into strips, on the target or not, so its cost is the content's,
//! which is why composition leaves out what cannot reach the target before
//! the list gets here. A plain clip is intersected into strips with no layer
//! texture unless the list marked it isolated because a blend opens inside
//! it. Every [`SparseBackend`] routes eligible glyph runs through `vello_gpu`'s
//! `glifo` glyph atlas with a mobile-sized [`AtlasConfig`] (`512×512` pages,
//! lazily allocated with `initial_atlas_count: 0`, capped at
//! [`MAX_GLYPH_ATLAS_PAGES`]). A page is allocated whole at the first glyph
//! cached on it, so a small page keeps the memory of a target with little text
//! small; a glyph too large for a page draws as an outline. Fonts with
//! `sbix`/`CBDT` bitmap strikes, [`ColorGlyphs::Mask`] runs on `COLR` fonts,
//! skewed (including synthetic oblique), rotated, mirrored, or
//! non-uniformly-scaled transforms, large (`> 128 ppem`) or uncacheable
//! fallbacks, and device-free replays (`StripScene` and [`canvas::encode`]) use
//! [`Glyphs`] and [`GlyphScene`] with `glifo`'s outline cache kept across
//! renders.
//!
//! A PNG bitmap glyph (`sbix`, `CBDT`) is drawn as a bitmap because
//! `vello_gpu` draws no pixmap image; its pixels are kept across renders
//! under a hash of them, so a glyph drawn again is not uploaded again.
//!
//! Each active target's [`SparseBackend`] checks out its own exclusive
//! `(Renderer, Resources)` pair from [`SharedRaster`]'s per-format pool
//! (returned on drop), so both replay (including glyph-atlas caching) and
//! render execute lock-free on the target's thread without serializing
//! concurrent offscreen captures or windows. A pair compiles its shaders for
//! one target format, so a target renders everything in its own format: its
//! frames, its bakes and its captures. The pool starts empty and a target
//! checks out its pair when it is built, so no renderer is built in a window's
//! first draw, a window builds no second one for its bakes, and no format a
//! process never draws is compiled. The premultiply pass is built at the first
//! straight-alpha upload, which premultiplied pixels never need.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "target sizes and texture sides are small exact integers in u16 and u32 alike"
)]

pub(super) mod canvas;

use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use glifo::{
    AtlasCacher, AtlasPaint, AtlasSlot, GlyphAtlas, GlyphPrepCache, GlyphRenderError,
    GlyphRunBackend, ImageCache,
};
use rustc_hash::FxHashMap;
use skrifa::raw::TableProvider as _;
use skrifa::{FontRef, MetadataProvider as _};
use smallvec::SmallVec;
use vello_gpu::filter_effects::{EdgeMode, Filter, FilterPrimitive};
use vello_gpu::{
    AtlasConfig, ClearSettings, Image, ImageSource, LayersConfig, MemorySettings, PaintType,
    Pixmap, RectU16, RenderOptions, RenderSettings, RenderTarget, RenderTargetConfig, Renderer,
    Resources, Scene, SizeU16, TargetInit, TextureBindings, TextureId, TextureRegion, Tint,
};

use super::gpu::SharedGpu;
use crate::clock::ClockInstant;
use crate::kurbo::{Affine, BezPath, Diagonal2, Point, Rect, Shape as _};
use crate::paint::display_list::{
    BlurredRoundedRect, ColorGlyphs, DisplayList, DropShadow, FILL_TOLERANCE, GlyphRun, GlyphStyle,
    ImagePaint, ImageRef, Item, Paint, STROKE_TOLERANCE, Shape, Texture, next_texture_id,
};
use crate::peniko::{
    BlendMode, Blob, Color, Compose, Extend, Fill, ImageAlphaType, ImageData, ImageFormat,
    ImageSampler, Mix,
};
use crate::render::image::ImageDescriptor;
use crate::render::picture::{FrameTarget, FrameWriter, PictureFrame, PictureId};

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Stats {
    pub(crate) encode: Duration,
    pub(crate) wait: Duration,
    pub(crate) render: Duration,
    pub(crate) draws: u32,
    pub(crate) glyph_runs: u32,
    pub(crate) layers: u32,
    pub(crate) images_skipped: u32,
    pub(crate) images_lost: u32,
}

pub(crate) struct SparseBackend {
    gpu: Arc<SharedGpu>,
    target: u64,
    generation: u64,
    scene: Scene,
    replay: Replay,
    format: wgpu::TextureFormat,
    paired: Option<Box<Paired>>,
    bound: FxHashMap<u64, wgpu::TextureView>,
    textures: Vec<(TextureId, wgpu::TextureView)>,
    pub(crate) last: Stats,
    lost: u64,
}

impl std::fmt::Debug for SparseBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SparseBackend")
            .field("target", &self.target)
            .field("last", &self.last)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Default)]
struct FontGlyphKind {
    has_bitmaps: bool,
    has_colr: bool,
}

#[derive(Default)]
pub(crate) struct Replay {
    glyphs: GlyphPrepCache,
    bitmaps: GlyphBitmaps,
    font_kinds: FxHashMap<(u64, u32), FontGlyphKind>,
    path: BezPath,
    open: Vec<bool>,
}

impl Replay {
    pub(crate) fn maintain(&mut self) {
        self.glyphs.maintain();
        self.bitmaps.maintain();
    }
}

const GLYPH_BITMAP_MAX_AGE: u64 = 64;

#[derive(Default)]
struct GlyphBitmaps {
    entries: FxHashMap<(u128, u16, u16), (ImageRef, u64)>,
    serial: u64,
}

impl GlyphBitmaps {
    fn image(&mut self, pixmap: &Pixmap) -> ImageRef {
        let texels = pixmap.data_as_u8_slice();
        let (width, height) = (pixmap.width(), pixmap.height());
        let hash = siphasher::sip128::SipHasher13::new().hash(texels).as_u128();
        let serial = self.serial;
        let (image, used) = self
            .entries
            .entry((hash, width, height))
            .or_insert_with(|| {
                let data = ImageData {
                    data: Blob::from(texels.to_vec()),
                    format: ImageFormat::Rgba8,
                    alpha_type: ImageAlphaType::AlphaPremultiplied,
                    width: u32::from(width),
                    height: u32::from(height),
                };
                (ImageRef::held(&data), serial)
            });
        *used = serial;
        image.clone()
    }

    fn maintain(&mut self) {
        let serial = self.serial;
        self.serial += 1;
        self.entries
            .retain(|_, (_, used)| serial - *used <= GLYPH_BITMAP_MAX_AGE);
    }
}

fn shape_path<'p>(
    path: &'p mut BezPath,
    list: &DisplayList,
    shape: Shape,
    tolerance: f64,
) -> &'p BezPath {
    path.truncate(0);
    match shape {
        Shape::Rect(rect) => path.extend(rect.path_elements(tolerance)),
        Shape::RoundedRect { rect, radii } => {
            path.extend(list.rounded(rect, radii).path_elements(tolerance));
        }
        Shape::Path { start, end } => path.extend(list.path(start, end).iter().copied()),
    }
    path
}

fn set_paint(
    scene: &mut Scene,
    paint: &Paint,
    transform: Option<Affine>,
    pictures: &mut Pictures<'_>,
    stats: &mut Stats,
) -> bool {
    let paint: PaintType = match paint {
        Paint::Solid(color) => {
            scene.set_paint(*color);
            scene.reset_paint_transform();
            return true;
        }
        Paint::Gradient(gradient) => (**gradient).clone().into(),
        Paint::Image(image) => match (pictures.bitmap)(image) {
            Ok(image) => image.into(),
            Err(Missing::Unreadable) => {
                stats.images_skipped += 1;
                return false;
            }
            Err(Missing::Lost) => {
                stats.images_lost += 1;
                return false;
            }
        },
        Paint::Texture(paint) => {
            if !(pictures.bound)(paint.texture.id()) {
                stats.images_skipped += 1;
                return false;
            }
            texture_image(paint.texture, paint.sampler).into()
        }
    };
    scene.set_paint(paint);
    scene.set_paint_transform(transform.unwrap_or(Affine::IDENTITY));
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Missing {
    Unreadable,
    Lost,
}

pub(crate) struct Pictures<'a> {
    pub(crate) bitmap: &'a mut dyn FnMut(&ImagePaint) -> Result<Image, Missing>,
    pub(crate) bound: &'a dyn Fn(u64) -> bool,
}

fn texture_image(texture: Texture, sampler: ImageSampler) -> Image {
    let (width, height) = texture.size();
    let (texture_width, texture_height) = texture.texture_size();
    let region = |extend: Extend, size: u32, texture: u32| {
        let texture = u16::try_from(texture).unwrap_or(u16::MAX);
        let size = u16::try_from(size).map_or(texture, |size| size.min(texture));
        if extend == Extend::Pad && texture > size {
            size + 1
        } else {
            size
        }
    };
    let (region_width, region_height) = (
        region(sampler.x_extend, width, texture_width),
        region(sampler.y_extend, height, texture_height),
    );
    let whole =
        u32::from(region_width) == texture_width && u32::from(region_height) == texture_height;
    let source_region = if whole {
        TextureRegion::Full
    } else {
        TextureRegion::Rect(RectU16::new(0, 0, region_width, region_height))
    };
    Image {
        image: ImageSource::external_texture(TextureId(texture.id()), source_region, true),
        sampler,
    }
}

#[expect(clippy::too_many_lines, reason = "one arm per display-list item")]
pub(crate) fn replay(
    scene: &mut Scene,
    list: &DisplayList,
    kept: &mut Replay,
    mut resources: Option<&mut Resources>,
    pictures: &mut Pictures<'_>,
) -> Stats {
    let mut stats = Stats::default();
    kept.open.clear();
    for item in list.items() {
        match item {
            Item::Fill(draw) => {
                if !set_paint(
                    scene,
                    &draw.paint,
                    list.paint_transform(draw.paint_transform),
                    pictures,
                    &mut stats,
                ) {
                    continue;
                }
                stats.draws += 1;
                let transform = list.transform(draw.transform);
                scene.set_transform(transform);
                scene.set_fill_rule(draw.rule);
                match draw.shape {
                    Shape::Rect(rect) => scene.fill_rect(&rect),
                    Shape::RoundedRect { rect, radii }
                        if matches!(draw.paint, Paint::Solid(_))
                            && try_fill_sdf_rounded_rect(scene, list, transform, rect, radii) => {}
                    shape => {
                        scene.fill_path(shape_path(&mut kept.path, list, shape, FILL_TOLERANCE));
                    }
                }
            }
            Item::Stroke(draw, stroke) => {
                if !set_paint(
                    scene,
                    &draw.paint,
                    list.paint_transform(draw.paint_transform),
                    pictures,
                    &mut stats,
                ) {
                    continue;
                }
                stats.draws += 1;
                scene.set_transform(list.transform(draw.transform));
                scene.set_stroke((**stroke).clone());
                scene.stroke_path(shape_path(
                    &mut kept.path,
                    list,
                    draw.shape,
                    STROKE_TOLERANCE,
                ));
            }
            Item::PushClip {
                region, isolated, ..
            } => {
                stats.layers += 1;
                scene.set_transform(list.transform(region.transform));
                scene.set_fill_rule(region.rule);
                match (isolated, region.shape) {
                    (false, Shape::Rect(rect)) => scene.push_clip_rect(&rect),
                    (false, shape) => {
                        scene.push_clip_path(shape_path(
                            &mut kept.path,
                            list,
                            shape,
                            FILL_TOLERANCE,
                        ));
                    }
                    (true, shape) => {
                        scene.push_clip_layer(shape_path(
                            &mut kept.path,
                            list,
                            shape,
                            FILL_TOLERANCE,
                        ));
                    }
                }
                kept.open.push(!isolated);
            }
            Item::PushLayer {
                region,
                blend,
                alpha,
            } => {
                stats.layers += 1;
                scene.set_transform(list.transform(region.transform));
                scene.set_fill_rule(region.rule);
                scene.push_layer(
                    Some(shape_path(
                        &mut kept.path,
                        list,
                        region.shape,
                        FILL_TOLERANCE,
                    )),
                    Some(*blend),
                    Some(*alpha),
                    None,
                    None,
                );
                kept.open.push(false);
            }
            Item::PushShadow(shadow) => {
                stats.layers += 1;
                push_shadow(scene, shadow);
                kept.open.push(false);
            }
            Item::Pop => match kept.open.pop() {
                Some(true) => scene.pop_clip(),
                Some(false) => scene.pop_layer(),
                None => {}
            },
            Item::Glyphs(index) => {
                let run = &list.runs()[*index as usize];
                if set_paint(scene, &run.paint, run.paint_transform, pictures, &mut stats) {
                    stats.glyph_runs += 1;
                    replay_glyphs(
                        scene,
                        list,
                        run,
                        kept,
                        resources.as_deref_mut(),
                        pictures,
                        &mut stats,
                    );
                }
            }
            Item::BlurredRoundedRect(blur) => {
                stats.draws += 1;
                blurred_rounded_rect(scene, list, blur);
            }
        }
    }
    stats
}

const ROUNDED_RECT_AA_SIGMA_DEVICE: f64 = 0.25;
const MIN_SDF_ROUNDED_RECT_DEVICE_SIDE: f64 = 4.0;

fn try_fill_sdf_rounded_rect(
    scene: &mut Scene,
    list: &DisplayList,
    transform: Affine,
    rect: Rect,
    radii: u32,
) -> bool {
    let rounded = list.rounded(rect, radii);
    let Some(radius) = rounded.radii().as_single_radius() else {
        return false;
    };
    if !radius.is_finite() || radius <= 0.0 {
        return false;
    }
    let [a, b, c, d, _, _] = transform.as_coeffs();
    let sx = a.hypot(b);
    let sy = c.hypot(d);
    let dot = a * c + b * d;
    if !sx.is_finite()
        || !sy.is_finite()
        || sx <= 1e-4
        || (sx - sy).abs() > 1e-4 * sx
        || dot.abs() > 1e-4 * sx * sy
    {
        return false;
    }
    let bounds = rounded.rect().abs();
    let min_dev = bounds.width().min(bounds.height()) * sx;
    if !min_dev.is_finite() || min_dev < MIN_SDF_ROUNDED_RECT_DEVICE_SIDE {
        return false;
    }
    scene.set_transform(transform.pre_translate(bounds.center().to_vec2()));
    scene.fill_blurred_rounded_rect(
        &Rect::from_center_size(Point::ORIGIN, bounds.size()),
        radius as f32,
        (ROUNDED_RECT_AA_SIGMA_DEVICE / sx) as f32,
    );
    true
}

fn blurred_rounded_rect(scene: &mut Scene, list: &DisplayList, blur: &BlurredRoundedRect) {
    scene.set_paint(blur.color);
    scene.reset_paint_transform();
    scene.set_transform(
        list.transform(blur.transform)
            .pre_translate(blur.rect.center().to_vec2()),
    );
    scene.fill_blurred_rounded_rect(
        &Rect::from_center_size(Point::ORIGIN, blur.rect.size()),
        blur.radius,
        blur.std_dev,
    );
}

fn push_shadow(scene: &mut Scene, shadow: &DropShadow) {
    scene.set_transform(Affine::IDENTITY);
    scene.push_filter_layer(Filter::from_primitive(FilterPrimitive::DropShadowOnly {
        dx: shadow.dx,
        dy: shadow.dy,
        std_deviation: shadow.std_dev,
        color: shadow.color,
        edge_mode: EdgeMode::None,
    }));
}

fn font_glyph_kind(
    font_kinds: &mut FxHashMap<(u64, u32), FontGlyphKind>,
    font: &crate::peniko::FontData,
) -> FontGlyphKind {
    *font_kinds
        .entry((font.data.id(), font.index))
        .or_insert_with(|| {
            let Ok(parsed) = FontRef::from_index(font.data.data(), font.index) else {
                return FontGlyphKind::default();
            };
            FontGlyphKind {
                has_bitmaps: parsed.bitmap_strikes().format().is_some(),
                has_colr: parsed.colr().is_ok(),
            }
        })
}

const GLIFO_SCALAR_NEARLY_ZERO_F64: f64 = 1.0 / (1_u64 << 12) as f64;
const GLIFO_MAX_CACHED_FONT_SIZE: f32 = 128.0;

fn positive_uniform_scale_without_skew(run: &GlyphRun) -> Option<f64> {
    let full = run.transform * run.glyph_transform.unwrap_or(Affine::IDENTITY);
    let [a, b, c, d, _, _] = full.as_coeffs();
    (b.abs() <= GLIFO_SCALAR_NEARLY_ZERO_F64
        && c.abs() <= GLIFO_SCALAR_NEARLY_ZERO_F64
        && (a - d).abs() <= GLIFO_SCALAR_NEARLY_ZERO_F64
        && a > 0.0
        && d > 0.0)
        .then_some(d)
}

/// `glifo` 0.5 probes `atlas_cacher.get(key)` speculatively *before* checking
/// `supports_atlas_caching`, and `GlyphCacheKey` omits rotation, skew
/// (including synthetic oblique `glyph_transform`), mirroring, and non-uniform
/// scale. Route only positive uniform-scale, skew-free runs through the GPU
/// glyph atlas so transformed runs cannot alias upright cached glyphs.
fn can_use_gpu_glyph_atlas_for_kind(kind: FontGlyphKind, run: &GlyphRun) -> bool {
    !(run.paired_with_stroke
        || kind.has_bitmaps
        || run.color_glyphs == ColorGlyphs::Mask && kind.has_colr)
        && positive_uniform_scale_without_skew(run).is_some()
}

#[cfg(test)]
fn can_use_gpu_glyph_atlas(
    font_kinds: &mut FxHashMap<(u64, u32), FontGlyphKind>,
    run: &GlyphRun,
) -> bool {
    let kind = font_glyph_kind(font_kinds, &run.font);
    can_use_gpu_glyph_atlas_for_kind(kind, run)
}

/// `glifo` 0.5's `render_outline_glyph_from_atlas` bakes horizontal subpixel
/// buckets into the atlas slot (`tx.floor() + subpixel_offset`) but uses no
/// vertical subpixel buckets and still places the quad at `ty.floor()`,
/// truncating fractional baselines upward by up to 1 px instead of rounding to
/// the nearest device pixel as Skia/Chromium and hinted baselines do.
/// Pre-biasing device Y by +0.5 px on runs that `glifo` routes through its
/// outline atlas turns `ty.floor()` into `⌊ty + 0.5⌋` (round-half-up).
fn atlas_run_transform(kind: FontGlyphKind, run: &GlyphRun) -> Affine {
    if run.hint
        || run.paired_with_stroke
        || kind.has_colr
        || kind.has_bitmaps
        || !matches!(run.style, GlyphStyle::Fill)
        || !matches!(run.paint, Paint::Solid(_))
    {
        return run.transform;
    }
    let Some(scale) = positive_uniform_scale_without_skew(run) else {
        return run.transform;
    };
    if run.font_size * (scale as f32) > GLIFO_MAX_CACHED_FONT_SIZE {
        return run.transform;
    }
    Affine::translate((0.0, 0.5)) * run.transform
}

fn submit_glyph_run<'a, B: GlyphRunBackend<'a>>(
    builder: glifo::GlyphRunBuilder<'a, B>,
    list: &'a DisplayList,
    run: &'a GlyphRun,
) {
    let embolden = run.embolden;
    let mut builder = builder
        .font_size(run.font_size)
        .hint(run.hint)
        .normalized_coords(list.coords_of(run))
        .font_embolden(glifo::FontEmbolden {
            amount: Diagonal2::new(embolden.x, embolden.y),
            join: embolden.join,
            miter_limit: embolden.miter_limit,
            tolerance: embolden.tolerance,
        });
    if let Some(transform) = run.glyph_transform {
        builder = builder.glyph_transform(transform);
    }
    let glyphs = list.glyphs_of(run).iter().copied();
    let _ = match run.style {
        GlyphStyle::Fill => builder.fill_glyphs(glyphs),
        GlyphStyle::Stroke(_) => builder.stroke_glyphs(glyphs),
    };
}

fn replay_glyphs(
    scene: &mut Scene,
    list: &DisplayList,
    run: &GlyphRun,
    kept: &mut Replay,
    resources: Option<&mut Resources>,
    pictures: &mut Pictures<'_>,
    stats: &mut Stats,
) {
    scene.set_fill_rule(Fill::NonZero);
    if let GlyphStyle::Stroke(stroke) = &run.style {
        scene.set_stroke((**stroke).clone());
    }
    if let Some(resources) = resources {
        let kind = font_glyph_kind(&mut kept.font_kinds, &run.font);
        if can_use_gpu_glyph_atlas_for_kind(kind, run) {
            scene.set_transform(atlas_run_transform(kind, run));
            let builder = scene.glyph_run(resources, &run.font).atlas_cache(true);
            submit_glyph_run(builder, list, run);
            return;
        }
    }
    scene.set_transform(run.transform);
    let mask =
        (run.color_glyphs == ColorGlyphs::Mask).then(|| GlyphMask::new(scene.paint().clone(), run));
    let target = GlyphScene {
        scene,
        pictures,
        bitmaps: &mut kept.bitmaps,
        stats,
        mask,
    };
    let builder = glifo::GlyphRunBuilder::new(
        run.font.clone(),
        run.transform,
        run.paint_transform.unwrap_or(Affine::IDENTITY),
        Glyphs {
            scene: target,
            cache: &mut kept.glyphs,
            atlas: None,
            atlas_cache_enabled: false,
        },
    );
    submit_glyph_run(builder, list, run);
}

pub struct StripScene {
    scene: Scene,
    replay: Replay,
}

impl std::fmt::Debug for StripScene {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StripScene")
            .field("width", &self.scene.width())
            .field("height", &self.scene.height())
            .finish_non_exhaustive()
    }
}

impl StripScene {
    #[must_use]
    pub fn new(width: u16, height: u16) -> Self {
        Self {
            scene: Scene::new(width, height),
            replay: Replay::default(),
        }
    }

    pub fn fill(&mut self, list: &DisplayList) -> u32 {
        let (width, height) = (self.scene.width(), self.scene.height());
        self.scene.reset_and_resize(width, height);
        let stats = replay(
            &mut self.scene,
            list,
            &mut self.replay,
            None,
            &mut Pictures {
                bitmap: &mut |paint| {
                    Ok(Image {
                        image: ImageSource::external_texture(
                            TextureId(0),
                            TextureRegion::Full,
                            true,
                        ),
                        sampler: paint.sampler,
                    })
                },
                bound: &|_| true,
            },
        );
        self.replay.maintain();
        stats.draws + stats.glyph_runs
    }
}

struct Glyphs<'a, 'p> {
    scene: GlyphScene<'a, 'p>,
    cache: &'a mut GlyphPrepCache,
    atlas: Option<(&'a mut GlyphAtlas, &'a mut ImageCache)>,
    atlas_cache_enabled: bool,
}

impl<'a> Glyphs<'a, '_> {
    fn take_atlas_cacher(
        atlas_cache_enabled: bool,
        atlas: Option<(&'a mut GlyphAtlas, &'a mut ImageCache)>,
    ) -> AtlasCacher<'a> {
        if atlas_cache_enabled && let Some((glyph_atlas, image_cache)) = atlas {
            AtlasCacher::Enabled(glyph_atlas, image_cache)
        } else {
            AtlasCacher::Disabled
        }
    }
}

impl<'a> GlyphRunBackend<'a> for Glyphs<'a, '_> {
    fn atlas_cache(mut self, enabled: bool) -> Self {
        self.atlas_cache_enabled = enabled;
        self
    }

    fn fill_glyphs<Iter>(
        mut self,
        run: glifo::GlyphRun<'a>,
        glyphs: Iter,
    ) -> Result<(), GlyphRenderError>
    where
        Iter: Iterator<Item = glifo::Glyph> + Clone,
    {
        let atlas_cacher = Self::take_atlas_cacher(self.atlas_cache_enabled, self.atlas);
        run.build(glyphs, self.cache.as_mut(), atlas_cacher)
            .fill_glyphs(&mut self.scene)
    }

    fn stroke_glyphs<Iter>(
        mut self,
        run: glifo::GlyphRun<'a>,
        glyphs: Iter,
    ) -> Result<(), GlyphRenderError>
    where
        Iter: Iterator<Item = glifo::Glyph> + Clone,
    {
        let atlas_cacher = Self::take_atlas_cacher(self.atlas_cache_enabled, self.atlas);
        let mut glyph_run = run.build(glyphs, self.cache.as_mut(), atlas_cacher);
        let stroke = self.scene.scene.stroke().clone();
        let mut adjusted = stroke.clone();
        adjusted.width *= glyph_run.stroke_adjustment();
        self.scene.scene.set_stroke(adjusted);
        let result = glyph_run.stroke_glyphs(&mut self.scene);
        self.scene.scene.set_stroke(stroke);
        result
    }

    fn render_decoration<Iter>(
        mut self,
        run: glifo::GlyphRun<'a>,
        glyphs: Iter,
        x_range: RangeInclusive<f32>,
        baseline_y: f32,
        offset: f32,
        size: f32,
        buffer: f32,
    ) where
        Iter: Iterator<Item = glifo::Glyph> + Clone,
    {
        let atlas_cacher = Self::take_atlas_cacher(self.atlas_cache_enabled, self.atlas);
        run.build(glyphs, self.cache.as_mut(), atlas_cacher)
            .render_decoration(x_range, baseline_y, offset, size, buffer, &mut self.scene);
    }
}

struct GlyphScene<'a, 'p> {
    scene: &'a mut Scene,
    pictures: &'a mut Pictures<'p>,
    bitmaps: &'a mut GlyphBitmaps,
    stats: &'a mut Stats,
    mask: Option<GlyphMask>,
}

const SOURCE_IN: BlendMode = BlendMode::new(Mix::Normal, Compose::SrcIn);

struct GlyphMask {
    paint: PaintType,
    paint_transform: Affine,
    transform: Affine,
    depth: u32,
    bitmap: bool,
    tinted: bool,
    area: Option<(Rect, Affine)>,
}

impl GlyphMask {
    fn new(paint: PaintType, run: &GlyphRun) -> Self {
        Self {
            paint,
            paint_transform: run.transform * run.paint_transform.unwrap_or(Affine::IDENTITY),
            transform: run.transform,
            depth: 0,
            bitmap: false,
            tinted: false,
            area: None,
        }
    }

    fn fill(&self, scene: &mut Scene, area: &Rect, transform: Affine) {
        scene.set_transform(transform);
        scene.set_paint(self.paint.clone());
        scene.set_paint_transform(transform.inverse() * self.paint_transform);
        scene.push_blend_layer(SOURCE_IN);
        scene.fill_rect(area);
        scene.pop_layer();
    }

    fn push(&mut self, area: Option<Rect>) -> bool {
        let opens = self.depth == 0 && area.is_some();
        if opens {
            self.area = area.map(|area| (area, self.transform));
        }
        self.depth += 1;
        opens
    }

    fn pop(&mut self) -> Option<(Rect, Affine)> {
        self.depth = self.depth.saturating_sub(1);
        if self.depth == 0 {
            self.area.take()
        } else {
            None
        }
    }
}

impl glifo::DrawSink for GlyphScene<'_, '_> {
    fn set_transform(&mut self, t: Affine) {
        if let Some(mask) = &mut self.mask {
            mask.transform = t;
        }
        glifo::DrawSink::set_transform(self.scene, t);
    }

    fn set_paint(&mut self, paint: AtlasPaint) {
        glifo::DrawSink::set_paint(self.scene, paint);
    }

    fn set_paint_transform(&mut self, t: Affine) {
        glifo::DrawSink::set_paint_transform(self.scene, t);
    }

    fn fill_path(&mut self, path: &BezPath) {
        glifo::DrawSink::fill_path(self.scene, path);
    }

    fn fill_rect(&mut self, rect: &Rect) {
        if let Some(mask) = &mut self.mask
            && std::mem::take(&mut mask.bitmap)
        {
            self.scene.push_clip_layer(&rect.to_path(FILL_TOLERANCE));
            self.scene.fill_rect(rect);
            mask.fill(self.scene, rect, mask.transform);
            self.scene.pop_layer();
            return;
        }
        glifo::DrawSink::fill_rect(self.scene, rect);
    }

    fn push_clip_layer(&mut self, clip: &BezPath) {
        if let Some(mask) = &mut self.mask {
            mask.push(Some(clip.bounding_box()));
        }
        glifo::DrawSink::push_clip_layer(self.scene, clip);
    }

    fn push_clip_path(&mut self, clip: &BezPath) {
        if let Some(mask) = &mut self.mask {
            mask.push(None);
        }
        glifo::DrawSink::push_clip_path(self.scene, clip);
    }

    fn push_clip_rect(&mut self, clip: &Rect) {
        if let Some(mask) = &mut self.mask
            && mask.push(Some(*clip))
        {
            self.scene.push_clip_layer(&clip.to_path(FILL_TOLERANCE));
            return;
        }
        glifo::DrawSink::push_clip_rect(self.scene, clip);
    }

    fn push_blend_layer(&mut self, blend_mode: BlendMode) {
        if let Some(mask) = &mut self.mask {
            mask.push(None);
        }
        glifo::DrawSink::push_blend_layer(self.scene, blend_mode);
    }

    fn pop_layer(&mut self) {
        if let Some(mask) = &mut self.mask
            && let Some((area, transform)) = mask.pop()
        {
            mask.fill(self.scene, &area, transform);
        }
        glifo::DrawSink::pop_layer(self.scene);
    }

    fn pop_clip_path(&mut self) {
        if let Some(mask) = &mut self.mask
            && let Some((area, transform)) = mask.pop()
        {
            mask.fill(self.scene, &area, transform);
            self.scene.pop_layer();
            return;
        }
        glifo::DrawSink::pop_clip_path(self.scene);
    }

    fn width(&self) -> u16 {
        glifo::DrawSink::width(&*self.scene)
    }

    fn height(&self) -> u16 {
        glifo::DrawSink::height(&*self.scene)
    }
}

impl glifo::GlyphRenderer for GlyphScene<'_, '_> {
    type SavedState = <Scene as glifo::GlyphRenderer>::SavedState;

    fn save_state(&mut self) -> Self::SavedState {
        glifo::GlyphRenderer::save_state(self.scene)
    }

    fn restore_state(&mut self, state: Self::SavedState) {
        glifo::GlyphRenderer::restore_state(self.scene, state);
    }

    fn stroke_path(&mut self, path: &BezPath) {
        glifo::GlyphRenderer::stroke_path(self.scene, path);
    }

    fn set_paint_image(&mut self, image: Image) {
        match &image.image {
            ImageSource::Pixmap(pixmap) => {
                if let Some(mask) = &mut self.mask {
                    mask.bitmap = true;
                }
                let paint = ImagePaint {
                    image: self.bitmaps.image(pixmap),
                    sampler: image.sampler,
                };
                match (self.pictures.bitmap)(&paint) {
                    Ok(image) => self.scene.set_paint(image),
                    Err(missing) => {
                        match missing {
                            Missing::Unreadable => self.stats.images_skipped += 1,
                            Missing::Lost => self.stats.images_lost += 1,
                        }
                        self.scene.set_paint(Color::TRANSPARENT);
                    }
                }
                self.scene.reset_paint_transform();
            }
            ImageSource::Atlas(_) => {
                if let Some(mask) = &mut self.mask {
                    mask.bitmap = !mask.tinted;
                }
                glifo::GlyphRenderer::set_paint_image(self.scene, image);
            }
            ImageSource::ExternalTexture { .. } => {
                glifo::GlyphRenderer::set_paint_image(self.scene, image);
            }
        }
    }

    fn set_tint(&mut self, tint: Option<Tint>) {
        if let Some(mask) = &mut self.mask {
            mask.tinted = tint.is_some();
        }
        glifo::GlyphRenderer::set_tint(self.scene, tint);
    }

    fn get_context_color(&self) -> Color {
        glifo::GlyphRenderer::get_context_color(&*self.scene)
    }

    fn current_paint(&self) -> &PaintType {
        glifo::GlyphRenderer::current_paint(&*self.scene)
    }

    fn atlas_image_source(&self, atlas_slot: &AtlasSlot) -> ImageSource {
        glifo::GlyphRenderer::atlas_image_source(&*self.scene, atlas_slot)
    }

    fn atlas_paint_transform(&self, atlas_slot: &AtlasSlot) -> Affine {
        glifo::GlyphRenderer::atlas_paint_transform(&*self.scene, atlas_slot)
    }
}

#[cfg(not(target_arch = "wasm32"))]
const MAX_BITMAP_BYTES: u64 = 128 * 1024 * 1024;
#[cfg(target_arch = "wasm32")]
const MAX_BITMAP_BYTES: u64 = 64 * 1024 * 1024;

const MIN_LAYER_SIDE: u16 = 512;
const GLYPH_ATLAS_SIDE: u16 = 512;
#[cfg(not(target_arch = "wasm32"))]
const MAX_GLYPH_ATLAS_PAGES: usize = 32;
#[cfg(target_arch = "wasm32")]
const MAX_GLYPH_ATLAS_PAGES: usize = 16;

fn glyph_atlas_config(max_texture_dimension_2d: u16) -> AtlasConfig {
    let side = GLYPH_ATLAS_SIDE.min(max_texture_dimension_2d);
    AtlasConfig {
        initial_atlas_count: 0,
        max_atlases: MAX_GLYPH_ATLAS_PAGES,
        atlas_size: (side, side),
        auto_grow: true,
        ..AtlasConfig::default()
    }
}

fn render_settings(device: &wgpu::Device) -> RenderSettings {
    let longest = u16::try_from(device.limits().max_texture_dimension_2d).unwrap_or(u16::MAX);
    RenderSettings::default().with_memory_settings(MemorySettings {
        glyph_atlas_config: glyph_atlas_config(longest),
        layers_config: LayersConfig {
            max_textures: None,
            min_texture_size: SizeU16::new(MIN_LAYER_SIDE.min(longest)),
            max_texture_size: SizeU16::new(longest),
        },
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum BitmapKey {
    Blob {
        blob: u64,
        width: u32,
        height: u32,
        layout: (u8, u8),
    },
    Picture(PictureId),
}

impl BitmapKey {
    fn of(image: &ImageDescriptor) -> Self {
        Self::Blob {
            blob: image.blob,
            width: image.width,
            height: image.height,
            layout: (image.format as u8, image.alpha_type as u8),
        }
    }

    #[cfg(test)]
    fn blob(&self) -> Option<u64> {
        match self {
            Self::Blob { blob, .. } => Some(*blob),
            Self::Picture(_) => None,
        }
    }

    fn drawn(image: &ImageRef) -> Self {
        image
            .picture
            .map_or_else(|| Self::of(&image.descriptor), Self::Picture)
    }
}

#[derive(Clone, Copy)]
struct Pin {
    target: u64,
    generation: u64,
}

struct Bitmap {
    id: TextureId,
    view: wgpu::TextureView,
    bytes: u64,
    written: Option<(u64, ImageDescriptor)>,
    last_drawn: u64,
    pins: SmallVec<[Pin; 2]>,
    leases: u32,
}

impl Bitmap {
    fn image(&self, sampler: ImageSampler) -> Image {
        Image {
            image: ImageSource::external_texture(self.id, TextureRegion::Full, true),
            sampler,
        }
    }

    fn mark(&mut self, drawing: &mut Drawing<'_>, targets: &FxHashMap<u64, u64>) {
        let (generation, stamp) = drawing.tick.expect("a drawing render has ticked");
        self.last_drawn = stamp;
        let pinned_now = Pin {
            target: drawing.target,
            generation,
        };
        if self
            .pins
            .iter()
            .any(|pin| pin.target == pinned_now.target && pin.generation == generation)
        {
            return;
        }
        self.pins
            .retain(|pin| pin.target != drawing.target && targets.contains_key(&pin.target));
        self.pins.push(pinned_now);
        drawing.textures.push((self.id, self.view.clone()));
    }

    fn pinned(&self, targets: &FxHashMap<u64, u64>) -> bool {
        self.pins.iter().any(|pin| {
            targets
                .get(&pin.target)
                .is_some_and(|&now| pin.generation + PINNED_RENDERS > now)
        })
    }
}

const PINNED_RENDERS: u64 = 4;

struct PremultiplyPass {
    source_layout: wgpu::BindGroupLayout,
    pipeline: wgpu::RenderPipeline,
}

impl PremultiplyPass {
    fn new(device: &wgpu::Device) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("terminus bitmap premultiply"),
            source: wgpu::ShaderSource::Wgsl(include_str!("premultiply.wgsl").into()),
        });
        let source_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("terminus bitmap premultiply source"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            }],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("terminus bitmap premultiply"),
            bind_group_layouts: &[Some(&source_layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("terminus bitmap premultiply"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_full"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs_premultiply"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        Self {
            source_layout,
            pipeline,
        }
    }

    fn run(&self, gpu: &SharedGpu, source: &wgpu::TextureView, target: &wgpu::TextureView) {
        let bind_group = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("terminus bitmap premultiply source"),
            layout: &self.source_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(source),
            }],
        });
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("terminus bitmap premultiply"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("terminus bitmap premultiply"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        gpu.submit([encoder.finish()]);
    }
}

pub(crate) struct SharedRaster {
    renderers: Mutex<Vec<(wgpu::TextureFormat, Box<Paired>)>>,
    premultiply: OnceLock<PremultiplyPass>,
    bitmaps: Mutex<Bitmaps>,
    uploads: AtomicU64,
    #[cfg(test)]
    built: AtomicU64,
}

impl std::fmt::Debug for SharedRaster {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedRaster").finish_non_exhaustive()
    }
}

struct Paired {
    renderer: Renderer,
    resources: Resources,
}

const MAX_IDLE_RENDERERS_PER_FORMAT: usize = 1;

impl Paired {
    fn new(device: &wgpu::Device, queue: &wgpu::Queue, format: wgpu::TextureFormat) -> Self {
        let (renderer, resources) = Renderer::new_with(
            device,
            queue,
            &RenderTargetConfig {
                format,
                width: 1,
                height: 1,
            },
            render_settings(device),
        );
        Self {
            renderer,
            resources,
        }
    }

    fn reset_and_shrink(&mut self) {
        self.renderer.reset_and_shrink(&mut self.resources);
    }
}

pub(crate) struct Bitmaps {
    entries: FxHashMap<BitmapKey, Bitmap>,
    bytes: u64,
    targets: FxHashMap<u64, u64>,
    leases: FxHashMap<u64, Vec<BitmapKey>>,
    stamp: u64,
    budget: u64,
}

struct Drawing<'a> {
    target: u64,
    generation: &'a mut u64,
    tick: Option<(u64, u64)>,
    textures: &'a mut Vec<(TextureId, wgpu::TextureView)>,
}

impl Bitmaps {
    fn new(budget: u64) -> Self {
        Self {
            entries: FxHashMap::default(),
            bytes: 0,
            targets: FxHashMap::default(),
            leases: FxHashMap::default(),
            stamp: 0,
            budget,
        }
    }

    fn hit(
        &mut self,
        key: &BitmapKey,
        sampler: ImageSampler,
        drawing: &mut Drawing<'_>,
    ) -> Option<Image> {
        if drawing.tick.is_none() {
            *drawing.generation += 1;
            self.stamp += 1;
            self.targets.insert(drawing.target, *drawing.generation);
            drawing.tick = Some((*drawing.generation, self.stamp));
        }
        let bitmap = self.entries.get_mut(key)?;
        bitmap.mark(drawing, &self.targets);
        Some(bitmap.image(sampler))
    }

    fn insert(
        &mut self,
        key: BitmapKey,
        mut bitmap: Bitmap,
        sampler: ImageSampler,
        drawing: &mut Drawing<'_>,
    ) -> Image {
        bitmap.mark(drawing, &self.targets);
        self.bytes += bitmap.bytes;
        self.entries
            .entry(key)
            .insert_entry(bitmap)
            .get()
            .image(sampler)
    }

    fn release(&mut self) {
        while self.bytes > self.budget {
            let victim = self
                .entries
                .iter()
                .filter(|(_, bitmap)| bitmap.leases == 0 && !bitmap.pinned(&self.targets))
                .min_by_key(|(_, bitmap)| bitmap.last_drawn)
                .map(|(key, _)| *key);
            let Some(key) = victim else {
                break;
            };
            let bitmap = self
                .entries
                .remove(&key)
                .expect("the victim was just found in the table");
            self.bytes -= bitmap.bytes;
        }
    }
}

impl Bitmaps {
    fn lease(&mut self, owner: u64, image: &ImageDescriptor) -> bool {
        let key = BitmapKey::of(image);
        let Some(bitmap) = self.entries.get_mut(&key) else {
            return false;
        };
        bitmap.leases += 1;
        self.leases.entry(owner).or_default().push(key);
        true
    }

    fn lease_picture(&mut self, owner: u64, picture: PictureId) -> Option<(u64, ImageDescriptor)> {
        let key = BitmapKey::Picture(picture);
        let bitmap = self.entries.get_mut(&key)?;
        let held = self.leases.entry(owner).or_default();
        if !held.contains(&key) {
            held.push(key);
            bitmap.leases += 1;
        }
        bitmap.written
    }

    fn replace_leases<'a>(
        &mut self,
        owner: u64,
        held: impl IntoIterator<Item = &'a ImageDescriptor>,
        pictures: impl IntoIterator<Item = PictureId>,
    ) {
        let mut keys = Vec::new();
        let held = held
            .into_iter()
            .map(BitmapKey::of)
            .chain(pictures.into_iter().map(BitmapKey::Picture));
        for key in held {
            if let Some(bitmap) = self.entries.get_mut(&key) {
                bitmap.leases += 1;
                keys.push(key);
            }
        }
        let old = self.leases.insert(owner, keys).unwrap_or_default();
        self.unlease(&old);
    }

    fn end_leases(&mut self, owner: u64) {
        if let Some(old) = self.leases.remove(&owner) {
            self.unlease(&old);
        }
    }

    fn unlease(&mut self, keys: &[BitmapKey]) {
        for key in keys {
            if let Some(bitmap) = self.entries.get_mut(key) {
                bitmap.leases -= 1;
            }
        }
    }
}

pub(crate) struct BitmapLeases {
    gpu: Arc<SharedGpu>,
    owner: u64,
}

impl std::fmt::Debug for BitmapLeases {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BitmapLeases")
            .field("owner", &self.owner)
            .finish_non_exhaustive()
    }
}

impl BitmapLeases {
    pub(crate) fn new(gpu: &Arc<SharedGpu>) -> Self {
        Self {
            gpu: Arc::clone(gpu),
            owner: next_target(),
        }
    }

    pub(crate) fn on(&self, gpu: &Arc<SharedGpu>) -> bool {
        Arc::ptr_eq(&self.gpu, gpu)
    }

    pub(crate) fn lease(&self, image: &ImageDescriptor) -> bool {
        self.gpu.raster.bitmaps().lease(self.owner, image)
    }

    pub(crate) fn replace<'a>(
        &self,
        held: impl IntoIterator<Item = &'a ImageDescriptor>,
        pictures: impl IntoIterator<Item = PictureId>,
    ) {
        self.gpu
            .raster
            .bitmaps()
            .replace_leases(self.owner, held, pictures);
    }

    pub(crate) fn lease_picture(&self, picture: PictureId) -> Option<(u64, ImageDescriptor)> {
        self.gpu.raster.bitmaps().lease_picture(self.owner, picture)
    }

    pub(crate) fn write_picture<W: FrameWriter>(
        &self,
        picture: PictureId,
        generation: u64,
        descriptor: ImageDescriptor,
        frame: &PictureFrame<W>,
    ) -> bool {
        self.gpu.raster.write_picture(
            &self.gpu, self.owner, picture, generation, descriptor, frame,
        )
    }

    pub(crate) fn upload_frame<W: FrameWriter>(
        &self,
        descriptor: &ImageDescriptor,
        frame: &W,
    ) -> bool {
        if self.lease(descriptor) {
            return true;
        }
        self.gpu
            .raster
            .upload_frame(&self.gpu, self.owner, descriptor, frame)
    }

    pub(crate) fn uploads(&self) -> u64 {
        self.gpu.raster.uploads.load(Ordering::Acquire)
    }
}

impl Drop for BitmapLeases {
    fn drop(&mut self) {
        self.gpu.raster.bitmaps().end_leases(self.owner);
    }
}

const BITMAP_USAGE: wgpu::TextureUsages =
    wgpu::TextureUsages::TEXTURE_BINDING.union(wgpu::TextureUsages::COPY_DST);

const PREMULTIPLY_TARGET_USAGE: wgpu::TextureUsages =
    wgpu::TextureUsages::TEXTURE_BINDING.union(wgpu::TextureUsages::RENDER_ATTACHMENT);

const FRAME_USAGE: wgpu::TextureUsages = BITMAP_USAGE.union(wgpu::TextureUsages::RENDER_ATTACHMENT);

fn bitmap_texture(
    device: &wgpu::Device,
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
    usage: wgpu::TextureUsages,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("terminus bitmap"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage,
        view_formats: &[],
    })
}

enum PixelUpload<'a> {
    Direct {
        texels: &'a [u8],
        format: wgpu::TextureFormat,
    },
    StraightAlpha {
        texels: &'a [u8],
        src_format: wgpu::TextureFormat,
    },
}

impl PixelUpload<'_> {
    const fn target_format(&self) -> wgpu::TextureFormat {
        match self {
            Self::Direct { format, .. } => *format,
            Self::StraightAlpha { .. } => wgpu::TextureFormat::Rgba8Unorm,
        }
    }

    const fn usage(&self) -> wgpu::TextureUsages {
        match self {
            Self::Direct { .. } => BITMAP_USAGE,
            Self::StraightAlpha { .. } => PREMULTIPLY_TARGET_USAGE,
        }
    }

    const fn bytes(&self) -> u64 {
        match self {
            Self::Direct { texels, .. } | Self::StraightAlpha { texels, .. } => texels.len() as u64,
        }
    }

    fn write(&self, gpu: &SharedGpu, texture: &wgpu::Texture, width: u32, height: u32) {
        match self {
            Self::Direct { texels, .. } => write_texels(&gpu.queue, texture, texels, width, height),
            Self::StraightAlpha { texels, src_format } => {
                let staging = bitmap_texture(&gpu.device, width, height, *src_format, BITMAP_USAGE);
                write_texels(&gpu.queue, &staging, texels, width, height);
                let src_view = staging.create_view(&wgpu::TextureViewDescriptor::default());
                let dst_view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                gpu.raster
                    .premultiply
                    .get_or_init(|| PremultiplyPass::new(&gpu.device))
                    .run(gpu, &src_view, &dst_view);
            }
        }
    }
}

enum Content<'a, W> {
    Pixels(PixelUpload<'a>),
    Frame(&'a W),
}

impl<W: FrameWriter> Content<'_, W> {
    const fn target_format(&self) -> wgpu::TextureFormat {
        match self {
            Self::Pixels(upload) => upload.target_format(),
            Self::Frame(_) => wgpu::TextureFormat::Rgba8Unorm,
        }
    }

    const fn usage(&self) -> wgpu::TextureUsages {
        match self {
            Self::Pixels(upload) => upload.usage(),
            Self::Frame(_) => FRAME_USAGE,
        }
    }

    fn bytes(&self, width: u32, height: u32) -> u64 {
        match self {
            Self::Pixels(upload) => upload.bytes(),
            Self::Frame(_) => u64::from(width) * u64::from(height) * 4,
        }
    }

    fn write(&self, gpu: &SharedGpu, texture: &wgpu::Texture, width: u32, height: u32) -> bool {
        match self {
            Self::Pixels(upload) => {
                upload.write(gpu, texture, width, height);
                true
            }
            Self::Frame(frame) => frame.write(&FrameTarget {
                device: &gpu.device,
                queue: &gpu.queue,
                texture,
                size: (width, height),
            }),
        }
    }
}

fn write_texels(
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    texels: &[u8],
    width: u32,
    height: u32,
) {
    queue.write_texture(
        texture.as_image_copy(),
        texels,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(4 * width),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
}

impl SharedRaster {
    pub(crate) fn new() -> Self {
        Self {
            renderers: Mutex::new(Vec::new()),
            premultiply: OnceLock::new(),
            bitmaps: Mutex::new(Bitmaps::new(MAX_BITMAP_BYTES)),
            uploads: AtomicU64::new(0),
            #[cfg(test)]
            built: AtomicU64::new(0),
        }
    }

    fn checkout(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        format: wgpu::TextureFormat,
    ) -> Box<Paired> {
        let existing = {
            let mut pool = self.pool();
            pool.iter()
                .rposition(|(entry_format, _)| *entry_format == format)
                .map(|index| pool.swap_remove(index).1)
        };
        existing.unwrap_or_else(|| self.build(device, queue, format))
    }

    #[cfg_attr(
        not(test),
        expect(clippy::unused_self, reason = "only tests count the renderers built")
    )]
    fn build(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        format: wgpu::TextureFormat,
    ) -> Box<Paired> {
        #[cfg(test)]
        self.built.fetch_add(1, Ordering::Relaxed);
        Box::new(Paired::new(device, queue, format))
    }

    fn checkin(&self, format: wgpu::TextureFormat, mut paired: Box<Paired>) {
        if self.idle(format) >= MAX_IDLE_RENDERERS_PER_FORMAT {
            return;
        }
        paired.reset_and_shrink();
        self.park(format, paired);
    }

    fn park(&self, format: wgpu::TextureFormat, paired: Box<Paired>) {
        let mut pool = self.pool();
        if Self::idle_in(&pool, format) < MAX_IDLE_RENDERERS_PER_FORMAT {
            pool.push((format, paired));
        }
    }

    fn pool(&self) -> MutexGuard<'_, Vec<(wgpu::TextureFormat, Box<Paired>)>> {
        self.renderers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn idle(&self, format: wgpu::TextureFormat) -> usize {
        Self::idle_in(&self.pool(), format)
    }

    fn idle_in(pool: &[(wgpu::TextureFormat, Box<Paired>)], format: wgpu::TextureFormat) -> usize {
        pool.iter()
            .filter(|(entry_format, _)| *entry_format == format)
            .count()
    }

    #[cfg(test)]
    pub(crate) fn idle_renderers(&self, format: wgpu::TextureFormat) -> usize {
        self.idle(format)
    }

    #[cfg(test)]
    pub(crate) fn built_renderers(&self) -> u64 {
        self.built.load(Ordering::Relaxed)
    }

    fn bitmaps(&self) -> MutexGuard<'_, Bitmaps> {
        self.bitmaps.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    pub(crate) fn set_bitmap_budget(&self, bytes: u64) {
        self.bitmaps().budget = bytes;
    }

    #[cfg(test)]
    pub(crate) fn picture_texture(&self, picture: PictureId) -> Option<(u64, u32, u32)> {
        let bitmaps = self.bitmaps();
        let bitmap = bitmaps.entries.get(&BitmapKey::Picture(picture))?;
        let texture = bitmap.view.texture();
        Some((bitmap.id.0, texture.width(), texture.height()))
    }

    fn bitmap(
        &self,
        gpu: &SharedGpu,
        image: &ImageRef,
        sampler: ImageSampler,
        drawing: &mut Drawing<'_>,
    ) -> Result<Image, Missing> {
        let key = BitmapKey::drawn(image);
        if let Some(image) = self.bitmaps().hit(&key, sampler, drawing) {
            return Ok(image);
        }
        let longest = gpu.device.limits().max_texture_dimension_2d;
        let descriptor = &image.descriptor;
        if descriptor.width > longest || descriptor.height > longest {
            return Err(Missing::Unreadable);
        }
        let pixels = image.pixels().ok_or(Missing::Lost)?;
        let upload = pixel_upload(&pixels).ok_or(Missing::Unreadable)?;
        let texture = bitmap_texture(
            &gpu.device,
            descriptor.width,
            descriptor.height,
            upload.target_format(),
            upload.usage(),
        );
        upload.write(gpu, &texture, descriptor.width, descriptor.height);
        let id = TextureId(next_texture_id());
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bytes = upload.bytes();
        drop(pixels);
        let mut bitmaps = self.bitmaps();
        if let Some(image) = bitmaps.hit(&key, sampler, drawing) {
            return Ok(image);
        }
        let bitmap = Bitmap {
            id,
            view,
            bytes,
            written: None,
            last_drawn: 0,
            pins: SmallVec::new(),
            leases: 0,
        };
        let image = bitmaps.insert(key, bitmap, sampler, drawing);
        self.uploads.fetch_add(1, Ordering::Release);
        Ok(image)
    }

    fn write_picture<W: FrameWriter>(
        &self,
        gpu: &SharedGpu,
        owner: u64,
        picture: PictureId,
        generation: u64,
        descriptor: ImageDescriptor,
        frame: &PictureFrame<W>,
    ) -> bool {
        let longest = gpu.device.limits().max_texture_dimension_2d;
        let (width, height) = (descriptor.width, descriptor.height);
        if width == 0 || height == 0 || width > longest || height > longest {
            return false;
        }
        let content = match frame {
            PictureFrame::Pixels(pixels) => {
                let Some(upload) = pixel_upload(pixels) else {
                    return false;
                };
                Content::Pixels(upload)
            }
            PictureFrame::Platform(frame) => Content::Frame(frame),
        };
        let key = BitmapKey::Picture(picture);
        let target_format = content.target_format();
        let usage = content.usage();
        let held = self.bitmaps().entries.get(&key).map(|bitmap| {
            let texture = bitmap.view.texture();
            (
                bitmap.id,
                (texture.width(), texture.height()) == (width, height)
                    && texture.format() == target_format
                    && texture.usage().contains(usage),
                texture.clone(),
            )
        });
        let replaced = if let Some((_, true, texture)) = &held {
            if !content.write(gpu, texture, width, height) {
                return false;
            }
            None
        } else {
            let texture = bitmap_texture(&gpu.device, width, height, target_format, usage);
            if !content.write(gpu, &texture, width, height) {
                return false;
            }
            let id = held
                .as_ref()
                .map_or_else(|| TextureId(next_texture_id()), |(id, _, _)| *id);
            Some((
                id,
                texture.create_view(&wgpu::TextureViewDescriptor::default()),
            ))
        };
        let bytes = content.bytes(width, height);
        self.store_picture(
            owner, picture, generation, descriptor, held, replaced, bytes,
        );
        true
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the lease owner, the frame with its two names, its two textures and its content"
    )]
    fn store_picture(
        &self,
        owner: u64,
        picture: PictureId,
        generation: u64,
        descriptor: ImageDescriptor,
        held: Option<(TextureId, bool, wgpu::Texture)>,
        replaced: Option<(TextureId, wgpu::TextureView)>,
        bytes: u64,
    ) {
        let key = BitmapKey::Picture(picture);
        let mut bitmaps = self.bitmaps();
        let Bitmaps {
            entries,
            bytes: total,
            leases,
            ..
        } = &mut *bitmaps;
        let written = Some((generation, descriptor));
        if let Some(bitmap) = entries.get_mut(&key) {
            if let Some((_, view)) = replaced {
                bitmap.view = view;
            }
            *total = *total - bitmap.bytes + bytes;
            bitmap.bytes = bytes;
            bitmap.written = written;
        } else {
            let (id, view) = replaced.unwrap_or_else(|| {
                let (id, _, texture) = held.expect("a write in place had a texture");
                (
                    id,
                    texture.create_view(&wgpu::TextureViewDescriptor::default()),
                )
            });
            *total += bytes;
            entries.insert(
                key,
                Bitmap {
                    id,
                    view,
                    bytes,
                    written,
                    last_drawn: 0,
                    pins: SmallVec::new(),
                    leases: 0,
                },
            );
        }
        let held = leases.entry(owner).or_default();
        if !held.contains(&key) {
            held.push(key);
            entries
                .get_mut(&key)
                .expect("the picture's texture was just written")
                .leases += 1;
        }
        drop(bitmaps);
        self.uploads.fetch_add(1, Ordering::Release);
    }

    fn upload_frame<W: FrameWriter>(
        &self,
        gpu: &SharedGpu,
        owner: u64,
        descriptor: &ImageDescriptor,
        frame: &W,
    ) -> bool {
        let longest = gpu.device.limits().max_texture_dimension_2d;
        let (width, height) = (descriptor.width, descriptor.height);
        if width == 0 || height == 0 || width > longest || height > longest {
            return false;
        }
        let content = Content::Frame(frame);
        let texture = bitmap_texture(
            &gpu.device,
            width,
            height,
            content.target_format(),
            content.usage(),
        );
        if !content.write(gpu, &texture, width, height) {
            return false;
        }
        let key = BitmapKey::of(descriptor);
        let mut bitmaps = self.bitmaps();
        if !bitmaps.entries.contains_key(&key) {
            let bytes = content.bytes(width, height);
            bitmaps.bytes += bytes;
            bitmaps.entries.insert(
                key,
                Bitmap {
                    id: TextureId(next_texture_id()),
                    view: texture.create_view(&wgpu::TextureViewDescriptor::default()),
                    bytes,
                    written: None,
                    last_drawn: 0,
                    pins: SmallVec::new(),
                    leases: 0,
                },
            );
            self.uploads.fetch_add(1, Ordering::Release);
        }
        bitmaps.lease(owner, descriptor)
    }

    fn render(
        &self,
        gpu: &SharedGpu,
        scene: &Scene,
        view: &wgpu::TextureView,
        bindings: &TextureBindings,
        clear: Option<Color>,
        stats: &mut Stats,
    ) -> Result<(), String> {
        let encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("terminus vello_gpu frame"),
            });
        let format = view.texture().format();
        let waited = ClockInstant::now();
        let mut paired = self.checkout(&gpu.device, &gpu.queue, format);
        stats.wait = waited.elapsed();
        let result = Self::render_paired(
            gpu,
            &mut paired,
            encoder,
            scene,
            view,
            bindings,
            clear,
            stats,
        );
        self.checkin(format, paired);
        self.bitmaps().release();
        result
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one render submission's device, target-format renderer, encoder, scene and timing"
    )]
    fn render_paired(
        gpu: &SharedGpu,
        paired: &mut Paired,
        mut encoder: wgpu::CommandEncoder,
        scene: &Scene,
        view: &wgpu::TextureView,
        bindings: &TextureBindings,
        clear: Option<Color>,
        stats: &mut Stats,
    ) -> Result<(), String> {
        let started = ClockInstant::now();
        let Paired {
            renderer,
            resources,
        } = paired;
        let mut options = RenderOptions::default();
        if let Some(clear) = clear {
            options.target_init = TargetInit::Clear(ClearSettings::Viewport {
                color: clear.convert(),
            });
        } else {
            options.target_init = TargetInit::SrcOver;
        }
        let result = gpu.submitting(|queue| {
            let result = renderer.render(
                scene,
                resources,
                &mut encoder,
                RenderTarget {
                    view,
                    depth_view: None,
                },
                bindings,
                options,
            );
            queue.submit([encoder.finish()]);
            result
        });
        stats.render = started.elapsed();
        result.map_err(|error| error.to_string())
    }
}

fn readable(image: &ImageData) -> bool {
    let (width, height) = (image.width as usize, image.height as usize);
    width != 0 && height != 0 && image.data.data().len() >= width * 4 * height
}

fn wgpu_image_format(format: ImageFormat) -> Option<wgpu::TextureFormat> {
    match format {
        ImageFormat::Rgba8 => Some(wgpu::TextureFormat::Rgba8Unorm),
        ImageFormat::Bgra8 => Some(wgpu::TextureFormat::Bgra8Unorm),
        _ => None,
    }
}

fn pixel_upload(image: &ImageData) -> Option<PixelUpload<'_>> {
    if !readable(image) {
        return None;
    }
    let src_format = wgpu_image_format(image.format)?;
    let (width, height) = (image.width as usize, image.height as usize);
    let texels = &image.data.data()[..width * 4 * height];
    match image.alpha_type {
        ImageAlphaType::AlphaPremultiplied => Some(PixelUpload::Direct {
            texels,
            format: src_format,
        }),
        ImageAlphaType::Alpha => Some(PixelUpload::StraightAlpha { texels, src_format }),
    }
}

fn next_target() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

impl SparseBackend {
    pub(crate) fn new(gpu: &Arc<SharedGpu>, format: wgpu::TextureFormat) -> Self {
        Self {
            gpu: Arc::clone(gpu),
            target: next_target(),
            generation: 0,
            scene: Scene::new(1, 1),
            replay: Replay::default(),
            format,
            paired: Some(gpu.raster.checkout(&gpu.device, &gpu.queue, format)),
            bound: FxHashMap::default(),
            textures: Vec::new(),
            last: Stats::default(),
            lost: 0,
        }
    }

    pub(crate) const fn format(&self) -> wgpu::TextureFormat {
        self.format
    }

    pub(crate) fn lost(&self) -> u64 {
        self.lost
    }

    pub(crate) fn forget(&mut self) {
        if let Some(paired) = self.paired.take() {
            self.gpu.raster.checkin(self.format, paired);
        }
        self.replay = Replay::default();
    }

    pub(crate) fn bind(&mut self, texture: &Texture, bound: Option<wgpu::Texture>) {
        match bound {
            Some(bound) => {
                self.bound.insert(
                    texture.id(),
                    bound.create_view(&wgpu::TextureViewDescriptor::default()),
                );
            }
            None => {
                self.bound.remove(&texture.id());
            }
        }
    }

    pub(crate) fn render(
        &mut self,
        list: &DisplayList,
        view: &wgpu::TextureView,
        width: u32,
        height: u32,
        base_color: Color,
    ) -> Result<(), String> {
        debug_assert_eq!(
            (view.texture().width(), view.texture().height()),
            (width, height),
            "a target view covers the whole target",
        );
        let (w, h) = (width as u16, height as u16);
        if view.texture().format() != self.format {
            return Err(format!(
                "a {:?} target cannot render into a {:?} texture",
                self.format,
                view.texture().format()
            ));
        }
        let Self {
            gpu,
            target,
            generation,
            scene,
            replay: kept,
            format,
            paired,
            bound,
            textures,
            last,
            lost,
        } = self;
        let SharedGpu {
            device,
            queue,
            raster: shared,
            ..
        } = &**gpu;

        let paired = paired
            .get_or_insert_with(|| shared.checkout(device, queue, *format))
            .as_mut();
        let started = ClockInstant::now();
        scene.reset_and_resize(w, h);
        let underlay = base_color.components[3] > 0.0 && list.blends_at_root();
        if underlay {
            scene.set_transform(Affine::IDENTITY);
            scene.set_fill_rule(Fill::NonZero);
            scene.set_paint(base_color);
            scene.reset_paint_transform();
            scene.fill_rect(&Rect::new(0.0, 0.0, f64::from(w), f64::from(h)));
        }
        let clear = if underlay {
            Color::TRANSPARENT
        } else {
            base_color
        };
        textures.clear();
        let mut drawing = Drawing {
            target: *target,
            generation,
            tick: None,
            textures,
        };
        let mut stats = replay(
            scene,
            list,
            kept,
            Some(&mut paired.resources),
            &mut Pictures {
                bitmap: &mut |paint| shared.bitmap(gpu, &paint.image, paint.sampler, &mut drawing),
                bound: &|id| bound.contains_key(&id),
            },
        );
        kept.maintain();
        let mut bindings = TextureBindings::new();
        for (&id, view) in bound.iter() {
            bindings.insert(TextureId(id), view.clone());
        }
        for (id, view) in drawing.textures.drain(..) {
            bindings.insert(id, view);
        }
        stats.wait = Duration::ZERO;
        stats.encode = started.elapsed();

        let encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("terminus vello_gpu frame"),
        });
        let result = SharedRaster::render_paired(
            gpu,
            paired,
            encoder,
            scene,
            view,
            &bindings,
            Some(clear),
            &mut stats,
        );
        shared.bitmaps().release();
        *lost += u64::from(stats.images_lost);
        *last = stats;
        result
    }
}

impl Drop for SparseBackend {
    fn drop(&mut self) {
        if let Some(paired) = self.paired.take() {
            self.gpu.raster.checkin(self.format, paired);
        }
        self.gpu.raster.bitmaps().targets.remove(&self.target);
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::ops::Range;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    use skrifa::{FontRef, MetadataProvider};

    use super::{BitmapLeases, Bitmaps, PINNED_RENDERS, SparseBackend};
    use crate::kurbo::{Affine, Rect};
    use crate::paint::display_list::{ColorGlyphs, DisplayList, Glyph};
    use crate::peniko::{
        BlendMode, Blob, BrushRef, Color, Extend, Fill, FontData, Gradient, ImageAlphaType,
        ImageBrush, ImageData, ImageFormat, ImageQuality, ImageSampler,
    };
    use crate::render::gpu::{SharedGpu, readback_target};
    use crate::render::image::ImageDescriptor;

    const RED: [u8; 4] = [255, 0, 0, 255];
    const BLUE: [u8; 4] = [0, 0, 255, 255];

    struct Rig {
        gpu: Arc<SharedGpu>,
        backend: SparseBackend,
        target: wgpu::Texture,
        width: u32,
        height: u32,
    }

    impl Rig {
        fn new(width: u32, height: u32) -> Self {
            Self::on(&SharedGpu::private(), width, height)
        }

        fn on(gpu: &Arc<SharedGpu>, width: u32, height: u32) -> Self {
            let gpu = Arc::clone(gpu);
            let backend = SparseBackend::new(&gpu, wgpu::TextureFormat::Rgba8Unorm);
            let target = gpu.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("sparse test target"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            Self {
                gpu,
                backend,
                target,
                width,
                height,
            }
        }

        fn render(&mut self, scene: &DisplayList) -> Pixels {
            let device = &self.gpu.device;
            let view = self
                .target
                .create_view(&wgpu::TextureViewDescriptor::default());
            self.backend
                .render(scene, &view, self.width, self.height, Color::WHITE)
                .expect("render");
            let row = self.width * 4;
            let padded = row.div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
                * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("sparse test readback"),
                size: u64::from(padded * self.height),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("sparse test readback copy"),
            });
            encoder.copy_texture_to_buffer(
                self.target.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(padded),
                        rows_per_image: None,
                    },
                },
                wgpu::Extent3d {
                    width: self.width,
                    height: self.height,
                    depth_or_array_layers: 1,
                },
            );
            self.gpu.submit([encoder.finish()]);
            let slice = buffer.slice(..);
            let (sender, receiver) = flume::bounded(1);
            slice.map_async(wgpu::MapMode::Read, move |result| {
                let _ = sender.send(result);
            });
            device
                .poll(wgpu::PollType::wait_indefinitely())
                .expect("poll");
            receiver.recv().expect("map callback").expect("map");
            let mapped = slice.get_mapped_range().expect("mapped range");
            Pixels {
                width: self.width,
                rgba: mapped
                    .chunks_exact(padded as usize)
                    .flat_map(|line| line[..row as usize].iter().copied())
                    .collect(),
            }
        }
    }

    impl Rig {
        fn bitmaps(&self) -> std::sync::MutexGuard<'_, Bitmaps> {
            self.gpu.raster.bitmaps()
        }
    }

    struct Pixels {
        width: u32,
        rgba: Vec<u8>,
    }

    impl Pixels {
        fn at(&self, x: u32, y: u32) -> [u8; 4] {
            let at = ((y * self.width + x) * 4) as usize;
            self.rgba[at..at + 4].try_into().expect("four channels")
        }
    }

    fn bitmap(width: u32, texels: &[[u8; 4]]) -> ImageData {
        let bytes: Vec<u8> = texels.iter().flatten().copied().collect();
        ImageData {
            data: Blob::new(Arc::new(bytes)),
            format: ImageFormat::Rgba8,
            alpha_type: ImageAlphaType::Alpha,
            width,
            height: u32::try_from(texels.len()).expect("a small bitmap") / width,
        }
    }

    fn draw(
        scene: &mut DisplayList,
        image: &ImageData,
        quality: ImageQuality,
        extend: Extend,
        brush: Affine,
        rect: Rect,
    ) {
        let brush_ref = ImageBrush {
            image,
            sampler: ImageSampler {
                x_extend: extend,
                y_extend: extend,
                quality,
                alpha: 1.0,
            },
        };
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            brush_ref,
            Some(brush),
            &rect,
        );
    }

    #[test]
    fn a_padded_axis_filters_to_the_last_texel_and_a_repeating_one_keeps_its_period() {
        let mut rig = Rig::new(64, 16);
        let image = bitmap(2, &[RED, BLUE]);
        let mut scene = DisplayList::new();
        draw(
            &mut scene,
            &image,
            ImageQuality::Medium,
            Extend::Pad,
            Affine::scale(8.0),
            Rect::new(0.0, 0.0, 32.0, 8.0),
        );
        draw(
            &mut scene,
            &image,
            ImageQuality::Medium,
            Extend::Repeat,
            Affine::translate((0.0, 8.0)) * Affine::scale(8.0),
            Rect::new(0.0, 8.0, 32.0, 16.0),
        );
        let pixels = rig.render(&scene);
        assert_eq!(pixels.at(1, 4), RED, "before the first texel's centre");
        assert_eq!(pixels.at(14, 4), BLUE, "past the last texel's centre");
        assert_eq!(pixels.at(28, 4), BLUE, "in the padded area");
        let mid = pixels.at(7, 4);
        assert!(
            (i32::from(mid[0]) - 143).abs() <= 2 && (i32::from(mid[2]) - 112).abs() <= 2,
            "{mid:?}"
        );
        for x in 0..16 {
            let (first, second) = (pixels.at(x, 12), pixels.at(x + 16, 12));
            assert!(
                first.iter().zip(second).all(|(a, b)| a.abs_diff(b) <= 1),
                "pixel {x} repeats 16 px on: {first:?} vs {second:?}"
            );
        }
        let [r, _, b, _] = pixels.at(19, 12);
        assert!(
            r > 200 && b < 56,
            "red starts the period: {:?}",
            pixels.at(19, 12)
        );
        let [r, _, b, _] = pixels.at(27, 12);
        assert!(b > 200 && r < 56, "blue ends it: {:?}", pixels.at(27, 12));
        let seam = pixels.at(16, 12);
        assert!(
            (i32::from(seam[0]) - 143).abs() <= 2 && (i32::from(seam[2]) - 112).abs() <= 2,
            "the seam filters across the wrap: {seam:?}"
        );
        assert_eq!(
            rig.bitmaps().entries.len(),
            1,
            "the padded and the repeating draw share one upload",
        );
    }

    #[test]
    fn one_blob_at_two_sizes_is_two_uploads() {
        let mut rig = Rig::new(16, 16);
        let square = bitmap(2, &[RED, BLUE, BLUE, RED]);
        let row = ImageData {
            width: 4,
            height: 1,
            ..square.clone()
        };
        let mut scene = DisplayList::new();
        draw(
            &mut scene,
            &square,
            ImageQuality::Low,
            Extend::Pad,
            Affine::scale(4.0),
            Rect::new(0.0, 0.0, 8.0, 8.0),
        );
        draw(
            &mut scene,
            &row,
            ImageQuality::Low,
            Extend::Pad,
            Affine::translate((0.0, 12.0)) * Affine::scale(4.0),
            Rect::new(0.0, 12.0, 16.0, 16.0),
        );
        let pixels = rig.render(&scene);
        assert_eq!(
            [
                pixels.at(1, 1),
                pixels.at(5, 1),
                pixels.at(1, 5),
                pixels.at(5, 5)
            ],
            [RED, BLUE, BLUE, RED]
        );
        assert_eq!(
            [
                pixels.at(1, 13),
                pixels.at(5, 13),
                pixels.at(9, 13),
                pixels.at(13, 13)
            ],
            [RED, BLUE, BLUE, RED]
        );
        assert_eq!(rig.bitmaps().entries.len(), 2);
    }

    #[test]
    fn one_upload_serves_a_nearest_neighbour_and_a_smooth_draw() {
        let mut rig = Rig::new(12, 6);
        let stripes = bitmap(4, &[RED, RED, BLUE, BLUE]);
        let mut scene = DisplayList::new();
        for (row, quality) in [ImageQuality::Low, ImageQuality::Medium]
            .into_iter()
            .enumerate()
        {
            let y = 3.0 * row as f64;
            draw(
                &mut scene,
                &stripes,
                quality,
                Extend::Pad,
                Affine::translate((0.0, y)) * Affine::scale(3.0),
                Rect::new(0.0, y, 12.0, y + 3.0),
            );
        }
        let pixels = rig.render(&scene);
        for y in [1, 4] {
            assert_eq!([pixels.at(1, y), pixels.at(10, y)], [RED, BLUE], "row {y}");
        }
        assert_eq!(
            rig.bitmaps().entries.len(),
            1,
            "one upload for both filters"
        );
    }

    #[test]
    fn bitmaps_past_the_budget_are_released_and_upload_again_on_return() {
        let mut rig = Rig::new(8, 8);
        let red = bitmap(1, &[RED]);
        let blue = bitmap(1, &[BLUE]);
        rig.bitmaps().budget = 4;
        let frame = |image: &ImageData| {
            let mut scene = DisplayList::new();
            draw(
                &mut scene,
                image,
                ImageQuality::Medium,
                Extend::Pad,
                Affine::scale(8.0),
                Rect::new(0.0, 0.0, 8.0, 8.0),
            );
            scene
        };
        assert_eq!(rig.render(&frame(&red)).at(4, 4), RED);
        assert_eq!(rig.bitmaps().bytes, 4);

        for _ in 1..PINNED_RENDERS {
            assert_eq!(rig.render(&frame(&blue)).at(4, 4), BLUE);
            let _ = rig.render(&DisplayList::new());
            assert_eq!(rig.bitmaps().entries.len(), 2, "red is pinned");
        }
        assert_eq!(rig.render(&frame(&blue)).at(4, 4), BLUE);
        assert_eq!(rig.bitmaps().entries.len(), 1, "red was released");
        assert_eq!(rig.bitmaps().bytes, 4);

        for _ in 0..2 {
            for _ in 0..PINNED_RENDERS {
                assert_eq!(rig.render(&frame(&red)).at(4, 4), RED, "uploaded again");
            }
            for _ in 0..PINNED_RENDERS {
                assert_eq!(rig.render(&frame(&blue)).at(4, 4), BLUE);
            }
        }
        assert_eq!(rig.bitmaps().entries.len(), 1);

        let mut both = frame(&red);
        draw(
            &mut both,
            &blue,
            ImageQuality::Medium,
            Extend::Pad,
            Affine::IDENTITY,
            Rect::new(4.0, 0.0, 8.0, 8.0),
        );
        let pixels = rig.render(&both);
        assert_eq!(pixels.at(1, 4), RED);
        assert_eq!(pixels.at(6, 4), BLUE);
        assert_eq!(rig.bitmaps().entries.len(), 2);
        for _ in 0..PINNED_RENDERS {
            let _ = rig.render(&frame(&blue));
        }
        assert_eq!(
            rig.bitmaps().entries.len(),
            1,
            "and once it is unpinned, red goes",
        );
    }

    #[test]
    fn a_long_bitmap_draws_and_is_released() {
        let mut rig = Rig::new(16, 4);
        let mut texels = vec![RED; 1100];
        texels[1099] = BLUE;
        let image = bitmap(1100, &texels);
        let mut scene = DisplayList::new();
        draw(
            &mut scene,
            &image,
            ImageQuality::Medium,
            Extend::Pad,
            Affine::translate((-1092.0, 0.0)),
            Rect::new(0.0, 0.0, 16.0, 4.0),
        );
        let pixels = rig.render(&scene);
        assert_eq!(pixels.at(0, 0), RED);
        assert_eq!(pixels.at(7, 0), BLUE);
        assert_eq!(pixels.at(12, 0), BLUE, "padded past the end");
        rig.bitmaps().budget = 0;
        let other = bitmap(1, &[RED]);
        for _ in 0..PINNED_RENDERS {
            let mut scene = DisplayList::new();
            draw(
                &mut scene,
                &other,
                ImageQuality::Medium,
                Extend::Pad,
                Affine::IDENTITY,
                Rect::new(0.0, 0.0, 1.0, 1.0),
            );
            let _ = rig.render(&scene);
        }
        assert_eq!(rig.bitmaps().entries.len(), 1, "the long one went");
    }

    fn swatch(scene: &mut DisplayList, texel: [u8; 4], rect: Rect) -> ImageData {
        let image = bitmap(1, &[texel]);
        draw(
            scene,
            &image,
            ImageQuality::Medium,
            Extend::Pad,
            Affine::translate((rect.x0, rect.y0)),
            rect,
        );
        image
    }

    #[test]
    fn two_targets_on_two_threads_draw_their_own_bitmaps() {
        let gpu = SharedGpu::private();
        gpu.raster.bitmaps().budget = 12;
        let common = bitmap(1, &[[0, 255, 0, 255]]);
        std::thread::scope(|scope| {
            for side in 0..2_u8 {
                let gpu = &gpu;
                let common = &common;
                scope.spawn(move || {
                    let mut rig = Rig::on(gpu, 8, 4);
                    for frame in 0..48_u8 {
                        let own = [side * 120, frame * 5, 255 - side * 120, 255];
                        let mut scene = DisplayList::new();
                        swatch(&mut scene, own, Rect::new(0.0, 0.0, 4.0, 4.0));
                        draw(
                            &mut scene,
                            common,
                            ImageQuality::Low,
                            Extend::Pad,
                            Affine::translate((4.0, 0.0)),
                            Rect::new(4.0, 0.0, 8.0, 4.0),
                        );
                        let pixels = rig.render(&scene);
                        assert_eq!(pixels.at(1, 1), own, "target {side}, frame {frame}");
                        assert_eq!(pixels.at(6, 1), [0, 255, 0, 255], "target {side}");
                    }
                });
            }
        });
        let bitmaps = gpu.raster.bitmaps();
        assert!(
            bitmaps.entries.len() <= 2 * PINNED_RENDERS as usize + 1,
            "the old swatches were released: {} resident",
            bitmaps.entries.len()
        );
    }

    #[test]
    fn a_target_that_goes_away_releases_its_pins_and_nothing_else() {
        let gpu = SharedGpu::private();
        gpu.raster.bitmaps().budget = 0;
        let mut first = Rig::on(&gpu, 8, 4);
        let mut second = Rig::on(&gpu, 8, 4);

        let mut scene = DisplayList::new();
        let only_first = swatch(&mut scene, RED, Rect::new(0.0, 0.0, 4.0, 4.0));
        let both = swatch(&mut scene, BLUE, Rect::new(4.0, 0.0, 8.0, 4.0));
        let pixels = first.render(&scene);
        assert_eq!([pixels.at(1, 1), pixels.at(6, 1)], [RED, BLUE]);

        let mut theirs = DisplayList::new();
        draw(
            &mut theirs,
            &both,
            ImageQuality::Medium,
            Extend::Pad,
            Affine::IDENTITY,
            Rect::new(0.0, 0.0, 8.0, 4.0),
        );
        for _ in 0..2 * PINNED_RENDERS {
            assert_eq!(second.render(&theirs).at(1, 1), BLUE);
        }
        assert_eq!(
            gpu.raster.bitmaps().entries.len(),
            2,
            "both pinned by the first"
        );

        drop(first);
        assert_eq!(second.render(&theirs).at(1, 1), BLUE, "drawn on");
        let bitmaps = gpu.raster.bitmaps();
        assert_eq!(
            bitmaps
                .entries
                .keys()
                .filter_map(super::BitmapKey::blob)
                .collect::<Vec<_>>(),
            [both.data.id()],
            "what only the first drew was released, what the second draws kept"
        );
        assert!(
            !bitmaps
                .entries
                .keys()
                .any(|key| key.blob() == Some(only_first.data.id()))
        );
    }

    fn padded() -> ImageSampler {
        ImageSampler {
            x_extend: Extend::Pad,
            y_extend: Extend::Pad,
            quality: ImageQuality::Medium,
            alpha: 1.0,
        }
    }

    fn filling(image: &ImageData) -> DisplayList {
        let mut scene = DisplayList::new();
        draw(
            &mut scene,
            image,
            ImageQuality::Medium,
            Extend::Pad,
            Affine::scale(8.0),
            Rect::new(0.0, 0.0, 8.0, 8.0),
        );
        scene
    }

    fn filling_ref(image: crate::paint::display_list::ImageRef) -> DisplayList {
        let mut scene = DisplayList::new();
        scene.fill_paint(
            Fill::NonZero,
            Affine::IDENTITY,
            super::Paint::Image(Arc::new(super::ImagePaint {
                image,
                sampler: padded(),
            })),
            Some(Affine::scale(8.0)),
            &Rect::new(0.0, 0.0, 8.0, 8.0),
        );
        scene
    }

    fn uploaded(rig: &Rig, image: &ImageData) -> bool {
        rig.bitmaps()
            .entries
            .keys()
            .any(|key| key.blob() == Some(image.data.id()))
    }

    #[test]
    fn a_leased_upload_survives_a_release_past_the_budget_and_an_unleased_one_does_not() {
        let mut rig = Rig::new(8, 8);
        rig.bitmaps().budget = 0;
        let (red, green, blue) = (
            bitmap(1, &[RED]),
            bitmap(1, &[[0, 255, 0, 255]]),
            bitmap(1, &[BLUE]),
        );
        let _ = rig.render(&filling(&red));
        let _ = rig.render(&filling(&green));
        let leases = BitmapLeases::new(&rig.gpu);
        assert!(leases.lease(&ImageDescriptor::of(&red)));
        for _ in 0..2 * PINNED_RENDERS {
            assert_eq!(rig.render(&filling(&blue)).at(4, 4), BLUE);
        }
        assert!(uploaded(&rig, &red), "leased, so kept past every pin");
        assert!(!uploaded(&rig, &green), "unleased, so released");
        let descriptor = ImageDescriptor::of(&red);
        drop(red);
        let scene = filling_ref(crate::paint::display_list::ImageRef::uploaded(descriptor));
        assert_eq!(rig.render(&scene).at(4, 4), RED, "drawn from the upload");
        assert_eq!(rig.backend.lost(), 0);
    }

    #[test]
    fn a_lease_of_a_bitmap_with_no_upload_holds_nothing() {
        let mut rig = Rig::new(8, 8);
        rig.bitmaps().budget = 0;
        let (red, never) = (bitmap(1, &[RED]), bitmap(1, &[[0, 255, 0, 255]]));
        let _ = rig.render(&filling(&red));
        let leases = BitmapLeases::new(&rig.gpu);
        assert!(!leases.lease(&ImageDescriptor::of(&never)));
        leases.replace([&ImageDescriptor::of(&never)], []);
        assert!(
            rig.bitmaps()
                .entries
                .values()
                .all(|bitmap| bitmap.leases == 0),
            "nothing is held"
        );
        assert!(
            rig.bitmaps()
                .leases
                .get(&leases.owner)
                .is_none_or(Vec::is_empty)
        );
        assert!(!uploaded(&rig, &never), "and nothing was uploaded for it");

        let lent = crate::paint::display_list::ImageRef::lent(&bitmap(1, &[BLUE]));
        assert_eq!(
            rig.render(&filling_ref(lent)).at(4, 4),
            [255; 4],
            "drawn as nothing"
        );
        assert_eq!(rig.backend.last.images_lost, 1);
        assert_eq!(rig.backend.last.images_skipped, 0, "lost, not unreadable");
        assert_eq!(rig.backend.lost(), 1);
    }

    #[test]
    fn dropping_the_lease_owner_frees_its_uploads() {
        let mut rig = Rig::new(8, 8);
        rig.bitmaps().budget = 0;
        let (red, blue) = (bitmap(1, &[RED]), bitmap(1, &[BLUE]));
        let _ = rig.render(&filling(&red));
        let leases = BitmapLeases::new(&rig.gpu);
        assert!(leases.lease(&ImageDescriptor::of(&red)));
        let uploads = leases.uploads();
        drop(leases);
        assert!(rig.bitmaps().leases.is_empty());
        for _ in 0..PINNED_RENDERS {
            let _ = rig.render(&filling(&blue));
        }
        assert!(!uploaded(&rig, &red), "released once nothing holds it");
        assert!(uploaded(&rig, &blue));
        let leases = BitmapLeases::new(&rig.gpu);
        assert_eq!(leases.uploads(), uploads + 1, "blue was one more upload");
    }

    #[test]
    fn replacing_the_leases_keeps_what_stays() {
        let mut rig = Rig::new(8, 8);
        rig.bitmaps().budget = 0;
        let (red, green, blue) = (
            bitmap(1, &[RED]),
            bitmap(1, &[[0, 255, 0, 255]]),
            bitmap(1, &[BLUE]),
        );
        let _ = rig.render(&filling(&red));
        let _ = rig.render(&filling(&green));
        let leases = BitmapLeases::new(&rig.gpu);
        let (red_at, green_at) = (ImageDescriptor::of(&red), ImageDescriptor::of(&green));
        assert!(leases.lease(&red_at));
        assert!(leases.lease(&green_at));
        leases.replace([&green_at], []);
        for bitmap in rig.bitmaps().entries.values() {
            assert!(bitmap.leases <= 1, "each held once");
        }
        for _ in 0..PINNED_RENDERS {
            let _ = rig.render(&filling(&blue));
        }
        assert!(!uploaded(&rig, &red), "out of the new set, so released");
        assert!(uploaded(&rig, &green), "in both, so never let go");
        leases.replace([], []);
        let _ = rig.render(&filling(&blue));
        assert!(!uploaded(&rig, &green));
    }

    const BITMAP_EMOJI: &[u8] =
        include_bytes!("../../../seldon/tests/fixtures/NotoColorEmoji-CBTF-Subset.ttf");
    const COLR_EMOJI: &[u8] =
        include_bytes!("../../../seldon/tests/fixtures/NotoColorEmoji-Subset.ttf");

    fn check_mark<'b>(
        font: &[u8],
        brush: impl Into<BrushRef<'b>>,
        color_glyphs: ColorGlyphs,
    ) -> DisplayList {
        let check = FontRef::new(font)
            .expect("the fixture is a font")
            .charmap()
            .map('\u{2705}')
            .expect("the fixture maps U+2705");
        let font = FontData::new(Blob::from(font.to_vec()), 0);
        let mut scene = DisplayList::new();
        scene
            .draw_glyphs(&font)
            .font_size(48.0)
            .transform(Affine::translate((16.0, 64.0)))
            .brush(brush)
            .color_glyphs(color_glyphs)
            .draw(
                Fill::NonZero,
                std::iter::once(Glyph {
                    id: check.to_u32(),
                    x: 0.0,
                    y: 0.0,
                }),
            );
        scene
    }

    fn counted(pixels: &Pixels, columns: Range<u32>, test: impl Fn([u8; 4]) -> bool) -> usize {
        (0..96)
            .flat_map(|y| columns.clone().map(move |x| (x, y)))
            .filter(|&(x, y)| test(pixels.at(x, y)))
            .count()
    }

    fn leads(pixel: [u8; 4], channel: usize, over: [i32; 3]) -> bool {
        let [r, g, b, _] = pixel.map(i32::from);
        let rgb = [r, g, b];
        rgb[channel] > 150
            && (0..3).all(|other| other == channel || rgb[channel] - rgb[other] >= over[other])
    }

    fn green(pixel: [u8; 4]) -> bool {
        leads(pixel, 1, [40, 0, 80])
    }

    fn red(pixel: [u8; 4]) -> bool {
        leads(pixel, 0, [0, 80, 40])
    }

    fn blue(pixel: [u8; 4]) -> bool {
        leads(pixel, 2, [40, 80, 0])
    }

    fn assert_white_corners(pixels: &Pixels) {
        assert_eq!(pixels.at(2, 2), [255; 4]);
        assert_eq!(pixels.at(92, 92), [255; 4]);
        assert_eq!(pixels.at(92, 2), [255; 4]);
        assert_eq!(pixels.at(2, 92), [255; 4]);
    }

    const AHEM_FONT: &[u8] = include_bytes!("../../../seldon/tests/fixtures/Ahem.ttf");
    const ROBOTO_FONT: &[u8] = include_bytes!("../../../seldon/tests/fixtures/Roboto-Regular.ttf");

    #[test]
    fn a_png_bitmap_glyph_draws_from_one_upload() {
        let scene = check_mark(BITMAP_EMOJI, Color::BLACK, ColorGlyphs::Own);
        let mut rig = Rig::new(96, 96);
        let uploads = rig.gpu.raster.uploads.load(Ordering::Acquire);
        let first = rig.render(&scene);
        let second = rig.render(&scene);
        for pixels in [&first, &second] {
            let green = counted(pixels, 16..72, green);
            assert!(green > 400, "{green} green pixels in the glyph box");
            assert_white_corners(pixels);
        }
        assert_eq!(first.rgba, second.rgba, "repeated render matches first");
        assert_eq!(
            rig.gpu.raster.uploads.load(Ordering::Acquire) - uploads,
            1,
            "bitmap-strike fonts route through SharedRaster::bitmaps and reuse one upload"
        );
        assert_eq!(rig.backend.last.images_skipped, 0);
        assert_eq!(rig.backend.last.images_lost, 0);
    }

    fn bitmap_emoji_run(font: &FontData, check: u32, size: f32, transform: Affine) -> DisplayList {
        let mut scene = DisplayList::new();
        scene
            .draw_glyphs(font)
            .font_size(size)
            .transform(transform)
            .brush(Color::BLACK)
            .color_glyphs(ColorGlyphs::Own)
            .draw(
                Fill::NonZero,
                std::iter::once(Glyph {
                    id: check,
                    x: 0.0,
                    y: 0.0,
                }),
            );
        scene
    }

    #[test]
    fn uncacheable_bitmap_glyph_falls_back_to_one_bitmap_upload() {
        let check = FontRef::new(BITMAP_EMOJI)
            .expect("the fixture is a font")
            .charmap()
            .map('\u{2705}')
            .expect("the fixture maps U+2705")
            .to_u32();
        let font = FontData::new(Blob::from(BITMAP_EMOJI.to_vec()), 0);
        let scene = bitmap_emoji_run(
            &font,
            check,
            48.0,
            Affine::translate((24.0, 64.0)) * Affine::rotate(0.25),
        );
        let mut rig = Rig::new(96, 96);
        let uploads = rig.gpu.raster.uploads.load(Ordering::Acquire);
        for _ in 0..2 {
            let pixels = rig.render(&scene);
            let green = counted(&pixels, 0..96, green);
            assert!(green > 400, "{green} green pixels in the rotated fallback");
        }
        assert_eq!(
            rig.gpu.raster.uploads.load(Ordering::Acquire) - uploads,
            1,
            "the second fallback render reuses the first one's bitmap texture"
        );
        assert_eq!(rig.backend.last.images_skipped, 0);
        assert_eq!(rig.backend.last.images_lost, 0);
    }

    #[test]
    fn color_glyphs_ignore_the_paint_alpha() {
        let mut rig = Rig::new(96, 96);
        for font in [BITMAP_EMOJI, COLR_EMOJI] {
            let opaque = rig.render(&check_mark(font, Color::BLACK, ColorGlyphs::Own));
            let green = counted(&opaque, 0..96, green);
            assert!(green > 400, "{green} green pixels in the glyph");
            let faint = rig.render(&check_mark(
                font,
                Color::BLACK.with_alpha(0.3),
                ColorGlyphs::Own,
            ));
            assert!(
                faint.rgba == opaque.rgba,
                "the paint's alpha changed a color glyph"
            );
        }
    }

    #[test]
    fn a_masked_color_glyph_is_its_alpha_in_the_paint() {
        let mut rig = Rig::new(96, 96);
        for font in [BITMAP_EMOJI, COLR_EMOJI] {
            let pixels = rig.render(&check_mark(
                font,
                Color::from_rgb8(255, 0, 0),
                ColorGlyphs::Mask,
            ));
            let red = counted(&pixels, 0..96, red);
            assert!(red > 400, "{red} red pixels in the glyph");
            assert_eq!(counted(&pixels, 0..96, green), 0, "green ink of the glyph");
            assert_white_corners(&pixels);
            assert_eq!(rig.backend.last.images_skipped, 0);
        }
    }

    #[test]
    fn a_masked_color_glyph_takes_a_gradient_across_it() {
        let gradient = Gradient::new_linear((0.0, 0.0), (56.0, 0.0))
            .with_stops([Color::from_rgb8(255, 0, 0), Color::from_rgb8(0, 0, 255)]);
        let mut rig = Rig::new(96, 96);
        for font in [BITMAP_EMOJI, COLR_EMOJI] {
            let pixels = rig.render(&check_mark(font, &gradient, ColorGlyphs::Mask));
            let (left, right) = (16..34, 54..72);
            let left_red = counted(&pixels, left.clone(), red);
            let right_blue = counted(&pixels, right.clone(), blue);
            assert!(left_red > 100, "{left_red} red pixels at the glyph's left");
            assert!(right_blue > 100, "{right_blue} blue pixels at its right");
            assert_eq!(counted(&pixels, left, blue), 0, "blue at the left");
            assert_eq!(counted(&pixels, right, red), 0, "red at the right");
            assert_eq!(counted(&pixels, 0..96, green), 0, "green ink of the glyph");
            assert_white_corners(&pixels);
        }
    }

    #[test]
    fn a_layer_taller_than_4096_px_renders() {
        let mut rig = Rig::new(8, 5000);
        let mut scene = DisplayList::new();
        let page = Rect::new(0.0, 0.0, 8.0, 5000.0);
        scene.push_layer(
            Fill::NonZero,
            BlendMode::default(),
            0.5,
            Affine::IDENTITY,
            &page,
        );
        scene.fill(Fill::NonZero, Affine::IDENTITY, Color::BLACK, None, &page);
        scene.pop_layer();
        let pixels = rig.render(&scene);
        for y in [0, 2500, 4999] {
            let [r, g, b, a] = pixels.at(4, y);
            assert!(
                r.abs_diff(128) <= 1 && r == g && g == b && a == 255,
                "half black over white at {y}: {:?}",
                [r, g, b, a]
            );
        }
    }

    #[test]
    fn all_four_pixel_format_and_alpha_combinations_upload_and_composite_correctly() {
        let mut rig = Rig::new(8, 8);
        let cases = [
            (
                ImageFormat::Rgba8,
                ImageAlphaType::AlphaPremultiplied,
                [100_u8, 20, 10, 128],
            ),
            (
                ImageFormat::Bgra8,
                ImageAlphaType::AlphaPremultiplied,
                [10_u8, 20, 100, 128],
            ),
            (
                ImageFormat::Rgba8,
                ImageAlphaType::Alpha,
                [200_u8, 40, 20, 128],
            ),
            (
                ImageFormat::Bgra8,
                ImageAlphaType::Alpha,
                [20_u8, 40, 200, 128],
            ),
        ];
        let expected = [227_u8, 147, 137, 255];
        let mut results = Vec::new();
        for (format, alpha_type, texel) in cases {
            let image = ImageData {
                data: Blob::new(Arc::new(texel.to_vec())),
                format,
                alpha_type,
                width: 1,
                height: 1,
            };
            let pixels = rig.render(&filling(&image));
            let actual = pixels.at(4, 4);
            assert!(
                actual.iter().zip(expected).all(|(a, b)| a.abs_diff(b) <= 1),
                "format={format:?} alpha={alpha_type:?}: got {actual:?}, expected ~{expected:?}"
            );
            results.push(actual);
        }
        for actual in &results[1..] {
            assert!(
                actual
                    .iter()
                    .zip(results[0])
                    .all(|(a, b)| a.abs_diff(b) <= 1),
                "all four upload paths agree: {results:?}"
            );
        }
    }

    #[test]
    fn write_picture_replaces_texture_when_pixel_format_or_alpha_changes() {
        let mut rig = Rig::new(8, 8);
        let leases = BitmapLeases::new(&rig.gpu);
        let picture = super::PictureId::new();
        let steps = [
            (
                1_u64,
                ImageFormat::Bgra8,
                ImageAlphaType::AlphaPremultiplied,
                [0_u8, 0, 255, 255],
                RED,
            ),
            (
                2_u64,
                ImageFormat::Bgra8,
                ImageAlphaType::Alpha,
                [255_u8, 0, 0, 255],
                BLUE,
            ),
            (
                3_u64,
                ImageFormat::Rgba8,
                ImageAlphaType::AlphaPremultiplied,
                [0_u8, 255, 0, 255],
                [0, 255, 0, 255],
            ),
        ];
        let mut stable_id = None;
        for (generation, format, alpha_type, texel, expected) in steps {
            let data = ImageData {
                data: Blob::new(Arc::new(texel.to_vec())),
                format,
                alpha_type,
                width: 1,
                height: 1,
            };
            let descriptor = ImageDescriptor::of(&data);
            assert!(leases.write_picture::<std::convert::Infallible>(
                picture,
                generation,
                descriptor,
                &super::PictureFrame::Pixels(data),
            ));
            let (id, w, h) = rig
                .gpu
                .raster
                .picture_texture(picture)
                .expect("picture texture uploaded");
            assert_eq!((w, h), (1, 1));
            if let Some(prev) = stable_id {
                assert_eq!(id, prev, "TextureId stays stable across format changes");
            } else {
                stable_id = Some(id);
            }
            let scene = filling_ref(crate::paint::display_list::ImageRef::written(
                picture, descriptor,
            ));
            assert_eq!(
                rig.render(&scene).at(4, 4),
                expected,
                "generation {generation} renders expected color"
            );
        }
    }

    #[test]
    fn glyph_atlas_config_uses_512_pages_under_a_32_mib_cap() {
        let config = super::glyph_atlas_config(4096);
        assert_eq!(config.initial_atlas_count, 0);
        assert_eq!(config.atlas_size, (512, 512));
        assert_eq!(config.max_atlases, super::MAX_GLYPH_ATLAS_PAGES);
        assert!(config.auto_grow);
        let cap = 512 * 512 * 4 * super::MAX_GLYPH_ATLAS_PAGES;
        assert_eq!(
            cap,
            if cfg!(target_arch = "wasm32") {
                16 << 20
            } else {
                32 << 20
            }
        );

        let clamped = super::glyph_atlas_config(256);
        assert_eq!(clamped.atlas_size, (256, 256));
    }

    #[test]
    fn glyphs_backend_honors_atlas_cache_toggle() {
        use glifo::{GlyphAtlas, GlyphPrepCache, ImageCache};
        use vello_gpu::Scene;

        let gid = FontRef::new(ROBOTO_FONT)
            .expect("the fixture is a font")
            .charmap()
            .map('A')
            .expect("Roboto maps 'A'")
            .to_u32();
        let font = FontData::new(Blob::from(ROBOTO_FONT.to_vec()), 0);
        let glyphs = [Glyph {
            id: gid,
            x: 0.0,
            y: 0.0,
        }];

        let mut scene = Scene::new(128, 128);
        let mut prep = GlyphPrepCache::default();
        let mut atlas = GlyphAtlas::new();
        let mut images = ImageCache::new_with_config(super::glyph_atlas_config(4096));
        let mut bitmaps = super::GlyphBitmaps::default();
        let mut stats = super::Stats::default();
        let mut pictures = super::Pictures {
            bitmap: &mut |_| Err(super::Missing::Unreadable),
            bound: &|_| false,
        };

        glifo::GlyphRunBuilder::new(
            font.clone(),
            Affine::translate((16.0, 48.0)),
            Affine::IDENTITY,
            super::Glyphs {
                scene: super::GlyphScene {
                    scene: &mut scene,
                    pictures: &mut pictures,
                    bitmaps: &mut bitmaps,
                    stats: &mut stats,
                    mask: None,
                },
                cache: &mut prep,
                atlas: Some((&mut atlas, &mut images)),
                atlas_cache_enabled: true,
            },
        )
        .font_size(24.0)
        .hint(false)
        .atlas_cache(false)
        .fill_glyphs(glyphs.into_iter())
        .unwrap();
        assert!(atlas.is_empty(), "atlas_cache(false) must bypass the atlas");

        glifo::GlyphRunBuilder::new(
            font,
            Affine::translate((16.0, 48.0)),
            Affine::IDENTITY,
            super::Glyphs {
                scene: super::GlyphScene {
                    scene: &mut scene,
                    pictures: &mut pictures,
                    bitmaps: &mut bitmaps,
                    stats: &mut stats,
                    mask: None,
                },
                cache: &mut prep,
                atlas: Some((&mut atlas, &mut images)),
                atlas_cache_enabled: false,
            },
        )
        .font_size(24.0)
        .hint(false)
        .atlas_cache(true)
        .fill_glyphs(glyphs.into_iter())
        .unwrap();
        assert_eq!(atlas.len(), 1, "atlas_cache(true) must populate the atlas");
    }

    #[test]
    fn glyph_mask_distinguishes_tinted_atlas_outlines_from_atlas_color_glyphs() {
        use glifo::{DrawSink as _, GlyphAtlas, GlyphRenderer as _, ImageCache};
        use vello_gpu::{Image, ImageSource, Scene, Tint};

        let mut list = DisplayList::new();
        let font = FontData::new(Blob::from(ROBOTO_FONT.to_vec()), 0);
        list.draw_glyphs(&font)
            .font_size(24.0)
            .brush(Color::from_rgb8(255, 0, 0))
            .color_glyphs(ColorGlyphs::Mask)
            .draw(
                Fill::NonZero,
                std::iter::once(Glyph {
                    id: 1,
                    x: 0.0,
                    y: 0.0,
                }),
            );
        let run = &list.runs()[0];

        let mut images = ImageCache::new_with_config(super::glyph_atlas_config(4096));
        let mut atlas = GlyphAtlas::new();
        let slot = atlas
            .insert_entry(
                &mut images,
                glifo::atlas::GlyphCacheKey::new(
                    0,
                    0,
                    1,
                    24.0,
                    false,
                    0.0,
                    Color::BLACK,
                    0,
                    glifo::FontEmbolden::default(),
                    &[],
                ),
                glifo::atlas::RasterMetrics {
                    width: 12,
                    height: 12,
                    bearing_x: 0,
                    bearing_y: 0,
                },
            )
            .expect("atlas slot fits");
        let atlas_image = Image {
            image: ImageSource::Atlas(slot.image_id),
            sampler: ImageSampler::new(),
        };

        let mut scene = Scene::new(64, 64);
        let mut bitmaps = super::GlyphBitmaps::default();
        let mut stats = super::Stats::default();
        let mut pictures = super::Pictures {
            bitmap: &mut |_| Err(super::Missing::Unreadable),
            bound: &|_| false,
        };
        let mut target = super::GlyphScene {
            scene: &mut scene,
            pictures: &mut pictures,
            bitmaps: &mut bitmaps,
            stats: &mut stats,
            mask: Some(super::GlyphMask::new(
                Color::from_rgb8(255, 0, 0).into(),
                run,
            )),
        };

        target.set_tint(Some(Tint {
            color: Color::from_rgb8(255, 0, 0),
            mode: vello_gpu::TintMode::AlphaMask,
        }));
        target.set_paint_image(atlas_image.clone());
        assert!(
            !target.mask.as_ref().unwrap().bitmap,
            "tinted outline atlas draw is already monochrome"
        );
        target.fill_rect(&Rect::new(0.0, 0.0, 12.0, 12.0));

        target.set_tint(None);
        target.set_paint_image(atlas_image);
        assert!(
            target.mask.as_ref().unwrap().bitmap,
            "untinted atlas color glyph must be masked into run paint"
        );
        target.fill_rect(&Rect::new(0.0, 0.0, 12.0, 12.0));
        assert!(
            !target.mask.as_ref().unwrap().bitmap,
            "fill_rect consumes mask.bitmap"
        );
    }

    #[test]
    fn can_use_gpu_glyph_atlas_routing() {
        let mut replay = super::Replay::default();
        let roboto = FontData::new(Blob::from(ROBOTO_FONT.to_vec()), 0);
        let colr = FontData::new(Blob::from(COLR_EMOJI.to_vec()), 0);
        let bitmap = FontData::new(Blob::from(BITMAP_EMOJI.to_vec()), 0);
        let build_run = |font: &FontData, size: f32, transform: Affine, mask: ColorGlyphs| {
            let mut list = DisplayList::new();
            list.draw_glyphs(font)
                .font_size(size)
                .transform(transform)
                .color_glyphs(mask)
                .draw(
                    Fill::NonZero,
                    std::iter::once(Glyph {
                        id: 1,
                        x: 0.0,
                        y: 0.0,
                    }),
                );
            list
        };

        for (size, transform, mask) in [
            (16.0, Affine::IDENTITY, ColorGlyphs::Own),
            (16.0, Affine::IDENTITY, ColorGlyphs::Mask),
            (180.0, Affine::IDENTITY, ColorGlyphs::Own),
            (24.0, Affine::scale(2.0), ColorGlyphs::Own),
        ] {
            let list = build_run(&roboto, size, transform, mask);
            assert!(super::can_use_gpu_glyph_atlas(
                &mut replay.font_kinds,
                &list.runs()[0]
            ));
        }

        for transform in [
            Affine::rotate(0.4),
            Affine::scale_non_uniform(-1.0, 1.0),
            Affine::scale_non_uniform(2.0, 1.0),
            Affine::skew(-0.25, 0.0),
        ] {
            assert!(!super::can_use_gpu_glyph_atlas(
                &mut replay.font_kinds,
                &build_run(&roboto, 24.0, transform, ColorGlyphs::Own).runs()[0]
            ));
            assert!(!super::can_use_gpu_glyph_atlas(
                &mut replay.font_kinds,
                &build_run(&colr, 48.0, transform, ColorGlyphs::Own).runs()[0]
            ));
        }

        let mut oblique = DisplayList::new();
        oblique
            .draw_glyphs(&roboto)
            .font_size(24.0)
            .glyph_transform(Some(Affine::skew(-0.25, 0.0)))
            .draw(
                Fill::NonZero,
                std::iter::once(Glyph {
                    id: 1,
                    x: 0.0,
                    y: 0.0,
                }),
            );
        assert!(!super::can_use_gpu_glyph_atlas(
            &mut replay.font_kinds,
            &oblique.runs()[0]
        ));

        assert!(super::can_use_gpu_glyph_atlas(
            &mut replay.font_kinds,
            &build_run(&colr, 48.0, Affine::IDENTITY, ColorGlyphs::Own).runs()[0]
        ));
        assert!(!super::can_use_gpu_glyph_atlas(
            &mut replay.font_kinds,
            &build_run(&colr, 48.0, Affine::IDENTITY, ColorGlyphs::Mask).runs()[0]
        ));

        for (size, transform, mask) in [
            (48.0, Affine::IDENTITY, ColorGlyphs::Own),
            (48.0, Affine::scale(2.0), ColorGlyphs::Own),
            (140.0, Affine::IDENTITY, ColorGlyphs::Own),
            (48.0, Affine::scale(3.0), ColorGlyphs::Own),
            (48.0, Affine::rotate(0.2), ColorGlyphs::Own),
            (48.0, Affine::scale_non_uniform(-1.0, 1.0), ColorGlyphs::Own),
            (48.0, Affine::IDENTITY, ColorGlyphs::Mask),
        ] {
            assert!(!super::can_use_gpu_glyph_atlas(
                &mut replay.font_kinds,
                &build_run(&bitmap, size, transform, mask).runs()[0]
            ));
        }

        assert_eq!(replay.font_kinds.len(), 3);
    }

    #[test]
    fn outline_glyphs_render_across_subpixel_buckets_and_large_ppem_fallback() {
        let glyph_h = FontRef::new(AHEM_FONT)
            .expect("the fixture is a font")
            .charmap()
            .map('H')
            .expect("Ahem maps 'H'")
            .to_u32();
        let font = FontData::new(Blob::from(AHEM_FONT.to_vec()), 0);
        let mut rig = Rig::new(200, 200);

        let mut left_alphas = Vec::new();
        for dx in [0.0, 0.25, 0.5, 0.75] {
            let mut scene = DisplayList::new();
            scene
                .draw_glyphs(&font)
                .font_size(20.0)
                .transform(Affine::translate((10.0 + dx, 30.0)))
                .brush(Color::BLACK)
                .color_glyphs(ColorGlyphs::Mask)
                .draw(
                    Fill::NonZero,
                    std::iter::once(Glyph {
                        id: glyph_h,
                        x: 0.0,
                        y: 0.0,
                    }),
                );
            let first = rig.render(&scene);
            let second = rig.render(&scene);
            assert_eq!(first.rgba, second.rgba, "atlas hit matches miss at dx={dx}");
            assert_eq!(
                first.at(20, 22),
                [0, 0, 0, 255],
                "interior black at dx={dx}"
            );
            assert_eq!(
                first.at(5, 22),
                [255, 255, 255, 255],
                "outside white at dx={dx}"
            );
            left_alphas.push(255 - first.at(10, 22)[0]);
        }
        assert!(
            left_alphas.windows(2).all(|w| w[0] >= w[1]),
            "subpixel shift monotonically reduces leftmost column coverage: {left_alphas:?}"
        );

        let mut large = DisplayList::new();
        large
            .draw_glyphs(&font)
            .font_size(160.0)
            .transform(Affine::translate((10.0, 140.0)))
            .brush(Color::BLACK)
            .draw(
                Fill::NonZero,
                std::iter::once(Glyph {
                    id: glyph_h,
                    x: 0.0,
                    y: 0.0,
                }),
            );
        let pixels = rig.render(&large);
        assert_eq!(
            pixels.at(90, 90),
            [0, 0, 0, 255],
            "large outline interior is solid"
        );
        assert_eq!(pixels.at(2, 2), [255, 255, 255, 255], "outside stays white");
    }

    #[test]
    fn outline_glyph_atlas_rounds_fractional_baseline_y() {
        let glyph_x = FontRef::new(AHEM_FONT)
            .expect("the fixture is a font")
            .charmap()
            .map('X')
            .expect("Ahem maps 'X'")
            .to_u32();
        let font = FontData::new(Blob::from(AHEM_FONT.to_vec()), 0);
        let mut rig = Rig::new(64, 64);

        // 16px Ahem has ascent 12.8 and descent 3.2; baseline 26.8 places the
        // em-square on [14.0, 30.0]. Rounding ty to 27.0 keeps row 13 white and
        // row 29 solid black instead of truncating upward onto row 13.
        let mut scene = DisplayList::new();
        scene
            .draw_glyphs(&font)
            .font_size(16.0)
            .transform(Affine::translate((12.0, 26.8)))
            .brush(Color::BLACK)
            .draw(
                Fill::NonZero,
                std::iter::once(Glyph {
                    id: glyph_x,
                    x: 0.0,
                    y: 0.0,
                }),
            );
        let pixels = rig.render(&scene);
        assert_eq!(
            pixels.at(16, 13),
            [255, 255, 255, 255],
            "rounded baseline must not bleed upward into row 13"
        );
        assert_eq!(
            pixels.at(16, 29),
            [0, 0, 0, 255],
            "rounded baseline must keep row 29 solid"
        );
    }

    #[test]
    fn skewed_and_rotated_glyphs_do_not_alias_upright_atlas_entries() {
        let glyph_x = FontRef::new(AHEM_FONT)
            .expect("the fixture is a font")
            .charmap()
            .map('X')
            .expect("Ahem maps 'X'")
            .to_u32();
        let font = FontData::new(Blob::from(AHEM_FONT.to_vec()), 0);
        let mut rig = Rig::new(96, 96);

        let build = |transform: Affine, glyph_transform: Option<Affine>| {
            let mut list = DisplayList::new();
            list.draw_glyphs(&font)
                .font_size(24.0)
                .transform(transform)
                .glyph_transform(glyph_transform)
                .brush(Color::BLACK)
                .draw(
                    Fill::NonZero,
                    std::iter::once(Glyph {
                        id: glyph_x,
                        x: 0.0,
                        y: 0.0,
                    }),
                );
            list
        };

        let upright = rig.render(&build(Affine::translate((24.0, 48.0)), None));
        let oblique = rig.render(&build(
            Affine::translate((24.0, 48.0)),
            Some(Affine::skew(-0.35, 0.0)),
        ));
        let rotated = rig.render(&build(
            Affine::translate((24.0, 48.0)) * Affine::rotate(0.45),
            None,
        ));
        assert_ne!(
            oblique.rgba, upright.rgba,
            "synthetic oblique must not alias the upright atlas entry"
        );
        assert_ne!(
            rotated.rgba, upright.rgba,
            "rotated text must not alias the upright atlas entry"
        );
        assert_eq!(upright.at(50, 30), [255, 255, 255, 255]);
        assert_eq!(
            oblique.at(50, 30),
            [0, 0, 0, 255],
            "oblique top-right ink extends past the upright right edge"
        );
    }

    #[test]
    fn atlas_run_transform_skips_non_outline_atlas_runs() {
        let glyph_x = FontRef::new(AHEM_FONT)
            .expect("the fixture is a font")
            .charmap()
            .map('X')
            .expect("Ahem maps 'X'")
            .to_u32();
        let font = FontData::new(Blob::from(AHEM_FONT.to_vec()), 0);
        let base_transform = Affine::translate((12.0, 26.8));
        let mut scene = DisplayList::new();
        scene
            .draw_glyphs(&font)
            .font_size(16.0)
            .transform(base_transform)
            .brush(Color::BLACK)
            .draw(
                Fill::NonZero,
                std::iter::once(Glyph {
                    id: glyph_x,
                    x: 0.0,
                    y: 0.0,
                }),
            );
        let outline_kind = super::FontGlyphKind {
            has_bitmaps: false,
            has_colr: false,
        };
        let colr_kind = super::FontGlyphKind {
            has_bitmaps: false,
            has_colr: true,
        };
        let bitmap_kind = super::FontGlyphKind {
            has_bitmaps: true,
            has_colr: false,
        };
        assert_eq!(
            super::atlas_run_transform(outline_kind, &scene.runs()[0]),
            Affine::translate((0.0, 0.5)) * base_transform
        );
        assert_eq!(
            super::atlas_run_transform(colr_kind, &scene.runs()[0]),
            base_transform,
            "COLR fonts must not get outline Y bias"
        );
        assert_eq!(
            super::atlas_run_transform(bitmap_kind, &scene.runs()[0]),
            base_transform,
            "bitmap-strike fonts must not get outline Y bias"
        );

        let gradient = Gradient::new_linear((0.0, 0.0), (16.0, 0.0))
            .with_stops([Color::BLACK, Color::from_rgb8(255, 0, 0)]);
        for (size, transform, hint, style, is_gradient) in [
            (16.0, Affine::rotate(0.25), false, false, false),
            (16.0, base_transform, true, false, false),
            (16.0, base_transform, false, true, false),
            (16.0, base_transform, false, false, true),
            (140.0, base_transform, false, false, false),
            (80.0, Affine::scale(2.0), false, false, false),
        ] {
            let mut list = DisplayList::new();
            let mut builder = list
                .draw_glyphs(&font)
                .font_size(size)
                .transform(transform)
                .hint(hint);
            if is_gradient {
                builder = builder.brush(&gradient);
            } else {
                builder = builder.brush(Color::BLACK);
            }
            if style {
                let stroke = crate::kurbo::Stroke::new(2.0);
                builder.draw(
                    &stroke,
                    std::iter::once(Glyph {
                        id: glyph_x,
                        x: 0.0,
                        y: 0.0,
                    }),
                );
            } else {
                builder.draw(
                    Fill::NonZero,
                    std::iter::once(Glyph {
                        id: glyph_x,
                        x: 0.0,
                        y: 0.0,
                    }),
                );
            }
            assert_eq!(
                super::atlas_run_transform(outline_kind, &list.runs()[0]),
                transform
            );
        }
    }

    #[test]
    fn large_ppem_bitmap_emoji_falls_back_cleanly() {
        let check = FontRef::new(BITMAP_EMOJI)
            .expect("the fixture is a font")
            .charmap()
            .map('\u{2705}')
            .expect("the fixture maps U+2705")
            .to_u32();
        let font = FontData::new(Blob::from(BITMAP_EMOJI.to_vec()), 0);
        let scene = bitmap_emoji_run(&font, check, 140.0, Affine::translate((16.0, 150.0)));
        let mut rig = Rig::new(192, 192);
        let uploads = rig.gpu.raster.uploads.load(Ordering::Acquire);
        let pixels = rig.render(&scene);
        let green_count = (0..192)
            .flat_map(|y| (0..192).map(move |x| (x, y)))
            .filter(|&(x, y)| green(pixels.at(x, y)))
            .count();
        assert!(green_count > 1000, "{green_count} green pixels at 140 ppem");
        assert_eq!(
            rig.gpu.raster.uploads.load(Ordering::Acquire) - uploads,
            1,
            ">128 ppem bitmap emoji falls back to SharedRaster::bitmaps"
        );
    }

    #[test]
    fn bitmap_strike_font_with_glyph_atlas_renders_above_128_ppem_and_rotated() {
        let check = FontRef::new(BITMAP_EMOJI)
            .expect("the fixture is a font")
            .charmap()
            .map('\u{2705}')
            .expect("the fixture maps U+2705")
            .to_u32();
        let font = FontData::new(Blob::from(BITMAP_EMOJI.to_vec()), 0);
        let mut rig = Rig::new(192, 192);

        let large = bitmap_emoji_run(&font, check, 140.0, Affine::translate((16.0, 150.0)));
        let large_pixels = rig.render(&large);
        let large_green = (0..192)
            .flat_map(|y| (0..192).map(move |x| (x, y)))
            .filter(|&(x, y)| green(large_pixels.at(x, y)))
            .count();
        assert!(large_green > 1000, "{large_green} green pixels at 140 ppem");

        let rotated = bitmap_emoji_run(
            &font,
            check,
            64.0,
            Affine::translate((48.0, 120.0)) * Affine::rotate(0.3),
        );
        let rotated_pixels = rig.render(&rotated);
        let rotated_green = (0..192)
            .flat_map(|y| (0..192).map(move |x| (x, y)))
            .filter(|&(x, y)| green(rotated_pixels.at(x, y)))
            .count();
        assert!(rotated_green > 400, "{rotated_green} green pixels rotated");
    }

    #[test]
    fn concurrent_targets_use_independent_resources_without_lock_wait() {
        let gpu = SharedGpu::private();
        let font = FontData::new(Blob::from(AHEM_FONT.to_vec()), 0);
        let mut scene = DisplayList::new();
        scene
            .draw_glyphs(&font)
            .font_size(16.0)
            .transform(Affine::IDENTITY)
            .brush(Color::BLACK)
            .draw(
                Fill::NonZero,
                [
                    Glyph {
                        id: 3,
                        x: 4.0,
                        y: 20.0,
                    },
                    Glyph {
                        id: 3,
                        x: 24.0,
                        y: 20.0,
                    },
                ]
                .into_iter(),
            );
        let scene = Arc::new(scene);
        let mut handles = Vec::new();
        for _ in 0..4 {
            let gpu = Arc::clone(&gpu);
            let scene = Arc::clone(&scene);
            handles.push(std::thread::spawn(move || {
                let mut rig = Rig::on(&gpu, 64, 32);
                let mut first = Vec::new();
                for round in 0..4 {
                    let pixels = rig.render(&scene);
                    assert_eq!(
                        rig.backend.last.wait,
                        std::time::Duration::ZERO,
                        "per-target paired resources must never wait on a shared renderer lock"
                    );
                    if round == 0 {
                        first = pixels.rgba;
                    } else {
                        assert_eq!(pixels.rgba, first);
                    }
                }
            }));
        }
        for handle in handles {
            handle.join().expect("concurrent render thread succeeded");
        }
        assert_eq!(
            gpu.raster.idle_renderers(wgpu::TextureFormat::Rgba8Unorm),
            super::MAX_IDLE_RENDERERS_PER_FORMAT,
            "excess dropped targets are freed instead of keeping peak-concurrency renderers idle"
        );
    }

    #[test]
    fn a_target_takes_the_renderer_for_its_own_format_when_it_is_built() {
        let gpu = SharedGpu::private();
        assert_eq!(gpu.raster.built_renderers(), 0, "a stack builds none");
        let mut rig = Rig::on(&gpu, 8, 8);
        assert_eq!(gpu.raster.built_renderers(), 1, "the target's own");
        let mut scene = DisplayList::new();
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::BLACK,
            None,
            &Rect::new(0.0, 0.0, 4.0, 4.0),
        );
        assert_eq!(rig.render(&scene).at(1, 1), [0, 0, 0, 255]);
        assert_eq!(
            gpu.raster.built_renderers(),
            1,
            "its first frame builds none"
        );

        let mut window = SparseBackend::new(&gpu, wgpu::TextureFormat::Bgra8Unorm);
        assert_eq!(
            gpu.raster.built_renderers(),
            2,
            "another format, another one"
        );
        let target = |format| readback_target(&gpu.device, (8, 8), format, "sparse test target").1;
        window
            .render(
                &scene,
                &target(wgpu::TextureFormat::Bgra8Unorm),
                8,
                8,
                Color::WHITE,
            )
            .expect("a Bgra8Unorm target renders into its own format");
        assert!(
            window
                .render(
                    &scene,
                    &target(wgpu::TextureFormat::Rgba8Unorm),
                    8,
                    8,
                    Color::WHITE
                )
                .is_err(),
            "and into no other"
        );
        assert_eq!(
            gpu.raster.built_renderers(),
            2,
            "a target renders with the one renderer it was built with"
        );
        drop(window);
        assert_eq!(
            gpu.raster.idle_renderers(wgpu::TextureFormat::Bgra8Unorm),
            1,
            "a target returns its renderer when it goes"
        );
        drop(rig);
        assert_eq!(
            gpu.raster.idle_renderers(wgpu::TextureFormat::Rgba8Unorm),
            1
        );
    }

    #[test]
    fn only_a_straight_alpha_upload_builds_the_premultiply_pass() {
        let gpu = SharedGpu::private();
        let mut rig = Rig::on(&gpu, 8, 8);
        let image = |alpha_type| ImageData {
            data: Blob::new(Arc::new([100_u8, 50, 25, 128].repeat(16))),
            format: ImageFormat::Rgba8,
            alpha_type,
            width: 4,
            height: 4,
        };
        let drawing = |image: &ImageData| {
            let mut scene = DisplayList::new();
            draw(
                &mut scene,
                image,
                ImageQuality::Low,
                Extend::Pad,
                Affine::IDENTITY,
                Rect::new(0.0, 0.0, 4.0, 4.0),
            );
            scene
        };
        let premultiplied = image(ImageAlphaType::AlphaPremultiplied);
        rig.render(&drawing(&premultiplied));
        assert!(
            gpu.raster.premultiply.get().is_none(),
            "premultiplied pixels upload as they are"
        );
        let straight = image(ImageAlphaType::Alpha);
        rig.render(&drawing(&straight));
        assert!(
            gpu.raster.premultiply.get().is_some(),
            "straight-alpha pixels are premultiplied on the device"
        );
    }

    #[test]
    fn closing_concurrent_targets_caps_idle_pool_and_shrinks_retained_renderer() {
        let gpu = SharedGpu::private();
        let font = FontData::new(Blob::from(AHEM_FONT.to_vec()), 0);
        let mut scene = DisplayList::new();
        scene
            .draw_glyphs(&font)
            .font_size(20.0)
            .transform(Affine::IDENTITY)
            .brush(Color::BLACK)
            .draw(
                Fill::NonZero,
                [Glyph {
                    id: 3,
                    x: 4.0,
                    y: 20.0,
                }]
                .into_iter(),
            );

        let mut rigs: Vec<Rig> = (0..4).map(|_| Rig::on(&gpu, 48, 32)).collect();
        let baseline = rigs[0].render(&scene).rgba;
        for rig in &mut rigs[1..] {
            assert_eq!(rig.render(&scene).rgba, baseline);
        }
        rigs[0].backend.forget();
        assert_eq!(
            gpu.raster.idle_renderers(wgpu::TextureFormat::Rgba8Unorm),
            1,
            "forget checks in and retains at most one shrunk idle renderer"
        );
        drop(rigs);
        assert_eq!(
            gpu.raster.idle_renderers(wgpu::TextureFormat::Rgba8Unorm),
            super::MAX_IDLE_RENDERERS_PER_FORMAT,
            "dropping all four concurrent targets keeps only one shrunk idle renderer"
        );

        let mut reused = Rig::on(&gpu, 48, 32);
        assert_eq!(
            reused.render(&scene).rgba,
            baseline,
            "a target checking out the shrunk idle renderer still renders glyphs identically"
        );
    }

    #[test]
    fn stroked_text_at_half_pixel_baseline_keeps_fill_and_stroke_aligned() {
        let mut rig = Rig::new(48, 36);
        let font = FontData::new(Blob::from(AHEM_FONT.to_vec()), 0);
        let id = FontRef::from_index(AHEM_FONT, 0)
            .expect("valid Ahem font")
            .charmap()
            .map('x')
            .expect("Ahem maps 'x'")
            .to_u32();
        let glyph = [Glyph {
            id,
            x: 10.0,
            y: 20.5,
        }];
        let mut scene = DisplayList::new();
        scene
            .draw_glyphs(&font)
            .font_size(20.0)
            .transform(Affine::IDENTITY)
            .brush(Color::from_rgb8(0, 0, 255))
            .draw(Fill::NonZero, glyph.into_iter());
        scene
            .draw_glyphs(&font)
            .font_size(20.0)
            .transform(Affine::IDENTITY)
            .brush(Color::from_rgb8(255, 0, 0))
            .draw(&crate::kurbo::Stroke::new(2.0), glyph.into_iter());

        let [fill_run, stroke_run] = scene.runs() else {
            unreachable!("fill and stroke runs were recorded");
        };
        assert!(
            fill_run.paired_with_stroke,
            "adjacent fill+stroke on the same glyphs marks the fill run paired_with_stroke"
        );
        assert!(
            !stroke_run.paired_with_stroke,
            "only the fill run carries paired_with_stroke"
        );

        let pixels = rig.render(&scene);
        // Ahem's 'x' square glyph at font_size 20, baseline 20.5 spans [4.5, 24.5] in Y
        // (centered on pixel row 14's center y=14.5). With a 2px stroke centered on those
        // edges, row (14 - delta) and row (14 + delta) must match symmetrically.
        let x = 20;
        for delta in 1..=12_u32 {
            let top = pixels.at(x, 14 - delta);
            let bottom = pixels.at(x, 14 + delta);
            assert!(
                top.iter().zip(bottom).all(|(a, b)| a.abs_diff(b) <= 1),
                "stroke/fill asymmetry at delta={delta}: top(y={})={top:?} vs bottom(y={})={bottom:?}",
                14 - delta,
                14 + delta
            );
        }
        assert!(
            pixels.at(x, 4)[0] > 200 && pixels.at(x, 24)[0] > 200,
            "both top and bottom red stroke edges are visible"
        );
        assert_eq!(
            pixels.at(x, 14),
            BLUE,
            "interior of the glyph is solid blue fill"
        );
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod replay_tests {
    use super::*;
    use crate::kurbo::{Cap, Join, Line, Stroke};
    use crate::peniko::color::palette::css::{BLACK, BLUE, RED};
    use crate::peniko::{self, BlendMode, Compose, Gradient, Mix};
    use crate::render::gpu::Headless;

    fn render(scene: &DisplayList, width: u32, height: u32) -> Vec<u8> {
        let mut gpu = Headless::new().expect("a usable GPU adapter is mandatory");
        gpu.render(scene, width, height, Color::WHITE)
            .expect("the scene renders")
    }

    fn pixel(pixels: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
        let at = ((y * width + x) * 4) as usize;
        [pixels[at], pixels[at + 1], pixels[at + 2], pixels[at + 3]]
    }

    const WHITE: [u8; 4] = [255, 255, 255, 255];
    const OPAQUE_RED: [u8; 4] = [255, 0, 0, 255];
    const OPAQUE_BLUE: [u8; 4] = [0, 0, 255, 255];
    const OPAQUE_BLACK: [u8; 4] = [0, 0, 0, 255];

    fn hard_stop(at: f32) -> [peniko::ColorStop; 4] {
        [
            (0.0, RED).into(),
            (at, RED).into(),
            (at, BLUE).into(),
            (1.0, BLUE).into(),
        ]
    }

    #[test]
    fn a_closed_stroke_joins_back_to_its_start() {
        let mut scene = DisplayList::new();
        let rect = Rect::new(0.0, 0.0, 10.0, 10.0);
        let stroke = Stroke::new(2.0).with_join(Join::Miter);
        scene.stroke(&stroke, Affine::translate((1.0, 1.0)), BLACK, None, &rect);
        let pixels = render(&scene, 12, 12);
        for (x, y) in [(0, 0), (11, 0), (0, 11), (11, 11), (5, 1)] {
            assert_eq!(pixel(&pixels, 12, x, y), OPAQUE_BLACK, "({x}, {y})");
        }
        for (x, y) in [(2, 2), (5, 5), (9, 9)] {
            assert_eq!(pixel(&pixels, 12, x, y), WHITE, "({x}, {y})");
        }
    }

    #[test]
    fn a_stroke_covers_its_offsets_and_its_caps() {
        for (cap, capped) in [(Cap::Butt, false), (Cap::Square, true)] {
            let mut scene = DisplayList::new();
            let line = Line::new((2.0, 4.0), (14.0, 4.0));
            let stroke = Stroke::new(2.0).with_caps(cap);
            scene.stroke(&stroke, Affine::IDENTITY, BLACK, None, &line);
            let pixels = render(&scene, 16, 8);
            assert_eq!(pixel(&pixels, 16, 5, 3), OPAQUE_BLACK);
            assert_eq!(pixel(&pixels, 16, 5, 4), OPAQUE_BLACK);
            assert_eq!(pixel(&pixels, 16, 5, 2), WHITE);
            assert_eq!(pixel(&pixels, 16, 1, 3) == OPAQUE_BLACK, capped, "{cap:?}");
        }
    }

    #[test]
    fn a_dashed_stroke_leaves_its_gaps_unpainted() {
        let mut scene = DisplayList::new();
        let line = Line::new((0.0, 4.0), (16.0, 4.0));
        let stroke = Stroke::new(2.0).with_dashes(0.0, [4.0, 4.0]);
        scene.stroke(&stroke, Affine::IDENTITY, BLACK, None, &line);
        let pixels = render(&scene, 16, 8);
        for x in [1, 9] {
            assert_eq!(pixel(&pixels, 16, x, 3), OPAQUE_BLACK, "dash at {x}");
        }
        for x in [5, 13] {
            assert_eq!(pixel(&pixels, 16, x, 3), WHITE, "gap at {x}");
        }
    }

    #[test]
    fn a_clip_layer_bounds_the_fill_inside_it() {
        let mut scene = DisplayList::new();
        scene.push_clip_layer(
            Fill::NonZero,
            Affine::IDENTITY,
            &Rect::new(2.0, 2.0, 6.0, 6.0),
        );
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            RED,
            None,
            &Rect::new(0.0, 0.0, 8.0, 8.0),
        );
        scene.pop_layer();
        let pixels = render(&scene, 8, 8);
        assert_eq!(pixel(&pixels, 8, 1, 1), WHITE);
        assert_eq!(pixel(&pixels, 8, 3, 3), OPAQUE_RED);
        assert_eq!(pixel(&pixels, 8, 6, 6), WHITE);
    }

    #[test]
    fn a_hard_stop_on_a_pixel_edge_splits_the_columns_there() {
        let mut scene = DisplayList::new();
        let gradient = Gradient::new_linear((0.0, 0.0), (20.0, 0.0)).with_stops(hard_stop(0.5));
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            &gradient,
            None,
            &Rect::new(0.0, 0.0, 20.0, 2.0),
        );
        let pixels = render(&scene, 20, 2);
        assert_eq!(pixel(&pixels, 20, 9, 0), OPAQUE_RED);
        assert_eq!(pixel(&pixels, 20, 10, 0), OPAQUE_BLUE);
    }

    #[test]
    fn a_gradient_extends_past_its_end_as_its_extend_says() {
        for (extend, at_12, at_17) in [
            (Extend::Pad, OPAQUE_BLUE, OPAQUE_BLUE),
            (Extend::Repeat, OPAQUE_RED, OPAQUE_BLUE),
            (Extend::Reflect, OPAQUE_BLUE, OPAQUE_RED),
        ] {
            let mut scene = DisplayList::new();
            let gradient = Gradient::new_linear((0.0, 0.0), (10.0, 0.0))
                .with_stops(hard_stop(0.5))
                .with_extend(extend);
            scene.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                &gradient,
                None,
                &Rect::new(0.0, 0.0, 20.0, 2.0),
            );
            let pixels = render(&scene, 20, 2);
            assert_eq!(pixel(&pixels, 20, 2, 0), OPAQUE_RED, "{extend:?}");
            assert_eq!(pixel(&pixels, 20, 12, 0), at_12, "{extend:?}");
            assert_eq!(pixel(&pixels, 20, 17, 0), at_17, "{extend:?}");
        }
    }

    #[test]
    fn a_conic_gradient_paints_its_centre() {
        let mut scene = DisplayList::new();
        let gradient = Gradient::new_sweep((8.0, 8.0), 0.0, std::f32::consts::TAU)
            .with_stops([RED, BLUE, RED].as_slice())
            .with_extend(Extend::Repeat);
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            &gradient,
            None,
            &Rect::new(0.0, 0.0, 16.0, 16.0),
        );
        let pixels = render(&scene, 16, 16);
        for (x, y) in [(8, 8), (7, 7), (8, 7), (7, 8), (9, 9)] {
            assert_ne!(pixel(&pixels, 16, x, y), WHITE, "({x}, {y})");
        }
    }

    #[test]
    fn a_root_blend_reads_the_base_colour() {
        let mut scene = DisplayList::new();
        scene.push_layer(
            Fill::NonZero,
            BlendMode::new(Mix::Difference, Compose::SrcOver),
            1.0,
            Affine::IDENTITY,
            &Rect::new(0.0, 0.0, 4.0, 4.0),
        );
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            RED,
            None,
            &Rect::new(0.0, 0.0, 4.0, 4.0),
        );
        scene.pop_layer();
        assert!(scene.blends_at_root());
        assert_eq!(pixel(&render(&scene, 4, 4), 4, 1, 1), [0, 255, 255, 255]);
    }

    #[test]
    fn a_saturation_blend_in_a_rounded_clip_leaves_the_rim_clean() {
        let shape = crate::kurbo::RoundedRect::new(2.0, 2.0, 62.0, 30.0, 13.5);
        let bounds = Rect::new(2.0, 2.0, 62.0, 30.0);
        let mut scene = DisplayList::new();
        scene.push_clip_layer(Fill::NonZero, Affine::IDENTITY, &shape);
        scene.fill(Fill::NonZero, Affine::IDENTITY, Color::WHITE, None, &bounds);
        scene.push_layer(
            Fill::NonZero,
            BlendMode::new(Mix::Saturation, Compose::SrcAtop),
            1.0,
            Affine::IDENTITY,
            &bounds,
        );
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::from_rgb8(128, 128, 128),
            None,
            &bounds,
        );
        scene.pop_layer();
        scene.pop_layer();
        let pixels = render(&scene, 64, 32);
        for y in 0..32 {
            for x in 0..64 {
                let px = pixel(&pixels, 64, x, y);
                assert!(
                    px.iter().all(|&c| c >= 254),
                    "({x}, {y}) is {px:?}, not white"
                );
            }
        }
    }

    #[test]
    fn a_multiply_blend_in_a_rounded_clip_is_cut_after_it_blends() {
        let shape = crate::kurbo::RoundedRect::new(0.0, 0.0, 32.0, 32.0, 12.0);
        let bounds = Rect::new(0.0, 0.0, 32.0, 32.0);
        let mut scene = DisplayList::new();
        scene.push_clip_layer(Fill::NonZero, Affine::IDENTITY, &shape);
        scene.fill(Fill::NonZero, Affine::IDENTITY, BLUE, None, &bounds);
        scene.push_layer(
            Fill::NonZero,
            BlendMode::new(Mix::Multiply, Compose::SrcOver),
            1.0,
            Affine::IDENTITY,
            &bounds,
        );
        scene.fill(Fill::NonZero, Affine::IDENTITY, RED, None, &bounds);
        scene.pop_layer();
        scene.pop_layer();
        let pixels = render(&scene, 32, 32);
        assert_eq!(pixel(&pixels, 32, 16, 16), OPAQUE_BLACK);
        assert_eq!(pixel(&pixels, 32, 0, 0), WHITE);
        let mut partial = 0;
        for y in 0..32 {
            for x in 0..32 {
                let [r, g, b, a] = pixel(&pixels, 32, x, y);
                assert!(
                    r.abs_diff(g) <= 1 && b.abs_diff(g) <= 1 && a == 255,
                    "({x}, {y}) is {:?}, not a grey",
                    [r, g, b, a]
                );
                partial += usize::from(g != 0 && g != 255);
            }
        }
        assert!(partial > 0, "the rounded rim is anti-aliased");
    }

    #[test]
    fn a_destination_out_in_a_clip_erases_only_what_the_clip_holds() {
        const GREEN: [u8; 4] = [0, 255, 0, 255];
        let page = Rect::new(0.0, 0.0, 16.0, 16.0);
        let clip = Rect::new(2.0, 2.0, 14.0, 14.0);
        let mut scene = DisplayList::new();
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::from_rgb8(0, 255, 0),
            None,
            &page,
        );
        scene.push_clip_layer(Fill::NonZero, Affine::IDENTITY, &clip);
        scene.fill(Fill::NonZero, Affine::IDENTITY, RED, None, &clip);
        scene.push_layer(
            Fill::NonZero,
            BlendMode::new(Mix::Normal, Compose::DestOut),
            1.0,
            Affine::IDENTITY,
            &clip,
        );
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::WHITE,
            None,
            &Rect::new(6.0, 6.0, 10.0, 10.0),
        );
        scene.pop_layer();
        scene.pop_layer();
        let pixels = render(&scene, 16, 16);
        assert_eq!(pixel(&pixels, 16, 0, 0), GREEN, "the page outside the clip");
        assert_eq!(pixel(&pixels, 16, 3, 3), OPAQUE_RED, "the clip's fill");
        assert_eq!(pixel(&pixels, 16, 8, 8), GREEN, "the hole shows the page");
    }

    #[test]
    fn solid_uniform_rounded_rect_matches_path_fill_interior_exterior_and_corners() {
        let rrect = crate::kurbo::RoundedRect::new(8.0, 8.0, 56.0, 40.0, 10.0);
        let mut sdf_scene = DisplayList::new();
        sdf_scene.fill(Fill::NonZero, Affine::IDENTITY, RED, None, &rrect);

        let path: BezPath = rrect.path_elements(FILL_TOLERANCE).collect();
        let mut path_scene = DisplayList::new();
        path_scene.fill(Fill::NonZero, Affine::IDENTITY, RED, None, &path);

        let sdf_pixels = render(&sdf_scene, 64, 48);
        let path_pixels = render(&path_scene, 64, 48);
        assert_eq!(pixel(&sdf_pixels, 64, 32, 24), OPAQUE_RED);
        assert_eq!(pixel(&sdf_pixels, 64, 0, 0), [255, 255, 255, 255]);
        assert_eq!(pixel(&sdf_pixels, 64, 8, 8), [255, 255, 255, 255]);
        let mut differed = 0usize;
        for (a, b) in sdf_pixels
            .as_chunks::<4>()
            .0
            .iter()
            .zip(path_pixels.as_chunks::<4>().0)
        {
            if a.iter().zip(b).any(|(x, y)| x.abs_diff(*y) > 48) {
                differed += 1;
            }
        }
        assert!(
            differed <= 40,
            "SDF rounded rect stays tightly aligned with path fill: {differed} pixels > 48 delta"
        );
    }

    #[test]
    fn non_uniform_radii_and_anisotropic_scale_fall_back_to_fill_path() {
        let non_uniform = crate::kurbo::RoundedRect::from_rect(
            Rect::new(4.0, 4.0, 28.0, 28.0),
            crate::kurbo::RoundedRectRadii::new(10.0, 0.0, 10.0, 0.0),
        );
        let mut scene = DisplayList::new();
        scene.fill(Fill::NonZero, Affine::IDENTITY, RED, None, &non_uniform);
        let pixels = render(&scene, 32, 32);
        assert_eq!(pixel(&pixels, 32, 16, 16), OPAQUE_RED);
        assert_eq!(pixel(&pixels, 32, 4, 4), [255, 255, 255, 255]);
        assert_eq!(pixel(&pixels, 32, 27, 4), OPAQUE_RED);

        let uniform = crate::kurbo::RoundedRect::new(2.0, 4.0, 14.0, 28.0, 4.0);
        let mut scaled = DisplayList::new();
        scaled.fill(
            Fill::NonZero,
            Affine::scale_non_uniform(2.0, 1.0),
            BLUE,
            None,
            &uniform,
        );
        let scaled_pixels = render(&scaled, 32, 32);
        assert_eq!(pixel(&scaled_pixels, 32, 16, 16), [0, 0, 255, 255]);
        assert_eq!(pixel(&scaled_pixels, 32, 0, 0), [255, 255, 255, 255]);
    }
}
