//! Per-target GPU texture baking cache for multi-frame compose fragments.
//!
//! When a committed frame renders more than once (scrolling or composited
//! transform/opacity animations), eligible immutable `ComposeOp::Fragment`
//! slices are baked into `2046×510` logical device-pixel tiles with a 1-px
//! apron (up to `2048×512` physical textures in the target's own format, so
//! the target's one renderer bakes them) on demand and replayed as textured
//! quads, offloading per-frame vector flattening and strip generation from the
//! CPU to the GPU.
//!
//! Visible tile ranges are computed in `O(1)` by projecting the clip rect
//! through the inverse fragment transform, and `FragmentPlan` stores only the
//! resident visible tiles (never a dense `cols × rows` table). Pure
//! translations split adjacent tile quads on rounded integer device pixels
//! while sampling across the 1-px apron so fractional scroll offsets leave no
//! Porter-Duff seams; non-translation transforms (rotation/scale) bake only
//! single-tile (`1×1`) fragments and fall back to vectors for multi-tile ones.
//!
//! Frame 1 of every commit allocates zero fragment textures and performs zero
//! extra passes, keeping static pages and one-shot screenshot captures free.
//! Tiles are capped per render target (`32 MiB` native / `16 MiB` wasm32) and
//! released on `forget`. A commit's textures wait in a free list for the next
//! commit that bakes to reuse by dimension, until it has nothing left to bake
//! or a later commit that baked replaces them, so textures of other tile sizes
//! do not fill the cap.
//!
//! Making room never evicts a tile the render being prepared shows: visible
//! tiles past the cap draw as vectors, as baking them in turn would submit a
//! command buffer per tile on every render of an unchanged frame.
//!
//! Each bake is a `vello_gpu` render submitted on its own. Its uploads take a
//! staging chunk that is reused only once the GPU has finished the render and
//! that the renderer keeps, so the footprint grows with the bakes in flight: a
//! render waits for the GPU after every fourth bake (long-list at ratio 3 baked
//! its 51 tiles in one render and ended at 75 MB, 105 MB without the wait).
//! Bakes draw on an allowance of 128 tiles, above the 99 the largest showcase
//! screen bakes (a tile per clipping element's fragment; Lynx's UA sheet clips
//! most elements). A render that follows 0.1 s without one, three 30 Hz frame
//! intervals, starts with it full; any other regains two tiles per 60 Hz frame
//! interval since the last render, at least two. A navigation, a whole-page
//! change or a scroll resumed after a pause bakes its screen on its first
//! render that bakes; renders that keep coming (scroll, fling, composited
//! animation) bake what it left, then two a frame, the rest drawn as vectors.
//!
//! A tile lives as long as its commit, so the render the previous commit's
//! render count predicts as this commit's last bakes nothing, and one past it
//! bakes again. A static page renders each commit once and bakes nothing; JS
//! animation or a lazy list committing every second render bakes nothing, and
//! every third bakes on each second render from the allowance, which once
//! spent gives the six tiles three frames regain.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "device-pixel tile bounds and counts are bounded positive integers"
)]

use std::ops::Range;

use euclid::default::Vector2D;
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use super::gpu::{GpuError, SharedGpu};
use super::raster::Raster;
use crate::kurbo::{Affine, Rect};
use crate::paint::compose::{self, ComposeOp};
use crate::paint::display_list::{DisplayList, Texture, may_reach};
use crate::peniko::Color;
use crate::visual::frame::SampledAnimations;
use crate::visual::{CommittedFrame, ScrollSlot};

#[cfg(not(target_arch = "wasm32"))]
pub(crate) const MAX_FRAGMENT_TEXTURE_BYTES: u64 = 32 * 1024 * 1024;
#[cfg(target_arch = "wasm32")]
pub(crate) const MAX_FRAGMENT_TEXTURE_BYTES: u64 = 16 * 1024 * 1024;

pub(crate) const TILE_APRON_PX: u32 = 1;
pub(crate) const TILE_WIDTH_PX: u32 = 2046;
pub(crate) const TILE_HEIGHT_PX: u32 = 510;

const BYTES_PER_TEXEL: u64 = 4;
const MIN_SCALE: f64 = 0.5;
const MAX_MAGNIFICATION: f64 = 1.05;
const MIN_DETERMINANT: f64 = 1e-6;
const MAX_VISIBLE_TILES_PER_OP: u64 = 64;
const BAKE_ALLOWANCE_TILES: u32 = 128;
const BAKE_REFILL_PER_FRAME: u32 = 2;
const REFILL_FRAMES_PER_SECOND: f64 = 60.0;
const FULL_REFILL_GAP_SECONDS: f64 = 0.1;
const BAKES_PER_GPU_WAIT: u32 = 4;

#[derive(Clone, Copy, Debug)]
pub(crate) struct BakedTile {
    pub(crate) row: u32,
    pub(crate) col: u32,
    pub(crate) texture: Texture,
}

#[derive(Clone, Debug)]
pub(crate) struct BakedFragment {
    pub(crate) origin: (i64, i64),
    pub(crate) size: (u32, u32),
    pub(crate) total_cols: u32,
    pub(crate) total_rows: u32,
    pub(crate) tiles: Range<usize>,
}

impl BakedFragment {
    pub(crate) fn tile_rect(&self, col: u32, row: u32) -> Rect {
        let x0 = (self.origin.0 + i64::from(col) * i64::from(TILE_WIDTH_PX)) as f64;
        let y0 = (self.origin.1 + i64::from(row) * i64::from(TILE_HEIGHT_PX)) as f64;
        let width = (self.size.0 - col * TILE_WIDTH_PX).min(TILE_WIDTH_PX);
        let height = (self.size.1 - row * TILE_HEIGHT_PX).min(TILE_HEIGHT_PX);
        Rect::new(x0, y0, x0 + f64::from(width), y0 + f64::from(height))
    }

    pub(crate) fn device_tile_rect(&self, col: u32, row: u32, tx: f64, ty: f64) -> Rect {
        let apron = i64::from(TILE_APRON_PX);
        let dx0 = if col == 0 {
            ((self.origin.0 - apron) as f64 + tx).floor()
        } else {
            ((self.origin.0 + i64::from(col) * i64::from(TILE_WIDTH_PX)) as f64 + tx).round()
        };
        let dx1 = if col + 1 == self.total_cols {
            ((self.origin.0 + i64::from(self.size.0) + apron) as f64 + tx).ceil()
        } else {
            ((self.origin.0 + i64::from(col + 1) * i64::from(TILE_WIDTH_PX)) as f64 + tx).round()
        };
        let dy0 = if row == 0 {
            ((self.origin.1 - apron) as f64 + ty).floor()
        } else {
            ((self.origin.1 + i64::from(row) * i64::from(TILE_HEIGHT_PX)) as f64 + ty).round()
        };
        let dy1 = if row + 1 == self.total_rows {
            ((self.origin.1 + i64::from(self.size.1) + apron) as f64 + ty).ceil()
        } else {
            ((self.origin.1 + i64::from(row + 1) * i64::from(TILE_HEIGHT_PX)) as f64 + ty).round()
        };
        Rect::new(dx0, dy0, dx1, dy1)
    }

    pub(crate) fn apron_rect(&self) -> Rect {
        let apron = i64::from(TILE_APRON_PX);
        Rect::new(
            (self.origin.0 - apron) as f64,
            (self.origin.1 - apron) as f64,
            (self.origin.0 + i64::from(self.size.0) + apron) as f64,
            (self.origin.1 + i64::from(self.size.1) + apron) as f64,
        )
    }

    pub(crate) fn lookup(&self, tiles: &[BakedTile], col: u32, row: u32) -> Option<Texture> {
        let slice = &tiles[self.tiles.clone()];
        slice
            .binary_search_by_key(&(row, col), |tile| (tile.row, tile.col))
            .ok()
            .map(|index| slice[index].texture)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct FragmentPlan<'a> {
    pub(crate) fragments: &'a [Option<BakedFragment>],
    pub(crate) tiles: &'a [BakedTile],
}

impl FragmentPlan<'_> {
    pub(crate) const EMPTY: Self = Self {
        fragments: &[],
        tiles: &[],
    };

    #[cfg(test)]
    pub(crate) fn to_owned_plan(self) -> OwnedFragmentPlan {
        let mut owned = OwnedFragmentPlan::default();
        owned.copy_from(self);
        owned
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct OwnedFragmentPlan {
    pub(crate) fragments: Vec<Option<BakedFragment>>,
    pub(crate) tiles: Vec<BakedTile>,
}

impl OwnedFragmentPlan {
    pub(crate) fn clear(&mut self) {
        self.fragments.clear();
        self.tiles.clear();
    }

    pub(crate) fn copy_from(&mut self, plan: FragmentPlan<'_>) {
        self.fragments.clear();
        self.fragments.extend(plan.fragments.iter().cloned());
        self.tiles.clear();
        self.tiles.extend_from_slice(plan.tiles);
    }

    pub(crate) fn as_ref(&self) -> FragmentPlan<'_> {
        FragmentPlan {
            fragments: &self.fragments,
            tiles: &self.tiles,
        }
    }
}

pub(crate) fn is_pure_translation(transform: Affine) -> bool {
    let [a, b, c, d, tx, ty] = transform.as_coeffs();
    a.to_bits() == 1.0_f64.to_bits()
        && b == 0.0
        && c == 0.0
        && d.to_bits() == 1.0_f64.to_bits()
        && tx.is_finite()
        && ty.is_finite()
}

pub(crate) fn transform_admits_baked(transform: Affine) -> bool {
    if !transform.is_finite() {
        return false;
    }
    let [a, b, c, d, _, _] = transform.as_coeffs();
    let sx = a.hypot(b);
    let sy = c.hypot(d);
    (MIN_SCALE..=MAX_MAGNIFICATION).contains(&sx)
        && (MIN_SCALE..=MAX_MAGNIFICATION).contains(&sy)
        && (a * d - b * c).abs() > MIN_DETERMINANT
}

pub(crate) fn fragment_admits_transform(
    total_cols: u32,
    total_rows: u32,
    transform: Affine,
) -> bool {
    transform_admits_baked(transform)
        && ((total_cols == 1 && total_rows == 1) || is_pure_translation(transform))
}

pub(crate) fn visible_tile_grid(
    origin: (i64, i64),
    size: (u32, u32),
    transform: Affine,
    within: Rect,
) -> Option<(Range<u32>, Range<u32>)> {
    if size.0 == 0 || size.1 == 0 || within.width() <= 0.0 || within.height() <= 0.0 {
        return None;
    }
    let inv = transform.inverse();
    if !inv.is_finite() {
        return None;
    }
    let corners = [
        inv * crate::kurbo::Point::new(within.x0, within.y0),
        inv * crate::kurbo::Point::new(within.x1, within.y0),
        inv * crate::kurbo::Point::new(within.x0, within.y1),
        inv * crate::kurbo::Point::new(within.x1, within.y1),
    ];
    let margin = f64::from(TILE_APRON_PX);
    let min_x = corners.iter().map(|p| p.x).fold(f64::INFINITY, f64::min) - margin;
    let max_x = corners
        .iter()
        .map(|p| p.x)
        .fold(f64::NEG_INFINITY, f64::max)
        + margin;
    let min_y = corners.iter().map(|p| p.y).fold(f64::INFINITY, f64::min) - margin;
    let max_y = corners
        .iter()
        .map(|p| p.y)
        .fold(f64::NEG_INFINITY, f64::max)
        + margin;

    let ox = origin.0 as f64;
    let oy = origin.1 as f64;
    let end_x = (origin.0 + i64::from(size.0)) as f64;
    let end_y = (origin.1 + i64::from(size.1)) as f64;
    if max_x <= ox || min_x >= end_x || max_y <= oy || min_y >= end_y {
        return None;
    }

    let total_cols = size.0.div_ceil(TILE_WIDTH_PX);
    let total_rows = size.1.div_ceil(TILE_HEIGHT_PX);
    let left = (min_x.floor() as i64 - origin.0).clamp(0, i64::from(size.0)) as u32;
    let right = (max_x.ceil() as i64 - origin.0).clamp(0, i64::from(size.0)) as u32;
    let top = (min_y.floor() as i64 - origin.1).clamp(0, i64::from(size.1)) as u32;
    let bottom = (max_y.ceil() as i64 - origin.1).clamp(0, i64::from(size.1)) as u32;
    let col_start = (left / TILE_WIDTH_PX).min(total_cols);
    let col_end = right.div_ceil(TILE_WIDTH_PX).min(total_cols);
    let row_start = (top / TILE_HEIGHT_PX).min(total_rows);
    let row_end = bottom.div_ceil(TILE_HEIGHT_PX).min(total_rows);
    (col_start < col_end && row_start < row_end).then_some((col_start..col_end, row_start..row_end))
}

fn fragment_bounds(fragment: &DisplayList, max_side: u32) -> Option<((i64, i64), (u32, u32))> {
    if fragment.blends_at_root() || (fragment.glyph_runs() == 0 && fragment.len() < 2) {
        return None;
    }
    let ink = fragment.sealed_ink()?;
    let x0 = ink.x0.floor() as i64;
    let y0 = ink.y0.floor() as i64;
    let x1 = ink.x1.ceil() as i64;
    let y1 = ink.y1.ceil() as i64;
    let width = u32::try_from(x1.checked_sub(x0)?).ok()?;
    let height = u32::try_from(y1.checked_sub(y0)?).ok()?;
    let apron = 2 * TILE_APRON_PX;
    if width == 0
        || height == 0
        || width.min(TILE_WIDTH_PX) + apron > max_side
        || height.min(TILE_HEIGHT_PX) + apron > max_side
    {
        return None;
    }
    Some(((x0, y0), (width, height)))
}

#[derive(Debug)]
struct BakeAllowance {
    tiles: u32,
    renders_on_commit: u64,
    previous_commit_renders: u64,
    last_render: Option<f64>,
}

impl BakeAllowance {
    const fn new() -> Self {
        Self {
            tiles: BAKE_ALLOWANCE_TILES,
            renders_on_commit: 0,
            previous_commit_renders: 0,
            last_render: None,
        }
    }

    fn begin_render(&mut self, new_commit: bool, now: f64) {
        if new_commit {
            self.previous_commit_renders = self.renders_on_commit;
            self.renders_on_commit = 1;
        } else {
            self.renders_on_commit += 1;
        }
        let gap = self.last_render.map_or(f64::INFINITY, |last| now - last);
        self.last_render = Some(now);
        self.tiles = if gap >= FULL_REFILL_GAP_SECONDS {
            BAKE_ALLOWANCE_TILES
        } else {
            let frames = ((gap * REFILL_FRAMES_PER_SECOND) as u32).max(1);
            self.tiles
                .saturating_add(frames.saturating_mul(BAKE_REFILL_PER_FRAME))
                .min(BAKE_ALLOWANCE_TILES)
        };
    }

    fn renders_again(&self) -> bool {
        self.renders_on_commit != self.previous_commit_renders
    }
}

struct TileEntry {
    handle: Texture,
    texture: wgpu::Texture,
    bytes: u64,
    last_used: u64,
}

struct FreeTexture {
    width: u32,
    height: u32,
    texture: wgpu::Texture,
    bytes: u64,
}

pub(crate) struct FragmentTextures {
    commit_id: Option<u64>,
    allowance: BakeAllowance,
    entries: FxHashMap<(u32, u32, u32), TileEntry>,
    free: Vec<FreeTexture>,
    bytes: u64,
    tick: u64,
    budget: u64,
    bake_scene: DisplayList,
    plan_fragments: Vec<Option<BakedFragment>>,
    plan_tiles: Vec<BakedTile>,
    #[cfg(test)]
    bakes: u64,
    #[cfg(test)]
    gpu_waits: u64,
}

impl Default for FragmentTextures {
    fn default() -> Self {
        Self::with_budget(MAX_FRAGMENT_TEXTURE_BYTES)
    }
}

impl std::fmt::Debug for FragmentTextures {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FragmentTextures")
            .field("commit_id", &self.commit_id)
            .field("allowance", &self.allowance)
            .field("resident_tiles", &self.entries.len())
            .field("bytes", &self.bytes)
            .field("budget", &self.budget)
            .finish_non_exhaustive()
    }
}

impl FragmentTextures {
    pub(crate) fn with_budget(budget: u64) -> Self {
        Self {
            commit_id: None,
            allowance: BakeAllowance::new(),
            entries: FxHashMap::default(),
            free: Vec::new(),
            bytes: 0,
            tick: 0,
            budget,
            bake_scene: DisplayList::new(),
            plan_fragments: Vec::new(),
            plan_tiles: Vec::new(),
            #[cfg(test)]
            bakes: 0,
            #[cfg(test)]
            gpu_waits: 0,
        }
    }

    pub(crate) fn forget(&mut self, raster: &mut Raster) {
        for entry in self.entries.values() {
            raster.bind_texture(&entry.handle, None);
        }
        self.entries.clear();
        self.free.clear();
        self.plan_fragments.clear();
        self.plan_tiles.clear();
        self.bytes = 0;
        self.commit_id = None;
        self.allowance.renders_on_commit = 0;
    }

    fn recycle_commit(&mut self, raster: &mut Raster) {
        if !self.entries.is_empty() {
            self.release_free();
        }
        for (_, entry) in self.entries.drain() {
            raster.bind_texture(&entry.handle, None);
            self.free.push(FreeTexture {
                width: entry.texture.width(),
                height: entry.texture.height(),
                texture: entry.texture,
                bytes: entry.bytes,
            });
        }
        self.plan_fragments.clear();
        self.plan_tiles.clear();
    }

    fn release_free(&mut self) {
        for free in self.free.drain(..) {
            self.bytes -= free.bytes;
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "fragment baking needs the rasterizer, device, frame, viewport, scroll offsets, animation samples and the frame time"
    )]
    pub(crate) fn prepare(
        &mut self,
        raster: &mut Raster,
        gpu: &SharedGpu,
        frame: &CommittedFrame,
        target: (u32, u32),
        filtered: &[Option<Texture>],
        offset_of: &dyn Fn(&ScrollSlot) -> Option<Vector2D<f32>>,
        animations: &SampledAnimations,
        now: f64,
    ) -> Result<FragmentPlan<'_>, GpuError> {
        let commit = frame.commit_id();
        let first_render = self.commit_id != Some(commit);
        if first_render {
            self.recycle_commit(raster);
            self.commit_id = Some(commit);
        }
        self.allowance.begin_render(first_render, now);
        if first_render {
            return Ok(FragmentPlan::EMPTY);
        }
        if self.budget == 0 || target.0 == 0 || target.1 == 0 {
            self.plan_fragments.clear();
            self.plan_tiles.clear();
            return Ok(FragmentPlan::EMPTY);
        }
        self.tick += 1;
        let max_side = gpu.device.limits().max_texture_dimension_2d;
        let fragments = frame.fragments();
        let visible_tiles =
            collect_visible_tiles(frame, target, filtered, offset_of, animations, max_side);
        self.bake_visible_tiles(raster, gpu, fragments, &visible_tiles)?;
        self.build_plan(fragments, &visible_tiles, max_side);
        Ok(FragmentPlan {
            fragments: &self.plan_fragments,
            tiles: &self.plan_tiles,
        })
    }

    fn bake_visible_tiles(
        &mut self,
        raster: &mut Raster,
        gpu: &SharedGpu,
        fragments: &[DisplayList],
        visible_tiles: &[VisibleTile],
    ) -> Result<(), GpuError> {
        let tick = self.tick;
        for tile in visible_tiles {
            if let Some(entry) = self.entries.get_mut(&(tile.fragment, tile.col, tile.row)) {
                entry.last_used = tick;
            }
        }
        if !self.allowance.renders_again() {
            return Ok(());
        }
        let mut baked = 0_u32;
        for tile in visible_tiles {
            let key = (tile.fragment, tile.col, tile.row);
            if self.entries.contains_key(&key) {
                continue;
            }
            if self.allowance.tiles == 0 {
                return Ok(());
            }
            let tex_width = tile.width + 2 * TILE_APRON_PX;
            let tex_height = tile.height + 2 * TILE_APRON_PX;
            let bytes = u64::from(tex_width) * u64::from(tex_height) * BYTES_PER_TEXEL;
            if bytes > self.budget {
                continue;
            }
            if !self.make_room(raster, bytes) {
                continue;
            }
            let texture =
                self.acquire_texture(&gpu.device, raster.format(), tex_width, tex_height, bytes);
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let apron = f64::from(TILE_APRON_PX);
            self.bake_scene.reset();
            self.bake_scene.append_visible(
                &fragments[tile.fragment as usize],
                Affine::translate((-(tile.x - apron), -(tile.y - apron))),
                Rect::new(0.0, 0.0, f64::from(tex_width), f64::from(tex_height)),
            );
            if let Err(error) = raster.render_to_texture(
                &self.bake_scene,
                &view,
                tex_width,
                tex_height,
                Color::TRANSPARENT,
            ) {
                self.bytes -= bytes;
                return Err(error);
            }
            let handle = Texture::new(tex_width, tex_height, tex_width, tex_height);
            raster.bind_texture(&handle, Some(texture.clone()));
            self.entries.insert(
                key,
                TileEntry {
                    handle,
                    texture,
                    bytes,
                    last_used: tick,
                },
            );
            self.allowance.tiles -= 1;
            #[cfg(test)]
            {
                self.bakes += 1;
            }
            baked += 1;
            if baked.is_multiple_of(BAKES_PER_GPU_WAIT) {
                gpu.wait_idle()?;
                #[cfg(test)]
                {
                    self.gpu_waits += 1;
                }
            }
        }
        self.release_free();
        Ok(())
    }

    fn make_room(&mut self, raster: &mut Raster, needed: u64) -> bool {
        while self.bytes + needed > self.budget {
            if let Some(dropped) = self.free.pop() {
                self.bytes -= dropped.bytes;
                continue;
            }
            let victim = self
                .entries
                .iter()
                .filter(|(_, entry)| entry.last_used != self.tick)
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| *key);
            let Some(key) = victim else {
                return false;
            };
            let entry = self
                .entries
                .remove(&key)
                .expect("the victim was just found in the table");
            raster.bind_texture(&entry.handle, None);
            self.bytes -= entry.bytes;
        }
        true
    }

    fn acquire_texture(
        &mut self,
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        width: u32,
        height: u32,
        bytes: u64,
    ) -> wgpu::Texture {
        if let Some(pos) = self
            .free
            .iter()
            .rposition(|free| free.width == width && free.height == height)
        {
            return self.free.swap_remove(pos).texture;
        }
        self.bytes += bytes;
        device.create_texture(&wgpu::TextureDescriptor {
            label: Some("terminus fragment tile"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: Raster::TARGET_USAGE.union(Raster::BOUND_USAGE),
            view_formats: &[],
        })
    }

    fn build_plan(
        &mut self,
        fragments: &[DisplayList],
        visible_tiles: &[VisibleTile],
        max_side: u32,
    ) {
        self.plan_fragments.clear();
        self.plan_tiles.clear();
        if self.entries.is_empty() || visible_tiles.is_empty() {
            return;
        }
        self.plan_fragments.resize(fragments.len(), None);
        let mut by_fragment: Vec<(u32, u32, u32, Texture)> = visible_tiles
            .iter()
            .filter_map(|tile| {
                self.entries
                    .get(&(tile.fragment, tile.col, tile.row))
                    .map(|entry| (tile.fragment, tile.row, tile.col, entry.handle))
            })
            .collect();
        if by_fragment.is_empty() {
            return;
        }
        by_fragment.sort_unstable_by_key(|&(fragment, row, col, _)| (fragment, row, col));
        by_fragment.dedup_by_key(|entry| (entry.0, entry.1, entry.2));
        let mut cursor = 0;
        while cursor < by_fragment.len() {
            let frag = by_fragment[cursor].0;
            let group_start = cursor;
            while cursor < by_fragment.len() && by_fragment[cursor].0 == frag {
                cursor += 1;
            }
            let frag_idx = frag as usize;
            let Some((origin, size)) = fragment_bounds(&fragments[frag_idx], max_side) else {
                continue;
            };
            let start = self.plan_tiles.len();
            for &(_, row, col, texture) in &by_fragment[group_start..cursor] {
                self.plan_tiles.push(BakedTile { row, col, texture });
            }
            let end = self.plan_tiles.len();
            self.plan_fragments[frag_idx] = Some(BakedFragment {
                origin,
                size,
                total_cols: size.0.div_ceil(TILE_WIDTH_PX),
                total_rows: size.1.div_ceil(TILE_HEIGHT_PX),
                tiles: start..end,
            });
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn resident_bytes(&self) -> u64 {
        self.bytes
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn resident_tiles(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn free_tiles(&self) -> usize {
        self.free.len()
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn bakes(&self) -> u64 {
        self.bakes
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn gpu_waits(&self) -> u64 {
        self.gpu_waits
    }
}

struct VisibleTile {
    fragment: u32,
    col: u32,
    row: u32,
    x: f64,
    y: f64,
    width: u32,
    height: u32,
}

fn collect_visible_tiles(
    frame: &CommittedFrame,
    target: (u32, u32),
    filtered: &[Option<Texture>],
    offset_of: &dyn Fn(&ScrollSlot) -> Option<Vector2D<f32>>,
    animations: &SampledAnimations,
    max_side: u32,
) -> Vec<VisibleTile> {
    let mut visible = Vec::new();
    let viewport = Rect::new(0.0, 0.0, f64::from(target.0), f64::from(target.1));
    let fragments = frame.fragments();
    let program = frame.program();
    let filter_groups = frame.filter_groups();
    frame.with_space_samples(offset_of, animations, |samples| {
        let device = samples.device_cached();
        let mut reach: SmallVec<[Rect; 16]> = SmallVec::new();
        reach.push(viewport);
        let mut index = 0_usize;
        while index < program.len() {
            let within = *reach.last().expect("viewport clip stays on stack");
            match &program[index] {
                ComposeOp::Fragment {
                    index: frag_index,
                    space,
                } => {
                    let transform = device(*space);
                    if let Some((origin, size)) =
                        fragment_bounds(&fragments[*frag_index as usize], max_side)
                    {
                        let total_cols = size.0.div_ceil(TILE_WIDTH_PX);
                        let total_rows = size.1.div_ceil(TILE_HEIGHT_PX);
                        if fragment_admits_transform(total_cols, total_rows, transform)
                            && let Some((cols, rows)) =
                                visible_tile_grid(origin, size, transform, within)
                            && (cols.len() as u64).saturating_mul(rows.len() as u64)
                                <= MAX_VISIBLE_TILES_PER_OP
                        {
                            for row in rows {
                                let y =
                                    (origin.1 + i64::from(row) * i64::from(TILE_HEIGHT_PX)) as f64;
                                let height = (size.1 - row * TILE_HEIGHT_PX).min(TILE_HEIGHT_PX);
                                for col in cols.clone() {
                                    let x = (origin.0 + i64::from(col) * i64::from(TILE_WIDTH_PX))
                                        as f64;
                                    let width = (size.0 - col * TILE_WIDTH_PX).min(TILE_WIDTH_PX);
                                    visible.push(VisibleTile {
                                        fragment: *frag_index,
                                        col,
                                        row,
                                        x,
                                        y,
                                        width,
                                        height,
                                    });
                                }
                            }
                        }
                    }
                }
                ComposeOp::Push {
                    transform,
                    shape,
                    space,
                    ..
                } => {
                    let transform = device(*space) * *transform;
                    let bounds = shape.bounding_box();
                    if !may_reach(bounds, transform, within)
                        && let Some(pop) =
                            compose::matching_pop_index(program, index, program.len())
                    {
                        index = pop + 1;
                        continue;
                    }
                    reach.push(compose::intersect_reach(within, bounds, transform));
                }
                ComposeOp::Pop => {
                    if reach.len() > 1 {
                        reach.pop();
                    }
                }
                ComposeOp::PushFilter { index: group }
                    if matches!(filtered.get(*group as usize), Some(Some(_))) =>
                {
                    index = filter_groups[*group as usize].ops.end as usize;
                    continue;
                }
                _ => {}
            }
            index += 1;
        }
    });
    visible
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use euclid::default::Vector2D;

    use crate::paint::display_list::DisplayList;
    use crate::peniko::Color;
    use crate::render::gpu::Headless;
    use crate::test_common::Doc;

    fn scrollable_card_list(rows: usize) -> (Doc, crate::tree::document::NodeId) {
        let mut doc = Doc::with_css(
            "page { display: flex; flex-direction: column; width: 400px; height: 400px; background: white; }
             .scroller { display: flex; flex-direction: column; width: 400px; height: 400px; overflow-y: scroll; }
             .card { display: flex; flex-direction: row; width: 380px; height: 60px; margin: 4px 10px;
                     border-radius: 8px; background: #e2e8f0; align-items: center; padding: 8px; }
             .badge { width: 32px; height: 32px; border-radius: 16px; background: #2563eb; margin-right: 12px; }
             .bar { width: 240px; height: 14px; border-radius: 4px; background: #0f172a; }",
        );
        let root = doc.root;
        let scroller = doc.el(root, "view");
        doc.dom.add_class(scroller, "scroller");
        for _ in 0..rows {
            let card = doc.el(scroller, "view");
            doc.dom.add_class(card, "card");
            let badge = doc.el(card, "view");
            doc.dom.add_class(badge, "badge");
            let bar = doc.el(card, "view");
            doc.dom.add_class(bar, "bar");
        }
        doc.dom.render();
        (doc, scroller)
    }

    #[test]
    fn first_render_of_a_commit_allocates_zero_fragment_textures() {
        let mut gpu = Headless::new().expect("a usable GPU adapter is mandatory");
        let (mut doc, _scroller) = scrollable_card_list(30);
        let frame = doc.dom.commit();
        let sampled = frame.sample_composed_animations(&|_| None, None);
        let plan = gpu
            .prepare_fragments(&frame, (400, 400), &[], &|_| None, &sampled, 0.0)
            .expect("prepare");
        assert!(plan.fragments.is_empty());
        assert_eq!(gpu.fragment_textures().resident_bytes(), 0);
        assert_eq!(gpu.fragment_textures().resident_tiles(), 0);
    }

    fn assert_within_one(actual: &[u8], expected: &[u8], what: &str) {
        assert_eq!(actual.len(), expected.len(), "{what}: frame sizes");
        let worst = actual
            .iter()
            .zip(expected)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(0);
        assert!(worst <= 1, "{what}: a channel differs by {worst}");
    }

    #[test]
    fn scrolling_reuses_baked_tiles_matches_unbaked_pixels_and_reveals_new_bands() {
        let mut gpu = Headless::new().expect("a usable GPU adapter is mandatory");
        let (mut doc, scroller) = scrollable_card_list(30);
        let frame = doc.dom.commit();

        let render_with_offset = |gpu: &mut Headless, y: f32, bake: bool| -> (Vec<u8>, usize) {
            let offset = move |slot: &crate::visual::ScrollSlot| {
                (slot.node == scroller).then_some(Vector2D::new(0.0, y))
            };
            let sampled = frame.sample_composed_animations(&offset, None);
            let mut scene = DisplayList::new();
            if bake {
                let plan = gpu
                    .prepare_fragments(&frame, (400, 400), &[], &offset, &sampled, 0.0)
                    .expect("prepare")
                    .to_owned_plan();
                frame.compose_target_with_fragments_into(
                    &mut scene,
                    (400, 400),
                    &[],
                    &[],
                    &[],
                    plan.as_ref(),
                    &offset,
                    &sampled,
                );
            } else {
                frame.compose_target_with_animations_into(
                    &mut scene,
                    (400, 400),
                    &[],
                    &[],
                    &[],
                    &offset,
                    &sampled,
                );
            }
            let items = scene.len();
            let pixels = gpu.render(&scene, 400, 400, Color::WHITE).expect("render");
            (pixels, items)
        };

        let (frame1_pixels, raw_items) = render_with_offset(&mut gpu, 0.0, true);
        assert_eq!(gpu.fragment_textures().resident_bytes(), 0);

        let (frame2_pixels, baked_items) = render_with_offset(&mut gpu, 16.0, true);
        let (expected_y16, _) = render_with_offset(&mut gpu, 16.0, false);
        assert_within_one(
            &frame2_pixels,
            &expected_y16,
            "baked scroll frame matches raw replay",
        );
        assert!(gpu.fragment_textures().resident_tiles() >= 1);
        assert!(
            baked_items < raw_items,
            "baked tiles shrink composed display list ({baked_items} < {raw_items})"
        );
        let bakes_after_frame2 = gpu.fragment_textures().bakes();

        let (frame3_pixels, _) = render_with_offset(&mut gpu, 32.0, true);
        let (expected_y32, _) = render_with_offset(&mut gpu, 32.0, false);
        assert_within_one(&frame3_pixels, &expected_y32, "baked frame at 32px");
        assert_eq!(
            gpu.fragment_textures().bakes(),
            bakes_after_frame2,
            "small scroll within already-baked bands performs zero new bakes"
        );

        let (frame4_pixels, _) = render_with_offset(&mut gpu, 640.0, true);
        let (expected_y640, _) = render_with_offset(&mut gpu, 640.0, false);
        assert_within_one(&frame4_pixels, &expected_y640, "baked frame at 640px");
        assert!(
            gpu.fragment_textures().bakes() > bakes_after_frame2,
            "scrolling past 512px reveals and bakes the next band"
        );

        assert_ne!(frame1_pixels, frame4_pixels);
        gpu.forget();
        assert_eq!(gpu.fragment_textures().resident_bytes(), 0);
        assert_eq!(gpu.fragment_textures().resident_tiles(), 0);
    }

    #[test]
    fn budget_cap_falls_back_without_dropping_content() {
        let mut gpu = Headless::new().expect("a usable GPU adapter is mandatory");
        gpu.set_fragment_budget(1024);
        let (mut doc, scroller) = scrollable_card_list(20);
        let frame = doc.dom.commit();
        let offset = |slot: &crate::visual::ScrollSlot| {
            (slot.node == scroller).then_some(Vector2D::new(0.0, 24.0))
        };
        let sampled = frame.sample_composed_animations(&offset, None);
        let _ = gpu
            .prepare_fragments(&frame, (400, 400), &[], &offset, &sampled, 0.0)
            .expect("frame 1");
        let plan = gpu
            .prepare_fragments(&frame, (400, 400), &[], &offset, &sampled, 0.0)
            .expect("frame 2")
            .to_owned_plan();
        assert_eq!(gpu.fragment_textures().resident_bytes(), 0);
        let mut baked_scene = DisplayList::new();
        frame.compose_target_with_fragments_into(
            &mut baked_scene,
            (400, 400),
            &[],
            &[],
            &[],
            plan.as_ref(),
            &offset,
            &sampled,
        );
        let mut raw_scene = DisplayList::new();
        frame.compose_target_with_animations_into(
            &mut raw_scene,
            (400, 400),
            &[],
            &[],
            &[],
            &offset,
            &sampled,
        );
        let actual = gpu
            .render(&baked_scene, 400, 400, Color::WHITE)
            .expect("render");
        let expected = gpu
            .render(&raw_scene, 400, 400, Color::WHITE)
            .expect("render");
        assert_eq!(actual, expected);
    }

    fn clipped_pairs(kinds: &[&str]) -> Doc {
        let mut doc = Doc::with_css(
            "page { display: flex; flex-direction: column; width: 400px; height: 400px;
                    background: white; }
             .clip { display: flex; flex-shrink: 0; overflow: hidden; margin-bottom: 4px; }
             .dot { width: 20px; height: 10px; background: #2563eb; }
             .wide { width: 150px; height: 60px; background: #0f172a; }
             .tall { width: 150px; height: 50px; background: #dc2626; }",
        );
        let root = doc.root;
        for kind in kinds {
            let clip = doc.el(root, "view.clip");
            for _ in 0..2 {
                doc.el(clip, &format!("view.{kind}"));
            }
        }
        doc.dom.render();
        doc
    }

    #[test]
    fn an_unchanged_frame_over_the_budget_rebakes_no_tile_it_still_shows() {
        let mut gpu = Headless::new().expect("a usable GPU adapter is mandatory");
        let pairs = [
            "dot", "wide", "tall", "dot", "dot", "dot", "dot", "dot", "dot",
        ];
        let mut doc = clipped_pairs(&pairs);
        let frame = doc.dom.commit();
        let sampled = frame.sample_composed_animations(&|_| None, None);
        let visible =
            super::collect_visible_tiles(&frame, (400, 400), &[], &|_| None, &sampled, 8192);
        assert_eq!(visible.len(), pairs.len(), "each clipped pair is one tile");
        let tile_bytes = |tile: &super::VisibleTile| {
            u64::from(tile.width + 2 * super::TILE_APRON_PX)
                * u64::from(tile.height + 2 * super::TILE_APRON_PX)
                * super::BYTES_PER_TEXEL
        };
        let tall = tile_bytes(&visible[2]);
        let budget = visible.iter().map(tile_bytes).sum::<u64>() - tall;
        assert!(
            tile_bytes(&visible[0]) + tile_bytes(&visible[1]) + tall > budget,
            "the third tile cannot fit behind the first two"
        );
        gpu.set_fragment_budget(budget);

        let mut plan = None;
        let mut bakes = Vec::new();
        for _ in 0..4 {
            plan = Some(
                gpu.prepare_fragments(&frame, (400, 400), &[], &|_| None, &sampled, 0.0)
                    .expect("prepare")
                    .to_owned_plan(),
            );
            bakes.push(gpu.fragment_textures().bakes());
        }
        assert_eq!(
            bakes,
            [0, 8, 8, 8],
            "the second render bakes every tile that fits and later renders bake none"
        );
        assert_eq!(gpu.fragment_textures().resident_tiles(), 8);
        assert_eq!(gpu.fragment_textures().resident_bytes(), budget);

        let plan = plan.expect("four renders ran");
        let mut baked_scene = DisplayList::new();
        frame.compose_target_with_fragments_into(
            &mut baked_scene,
            (400, 400),
            &[],
            &[],
            &[],
            plan.as_ref(),
            &|_| None,
            &sampled,
        );
        let mut raw_scene = DisplayList::new();
        frame.compose_target_with_animations_into(
            &mut raw_scene,
            (400, 400),
            &[],
            &[],
            &[],
            &|_| None,
            &sampled,
        );
        let actual = gpu
            .render(&baked_scene, 400, 400, Color::WHITE)
            .expect("baked render");
        let expected = gpu
            .render(&raw_scene, 400, 400, Color::WHITE)
            .expect("raw render");
        assert_within_one(&actual, &expected, "the tile left out draws as vectors");
    }

    fn eighteen_pairs() -> Doc {
        let mut kinds = ["dot"; 18];
        kinds[4] = "wide";
        kinds[9] = "tall";
        let mut doc = clipped_pairs(&kinds);
        doc.add_css("page.next { background: #f1f5f9; }");
        doc.dom.render();
        doc
    }

    fn recommit(doc: &mut Doc) -> std::sync::Arc<crate::visual::CommittedFrame> {
        let root = doc.root;
        if doc.dom.get(root).is_some_and(|node| node.has_class("next")) {
            doc.dom.remove_class(root, "next");
        } else {
            doc.dom.add_class(root, "next");
        }
        doc.dom.commit()
    }

    const FRAME: f64 = 0.016;
    const PAUSE: f64 = 1.0;

    fn bakes_on_each_render(
        gpu: &mut Headless,
        frame: &crate::visual::CommittedFrame,
        clock: &mut f64,
        renders: usize,
    ) -> Vec<u64> {
        let sampled = frame.sample_composed_animations(&|_| None, None);
        (0..renders)
            .map(|_| {
                *clock += FRAME;
                let before = gpu.fragment_textures().bakes();
                let _ = gpu
                    .prepare_fragments(frame, (400, 400), &[], &|_| None, &sampled, *clock)
                    .expect("prepare");
                gpu.fragment_textures().bakes() - before
            })
            .collect()
    }

    fn set_allowance(gpu: &mut Headless, tiles: u32) {
        gpu.fragment_textures_mut().allowance.tiles = tiles;
    }

    #[test]
    fn the_allowance_refills_after_a_gap_without_renders_and_otherwise_regains_two_a_frame_interval()
     {
        let mut allowance = super::BakeAllowance::new();
        assert_eq!(
            allowance.tiles,
            super::BAKE_ALLOWANCE_TILES,
            "the allowance starts full"
        );
        allowance.begin_render(true, 0.0);
        allowance.tiles = 0;
        let regained: Vec<u32> = [0.0, 0.016, 0.032, 0.072, 0.171]
            .into_iter()
            .map(|now| {
                allowance.begin_render(false, now);
                allowance.tiles
            })
            .collect();
        assert_eq!(
            regained,
            [2, 4, 6, 10, 20],
            "consecutive renders regain two each when the clock has not moved or moved one 60 Hz \
             frame, four over two frame intervals and ten over a gap of 99 ms"
        );
        allowance.begin_render(false, 0.171 + super::FULL_REFILL_GAP_SECONDS);
        assert_eq!(
            allowance.tiles,
            super::BAKE_ALLOWANCE_TILES,
            "a render 0.1 s after the previous one starts with the full allowance"
        );
        allowance.tiles -= 1;
        allowance.begin_render(false, 0.3);
        assert_eq!(
            allowance.tiles,
            super::BAKE_ALLOWANCE_TILES,
            "regaining stops at the full allowance"
        );
    }

    #[test]
    fn the_first_render_that_bakes_after_a_gap_without_renders_bakes_the_whole_screen() {
        let mut gpu = Headless::new().expect("a usable GPU adapter is mandatory");
        let mut doc = clipped_pairs(&["dot"; 26]);
        let frame = doc.dom.commit();
        let sampled = frame.sample_composed_animations(&|_| None, None);
        let visible =
            super::collect_visible_tiles(&frame, (400, 400), &[], &|_| None, &sampled, 8192);
        assert_eq!(visible.len(), 26, "each clipped pair is one tile");
        let mut clock = 0.0;
        assert_eq!(
            bakes_on_each_render(&mut gpu, &frame, &mut clock, 3),
            [0, 26, 0],
            "the second render bakes every tile the screen shows"
        );
        assert_eq!(
            gpu.fragment_textures().gpu_waits(),
            6,
            "it waits for the GPU after every fourth bake"
        );
    }

    #[test]
    fn an_empty_allowance_bakes_two_a_render_in_draw_order() {
        let mut gpu = Headless::new().expect("a usable GPU adapter is mandatory");
        let mut doc = eighteen_pairs();
        let frame = doc.dom.commit();
        let sampled = frame.sample_composed_animations(&|_| None, None);
        let visible =
            super::collect_visible_tiles(&frame, (400, 400), &[], &|_| None, &sampled, 8192);
        assert_eq!(visible.len(), 18, "each clipped pair is one tile");

        let mut bakes = Vec::new();
        let mut textured = Vec::new();
        let mut pixels = Vec::new();
        let mut clock = 0.0;
        for render in 1..=11 {
            if render == 2 {
                set_allowance(&mut gpu, 0);
            }
            clock += FRAME;
            let plan = gpu
                .prepare_fragments(&frame, (400, 400), &[], &|_| None, &sampled, clock)
                .expect("prepare")
                .to_owned_plan();
            bakes.push(gpu.fragment_textures().bakes());
            let in_plan: Vec<bool> = visible
                .iter()
                .map(|tile| {
                    plan.fragments
                        .get(tile.fragment as usize)
                        .and_then(Option::as_ref)
                        .and_then(|baked| baked.lookup(&plan.tiles, tile.col, tile.row))
                        .is_some()
                })
                .collect();
            let count = in_plan.iter().filter(|&&drawn| drawn).count();
            assert!(
                in_plan[..count].iter().all(|&drawn| drawn),
                "render {render} draws the first {count} tiles in draw order from textures: \
                 {in_plan:?}"
            );
            textured.push(count);
            let mut scene = DisplayList::new();
            frame.compose_target_with_fragments_into(
                &mut scene,
                (400, 400),
                &[],
                &[],
                &[],
                plan.as_ref(),
                &|_| None,
                &sampled,
            );
            pixels.push(gpu.render(&scene, 400, 400, Color::WHITE).expect("render"));
        }
        assert_eq!(
            bakes,
            [0, 2, 4, 6, 8, 10, 12, 14, 16, 18, 18],
            "each render spends the two tiles a frame regains on the next tiles in draw order"
        );
        assert_eq!(textured, [0, 2, 4, 6, 8, 10, 12, 14, 16, 18, 18]);
        let every_tile_baked = pixels.last().expect("eleven renders ran");
        for (render, drawn) in pixels.iter().enumerate().take(10) {
            assert_within_one(
                drawn,
                every_tile_baked,
                &format!(
                    "render {} with {} tiles from textures",
                    render + 1,
                    textured[render]
                ),
            );
        }
    }

    #[test]
    fn a_commit_every_third_render_bakes_two_tiles_a_frame_once_the_full_allowance_is_spent() {
        let mut gpu = Headless::new().expect("a usable GPU adapter is mandatory");
        let mut doc = eighteen_pairs();
        let mut clock = 0.0;
        let first = doc.dom.commit();
        assert_eq!(
            bakes_on_each_render(&mut gpu, &first, &mut clock, 3),
            [0, 18, 0]
        );
        let second_renders: Vec<u64> = (0..13)
            .map(|_| {
                let next = recommit(&mut doc);
                let bakes = bakes_on_each_render(&mut gpu, &next, &mut clock, 3);
                assert_eq!(
                    bakes[0] + bakes[2],
                    0,
                    "a commit predicted to render three times bakes on its second render only"
                );
                bakes[1]
            })
            .collect();
        assert_eq!(
            second_renders,
            [18, 18, 18, 18, 18, 18, 18, 18, 18, 8, 6, 6, 6],
            "commits every third render bake the whole screen until the allowance the first \
             render filled is spent, then the six tiles three frames regain"
        );
    }

    fn visible_tile_bytes(frame: &crate::visual::CommittedFrame) -> u64 {
        let sampled = frame.sample_composed_animations(&|_| None, None);
        super::collect_visible_tiles(frame, (400, 400), &[], &|_| None, &sampled, 8192)
            .iter()
            .map(|tile| {
                u64::from(tile.width + 2 * super::TILE_APRON_PX)
                    * u64::from(tile.height + 2 * super::TILE_APRON_PX)
                    * super::BYTES_PER_TEXEL
            })
            .sum()
    }

    #[test]
    fn the_free_list_holds_only_textures_the_next_commit_that_bakes_can_take() {
        let mut gpu = Headless::new().expect("a usable GPU adapter is mandatory");
        let mut doc = clipped_pairs(&["dot"; 6]);
        doc.add_css(
            "page.next { background: #f1f5f9; }
             page.wide .dot { width: 30px; }
             page.empty .clip { display: none; }",
        );
        doc.dom.render();
        let root = doc.root;
        let held = |gpu: &Headless| {
            (
                gpu.fragment_textures().free_tiles(),
                gpu.fragment_textures().resident_bytes(),
            )
        };
        let mut clock = 0.0;

        let narrow = doc.dom.commit();
        let narrow_bytes = visible_tile_bytes(&narrow);
        assert_eq!(
            bakes_on_each_render(&mut gpu, &narrow, &mut clock, 3),
            [0, 6, 0]
        );
        let same_sizes = recommit(&mut doc);
        assert_eq!(
            bakes_on_each_render(&mut gpu, &same_sizes, &mut clock, 1),
            [0]
        );
        assert_eq!(held(&gpu), (6, narrow_bytes), "the six tiles are recycled");
        assert_eq!(
            bakes_on_each_render(&mut gpu, &same_sizes, &mut clock, 2),
            [6, 0]
        );
        assert_eq!(
            held(&gpu),
            (0, narrow_bytes),
            "a commit with the same tile sizes bakes into the recycled textures"
        );

        doc.dom.add_class(root, "wide");
        let wide = doc.dom.commit();
        let wide_bytes = visible_tile_bytes(&wide);
        assert!(wide_bytes > narrow_bytes, "the wide tiles are larger");
        assert_eq!(bakes_on_each_render(&mut gpu, &wide, &mut clock, 1), [0]);
        set_allowance(&mut gpu, 0);
        assert_eq!(bakes_on_each_render(&mut gpu, &wide, &mut clock, 1), [2]);
        assert_eq!(
            held(&gpu),
            (6, narrow_bytes + wide_bytes / 3),
            "a commit with tiles still to bake keeps the textures it might take"
        );
        let wide_again = recommit(&mut doc);
        assert_eq!(
            bakes_on_each_render(&mut gpu, &wide_again, &mut clock, 1),
            [0]
        );
        assert_eq!(
            held(&gpu),
            (2, wide_bytes / 3),
            "a commit change releases the textures the commit that baked did not take"
        );
        assert_eq!(
            bakes_on_each_render(&mut gpu, &wide_again, &mut clock, 2),
            [0, 6]
        );
        assert_eq!(
            held(&gpu),
            (0, wide_bytes),
            "it takes the two recycled textures and allocates four"
        );

        let rendered_once = recommit(&mut doc);
        assert_eq!(
            bakes_on_each_render(&mut gpu, &rendered_once, &mut clock, 1),
            [0]
        );
        let after_it = recommit(&mut doc);
        assert_eq!(
            bakes_on_each_render(&mut gpu, &after_it, &mut clock, 1),
            [0]
        );
        assert_eq!(
            held(&gpu),
            (6, wide_bytes),
            "a commit that baked nothing leaves the free list to the next"
        );
        assert_eq!(
            bakes_on_each_render(&mut gpu, &after_it, &mut clock, 1),
            [6]
        );
        assert_eq!(held(&gpu), (0, wide_bytes));

        doc.dom.add_class(root, "empty");
        let empty = doc.dom.commit();
        assert_eq!(
            bakes_on_each_render(&mut gpu, &empty, &mut clock, 3),
            [0, 0, 0]
        );
        assert_eq!(
            held(&gpu),
            (0, 0),
            "a commit with nothing left to bake releases the free list"
        );
    }

    #[test]
    fn a_pause_refills_the_allowance_for_the_same_commit_and_the_next() {
        let mut gpu = Headless::new().expect("a usable GPU adapter is mandatory");
        let mut doc = clipped_pairs(&["dot"; 26]);
        let mut clock = 0.0;
        let frame = doc.dom.commit();
        assert_eq!(bakes_on_each_render(&mut gpu, &frame, &mut clock, 1), [0]);
        set_allowance(&mut gpu, 0);
        assert_eq!(
            bakes_on_each_render(&mut gpu, &frame, &mut clock, 3),
            [2, 2, 2]
        );
        clock += PAUSE;
        assert_eq!(
            bakes_on_each_render(&mut gpu, &frame, &mut clock, 2),
            [20, 0],
            "the first render after a pause bakes the 20 tiles left"
        );

        let mut gpu = Headless::new().expect("a usable GPU adapter is mandatory");
        let mut doc = eighteen_pairs();
        let mut clock = 0.0;
        let first = doc.dom.commit();
        assert_eq!(
            bakes_on_each_render(&mut gpu, &first, &mut clock, 3),
            [0, 18, 0]
        );
        set_allowance(&mut gpu, 0);
        clock += PAUSE;
        let second = recommit(&mut doc);
        assert_eq!(
            bakes_on_each_render(&mut gpu, &second, &mut clock, 2),
            [0, 18],
            "a commit made after a pause bakes the whole screen on its second render"
        );
    }

    #[test]
    fn a_commit_whose_predecessor_rendered_twice_bakes_nothing_on_its_second_render() {
        let mut gpu = Headless::new().expect("a usable GPU adapter is mandatory");
        let mut doc = eighteen_pairs();
        let mut clock = 0.0;
        let first = doc.dom.commit();
        assert_eq!(
            bakes_on_each_render(&mut gpu, &first, &mut clock, 2),
            [0, 18]
        );
        for _ in 0..3 {
            let next = recommit(&mut doc);
            assert_eq!(
                bakes_on_each_render(&mut gpu, &next, &mut clock, 2),
                [0, 0],
                "a commit predicted to render twice bakes no tile for its last render"
            );
            assert_eq!(gpu.fragment_textures().resident_tiles(), 0);
        }
    }

    #[test]
    fn a_commit_that_outlasts_its_short_lived_predecessor_bakes_again() {
        let mut gpu = Headless::new().expect("a usable GPU adapter is mandatory");
        let mut doc = eighteen_pairs();
        let mut clock = 0.0;
        let first = doc.dom.commit();
        assert_eq!(
            bakes_on_each_render(&mut gpu, &first, &mut clock, 2),
            [0, 18]
        );
        set_allowance(&mut gpu, 0);
        let second = recommit(&mut doc);
        assert_eq!(
            bakes_on_each_render(&mut gpu, &second, &mut clock, 5),
            [0, 0, 6, 2, 2],
            "the third render outlasts the predecessor's two and bakes the six tiles three \
             frames regained"
        );
    }

    #[test]
    fn a_render_predicted_to_be_its_commits_last_draws_the_tiles_its_commit_baked() {
        let mut gpu = Headless::new().expect("a usable GPU adapter is mandatory");
        let mut doc = eighteen_pairs();
        let mut clock = 0.0;
        let first = doc.dom.commit();
        assert_eq!(
            bakes_on_each_render(&mut gpu, &first, &mut clock, 3),
            [0, 18, 0]
        );
        set_allowance(&mut gpu, 0);
        let second = recommit(&mut doc);
        assert_eq!(
            bakes_on_each_render(&mut gpu, &second, &mut clock, 2),
            [0, 4]
        );
        let sampled = second.sample_composed_animations(&|_| None, None);
        clock += FRAME;
        let plan = gpu
            .prepare_fragments(&second, (400, 400), &[], &|_| None, &sampled, clock)
            .expect("prepare")
            .to_owned_plan();
        assert_eq!(
            gpu.fragment_textures().bakes(),
            22,
            "the third render, predicted to be the commit's last, bakes nothing"
        );
        assert_eq!(
            plan.tiles.len(),
            4,
            "its plan draws the four tiles the second render baked"
        );
        let mut baked_scene = DisplayList::new();
        second.compose_target_with_fragments_into(
            &mut baked_scene,
            (400, 400),
            &[],
            &[],
            &[],
            plan.as_ref(),
            &|_| None,
            &sampled,
        );
        let mut raw_scene = DisplayList::new();
        second.compose_target_with_animations_into(
            &mut raw_scene,
            (400, 400),
            &[],
            &[],
            &[],
            &|_| None,
            &sampled,
        );
        let actual = gpu
            .render(&baked_scene, 400, 400, Color::WHITE)
            .expect("baked render");
        let expected = gpu
            .render(&raw_scene, 400, 400, Color::WHITE)
            .expect("raw render");
        assert_within_one(&actual, &expected, "the predicted last render");
    }

    #[test]
    fn a_fragment_split_by_the_bake_allowance_draws_its_unbaked_row_as_vectors() {
        let mut gpu = Headless::new().expect("a usable GPU adapter is mandatory");
        let mut doc = clipped_pairs(&["dot"; 7]);
        doc.add_css(
            ".scroller { display: flex; flex-direction: column; flex-shrink: 0; height: 300px;
                         overflow-y: scroll; }
             .strip { flex-shrink: 0; width: 360px; margin-left: 20px; border-radius: 40px; }
             .upper { height: 500px; background: #16a34a; }
             .lower { height: 100px; background: #7c3aed; }",
        );
        let root = doc.root;
        let scroller = doc.el(root, "view.scroller");
        doc.el(scroller, "view.strip.upper");
        doc.el(scroller, "view.strip.lower");
        doc.dom.render();
        let frame = doc.dom.commit();
        let offset = |slot: &crate::visual::ScrollSlot| {
            (slot.node == scroller).then_some(Vector2D::new(0.0, 280.0))
        };
        let sampled = frame.sample_composed_animations(&offset, None);
        let visible =
            super::collect_visible_tiles(&frame, (400, 400), &[], &offset, &sampled, 8192);
        assert_eq!(
            visible.len(),
            9,
            "seven single-tile pairs and two rows of the scroller's fragment"
        );
        let scroller_fragment = visible[7].fragment;
        assert_eq!(
            visible[7..]
                .iter()
                .map(|tile| (tile.fragment, tile.col, tile.row))
                .collect::<Vec<_>>(),
            [(scroller_fragment, 0, 0), (scroller_fragment, 0, 1)],
            "the scroller's fragment shows rows 0 and 1, last in draw order"
        );

        let mut bakes = Vec::new();
        let mut in_plan = Vec::new();
        let mut pixels = Vec::new();
        let mut clock = 0.0;
        for render in 1..=4 {
            if render == 2 {
                set_allowance(&mut gpu, 6);
            }
            clock += FRAME;
            let plan = gpu
                .prepare_fragments(&frame, (400, 400), &[], &offset, &sampled, clock)
                .expect("prepare")
                .to_owned_plan();
            bakes.push(gpu.fragment_textures().bakes());
            in_plan.push(
                visible
                    .iter()
                    .map(|tile| {
                        plan.fragments
                            .get(tile.fragment as usize)
                            .and_then(Option::as_ref)
                            .and_then(|baked| baked.lookup(&plan.tiles, tile.col, tile.row))
                            .is_some()
                    })
                    .collect::<Vec<bool>>(),
            );
            let mut scene = DisplayList::new();
            frame.compose_target_with_fragments_into(
                &mut scene,
                (400, 400),
                &[],
                &[],
                &[],
                plan.as_ref(),
                &offset,
                &sampled,
            );
            pixels.push(gpu.render(&scene, 400, 400, Color::WHITE).expect("render"));
        }
        assert_eq!(
            bakes,
            [0, 8, 9, 9],
            "the second render spends an allowance of eight, the third bakes the last tile from \
             the two a frame regains, the fourth none"
        );
        let mut split = [true; 9];
        split[8] = false;
        assert_eq!(
            in_plan,
            [[false; 9], split, [true; 9], [true; 9]],
            "the second render's plan holds the pairs and row 0 of the scroller's fragment, \
             not row 1"
        );
        let every_tile_baked = pixels.last().expect("four renders ran");
        for (render, drawn) in pixels.iter().enumerate().take(3) {
            assert_within_one(
                drawn,
                every_tile_baked,
                &format!(
                    "render {} against the render with every tile baked",
                    render + 1
                ),
            );
        }
    }

    #[test]
    fn huge_sparse_fragment_bounds_keep_plan_and_work_proportional_to_viewport() {
        let mut gpu = Headless::new().expect("a usable GPU adapter is mandatory");
        let mut doc = Doc::with_css(
            "page { display: flex; width: 400px; height: 400px; background: white; }
             .scroller { display: flex; flex-direction: column; width: 400px; height: 400px;
                         overflow: scroll; position: relative; }
             .near { width: 120px; height: 80px; background: #2563eb; border-radius: 6px;
                     flex-shrink: 0; }
             .far { position: absolute; left: 999900px; top: 999900px;
                    width: 100px; height: 100px; background: #dc2626; }",
        );
        let root = doc.root;
        let scroller = doc.el(root, "view");
        doc.dom.add_class(scroller, "scroller");
        let near = doc.el(scroller, "view");
        doc.dom.add_class(near, "near");
        let far = doc.el(scroller, "view");
        doc.dom.add_class(far, "far");
        doc.dom.render();
        let frame = doc.dom.commit();

        let offset = |slot: &crate::visual::ScrollSlot| {
            (slot.node == scroller).then_some(Vector2D::new(0.0, 12.0))
        };
        let sampled = frame.sample_composed_animations(&offset, None);
        let _ = gpu
            .prepare_fragments(&frame, (400, 400), &[], &offset, &sampled, 0.0)
            .expect("frame 1");
        let plan = gpu
            .prepare_fragments(&frame, (400, 400), &[], &offset, &sampled, 0.0)
            .expect("frame 2")
            .to_owned_plan();
        assert!(
            plan.tiles.len() <= 2,
            "sparse plan must only hold visible baked tiles, not the full 1M×1M grid: {}",
            plan.tiles.len()
        );

        let mut baked_scene = DisplayList::new();
        frame.compose_target_with_fragments_into(
            &mut baked_scene,
            (400, 400),
            &[],
            &[],
            &[],
            plan.as_ref(),
            &offset,
            &sampled,
        );
        let mut raw_scene = DisplayList::new();
        frame.compose_target_with_animations_into(
            &mut raw_scene,
            (400, 400),
            &[],
            &[],
            &[],
            &offset,
            &sampled,
        );
        let actual = gpu
            .render(&baked_scene, 400, 400, Color::WHITE)
            .expect("baked render");
        let expected = gpu
            .render(&raw_scene, 400, 400, Color::WHITE)
            .expect("raw render");
        assert_eq!(actual, expected);
    }

    #[test]
    fn fractional_half_pixel_scroll_across_tile_seam_leaves_no_background_bleed() {
        let mut gpu = Headless::new().expect("a usable GPU adapter is mandatory");
        let mut doc = Doc::with_css(
            "page { display: flex; width: 400px; height: 400px; background: #ff0000; }
             .scroller { display: flex; flex-direction: column; width: 400px; height: 400px;
                         overflow-y: scroll; }
             .strip { width: 360px; height: 700px; margin-left: 20px; background: #0000ff;
                      flex-shrink: 0; }",
        );
        let root = doc.root;
        let scroller = doc.el(root, "view");
        doc.dom.add_class(scroller, "scroller");
        for _ in 0..2 {
            let strip = doc.el(scroller, "view");
            doc.dom.add_class(strip, "strip");
        }
        doc.dom.render();
        let frame = doc.dom.commit();
        let red = Color::from_rgb8(255, 0, 0);

        let zero = |slot: &crate::visual::ScrollSlot| {
            (slot.node == scroller).then_some(Vector2D::new(0.0, 0.0))
        };
        let sampled0 = frame.sample_composed_animations(&zero, None);
        let _ = gpu
            .prepare_fragments(&frame, (400, 400), &[], &zero, &sampled0, 0.0)
            .expect("frame 1");

        // Scroll offsets that place the y=510 tile boundary right inside the 400px viewport
        // at half-pixel and quarter-pixel device Y coordinates (e.g. 510 - 310.5 = 199.5).
        for scroll_y in [310.5_f32, 310.25, 310.75] {
            let offset = move |slot: &crate::visual::ScrollSlot| {
                (slot.node == scroller).then_some(Vector2D::new(0.0, scroll_y))
            };
            let sampled = frame.sample_composed_animations(&offset, None);
            let plan = gpu
                .prepare_fragments(&frame, (400, 400), &[], &offset, &sampled, 0.0)
                .expect("prepare")
                .to_owned_plan();
            assert!(
                plan.tiles.len() >= 2,
                "both tiles flanking the y=510 seam must be baked at scroll_y={scroll_y}"
            );
            let mut scene = DisplayList::new();
            frame.compose_target_with_fragments_into(
                &mut scene,
                (400, 400),
                &[],
                &[],
                &[],
                plan.as_ref(),
                &offset,
                &sampled,
            );
            let pixels = gpu.render(&scene, 400, 400, red).expect("render");
            for y in 40..360_usize {
                let idx = (y * 400 + 200) * 4;
                let px = &pixels[idx..idx + 4];
                assert_eq!(
                    px,
                    [0, 0, 255, 255],
                    "red background bled through tile seam at scroll_y={scroll_y}, y={y}: {px:?}"
                );
            }
        }
    }

    #[test]
    fn fractional_half_pixel_card_list_scroll_matches_raw_replay() {
        let mut gpu = Headless::new().expect("a usable GPU adapter is mandatory");
        let (mut list_doc, list_scroller) = scrollable_card_list(30);
        let list_frame = list_doc.dom.commit();
        let half = |slot: &crate::visual::ScrollSlot| {
            (slot.node == list_scroller).then_some(Vector2D::new(0.0, 310.5))
        };
        let sampled = list_frame.sample_composed_animations(&half, None);
        let _ = gpu
            .prepare_fragments(&list_frame, (400, 400), &[], &half, &sampled, 0.0)
            .expect("frame 1");
        let plan = gpu
            .prepare_fragments(&list_frame, (400, 400), &[], &half, &sampled, 0.0)
            .expect("frame 2")
            .to_owned_plan();
        let mut baked_scene = DisplayList::new();
        list_frame.compose_target_with_fragments_into(
            &mut baked_scene,
            (400, 400),
            &[],
            &[],
            &[],
            plan.as_ref(),
            &half,
            &sampled,
        );
        let mut raw_scene = DisplayList::new();
        list_frame.compose_target_with_animations_into(
            &mut raw_scene,
            (400, 400),
            &[],
            &[],
            &[],
            &half,
            &sampled,
        );
        let actual = gpu
            .render(&baked_scene, 400, 400, Color::WHITE)
            .expect("baked");
        let expected = gpu.render(&raw_scene, 400, 400, Color::WHITE).expect("raw");
        let max_diff = actual
            .iter()
            .zip(&expected)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(0);
        assert!(
            max_diff <= 2,
            "fractional scroll across tile seam stays close to raw vectors (max_diff={max_diff})"
        );
    }

    #[test]
    fn rotated_single_tile_and_multi_tile_fragments_leave_no_tile_seams() {
        let mut gpu = Headless::new().expect("a usable GPU adapter is mandatory");
        let red = Color::from_rgb8(255, 0, 0);

        // (a) Single-tile rotated fragment: baked into 1 aproned tile, zero internal seam.
        let mut single = Doc::with_css(
            "@keyframes spin { from { transform: rotate(0deg); } to { transform: rotate(14deg); } }
             page { display: flex; width: 400px; height: 400px; background: #ff0000; }
             .box { width: 200px; height: 200px; margin: 100px; background: #0000ff;
                    animation: spin 1s linear forwards; }
             .inner { width: 100px; height: 100px; background: #0000ff; }",
        );
        let root = single.root;
        let single_box = single.el(root, "view");
        single.dom.add_class(single_box, "box");
        let single_inner = single.el(single_box, "view");
        single.dom.add_class(single_inner, "inner");
        single.dom.render();
        let _ = single.dom.advance_animations(0.0);
        let single_frame = single.dom.commit();
        let sampled = single_frame.sample_composed_animations(&|_| None, Some(0.5));
        let _ = gpu
            .prepare_fragments(&single_frame, (400, 400), &[], &|_| None, &sampled, 0.0)
            .expect("frame 1");
        let plan = gpu
            .prepare_fragments(&single_frame, (400, 400), &[], &|_| None, &sampled, 0.0)
            .expect("frame 2")
            .to_owned_plan();
        assert_eq!(
            plan.tiles.len(),
            1,
            "single-tile rotated fragment bakes 1 tile"
        );
        let mut scene = DisplayList::new();
        single_frame.compose_target_with_fragments_into(
            &mut scene,
            (400, 400),
            &[],
            &[],
            &[],
            plan.as_ref(),
            &|_| None,
            &sampled,
        );
        let pixels = gpu.render(&scene, 400, 400, red).expect("render");
        for y in 150..250_usize {
            let idx = (y * 400 + 200) * 4;
            assert_eq!(&pixels[idx..idx + 4], [0, 0, 255, 255]);
        }

        // (b) Multi-tile rotated fragment (> 510px tall): skips tile baking so no diagonal seam
        // appears.
        let mut multi = Doc::with_css(
            "@keyframes spin { from { transform: rotate(0deg); } to { transform: rotate(14deg); } }
             page { display: flex; width: 400px; height: 800px; background: #ff0000; }
             .tall { width: 200px; height: 1200px; margin-left: 100px; background: #0000ff;
                     animation: spin 1s linear forwards; }
             .inner { width: 200px; height: 600px; background: #0000ff; }",
        );
        let mroot = multi.root;
        let tall = multi.el(mroot, "view");
        multi.dom.add_class(tall, "tall");
        let inner = multi.el(tall, "view");
        multi.dom.add_class(inner, "inner");
        multi.dom.render();
        let _ = multi.dom.advance_animations(0.0);
        let multi_frame = multi.dom.commit();
        let sampled = multi_frame.sample_composed_animations(&|_| None, Some(0.5));
        for render in ["frame 1", "frame 2"] {
            let _ = gpu
                .prepare_fragments(&multi_frame, (400, 800), &[], &|_| None, &sampled, 0.0)
                .expect(render);
        }
        let plan = gpu
            .prepare_fragments(&multi_frame, (400, 800), &[], &|_| None, &sampled, 0.0)
            .expect("frame 3")
            .to_owned_plan();
        assert!(
            plan.tiles.is_empty(),
            "rotated multi-tile fragment must fall back to vectors instead of baking seamed tiles"
        );
        let mut scene = DisplayList::new();
        multi_frame.compose_target_with_fragments_into(
            &mut scene,
            (400, 800),
            &[],
            &[],
            &[],
            plan.as_ref(),
            &|_| None,
            &sampled,
        );
        let pixels = gpu.render(&scene, 400, 800, red).expect("render");
        for y in 120..680_usize {
            let idx = (y * 400 + 200) * 4;
            assert_eq!(
                &pixels[idx..idx + 4],
                [0, 0, 255, 255],
                "no red diagonal seam at y={y}"
            );
        }
    }

    #[test]
    fn a_bgra8_target_bakes_its_tiles_in_its_own_format_and_draws_what_rgba8_draws() {
        use std::sync::Arc;

        use super::FragmentTextures;
        use crate::render::gpu::{SharedGpu, read_texture, readback_target};
        use crate::render::raster::Raster;

        const BGRA: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8Unorm;
        let gpu = SharedGpu::private();
        let mut rgba = Headless::on(Arc::clone(&gpu));
        let mut bgra = Raster::new(&gpu, BGRA);
        let mut tiles = FragmentTextures::default();
        let (target, view) = readback_target(&gpu.device, (400, 400), BGRA, "bgra8 test target");
        let built = gpu.raster.built_renderers();
        assert_eq!(built, 2, "one renderer for each target");

        let (mut doc, scroller) = scrollable_card_list(30);
        let frame = doc.dom.commit();
        for y in [0.0, 16.0, 640.0] {
            let offset = move |slot: &crate::visual::ScrollSlot| {
                (slot.node == scroller).then_some(Vector2D::new(0.0, y))
            };
            let sampled = frame.sample_composed_animations(&offset, None);
            let compose = |plan: super::FragmentPlan<'_>| {
                let mut scene = DisplayList::new();
                frame.compose_target_with_fragments_into(
                    &mut scene,
                    (400, 400),
                    &[],
                    &[],
                    &[],
                    plan,
                    &offset,
                    &sampled,
                );
                scene
            };
            let plan = rgba
                .prepare_fragments(&frame, (400, 400), &[], &offset, &sampled, 0.0)
                .expect("prepare the Rgba8Unorm tiles")
                .to_owned_plan();
            let expected = rgba
                .render(&compose(plan.as_ref()), 400, 400, Color::WHITE)
                .expect("render the Rgba8Unorm frame");
            let plan = tiles
                .prepare(
                    &mut bgra,
                    &gpu,
                    &frame,
                    (400, 400),
                    &[],
                    &offset,
                    &sampled,
                    0.0,
                )
                .expect("prepare the Bgra8Unorm tiles")
                .to_owned_plan();
            bgra.render_to_texture(&compose(plan.as_ref()), &view, 400, 400, Color::WHITE)
                .expect("render the Bgra8Unorm frame");
            let drawn = read_texture(&gpu, &target, 400, 400).expect("read back");
            assert!(drawn == expected, "at {y} px the Bgra8Unorm frame differs");
        }
        assert!(tiles.resident_tiles() >= 1, "the Bgra8Unorm target baked");
        assert_eq!(
            gpu.raster.built_renderers(),
            built,
            "its bakes built no renderer of another format"
        );
    }
}
