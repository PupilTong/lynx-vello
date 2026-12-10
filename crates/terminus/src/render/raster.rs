//! The one rasterizer a target renders every scene through: its frames and
//! every bake.
//!
//! It answers two calls, render a list into a texture view and bind or
//! unbind a texture, so the targets and the bakes are written once. Every
//! one on a device draws through that device's [`SharedGpu`] renderers and
//! bitmaps, and keeps its own scene and bound textures. It is built for the
//! format of the target it draws, whose renderer it takes then, and renders
//! only in that format: a target's bakes and captures are textures of its own
//! format, so one renderer serves all of them.

use std::sync::Arc;

use super::gpu::{GpuError, SharedGpu};
use crate::paint::display_list::{DisplayList, Texture};
use crate::peniko::Color;

pub(crate) struct Raster {
    sparse: super::sparse::SparseBackend,
}

impl std::fmt::Debug for Raster {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Raster").finish_non_exhaustive()
    }
}

impl Raster {
    pub(crate) const TARGET_USAGE: wgpu::TextureUsages = wgpu::TextureUsages::RENDER_ATTACHMENT;

    pub(crate) const BOUND_USAGE: wgpu::TextureUsages = wgpu::TextureUsages::TEXTURE_BINDING;

    pub(crate) fn new(gpu: &Arc<SharedGpu>, format: wgpu::TextureFormat) -> Self {
        Self {
            sparse: super::sparse::SparseBackend::new(gpu, format),
        }
    }

    pub(crate) const fn format(&self) -> wgpu::TextureFormat {
        self.sparse.format()
    }

    pub(crate) fn render_to_texture(
        &mut self,
        scene: &DisplayList,
        view: &wgpu::TextureView,
        width: u32,
        height: u32,
        base: Color,
    ) -> Result<(), GpuError> {
        self.sparse
            .render(scene, view, width, height, base)
            .map_err(GpuError::Render)
    }

    pub(crate) fn bind_texture(&mut self, texture: &Texture, bound: Option<wgpu::Texture>) {
        self.sparse.bind(texture, bound);
    }

    pub(crate) fn lost_pixels(&self) -> u64 {
        self.sparse.lost()
    }

    pub(crate) fn forget(&mut self) {
        self.sparse.forget();
    }
}
