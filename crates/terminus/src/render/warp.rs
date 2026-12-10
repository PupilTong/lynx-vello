#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "the warp matrix and the bake size reach the shader as f32; both are bounded by \
              MAX_FILTER_DIMENSION"
)]

//! The pass that draws a projective plane's bake through its homography.
//!
//! One render pass writes a texture the size of the plane's output rect. Each
//! output pixel maps [`TAPS`] back through the inverse homography into the
//! bake and averages them, which antialiases the projected edges and softens
//! minification; there is no mip chain, so a plane seen at a steep angle
//! still aliases where one output pixel covers many more than four texels. A
//! tap whose homogeneous `w` is not positive lies behind the eye, and a tap
//! outside the bake reads transparent, so the warp never reads past its
//! source. Everything is premultiplied, as the rasterizer writes it.
//!
//! It runs on WebGPU as on native: one uniform buffer, one filtering sampler,
//! no optional feature. [`source_texel`] is the shader's mapping on the CPU.

use euclid::default::Transform3D;

use super::blur::{BAKE_USAGE, OUTPUT_USAGE, rgba8_texture};
use super::gpu::SharedGpu;
use super::raster::Raster;
use crate::paint::display_list::Texture;

pub(crate) const TAPS: [[f32; 2]; 4] = [
    [-0.125, -0.375],
    [0.375, -0.125],
    [0.125, 0.375],
    [-0.375, 0.125],
];

pub(crate) const MIN_SOURCE_W: f32 = 1e-6;

const PARAMS_SIZE: u64 = 112;

pub(crate) fn rows(matrix: &Transform3D<f64>) -> [[f32; 4]; 3] {
    [
        [matrix.m11 as f32, matrix.m21 as f32, matrix.m41 as f32, 0.0],
        [matrix.m12 as f32, matrix.m22 as f32, matrix.m42 as f32, 0.0],
        [matrix.m14 as f32, matrix.m24 as f32, matrix.m44 as f32, 0.0],
    ]
}

#[cfg(test)]
pub(crate) fn source_texel(rows: &[[f32; 4]; 3], pixel: [f32; 2]) -> Option<[f32; 2]> {
    let at = |row: &[f32; 4]| row[0] * pixel[0] + row[1] * pixel[1] + row[2];
    let w = at(&rows[2]);
    (w > MIN_SOURCE_W).then(|| [at(&rows[0]) / w, at(&rows[1]) / w])
}

pub(crate) struct Warp {
    source_layout: wgpu::BindGroupLayout,
    params_layout: wgpu::BindGroupLayout,
    pipeline: wgpu::RenderPipeline,
    sampler: wgpu::Sampler,
}

impl std::fmt::Debug for Warp {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Warp").finish_non_exhaustive()
    }
}

impl Warp {
    pub(crate) fn new(device: &wgpu::Device) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("dom plane warp"),
            source: wgpu::ShaderSource::Wgsl(include_str!("warp.wgsl").into()),
        });
        let source_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("dom plane warp source"),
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
            label: Some("dom plane warp params"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: std::num::NonZeroU64::new(PARAMS_SIZE),
                },
                count: None,
            }],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("dom plane warp"),
            bind_group_layouts: &[Some(&source_layout), Some(&params_layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("dom plane warp"),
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
                entry_point: Some("fs_warp"),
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
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("dom plane warp"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..wgpu::SamplerDescriptor::default()
        });
        Self {
            source_layout,
            params_layout,
            pipeline,
            sampler,
        }
    }

    pub(crate) fn run(&self, gpu: &SharedGpu, bank: &Bank, matrix: &Transform3D<f64>) {
        let Some((_, bake_view)) = bank.bake.as_ref() else {
            return;
        };
        let mut bytes = [0_u8; PARAMS_SIZE as usize];
        let (width, height) = bank.bake_size;
        let size = [
            width as f32,
            height as f32,
            1.0 / width.max(1) as f32,
            1.0 / height.max(1) as f32,
        ];
        let values = rows(matrix)
            .into_iter()
            .flatten()
            .chain(size)
            .chain(TAPS.into_iter().flatten())
            .chain([MIN_SOURCE_W, 0.0, 0.0, 0.0])
            .flat_map(f32::to_ne_bytes);
        for (byte, value) in bytes.iter_mut().zip(values) {
            *byte = value;
        }
        gpu.queue.write_buffer(&bank.params, 0, &bytes);
        let source = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("dom plane warp source"),
            layout: &self.source_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(bake_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
            ],
        });
        let params = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("dom plane warp params"),
            layout: &self.params_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: bank.params.as_entire_binding(),
            }],
        });
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("dom plane warp"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("dom plane warp"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &bank.output_view,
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
            pass.set_bind_group(0, &source, &[]);
            pass.set_bind_group(1, &params, &[]);
            pass.draw(0..3, 0..1);
        }
        gpu.submit([encoder.finish()]);
    }
}

pub(crate) struct Bank {
    bake_size: (u32, u32),
    output_size: (u32, u32),
    bake: Option<(wgpu::Texture, wgpu::TextureView)>,
    output_view: wgpu::TextureView,
    params: wgpu::Buffer,
    pub(crate) handle: Texture,
}

impl Bank {
    pub(crate) fn new(
        raster: &mut Raster,
        device: &wgpu::Device,
        bake_size: (u32, u32),
        output_size: (u32, u32),
    ) -> Self {
        let output = rgba8_texture(device, "dom plane warp output", output_size, OUTPUT_USAGE);
        let output_view = output.create_view(&wgpu::TextureViewDescriptor::default());
        let (width, height) = (output_size.0.max(1), output_size.1.max(1));
        let handle = Texture::new(width, height, width, height);
        raster.bind_texture(&handle, Some(output));
        let params = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("dom plane warp params"),
            size: PARAMS_SIZE,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            bake_size,
            output_size,
            bake: None,
            output_view,
            params,
            handle,
        }
    }

    pub(crate) fn fits(&self, bake_size: (u32, u32), output_size: (u32, u32)) -> bool {
        self.bake_size == bake_size && self.output_size == output_size
    }

    pub(crate) fn bake_view(&mut self, device: &wgpu::Device) -> &wgpu::TextureView {
        let size = self.bake_size;
        &self
            .bake
            .get_or_insert_with(|| {
                let bake = rgba8_texture(device, "dom plane warp bake", size, BAKE_USAGE);
                let view = bake.create_view(&wgpu::TextureViewDescriptor::default());
                (bake, view)
            })
            .1
    }

    pub(crate) fn release_scratch(&mut self) {
        self.bake = None;
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use euclid::default::{Point2D, Transform3D};

    use super::{TAPS, rows, source_texel};

    fn tilted() -> Transform3D<f64> {
        let mut matrix = Transform3D::translation(-40.0, -30.0, 0.0)
            .then(&Transform3D::rotation(
                1.0,
                0.0,
                0.0,
                euclid::Angle::degrees(35.0),
            ))
            .then(&Transform3D::perspective(120.0))
            .then(&Transform3D::translation(60.0, 50.0, 0.0));
        matrix.m13 = 0.0;
        matrix.m23 = 0.0;
        matrix.m43 = 0.0;
        matrix.m31 = 0.0;
        matrix.m32 = 0.0;
        matrix.m34 = 0.0;
        matrix.m33 = 1.0;
        matrix
    }

    #[test]
    fn the_shader_mapping_agrees_with_the_projective_transform() {
        let back = tilted().inverse().expect("invertible");
        let rows = rows(&back);
        for y in (0..120).step_by(7) {
            for x in (0..140).step_by(9) {
                #[expect(clippy::cast_precision_loss, reason = "small pixel indices")]
                let pixel = [x as f32 + 0.5, y as f32 + 0.5];
                let truth =
                    back.transform_point2d(Point2D::new(f64::from(pixel[0]), f64::from(pixel[1])));
                let mapped = source_texel(&rows, pixel);
                match (truth, mapped) {
                    (Some(truth), Some(mapped)) => {
                        assert!(
                            (f64::from(mapped[0]) - truth.x).abs() < 1e-2
                                && (f64::from(mapped[1]) - truth.y).abs() < 1e-2,
                            "{pixel:?}: {mapped:?} vs {truth:?}",
                        );
                    }
                    (None, None) => {}
                    other => panic!("{pixel:?}: the two disagree on w: {other:?}"),
                }
            }
        }
    }

    #[test]
    fn a_pixel_whose_source_lies_behind_the_eye_maps_to_nothing() {
        let mut crossing = Transform3D::identity();
        crossing.m14 = -0.01;
        let rows = rows(&crossing);
        assert!(
            source_texel(&rows, [50.0, 0.0]).is_some(),
            "w = 0.5 is in front"
        );
        assert_eq!(
            source_texel(&rows, [100.0, 0.0]),
            None,
            "w = 0 is the eye plane"
        );
        assert_eq!(
            source_texel(&rows, [150.0, 0.0]),
            None,
            "w < 0 is behind it"
        );
        assert!(
            crossing
                .transform_point2d(Point2D::new(150.0, 0.0))
                .is_none(),
            "and euclid agrees",
        );
    }

    #[test]
    fn the_taps_are_a_rotated_grid_centred_on_the_pixel() {
        let (sum_x, sum_y) = TAPS
            .iter()
            .fold((0.0, 0.0), |(x, y), tap| (x + tap[0], y + tap[1]));
        assert!(sum_x.abs() < 1e-6 && sum_y.abs() < 1e-6, "centred");
        let mut xs = TAPS.map(|tap| tap[0]);
        let mut ys = TAPS.map(|tap| tap[1]);
        xs.sort_by(f32::total_cmp);
        ys.sort_by(f32::total_cmp);
        assert!(
            xs.windows(2).all(|pair| pair[0] < pair[1])
                && ys.windows(2).all(|pair| pair[0] < pair[1]),
            "no two taps share a row or a column",
        );
    }
}
