//! The painter's raster cache for vector images: one texture per
//! `(image, device width, device height)`, baked with the frame's own
//! rasterizer and drawn as a bitmap.
//!
//! A commit records a vector draw with no GPU resource in it, so the frame
//! stays device-free and `Send + Sync`; this cache is the device side.
//!
//! The image key is process-unique and its scene immutable, so a key names
//! one picture for the life of the process, which is why this cache, unlike
//! the filter bakes keyed by commit id, has no `forget`. Every draw of one
//! image at one device size shares one texture. A compose-time scale (an
//! exported `transform` curve) samples the committed size's texture, the
//! documented cost.
//!
//! A texture clamped to the longest renderable side holds the same picture
//! squeezed, and the draw's stretch restores it. The texture is one texel
//! longer than its picture on each axis the device allows, its last column
//! and row repeated: `vello_gpu` clamps the sample position half a texel
//! short of the last texel's centre, which would blend the last two columns
//! of a bilinear draw where clamp-to-edge reads the last one.
//!
//! The budget bounds what is retained across frames, not what one frame
//! draws: the frame being prepared pins its entries, and a frame whose own
//! draws exceed the budget keeps them all for that frame, since its own
//! culling admitted them. A single draw whose texture alone would exceed
//! the budget gets none and encodes nothing.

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
        if draws.is_empty() {
            return Ok(&self.images);
        }
        self.tick += 1;
        let tick = self.tick;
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
            let handle = bake(&mut self.bake, draw, width, height, raster, gpu)?;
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
        Ok(&self.images)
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

fn bake(
    scene: &mut DisplayList,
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
        format: raster.format(),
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
        repeat_edge(gpu, &texture, width, height);
    }

    let handle = Texture::new(width, height, texture_width, texture_height);
    raster.bind_texture(&handle, Some(texture));
    Ok(handle)
}

fn repeat_edge(gpu: &SharedGpu, texture: &wgpu::Texture, width: u32, height: u32) {
    let device = &gpu.device;
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("dom vector texture edge"),
    });
    let mut repeat = |from: wgpu::Origin3d, to: wgpu::Origin3d, size: wgpu::Extent3d| {
        let scratch = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("dom vector texture edge scratch"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: texture.format(),
            usage: wgpu::TextureUsages::COPY_SRC.union(wgpu::TextureUsages::COPY_DST),
            view_formats: &[],
        });
        let at = |texture, origin| wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin,
            aspect: wgpu::TextureAspect::All,
        };
        encoder.copy_texture_to_texture(
            at(texture, from),
            at(&scratch, wgpu::Origin3d::ZERO),
            size,
        );
        encoder.copy_texture_to_texture(at(&scratch, wgpu::Origin3d::ZERO), at(texture, to), size);
    };
    if texture.width() > width {
        repeat(
            wgpu::Origin3d {
                x: width - 1,
                y: 0,
                z: 0,
            },
            wgpu::Origin3d {
                x: width,
                y: 0,
                z: 0,
            },
            wgpu::Extent3d {
                width: 1,
                height,
                depth_or_array_layers: 1,
            },
        );
    }
    if texture.height() > height {
        repeat(
            wgpu::Origin3d {
                x: 0,
                y: height - 1,
                z: 0,
            },
            wgpu::Origin3d {
                x: 0,
                y: height,
                z: 0,
            },
            wgpu::Extent3d {
                width: texture.width(),
                height: 1,
                depth_or_array_layers: 1,
            },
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
    fn a_bgra8_target_bakes_its_vectors_in_its_own_format_and_draws_what_rgba8_draws() {
        use super::VectorTextures;
        use crate::render::gpu::{SharedGpu, read_texture, readback_target};
        use crate::render::raster::Raster;

        const BGRA: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8Unorm;
        let gpu = SharedGpu::private();
        let mut rgba = Headless::on(Arc::clone(&gpu));
        let mut bgra = Raster::new(&gpu, BGRA);
        let mut vectors = VectorTextures::default();
        let (target, view) = readback_target(&gpu.device, (800, 600), BGRA, "bgra8 vector target");
        let built = gpu.raster.built_renderers();

        let striped = r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64">
              <rect width="64" height="64" fill="#0000ff"/>
              <rect x="63" width="1" height="64" fill="#ff0000"/></svg>"##;
        let (mut doc, nodes) = page(&[("app:///striped.svg", striped)]);
        doc.dom
            .set_inline_style(nodes[0], "transform: translateX(0.5px)");
        let frame = doc.dom.commit();
        let compose = |vectors: &[Option<Texture>]| {
            let mut scene = DisplayList::new();
            frame.compose_into(&mut scene, &[], &[], vectors, &|_| None, None);
            scene
        };
        let baked = rgba.prepare_vectors(&frame).expect("bake").to_vec();
        let expected = rgba
            .render(&compose(&baked), 800, 600, Color::WHITE)
            .expect("render the Rgba8Unorm frame");
        let baked = vectors
            .prepare(&frame, &mut bgra, &gpu)
            .expect("bake")
            .to_vec();
        bgra.render_to_texture(&compose(&baked), &view, 800, 600, Color::WHITE)
            .expect("render the Bgra8Unorm frame");
        let drawn = read_texture(&gpu, &target, 800, 600).expect("read back");
        assert!(drawn == expected, "the Bgra8Unorm frame differs");
        assert_eq!(
            gpu.raster.built_renderers(),
            built,
            "its bake built no renderer of another format"
        );
    }
}
