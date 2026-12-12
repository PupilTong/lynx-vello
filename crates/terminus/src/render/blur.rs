#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "device-pixel counts, kernel weights and uniform-block offsets convert between \
              u32/u64/usize and f32/f64 throughout; every value is bounded by \
              MAX_FILTER_DIMENSION, MAX_TAPS, MAX_LEVELS or PARAMS_SIZE"
)]

//! The offscreen pass behind CSS `filter: blur()` and `backdrop-filter`.
//!
//! A commit records each of them as a [`crate::paint::compose::FilterGroup`] — σ in device
//! px, the device rect to bake, and the program ops that make up what is
//! baked. Nothing in that record is a GPU resource, so the commit stays
//! device-free and the frame stays `Send + Sync`. [`FilterTextures`] is
//! where the device side lives: one per [`Raster`], owned beside it, and
//! asked once per rendered frame for the table of baked textures the compose
//! program indexes by entry.
//!
//! The two differ in four places and nowhere else. A `filter: blur()`
//! group's rect carries a 3σ transparent margin and its sampler is
//! clamp-to-edge, so what the kernel reads past the content is the
//! transparent black filter-effects-1 specifies. A `backdrop-filter` entry's
//! rect is exactly the element's transformed border box — the spec's crop,
//! with no margin because the property enlarges no ink overflow — and its
//! sampler is `MirrorRepeat`, so what the kernel reads past the crop is the
//! backdrop reflected back in (user ruling, 2026-09-19; it is also what
//! Chromium does). A backdrop's σ may be zero, because a colour-only
//! list still has to produce its isolated copy of the backdrop. And a
//! backdrop whose Backdrop Root is the document's root element
//! ([`crate::paint::compose::FilterGroup::reads_canvas`]) bakes over the **canvas colour**
//! rather than over transparent black: filter-effects-2's Backdrop Root
//! Image of the root holds the canvas under everything the page painted,
//! and the canvas is the base colour of the composite render, which no op in
//! the entry's range draws. Baked without it, the texture is transparent
//! wherever the page painted nothing and translucent wherever the blur
//! spreads painted content toward such a place, and drawn source-over it
//! leaves the unfiltered pixels showing there. A backdrop inside any other
//! Backdrop Root keeps the transparent base, because that group's own pixels
//! start empty.
//!
//! # One pre-step, cached
//!
//! [`FilterTextures::prepare`] is the whole of it, and it is skipped
//! altogether for a frame with no filter entry — which is every frame of a
//! page that neither blurs nor filters a backdrop. Its cache is keyed on the
//! commit id and on the canvas colour the bakes were taken over, which a
//! target clears to for its whole life, and each entry re-bakes on its own
//! two conditional readings:
//!
//! - the painter's **scroll generation**, when some op in the entry's range and the entry's own
//!   space differ in their innermost scroll or sticky node — a node on one path and not the other.
//!   A blurred scroller's *content* moves under the blur, and a backdrop inside a scroller moves
//!   over what was painted outside it. A blurred box inside a scroller re-bakes nothing: its range
//!   is its own content, and the scroller's clip is one of the output clips the walker pushes
//!   outside the group, so a scroll moves the texture under a still clip.
//! - the **timeline reading**, when a curve moves or fades some op in the range relative to the
//!   entry ([`crate::paint::compose::FilterGroup::samples_animations`]). A backdrop's range is a
//!   *prefix of the frame*, so anything animating in front of the Backdrop Root is behind the
//!   element, and the element's own transform curve moves it over that prefix; a `filter: blur()`
//!   group holds content its own curves move or fade inside it. Its element's own curves change no
//!   baked pixel: a transform moves the texture across the ancestors' clips outside the range, and
//!   an opacity-only curve applies where the texture is drawn.
//!
//! An entry whose range holds a `PushBackdrop` takes on that backdrop's two
//! conditions when the commit records it. Scanning the range's ops alone
//! does not give that, because a backdrop's range lies *before* its op: an
//! element with both properties draws its backdrop inside its own blur
//! group, in the group's own space, and a child's backdrop range opens with
//! its root's backdrop op. A nested `PushFilter` needs nothing of the kind,
//! since its ops lie inside the enclosing range and are scanned there. So
//! re-baking an entry always re-bakes every entry that draws its texture,
//! after it: the bake order is increasing range end, and a drawn entry's
//! range ends before the drawing one's does.
//!
//! **The commit id identifies a commit of *one* document.** Commit ids restart at
//! one per document, so a consumer pointing this renderer at a second
//! document has to call [`FilterTextures::forget`] first — the same
//! obligation, for the same reason, that it already has for its own compose
//! key.
//!
//! # The pass chain
//!
//! Per entry, in this order:
//!
//! 1. **Bake.** The entry's ops replay into a scratch [`DisplayList`] with the entry's own space
//!    factored out (see [`crate::visual::CommittedFrame::bake_filter`]) and render through the
//!    [`Raster`] into a target of its [`Raster::TARGET_USAGE`] over `Color::TRANSPARENT`, or over
//!    the canvas colour for an entry that [reads the
//!    canvas](crate::paint::compose::FilterGroup::reads_canvas).
//! 2. **Copy.** The bake target to full-res level 0, texel for texel. The rasterizer writes
//!    premultiplied colour ([`Raster::OUTPUT_ALPHA`]), so the whole chain works premultiplied,
//!    which is what keeps the colour of fully transparent pixels out of their neighbours (filtered
//!    unpremultiplied, a white square on white gets a dark halo). The copy frees the bake target
//!    for the undecimated horizontal half-pass to write into.
//! 3. **Decimate.** While the remaining variance exceeds 4 (σ > 2), take a 2× box downsample and
//!    account for it: `V = (V − 0.917) / 4`. The 0.917 is the variance the resample pair itself
//!    contributes in source px² — 0.25 for the box downsample plus 0.667 for the bilinear tent that
//!    brings it back up.
//! 4. **Blur.** One separable gaussian at `σ_k` = √V ≤ 2, radius `ceil(3σ_k)` ≤ 6, horizontal then
//!    vertical, each half-pass ≤ 7 texture fetches thanks to the linear-sampling pair trick. The
//!    horizontal pass writes into the deepest level's `pong`, or — with no decimation, where the
//!    bake target has already been consumed — straight back into the bake target.
//! 5. **Interpolate back.** 2× bilinear upsamples to level 0. The last one writes the output
//!    texture.
//!
//! At σ = 0 — only reachable for a colour-only `backdrop-filter` — steps 3
//! to 5 are skipped and the copy writes the output directly, so the
//! entry still gets the isolated copy of its backdrop that its blend passes
//! and its element's own group effects compose against.
//!
//! The output is bound under a stable [`Texture`] id through
//! [`Raster::bind_texture`], holding premultiplied colour. The rasterizer
//! samples the bound texture in place as an external texture, so a re-bake
//! into it is what the next render draws, with nothing to bind again.
//!
//! # Budget
//!
//! Filter memory is page-complexity-linear, so it is capped:
//! [`MAX_FILTER_DIMENSION`] per texture side and [`MAX_FILTER_AREA`] summed
//! over a frame's entries, consumed in program order. An entry past the cap
//! gets no texture, and the compose program's documented fallback takes
//! over: a `filter: blur()` group's ops replay raw and that group renders
//! **unblurred** rather than not at all, and a `backdrop-filter` element
//! draws no backdrop of its own, leaving the **unfiltered** backdrop it
//! already sits on showing. A projective plane ([`crate::paint::plane`]) is
//! scheduled with them: its bake is the same partial replay, at the plane's
//! own scale, and the pass after it is [`super::warp`] instead of the chain
//! below, so it costs its bake and its output texture, and a plane whose range
//! holds a sticky or anchored node or a scroll node that can move
//! (`PlaneWarp::inner_motion`) is never admitted. A scroll node fixed at zero
//! is admitted and still keys the re-bake on the scroll generation. One
//! admitted blur group costs three RGBA8 textures of its own area — the
//! bake target, the full-res level 0, and the output — plus, when it
//! decimates, the under-⅓-area pyramid and one plane at the deepest level; see
//! `Bank`. At four bytes a pixel and at most four full-res planes' worth per
//! group, the cap therefore bounds a frame's whole filter memory at about
//! 256 MiB — a number only a pathological page approaches.

use euclid::default::Vector2D;

use super::gpu::{GpuError, SharedGpu};
use super::raster::Raster;
use crate::paint::display_list::{DisplayList, ImageRef, Texture};
use crate::peniko::Color;
use crate::visual::{CommittedFrame, ScrollSlot};

pub(crate) const MAX_FILTER_DIMENSION: u32 = SharedGpu::LIMITS.max_texture_dimension_2d;

pub const MAX_FILTER_AREA: u64 = (MAX_FILTER_DIMENSION as u64 * MAX_FILTER_DIMENSION as u64) / 4;

const RESAMPLE_VARIANCE: f64 = 0.917;

const DECIMATE_ABOVE: f64 = 4.0;

const MAX_LEVELS: u32 = 12;

const MAX_TAPS: usize = 4;

const INITIAL_UNIFORM_SLOTS: usize = 16;

fn aligned_uniform_stride(min_alignment: u32) -> u32 {
    let align = min_alignment.max(4);
    (PARAMS_SIZE as u32).div_ceil(align) * align
}

#[derive(Debug, Clone, Copy, Default)]
struct Params {
    texel: [f32; 2],
    axis: [f32; 2],
    ratio: f32,
    taps: u32,
    tap: [[f32; 2]; MAX_TAPS],
}

const PARAMS_SIZE: u64 = 96;

impl Params {
    fn plain(width: u32, height: u32) -> Self {
        Self {
            texel: [1.0 / width as f32, 1.0 / height as f32],
            axis: [0.0, 0.0],
            ratio: 1.0,
            taps: 1,
            tap: [[0.0, 1.0], [0.0; 2], [0.0; 2], [0.0; 2]],
        }
    }

    fn with_ratio(mut self, ratio: f32) -> Self {
        self.ratio = ratio;
        self
    }

    fn with_kernel(mut self, kernel: &Kernel, vertical: bool) -> Self {
        self.axis = if vertical {
            [0.0, self.texel[1]]
        } else {
            [self.texel[0], 0.0]
        };
        self.taps = kernel.count;
        self.tap = kernel.tap;
        self
    }

    fn bytes(&self) -> [u8; PARAMS_SIZE as usize] {
        fn put(out: &mut [u8; PARAMS_SIZE as usize], offset: usize, value: f32) {
            out[offset..offset + 4].copy_from_slice(&value.to_ne_bytes());
        }
        let mut out = [0_u8; PARAMS_SIZE as usize];
        put(&mut out, 0, self.texel[0]);
        put(&mut out, 4, self.texel[1]);
        put(&mut out, 8, self.axis[0]);
        put(&mut out, 12, self.axis[1]);
        put(&mut out, 16, self.ratio);
        out[20..24].copy_from_slice(&self.taps.to_ne_bytes());
        for (index, [offset, weight]) in self.tap.iter().enumerate() {
            put(&mut out, 32 + index * 16, *offset);
            put(&mut out, 36 + index * 16, *weight);
        }
        out
    }
}

#[derive(Debug, Clone, Copy)]
struct Kernel {
    count: u32,
    tap: [[f32; 2]; MAX_TAPS],
}

fn kernel(sigma: f64) -> Kernel {
    let mut tap = [[0.0_f32; 2]; MAX_TAPS];
    if !(sigma.is_finite() && sigma > 0.0) {
        tap[0] = [0.0, 1.0];
        return Kernel { count: 1, tap };
    }
    let radius = ((3.0 * sigma).ceil() as u32).clamp(0, 2 * (MAX_TAPS as u32 - 1)) as usize;
    let mut weights = [0.0_f64; 13];
    let denominator = 2.0 * sigma * sigma;
    for (index, weight) in weights.iter_mut().enumerate().take(radius + 1) {
        let offset = index as f64;
        *weight = (-(offset * offset) / denominator).exp();
    }
    let mut total = weights[0];
    let mut count = 1_u32;
    let mut pairs = [[0.0_f64; 2]; MAX_TAPS];
    let mut index = 1_usize;
    while index <= radius {
        let (first, second) = (
            weights[index],
            weights.get(index + 1).copied().unwrap_or(0.0),
        );
        let combined = first + second;
        if combined <= 0.0 {
            break;
        }
        let offset = (first * index as f64 + second * (index + 1) as f64) / combined;
        pairs[count as usize] = [offset, combined];
        total += 2.0 * combined;
        count += 1;
        index += 2;
    }
    tap[0] = [0.0, (weights[0] / total) as f32];
    for slot in 1..count as usize {
        tap[slot] = [pairs[slot][0] as f32, (pairs[slot][1] / total) as f32];
    }
    Kernel { count, tap }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Decimation {
    levels: u32,
    sigma: f64,
}

fn decimate(sigma: f64, width: u32, height: u32) -> Decimation {
    let mut variance = sigma * sigma;
    let mut levels = 0;
    let (mut w, mut h) = (width, height);
    while variance > DECIMATE_ABOVE && levels < MAX_LEVELS {
        let next = (variance - RESAMPLE_VARIANCE) / 4.0;
        let (nw, nh) = (w.div_ceil(2), h.div_ceil(2));
        if next <= 0.0 || nw < 2 || nh < 2 {
            break;
        }
        variance = next;
        levels += 1;
        (w, h) = (nw, nh);
    }
    Decimation {
        levels,
        sigma: variance.max(0.0).sqrt(),
    }
}

fn level_size(width: u32, height: u32, level: u32) -> (u32, u32) {
    let (mut w, mut h) = (width.max(1), height.max(1));
    for _ in 0..level {
        (w, h) = (w.div_ceil(2), h.div_ceil(2));
    }
    (w, h)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Copy,
    Resample,
    Gaussian,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlaneRef {
    Target,
    Level(usize),
    Pong,
    Output,
}

#[derive(Debug, Clone, Copy)]
struct PlannedPass {
    stage: Stage,
    source: PlaneRef,
    target: PlaneRef,
    params: Params,
}

#[derive(Default)]
struct UniformLayout {
    stride: u32,
    capacity_slots: usize,
    staging: Vec<u8>,
}

impl UniformLayout {
    fn set_alignment(&mut self, min_alignment: u32) {
        let stride = aligned_uniform_stride(min_alignment);
        if self.stride != stride {
            self.stride = stride;
            self.capacity_slots = 0;
        }
    }

    fn prepare(&mut self, passes: &[PlannedPass]) -> Option<usize> {
        let count = passes.len();
        if count == 0 {
            self.staging.clear();
            return None;
        }
        let stride = self.stride as usize;
        debug_assert!(stride >= PARAMS_SIZE as usize);
        self.staging.resize(count * stride, 0);
        for (index, pass) in passes.iter().enumerate() {
            let start = index * stride;
            self.staging[start..start + PARAMS_SIZE as usize].copy_from_slice(&pass.params.bytes());
        }
        if count > self.capacity_slots {
            let new_slots = count.next_power_of_two().max(INITIAL_UNIFORM_SLOTS);
            self.capacity_slots = new_slots;
            Some(new_slots)
        } else {
            None
        }
    }

    fn reset(&mut self) {
        self.capacity_slots = 0;
        self.staging.clear();
    }
}

#[derive(Default)]
struct DynamicUniforms {
    layout: UniformLayout,
    gpu: Option<(wgpu::Buffer, wgpu::BindGroup)>,
}

impl DynamicUniforms {
    fn upload(
        &mut self,
        gpu: &SharedGpu,
        params_layout: &wgpu::BindGroupLayout,
        passes: &[PlannedPass],
    ) -> Option<(&wgpu::BindGroup, u32)> {
        if passes.is_empty() {
            return None;
        }
        self.layout
            .set_alignment(gpu.device.limits().min_uniform_buffer_offset_alignment);
        let grown = self.layout.prepare(passes);
        if grown.is_some() || self.gpu.is_none() {
            let slots = grown.unwrap_or_else(|| {
                let needed = passes.len().next_power_of_two().max(INITIAL_UNIFORM_SLOTS);
                self.layout.capacity_slots = needed;
                needed
            });
            let buffer = gpu.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("dom filter params"),
                size: slots as u64 * u64::from(self.layout.stride),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let bind_group = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("dom filter params"),
                layout: params_layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &buffer,
                        offset: 0,
                        size: std::num::NonZeroU64::new(PARAMS_SIZE),
                    }),
                }],
            });
            self.gpu = Some((buffer, bind_group));
        }
        let (buffer, bind_group) = self
            .gpu
            .as_ref()
            .expect("the dynamic uniform buffer was just ensured");
        gpu.queue.write_buffer(buffer, 0, &self.layout.staging);
        Some((bind_group, self.layout.stride))
    }

    fn release(&mut self) {
        self.gpu = None;
        self.layout.reset();
    }
}

struct Plane {
    width: u32,
    height: u32,
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    bind_groups: [Option<wgpu::BindGroup>; 2],
}

pub(super) fn rgba8_texture(
    device: &wgpu::Device,
    label: &str,
    (width, height): (u32, u32),
    usage: wgpu::TextureUsages,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: width.max(1),
            height: height.max(1),
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage,
        view_formats: &[],
    })
}

impl Plane {
    fn new(
        device: &wgpu::Device,
        label: &str,
        width: u32,
        height: u32,
        usage: wgpu::TextureUsages,
    ) -> Self {
        let texture = rgba8_texture(device, label, (width, height), usage);
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        Self {
            width: width.max(1),
            height: height.max(1),
            texture,
            view,
            bind_groups: [None, None],
        }
    }

    fn ensure_bind_group(&mut self, device: &wgpu::Device, pipelines: &Pipelines, mirror: bool) {
        let slot = &mut self.bind_groups[usize::from(mirror)];
        if slot.is_none() {
            *slot = Some(pipelines.create_source_bind_group(device, &self.view, mirror));
        }
    }

    fn bind_group(&self, mirror: bool) -> &wgpu::BindGroup {
        self.bind_groups[usize::from(mirror)]
            .as_ref()
            .expect("the source bind group was ensured before recording passes")
    }
}

struct Bank {
    width: u32,
    height: u32,
    target: Option<Plane>,
    levels: Vec<Plane>,
    pong: Option<Plane>,
    output: Plane,
    handle: Texture,
}

pub(super) const BAKE_USAGE: wgpu::TextureUsages = Raster::TARGET_USAGE
    .union(wgpu::TextureUsages::TEXTURE_BINDING)
    .union(wgpu::TextureUsages::RENDER_ATTACHMENT);
const LEVEL_USAGE: wgpu::TextureUsages =
    wgpu::TextureUsages::RENDER_ATTACHMENT.union(wgpu::TextureUsages::TEXTURE_BINDING);
pub(super) const OUTPUT_USAGE: wgpu::TextureUsages = wgpu::TextureUsages::RENDER_ATTACHMENT
    .union(wgpu::TextureUsages::TEXTURE_BINDING)
    .union(Raster::BOUND_USAGE);

impl Bank {
    fn new(raster: &mut Raster, device: &wgpu::Device, width: u32, height: u32) -> Self {
        let target = Plane::new(device, "dom filter bake", width, height, BAKE_USAGE);
        let output = Plane::new(device, "dom filter output", width, height, OUTPUT_USAGE);
        let handle = Texture::new(output.width, output.height, output.width, output.height);
        raster.bind_texture(&handle, Some(output.texture.clone()));
        Self {
            width: output.width,
            height: output.height,
            target: Some(target),
            levels: Vec::new(),
            pong: None,
            output,
            handle,
        }
    }

    fn ensure_target(&mut self, device: &wgpu::Device) -> &wgpu::TextureView {
        let target = self.target.get_or_insert_with(|| {
            Plane::new(
                device,
                "dom filter bake",
                self.width,
                self.height,
                BAKE_USAGE,
            )
        });
        &target.view
    }

    fn ensure_levels(&mut self, device: &wgpu::Device, deepest: u32) {
        let wanted = deepest as usize + 1;
        while self.levels.len() < wanted {
            let level = self.levels.len() as u32;
            let (w, h) = level_size(self.width, self.height, level);
            self.levels
                .push(Plane::new(device, "dom filter level", w, h, LEVEL_USAGE));
        }
    }

    fn ensure_pong(&mut self, device: &wgpu::Device, width: u32, height: u32) {
        if self
            .pong
            .as_ref()
            .is_some_and(|plane| plane.width == width && plane.height == height)
        {
            return;
        }
        self.pong = Some(Plane::new(
            device,
            "dom filter pong",
            width,
            height,
            LEVEL_USAGE,
        ));
    }

    fn plane(&self, plane: PlaneRef) -> &Plane {
        match plane {
            PlaneRef::Target => self
                .target
                .as_ref()
                .expect("the bake target plane was ensured before running the chain"),
            PlaneRef::Level(index) => &self.levels[index],
            PlaneRef::Pong => self
                .pong
                .as_ref()
                .expect("the pong plane was ensured before running the chain"),
            PlaneRef::Output => &self.output,
        }
    }

    fn plane_mut(&mut self, plane: PlaneRef) -> &mut Plane {
        match plane {
            PlaneRef::Target => self
                .target
                .as_mut()
                .expect("the bake target plane was ensured before running the chain"),
            PlaneRef::Level(index) => &mut self.levels[index],
            PlaneRef::Pong => self
                .pong
                .as_mut()
                .expect("the pong plane was ensured before running the chain"),
            PlaneRef::Output => &mut self.output,
        }
    }

    fn release_scratch(&mut self) {
        self.target = None;
        self.levels.clear();
        self.pong = None;
    }
}

struct Pipelines {
    source_layout: wgpu::BindGroupLayout,
    params_layout: wgpu::BindGroupLayout,
    copy: wgpu::RenderPipeline,
    resample: wgpu::RenderPipeline,
    gaussian: wgpu::RenderPipeline,
    clamp: wgpu::Sampler,
    mirror: wgpu::Sampler,
}

impl Pipelines {
    fn new(device: &wgpu::Device) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("dom filter blur"),
            source: wgpu::ShaderSource::Wgsl(include_str!("blur.wgsl").into()),
        });
        let source_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("dom filter source"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let params_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("dom filter params"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: true,
                    min_binding_size: std::num::NonZeroU64::new(PARAMS_SIZE),
                },
                count: None,
            }],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("dom filter blur"),
            bind_group_layouts: &[Some(&source_layout), Some(&params_layout)],
            immediate_size: 0,
        });
        let build = |label: &str, entry: &str| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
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
                    entry_point: Some(entry),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: wgpu::TextureFormat::Rgba8Unorm,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        let copy = build("dom filter copy", "fs_copy");
        let resample = build("dom filter resample", "fs_resample");
        let gaussian = build("dom filter gaussian", "fs_gaussian");
        let sampler = |label: &str, mode: wgpu::AddressMode| {
            device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some(label),
                address_mode_u: mode,
                address_mode_v: mode,
                address_mode_w: mode,
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                mipmap_filter: wgpu::MipmapFilterMode::Nearest,
                ..wgpu::SamplerDescriptor::default()
            })
        };
        Self {
            source_layout,
            params_layout,
            copy,
            resample,
            gaussian,
            clamp: sampler("dom filter clamp", wgpu::AddressMode::ClampToEdge),
            mirror: sampler("dom filter mirror", wgpu::AddressMode::MirrorRepeat),
        }
    }

    fn pipeline(&self, stage: Stage) -> &wgpu::RenderPipeline {
        match stage {
            Stage::Copy => &self.copy,
            Stage::Resample => &self.resample,
            Stage::Gaussian => &self.gaussian,
        }
    }

    fn sampler(&self, mirror: bool) -> &wgpu::Sampler {
        if mirror { &self.mirror } else { &self.clamp }
    }

    fn create_source_bind_group(
        &self,
        device: &wgpu::Device,
        view: &wgpu::TextureView,
        mirror: bool,
    ) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("dom filter source"),
            layout: &self.source_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(self.sampler(mirror)),
                },
            ],
        })
    }
}

struct ChainContext<'a> {
    gpu: &'a SharedGpu,
    pipelines: &'a Pipelines,
    uniforms: &'a mut DynamicUniforms,
    planned: &'a mut Vec<PlannedPass>,
}

fn submit_chain(ctx: &mut ChainContext<'_>, bank: &mut Bank, plan: &Decimation, mirror: bool) {
    let ChainContext {
        gpu,
        pipelines,
        uniforms,
        planned,
    } = ctx;
    plan_chain(bank.width, bank.height, plan, planned);
    for pass in planned.iter() {
        bank.plane_mut(pass.source)
            .ensure_bind_group(&gpu.device, pipelines, mirror);
    }
    let Some((uniform_bg, stride)) = uniforms.upload(gpu, &pipelines.params_layout, planned) else {
        return;
    };
    let mut encoder = gpu
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("dom filter blur"),
        });
    for (index, pass_plan) in planned.iter().enumerate() {
        let source_bg = bank.plane(pass_plan.source).bind_group(mirror);
        let target_view = &bank.plane(pass_plan.target).view;
        let offset = (index as u32) * stride;
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("dom filter pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target_view,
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
        pass.set_pipeline(pipelines.pipeline(pass_plan.stage));
        pass.set_bind_group(0, source_bg, &[]);
        pass.set_bind_group(1, uniform_bg, &[offset]);
        pass.draw(0..3, 0..1);
    }
    gpu.submit([encoder.finish()]);
}

enum Baked {
    Blur(Box<Bank>),
    Warp(Box<super::warp::Bank>),
}

impl Baked {
    fn handle(&self) -> &Texture {
        match self {
            Self::Blur(bank) => &bank.handle,
            Self::Warp(bank) => &bank.handle,
        }
    }

    fn release_scratch(&mut self) {
        match self {
            Self::Blur(bank) => bank.release_scratch(),
            Self::Warp(bank) => bank.release_scratch(),
        }
    }
}

#[derive(Default)]
pub(crate) struct FilterTextures {
    pipelines: Option<Pipelines>,
    warp: Option<super::warp::Warp>,
    banks: Vec<Option<Baked>>,
    uniforms: DynamicUniforms,
    planned: Vec<PlannedPass>,
    bake: DisplayList,
    images: Vec<Option<Texture>>,
    admitted: Vec<bool>,
    order: Vec<u32>,
    commit: Option<u64>,
    canvas: Option<Color>,
    readings: Vec<(u64, u64)>,
    pictures: Vec<u64>,
    pictures_now: Vec<u64>,
    due: Vec<bool>,
}

impl std::fmt::Debug for FilterTextures {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FilterTextures")
            .field("groups", &self.banks.len())
            .field("commit", &self.commit)
            .finish_non_exhaustive()
    }
}

impl FilterTextures {
    #[expect(
        clippy::too_many_arguments,
        reason = "one bake pre-step's full inputs: the rasterizer and its stack, and the frame \
                  with its three compose inputs"
    )]
    pub(crate) fn prepare(
        &mut self,
        raster: &mut Raster,
        gpu: &SharedGpu,
        frame: &CommittedFrame,
        images: &[Option<ImageRef>],
        vectors: &[Option<Texture>],
        offset_of: &dyn Fn(&ScrollSlot) -> Option<Vector2D<f32>>,
        scroll_generation: u64,
        animation_now: Option<f64>,
        canvas: Color,
    ) -> Result<&[Option<Texture>], GpuError> {
        let groups = frame.filter_groups();
        let commit = frame.commit_id();
        self.adopt_canvas(canvas);
        if groups.is_empty() {
            self.clear(raster);
            self.commit = Some(commit);
            return Ok(&self.images);
        }
        let readings = Readings {
            scroll_generation,
            animation_now,
            scroll_curves: frame.composes_scroll_curves(),
        };
        self.pictures_now.clear();
        self.pictures_now
            .extend(groups.iter().map(|group| picture_reading(group, images)));
        if self.mark_due(commit, groups, readings) {
            for ((slot, &due), &admitted) in
                self.banks.iter_mut().zip(&self.due).zip(&self.admitted)
            {
                if !admitted {
                    if let Some(bank) = slot.take() {
                        raster.bind_texture(bank.handle(), None);
                    }
                } else if !due && let Some(bank) = slot.as_mut() {
                    bank.release_scratch();
                }
            }
            if !self.due.contains(&true) {
                return Ok(&self.images);
            }
            for (image, &due) in self.images.iter_mut().zip(&self.due) {
                if due {
                    *image = None;
                }
            }
        } else {
            while self.banks.len() > groups.len() {
                if let Some(bank) = self.banks.pop().flatten() {
                    raster.bind_texture(bank.handle(), None);
                }
            }
            self.banks.resize_with(groups.len(), || None);
            self.images.clear();
            self.images.resize(groups.len(), None);
            self.plan(groups);
            for (slot, &admitted) in self.banks.iter_mut().zip(&self.admitted) {
                if !admitted && let Some(bank) = slot.take() {
                    raster.bind_texture(bank.handle(), None);
                }
            }
        }
        self.commit = None;
        self.readings.clear();
        self.readings
            .extend(groups.iter().map(|group| reading(group, readings)));
        self.pictures.clone_from(&self.pictures_now);
        self.bake_all(
            raster,
            gpu,
            frame,
            images,
            vectors,
            offset_of,
            animation_now,
            canvas,
        )?;
        self.commit = Some(commit);
        Ok(&self.images)
    }

    pub(crate) fn forget(&mut self) {
        self.commit = None;
    }

    fn clear(&mut self, raster: &mut Raster) {
        for bank in self.banks.drain(..).flatten() {
            raster.bind_texture(bank.handle(), None);
        }
        self.images.clear();
        self.admitted.clear();
        self.order.clear();
        self.readings.clear();
        self.pictures.clear();
        self.pictures_now.clear();
        self.due.clear();
        self.commit = None;
        self.uniforms.release();
    }

    fn adopt_canvas(&mut self, canvas: Color) {
        if self.canvas != Some(canvas) {
            self.canvas = Some(canvas);
            self.forget();
        }
    }

    fn mark_due(
        &mut self,
        commit: u64,
        groups: &[crate::paint::compose::FilterGroup],
        readings: Readings,
    ) -> bool {
        let cached = self.commit == Some(commit)
            && self.images.len() == groups.len()
            && self.readings.len() == groups.len();
        self.due.clear();
        if cached {
            let picture =
                |pictures: &[u64], index: usize| pictures.get(index).copied().unwrap_or(0);
            self.due
                .extend(groups.iter().zip(&self.readings).enumerate().map(
                    |(index, (group, &taken))| {
                        reading(group, readings) != taken
                            || picture(&self.pictures_now, index) != picture(&self.pictures, index)
                    },
                ));
        } else {
            self.due.resize(groups.len(), true);
        }
        cached
    }

    fn plan(&mut self, groups: &[crate::paint::compose::FilterGroup]) {
        let mut budget = MAX_FILTER_AREA;
        self.admitted.clear();
        for group in groups {
            let output = group.size();
            let (sides, area) = match group.plane() {
                Some(plane) => {
                    let bake = plane.bake_size();
                    (
                        !plane.inner_motion && fits_sides(bake) && fits_sides(output),
                        area(bake) + area(output),
                    )
                }
                None => (fits_sides(output), area(output)),
            };
            let fits = sides && area <= budget;
            if fits {
                budget -= area;
            }
            self.admitted.push(fits);
        }
        self.order.clear();
        self.order.extend(
            (0..groups.len())
                .map(|index| u32::try_from(index).expect("a frame cannot hold 2^32 filters")),
        );
        self.order
            .sort_unstable_by_key(|&index| groups[index as usize].ops.end);
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one bake pre-step's full inputs; see `prepare`"
    )]
    fn bake_all(
        &mut self,
        raster: &mut Raster,
        gpu: &SharedGpu,
        frame: &CommittedFrame,
        images: &[Option<ImageRef>],
        vectors: &[Option<Texture>],
        offset_of: &dyn Fn(&ScrollSlot) -> Option<Vector2D<f32>>,
        animation_now: Option<f64>,
        canvas: Color,
    ) -> Result<(), GpuError> {
        let device = &gpu.device;
        let Self {
            pipelines,
            warp,
            banks,
            uniforms,
            planned,
            bake,
            images: filtered,
            admitted,
            order,
            due,
            ..
        } = self;
        let groups = frame.filter_groups();
        for &index in order.iter() {
            let index = index as usize;
            if !(admitted[index] && due[index]) {
                continue;
            }
            let group = &groups[index];
            if let Some(plane) = group.plane() {
                bake.reset();
                frame.bake_filter(
                    index,
                    bake,
                    images,
                    filtered,
                    vectors,
                    offset_of,
                    animation_now,
                );
                let warp = warp.get_or_insert_with(|| super::warp::Warp::new(device));
                let size = plane.bake_size();
                let bank = ensure_warp_bank(&mut banks[index], raster, device, size, group.size());
                raster.render_to_texture(
                    bake,
                    bank.bake_view(device),
                    size.0,
                    size.1,
                    Color::TRANSPARENT,
                )?;
                if let Some(matrix) = plane.warp(group.rect) {
                    warp.run(gpu, bank, &matrix);
                    filtered[index] = Some(bank.handle);
                }
                continue;
            }
            let pipelines = pipelines.get_or_insert_with(|| Pipelines::new(device));
            let (width, height) = group.size();
            let bank = ensure_bank(&mut banks[index], raster, device, width, height);

            bake.reset();
            frame.bake_filter(
                index,
                bake,
                images,
                filtered,
                vectors,
                offset_of,
                animation_now,
            );
            let base = if group.reads_canvas() {
                canvas
            } else {
                Color::TRANSPARENT
            };
            let target_view = bank.ensure_target(device);
            raster.render_to_texture(bake, target_view, width, height, base)?;

            let plan = decimate(f64::from(group.sigma), width, height);
            if plan.levels == 0 && plan.sigma <= 0.0 {
                bank.levels.clear();
                bank.pong = None;
            } else if plan.levels == 0 {
                bank.ensure_levels(device, 0);
                bank.levels.truncate(1);
                bank.pong = None;
            } else {
                bank.ensure_levels(device, plan.levels);
                bank.levels.truncate(plan.levels as usize + 1);
                let (deep_w, deep_h) = level_size(width, height, plan.levels);
                bank.ensure_pong(device, deep_w, deep_h);
            }

            submit_chain(
                &mut ChainContext {
                    gpu,
                    pipelines,
                    uniforms,
                    planned,
                },
                bank,
                &plan,
                group.is_backdrop(),
            );

            filtered[index] = Some(bank.handle);
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct Readings {
    scroll_generation: u64,
    animation_now: Option<f64>,
    scroll_curves: bool,
}

fn reading(group: &crate::paint::compose::FilterGroup, readings: Readings) -> (u64, u64) {
    let animates = group.samples_animations();
    let generation = if group.inner_chains || (animates && readings.scroll_curves) {
        readings.scroll_generation
    } else {
        0
    };
    let instant = if animates {
        readings.animation_now.map_or(0, f64::to_bits)
    } else {
        0
    };
    (generation, instant)
}

fn picture_reading(group: &crate::paint::compose::FilterGroup, images: &[Option<ImageRef>]) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let range = group.pictures.start as usize..group.pictures.end as usize;
    let Some(drawn) = images.get(range) else {
        return 0;
    };
    if drawn.is_empty() {
        return 0;
    }
    let mut hasher = rustc_hash::FxHasher::default();
    for image in drawn {
        image
            .as_ref()
            .map(|image| (image.picture, image.descriptor))
            .hash(&mut hasher);
    }
    hasher.finish() | 1
}

fn plan_chain(width: u32, height: u32, plan: &Decimation, out: &mut Vec<PlannedPass>) {
    out.clear();
    let width = width.max(1);
    let height = height.max(1);
    if plan.levels == 0 && plan.sigma <= 0.0 {
        out.push(PlannedPass {
            stage: Stage::Copy,
            source: PlaneRef::Target,
            target: PlaneRef::Output,
            params: Params::plain(width, height),
        });
        return;
    }
    out.push(PlannedPass {
        stage: Stage::Copy,
        source: PlaneRef::Target,
        target: PlaneRef::Level(0),
        params: Params::plain(width, height),
    });
    let mut source_size = (width, height);
    for level in 1..=plan.levels as usize {
        out.push(PlannedPass {
            stage: Stage::Resample,
            source: PlaneRef::Level(level - 1),
            target: PlaneRef::Level(level),
            params: Params::plain(source_size.0, source_size.1).with_ratio(2.0),
        });
        source_size = (source_size.0.div_ceil(2), source_size.1.div_ceil(2));
    }
    let deepest = plan.levels as usize;
    let kernel = kernel(plan.sigma);
    let (pong, vertical_target) = if plan.levels == 0 {
        (PlaneRef::Target, PlaneRef::Output)
    } else {
        (PlaneRef::Pong, PlaneRef::Level(deepest))
    };
    out.push(PlannedPass {
        stage: Stage::Gaussian,
        source: PlaneRef::Level(deepest),
        target: pong,
        params: Params::plain(source_size.0, source_size.1).with_kernel(&kernel, false),
    });
    out.push(PlannedPass {
        stage: Stage::Gaussian,
        source: pong,
        target: vertical_target,
        params: Params::plain(source_size.0, source_size.1).with_kernel(&kernel, true),
    });
    let mut current_size = source_size;
    for level in (1..=deepest).rev() {
        let target = if level == 1 {
            PlaneRef::Output
        } else {
            PlaneRef::Level(level - 1)
        };
        out.push(PlannedPass {
            stage: Stage::Resample,
            source: PlaneRef::Level(level),
            target,
            params: Params::plain(current_size.0, current_size.1).with_ratio(0.5),
        });
        current_size = level_size(width, height, (level - 1) as u32);
    }
}

fn fits_sides((width, height): (u32, u32)) -> bool {
    width > 0 && height > 0 && width <= MAX_FILTER_DIMENSION && height <= MAX_FILTER_DIMENSION
}

fn area((width, height): (u32, u32)) -> u64 {
    u64::from(width) * u64::from(height)
}

fn ensure_bank<'bank>(
    slot: &'bank mut Option<Baked>,
    raster: &mut Raster,
    device: &wgpu::Device,
    width: u32,
    height: u32,
) -> &'bank mut Bank {
    if !matches!(slot, Some(Baked::Blur(bank)) if bank.width == width && bank.height == height) {
        if let Some(stale) = slot.take() {
            raster.bind_texture(stale.handle(), None);
        }
        *slot = Some(Baked::Blur(Box::new(Bank::new(
            raster, device, width, height,
        ))));
    }
    let Some(Baked::Blur(bank)) = slot else {
        unreachable!("the blur bank was just ensured");
    };
    bank
}

fn ensure_warp_bank<'bank>(
    slot: &'bank mut Option<Baked>,
    raster: &mut Raster,
    device: &wgpu::Device,
    bake: (u32, u32),
    output: (u32, u32),
) -> &'bank mut super::warp::Bank {
    if !matches!(slot, Some(Baked::Warp(bank)) if bank.fits(bake, output)) {
        if let Some(stale) = slot.take() {
            raster.bind_texture(stale.handle(), None);
        }
        *slot = Some(Baked::Warp(Box::new(super::warp::Bank::new(
            raster, device, bake, output,
        ))));
    }
    let Some(Baked::Warp(bank)) = slot else {
        unreachable!("the warp bank was just ensured");
    };
    bank
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::{
        DECIMATE_ABOVE, FilterTextures, INITIAL_UNIFORM_SLOTS, MAX_FILTER_DIMENSION, MAX_LEVELS,
        MAX_TAPS, PARAMS_SIZE, Params, PlaneRef, PlannedPass, Readings, Stage, UniformLayout,
        aligned_uniform_stride, decimate, kernel, level_size, plan_chain, reading,
    };
    use crate::render::image::ImageDescriptor;

    fn blur_bank<'bank>(slot: Option<&'bank super::Baked>, what: &str) -> &'bank super::Bank {
        match slot {
            Some(super::Baked::Blur(bank)) => bank,
            _ => panic!("{what}"),
        }
    }

    const fn at(scroll_generation: u64, animation_now: Option<f64>) -> Readings {
        Readings {
            scroll_generation,
            animation_now,
            scroll_curves: false,
        }
    }

    #[test]
    fn every_kernel_sums_to_one() {
        for sigma in [0.1_f64, 0.5, 1.0, 1.75, 2.0, 3.0, 8.0] {
            let kernel = kernel(sigma);
            assert!(
                kernel.count >= 1 && kernel.count as usize <= MAX_TAPS,
                "sigma {sigma} asked for {} taps",
                kernel.count,
            );
            let total: f32 = kernel.tap[0][1]
                + 2.0
                    * kernel.tap[1..kernel.count as usize]
                        .iter()
                        .map(|tap| tap[1])
                        .sum::<f32>();
            assert!(
                (total - 1.0).abs() < 1e-5,
                "sigma {sigma} summed to {total}"
            );
        }
    }

    #[test]
    fn pair_taps_sit_between_their_two_texels() {
        let kernel = kernel(2.0);
        for (index, tap) in kernel.tap[1..kernel.count as usize].iter().enumerate() {
            let first = (2 * index + 1) as f32;
            assert!(
                tap[0] > first && tap[0] < first + 1.0,
                "tap {index} at {} left the [{first}, {}] span",
                tap[0],
                first + 1.0,
            );
        }
    }

    #[test]
    fn decimation_stops_at_a_kernel_sized_sigma() {
        for sigma in [1.0_f64, 2.0, 4.0, 16.0, 64.0, 400.0, 1365.0] {
            let plan = decimate(sigma, 4096, 4096);
            assert!(
                plan.sigma * plan.sigma <= DECIMATE_ABOVE + 1e-9,
                "sigma {sigma} left {} at level {}",
                plan.sigma,
                plan.levels,
            );
            let reconstructed = (0..plan.levels).fold(plan.sigma * plan.sigma, |variance, _| {
                variance * 4.0 + super::RESAMPLE_VARIANCE
            });
            assert!(
                (reconstructed.sqrt() - sigma).abs() < 1e-6,
                "sigma {sigma} does not reconstruct from level {}",
                plan.levels,
            );
        }
        assert_eq!(
            decimate(1.0, 64, 64).levels,
            0,
            "a small sigma decimates none"
        );
    }

    #[test]
    fn the_largest_bakeable_sigma_still_reaches_the_kernel() {
        let plan = decimate(1365.0, MAX_FILTER_DIMENSION, MAX_FILTER_DIMENSION);
        assert!(
            plan.levels < MAX_LEVELS,
            "the size floor, not the level ceiling, is what stops this bake \
             (stopped at {})",
            plan.levels,
        );
        assert!(
            plan.sigma <= 2.0,
            "sigma 1365 must decimate to within the kernel's reach, got {}",
            plan.sigma,
        );
    }

    #[test]
    fn a_sliver_stops_decimating_before_it_vanishes() {
        assert_eq!(decimate(400.0, 3, 4096).levels, 1);
        assert_eq!(decimate(400.0, 5, 4096).levels, 2);
        assert_eq!(decimate(400.0, 2, 4096).levels, 0);
        let plan = decimate(400.0, 2, 4096);
        assert!(super::kernel(plan.sigma).count as usize <= MAX_TAPS);
    }

    #[test]
    fn level_sizes_round_up() {
        assert_eq!(level_size(7, 3, 1), (4, 2));
        assert_eq!(level_size(7, 3, 2), (2, 1));
        assert_eq!(level_size(7, 3, 0), (7, 3));
    }

    #[test]
    fn a_canvas_change_forgets_the_bakes_and_the_same_canvas_keeps_them() {
        use crate::peniko::Color;

        let mut textures = FilterTextures::default();
        textures.adopt_canvas(Color::WHITE);
        textures.commit = Some(3);
        textures.adopt_canvas(Color::WHITE);
        assert_eq!(textures.commit, Some(3), "the same canvas keeps the cache");
        textures.adopt_canvas(Color::BLACK);
        assert_eq!(textures.commit, None, "another canvas forgets it");
    }

    #[test]
    fn a_zero_sigma_plan_decimates_and_convolves_nothing() {
        let plan = decimate(0.0, 256, 256);
        assert_eq!(plan.levels, 0);
        assert!(plan.sigma <= 0.0, "left {}", plan.sigma);
        assert!(
            !(plan.levels == 0 && plan.sigma > 0.0),
            "which is the condition run_chain short-circuits on",
        );
        let smallest = decimate(0.25, 256, 256);
        assert!(smallest.levels == 0 && smallest.sigma > 0.0);
    }

    #[test]
    fn an_entry_reads_only_what_its_pixels_depend_on() {
        use crate::kurbo::{Affine, Rect};
        use crate::paint::compose::{Backdrop, FilterGroup};

        let rect = Rect::new(0.0, 0.0, 8.0, 8.0);
        let entry = |scrolls: bool, animates: bool| {
            let mut entry = FilterGroup::with_backdrop(
                1.0,
                rect,
                None,
                Backdrop {
                    shape: crate::paint::shape::BoxShape::Rect(rect),
                    transform: Affine::IDENTITY,
                    before: Vec::new(),
                    after: Vec::new(),
                    root: crate::paint::compose::BackdropRoot::Document,
                    open_pushes: 0,
                },
            );
            entry.inner_chains = scrolls;
            entry.inner_animations = animates;
            entry
        };

        let plain = FilterGroup::new(1.0, rect, None);
        assert_eq!(
            reading(&plain, at(9, Some(2.5))),
            reading(&plain, at(400, Some(77.0))),
            "a lone blur group depends on neither reading",
        );
        let scrolling = entry(true, false);
        assert_ne!(
            reading(&scrolling, at(9, None)),
            reading(&scrolling, at(10, None))
        );
        assert_eq!(
            reading(&scrolling, at(9, Some(2.5))),
            reading(&scrolling, at(9, Some(77.0))),
            "but not on the timeline",
        );
        let animating = entry(false, true);
        assert_ne!(
            reading(&animating, at(9, Some(2.5))),
            reading(&animating, at(9, Some(77.0))),
        );
        assert_eq!(
            reading(&animating, at(9, Some(2.5))),
            reading(&animating, at(10, Some(2.5))),
            "but not on the scroll generation",
        );
        let scrolled = |generation| Readings {
            scroll_curves: true,
            ..at(generation, None)
        };
        assert_ne!(
            reading(&animating, scrolled(9)),
            reading(&animating, scrolled(10)),
            "unless a composed curve reads a scroll offset",
        );
        assert_eq!(
            reading(&plain, scrolled(9)),
            reading(&plain, scrolled(10)),
            "which a range no curve moves does not read",
        );
    }

    #[test]
    fn a_plane_with_inner_motion_is_never_admitted_and_pays_for_both_textures() {
        use crate::kurbo::Rect;
        use crate::paint::compose::FilterGroup;
        use crate::paint::plane::PlaneWarp;

        let plane = |inner_motion: bool, side: f64| {
            let mut group = FilterGroup::with_plane(
                Rect::new(0.0, 0.0, side, side),
                None,
                PlaneWarp {
                    map: euclid::default::Transform3D::identity(),
                    fit: None,
                    zoom: 1.0,
                    texels: Rect::new(0.0, 0.0, side, side),
                    inner_motion,
                },
            );
            group.inner_chains = true;
            group
        };
        let mut textures = FilterTextures::default();
        textures.plan(&[plane(true, 64.0), plane(false, 64.0)]);
        assert_eq!(
            textures.admitted,
            [false, true],
            "a scroll node fixed at zero keeps inner_chains and is admitted; a movable one is not",
        );
        let fixed = plane(false, 64.0);
        assert_ne!(
            reading(&fixed, at(9, None)),
            reading(&fixed, at(10, None)),
            "and the admitted one still re-bakes on the scroll generation",
        );

        let half = f64::from(MAX_FILTER_DIMENSION) / 2.0;
        textures.plan(&[FilterGroup::new(1.0, Rect::new(0.0, 0.0, half, half), None)]);
        assert_eq!(textures.admitted, [true], "one texture of this size fits");
        textures.plan(&[plane(false, half)]);
        assert_eq!(
            textures.admitted,
            [false],
            "a plane pays for its bake and its output",
        );
    }

    #[test]
    fn a_sampling_entry_does_not_re_bake_a_still_one() {
        use crate::kurbo::Rect;
        use crate::paint::compose::FilterGroup;

        let rect = Rect::new(0.0, 0.0, 8.0, 8.0);
        let mut sampling = FilterGroup::new(1.0, rect, None);
        sampling.inner_animations = true;
        let groups = [FilterGroup::new(1.0, rect, None), sampling];
        let mut textures = FilterTextures::default();
        assert!(!textures.mark_due(3, &groups, at(0, Some(2.5))));
        assert_eq!(textures.due, [true, true], "a first commit bakes both");
        textures.commit = Some(3);
        textures.images = vec![None; groups.len()];
        textures.readings = groups
            .iter()
            .map(|group| reading(group, at(0, Some(2.5))))
            .collect();
        assert!(textures.mark_due(3, &groups, at(0, Some(2.5))));
        assert_eq!(textures.due, [false, false], "the same instant bakes none");
        assert!(textures.mark_due(3, &groups, at(7, Some(77.0))));
        assert_eq!(
            textures.due,
            [false, true],
            "a tick and a scroll re-bake only the sampling entry"
        );
        assert!(!textures.mark_due(4, &groups, at(0, Some(2.5))));
        assert_eq!(textures.due, [true, true], "and a new commit bakes both");
    }

    #[test]
    fn a_moving_backdrop_re_bakes_the_blur_group_drawing_it() {
        let page = "page { display: flex; position: relative; width: 800px; height: 600px; }
             .list { display: flex; flex-direction: column; overflow: scroll;
                     width: 300px; height: 200px; }
             .row { display: flex; flex-shrink: 0; width: 300px; height: 40px;
                    background-color: navy; }
             .card { display: flex; position: absolute; left: 400px; top: 0px;
                     width: 40px; height: 40px; background-color: navy;
                     animation: slide 1s linear infinite; }
             @keyframes slide { from { transform: translateX(0px); }
                                to { transform: translateX(200px); } }
             .frost { display: flex; position: absolute; left: 20px; top: 20px;
                      width: 600px; height: 100px; filter: blur(2px);
                      backdrop-filter: blur(4px); }";
        for (behind, generation, now) in [("list", 1, 0.25), ("card", 0, 0.5)] {
            let mut doc = crate::test_common::Doc::with_css(page);
            let root = doc.root;
            let moving = doc.el(root, &format!("view.{behind}"));
            if behind == "list" {
                for _ in 0..10 {
                    doc.el(moving, "view.row");
                }
            }
            doc.el(root, "view.frost");
            doc.dom.render();
            doc.dom.advance_animations(0.0);
            doc.dom.advance_animations(0.25);
            doc.dom.render();
            let frame = doc.dom.committed_frame().expect("a frame is committed");
            let groups = frame.filter_groups();
            let [blur, backdrop] = groups else {
                panic!("{behind}: a blur group and a backdrop, got {groups:?}");
            };
            assert!(backdrop.is_backdrop() && !blur.is_backdrop(), "{behind}");
            let expected = (behind == "list", behind == "card");
            let reads = |entry: &crate::paint::compose::FilterGroup| {
                (entry.inner_chains, entry.inner_animations)
            };
            assert_eq!(reads(backdrop), expected, "{behind}: the backdrop");
            assert_eq!(reads(blur), expected, "{behind}: the group drawing it");

            let commit = frame.commit_id();
            let mut textures = FilterTextures::default();
            assert!(!textures.mark_due(commit, groups, at(0, Some(0.25))));
            textures.commit = Some(commit);
            textures.images = vec![None; groups.len()];
            textures.readings = groups
                .iter()
                .map(|group| reading(group, at(0, Some(0.25))))
                .collect();
            assert!(textures.mark_due(commit, groups, at(generation, Some(now))));
            assert_eq!(
                textures.due,
                [true, true],
                "{behind}: the backdrop re-bakes, and so does the group drawing it",
            );
        }
    }

    #[test]
    fn a_backdrop_over_an_off_path_scroll_curve_re_bakes_on_scroll() {
        let mut doc = crate::test_common::Doc::with_css(
            "page { display: flex; position: relative; width: 800px; height: 600px; }
             .card { display: flex; position: absolute; left: 40px; top: 20px;
                     width: 60px; height: 60px; background-color: navy;
                     animation: slide 1s linear both; animation-timeline: --list; }
             @keyframes slide { from { transform: translateX(0px); }
                                to { transform: translateX(200px); } }
             .frost { display: flex; position: absolute; left: 20px; top: 10px;
                      width: 400px; height: 100px; backdrop-filter: blur(4px); }
             .list { display: flex; flex-direction: column; position: absolute;
                     left: 0px; top: 200px; overflow: scroll; width: 300px; height: 200px;
                     scroll-timeline: --list; }
             .row { display: flex; flex-shrink: 0; width: 300px; height: 40px;
                    background-color: teal; }",
        );
        let root = doc.root;
        doc.el(root, "view.card");
        doc.el(root, "view.frost");
        let list = doc.el(root, "view.list");
        for _ in 0..10 {
            doc.el(list, "view.row");
        }
        let frame = doc.dom.commit();
        assert_eq!(frame.animation_slots().len(), 1, "the card exports");
        assert!(frame.composes_scroll_curves() && !frame.has_live_curves());
        let [backdrop] = frame.filter_groups() else {
            panic!("one backdrop, got {:?}", frame.filter_groups());
        };
        assert!(backdrop.samples_animations(), "the card moves in its range");
        assert!(!backdrop.inner_chains, "and nothing rides the list there");

        let groups = frame.filter_groups();
        let commit = frame.commit_id();
        let readings = |scroll_generation| Readings {
            scroll_generation,
            animation_now: None,
            scroll_curves: frame.composes_scroll_curves(),
        };
        let mut textures = FilterTextures::default();
        assert!(!textures.mark_due(commit, groups, readings(0)));
        textures.commit = Some(commit);
        textures.images = vec![None; groups.len()];
        textures.readings = groups
            .iter()
            .map(|group| reading(group, readings(0)))
            .collect();
        assert!(textures.mark_due(commit, groups, readings(0)));
        assert_eq!(textures.due, [false], "an unscrolled frame keeps the bake");
        assert!(textures.mark_due(commit, groups, readings(1)));
        assert_eq!(textures.due, [true], "a scroll re-bakes it");
    }

    #[test]
    fn the_uniform_block_lands_where_wgsl_reads_it() {
        let params = Params::plain(4, 8).with_ratio(2.0);
        let bytes = params.bytes();
        let at = |offset: usize| f32::from_ne_bytes(bytes[offset..offset + 4].try_into().unwrap());
        assert!((at(0) - 0.25).abs() < 1e-7, "texel.x");
        assert!((at(4) - 0.125).abs() < 1e-7, "texel.y");
        assert!((at(16) - 2.0).abs() < 1e-7, "ratio");
        assert_eq!(
            u32::from_ne_bytes(bytes[20..24].try_into().unwrap()),
            1,
            "taps",
        );
        assert!((at(36) - 1.0).abs() < 1e-7, "the centre tap's weight");
    }

    #[test]
    fn a_bake_reads_only_the_pictures_its_range_draws() {
        use crate::paint::compose::FilterGroup;
        use crate::paint::display_list::ImageRef;
        use crate::peniko::{Blob, ImageAlphaType, ImageData, ImageFormat};
        use crate::render::picture::PictureId;

        let image = |texel: u8| ImageData {
            data: Blob::new(std::sync::Arc::new(vec![texel; 4])),
            format: ImageFormat::Rgba8,
            alpha_type: ImageAlphaType::Alpha,
            width: 1,
            height: 1,
        };
        let (first, second, third) = (image(1), image(2), image(3));
        let mut group = FilterGroup::new(1.0, crate::kurbo::Rect::new(0.0, 0.0, 4.0, 4.0), None);
        group.pictures = 1..2;
        let empty = FilterGroup::new(1.0, crate::kurbo::Rect::new(0.0, 0.0, 4.0, 4.0), None);
        let table = [Some(ImageRef::lent(&first)), Some(ImageRef::lent(&second))];
        let taken = super::picture_reading(&group, &table);
        assert_ne!(taken, 0);
        assert_eq!(super::picture_reading(&empty, &table), 0);

        let outside = [Some(ImageRef::lent(&third)), Some(ImageRef::lent(&second))];
        assert_eq!(super::picture_reading(&group, &outside), taken);
        let uploaded = [None, Some(ImageRef::uploaded(ImageDescriptor::of(&second)))];
        assert_eq!(super::picture_reading(&group, &uploaded), taken);

        let replaced = [Some(ImageRef::lent(&first)), Some(ImageRef::lent(&third))];
        assert_ne!(super::picture_reading(&group, &replaced), taken);
        let missing = [Some(ImageRef::lent(&first)), None];
        assert_ne!(super::picture_reading(&group, &missing), taken);

        let picture = PictureId::new();
        let written = |image: &ImageData| {
            [
                None,
                Some(ImageRef::written(picture, ImageDescriptor::of(image))),
            ]
        };
        assert_ne!(
            super::picture_reading(&group, &written(&second)),
            super::picture_reading(&group, &written(&third)),
            "a picture's new frame is a new reading"
        );
    }

    #[test]
    fn uniform_stride_aligns_params_to_device_limits() {
        for min_alignment in [1_u32, 4, 16, 32, 64, 128, 256, 512] {
            let stride = aligned_uniform_stride(min_alignment);
            assert!(
                u64::from(stride) >= PARAMS_SIZE,
                "stride {stride} for alignment {min_alignment} must cover PARAMS_SIZE"
            );
            assert_eq!(
                stride % min_alignment.max(4),
                0,
                "stride {stride} must be a multiple of alignment {min_alignment}"
            );
        }
    }

    #[test]
    fn uniform_layout_grows_in_powers_of_two_and_packs_each_pass() {
        let mut layout = UniformLayout::default();
        layout.set_alignment(256);
        assert_eq!(layout.stride, 256);
        assert_eq!(layout.prepare(&[]), None);
        assert_eq!(layout.staging.len(), 0);

        let pass = |ratio: f32| PlannedPass {
            stage: Stage::Resample,
            source: PlaneRef::Level(0),
            target: PlaneRef::Level(1),
            params: Params::plain(8, 16).with_ratio(ratio),
        };
        let three: Vec<_> = (0..3).map(|i| pass((i + 1) as f32)).collect();
        assert_eq!(layout.prepare(&three), Some(INITIAL_UNIFORM_SLOTS));
        assert_eq!(layout.capacity_slots, INITIAL_UNIFORM_SLOTS);
        assert_eq!(layout.staging.len(), 3 * 256);
        for (index, planned) in three.iter().enumerate() {
            let start = index * 256;
            assert_eq!(
                &layout.staging[start..start + PARAMS_SIZE as usize],
                &planned.params.bytes()
            );
        }

        let twelve: Vec<_> = (0..12).map(|i| pass((i + 1) as f32)).collect();
        assert_eq!(layout.prepare(&twelve), None, "fits within 16 slots");
        assert_eq!(layout.staging.len(), 12 * 256);

        let seventeen: Vec<_> = (0..17).map(|i| pass((i + 1) as f32)).collect();
        assert_eq!(layout.prepare(&seventeen), Some(32));
        assert_eq!(layout.capacity_slots, 32);
        assert_eq!(layout.staging.len(), 17 * 256);
        let last_start = 16 * 256;
        assert_eq!(
            &layout.staging[last_start..last_start + PARAMS_SIZE as usize],
            &seventeen[16].params.bytes()
        );

        layout.reset();
        assert_eq!(layout.capacity_slots, 0);
        assert_eq!(layout.staging.len(), 0);
    }

    #[test]
    fn plan_chain_covers_zero_sigma_inline_and_decimated_paths() {
        let mut passes = Vec::new();

        let zero = decimate(0.0, 128, 128);
        plan_chain(128, 128, &zero, &mut passes);
        assert_eq!(passes.len(), 1);
        assert_eq!(passes[0].stage, Stage::Copy);
        assert_eq!(passes[0].source, PlaneRef::Target);
        assert_eq!(passes[0].target, PlaneRef::Output);

        let small = decimate(1.0, 128, 128);
        assert_eq!(small.levels, 0);
        plan_chain(128, 128, &small, &mut passes);
        assert_eq!(passes.len(), 3);
        assert_eq!(
            (passes[0].stage, passes[0].source, passes[0].target),
            (Stage::Copy, PlaneRef::Target, PlaneRef::Level(0))
        );
        assert_eq!(
            (passes[1].stage, passes[1].source, passes[1].target),
            (Stage::Gaussian, PlaneRef::Level(0), PlaneRef::Target)
        );
        assert_eq!(
            (passes[2].stage, passes[2].source, passes[2].target),
            (Stage::Gaussian, PlaneRef::Target, PlaneRef::Output)
        );

        let large = decimate(24.0, 256, 256);
        assert!(large.levels > 0);
        plan_chain(256, 256, &large, &mut passes);
        let l = large.levels as usize;
        assert_eq!(passes.len(), 1 + l + 2 + l);
        assert_eq!(
            (passes[0].stage, passes[0].source, passes[0].target),
            (Stage::Copy, PlaneRef::Target, PlaneRef::Level(0))
        );
        assert_eq!(
            (
                passes[l + 1].stage,
                passes[l + 1].source,
                passes[l + 1].target
            ),
            (Stage::Gaussian, PlaneRef::Level(l), PlaneRef::Pong)
        );
        assert_eq!(
            (
                passes[l + 2].stage,
                passes[l + 2].source,
                passes[l + 2].target
            ),
            (Stage::Gaussian, PlaneRef::Pong, PlaneRef::Level(l))
        );
        let last = passes.last().unwrap();
        assert_eq!(
            (last.stage, last.source, last.target),
            (Stage::Resample, PlaneRef::Level(1), PlaneRef::Output)
        );
    }

    #[test]
    fn filter_textures_release_scratch_on_cache_hit_and_shrink_on_smaller_sigma() {
        use crate::peniko::Color;
        use crate::render::gpu::Headless;
        use crate::render::raster::Raster;
        use crate::test_common::Doc;

        let headless = Headless::new().expect("a usable GPU adapter is mandatory");
        let gpu = headless.gpu().clone();
        let mut raster = Raster::new(&gpu);
        let mut filters = FilterTextures::default();

        let mut doc = Doc::with_css(
            "page { display: flex; position: relative; width: 400px; height: 400px; }
             .box { display: flex; width: 128px; height: 128px; background-color: #0d9488; }",
        );
        let root = doc.root;
        let box_node = doc.el(root, "view.box");

        doc.dom.set_inline_style(box_node, "filter: blur(24px)");
        let big_frame = doc.dom.commit();
        let handle = filters
            .prepare(
                &mut raster,
                &gpu,
                &big_frame,
                &[],
                &[],
                &|_| None,
                0,
                None,
                Color::WHITE,
            )
            .expect("prepare big blur")[0]
            .expect("baked handle");
        assert_eq!(filters.banks.len(), 1);
        let bank = blur_bank(filters.banks[0].as_ref(), "bank allocated");
        assert!(bank.target.is_some());
        assert!(bank.levels.len() > 1);
        assert!(bank.pong.is_some());
        assert!(filters.uniforms.gpu.is_some());

        let cached_handle = filters
            .prepare(
                &mut raster,
                &gpu,
                &big_frame,
                &[],
                &[],
                &|_| None,
                0,
                None,
                Color::WHITE,
            )
            .expect("cache hit")[0]
            .expect("cached output handle stays valid");
        assert_eq!(cached_handle, handle);
        let bank = blur_bank(filters.banks[0].as_ref(), "bank stays resident");
        assert!(bank.target.is_none());
        assert_eq!(bank.levels.len(), 0);
        assert!(bank.pong.is_none());

        doc.dom.set_inline_style(box_node, "filter: blur(1px)");
        let small_frame = doc.dom.commit();
        let _ = filters
            .prepare(
                &mut raster,
                &gpu,
                &small_frame,
                &[],
                &[],
                &|_| None,
                0,
                None,
                Color::WHITE,
            )
            .expect("prepare small blur");
        let bank = blur_bank(filters.banks[0].as_ref(), "bank stays resident");
        assert_eq!(bank.levels.len(), 1);
        assert!(bank.pong.is_none());
    }

    #[test]
    fn filter_textures_clear_on_empty_and_keep_cached_output_on_partial_rebake() {
        use crate::peniko::Color;
        use crate::render::gpu::Headless;
        use crate::render::raster::Raster;
        use crate::test_common::Doc;

        let headless = Headless::new().expect("a usable GPU adapter is mandatory");
        let gpu = headless.gpu().clone();
        let mut raster = Raster::new(&gpu);
        let mut filters = FilterTextures::default();

        let mut doc = Doc::with_css(
            "page { display: flex; position: relative; width: 400px; height: 400px; }
             .box { display: flex; width: 128px; height: 128px; background-color: #0d9488;
                    filter: blur(4px); }
             .pulse { display: flex; width: 64px; height: 64px; filter: blur(4px); }
             .inner { display: flex; width: 32px; height: 32px; background-color: #ef4444;
                      animation: fade 1s linear infinite; }
             @keyframes fade { from { opacity: 0.2; } to { opacity: 1.0; } }",
        );
        let root = doc.root;
        let box_node = doc.el(root, "view.box");
        let pulse = doc.el(root, "view.pulse");
        let _ = doc.el(pulse, "view.inner");
        doc.dom.render();
        doc.dom.advance_animations(0.0);
        doc.dom.advance_animations(0.25);
        doc.dom.render();
        let two_frame = doc.dom.committed_frame().expect("two filter groups");
        assert_eq!(two_frame.filter_groups().len(), 2);
        let _ = filters
            .prepare(
                &mut raster,
                &gpu,
                &two_frame,
                &[],
                &[],
                &|_| None,
                0,
                Some(0.25),
                Color::WHITE,
            )
            .expect("prepare two groups");
        assert_eq!(filters.banks.len(), 2);

        let _ = filters
            .prepare(
                &mut raster,
                &gpu,
                &two_frame,
                &[],
                &[],
                &|_| None,
                0,
                Some(0.5),
                Color::WHITE,
            )
            .expect("partial re-bake");
        let static_bank = blur_bank(filters.banks[0].as_ref(), "static bank kept");
        let animating_bank = blur_bank(filters.banks[1].as_ref(), "animating bank kept");
        assert!(static_bank.target.is_none());
        assert_eq!(static_bank.levels.len(), 0);
        assert!(static_bank.pong.is_none());
        assert!(animating_bank.target.is_some());
        assert!(!animating_bank.levels.is_empty());

        doc.dom.set_inline_style(pulse, "filter: none");
        let one_frame = doc.dom.commit();
        assert_eq!(one_frame.filter_groups().len(), 1);
        let _ = filters
            .prepare(
                &mut raster,
                &gpu,
                &one_frame,
                &[],
                &[],
                &|_| None,
                0,
                None,
                Color::WHITE,
            )
            .expect("prepare shrunk group list");
        assert_eq!(filters.banks.len(), 1);

        doc.dom.set_inline_style(box_node, "filter: none");
        let zero_frame = doc.dom.commit();
        assert_eq!(zero_frame.filter_groups().len(), 0);
        let empty = filters
            .prepare(
                &mut raster,
                &gpu,
                &zero_frame,
                &[],
                &[],
                &|_| None,
                0,
                None,
                Color::WHITE,
            )
            .expect("prepare zero groups");
        assert_eq!(empty, []);
        assert_eq!(filters.banks.len(), 0);
        assert!(filters.uniforms.gpu.is_none());
    }
}
