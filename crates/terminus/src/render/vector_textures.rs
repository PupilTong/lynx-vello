//! The painter's raster cache for vector images: one texture per
//! `(image, device width, device height)`, baked with the frame's own
//! rasterizer and drawn as a bitmap.
//!
//! A commit records a vector image (an SVG document) as a
//! [`VectorDraw`]: the document's scene, its identity, and the device
//! geometry of one draw. Nothing in it is a GPU resource, so the frame stays
//! device-free and `Send + Sync`. [`VectorTextures`] is where the device
//! side lives: one per [`Raster`], owned beside it and
//! [`super::blur::FilterTextures`], persisting across
//! frames and documents, and asked once per rendered frame for the table of
//! textures the compose program indexes by draw
//! ([`crate::visual::CommittedFrame::compose_into`]'s `vectors`).
//!
//! # Key and size
//!
//! The key is `(VectorImage::key, width, height)`. The image key is
//! process-unique and the scene behind it immutable, so a key names one
//! picture for the life of the process and no document change can alias
//! it — which is why this cache, unlike the filter bakes keyed by commit id,
//! has no `forget`. The size is [`VectorDraw::device_size`]: the draw's
//! extent under the per-axis scale of its committed transform, rounded up,
//! clamped to [`crate::render::image::MAX_RENDERABLE_DIMENSION`] per axis (the longest texture
//! side the device is created with). Every draw of one image at one device size — every tile
//! of a repeated background, every element showing the same icon at the same
//! size — shares one texture; a draw at another size is another texture. A
//! compose-time scale (an exported `transform` curve) samples the committed
//! size's texture, the documented cost.
//!
//! # The bake
//!
//! A miss renders the scene with [`Raster::render_to_texture`]
//! into a fresh `Rgba8Unorm` texture of the key's size, over transparent,
//! under the map that places the image's viewport in the draw's unclamped
//! device extent by its `preserveAspectRatio`
//! ([`crate::paint::compose::aspect_transform`]: `none` stretches per axis;
//! `meet` and `slice` scale uniformly and align) and then scales that
//! extent per axis onto the texture ([`VectorDraw::placement`]), so a
//! clamped texture holds the same picture squeezed and the draw's stretch
//! restores it. The texture is bound under a fresh [`Texture`] id through
//! [`Raster::bind_texture`], holding the premultiplied colour the rasterizer
//! writes. The compose program then draws it as it draws a bitmap, with the
//! brush scale `extent / size`.
//!
//! The texture is one texel longer than the key's size on each axis the
//! device allows, its last column and row repeated there ([`repeat_edge`]):
//! `vello_gpu` pads an image by clamping the sample
//! position half a texel short of the last texel's centre before it filters,
//! which blends the last two columns of a bilinear draw half and half where
//! clamp-to-edge reads the last one, and the repeated texels move that clamp
//! to the picture's own edge (`render::sparse::Bitmaps` has the whole
//! account). The [`Texture`] keeps
//! the key's size as its picture size, so the brush scale is unchanged, and
//! names the longer texture behind it.
//!
//! # Budget, pinning and eviction
//!
//! The resident textures are bounded by [`MAX_VECTOR_TEXTURE_BYTES`] —
//! 64 MiB natively, 32 MiB on wasm32; a constant, not a setting. The entries
//! the frame being prepared draws are **pinned** for that prepare. Once its
//! misses are baked, the unpinned entries are evicted least-recently-used
//! first until the total is back under the budget, each eviction
//! unbinding the texture and so dropping it. A single draw
//! whose texture alone would exceed the budget gets none and encodes
//! nothing. A frame whose own draws together exceed the budget keeps them
//! all for that frame: the bound is on what is retained *across* frames,
//! and what one frame draws is what its own culling admitted.

use rustc_hash::FxHashMap;

use super::gpu::{GpuError, SharedGpu};
use super::raster::Raster;
use crate::kurbo::Size;
use crate::paint::compose::VectorDraw;
use crate::paint::display_list::{DisplayList, Texture};
use crate::peniko::Color;
use crate::visual::CommittedFrame;

#[cfg(not(target_arch = "wasm32"))]
pub(crate) const MAX_VECTOR_TEXTURE_BYTES: u64 = 64 * 1024 * 1024;
#[cfg(target_arch = "wasm32")]
pub(crate) const MAX_VECTOR_TEXTURE_BYTES: u64 = 32 * 1024 * 1024;

const BYTES_PER_TEXEL: u64 = 4;

const MAX_IDLE_FRAMES: u64 = 60;

const MIN_EDGE_SCRATCH: u32 = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScratchSizing {
    capacity: u32,
    last_used: u64,
    oversized_since: Option<u64>,
}

impl ScratchSizing {
    const fn new(capacity: u32, now: u64) -> Self {
        Self {
            capacity,
            last_used: now,
            oversized_since: None,
        }
    }

    fn target_capacity(needed: u32, max_dim: u32) -> u32 {
        let clamped = needed.max(1).min(max_dim.max(1));
        clamped
            .checked_next_power_of_two()
            .unwrap_or(max_dim.max(1))
            .max(MIN_EDGE_SCRATCH.min(max_dim.max(1)))
            .min(max_dim.max(1))
    }

    fn update(&mut self, needed: u32, max_dim: u32, now: u64) -> Option<u32> {
        let needed = needed.max(1).min(max_dim.max(1));
        self.last_used = now;
        if needed > self.capacity {
            let grown = Self::target_capacity(needed, max_dim);
            self.capacity = grown;
            self.oversized_since = None;
            return Some(grown);
        }
        let shrink_floor = MIN_EDGE_SCRATCH.min(max_dim.max(1));
        if self.capacity > shrink_floor && needed <= self.capacity / 4 {
            match self.oversized_since {
                None => self.oversized_since = Some(now),
                Some(since) if now.saturating_sub(since) >= MAX_IDLE_FRAMES => {
                    let shrunk = Self::target_capacity(needed, max_dim);
                    self.capacity = shrunk;
                    self.oversized_since = None;
                    return Some(shrunk);
                }
                Some(_) => {}
            }
        } else {
            self.oversized_since = None;
        }
        None
    }

    const fn is_idle(self, now: u64) -> bool {
        now.saturating_sub(self.last_used) >= MAX_IDLE_FRAMES
    }
}

struct EdgeStrip {
    sizing: ScratchSizing,
    texture: wgpu::Texture,
    #[cfg(test)]
    allocations: u64,
}

#[derive(Default)]
struct EdgeScratch {
    column: Option<EdgeStrip>,
    row: Option<EdgeStrip>,
}

impl EdgeScratch {
    fn column_for(&mut self, device: &wgpu::Device, height: u32, now: u64) -> &wgpu::Texture {
        let max_dim = device.limits().max_texture_dimension_2d;
        ensure_strip(
            &mut self.column,
            device,
            height,
            max_dim,
            now,
            "dom vector texture edge column",
            |cap| wgpu::Extent3d {
                width: 1,
                height: cap,
                depth_or_array_layers: 1,
            },
        )
    }

    fn row_for(&mut self, device: &wgpu::Device, width: u32, now: u64) -> &wgpu::Texture {
        let max_dim = device.limits().max_texture_dimension_2d;
        ensure_strip(
            &mut self.row,
            device,
            width,
            max_dim,
            now,
            "dom vector texture edge row",
            |cap| wgpu::Extent3d {
                width: cap,
                height: 1,
                depth_or_array_layers: 1,
            },
        )
    }

    fn reclaim_idle(&mut self, now: u64) {
        if self
            .column
            .as_ref()
            .is_some_and(|strip| strip.sizing.is_idle(now))
        {
            self.column = None;
        }
        if self
            .row
            .as_ref()
            .is_some_and(|strip| strip.sizing.is_idle(now))
        {
            self.row = None;
        }
    }
}

fn ensure_strip<'strip>(
    slot: &'strip mut Option<EdgeStrip>,
    device: &wgpu::Device,
    needed: u32,
    max_dim: u32,
    now: u64,
    label: &str,
    extent: impl Fn(u32) -> wgpu::Extent3d,
) -> &'strip wgpu::Texture {
    let recreate = match slot.as_mut() {
        Some(strip) => strip.sizing.update(needed, max_dim, now),
        None => Some(ScratchSizing::target_capacity(needed, max_dim)),
    };
    if let Some(capacity) = recreate {
        #[cfg(test)]
        let allocations = slot.as_ref().map_or(0, |strip| strip.allocations) + 1;
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: extent(capacity),
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: EDGE_USAGE,
            view_formats: &[],
        });
        *slot = Some(EdgeStrip {
            sizing: ScratchSizing::new(capacity, now),
            texture,
            #[cfg(test)]
            allocations,
        });
    }
    &slot
        .as_ref()
        .expect("the edge scratch strip was just ensured")
        .texture
}

struct Entry {
    handle: Texture,
    bytes: u64,
    last_used: u64,
}

pub(crate) struct VectorTextures {
    entries: FxHashMap<(u64, u32, u32), Entry>,
    images: Vec<Option<Texture>>,
    bytes: u64,
    tick: u64,
    budget: u64,
    bake: DisplayList,
    scratch: EdgeScratch,
}

impl Default for VectorTextures {
    fn default() -> Self {
        Self::with_budget(MAX_VECTOR_TEXTURE_BYTES)
    }
}

impl std::fmt::Debug for VectorTextures {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("VectorTextures")
            .field("resident", &self.entries.len())
            .field("bytes", &self.bytes)
            .field("budget", &self.budget)
            .finish_non_exhaustive()
    }
}

impl VectorTextures {
    pub(crate) fn with_budget(budget: u64) -> Self {
        Self {
            entries: FxHashMap::default(),
            images: Vec::new(),
            bytes: 0,
            tick: 0,
            budget,
            bake: DisplayList::new(),
            scratch: EdgeScratch::default(),
        }
    }

    pub(crate) fn prepare(
        &mut self,
        frame: &CommittedFrame,
        raster: &mut Raster,
        gpu: &SharedGpu,
    ) -> Result<&[Option<Texture>], GpuError> {
        let device = &gpu.device;
        let draws = frame.vector_draws();
        self.images.clear();
        self.tick += 1;
        let tick = self.tick;
        if draws.is_empty() {
            self.scratch.reclaim_idle(tick);
            return Ok(&self.images);
        }
        self.images.reserve(draws.len());
        for draw in draws {
            let (width, height) = draw.device_size();
            let (texture_width, texture_height) = texture_size(device, width, height);
            let bytes = u64::from(texture_width) * u64::from(texture_height) * BYTES_PER_TEXEL;
            if width == 0 || height == 0 || bytes > self.budget {
                self.images.push(None);
                continue;
            }
            let key = (draw.key, width, height);
            if let Some(entry) = self.entries.get_mut(&key) {
                entry.last_used = tick;
                self.images.push(Some(entry.handle));
                continue;
            }
            let handle = bake(
                &mut self.bake,
                &mut self.scratch,
                tick,
                draw,
                width,
                height,
                raster,
                gpu,
            )?;
            self.entries.insert(
                key,
                Entry {
                    handle,
                    bytes,
                    last_used: tick,
                },
            );
            self.bytes += bytes;
            self.images.push(Some(handle));
        }
        self.evict(raster);
        self.scratch.reclaim_idle(tick);
        Ok(&self.images)
    }

    pub(crate) fn tick_idle(&mut self) {
        self.tick += 1;
        self.scratch.reclaim_idle(self.tick);
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn resident_bytes(&self) -> u64 {
        self.bytes
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn resident(&self) -> usize {
        self.entries.len()
    }

    fn evict(&mut self, raster: &mut Raster) {
        while self.bytes > self.budget {
            let victim = self
                .entries
                .iter()
                .filter(|(_, entry)| entry.last_used != self.tick)
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| *key);
            let Some(key) = victim else {
                break;
            };
            let entry = self
                .entries
                .remove(&key)
                .expect("the victim was just found in the table");
            raster.bind_texture(&entry.handle, None);
            self.bytes -= entry.bytes;
        }
    }
}

fn texture_size(device: &wgpu::Device, width: u32, height: u32) -> (u32, u32) {
    let longest = device.limits().max_texture_dimension_2d;
    (
        width + u32::from(width < longest),
        height + u32::from(height < longest),
    )
}

const EDGE_USAGE: wgpu::TextureUsages =
    wgpu::TextureUsages::COPY_SRC.union(wgpu::TextureUsages::COPY_DST);

#[expect(
    clippy::too_many_arguments,
    reason = "single vector-tile bake with its reusable display list and pooled edge scratch"
)]
fn bake(
    scene: &mut DisplayList,
    scratch: &mut EdgeScratch,
    tick: u64,
    draw: &VectorDraw,
    width: u32,
    height: u32,
    raster: &mut Raster,
    gpu: &SharedGpu,
) -> Result<Texture, GpuError> {
    let device = &gpu.device;
    let (texture_width, texture_height) = texture_size(device, width, height);
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("dom vector texture"),
        size: wgpu::Extent3d {
            width: texture_width,
            height: texture_height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: Raster::TARGET_USAGE
            .union(Raster::BOUND_USAGE)
            .union(EDGE_USAGE),
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());

    scene.reset();
    scene.append(
        &draw.scene,
        Some(draw.placement(
            draw.device_extent(),
            Size::new(f64::from(width), f64::from(height)),
        )),
    );
    raster.render_to_texture(
        scene,
        &view,
        texture_width,
        texture_height,
        Color::TRANSPARENT,
    )?;
    if (texture_width, texture_height) != (width, height) {
        repeat_edge(gpu, scratch, &texture, width, height, tick);
    }

    let handle = Texture::new(width, height, texture_width, texture_height);
    raster.bind_texture(&handle, Some(texture));
    Ok(handle)
}

fn repeat_edge(
    gpu: &SharedGpu,
    scratch: &mut EdgeScratch,
    texture: &wgpu::Texture,
    width: u32,
    height: u32,
    now: u64,
) {
    fn texel_copy(
        texture: &wgpu::Texture,
        origin: wgpu::Origin3d,
    ) -> wgpu::TexelCopyTextureInfo<'_> {
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin,
            aspect: wgpu::TextureAspect::All,
        }
    }
    let device = &gpu.device;
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("dom vector texture edge"),
    });
    if texture.width() > width {
        let column = scratch.column_for(device, height, now);
        let size = wgpu::Extent3d {
            width: 1,
            height,
            depth_or_array_layers: 1,
        };
        encoder.copy_texture_to_texture(
            texel_copy(
                texture,
                wgpu::Origin3d {
                    x: width - 1,
                    y: 0,
                    z: 0,
                },
            ),
            texel_copy(column, wgpu::Origin3d::ZERO),
            size,
        );
        encoder.copy_texture_to_texture(
            texel_copy(column, wgpu::Origin3d::ZERO),
            texel_copy(
                texture,
                wgpu::Origin3d {
                    x: width,
                    y: 0,
                    z: 0,
                },
            ),
            size,
        );
    }
    if texture.height() > height {
        let row = scratch.row_for(device, texture.width(), now);
        let size = wgpu::Extent3d {
            width: texture.width(),
            height: 1,
            depth_or_array_layers: 1,
        };
        encoder.copy_texture_to_texture(
            texel_copy(
                texture,
                wgpu::Origin3d {
                    x: 0,
                    y: height - 1,
                    z: 0,
                },
            ),
            texel_copy(row, wgpu::Origin3d::ZERO),
            size,
        );
        encoder.copy_texture_to_texture(
            texel_copy(row, wgpu::Origin3d::ZERO),
            texel_copy(
                texture,
                wgpu::Origin3d {
                    x: 0,
                    y: height,
                    z: 0,
                },
            ),
            size,
        );
    }
    gpu.submit([encoder.finish()]);
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::sync::Arc;

    use crate::paint::display_list::{DisplayList, Texture};
    use crate::peniko::Color;
    use crate::render::gpu::Headless;
    use crate::render::image::{DocumentKind, ImageEvent};
    use crate::render::picture::PictureKey;
    use crate::test_common::Doc;

    fn square(fill: &str) -> String {
        format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64">
                  <rect width="64" height="64" fill="{fill}"/></svg>"#
        )
    }

    const SQUARE_BYTES: u64 = 65 * 65 * 4;

    fn page(images: &[(&str, &str)]) -> (Doc, Vec<crate::tree::document::NodeId>) {
        let mut doc = Doc::with_css(
            "page { display: flex; position: relative; width: 800px; height: 600px; }
             image { display: flex; position: absolute; top: 0px; width: 64px; height: 64px; }",
        );
        let root = doc.root;
        let mut nodes = Vec::new();
        for (index, (source, _)) in images.iter().enumerate() {
            let node = doc.el(root, "image");
            doc.dom
                .set_inline_style(node, &format!("left: {}px", index * 100));
            doc.dom
                .set_picture(node, Some((PictureKey::Url(Arc::from(*source)), None)));
            nodes.push(node);
        }
        doc.dom.render();
        let _wanted = doc.dom.take_wanted_images();
        let events: Vec<ImageEvent> = images
            .iter()
            .map(|(source, svg)| {
                ImageEvent::parse_document(Arc::from(*source), svg.as_bytes(), DocumentKind::Svg)
            })
            .collect();
        doc.dom.apply_image_events(&events);
        for (&node, (source, _)) in nodes.iter().zip(images) {
            let natural = doc.dom.image_status(source).natural_size();
            doc.dom
                .set_picture(node, Some((PictureKey::Url(Arc::from(*source)), natural)));
        }
        doc.dom.render();
        (doc, nodes)
    }

    fn showing(
        doc: &mut Doc,
        nodes: &[crate::tree::document::NodeId],
        shown: &[bool],
    ) -> Arc<crate::visual::CommittedFrame> {
        for (index, (&node, &visible)) in nodes.iter().zip(shown).enumerate() {
            let display = if visible { "flex" } else { "none" };
            doc.dom.set_inline_style(
                node,
                &format!("left: {}px; display: {display}", index * 100),
            );
        }
        let frame = doc.dom.commit();
        assert_eq!(
            frame.vector_draws().len(),
            shown.iter().filter(|&&visible| visible).count(),
            "one draw per shown icon",
        );
        frame
    }

    fn handle_id(table: &[Option<Texture>], index: usize) -> u64 {
        table[index].expect("the draw has a texture").id()
    }

    #[test]
    fn a_tiny_budget_evicts_the_unpinned_texture_and_re_bakes_it_on_return() {
        let mut gpu = Headless::new().expect("a usable GPU adapter is mandatory");
        gpu.set_vector_budget(SQUARE_BYTES + 1024);
        let red = ("app:///red.svg", square("#ff0000"));
        let blue = ("app:///blue.svg", square("#0000ff"));
        let (mut doc, nodes) = page(&[(red.0, &red.1), (blue.0, &blue.1)]);
        let red_frame = showing(&mut doc, &nodes, &[true, false]);
        let blue_frame = showing(&mut doc, &nodes, &[false, true]);
        let both_frame = showing(&mut doc, &nodes, &[true, true]);

        let first = handle_id(gpu.prepare_vectors(&red_frame).expect("bake"), 0);
        assert_eq!(gpu.vector_textures().resident(), 1);
        assert_eq!(gpu.vector_textures().resident_bytes(), SQUARE_BYTES);
        assert_eq!(
            handle_id(gpu.prepare_vectors(&red_frame).expect("hit"), 0),
            first,
            "a frame repeating the picture reuses its texture",
        );

        let vectors = gpu.prepare_vectors(&red_frame).expect("hit").to_vec();
        let mut scene = DisplayList::new();
        red_frame.compose_into(&mut scene, &[], &[], &vectors, &|_| None, None);
        let pixels = gpu.render(&scene, 800, 600, Color::WHITE).expect("render");
        let at = (32 * 800 + 32) * 4;
        assert_eq!(&pixels[at..at + 4], &[255, 0, 0, 255], "the red icon");
        let outside = (32 * 800 + 200) * 4;
        assert_eq!(&pixels[outside..outside + 4], &[255, 255, 255, 255]);

        let second = handle_id(gpu.prepare_vectors(&blue_frame).expect("bake"), 0);
        assert_ne!(second, first);
        assert_eq!(
            gpu.vector_textures().resident(),
            1,
            "the red texture, unpinned, was evicted for the blue one",
        );
        assert_eq!(gpu.vector_textures().resident_bytes(), SQUARE_BYTES);

        let third = handle_id(gpu.prepare_vectors(&red_frame).expect("re-bake"), 0);
        assert_ne!(third, first, "the red picture was baked again");
        assert_ne!(third, second);
        assert_eq!(gpu.vector_textures().resident(), 1);

        let both = gpu.prepare_vectors(&both_frame).expect("bake").to_vec();
        assert_eq!(
            handle_id(&both, 0),
            third,
            "the red texture is a hit, the blue one a miss"
        );
        assert_eq!(
            gpu.vector_textures().resident(),
            2,
            "both are pinned by the frame that draws them, past the budget",
        );
        assert_eq!(gpu.vector_textures().resident_bytes(), 2 * SQUARE_BYTES);
        let _ = gpu.prepare_vectors(&blue_frame).expect("hit");
        assert_eq!(
            gpu.vector_textures().resident(),
            1,
            "and the next frame lets the one it does not draw go",
        );
    }

    #[test]
    fn a_draw_larger_than_the_whole_budget_gets_no_texture() {
        let mut gpu = Headless::new().expect("a usable GPU adapter is mandatory");
        gpu.set_vector_budget(SQUARE_BYTES - 1);
        let red = ("app:///red.svg", square("#ff0000"));
        let (mut doc, _) = page(&[(red.0, &red.1)]);
        let frame = doc.dom.commit();
        let vectors = gpu.prepare_vectors(&frame).expect("prepare").to_vec();
        assert_eq!(vectors, [None]);
        assert_eq!(gpu.vector_textures().resident(), 0);
        let mut scene = DisplayList::new();
        frame.compose_into(&mut scene, &[], &[], &vectors, &|_| None, None);
        assert_eq!(scene.image_draws(), 0, "no texture is drawn");
    }

    #[test]
    fn a_filtered_draw_reads_the_last_column_at_the_pictures_edge() {
        let mut gpu = Headless::new().expect("a usable GPU adapter is mandatory");
        let striped = r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64">
              <rect width="64" height="64" fill="#0000ff"/>
              <rect x="63" width="1" height="64" fill="#ff0000"/></svg>"##;
        let (mut doc, nodes) = page(&[("app:///striped.svg", striped)]);
        doc.dom
            .set_inline_style(nodes[0], "transform: translateX(0.5px)");
        let frame = doc.dom.commit();
        let vectors = gpu.prepare_vectors(&frame).expect("bake").to_vec();
        let mut scene = DisplayList::new();
        frame.compose_into(&mut scene, &[], &[], &vectors, &|_| None, None);
        let pixels = gpu.render(&scene, 800, 600, Color::WHITE).expect("render");
        let at = |x: usize| -> [u8; 4] {
            let at = (32 * 800 + x) * 4;
            pixels[at..at + 4].try_into().expect("four channels")
        };
        let near = |actual: [u8; 4], expected: [u8; 3]| {
            actual[..3]
                .iter()
                .zip(expected)
                .all(|(&a, e)| a.abs_diff(e) <= 3)
        };
        assert!(near(at(32), [0, 0, 255]), "{:?}", at(32));
        assert!(
            near(at(63), [128, 0, 128]),
            "between the last two centres: {:?}",
            at(63)
        );
        assert!(
            near(at(64), [255, 128, 128]),
            "half the last column over white: {:?}",
            at(64)
        );
    }

    #[test]
    fn edge_scratch_sizing_grows_shrinks_and_expires_after_idle_frames() {
        use super::{MAX_IDLE_FRAMES, MIN_EDGE_SCRATCH, ScratchSizing};

        assert_eq!(
            ScratchSizing::target_capacity(16, 8192),
            MIN_EDGE_SCRATCH,
            "small icons start at MIN_EDGE_SCRATCH",
        );
        assert_eq!(ScratchSizing::target_capacity(100, 8192), 128);
        assert_eq!(ScratchSizing::target_capacity(5000, 8192), 8192);
        assert_eq!(ScratchSizing::target_capacity(9000, 8192), 8192);

        let mut sizing = ScratchSizing::new(MIN_EDGE_SCRATCH, 1);
        assert_eq!(sizing.update(64, 8192, 2), None, "fits existing capacity");
        assert_eq!(sizing.update(200, 8192, 3), Some(256), "grows in pow2");
        assert_eq!(sizing.capacity, 256);

        // Using <= capacity / 4 starts the shrink countdown, shrinking after MAX_IDLE_FRAMES.
        assert_eq!(sizing.update(64, 8192, 10), None);
        assert_eq!(sizing.update(64, 8192, 10 + MAX_IDLE_FRAMES - 1), None);
        assert_eq!(
            sizing.update(64, 8192, 10 + MAX_IDLE_FRAMES),
            Some(MIN_EDGE_SCRATCH),
            "oversized strip shrinks after MAX_IDLE_FRAMES",
        );
        assert_eq!(sizing.capacity, MIN_EDGE_SCRATCH);

        let last_used = 10 + MAX_IDLE_FRAMES;
        assert!(!sizing.is_idle(last_used + MAX_IDLE_FRAMES - 1));
        assert!(sizing.is_idle(last_used + MAX_IDLE_FRAMES));
    }

    #[test]
    fn edge_scratch_is_reused_across_bakes_and_reclaimed_when_idle() {
        let mut gpu = Headless::new().expect("a usable GPU adapter is mandatory");
        let red = ("app:///red.svg", square("#ff0000"));
        let blue = ("app:///blue.svg", square("#0000ff"));
        let (mut doc, nodes) = page(&[(red.0, &red.1), (blue.0, &blue.1)]);
        let red_frame = showing(&mut doc, &nodes, &[true, false]);
        let blue_frame = showing(&mut doc, &nodes, &[false, true]);

        let _ = gpu.prepare_vectors(&red_frame).expect("bake red");
        let (col_cap, row_cap) = {
            let scratch = &gpu.vector_textures().scratch;
            let col = scratch.column.as_ref().expect("column scratch");
            let row = scratch.row.as_ref().expect("row scratch");
            assert_eq!(col.allocations, 1);
            assert_eq!(row.allocations, 1);
            (col.sizing.capacity, row.sizing.capacity)
        };
        assert_eq!(col_cap, 64);
        assert_eq!(row_cap, 128);

        // Second miss reuses the same pooled strips without reallocating.
        let _ = gpu.prepare_vectors(&blue_frame).expect("bake blue");
        let scratch = &gpu.vector_textures().scratch;
        let col = scratch.column.as_ref().expect("column scratch");
        let row = scratch.row.as_ref().expect("row scratch");
        assert_eq!(col.sizing.capacity, col_cap);
        assert_eq!(
            col.allocations, 1,
            "column scratch reused without reallocating"
        );
        assert_eq!(row.sizing.capacity, row_cap);
        assert_eq!(
            row.allocations, 1,
            "row scratch reused without reallocating"
        );

        // After MAX_IDLE_FRAMES with no vector draws (or only cache hits), scratch drops.
        for _ in 0..super::MAX_IDLE_FRAMES {
            gpu.tick_vectors_idle();
        }
        assert!(gpu.vector_textures().scratch.column.is_none());
        assert!(gpu.vector_textures().scratch.row.is_none());
    }
}
