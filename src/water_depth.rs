//! Per-cell water depth carving from a chamfer-3-4 distance transform over the LC_WATER mask.

use crate::block_definitions::{
    Block, AIR, BLUE_FLOWER, CLAY, COARSE_DIRT, DEAD_BUSH, DIRT, FERN, GRASS, GRAVEL, KELP,
    KELP_PLANT, LARGE_FERN_LOWER, LARGE_FERN_UPPER, OAK_LEAVES, RED_FLOWER, SAND, SANDSTONE,
    SEAGRASS, SEA_PICKLE, SOUL_SAND, STONE, TALL_GRASS_BOTTOM, TALL_GRASS_TOP,
    TALL_SEAGRASS_BOTTOM, TALL_SEAGRASS_TOP, WATER, WHITE_FLOWER, YELLOW_FLOWER,
};
use crate::coordinate_system::cartesian::{XZBBox, XZPoint};
use crate::floodfill_cache::RoadMaskBitmap;
use crate::ground::Ground;
use crate::land_cover::LC_WATER;
use crate::world_editor::{min_y, terrain_floor_y, WorldEditor};
use rayon::prelude::*;
use std::collections::{HashMap, VecDeque};

/// Flat shoal width in chamfer-DT units; slope only starts past it.
const SHOAL_DT_UNITS: u16 = 9;

/// Chamfer-distance saturation cap for the legacy shoreline-derived field.
const DT_MAX: u8 = u8::MAX;

/// Requested depth fits in a u16 and the full Java extended dimension.
/// Actual placement is additionally limited by the world's bedrock plane.
const MAX_WATER_DEPTH: i32 = 4062;

/// Cap on water sub-rect cells (bounds memory, keeps u32 indices valid); ~1000 km².
const MAX_WATER_FIELD_CELLS: usize = 1_000_000_000;

/// Frontier capacity carried between components; a bigger one gives its buffer back.
const FRONTIER_KEEP: usize = 1 << 16;

#[inline]
fn nibble_get(buf: &[u8], i: usize) -> u8 {
    let byte = buf[i >> 1];
    if i & 1 == 0 {
        byte & 0x0F
    } else {
        byte >> 4
    }
}

#[inline]
fn nibble_set(buf: &mut [u8], i: usize, v: u8) {
    debug_assert!(v < 16, "nibble value {v} out of range");
    let byte = &mut buf[i >> 1];
    if i & 1 == 0 {
        *byte = (*byte & 0xF0) | (v & 0x0F);
    } else {
        *byte = (*byte & 0x0F) | ((v & 0x0F) << 4);
    }
}

#[inline]
fn bit_get(b: &[u64], i: usize) -> bool {
    (b[i >> 6] >> (i & 63)) & 1 == 1
}

#[inline]
fn bit_set(b: &mut [u64], i: usize) {
    b[i >> 6] |= 1u64 << (i & 63);
}

#[inline]
fn for_each_neighbor(idx: usize, w: usize, h: usize, mut f: impl FnMut(usize)) {
    let i = idx % w;
    let j = idx / w;
    if i > 0 {
        f(idx - 1);
    }
    if i + 1 < w {
        f(idx + 1);
    }
    if j > 0 {
        f(idx - w);
    }
    if j + 1 < h {
        f(idx + w);
    }
}

/// Baked per-cell water carve depths over the water sub-rectangle.
pub struct BigWaterField {
    /// Legacy shoreline-distance depth, nibble-packed (0..=6).
    depth: Vec<u8>,
    /// Optional real-world bathymetry depth after compression, two bytes per cell.
    /// A zero entry means that no usable bathymetry sample was available there.
    bathymetry_depth_blocks: Option<Vec<u16>>,
    sea_datum_y: Option<i32>,
    width: usize,
    height: usize,
    min_x: i32,
    min_z: i32,
    /// Whether to add noise-driven dunes, vegetation, and seabed material
    /// patches on top of the depth field. Disabled for data-only bathymetry.
    underwater_detail: bool,
}

impl BigWaterField {
    fn empty() -> Self {
        Self {
            depth: Vec::new(),
            bathymetry_depth_blocks: None,
            sea_datum_y: None,
            width: 0,
            height: 0,
            min_x: 0,
            min_z: 0,
            underwater_detail: true,
        }
    }

    /// Sets whether decorative dunes, vegetation, and material noise are
    /// added after carving. Disabling keeps the seabed at the raw depth field.
    pub fn with_underwater_detail(mut self, enabled: bool) -> Self {
        self.underwater_detail = enabled;
        self
    }

    #[inline]
    fn local_idx(&self, x: i32, z: i32) -> Option<usize> {
        let lx = i64::from(x) - i64::from(self.min_x);
        let lz = i64::from(z) - i64::from(self.min_z);
        if lx < 0 || lz < 0 || lx as usize >= self.width || lz as usize >= self.height {
            return None;
        }
        Some(lz as usize * self.width + lx as usize)
    }

    /// Use a fixed sea datum for measured seabeds; local DEM water surfaces may vary.
    pub(crate) fn with_sea_datum(mut self, datum: Option<i32>) -> Self {
        self.sea_datum_y = datum;
        self
    }

    fn measured_depth_at(&self, x: i32, z: i32) -> Option<i32> {
        let index = self.local_idx(x, z)?;
        let depth = *self.bathymetry_depth_blocks.as_ref()?.get(index)?;
        (depth > 0).then_some(i32::from(depth))
    }

    /// Number of cells with a measured depth and their largest requested carve.
    pub(crate) fn bathymetry_stats(&self) -> (usize, u16) {
        self.bathymetry_depth_blocks
            .as_deref()
            .unwrap_or_default()
            .iter()
            .copied()
            .fold((0, 0), |(count, max), depth| {
                (count + usize::from(depth > 0), max.max(depth))
            })
    }

    /// Carve depth at the cell; 0 outside the water sub-rect.
    #[inline]
    pub fn depth_at(&self, x: i32, z: i32) -> i32 {
        match self.local_idx(x, z) {
            Some(i) => {
                if let Some(bathy) = self.bathymetry_depth_blocks.as_ref() {
                    let compressed = bathy.get(i).copied().unwrap_or(0);
                    if compressed > 0 {
                        return i32::from(compressed);
                    }
                }
                i32::from(nibble_get(&self.depth, i))
            }
            None => 0,
        }
    }

    /// Max depth in the 7x7 around (x, z); proxy for body width. Edge-safe via depth_at.
    pub fn body_max_7x7(&self, x: i32, z: i32) -> i32 {
        let mut m = 0;
        // Scan the whole window: bathymetry depths can exceed the legacy
        // shoreline cap, and MAX_WATER_DEPTH is only the requested-depth limit.
        for dz in -3..=3 {
            for dx in -3..=3 {
                m = m.max(self.depth_at(x + dx, z + dz));
            }
        }
        m
    }
}

/// Map a grid-cell span to the block span that samples into it (a safe superset).
pub(crate) fn grid_span_to_block_span(
    g_lo: usize,
    g_hi: usize,
    world_dim: usize,
    grid_dim: usize,
) -> (i32, i32) {
    if grid_dim <= 1 || world_dim <= 1 {
        return (0, world_dim.saturating_sub(1) as i32);
    }
    let f = (world_dim - 1) as f64 / (grid_dim - 1) as f64;
    let lo = ((g_lo as f64 - 0.5) * f).floor() as i32 - 1;
    let hi = ((g_hi as f64 + 0.5) * f).ceil() as i32 + 1;
    (lo.max(0), hi.min(world_dim as i32 - 1))
}

/// How [`BathymetryGrid::sample_depth_m`] reads the regular depth lattice.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BathymetryInterpolation {
    /// Return the containing cell's value. Piecewise constant, so adjacent
    /// 500 m J-EGG500 cells meet in a vertical step.
    Nearest,
    /// Bilinearly interpolate between cell centres. Smooths the lattice into a
    /// continuous surface while preserving the sampled value at each centre.
    /// Missing corners are excluded and the remaining weights renormalized.
    /// A wholly missing neighbourhood still uses the configured fallback.
    #[default]
    Bilinear,
}

/// Regular bathymetry samples already projected into Arnis world X/Z coordinates.
/// `depth_m` stores positive metres below the local water datum; non-positive or
/// non-finite values are treated as missing data and fall back to the legacy field.
/// Each sample covers a `cell_size_blocks` square in the X/Z plane. For example,
/// a 500 m J-EGG500 cell maps to 500 blocks at the default `scale = 1.0`
/// (one block per metre).
///
/// Samples are addressed by their cell centres. Bilinear interpolation therefore
/// returns exactly the stored value at a cell centre and a weighted blend on the
/// boundary between cells. Missing corners are not zero-depth measurements:
/// their weights are excluded. A neighbourhood with no valid weighted sample
/// returns `None` and keeps the configured fallback water field.
///
/// This type deliberately does not parse J-EGG500/JHA files or perform geographic
/// projection. Convert source coordinates into this world-aligned grid in the
/// data-loading layer, where Arnis' map projection and scale are available.
///
/// A rotated world can attach rotation metadata with
/// [`BathymetryGrid::with_rotation`]. The stored lattice stays in pre-rotation
/// world space, while `sample_depth_m` maps final world X/Z back through the
/// inverse rotation. Keeping the source lattice untouched avoids resampling a
/// rotated 500 m grid into holes.
#[derive(Clone, Debug)]
pub struct BathymetryGrid {
    depth_m: Vec<f32>,
    width: usize,
    height: usize,
    min_x: i32,
    min_z: i32,
    cell_size_blocks: usize,
    interpolation: BathymetryInterpolation,
    rotation: Option<BathymetryRotation>,
    direct: Option<DirectBathymetry>,
}

/// Raw projected J-EGG500 points indexed in native-spacing spatial bins.
/// No nearest-neighbour re-rasterization of source depths in this path.
#[derive(Clone, Debug)]
struct DirectBathymetry {
    bins: HashMap<(i32, i32), Vec<(i32, i32, f32)>>,
    spacing: f64,
}

impl DirectBathymetry {
    fn bin(&self, x: f64, z: f64) -> (i32, i32) {
        ((x / self.spacing).floor() as i32, (z / self.spacing).floor() as i32)
    }
}

/// Rotation applied to the generated world, stored in the form needed to map
/// final world coordinates back into the unrotated bathymetry lattice.
#[derive(Clone, Copy, Debug)]
struct BathymetryRotation {
    center_x: f64,
    center_z: f64,
    /// Sine/cosine of the forward map rotation (positive angle = clockwise).
    sin_r: f64,
    cos_r: f64,
}

impl BathymetryRotation {
    fn new(angle_degrees: f64, center_x: f64, center_z: f64) -> Option<Self> {
        if !angle_degrees.is_finite()
            || angle_degrees.abs() < f64::EPSILON
            || !center_x.is_finite()
            || !center_z.is_finite()
        {
            return None;
        }
        // Matches `rotate_world`: the user-facing angle is clockwise, while the
        // internal XZ rotation formula is counterclockwise.
        let rad = (-angle_degrees).to_radians();
        Some(Self {
            center_x,
            center_z,
            sin_r: rad.sin(),
            cos_r: rad.cos(),
        })
    }

    /// Inverse of the forward XZ rotation used by `rotate_world`.
    #[inline]
    fn inverse(&self, x: f64, z: f64) -> (f64, f64) {
        let dx = x - self.center_x;
        let dz = z - self.center_z;
        (
            dx * self.cos_r - dz * self.sin_r + self.center_x,
            dx * self.sin_r + dz * self.cos_r + self.center_z,
        )
    }
}

impl BathymetryGrid {
    /// Creates a world-X/Z grid. `min_x`/`min_z` mark the near corner of the first
    /// cell, and `cell_size_blocks` is that cell's width in Minecraft X/Z blocks.
    /// Returns an error when dimensions do not match data or cell size is zero.
    pub fn new(
        depth_m: Vec<f32>,
        width: usize,
        height: usize,
        min_x: i32,
        min_z: i32,
        cell_size_blocks: usize,
    ) -> Result<Self, &'static str> {
        let expected = width
            .checked_mul(height)
            .ok_or("bathymetry dimensions overflow")?;
        if width == 0 || height == 0 {
            return Err("bathymetry grid dimensions must be non-zero");
        }
        if cell_size_blocks == 0 {
            return Err("bathymetry cell size must be non-zero");
        }
        // Ensure the block-space extents cannot overflow when queried.
        width
            .checked_mul(cell_size_blocks)
            .ok_or("bathymetry X extent overflow")?;
        height
            .checked_mul(cell_size_blocks)
            .ok_or("bathymetry Z extent overflow")?;
        if depth_m.len() != expected {
            return Err("bathymetry sample count does not match width * height");
        }
        Ok(Self {
            depth_m,
            width,
            height,
            min_x,
            min_z,
            cell_size_blocks,
            interpolation: BathymetryInterpolation::default(),
            rotation: None,
            direct: None,
        })
    }

    /// Selects how the lattice is sampled. Defaults to [`BathymetryInterpolation::Bilinear`].
    pub fn with_interpolation(mut self, interpolation: BathymetryInterpolation) -> Self {
        self.interpolation = interpolation;
        self
    }

    /// Attaches the world rotation used when the grid was generated. Samples are
    /// requested in final world coordinates and inverse-rotated into the stored
    /// pre-rotation lattice. A zero/non-finite angle leaves the grid unrotated.
    pub fn with_rotation(mut self, angle_degrees: f64, center_x: f64, center_z: f64) -> Self {
        self.rotation = BathymetryRotation::new(angle_degrees, center_x, center_z);
        self
    }

    /// Retain the source coordinates for water-aware interpolation during generation.
    pub(crate) fn with_source_points(
        mut self,
        points: impl IntoIterator<Item = (i32, i32, f32)>,
        spacing: f64,
    ) -> Self {
        let mut direct = DirectBathymetry {
            bins: HashMap::new(),
            spacing: spacing.max(1.0),
        };
        for (x, z, depth) in points {
            if depth.is_finite() && depth > 0.0 {
                let key = direct.bin(f64::from(x), f64::from(z));
                direct.bins.entry(key).or_default().push((x, z, depth));
            }
        }
        self.direct = Some(direct);
        self
    }

    /// Inverse-distance interpolation from original projected coordinates.
    /// A compact support of two source spacings prevents distant extrapolation.
    /// The predicate rejects paths crossing known land in the selected world.
    fn direct_depth(
        &self,
        x: i32,
        z: i32,
        visible: impl FnMut(f64, f64) -> bool,
    ) -> Option<(f32, f64)> {
        self.direct_depth_with_radius(x, z, 2, visible)
    }

    fn direct_depth_with_radius(
        &self,
        x: i32,
        z: i32,
        radius_cells: i32,
        mut visible: impl FnMut(f64, f64) -> bool,
    ) -> Option<(f32, f64)> {
        let direct = self.direct.as_ref()?;
        let (mut sx, mut sz) = (f64::from(x), f64::from(z));
        if let Some(rotation) = self.rotation {
            (sx, sz) = rotation.inverse(sx, sz);
        }
        let (bx, bz) = direct.bin(sx, sz);
        let radius = direct.spacing * f64::from(radius_cells);
        let mut nearest = f64::INFINITY;
        let mut nearest_depth = 0.0;
        let mut sum = 0.0;
        let mut weights = 0.0;
        for dz in -radius_cells..=radius_cells {
            for dx in -radius_cells..=radius_cells {
                let Some(points) = direct.bins.get(&(bx + dx, bz + dz)) else {
                    continue;
                };
                for &(px, pz, depth) in points {
                    let (px, pz) = (f64::from(px), f64::from(pz));
                    let r = (px - sx).hypot(pz - sz);
                    if r >= radius {
                        continue;
                    }
                    let (wx, wz) = if let Some(rot) = self.rotation {
                        let dx = px - rot.center_x;
                        let dz = pz - rot.center_z;
                        (dx * rot.cos_r + dz * rot.sin_r + rot.center_x,
                         -dx * rot.sin_r + dz * rot.cos_r + rot.center_z)
                    } else {
                        (px, pz)
                    };
                    if !visible(wx, wz) {
                        continue;
                    }
                    if r < 1e-6 {
                        return Some((depth, 0.0));
                    }
                    if r < nearest {
                        nearest = r;
                        nearest_depth = depth;
                    }
                    let w = (1.0 - r / radius).powi(2) / r.powi(2);
                    sum += w * f64::from(depth);
                    weights += w;
                }
            }
        }
        if weights <= 0.0 {
            return None;
        }
        let depth = match self.interpolation {
            BathymetryInterpolation::Nearest => nearest_depth,
            BathymetryInterpolation::Bilinear => (sum / weights) as f32,
        };
        Some((depth, nearest))
    }

    /// Grid width in cells.
    #[inline]
    #[allow(dead_code)]
    pub fn width(&self) -> usize {
        self.width
    }

    #[allow(dead_code)]
    pub fn height(&self) -> usize {
        self.height
    }

    #[allow(dead_code)]
    pub fn cell_size_blocks(&self) -> usize {
        self.cell_size_blocks
    }

    #[allow(dead_code)]
    pub fn min_x(&self) -> i32 {
        self.min_x
    }

    #[allow(dead_code)]
    pub fn min_z(&self) -> i32 {
        self.min_z
    }

    /// Samples the bathymetry surface at world X/Z, returning metres below the
    /// local water datum, or `None` outside the grid or an all-NoData neighbourhood.
    pub fn sample_depth_m(&self, x: i32, z: i32) -> Option<f32> {
        self.sample_depth_m_at(x as f64, z as f64)
    }

    /// Float version used after inverse-rotating a final world coordinate. The
    /// unrotated path keeps the same integer-grid behaviour as before; the
    /// fractional part only matters for rotated worlds.
    fn sample_depth_m_at(&self, mut x: f64, mut z: f64) -> Option<f32> {
        if let Some(rotation) = self.rotation {
            (x, z) = rotation.inverse(x, z);
        }

        let lx = x - f64::from(self.min_x);
        let lz = z - f64::from(self.min_z);
        let span_x = (self.width * self.cell_size_blocks) as f64;
        let span_z = (self.height * self.cell_size_blocks) as f64;
        if lx < 0.0 || lz < 0.0 || lx >= span_x || lz >= span_z {
            return None;
        }

        match self.interpolation {
            BathymetryInterpolation::Nearest => {
                let cell = self.cell_size_blocks as f64;
                let gx = (lx / cell).floor() as usize;
                let gz = (lz / cell).floor() as usize;
                self.depth_value(gx.min(self.width - 1), gz.min(self.height - 1))
            }
            BathymetryInterpolation::Bilinear => self.sample_depth_m_bilinear(lx, lz),
        }
    }

    #[inline]
    fn depth_value(&self, gx: usize, gz: usize) -> Option<f32> {
        let value = *self.depth_m.get(gz * self.width + gx)?;
        (value.is_finite() && value > 0.0).then_some(value)
    }

    /// Cell centres sit at `(gx + 0.5) * cell_size`, so lattice coordinates are
    /// `offset / cell_size - 0.5`. Clamping the corner indices extends the edge
    /// cells by half a cell; positions outside the grid were rejected by the caller.
    fn sample_depth_m_bilinear(&self, lx: f64, lz: f64) -> Option<f32> {
        let cell = self.cell_size_blocks as f64;
        let fx = lx / cell - 0.5;
        let fz = lz / cell - 0.5;
        let x0 = fx.floor() as isize;
        let z0 = fz.floor() as isize;
        let tx = fx - x0 as f64;
        let tz = fz - z0 as f64;

        let mut sum = 0.0;
        let mut weight_sum = 0.0;
        for (dx, dz, weight) in [
            (0, 0, (1.0 - tx) * (1.0 - tz)),
            (1, 0, tx * (1.0 - tz)),
            (0, 1, (1.0 - tx) * tz),
            (1, 1, tx * tz),
        ] {
            if weight <= 0.0 {
                continue;
            }
            let gx = (x0 + dx).clamp(0, self.width as isize - 1) as usize;
            let gz = (z0 + dz).clamp(0, self.height as isize - 1) as usize;
            if let Some(value) = self.depth_value(gx, gz) {
                // Missing data is not a zero-depth measurement.
                sum += f64::from(value) * weight;
                weight_sum += weight;
            }
        }

        (weight_sum > 0.0).then(|| (sum / weight_sum) as f32)
    }
}

/// Nonlinear real-depth-to-Minecraft-depth mapping.
///
/// Formula: `blocks = blocks_per_log_unit * ln(1 + depth_m / knee_m)`.
/// Larger `knee_m` preserves more separation in deep water; `max_blocks` limits
/// the generated vertical span. Any positive depth maps to at least one block.
#[derive(Clone, Copy, Debug)]
pub struct NonlinearDepthCompression {
    pub knee_m: f32,
    pub blocks_per_log_unit: f32,
    pub max_blocks: u8,
}

impl Default for NonlinearDepthCompression {
    fn default() -> Self {
        Self {
            knee_m: 100.0,
            blocks_per_log_unit: 32.0,
            max_blocks: 120,
        }
    }
}

impl NonlinearDepthCompression {
    /// Compresses positive water depth in metres to an unrounded block count.
    #[inline]
    fn unrounded_blocks(self, depth_m: f32) -> f64 {
        if !depth_m.is_finite()
            || depth_m <= 0.0
            || !self.knee_m.is_finite()
            || self.knee_m <= 0.0
            || !self.blocks_per_log_unit.is_finite()
            || self.blocks_per_log_unit <= 0.0
            || self.max_blocks == 0
        {
            return 0.0;
        }
        let blocks = f64::from(self.blocks_per_log_unit)
            * (f64::from(depth_m) / f64::from(self.knee_m)).ln_1p();
        blocks.min(f64::from(self.max_blocks))
    }

    #[allow(dead_code)]
    pub fn compress_meters(self, depth_m: f32) -> u8 {
        let blocks = self.unrounded_blocks(depth_m);
        if blocks <= 0.0 {
            0
        } else {
            blocks.round().clamp(1.0, f64::from(self.max_blocks)) as u8
        }
    }
}

/// Real-depth-to-block mapping used for J-EGG500 bathymetry.
///
/// The default is [`NonlinearDepthCompression`], which keeps shallow waters
/// readable while compressing deep ocean. [`DepthCompression::linear`] instead
/// maps 1 metre of depth to 1 block per scale unit, capped by the requested-depth
/// limit; the world floor can cap it further when the column is carved.
#[derive(Clone, Copy, Debug)]
pub enum DepthCompression {
    Nonlinear {
        params: NonlinearDepthCompression,
        /// Multiplier applied to the base block count (1.0 = default mapping).
        scale: f64,
    },
    Linear {
        max_blocks: u16,
        /// Multiplier applied to the real depth in metres (1.0 = 1 m = 1 block).
        scale: f64,
    },
}

impl Default for DepthCompression {
    fn default() -> Self {
        Self::Nonlinear {
            params: NonlinearDepthCompression::default(),
            scale: 1.0,
        }
    }
}

impl From<NonlinearDepthCompression> for DepthCompression {
    fn from(params: NonlinearDepthCompression) -> Self {
        Self::Nonlinear { params, scale: 1.0 }
    }
}

impl DepthCompression {
    /// One metre of real depth becomes one block per scale unit, up to the
    /// requested-depth limit.
    #[allow(dead_code)]
    pub const fn linear() -> Self {
        Self::Linear {
            max_blocks: MAX_WATER_DEPTH as u16,
            scale: 1.0,
        }
    }

    /// Linear mapping with a custom depth scale.
    pub fn linear_with_scale(scale: f64) -> Self {
        Self::Linear {
            max_blocks: MAX_WATER_DEPTH as u16,
            scale,
        }
    }

    /// Nonlinear mapping with a custom depth scale.
    pub fn nonlinear_with_scale(scale: f64) -> Self {
        Self::Nonlinear {
            params: NonlinearDepthCompression::default(),
            scale,
        }
    }

    /// Maps metres to blocks, scaling before integer rounding.
    #[inline]
    pub fn compress_meters(self, depth_m: f32) -> u16 {
        let (blocks, scale, limit) = match self {
            Self::Nonlinear { params, scale } => (
                params.unrounded_blocks(depth_m),
                scale,
                (f64::from(params.max_blocks) * scale).min(f64::from(MAX_WATER_DEPTH)),
            ),
            Self::Linear { max_blocks, scale } => (
                f64::from(depth_m),
                scale,
                f64::from(max_blocks).min(f64::from(MAX_WATER_DEPTH)),
            ),
        };
        if !blocks.is_finite()
            || blocks <= 0.0
            || !scale.is_finite()
            || scale <= 0.0
            || limit <= 0.0
        {
            return 0;
        }
        (blocks * scale).round().clamp(1.0, limit.max(1.0).round()) as u16
    }
}

/// Padded block rectangle covering every LC_WATER cell. `None` when there is no
/// water or the area exceeds the carving cap (flat water is used then).
fn water_field_bounds(ground: &Ground, xzbbox: &XZBBox) -> Option<(i32, i32, usize, usize)> {
    let min_x = xzbbox.min_x();
    let max_x = xzbbox.max_x();
    let min_z = xzbbox.min_z();
    let max_z = xzbbox.max_z();

    // Water bbox from the small land-cover grid, avoiding a full-world scan.
    let (wmin_x, wmin_z, wmax_x, wmax_z) = ground.lc_water_block_bounds()?;
    let wmin_x = min_x + wmin_x;
    let wmin_z = min_z + wmin_z;
    let wmax_x = min_x + wmax_x;
    let wmax_z = min_z + wmax_z;

    // Pad by one for the shore ring (clamped); keeps the DT identical to full-bbox.
    let smin_x = (wmin_x - 1).max(min_x);
    let smax_x = (wmax_x + 1).min(max_x);
    let smin_z = (wmin_z - 1).max(min_z);
    let smax_z = (wmax_z + 1).min(max_z);
    let sw = (smax_x - smin_x + 1) as usize;
    let sh = (smax_z - smin_z + 1) as usize;
    // Cap cells to bound memory; above it, render flat water instead of crashing.
    match sw.checked_mul(sh) {
        Some(total) if total <= MAX_WATER_FIELD_CELLS => Some((smin_x, smin_z, sw, sh)),
        _ => {
            eprintln!("Warning: water area too large for depth carving; rendering flat water");
            None
        }
    }
}

/// Run a chamfer DT over the LC_WATER mask and bake per-cell carve depth.
pub fn compute_big_water_field(ground: &Ground, xzbbox: &XZBBox) -> BigWaterField {
    let Some((smin_x, smin_z, sw, sh)) = water_field_bounds(ground, xzbbox) else {
        return BigWaterField::empty();
    };
    let total = sw * sh;
    let min_x = xzbbox.min_x();
    let min_z = xzbbox.min_z();
    let smax_x = smin_x + sw as i32 - 1;
    let smax_z = smin_z + sh as i32 - 1;

    let is_lc_water =
        |x: i32, z: i32| ground.cover_class(XZPoint::new(x - min_x, z - min_z)) == LC_WATER;

    // Seed DT: water = DT_MAX (unreached), shore/land = 0.
    let mut dt = vec![0u8; total];
    for z in smin_z..=smax_z {
        let row = (z - smin_z) as usize * sw;
        for x in smin_x..=smax_x {
            if is_lc_water(x, z) {
                dt[row + (x - smin_x) as usize] = DT_MAX;
            }
        }
    }
    chamfer_3_4_dt(&mut dt, sw, sh);

    // Per-component BFS for the max DT, then a second walk bakes each cell's depth.
    // Levels are held in swapped frontiers, so residency is the perimeter, not the body.
    let mut depth = vec![0u8; total.div_ceil(2)];
    let mut visited = vec![0u64; total.div_ceil(64)];
    let mut baked = vec![0u64; total.div_ceil(64)];
    let mut cur: Vec<u32> = Vec::new();
    let mut next: Vec<u32> = Vec::new();
    for start in 0..total {
        if dt[start] == 0 || bit_get(&visited, start) {
            continue;
        }
        let mut comp_max = 0u8;
        bit_set(&mut visited, start);
        cur.clear();
        cur.push(start as u32);
        while !cur.is_empty() {
            next.clear();
            for &c in &cur {
                let idx = c as usize;
                comp_max = comp_max.max(dt[idx]);
                for_each_neighbor(idx, sw, sh, |n| {
                    if dt[n] != 0 && !bit_get(&visited, n) {
                        bit_set(&mut visited, n);
                        next.push(n as u32);
                    }
                });
            }
            std::mem::swap(&mut cur, &mut next);
        }

        let cm = u16::from(comp_max);
        bit_set(&mut baked, start);
        cur.push(start as u32);
        while !cur.is_empty() {
            next.clear();
            for &c in &cur {
                let idx = c as usize;
                let x = smin_x + (idx % sw) as i32;
                let z = smin_z + (idx / sw) as i32;
                let d = ocean_depth_for_cell(x, z, u16::from(dt[idx]), cm);
                nibble_set(&mut depth, idx, d as u8);
                for_each_neighbor(idx, sw, sh, |n| {
                    if dt[n] != 0 && !bit_get(&baked, n) {
                        bit_set(&mut baked, n);
                        next.push(n as u32);
                    }
                });
            }
            std::mem::swap(&mut cur, &mut next);
        }
        cur.shrink_to(FRONTIER_KEEP);
        next.shrink_to(FRONTIER_KEEP);
    }

    BigWaterField {
        depth,
        bathymetry_depth_blocks: None,
        sea_datum_y: None,
        width: sw,
        height: sh,
        min_x: smin_x,
        min_z: smin_z,
        underwater_detail: true,
    }
}

/// Builds the water sub-rectangle with synthetic shoreline depth left at zero.
/// This keeps water flat when legacy depth is disabled while still giving the
/// bathymetry override pass a frame to write into.
pub fn compute_big_water_field_without_legacy(ground: &Ground, xzbbox: &XZBBox) -> BigWaterField {
    let Some((min_x, min_z, width, height)) = water_field_bounds(ground, xzbbox) else {
        return BigWaterField::empty();
    };
    BigWaterField {
        depth: vec![0u8; (width * height).div_ceil(2)],
        bathymetry_depth_blocks: None,
        sea_datum_y: None,
        width,
        height,
        min_x,
        min_z,
        underwater_detail: true,
    }
}

/// Computes the ordinary water field, then overrides cells with valid bathymetry
/// samples. Cells outside the supplied grid or with no valid sample in their
/// bilinear neighbourhood retain the existing distance-transform result, so
/// partial datasets can be used safely.
pub fn compute_big_water_field_with_bathymetry(
    ground: &Ground,
    xzbbox: &XZBBox,
    bathymetry: &BathymetryGrid,
    compression: impl Into<DepthCompression>,
) -> BigWaterField {
    let mut field = compute_big_water_field(ground, xzbbox);
    apply_bathymetry_overrides(&mut field, ground, xzbbox, bathymetry, compression.into());
    field
}

/// Bathymetry-only water field: the synthetic shoreline base is flat, so cells
/// with no valid J-EGG500 sample in their interpolation neighbourhood stay flat
/// instead of using the legacy estimate.
pub fn compute_big_water_field_with_bathymetry_only(
    ground: &Ground,
    xzbbox: &XZBBox,
    bathymetry: &BathymetryGrid,
    compression: impl Into<DepthCompression>,
) -> BigWaterField {
    let mut field = compute_big_water_field_without_legacy(ground, xzbbox);
    apply_bathymetry_overrides(&mut field, ground, xzbbox, bathymetry, compression.into());
    field
}

/// Vertical relief is scaled around the shallowest available observation,
/// rather than multiplying the common depth offset. Fit the entire range
/// before rasterization so individual deep samples do not saturate.
#[derive(Clone, Copy, Debug)]
struct ReliefProfile {
    min_m: f64,
    anchor: f64,
    effective_scale: f64,
    capacity: u16,
}

impl ReliefProfile {
    fn new(min_m: f32, max_m: f32, requested: f64, capacity: u16) -> Self {
        let min_m = f64::from(min_m);
        let span = (f64::from(max_m) - min_m).max(0.0);
        let capacity = capacity.max(1);
        // Normally keep the shallowest observation at its real depth.
        // Reserve room for relief when the entire selected region is deep.
        let anchor = min_m.min((f64::from(capacity) * 0.25).max(1.0)).max(1.0);
        let effective_scale = if span > 0.0 {
            requested.min((f64::from(capacity) - anchor).max(0.0) / span)
        } else {
            requested
        };
        Self { min_m, anchor, effective_scale, capacity }
    }

    fn depth_at(self, metres: f32) -> u16 {
        (self.anchor + (f64::from(metres) - self.min_m) * self.effective_scale)
            .round()
            .clamp(1.0, f64::from(self.capacity)) as u16
    }
}

/// Two-pass distance-envelope transform. The output never exceeds the
/// measured/target depths. Eight-neighbour differences are at most one
/// block, including at data gaps and at the land-water boundary. No land
/// is excavated and no missing data are presented as measured bathymetry.
fn limit_relief_slopes(depths: &mut [u16], width: usize, height: usize) {
    if width == 0 || height == 0 {
        return;
    }
    for z in 0..height {
        for x in 0..width {
            let i = z * width + x;
            let mut v = depths[i];
            if x > 0 {
                v = v.min(depths[i - 1].saturating_add(1));
            }
            if z > 0 {
                v = v.min(depths[i - width].saturating_add(1));
                if x > 0 {
                    v = v.min(depths[i - width - 1].saturating_add(1));
                }
                if x + 1 < width {
                    v = v.min(depths[i - width + 1].saturating_add(1));
                }
            }
            depths[i] = v;
        }
    }
    for z in (0..height).rev() {
        for x in (0..width).rev() {
            let i = z * width + x;
            let mut v = depths[i];
            if x + 1 < width {
                v = v.min(depths[i + 1].saturating_add(1));
            }
            if z + 1 < height {
                v = v.min(depths[i + width].saturating_add(1));
                if x > 0 {
                    v = v.min(depths[i + width - 1].saturating_add(1));
                }
                if x + 1 < width {
                    v = v.min(depths[i + width + 1].saturating_add(1));
                }
            }
            depths[i] = v;
        }
    }
}

/// Linear exaggeration operates on the actual water cells, not the full
/// degree tile. Missing cells seed the transition at their fallback depth;
/// land seeds it at zero. Both retain their existing generation behavior.
fn apply_linear_relief(
    field: &mut BigWaterField,
    ground: &Ground,
    xzbbox: &XZBBox,
    bathymetry: &BathymetryGrid,
    requested_scale: f64,
    max_blocks: u16,
) {
    let total = field.width * field.height;
    let (off_x, off_z) = (xzbbox.min_x(), xzbbox.min_z());
    let mut min_m = f32::INFINITY;
    let mut max_m = f32::NEG_INFINITY;
    let mut water_cells = 0usize;
    let mut measured_cells = 0usize;
    // A byte per cell distinguishes land, fallback and valid source data.
    let mut kinds = vec![0u8; total];
    for (i, kind) in kinds.iter_mut().enumerate() {
        let x = field.min_x + (i % field.width) as i32;
        let z = field.min_z + (i / field.width) as i32;
        if ground.cover_class(XZPoint::new(x - off_x, z - off_z)) != LC_WATER {
            continue;
        }
        water_cells += 1;
        *kind = 1;
        if let Some(m) = bathymetry.sample_depth_m(x, z) {
            min_m = min_m.min(m);
            max_m = max_m.max(m);
            measured_cells += 1;
            *kind = 2;
        }
    }
    if measured_cells == 0 {
        eprintln!("J-EGG500 relief: 0/{water_cells} water cells covered; using fallback");
        return;
    }
    let floor = terrain_floor_y().max(min_y());
    let capacity = (crate::ground::BATHYMETRY_SEA_LEVEL_Y - floor - 1)
        .clamp(1, MAX_WATER_DEPTH)
        .min(i32::from(max_blocks)) as u16;
    let profile = ReliefProfile::new(min_m, max_m, requested_scale, capacity);
    let mut targets = vec![0u16; total];
    for (i, &kind) in kinds.iter().enumerate() {
        targets[i] = match kind {
            2 => {
                let x = field.min_x + (i % field.width) as i32;
                let z = field.min_z + (i / field.width) as i32;
                // Same immutable grid and coordinates as the first pass.
                bathymetry.sample_depth_m(x, z)
                    .map(|m| profile.depth_at(m))
                    .unwrap_or(1)
            }
            1 => (u16::from(nibble_get(&field.depth, i)) + 1).min(capacity),
            _ => 0,
        };
    }
    // Limit the transition rather than carving a vertical wall down from
    // the shoreline or abruptly falling back to six-block legacy depths.
    let mut depths = targets.clone();
    limit_relief_slopes(&mut depths, field.width, field.height);
    let mut adjusted = 0usize;
    let mut actual_min = u16::MAX;
    let mut actual_max = 0u16;
    for (i, &kind) in kinds.iter().enumerate() {
        if kind != 2 {
            depths[i] = 0; // Never claim fallback or land as source data.
            continue;
        }
        depths[i] = depths[i].max(1);
        adjusted += usize::from(depths[i] < targets[i]);
        actual_min = actual_min.min(depths[i]);
        actual_max = actual_max.max(depths[i]);
    }
    field.bathymetry_depth_blocks = Some(depths);
    eprintln!(
        "J-EGG500 relief: {measured_cells}/{water_cells} water cells covered; source={min_m:.2}..{max_m:.2} m; requested={requested_scale:.3}x; effective={:.3}x; anchor={:.2} blocks; capacity={capacity}; final={actual_min}..{actual_max} blocks; slope-limited cells={adjusted}",
        profile.effective_scale, profile.anchor
    );
    if profile.effective_scale + 1e-9 < requested_scale {
        eprintln!("Warning: J-EGG500 relief scale reduced uniformly to preserve the depth differences within the world floor");
    }
}

// 4-neighbour distance on water only. A land barrier cannot carry a source
// or a coastal estimate into a different water body.
fn coastal_distances(
    mask: &[u8],
    width: usize,
    height: usize,
    seeds: impl IntoIterator<Item = usize>,
    limit: u32,
) -> (Vec<u32>, Vec<u32>) {
    let mut distance = vec![u32::MAX; mask.len()];
    let mut origin = vec![u32::MAX; mask.len()];
    let mut queue = VecDeque::new();
    for i in seeds {
        distance[i] = 0;
        origin[i] = i as u32;
        queue.push_back(i);
    }
    while let Some(i) = queue.pop_front() {
        let d = distance[i];
        if d >= limit {
            continue;
        }
        let source = origin[i];
        for_each_neighbor(i, width, height, |j| {
            if mask[j] == 2 && distance[j] == u32::MAX {
                distance[j] = d + 1;
                origin[j] = source;
                queue.push_back(j);
            }
        });
    }
    (distance, origin)
}

/// One globally fitted shelf profile, preserving relative depth differences.
/// When necessary, remove a common depth offset before reducing the shelf
/// height. Never independently saturate each deep tier at the world floor.
#[derive(Clone, Copy, Debug)]
struct ShelfProfile {
    offset: f64,
    step: f64,
    capacity: u16,
}

impl ShelfProfile {
    fn new(min_tier: f64, max_tier: f64, requested: f64, capacity: u16) -> Self {
        let capacity = capacity.max(1);
        let requested = requested.max(0.1);
        let cap = f64::from(capacity);
        let min_tier = min_tier.max(0.0);
        let max_tier = max_tier.max(min_tier);
        let offset = if (max_tier * requested).round() > cap {
            (min_tier - 1.0).max(0.0)
        } else {
            0.0
        };
        let span = (max_tier - offset).max(1.0);
        let mut step = requested.min(cap / span);
        if requested >= 1.0 && step >= 1.0 && step < requested {
            step = step.floor();
        }
        Self { offset, step, capacity }
    }

    fn depth(self, tier: f64) -> u16 {
        ((tier - self.offset).max(0.0) * self.step)
            .round()
            .clamp(1.0, f64::from(self.capacity)) as u16
    }
}

/// Quantize in source units, never after the vertical exaggeration.
/// Linear mode uses true integer-metre tiers. The ordinary nonlinear
/// mode at scale <= 1 retains the compressed-depth mapping.
fn source_tier(metres: f32, compression: DepthCompression) -> f64 {
    match compression {
        DepthCompression::Linear { .. } => f64::from(metres).max(0.0).round(),
        DepthCompression::Nonlinear { params, .. } => params.unrounded_blocks(metres).max(0.0),
    }
}

/// Replace vertical underwater shelf edges with a one-block-per-block ramp.
///
/// Only nonzero bathymetry columns participate; zero is the existing sentinel
/// for land, missing/legacy-only water or outside the rotated world.
/// On the deeper side of an edge, the ramp is the linear envelope
/// min(original_depth, shallow_depth + water_path_distance).
/// Shallow plateaus are not deepened and distant plateau interiors stay intact.
/// Ascending integer-depth buckets make the result independent of scan order,
/// and four-neighbour propagation cannot jump across a land corner.
///
/// Returns the number of columns changed and the maximum original cardinal
/// step. No additional per-cell distance or depth array is allocated.
fn ramp_shelf_edges(depths: &mut [u16], width: usize, height: usize) -> (usize, u16) {
    if width == 0 || height == 0 || depths.is_empty() {
        return (0, 0);
    }
    debug_assert_eq!(width.checked_mul(height), Some(depths.len()));
    // Bathymetry field allocation is already bounded by the caller.
    debug_assert!(depths.len() <= u32::MAX as usize);
    let max_depth = usize::from(depths.iter().copied().max().unwrap_or(0));
    if max_depth <= 1 {
        return (0, 0);
    }
    let mut buckets: Vec<Vec<u32>> = (0..=max_depth).map(|_| Vec::new()).collect();
    let mut max_original_step = 0u16;

    // Start only from shallow cells next to a vertical step, not every cell.
    // Do not modify the source heights during this discovery pass.
    for i in 0..depths.len() {
        let d = depths[i];
        if d == 0 {
            continue;
        }
        let mut seed = false;
        for_each_neighbor(i, width, height, |j| {
            let other = depths[j];
            if other != 0 {
                max_original_step = max_original_step.max(d.abs_diff(other));
                if other > d.saturating_add(1) {
                    seed = true;
                }
            }
        });
        if seed {
            buckets[usize::from(d)].push(i as u32);
        }
    }
    let mut changed = 0usize;
    for level in 1..max_depth {
        let current = std::mem::take(&mut buckets[level]);
        for index in current {
            let i = index as usize;
            // A lower shelf may already have reached an originally queued cell.
            if usize::from(depths[i]) != level {
                continue;
            }
            let next = (level + 1) as u16;
            for_each_neighbor(i, width, height, |j| {
                if depths[j] != 0 && depths[j] > next {
                    depths[j] = next;
                    changed += 1;
                    buckets[level + 1].push(j as u32);
                }
            });
        }
    }
    (changed, max_original_step)
}

// Sub-block depth units let a ramp span several horizontal blocks per
// vertical block while keeping the integer bucket queue compact.
const RAMP_SUBDIV: u16 = 8;

/// Stable coordinate hash: no runtime random generator or generation-order
/// dependency. Interpolate between lattice points instead of adding per-block
/// white noise, which would make the sea floor look pixelated.
fn ramp_noise_hash(x: i32, z: i32, salt: u32) -> f64 {
    let mut h = (x as u32).wrapping_mul(0x9e3779b1)
        ^ (z as u32).wrapping_mul(0x85ebca77)
        ^ salt;
    h ^= h >> 16;
    h = h.wrapping_mul(0x7feb352d);
    h ^= h >> 15;
    h = h.wrapping_mul(0x846ca68b);
    h ^= h >> 16;
    f64::from(h) / f64::from(u32::MAX)
}

fn ramp_noise(x: i32, z: i32, cell: i32, salt: u32) -> f64 {
    let gx = x.div_euclid(cell);
    let gz = z.div_euclid(cell);
    let smooth = |t: f64| t * t * (3.0 - 2.0 * t);
    let tx = smooth(f64::from(x.rem_euclid(cell)) / f64::from(cell));
    let tz = smooth(f64::from(z.rem_euclid(cell)) / f64::from(cell));
    let a = ramp_noise_hash(gx, gz, salt);
    let b = ramp_noise_hash(gx + 1, gz, salt);
    let c = ramp_noise_hash(gx, gz + 1, salt);
    let d = ramp_noise_hash(gx + 1, gz + 1, salt);
    (a + (b - a) * tx) * (1.0 - tz) + (c + (d - c) * tx) * tz
}

/// Monotone cubic Hermite segment between two adjacent shelf elevations.
/// The two endpoint slopes are independent, so slopes can be asymmetric.
/// Slopes in [0, 1] preserve monotonicity and the original shelf endpoints.
fn shelf_hermite(t: f64, start_slope: f64, end_slope: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    let t2 = t * t;
    let t3 = t2 * t;
    (-2.0 * t3 + 3.0 * t2
        + (t3 - 2.0 * t2 + t) * start_slope
        + (t3 - t2) * end_slope)
        .clamp(0.0, 1.0)
}

/// Include diagonals for a less grid-aligned slope, but never cross a corner
/// where either of its two cardinal neighbours is land or unsupported water.
fn for_each_ramp_neighbor(
    i: usize, w: usize, h: usize, original: &[u16],
    mut f: impl FnMut(usize, bool),
) {
    for_each_neighbor(i, w, h, |j| {
        if original[j] != 0 {
            f(j, false);
        }
    });
    let x = i % w;
    let z = i / w;
    if z > 0 && original[i - w] != 0 {
        if x > 0 && original[i - 1] != 0 && original[i - w - 1] != 0 {
            f(i - w - 1, true);
        }
        if x + 1 < w && original[i + 1] != 0 && original[i - w + 1] != 0 {
            f(i - w + 1, true);
        }
    }
    if z + 1 < h && original[i + w] != 0 {
        if x > 0 && original[i - 1] != 0 && original[i + w - 1] != 0 {
            f(i + w - 1, true);
        }
        if x + 1 < w && original[i + 1] != 0 && original[i + w + 1] != 0 {
            f(i + w + 1, true);
        }
    }
}

/// Naturalise only the transition bands of the already quantized v8 shelves.
/// First propagate a spatially varying sub-block depth envelope, then map
/// transition depths through monotone cubic Hermite curves between actual
/// shelf levels. Wide plateau interiors and all zero sentinels stay intact.
/// The final v9 pass bounds remaining cardinal jumps after voxel rounding.
///
/// Returns (curved cells, safety-adjusted cells, original max cardinal step).
fn naturalize_shelf_edges(
    depths: &mut [u16], width: usize, height: usize, min_x: i32, min_z: i32,
) -> (usize, usize, u16) {
    if width == 0 || height == 0 || depths.is_empty() {
        return (0, 0, 0);
    }
    debug_assert_eq!(width.checked_mul(height), Some(depths.len()));
    debug_assert!(depths.len() <= u32::MAX as usize);
    let max_depth = depths.iter().copied().max().unwrap_or(0);
    if max_depth <= 1 {
        return (0, 0, 0);
    }
    // MAX_WATER_DEPTH * 8 fits in u16. Keep a robust fallback for any
    // future caller that uses a wider depth range.
    let Some(max_tick) = max_depth.checked_mul(RAMP_SUBDIV) else {
        let (changed, step) = ramp_shelf_edges(depths, width, height);
        return (0, changed, step);
    };
    let mut present = vec![false; usize::from(max_depth) + 1];
    let mut max_original_step = 0u16;
    let mut buckets: Vec<Vec<u32>> = (0..=usize::from(max_tick)).map(|_| Vec::new()).collect();
    let mut has_seed = false;
    for i in 0..depths.len() {
        let d = depths[i];
        if d == 0 {
            continue;
        }
        present[usize::from(d)] = true;
        let mut seed = false;
        for_each_neighbor(i, width, height, |j| {
            let other = depths[j];
            if other != 0 {
                max_original_step = max_original_step.max(d.abs_diff(other));
                seed |= other > d.saturating_add(1);
            }
        });
        if seed {
            buckets[usize::from(d * RAMP_SUBDIV)].push(i as u32);
            has_seed = true;
        }
    }
    if !has_seed {
        return (0, 0, max_original_step);
    }
    let levels: Vec<u16> = present.iter().enumerate()
        .filter_map(|(i, &yes)| yes.then_some(i as u16)).collect();
    let mut ticks: Vec<u16> = depths.iter().map(|&d| d * RAMP_SUBDIV).collect();
    // Ramp width varies coherently over tens of blocks, with a smaller
    // secondary wavelength. 3..5 eighth-blocks per cardinal step means
    // about 1.6..2.67 horizontal blocks per vertical block before curvature.
    let position = |i: usize| (
        min_x.saturating_add((i % width) as i32),
        min_z.saturating_add((i / width) as i32),
    );
    for level in 1..usize::from(max_tick) {
        let current = std::mem::take(&mut buckets[level]);
        for index in current {
            let i = index as usize;
            if usize::from(ticks[i]) != level {
                continue;
            }
            let (x, z) = position(i);
            let n = 0.7 * ramp_noise(x, z, 96, 0x2137a9d1)
                + 0.3 * ramp_noise(x, z, 32, 0x8ca52fb3);
            let cardinal = (3.0 + 2.0 * n).round() as usize;
            // 181/128 is a close integer approximation of sqrt(2).
            let diagonal = (cardinal * 181 + 64) / 128;
            for_each_ramp_neighbor(i, width, height, depths, |j, diag| {
                let next = level + if diag { diagonal } else { cardinal };
                if next < usize::from(ticks[j]) {
                    ticks[j] = next as u16;
                    buckets[next].push(j as u32);
                }
            });
        }
    }
    drop(buckets);
    let mut curved = 0usize;
    for (i, d) in depths.iter_mut().enumerate() {
        if *d == 0 || ticks[i] >= *d * RAMP_SUBDIV {
            continue;
        }
        let raw = f64::from(ticks[i]) / f64::from(RAMP_SUBDIV);
        // Use the actual v8 shelf heights, including non-integer effective
        // scale after world-floor fitting; do not assume a nominal 20x.
        let upper = levels.partition_point(|&v| f64::from(v) < raw);
        let target = if upper == 0 {
            levels[0]
        } else if upper == levels.len() {
            *d
        } else {
            let lo = f64::from(levels[upper - 1]);
            let hi = f64::from(levels[upper]);
            let t = (raw - lo) / (hi - lo);
            let (x, z) = position(i);
            // Different starting and ending tangents produce a continuum
            // from near-S curves to asymmetrically eased slopes.
            let salt = u32::from(levels[upper]).wrapping_mul(0x9e3779b1);
            let m0 = 0.05 + 0.85 * ramp_noise(x, z, 113, salt ^ 0x31c18b4f);
            let m1 = 0.05 + 0.85 * ramp_noise(x, z, 79, salt ^ 0x7452d693);
            (lo + (hi - lo) * shelf_hermite(t, m0, m1)).round() as u16
        };
        let target = target.max(1).min(*d);
        if target != *d {
            *d = target;
            curved += 1;
        }
    }
    drop(ticks);
    let (safety_adjusted, _) = ramp_shelf_edges(depths, width, height);
    (curved, safety_adjusted, max_original_step)
}

/// Original sample positions -> compact IDW -> coast constraint -> unrestricted
/// water-only gap extension -> quantized shelves -> natural spline ramps. Depths outside source support
/// are estimates, not additional J-EGG500 observations.
fn apply_coastal_bathymetry(
    field: &mut BigWaterField,
    ground: &Ground,
    xzbbox: &XZBBox,
    bathymetry: &BathymetryGrid,
    compression: DepthCompression,
) {
    let total = field.width * field.height;
    if total == 0 {
        return;
    }
    // Bound the extra full-resolution buffers (approximately 30 bytes/cell
    // at peak, plus the BFS queue). Avoid an unbounded allocation on huge maps.
    if total > 32_000_000 {
        eprintln!("Warning: coastal bathymetry exceeds 32 million cells; use a smaller bbox or horizontal scale. Legacy water retained.");
        return;
    }
    let direct = bathymetry.direct.as_ref().expect("direct source index");
    let (w, h) = (field.width, field.height);
    let (off_x, off_z) = (xzbbox.min_x(), xzbbox.min_z());
    let (min_x, min_z) = (field.min_x, field.min_z);
    let position = |i: usize| (min_x + (i % w) as i32, min_z + (i / w) as i32);
    // 0 = outside generated area; 1 = land; 2 = water.
    let mask: Vec<u8> = (0..total)
        .map(|i| {
            let (x, z) = position(i);
            if !ground.is_in_rotated_bounds(x, z) {
                0
            } else if ground.cover_class(XZPoint::new(x - off_x, z - off_z)) == LC_WATER {
                2
            } else {
                1
            }
        })
        .collect();
    let shore_seeds = (0..total).filter(|&i| {
        if mask[i] != 2 {
            return false;
        }
        let mut land = false;
        for_each_neighbor(i, w, h, |j| land |= mask[j] == 1);
        land
    });
    let (shore, shore_origin) = coastal_distances(&mask, w, h, shore_seeds, u32::MAX);
    drop(shore_origin);
    let mut source = vec![f32::NAN; total];
    let mut coastal = vec![false; total];
    // Sample original coordinates, not a second 500 m grid. Check the
    // intervening water mask at roughly 25 m intervals. Outside-bbox portions
    // cannot be validated; those estimates are reported as uncertain.
    source.par_iter_mut().zip(coastal.par_iter_mut()).enumerate().for_each(
        |(i, (value, estimated))| {
            if mask[i] != 2 {
                return;
            }
            let (x, z) = position(i);
            let visible = |px: f64, pz: f64| {
                let dx = px - f64::from(x);
                let dz = pz - f64::from(z);
                let steps = (dx.hypot(dz) / (direct.spacing / 20.0).max(1.0))
                    .ceil().max(1.0) as usize;
                for step in 1..=steps {
                    let t = step as f64 / steps as f64;
                    let lx = (f64::from(x) + dx * t).round() as i32 - min_x;
                    let lz = (f64::from(z) + dz * t).round() as i32 - min_z;
                    if lx >= 0 && lz >= 0 && (lx as usize) < w && (lz as usize) < h {
                        if mask[lz as usize * w + lx as usize] == 1 {
                            return false;
                        }
                    }
                }
                true
            };
            let mut visible = visible;
            let local = bathymetry.direct_depth(x, z, &mut visible);
            // Long-range interpolation is evaluated at sparse anchors only,
            // avoiding millions of wide spatial-index queries. Those anchors
            // participate in the same water-only gap propagation as local data.
            let anchor_stride = (direct.spacing / 8.0).round().max(1.0) as usize;
            let sample = local.or_else(|| {
                if (i % w) % anchor_stride == 0 && (i / w) % anchor_stride == 0 {
                    bathymetry.direct_depth_with_radius(x, z, 8, &mut visible)
                } else {
                    None
                }
            });
            if let Some((m, r)) = sample {
                let coast = f64::from(shore[i]);
                let factor = if r < 1e-6 || shore[i] == u32::MAX {
                    1.0
                } else {
                    (coast / r.min(direct.spacing).max(1.0)).clamp(0.0, 1.0)
                };
                *value = (f64::from(m) * factor) as f32;
                *estimated = factor < 0.999 || local.is_none();
            }
        },
    );
    let water = mask.iter().filter(|&&v| v == 2).count();
    let support = source.iter().filter(|v| v.is_finite()).count();
    let shore_estimated = coastal.iter().filter(|&&v| v).count();
    drop(coastal);
    if support == 0 {
        eprintln!("Warning: J-EGG500: no nearby usable samples; sea-level water will use an explicitly estimated coastal profile.");
    }
    // No distance cutoff, no blend back to legacy: every water cell in a
    // component containing source support receives an extrapolated depth.
    let (distance, origin) = coastal_distances(
        &mask, w, h, (0..total).filter(|&i| source[i].is_finite()), u32::MAX,
    );
    let capacity = (crate::ground::BATHYMETRY_SEA_LEVEL_Y - terrain_floor_y().max(min_y()) - 1)
        .clamp(1, MAX_WATER_DEPTH) as u16;
    let mut extended = 0usize;
    let mut synthetic = 0usize;
    let mut inland_legacy = 0usize;
    let datum = crate::ground::BATHYMETRY_SEA_LEVEL_Y;
    // Keep the unquantized source buffer immutable while extrapolating.
    let mut metres_field = vec![f32::NAN; total];
    for i in 0..total {
        if mask[i] != 2 {
            continue;
        }
        let metres = if distance[i] == u32::MAX {
            let (x, z) = position(i);
            let coord = XZPoint::new(x - off_x, z - off_z);
            if (ground.water_level(coord) - datum).abs() > 2 {
                inland_legacy += 1;
                continue;
            }
            // No source-connected observation exists: keep an explicitly
            // synthetic coastal estimate, not a claim of measured relief.
            synthetic += 1;
            if shore[i] == u32::MAX {
                5.0
            } else {
                (5.0 * f64::from(shore[i]) / direct.spacing).min(5.0) as f32
            }
        } else {
            let seed = origin[i] as usize;
            let mut m = source[seed];
            if distance[i] > 0 {
                extended += 1;
                if shore[i] == 0 {
                    m = 0.0;
                } else if shore[i] < shore[seed] && shore[seed] > 0
                    && shore[seed] != u32::MAX
                {
                    m *= shore[i] as f32 / shore[seed] as f32;
                }
            }
            m
        };
        metres_field[i] = metres;
    }
    drop(source);
    drop(distance);
    drop(origin);
    drop(shore);
    drop(mask);
    let (requested, capacity) = match compression {
        DepthCompression::Linear { scale, max_blocks } => (scale, capacity.min(max_blocks)),
        DepthCompression::Nonlinear { scale, .. } => (scale, capacity),
    };
    let mut min_m = f32::INFINITY;
    let mut max_m = f32::NEG_INFINITY;
    let mut min_tier = f64::INFINITY;
    let mut max_tier = f64::NEG_INFINITY;
    for &m in &metres_field {
        if m.is_finite() {
            min_m = min_m.min(m);
            max_m = max_m.max(m);
            let tier = source_tier(m, compression);
            min_tier = min_tier.min(tier);
            max_tier = max_tier.max(tier);
        }
    }
    let mut result = vec![0u16; total];
    let applied = water.saturating_sub(inland_legacy);
    if applied == 0 || !min_tier.is_finite() {
        eprintln!("Warning: J-EGG500 shelves: no sea depths to map");
        return;
    }
    // Keep the requested step whenever it fits. If the entire span cannot
    // fit, a smaller global step retains relief instead of a flat floor.
    let profile = ShelfProfile::new(min_tier, max_tier, requested, capacity);
    let mut histogram = std::collections::BTreeMap::<u16, usize>::new();
    for (i, m) in metres_field.into_iter().enumerate() {
        if !m.is_finite() {
            continue;
        }
        let depth = if requested < 1.0 {
            // Shrinking mode retains sub-metre depth resolution.
            compression.compress_meters(m).max(1).min(capacity.max(1))
        } else {
            profile.depth(source_tier(m, compression))
        };
        result[i] = depth;
        *histogram.entry(depth).or_default() += 1;
    }
    let min_depth = histogram.keys().next().copied().unwrap_or(0);
    let max_depth = histogram.keys().next_back().copied().unwrap_or(0);
    eprintln!(
        "J-EGG500 shelves v8: water={water}, applied={applied}, source-supported={support}, coast/long-range-estimated={shore_estimated}, gap-extended={extended}, synthetic-sea={synthetic}, inland-legacy={inland_legacy}, source-metres={min_m:.3}..{max_m:.3}, source-tiers={min_tier:.1}..{max_tier:.1}, requested-step={requested:.3}, effective-step={:.3}, offset-tiers={:.1}, capacity={capacity}, final={min_depth}..{max_depth} blocks, distinct-shelves={}",
        profile.step, profile.offset, histogram.len()
    );
    if requested >= 1.0 && (profile.step + 1e-9 < requested || profile.offset > 0.0) {
        eprintln!("Warning: J-EGG500 vertical range fitted globally to preserve relief; enable extended Java height to retain absolute depths and requested shelf spacing.");
    }
    if histogram.len() <= 1 {
        eprintln!("Warning: J-EGG500 final field is flat: inspect source-metres, source-tiers, and capacity. Missing source relief cannot be reconstructed as measured data.");
    }
    if synthetic > 0 {
        eprintln!("Warning: {synthetic} sea-level cells have no connected source support; synthetic coastal profile used.");
    }
    if histogram.len() <= 32 {
        eprintln!("J-EGG500 shelf histogram (depth blocks: cells): {histogram:?}");
    }
    // Keep the v8 source tiers, global vertical fit, and histogram intact.
    // Apply the optional visual geometry only after all water depths are mapped.
    // At scale <= 1 the pre-existing non-exaggerated generation is unchanged.
    if requested > 1.0 {
        let (curved, safety_adjusted, max_original_step) =
            naturalize_shelf_edges(&mut result, w, h, min_x, min_z);
        eprintln!(
            "J-EGG500 natural ramps v10: curved-cells={curved}, safety-adjusted-cells={safety_adjusted}, original-max-cardinal-step={max_original_step}, target-max-cardinal-step=1, profile=monotone cubic Hermite, width=1.6..2.67 blocks per vertical block"
        );
    }
    field.bathymetry_depth_blocks = Some(result);
}

fn apply_bathymetry_overrides(
    field: &mut BigWaterField,
    ground: &Ground,
    xzbbox: &XZBBox,
    bathymetry: &BathymetryGrid,
    compression: DepthCompression,
) {
    let total = match field.width.checked_mul(field.height) {
        Some(total) if total > 0 => total,
        _ => return,
    };

    if bathymetry.direct.is_some() {
        apply_coastal_bathymetry(field, ground, xzbbox, bathymetry, compression);
        return;
    }

    // Keep 1:1 and compression modes unchanged. Linear exaggeration uses
    // the relative relief profile and never clips each sample independently.
    if let DepthCompression::Linear { max_blocks, scale } = compression {
        if scale.is_finite() && scale > 1.0 && max_blocks > 0 {
            apply_linear_relief(field, ground, xzbbox, bathymetry, scale, max_blocks);
            return;
        }
    }

    let mut overrides = vec![0u16; total];
    let off_x = xzbbox.min_x();
    let off_z = xzbbox.min_z();
    let mut any_override = false;
    let mut water_cells = 0usize;
    let mut applied_cells = 0usize;
    let mut min_real_depth = f32::INFINITY;
    let mut max_real_depth = f32::NEG_INFINITY;
    for lz in 0..field.height {
        let z = field.min_z + lz as i32;
        for lx in 0..field.width {
            let x = field.min_x + lx as i32;
            let local = XZPoint::new(x - off_x, z - off_z);
            if ground.cover_class(local) != LC_WATER {
                continue;
            }
            water_cells += 1;
            if let Some(depth_m) = bathymetry.sample_depth_m(x, z) {
                let compressed = compression.compress_meters(depth_m);
                if compressed > 0 {
                    overrides[lz * field.width + lx] = compressed;
                    any_override = true;
                    applied_cells += 1;
                    min_real_depth = min_real_depth.min(depth_m);
                    max_real_depth = max_real_depth.max(depth_m);
                }
            }
        }
    }

    if any_override {
        field.bathymetry_depth_blocks = Some(overrides);
        eprintln!(
            "J-EGG500: {applied_cells}/{water_cells} water cells covered; interpolated depths {min_real_depth:.2}..{max_real_depth:.2} m"
        );
    } else {
        eprintln!("J-EGG500: 0/{water_cells} water cells covered by bathymetry");
    }
}

/// In-place two-sweep chamfer-3-4 DT. Input: 0 = shore, `DT_MAX` = water seed.
fn chamfer_3_4_dt(d: &mut [u8], w: usize, h: usize) {
    let step = |v: u8, add: u8| v.saturating_add(add);
    for j in 0..h {
        for i in 0..w {
            let idx = j * w + i;
            if d[idx] == 0 {
                continue;
            }
            let mut best = d[idx];
            if i > 0 {
                best = best.min(step(d[idx - 1], 3));
            }
            if j > 0 {
                best = best.min(step(d[idx - w], 3));
                if i > 0 {
                    best = best.min(step(d[idx - w - 1], 4));
                }
                if i + 1 < w {
                    best = best.min(step(d[idx - w + 1], 4));
                }
            }
            d[idx] = best;
        }
    }
    for j in (0..h).rev() {
        for i in (0..w).rev() {
            let idx = j * w + i;
            if d[idx] == 0 {
                continue;
            }
            let mut best = d[idx];
            if i + 1 < w {
                best = best.min(step(d[idx + 1], 3));
            }
            if j + 1 < h {
                best = best.min(step(d[idx + w], 3));
                if i > 0 {
                    best = best.min(step(d[idx + w - 1], 4));
                }
                if i + 1 < w {
                    best = best.min(step(d[idx + w + 1], 4));
                }
            }
            d[idx] = best;
        }
    }
}

/// Width-tiered max carve depth. Bigger bodies reach a deeper floor.
#[inline]
fn polygon_local_max(component_max_units: u16) -> i32 {
    if component_max_units < 21 {
        2
    } else if component_max_units < 45 {
        3
    } else if component_max_units < 75 {
        4
    } else {
        6
    }
}

/// Depth from an effective DT: local_max * sqrt(dist/span), tier-clamped.
fn depth_from_dt(dt_eff: f64, component_max_units: u16) -> i32 {
    if dt_eff < f64::from(SHOAL_DT_UNITS) {
        return 0;
    }
    let local_max = polygon_local_max(component_max_units);
    let dist_blocks = (dt_eff - f64::from(SHOAL_DT_UNITS)) / 3.0;
    // Sqrt curve: steep near shore, smooth plateau; kills the linear-band terracing.
    let span: f64 = if component_max_units < 21 {
        6.0
    } else if component_max_units < 45 {
        12.0
    } else if component_max_units < 75 {
        20.0
    } else {
        35.0
    };
    let t = (dist_blocks / span).clamp(0.0, 1.0);
    ((f64::from(local_max) * t.sqrt()).floor() as i32).clamp(0, local_max)
}

/// Per-cell carve depth, with deterministic contour wobble on the bank lines.
fn ocean_depth_for_cell(x: i32, z: i32, dt_units: u16, component_max_units: u16) -> i32 {
    if dt_units == 0 {
        return 0;
    }
    let wobble = (crate::ground_generation::value_noise_01(x, z, 12) - 0.5) * 4.0;
    depth_from_dt(f64::from(dt_units) + wobble, component_max_units)
}

/// Safe upper bound on a map's deepest carve, from the pre-repair water mask.
pub fn estimate_max_carve_depth(
    lc_grid: &[Vec<u8>],
    world_width: usize,
    world_height: usize,
) -> i32 {
    let gh = lc_grid.len();
    let gw = lc_grid.first().map_or(0, Vec::len);
    if gw == 0 || gh == 0 {
        return 0;
    }
    let mut dt = vec![0u8; gw * gh];
    let mut any_water = false;
    for (z, row) in lc_grid.iter().enumerate() {
        for (x, &c) in row.iter().enumerate() {
            if c == LC_WATER {
                dt[z * gw + x] = DT_MAX;
                any_water = true;
            }
        }
    }
    if !any_water {
        return 0;
    }
    chamfer_3_4_dt(&mut dt, gw, gh);
    let grid_max_dt = dt.iter().copied().max().unwrap_or(0);
    // Inclusive-span ratio, matching the grid<->block mapping elsewhere (safe upper bound).
    let wr = world_width.saturating_sub(1).max(1) as f64 / gw.saturating_sub(1).max(1) as f64;
    let hr = world_height.saturating_sub(1).max(1) as f64 / gh.saturating_sub(1).max(1) as f64;
    let block_max_dt = f64::from(grid_max_dt) * wr.max(hr).max(1.0);
    let comp_max = block_max_dt.min(f64::from(u16::MAX)) as u16;
    depth_from_dt(block_max_dt + 2.0, comp_max)
}

/// Place the underwater stack: water column, a layered bed, dunes and vegetation.
pub fn carve_water_column(
    editor: &mut WorldEditor,
    x: i32,
    z: i32,
    water_y: i32,
    depth: i32,
    road_mask: &RoadMaskBitmap,
    bwf: &BigWaterField,
) {
    debug_assert!(
        depth <= MAX_WATER_DEPTH,
        "water carve depth {depth} exceeds the max tier {MAX_WATER_DEPTH}"
    );
    // Clamp to the valid tier range, and keep the bed above bedrock.
    let floor = terrain_floor_y().max(min_y());
    if water_y <= floor {
        return;
    }
    // Measured depth is relative to the fixed sea datum. The legacy field
    // counts extra blocks below the local water surface. Convert to its
    // inclusive fill convention so DEM water-level noise cannot shift the bed.
    let extra = if let (Some(datum), Some(measured)) =
        (bwf.sea_datum_y, bwf.measured_depth_at(x, z))
    {
        measured - 1 + water_y - datum
    } else {
        depth
    };
    let depth = extra
        .clamp(0, MAX_WATER_DEPTH)
        .min((water_y - floor - 2).max(0));
    editor.fill_column_absolute(WATER, x, z, water_y - depth, water_y, false);
    clear_stranded_vegetation(editor, x, z, water_y);
    let bed_y = water_y - depth - 1;
    // Raw/estimated bathymetry shelves must not be raised by decorative dunes.
    let underwater_detail = bwf.underwater_detail && bwf.measured_depth_at(x, z).is_none();

    // Keep the bed plain near causeways so blobs/dunes/veg don't clutter piers.
    // Data-only mode skips the bridge probe as well as the decoration.
    let near_bridge = underwater_detail
        && depth >= 2
        && !road_mask.is_empty()
        && bridge_adjacent(road_mask, x, z);

    // Layered bed: gravel base with noise-driven sand/clay/dirt patches over
    // stone. Data-only mode uses a plain depth-keyed material instead.
    let (top_block, under_block) = if !underwater_detail {
        if depth <= 1 {
            (SAND, SANDSTONE)
        } else {
            (GRAVEL, STONE)
        }
    } else {
        match depth {
            0..=1 => (SAND, SANDSTONE),
            2..=6 if near_bridge => {
                if crate::ground_generation::value_noise_01(x, z, 6) < 0.4 && depth <= 3 {
                    (SAND, STONE)
                } else {
                    (GRAVEL, STONE)
                }
            }
            2..=6 => {
                // Coherent jitter breaks concentric depth rings as patches, not speckle.
                let jn = crate::ground_generation::value_noise_01(x + 7, z + 13, 22);
                let jitter = if jn < 0.34 {
                    -1
                } else if jn > 0.66 {
                    1
                } else {
                    0
                };
                let d = (depth + jitter).max(1);
                // Domain-warp the sample coords so patches read organic, not circular.
                let warp_x = crate::ground_generation::value_noise_01(x + 901, z + 33, 52);
                let warp_z = crate::ground_generation::value_noise_01(x + 17, z + 811, 52);
                let wx = x + ((warp_x - 0.5) * 28.0) as i32;
                let wz = z + ((warp_z - 0.5) * 28.0) as i32;
                // Per-block noise, sampled lazily so most cells skip the rare tiers.
                let vn = |dx, dz, s| crate::ground_generation::value_noise_01(wx + dx, wz + dz, s);
                let top = if d <= 1 {
                    SAND
                } else if d == 2 {
                    if vn(53, 97, 56) > 0.50 {
                        SAND
                    } else {
                        GRAVEL
                    }
                } else if d >= 5 && vn(727, 911, 8) > 0.96 {
                    SOUL_SAND
                } else if vn(73, 109, 64) > 0.74 {
                    CLAY
                } else if vn(53, 97, 56) > 0.81 {
                    SAND
                } else if vn(211, 41, 44) > 0.88 {
                    DIRT
                } else if vn(311, 17, 50) > 0.90 {
                    COARSE_DIRT
                } else {
                    GRAVEL
                };
                (top, STONE)
            }
            _ => (GRAVEL, STONE),
        }
    };

    if bed_y > floor {
        editor.set_block_absolute(top_block, x, bed_y, z, None, Some(&[]));
    }
    // Supports the gravity-affected bed; dropped onto bedrock at the lowest carve.
    if bed_y - 1 > floor {
        editor.set_block_absolute(under_block, x, bed_y - 1, z, None, Some(&[]));
    }
    // Backfill stone so neighbour side-faces never expose air under varied beds.
    let fill_to = bed_y - 2;
    let fill_from = (bed_y - 12).max(floor + 1);
    if fill_from <= fill_to {
        editor.fill_column_absolute(STONE, x, z, fill_from, fill_to, true);
    }

    // Dunes return their crest so veg plants on top instead of inside them.
    // 7x7 body max is sampled lazily; depth 1 always yields amp 0, skip it too.
    let bump = if underwater_detail && depth >= 2 && !near_bridge {
        let amp = dune_amp(bwf.body_max_7x7(x, z), depth);
        place_underwater_dunes(editor, x, z, water_y, bed_y, amp, top_block)
    } else {
        0
    };
    if underwater_detail && depth >= 3 && !near_bridge {
        place_underwater_vegetation(editor, x, z, water_y, bed_y + bump, depth);
    }
}

/// Loose plants scattered at ground+1, so removing one strands nothing else.
const SURFACE_VEGETATION: &[Block] = &[
    GRASS,
    TALL_GRASS_BOTTOM,
    TALL_GRASS_TOP,
    FERN,
    LARGE_FERN_LOWER,
    LARGE_FERN_UPPER,
    DEAD_BUSH,
    RED_FLOWER,
    YELLOW_FLOWER,
    BLUE_FLOWER,
    WHITE_FLOWER,
    OAK_LEAVES,
];

/// Strip plants left floating on a freshly carved water surface, leaving piers
/// alone. Reading first avoids filling a section with air per water cell.
fn clear_stranded_vegetation(editor: &mut WorldEditor, x: i32, z: i32, water_y: i32) {
    for y in water_y + 1..=water_y + 2 {
        if editor.get_block_absolute(x, y, z).is_some() {
            editor.set_block_absolute(AIR, x, y, z, Some(SURFACE_VEGETATION), None);
        }
    }
    // A trunk rooted on the new surface has to go whole. Trees are placed
    // before the polygon that floods them, and the land-cover water mask is
    // coarser than the carve, so the guards on the tree paths can miss it.
    if editor
        .get_block_absolute(x, water_y + 1, z)
        .is_some_and(is_trunk)
    {
        clear_tree_from(editor, x, water_y + 1, z);
    }
}

fn is_trunk(block: Block) -> bool {
    let name = block.name();
    name.ends_with("_log") || name.ends_with("_stem")
}

fn is_tree_part(block: Block) -> bool {
    is_trunk(block) || block.name().ends_with("_leaves")
}

/// Largest tree the flood will take out. A giant schematic is well under this,
/// and the cap stops a canopy that touches its neighbour from unzipping a wood.
const MAX_TREE_BLOCKS: usize = 4096;

/// Erase the tree connected to (x, y, z). Clearing only the two plant layers
/// would leave the canopy hanging in the air over the water. Blocks are set to
/// air as they are visited, so a revisit sees air and stops; no visited set.
fn clear_tree_from(editor: &mut WorldEditor, x: i32, y: i32, z: i32) {
    let mut stack = vec![(x, y, z)];
    let mut cleared = 0usize;
    while let Some((cx, cy, cz)) = stack.pop() {
        if cleared >= MAX_TREE_BLOCKS {
            break;
        }
        if !editor
            .get_block_absolute(cx, cy, cz)
            .is_some_and(is_tree_part)
        {
            continue;
        }
        editor.set_block_absolute(AIR, cx, cy, cz, None, Some(&[]));
        cleared += 1;
        for (dx, dy, dz) in [
            (1, 0, 0),
            (-1, 0, 0),
            (0, 1, 0),
            (0, -1, 0),
            (0, 0, 1),
            (0, 0, -1),
        ] {
            stack.push((cx + dx, cy + dy, cz + dz));
        }
    }
}

/// True if any cell in the 5x5 area around (x, z), center excluded, carries a road/bridge.
fn bridge_adjacent(road_mask: &RoadMaskBitmap, x: i32, z: i32) -> bool {
    for dz in -2..=2 {
        for dx in -2..=2 {
            if (dx != 0 || dz != 0) && road_mask.contains(x + dx, z + dz) {
                return true;
            }
        }
    }
    false
}

/// Dune amplitude: target keyed off body width (7x7 BWF max), capped below the surface.
fn dune_amp(body_max: i32, depth: i32) -> i32 {
    // Legacy shoreline-distance depths top out at 6; bathymetry overrides may be deeper.
    let target = match body_max {
        ..=3 => 2,
        4..=5 => 3,
        _ => 4,
    };
    target.min((depth - 1).max(0))
}

/// Width-aware multi-octave dunes 1-4 blocks tall on the bed. Returns the
/// placed crest height. Ported from the Teddy fork.
fn place_underwater_dunes(
    editor: &mut WorldEditor,
    x: i32,
    z: i32,
    water_y: i32,
    bed_y: i32,
    amp: i32,
    bed_block: Block,
) -> i32 {
    if amp <= 0 {
        return 0;
    }
    let warp_x = crate::ground_generation::value_noise_01(x + 901, z + 33, 50);
    let warp_z = crate::ground_generation::value_noise_01(x + 17, z + 811, 50);
    let wx = x + ((warp_x - 0.5) * 30.0) as i32;
    let wz = z + ((warp_z - 0.5) * 30.0) as i32;
    let n_large = crate::ground_generation::value_noise_01(wx + 113, wz + 257, 44) as f32;
    let n_med = crate::ground_generation::value_noise_01(wx + 31, wz + 71, 18) as f32;
    let n_sharp = crate::ground_generation::value_noise_01(wx + 7, wz + 11, 10) as f32;
    let h_f = 0.40 * n_large + 0.30 * n_med + 0.30 * n_sharp;
    if h_f < 0.28 {
        return 0;
    }
    let t = (h_f - 0.28) / 0.72;
    let bump = ((t.powf(0.45) * (amp as f32 + 0.99)).floor() as i32).clamp(1, amp);
    for dy in 1..=bump {
        let y = bed_y + dy;
        if y >= water_y {
            return dy - 1;
        }
        editor.set_block_absolute(bed_block, x, y, z, None, Some(&[]));
    }
    bump
}

/// Clumped underwater vegetation on a carved bed: SEAGRASS/TALL_SEAGRASS/SEA_PICKLE
/// meadows, with rarer KELP columns in deeper water. Ported from the Teddy fork.
fn place_underwater_vegetation(
    editor: &mut WorldEditor,
    x: i32,
    z: i32,
    water_y: i32,
    bed_top: i32,
    depth: i32,
) {
    // Two decorrelated noise fields gate clumpy meadows instead of pepper-shot cells.
    let field_noise = crate::ground_generation::value_noise_01(x + 53, z + 89, 30);
    let cluster_noise = crate::ground_generation::value_noise_01(x + 401, z + 17, 10);
    let combined = field_noise * cluster_noise;

    // KELP: deep cells where both noises ring high; tip caps the column.
    let kelp_pick = (crate::land_cover::coord_hash(x + 91, z + 41) % 100) as i32;
    if depth >= 4 && field_noise > 0.78 && cluster_noise > 0.80 && kelp_pick < 25 {
        let plant_top_full = water_y - 1;
        let plant_bottom = bed_top + 1;
        let avail = plant_top_full - plant_bottom;
        if avail >= 3 {
            let hgt_pick = (crate::land_cover::coord_hash(x + 211, z + 503) % 100) as i32;
            let share = 30 + hgt_pick * 70 / 100;
            let used = ((avail as i64 * share as i64) / 100) as i32;
            let used = used.max(3).min(avail);
            let plant_top = plant_bottom + used;
            // Replace water, never air, so plants don't grow into the bed or float.
            for y in plant_bottom..plant_top {
                editor.set_block_absolute(KELP_PLANT, x, y, z, None, Some(&[AIR]));
            }
            editor.set_block_absolute(KELP, x, plant_top, z, None, Some(&[AIR]));
        }
        return;
    }

    // Seagrass meadow mix: 50% SEAGRASS, 35% TALL_SEAGRASS, 15% SEA_PICKLE.
    if combined > 0.42 {
        let dropout = crate::land_cover::coord_hash(x + 17, z + 31) % 10;
        if dropout < 4 {
            let plant_y = bed_top + 1;
            if plant_y < water_y {
                let pick = (crate::land_cover::coord_hash(x + 211, z + 73) % 100) as i32;
                if pick < 50 {
                    editor.set_block_absolute(SEAGRASS, x, plant_y, z, None, Some(&[AIR]));
                } else if pick < 85 && plant_y + 1 < water_y {
                    editor.set_block_absolute(
                        TALL_SEAGRASS_BOTTOM,
                        x,
                        plant_y,
                        z,
                        None,
                        Some(&[AIR]),
                    );
                    editor.set_block_absolute(
                        TALL_SEAGRASS_TOP,
                        x,
                        plant_y + 1,
                        z,
                        None,
                        Some(&[AIR]),
                    );
                } else {
                    editor.set_block_absolute(SEA_PICKLE, x, plant_y, z, None, Some(&[AIR]));
                }
            }
        }
    }
}

/// Post-pass carving every LC_WATER cell, so ESA-only water gets depth too.
pub fn carve_lc_water_pass(
    editor: &mut WorldEditor,
    ground: &Ground,
    xzbbox: &XZBBox,
    bwf: &BigWaterField,
    road_mask: &RoadMaskBitmap,
    tunnel_footprint: &RoadMaskBitmap,
) {
    let x1 = bwf.min_x + bwf.width as i32 - 1;
    let z1 = bwf.min_z + bwf.height as i32 - 1;
    carve_lc_water_region(
        editor,
        ground,
        xzbbox,
        bwf,
        road_mask,
        tunnel_footprint,
        bwf.min_x,
        x1,
        bwf.min_z,
        z1,
    );
}

/// `carve_lc_water_pass` restricted to the inclusive `[iter_min..=iter_max]` block
/// range (intersected with the water sub-rect). Per-tile callers pass strict tile
/// bounds; writes are vertical-only so output is identical regardless of tiling.
#[allow(clippy::too_many_arguments)]
pub fn carve_lc_water_region(
    editor: &mut WorldEditor,
    ground: &Ground,
    xzbbox: &XZBBox,
    bwf: &BigWaterField,
    road_mask: &RoadMaskBitmap,
    tunnel_footprint: &RoadMaskBitmap,
    iter_min_x: i32,
    iter_max_x: i32,
    iter_min_z: i32,
    iter_max_z: i32,
) {
    let off_x = xzbbox.min_x();
    let off_z = xzbbox.min_z();
    // Only the water sub-rect can hold LC_WATER cells; intersect it with the range.
    let x0 = bwf.min_x.max(iter_min_x);
    let x1 = (bwf.min_x + bwf.width as i32 - 1).min(iter_max_x);
    let z0 = bwf.min_z.max(iter_min_z);
    let z1 = (bwf.min_z + bwf.height as i32 - 1).min(iter_max_z);
    for z in z0..=z1 {
        for x in x0..=x1 {
            // Keep road/bridge surfaces (causeways, decks); never carve into a tunnel bore.
            if road_mask.contains(x, z) || tunnel_footprint.contains(x, z) {
                continue;
            }
            let coord = XZPoint::new(x - off_x, z - off_z);
            if ground.cover_class(coord) != LC_WATER {
                continue;
            }
            let mut water_y = ground.water_level(coord);
            let ground_y = editor.get_ground_level(x, z);
            if let Some(datum) = bwf.sea_datum_y {
                if bwf.measured_depth_at(x, z).is_some()
                    && (water_y - datum).abs() <= 2
                    && ground_y <= datum + 2
                {
                    // A small DEM step is not a hole in the seabed.
                    let depth = bwf.depth_at(x, z);
                    carve_water_column(editor, x, z, datum, depth, road_mask, bwf);
                    seal_adjacent_land_wall(
                        editor,
                        ground,
                        xzbbox,
                        tunnel_footprint,
                        x,
                        z,
                        datum,
                        depth,
                    );
                    continue;
                }
            }
            if ground_y > water_y {
                // A bank cell the snap pulled below its terrain: skip. Interior water
                // above a dip is a step inside the body: keep it at its own level.
                if !ground.is_interior_water(coord) {
                    continue;
                }
                water_y = ground_y;
            }
            let depth = bwf.depth_at(x, z);
            carve_water_column(editor, x, z, water_y, depth, road_mask, bwf);
            seal_adjacent_land_wall(
                editor,
                ground,
                xzbbox,
                tunnel_footprint,
                x,
                z,
                water_y,
                depth,
            );
        }
    }
}

/// Seals the vertical wall on adjacent non-water (land) cells down to the carved
/// seabed so that water cannot leak under hollow terrain when `fillground` is off.
#[allow(clippy::too_many_arguments)]
fn seal_adjacent_land_wall(
    editor: &mut WorldEditor,
    ground: &Ground,
    xzbbox: &XZBBox,
    tunnel_footprint: &RoadMaskBitmap,
    x: i32,
    z: i32,
    water_y: i32,
    depth: i32,
) {
    if depth <= 0 {
        return;
    }
    let off_x = xzbbox.min_x();
    let off_z = xzbbox.min_z();
    let bed_y = (water_y - depth).max(min_y() + 1);
    for (dx, dz) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
        let nx = x + dx;
        let nz = z + dz;
        if nx < xzbbox.min_x()
            || nx > xzbbox.max_x()
            || nz < xzbbox.min_z()
            || nz > xzbbox.max_z()
        {
            continue;
        }
        if tunnel_footprint.contains(nx, nz) {
            continue;
        }
        let ncoord = XZPoint::new(nx - off_x, nz - off_z);
        if ground.cover_class(ncoord) == LC_WATER {
            continue;
        }
        let land_y = editor.get_ground_level(nx, nz);
        let top_y = land_y.max(water_y) - 1;
        if top_y >= bed_y {
            for y in bed_y..=top_y {
                let block = if y >= top_y - 1 && y <= water_y {
                    SAND
                } else if y >= top_y - 3 {
                    DIRT
                } else {
                    STONE
                };
                editor.set_block_absolute(block, nx, y, nz, Some(&[AIR]), None);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dt_distance_from_shore() {
        let (w, h) = (7usize, 7usize);
        let mut d = vec![0u8; w * h];
        for j in 1..6 {
            for i in 1..6 {
                d[j * w + i] = DT_MAX;
            }
        }
        chamfer_3_4_dt(&mut d, w, h);
        assert_eq!(d[0], 0, "shore stays 0");
        assert_eq!(d[w + 1], 3, "edge water is one ortho step from shore");
        assert_eq!(d[3 * w + 3], 9, "centre is three ortho steps in");
    }

    #[test]
    fn depth_zero_inside_shoal_and_on_land() {
        assert_eq!(ocean_depth_for_cell(0, 0, 0, 0), 0);
        assert_eq!(ocean_depth_for_cell(10, 10, 3, 200), 0);
    }

    #[test]
    fn depth_clamps_to_tier_max() {
        assert_eq!(ocean_depth_for_cell(5, 5, u16::from(DT_MAX), 200), 6);
        assert_eq!(polygon_local_max(10), 2);
        assert_eq!(polygon_local_max(60), 4);
        assert_eq!(polygon_local_max(100), 6);
    }

    #[test]
    fn sqrt_depth_monotonic_capped_no_cliffs() {
        for cm in [10u16, 30, 60, 200] {
            let lm = polygon_local_max(cm);
            let mut prev = 0;
            for dt in 0..=300u32 {
                let d = depth_from_dt(f64::from(dt), cm);
                assert!(d >= prev, "non-monotonic at dt={dt} cm={cm}");
                assert!(d - prev <= 1, "step >1 at dt={dt} cm={cm}");
                assert!(d <= lm);
                prev = d;
            }
            assert_eq!(prev, lm, "far water reaches tier max for cm={cm}");
        }
    }

    #[test]
    fn nonlinear_bathymetry_compression_is_monotonic_and_capped() {
        let compression = NonlinearDepthCompression::default();
        assert_eq!(compression.compress_meters(0.0), 0);
        let values = [1.0, 10.0, 50.0, 100.0, 500.0, 1_000.0, 5_000.0];
        let compressed: Vec<u8> = values
            .iter()
            .map(|&depth| compression.compress_meters(depth))
            .collect();
        assert!(compressed.windows(2).all(|pair| pair[0] <= pair[1]));
        assert!(compressed
            .iter()
            .all(|&blocks| blocks <= compression.max_blocks));
        assert!(compressed[0] >= 1);
        assert_eq!(*compressed.last().unwrap(), compression.max_blocks);
    }

    #[test]
    fn default_depth_compression_stays_nonlinear() {
        let linear = DepthCompression::linear().compress_meters(100.0);
        let default = DepthCompression::default().compress_meters(100.0);
        assert_ne!(default, linear);
        assert_eq!(
            default,
            u16::from(NonlinearDepthCompression::default().compress_meters(100.0))
        );
    }

    #[test]
    fn linear_bathymetry_compression_is_one_block_per_metre() {
        let compression = DepthCompression::linear();
        assert_eq!(compression.compress_meters(0.0), 0);
        assert_eq!(compression.compress_meters(1.0), 1);
        assert_eq!(compression.compress_meters(1.6), 2);
        assert_eq!(compression.compress_meters(10.0), 10);
        assert_eq!(compression.compress_meters(100.0), 100);
        assert_eq!(compression.compress_meters(255.0), 255);
        assert_eq!(compression.compress_meters(1_000.0), 1000);
        assert_eq!(compression.compress_meters(100_000.0), MAX_WATER_DEPTH as u16);
        assert_eq!(compression.compress_meters(-1.0), 0);
        assert_eq!(compression.compress_meters(f32::NAN), 0);
        assert_eq!(compression.compress_meters(f32::INFINITY), 0);
    }

    #[test]
    fn depth_compression_scale_exaggerates_and_compresses() {
        let linear_2x = DepthCompression::linear_with_scale(2.0);
        assert_eq!(linear_2x.compress_meters(10.0), 20);
        assert_eq!(linear_2x.compress_meters(200.0), 400);
        assert_eq!(DepthCompression::linear_with_scale(20.0).compress_meters(50.0), 1000);

        let linear_half = DepthCompression::linear_with_scale(0.5);
        assert_eq!(linear_half.compress_meters(10.0), 5);
        assert_eq!(linear_half.compress_meters(1.0), 1);

        let nonlinear_2x = DepthCompression::nonlinear_with_scale(2.0);
        assert_eq!(nonlinear_2x.compress_meters(100.0), 44);
        // Scaling before rounding avoids five- or twenty-block steps.
        let profile = DepthCompression::nonlinear_with_scale(20.0);
        assert_eq!(profile.compress_meters(1.0), 6);
        assert_eq!(profile.compress_meters(2.0), 13);
        assert_eq!(DepthCompression::nonlinear_with_scale(0.5).compress_meters(100.0), 11);
    }

    #[test]
    fn direct_source_interpolation_preserves_points_and_midpoint() {
        let grid = BathymetryGrid::new(vec![f32::NAN], 1, 1, 0, 0, 500)
            .unwrap()
            .with_source_points([(100, 100, 5.0), (600, 100, 15.0)], 500.0);
        assert_eq!(grid.direct_depth(100, 100, |_, _| true), Some((5.0, 0.0)));
        assert_eq!(grid.direct_depth(600, 100, |_, _| true), Some((15.0, 0.0)));
        assert!((grid.direct_depth(350, 100, |_, _| true).unwrap().0 - 10.0).abs() < 1e-5);
        assert!(grid.direct_depth(3000, 100, |_, _| true).is_none());
        assert_eq!(grid.direct_depth(350, 100, |px, _| px < 300.0).unwrap().0, 5.0);
    }

    #[test]
    fn natural_ramp_cubic_is_monotone_with_asymmetric_tangents() {
        for (a, b) in [(0.05, 0.9), (0.9, 0.05), (0.3, 0.3)] {
            assert_eq!(shelf_hermite(0.0, a, b), 0.0);
            assert_eq!(shelf_hermite(1.0, a, b), 1.0);
            let mut prev = 0.0;
            for i in 1..=100 {
                let value = shelf_hermite(f64::from(i) / 100.0, a, b);
                assert!(value >= prev && value <= 1.0);
                prev = value;
            }
        }
        assert_ne!(shelf_hermite(0.5, 0.05, 0.9), shelf_hermite(0.5, 0.9, 0.05));
    }

    #[test]
    fn natural_ramp_preserves_wide_shelves_and_varies_along_the_edge() {
        let (w, h) = (240, 192);
        let original: Vec<u16> = (0..w * h)
            .map(|i| if i % w < 100 { 100 } else { 120 }).collect();
        let mut a = original.clone();
        let (curved, _, max_step) = naturalize_shelf_edges(&mut a, w, h, -200, -300);
        assert!(curved > 0);
        assert_eq!(max_step, 20);
        let mut b = original.clone();
        naturalize_shelf_edges(&mut b, w, h, -200, -300);
        assert_eq!(a, b);
        assert!(a.iter().enumerate().all(|(i, &d)| {
            d <= original[i] && (i % w >= 100 || d == 100)
                && (i % w < 180 || d == 120)
        }));
        assert!((1..h).any(|z| a[z*w+100..z*w+170] != a[100..170]));
        for i in 0..a.len() {
            for_each_neighbor(i, w, h, |j| assert!(a[i].abs_diff(a[j]) <= 1));
        }
    }

    #[test]
    fn natural_ramp_does_not_cross_zero_or_modify_flat_water() {
        let mut a = vec![10u16, 0, 0, 90];
        assert_eq!(naturalize_shelf_edges(&mut a, 2, 2, 0, 0), (0, 0, 0));
        assert_eq!(a, vec![10, 0, 0, 90]);
        let mut b = vec![40u16; 100];
        assert_eq!(naturalize_shelf_edges(&mut b, 10, 10, 0, 0), (0, 0, 0));
        assert!(b.iter().all(|&d| d == 40));
    }

    #[test]
    fn shelf_ramp_preserves_plateaus_and_interpolates_twenty_block_edge() {
        let mut depths = vec![100u16; 80];
        depths.extend(vec![120u16; 80]);
        let (changed, max_step) = ramp_shelf_edges(&mut depths, 160, 1);
        assert_eq!((changed, max_step), (19, 20));
        assert!(depths[..80].iter().all(|&d| d == 100));
        assert_eq!(&depths[80..100], &(101u16..=120).collect::<Vec<_>>());
        assert!(depths[99..].iter().all(|&d| d == 120));
        assert!(depths.windows(2).all(|pair| pair[0].abs_diff(pair[1]) <= 1));
    }

    #[test]
    fn shelf_ramp_is_water_only_and_handles_multiple_edges() {
        let mut depths = vec![10u16, 30, 30, 0, 70, 70, 71, 0, 20, 30, 20];
        ramp_shelf_edges(&mut depths, 11, 1);
        assert_eq!(depths, vec![10, 11, 12, 0, 70, 70, 71, 0, 20, 21, 20]);
        let unchanged = depths.clone();
        assert_eq!(ramp_shelf_edges(&mut depths, 11, 1).0, 0);
        assert_eq!(depths, unchanged);
    }

    #[test]
    fn shelf_ramp_limits_cardinal_steps_in_two_dimensions() {
        let mut depths = vec![10u16, 30, 30, 10, 30, 30, 10, 30, 30];
        ramp_shelf_edges(&mut depths, 3, 3);
        assert_eq!(depths, vec![10, 11, 12, 10, 11, 12, 10, 11, 12]);
        let mut separated = vec![10u16, 0, 0, 90];
        assert_eq!(ramp_shelf_edges(&mut separated, 2, 2).0, 0);
        assert_eq!(separated, vec![10, 0, 0, 90]);
    }

    #[test]
    fn shelf_quantizes_before_scaling() {
        for scale in [5.0, 10.0, 20.0, 50.0] {
            let c = DepthCompression::linear_with_scale(scale);
            let profile = ShelfProfile::new(1.0, 7.0, scale, 2094);
            for depth in [1.1, 1.4, 1.6, 2.2, 3.0, 5.0, 6.0] {
                assert_eq!(profile.depth(source_tier(depth, c)),
                    (f64::from(depth).round() * scale) as u16);
            }
        }
    }

    #[test]
    fn shelf_global_fit_does_not_flatten_deep_observations() {
        let profile = ShelfProfile::new(10.0, 15.0, 20.0, 126);
        assert_eq!(profile.step, 20.0);
        assert_eq!(profile.depth(10.0), 20);
        assert_eq!(profile.depth(15.0), 120);
        let profile = ShelfProfile::new(2.0, 19.0, 20.0, 126);
        assert!(profile.step >= 1.0 && profile.step < 20.0);
        assert!(profile.depth(2.0) < profile.depth(10.0));
        assert!(profile.depth(10.0) < profile.depth(19.0));
        let profile = ShelfProfile::new(0.0, 19.0, 20.0, 2094);
        assert_eq!(profile.depth(0.0), 1);
        assert_eq!(profile.depth(5.0), 100);
        assert_eq!(profile.depth(6.0), 120);
        assert_eq!(profile.depth(19.0), 380);
    }

    #[test]
    fn wider_source_support_recovers_multiple_offshore_points() {
        let grid = BathymetryGrid::new(vec![f32::NAN], 1, 1, 0, 0, 500)
            .unwrap()
            .with_source_points([(1500, 0, 5.0), (2500, 0, 15.0)], 500.0);
        assert!(grid.direct_depth(0, 0, |_, _| true).is_none());
        let a = grid.direct_depth_with_radius(0, 0, 8, |_, _| true).unwrap().0;
        let b = grid.direct_depth_with_radius(500, 0, 8, |_, _| true).unwrap().0;
        assert!(a > 5.0 && a < 15.0 && b > 5.0 && b < 15.0);
        assert_ne!(a, b);
    }

    #[test]
    fn shelf_gap_extension_has_no_distance_cutoff() {
        let mask = vec![2; 6001];
        let (dist, origin) = coastal_distances(&mask, 6001, 1, [0], u32::MAX);
        assert_eq!(dist[6000], 6000);
        assert_eq!(origin[6000], 0);
    }

    #[test]
    fn coastal_distance_does_not_cross_land() {
        let mask = vec![2, 2, 1, 2, 2];
        let (d, origin) = coastal_distances(&mask, 5, 1, [0], 100);
        assert_eq!(d, vec![0, 1, u32::MAX, u32::MAX, u32::MAX]);
        assert_eq!(origin[1], 0);
        assert_eq!(origin[3], u32::MAX);
    }

    #[test]
    fn relief_scale_multiplies_depth_difference_not_offset() {
        for scale in [5.0, 20.0] {
            let p = ReliefProfile::new(10.0, 30.0, scale, 2094);
            assert_eq!(p.depth_at(10.0), 10);
            assert_eq!(p.depth_at(11.0) - p.depth_at(10.0), scale as u16);
            assert_eq!(p.depth_at(30.0), 10 + 20 * scale as u16);
        }
    }

    #[test]
    fn relief_fits_range_without_independent_clipping() {
        let p = ReliefProfile::new(10.0, 110.0, 50.0, 2094);
        assert!(p.effective_scale < 50.0);
        assert_eq!(p.depth_at(10.0), 10);
        assert_eq!(p.depth_at(110.0), 2094);
        assert!(p.depth_at(90.0) < p.depth_at(100.0));
        assert!(p.depth_at(100.0) < p.depth_at(110.0));
    }

    #[test]
    fn relief_interpolated_profile_keeps_scaled_sample_differences() {
        let grid = BathymetryGrid::new(vec![10.0, 11.0, 12.0], 3, 1, 0, 0, 500).unwrap();
        for scale in [5.0, 20.0] {
            let p = ReliefProfile::new(10.0, 12.0, scale, 2094);
            let mut values: Vec<u16> = (0..1500)
                .map(|x| p.depth_at(grid.sample_depth_m(x, 250).unwrap()))
                .collect();
            limit_relief_slopes(&mut values, 1500, 1);
            assert_eq!(values[750] - values[250], scale as u16);
            assert_eq!(values[1250] - values[750], scale as u16);
            assert!(values.windows(2).all(|w| w[0].abs_diff(w[1]) <= 1));
        }
    }

    #[test]
    fn relief_tapers_at_land_and_missing_data_without_excavating_land() {
        let mut row = vec![0, 20, 20, 20, 20, 6];
        limit_relief_slopes(&mut row, 6, 1);
        assert_eq!(row, vec![0, 1, 2, 3, 4, 5]);
        let mut row = vec![6, 100, 100, 100, 100, 6];
        limit_relief_slopes(&mut row, 6, 1);
        assert_eq!(row, vec![6, 7, 8, 8, 7, 6]);
    }

    #[test]
    fn scaled_bilinear_slope_keeps_order_above_255_blocks() {
        let grid = BathymetryGrid::new(vec![10.0, 30.0, 50.0], 3, 1, 0, 0, 100).unwrap();
        let scale = DepthCompression::linear_with_scale(20.0);
        let values: Vec<u16> = (50..=250)
            .map(|x| scale.compress_meters(grid.sample_depth_m(x, 50).unwrap()))
            .collect();
        assert_eq!(values[0], 200);
        assert_eq!(values[200], 1000);
        assert!(values.windows(2).all(|pair| pair[0] <= pair[1]));
    }

    #[test]
    fn bathymetry_grid_handles_bounds_and_nodata() {
        let grid = BathymetryGrid::new(vec![10.0, 20.0, f32::NAN, 0.0], 2, 2, 100, -20, 1)
            .unwrap()
            .with_interpolation(BathymetryInterpolation::Nearest);
        assert_eq!(grid.sample_depth_m(100, -20), Some(10.0));
        assert_eq!(grid.sample_depth_m(101, -20), Some(20.0));
        assert_eq!(grid.sample_depth_m(100, -19), None);
        assert_eq!(grid.sample_depth_m(101, -19), None);
        assert_eq!(grid.sample_depth_m(99, -20), None);
    }

    #[test]
    fn bathymetry_bilinear_interpolates_between_cell_centres() {
        let grid = BathymetryGrid::new(vec![10.0, 20.0, 30.0, 40.0], 2, 2, 0, 0, 10).unwrap();
        assert_eq!(grid.sample_depth_m(5, 5), Some(10.0), "first centre");
        assert_eq!(grid.sample_depth_m(15, 5), Some(20.0), "second centre");
        assert_eq!(grid.sample_depth_m(5, 15), Some(30.0), "third centre");
        assert_eq!(grid.sample_depth_m(15, 15), Some(40.0), "fourth centre");
        assert_eq!(
            grid.sample_depth_m(10, 5),
            Some(15.0),
            "horizontal midpoint"
        );
        assert_eq!(
            grid.sample_depth_m(10, 10),
            Some(25.0),
            "cell centre of four"
        );
        assert_eq!(grid.sample_depth_m(0, 0), Some(10.0), "edge clamps");
        assert_eq!(grid.sample_depth_m(19, 19), Some(40.0), "far edge clamps");
        assert_eq!(grid.sample_depth_m(-1, 0), None);
        assert_eq!(grid.sample_depth_m(20, 0), None);
    }

    #[test]
    fn bathymetry_bilinear_excludes_missing_corners() {
        let grid =
            BathymetryGrid::new(vec![10.0, f32::NAN, f32::NAN, 40.0], 2, 2, 0, 0, 10).unwrap();
        assert_eq!(grid.sample_depth_m(5, 5), Some(10.0));
        assert_eq!(grid.sample_depth_m(15, 15), Some(40.0));
        assert_eq!(
            grid.sample_depth_m(10, 10),
            Some(25.0),
            "two valid corners blend without artificial zero-depth samples"
        );
        assert_eq!(
            grid.sample_depth_m(10, 5),
            Some(10.0),
            "a missing corner must not make a valid depth artificially shallow"
        );
        assert_eq!(
            grid.sample_depth_m(15, 10),
            Some(40.0),
            "the valid corner on the opposite side keeps its depth"
        );
        assert_eq!(
            grid.sample_depth_m(15, 5),
            None,
            "a missing cell centre has no valid interpolation corner"
        );

        let empty = BathymetryGrid::new(vec![f32::NAN; 4], 2, 2, 0, 0, 10).unwrap();
        assert_eq!(empty.sample_depth_m(5, 5), None);
        assert_eq!(empty.sample_depth_m(10, 10), None);
    }

    #[test]
    fn rotated_bathymetry_samples_final_world_coordinates() {
        // 2x2 lattice with centres at (5,5), (15,5), (5,15), (15,15).
        // Rotating the world 90° clockwise around (10,10) moves those centres
        // to (15,5), (15,15), (5,5) and (5,15) respectively.
        let grid = BathymetryGrid::new(vec![10.0, 20.0, 30.0, 40.0], 2, 2, 0, 0, 10)
            .unwrap()
            .with_rotation(90.0, 10.0, 10.0);

        assert_eq!(grid.sample_depth_m(15, 5), Some(10.0));
        assert_eq!(grid.sample_depth_m(15, 15), Some(20.0));
        assert_eq!(grid.sample_depth_m(5, 5), Some(30.0));
        assert_eq!(grid.sample_depth_m(5, 15), Some(40.0));

        // The final envelope has corners that inverse-rotate outside the
        // pre-rotation lattice. They must be reported as NoData rather than
        // clamped to an edge value.
        assert_eq!(grid.sample_depth_m(0, 0), None);
    }

    #[test]
    fn rotated_bathymetry_handles_non_cardinal_angles() {
        let grid = BathymetryGrid::new(vec![10.0, 20.0, 30.0, 40.0], 2, 2, 0, 0, 10)
            .unwrap()
            .with_rotation(45.0, 10.0, 10.0);

        // (15, 5) rotated 45° clockwise around (10, 10) lands at about
        // (17, 10); inverse-rotating the integer point maps back near the
        // first row's cell centre, not one of the other quadrants.
        let depth = grid.sample_depth_m(17, 10).unwrap();
        assert!(
            (depth - 20.0).abs() < 0.5,
            "45° rotation mapped the sample to the wrong quadrant: {depth}"
        );
    }

    #[test]
    fn zero_rotation_leaves_bathymetry_unchanged() {
        let unrotated = BathymetryGrid::new(vec![10.0, 20.0], 2, 1, 0, 0, 10).unwrap();
        let rotated = BathymetryGrid::new(vec![10.0, 20.0], 2, 1, 0, 0, 10)
            .unwrap()
            .with_rotation(0.0, 10.0, 5.0);

        for x in 0..20 {
            assert_eq!(unrotated.sample_depth_m(x, 5), rotated.sample_depth_m(x, 5));
        }
    }

    #[test]
    fn bathymetry_bilinear_softens_cell_boundary_step() {
        let grid = BathymetryGrid::new(vec![10.0, 30.0], 2, 1, 0, 0, 10).unwrap();
        let left = grid.sample_depth_m(9, 0).unwrap();
        let edge = grid.sample_depth_m(10, 0).unwrap();
        let right = grid.sample_depth_m(11, 0).unwrap();
        assert!(
            left < edge && edge < right,
            "expected a ramp: {left}, {edge}, {right}"
        );
        assert!((edge - left).abs() <= 2.0);
        assert!((right - edge).abs() <= 2.0);

        let nearest = BathymetryGrid::new(vec![10.0, 30.0], 2, 1, 0, 0, 10)
            .unwrap()
            .with_interpolation(BathymetryInterpolation::Nearest);
        assert_eq!(nearest.sample_depth_m(9, 0), Some(10.0));
        assert_eq!(nearest.sample_depth_m(10, 0), Some(30.0));
    }

    #[test]
    fn body_max_7x7_edge_safe() {
        let mut depth = vec![0u8; 8];
        nibble_set(&mut depth, 5, 6); // cell (1,1) in a 4x4 field
        let bwf = BigWaterField {
            depth,
            bathymetry_depth_blocks: None,
            sea_datum_y: None,
            width: 4,
            height: 4,
            min_x: 0,
            min_z: 0,
            underwater_detail: true,
        };
        assert_eq!(
            bwf.body_max_7x7(0, 0),
            6,
            "corner window clips but finds (1,1)"
        );
        assert_eq!(bwf.body_max_7x7(-3, -3), 0, "mostly-outside window");
        assert_eq!(bwf.body_max_7x7(10, 10), 0, "fully outside");
        assert_eq!(BigWaterField::empty().body_max_7x7(5, 5), 0);
    }

    fn detail_test_field(enabled: bool) -> BigWaterField {
        let mut field = BigWaterField::empty().with_underwater_detail(enabled);
        field.width = 16;
        field.height = 16;
        field.depth = vec![0u8; (16usize * 16).div_ceil(2)];
        for idx in 0..16 * 16 {
            nibble_set(&mut field.depth, idx, 4);
        }
        field
    }

    #[test]
    fn deep_water_keeps_bedrock_and_neighbour_land_solid() {
        use crate::block_definitions::BEDROCK;
        use crate::element_processing::building_test_support::test_editor;

        let _guard = crate::world_editor::FLOOR_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let bbox = XZBBox::rect_from_min_max(0, 0, 15, 15).unwrap();
        let mut editor = test_editor(&bbox);
        let road_mask = RoadMaskBitmap::new(&bbox);
        let field = detail_test_field(false);
        let floor = terrain_floor_y().max(min_y());
        let water_y = floor + 20;

        for x in 0..2 {
            editor.fill_column_absolute(STONE, x, 0, floor + 1, water_y, false);
            editor.set_block_absolute(BEDROCK, x, floor, 0, None, Some(&[]));
        }
        carve_water_column(&mut editor, 0, 0, water_y, 255, &road_mask, &field);

        assert_eq!(editor.get_block_absolute(0, floor, 0), Some(BEDROCK));
        assert_eq!(editor.get_block_absolute(0, floor + 1, 0), Some(GRAVEL));
        for y in floor + 2..=water_y {
            assert_eq!(editor.get_block_absolute(0, y, 0), Some(WATER));
        }
        for y in floor + 1..=water_y {
            assert_eq!(editor.get_block_absolute(1, y, 0), Some(STONE));
        }
    }

    #[test]
    fn measured_bed_uses_common_sea_datum_despite_surface_noise() {
        use crate::element_processing::building_test_support::test_editor;

        let _guard = crate::world_editor::FLOOR_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let bbox = XZBBox::rect_from_min_max(0, 0, 15, 15).unwrap();
        let mut editor = test_editor(&bbox);
        let road_mask = RoadMaskBitmap::new(&bbox);
        let floor = terrain_floor_y().max(min_y());
        let datum = floor + 40;
        let mut field = detail_test_field(false).with_sea_datum(Some(datum));
        field.bathymetry_depth_blocks = Some(vec![20; 16 * 16]);
        for (x, water_y) in [(0, datum), (1, datum + 2)] {
            carve_water_column(&mut editor, x, 0, water_y, 20, &road_mask, &field);
            assert_eq!(editor.get_block_absolute(x, datum - 20, 0), Some(GRAVEL));
            assert_eq!(editor.get_block_absolute(x, datum - 19, 0), Some(WATER));
        }
    }

    #[test]
    fn underwater_detail_off_keeps_bed_flat() {
        use crate::element_processing::building_test_support::test_editor;

        let bbox = XZBBox::rect_from_min_max(0, 0, 15, 15).unwrap();
        let mut editor = test_editor(&bbox);
        let road_mask = RoadMaskBitmap::new(&bbox);
        let field = detail_test_field(false);
        let water_y = 10;

        for z in 0..16 {
            for x in 0..16 {
                carve_water_column(&mut editor, x, z, water_y, 4, &road_mask, &field);
            }
        }

        for z in 0..16 {
            for x in 0..16 {
                assert_eq!(
                    editor.get_block_absolute(x, water_y - 5, z),
                    Some(GRAVEL),
                    "data-only bed top at ({x},{z})"
                );
                assert_eq!(
                    editor.get_block_absolute(x, water_y - 4, z),
                    Some(WATER),
                    "water column at ({x},{z})"
                );
            }
        }
    }

    #[test]
    fn underwater_detail_on_can_raise_bed() {
        use crate::element_processing::building_test_support::test_editor;

        let bbox = XZBBox::rect_from_min_max(0, 0, 15, 15).unwrap();
        let mut editor = test_editor(&bbox);
        let road_mask = RoadMaskBitmap::new(&bbox);
        let field = detail_test_field(true);
        let water_y = 10;

        for z in 0..16 {
            for x in 0..16 {
                carve_water_column(&mut editor, x, z, water_y, 4, &road_mask, &field);
            }
        }

        let raised = (0..16)
            .flat_map(|z| (0..16).map(move |x| (x, z)))
            .filter(|&(x, z)| editor.get_block_absolute(x, water_y - 4, z) != Some(WATER))
            .count();
        assert!(
            raised > 0,
            "enabled decoration must be able to place a dune above the raw bed"
        );
    }

    #[test]
    fn estimate_no_water_is_zero() {
        let grid = vec![vec![0u8; 16]; 16];
        assert_eq!(estimate_max_carve_depth(&grid, 16, 16), 0);
    }

    #[test]
    fn estimate_large_open_water_reaches_max() {
        let grid = vec![vec![LC_WATER; 32]; 32];
        assert_eq!(estimate_max_carve_depth(&grid, 32, 32), 6);
    }

    #[test]
    fn grid_span_covers_all_mapped_blocks() {
        // Brute-force every block that samples into grid cells [1,2]; the span must cover them.
        let (world_dim, grid_dim) = (100usize, 10usize);
        let (g_lo, g_hi) = (1usize, 2usize);
        let (lo, hi) = grid_span_to_block_span(g_lo, g_hi, world_dim, grid_dim);
        for bx in 0..world_dim {
            let gx =
                ((bx as f64 / (world_dim - 1) as f64) * (grid_dim - 1) as f64).round() as usize;
            if gx >= g_lo && gx <= g_hi {
                assert!(
                    bx as i32 >= lo && bx as i32 <= hi,
                    "block {bx} (grid {gx}) not covered by span [{lo},{hi}]"
                );
            }
        }
    }

    #[test]
    fn dune_amp_keys_off_body_max_capped_by_depth() {
        assert_eq!(dune_amp(2, 1), 0);
        assert_eq!(dune_amp(3, 6), 2);
        assert_eq!(dune_amp(5, 6), 3);
        assert_eq!(dune_amp(6, 2), 1);
        assert_eq!(dune_amp(6, 6), 4);
        assert_eq!(dune_amp(0, 0), 0);
    }

    #[test]
    fn bridge_adjacent_detects_neighborhood() {
        let bbox = XZBBox::rect_from_min_max(0, 0, 31, 31).unwrap();
        let mut mask = RoadMaskBitmap::new(&bbox);
        mask.set(12, 10);
        assert!(
            bridge_adjacent(&mask, 10, 10),
            "two cells away is inside the 5x5 area"
        );
        assert!(
            !bridge_adjacent(&mask, 15, 15),
            "three cells away is outside"
        );
        assert!(
            !bridge_adjacent(&mask, 12, 10),
            "the road cell itself is excluded"
        );
        let empty = RoadMaskBitmap::new(&bbox);
        assert!(!bridge_adjacent(&empty, 10, 10));
    }

    #[test]
    fn nibble_round_trip() {
        let mut buf = vec![0u8; 4];
        for (i, v) in [0u8, 6, 3, 1, 5, 2, 4, 0].iter().enumerate() {
            nibble_set(&mut buf, i, *v);
        }
        for (i, v) in [0u8, 6, 3, 1, 5, 2, 4, 0].iter().enumerate() {
            assert_eq!(nibble_get(&buf, i), *v);
        }
    }
}

#[cfg(test)]
mod water_field_traversal_tests {
    use super::*;
    use crate::ground::test_support::ground_with_land_cover_and_elevation;
    use crate::land_cover::LandCoverData;

    fn all_water_ground(side: usize) -> Ground {
        let grid = vec![vec![LC_WATER; side]; side];
        let (w, h) = (grid[0].len(), grid.len());
        let lc = LandCoverData {
            grid,
            water_distance: vec![vec![0u8; w]; h],
            water_blend_cache: once_cell::sync::OnceCell::new(),
            width: w,
            height: h,
            cells_per_meter: 1.0,
        };
        ground_with_land_cover_and_elevation(lc, w, h)
    }

    #[test]
    fn bathymetry_override_increases_depth_beyond_legacy_max() {
        let side = 48usize;
        let bbox = XZBBox::rect_from_min_max(0, 0, side as i32 - 1, side as i32 - 1).unwrap();
        let ground = all_water_ground(side);
        let legacy = compute_big_water_field(&ground, &bbox);
        assert!(legacy.depth_at(side as i32 / 2, side as i32 / 2) <= 6);

        // One big bathymetry cell covering the whole world, 1000 m deep.
        let bathymetry =
            BathymetryGrid::new(vec![1000.0f32], 1, 1, bbox.min_x(), bbox.min_z(), side).unwrap();
        let with_bathy = compute_big_water_field_with_bathymetry(
            &ground,
            &bbox,
            &bathymetry,
            NonlinearDepthCompression::default(),
        );
        let d = with_bathy.depth_at(side as i32 / 2, side as i32 / 2);
        assert!(d > 6, "bathymetry should exceed legacy max, got {d}");
        assert_eq!(
            d,
            NonlinearDepthCompression::default().compress_meters(1000.0) as i32
        );
    }

    #[test]
    fn bathymetry_missing_cells_fall_back_to_legacy() {
        let side = 48usize;
        let bbox = XZBBox::rect_from_min_max(0, 0, side as i32 - 1, side as i32 - 1).unwrap();
        let ground = all_water_ground(side);
        let legacy = compute_big_water_field(&ground, &bbox);

        // Bathymetry grid with valid data only in the first cell.
        let mut depths = vec![f32::NAN; 4];
        depths[0] = 50.0;
        let bathymetry = BathymetryGrid::new(depths, 2, 2, 0, 0, side / 2).unwrap();
        let with_bathy = compute_big_water_field_with_bathymetry(
            &ground,
            &bbox,
            &bathymetry,
            NonlinearDepthCompression::default(),
        );

        // First quadrant uses bathymetry.
        assert!(with_bathy.depth_at(5, 5) > legacy.depth_at(5, 5));
        // Opposite quadrant has no bathymetry and keeps legacy depth.
        assert_eq!(
            with_bathy.depth_at(side as i32 - 5, side as i32 - 5),
            legacy.depth_at(side as i32 - 5, side as i32 - 5)
        );
    }

    #[test]
    fn without_legacy_water_field_is_flat() {
        let side = 48usize;
        let bbox = XZBBox::rect_from_min_max(0, 0, side as i32 - 1, side as i32 - 1).unwrap();
        let ground = all_water_ground(side);
        let field = compute_big_water_field_without_legacy(&ground, &bbox);

        assert!(field.width > 0, "the water frame must still cover the body");
        for z in 0..side as i32 {
            for x in 0..side as i32 {
                assert_eq!(field.depth_at(x, z), 0, "flat water at ({x},{z})");
            }
        }
    }

    #[test]
    fn bathymetry_only_does_not_fall_back_to_legacy() {
        let side = 48usize;
        let bbox = XZBBox::rect_from_min_max(0, 0, side as i32 - 1, side as i32 - 1).unwrap();
        let ground = all_water_ground(side);
        let legacy = compute_big_water_field(&ground, &bbox);

        let mut depths = vec![f32::NAN; 4];
        depths[0] = 50.0;
        let bathymetry = BathymetryGrid::new(depths, 2, 2, 0, 0, side / 2).unwrap();
        let field = compute_big_water_field_with_bathymetry_only(
            &ground,
            &bbox,
            &bathymetry,
            NonlinearDepthCompression::default(),
        );

        assert_eq!(
            field.depth_at(5, 5),
            i32::from(NonlinearDepthCompression::default().compress_meters(50.0))
        );
        assert!(legacy.depth_at(36, 36) > 0);
        assert_eq!(
            field.depth_at(36, 36),
            0,
            "no-data cells must stay flat instead of using the legacy estimate"
        );
    }

    #[test]
    fn linear_bathymetry_keeps_metres_as_blocks() {
        let side = 48usize;
        let bbox = XZBBox::rect_from_min_max(0, 0, side as i32 - 1, side as i32 - 1).unwrap();
        let ground = all_water_ground(side);
        let bathymetry =
            BathymetryGrid::new(vec![50.0f32], 1, 1, bbox.min_x(), bbox.min_z(), side).unwrap();
        let field = compute_big_water_field_with_bathymetry_only(
            &ground,
            &bbox,
            &bathymetry,
            DepthCompression::linear(),
        );

        assert_eq!(field.depth_at(side as i32 / 2, side as i32 / 2), 50);
        assert!(field.depth_at(5, 5) > 0);
    }

    #[test]
    fn bathymetry_outside_water_subrect_is_ignored() {
        let side = 48usize;
        let bbox = XZBBox::rect_from_min_max(0, 0, side as i32 - 1, side as i32 - 1).unwrap();
        let ground = all_water_ground(side);

        // Bathymetry grid starts far outside the world.
        let bathymetry = BathymetryGrid::new(
            vec![1000.0f32],
            1,
            1,
            side as i32 + 100,
            side as i32 + 100,
            10,
        )
        .unwrap();
        let with_bathy = compute_big_water_field_with_bathymetry(
            &ground,
            &bbox,
            &bathymetry,
            NonlinearDepthCompression::default(),
        );
        let legacy = compute_big_water_field(&ground, &bbox);
        for z in 0..side as i32 {
            for x in 0..side as i32 {
                assert_eq!(
                    with_bathy.depth_at(x, z),
                    legacy.depth_at(x, z),
                    "outside bathymetry leaked at ({x},{z})"
                );
            }
        }
    }

    #[test]
    fn bathymetry_bilinear_preserves_data_until_all_corners_missing() {
        let side = 48usize;
        let bbox = XZBBox::rect_from_min_max(0, 0, side as i32 - 1, side as i32 - 1).unwrap();
        let ground = all_water_ground(side);
        let compression = NonlinearDepthCompression::default();

        // Only the top-left quadrant has data. Missing data cannot be
        // interpreted as a measured shallow shelf.
        let mut depths = vec![f32::NAN; 4];
        depths[0] = 50.0;
        let bathymetry = BathymetryGrid::new(depths, 2, 2, 0, 0, side / 2).unwrap();
        let field =
            compute_big_water_field_with_bathymetry_only(&ground, &bbox, &bathymetry, compression);

        let data_center = field.depth_at(12, 12);
        let edge = field.depth_at(24, 12);
        let missing_center = field.depth_at(36, 12);
        assert_eq!(
            data_center,
            i32::from(compression.compress_meters(50.0)),
            "the valid cell centre must keep its depth"
        );
        assert_eq!(
            edge,
            i32::from(compression.compress_meters(50.0)),
            "the valid depth is retained up to the missing-data boundary"
        );
        assert_eq!(
            missing_center, 0,
            "an all-missing cell keeps the flat fallback"
        );
        assert!(
            data_center == edge && edge > missing_center,
            "expected valid depth followed by explicit fallback, got {data_center}, {edge}, {missing_center}"
        );
    }

    #[test]
    fn bathymetry_bilinear_blends_across_cell_boundary_in_the_field() {
        let side = 48usize;
        let bbox = XZBBox::rect_from_min_max(0, 0, side as i32 - 1, side as i32 - 1).unwrap();
        let ground = all_water_ground(side);
        let bathymetry =
            BathymetryGrid::new(vec![100.0, 1000.0, 100.0, 1000.0], 2, 2, 0, 0, side / 2).unwrap();
        let field = compute_big_water_field_with_bathymetry(
            &ground,
            &bbox,
            &bathymetry,
            NonlinearDepthCompression::default(),
        );

        let left = field.depth_at(12, 12);
        let edge = field.depth_at(24, 12);
        let right = field.depth_at(36, 12);
        assert_eq!(left, 22, "100 m at the first cell centre");
        assert_eq!(right, 77, "1000 m at the second cell centre");
        assert!(
            left < edge && edge < right,
            "the cell boundary must interpolate, got {left}, {edge}, {right}"
        );
    }

    const SIDE: usize = 48;

    fn ground_from(grid: Vec<Vec<u8>>) -> Ground {
        let (w, h) = (grid[0].len(), grid.len());
        let lc = LandCoverData {
            grid,
            water_distance: vec![vec![0u8; w]; h],
            water_blend_cache: once_cell::sync::OnceCell::new(),
            width: w,
            height: h,
            cells_per_meter: 1.0,
        };
        ground_with_land_cover_and_elevation(lc, w, h)
    }

    fn water_grid(cells: impl Fn(usize, usize) -> bool) -> Vec<Vec<u8>> {
        (0..SIDE)
            .map(|z| {
                (0..SIDE)
                    .map(|x| if cells(x, z) { LC_WATER } else { 10 })
                    .collect()
            })
            .collect()
    }

    /// Reference traversal: one growing index list per component, walked with a head
    /// pointer, with the depths baked once the whole component has been collected.
    fn single_pass_reference(
        ground: &Ground,
        xzbbox: &XZBBox,
    ) -> (Vec<u8>, usize, usize, i32, i32) {
        let (min_x, max_x) = (xzbbox.min_x(), xzbbox.max_x());
        let (min_z, max_z) = (xzbbox.min_z(), xzbbox.max_z());
        let (wmin_x, wmin_z, wmax_x, wmax_z) = match ground.lc_water_block_bounds() {
            Some((lx, lz, hx, hz)) => (min_x + lx, min_z + lz, min_x + hx, min_z + hz),
            None => return (Vec::new(), 0, 0, 0, 0),
        };
        let smin_x = (wmin_x - 1).max(min_x);
        let smax_x = (wmax_x + 1).min(max_x);
        let smin_z = (wmin_z - 1).max(min_z);
        let smax_z = (wmax_z + 1).min(max_z);
        let sw = (smax_x - smin_x + 1) as usize;
        let sh = (smax_z - smin_z + 1) as usize;
        let total = sw * sh;

        let mut dt = vec![0u8; total];
        for z in smin_z..=smax_z {
            let row = (z - smin_z) as usize * sw;
            for x in smin_x..=smax_x {
                if ground.cover_class(XZPoint::new(x - min_x, z - min_z)) == LC_WATER {
                    dt[row + (x - smin_x) as usize] = DT_MAX;
                }
            }
        }
        chamfer_3_4_dt(&mut dt, sw, sh);

        let mut depth = vec![0u8; total.div_ceil(2)];
        let mut visited = vec![0u64; total.div_ceil(64)];
        let mut comp: Vec<u32> = Vec::new();
        for start in 0..total {
            if dt[start] == 0 || bit_get(&visited, start) {
                continue;
            }
            comp.clear();
            comp.push(start as u32);
            bit_set(&mut visited, start);
            let mut comp_max = 0u8;
            let mut head = 0;
            while head < comp.len() {
                let idx = comp[head] as usize;
                head += 1;
                comp_max = comp_max.max(dt[idx]);
                let i = idx % sw;
                let j = idx / sw;
                let mut visit = |n: usize, comp: &mut Vec<u32>| {
                    if dt[n] != 0 && !bit_get(&visited, n) {
                        bit_set(&mut visited, n);
                        comp.push(n as u32);
                    }
                };
                if i > 0 {
                    visit(idx - 1, &mut comp);
                }
                if i + 1 < sw {
                    visit(idx + 1, &mut comp);
                }
                if j > 0 {
                    visit(idx - sw, &mut comp);
                }
                if j + 1 < sh {
                    visit(idx + sw, &mut comp);
                }
            }
            let cm = u16::from(comp_max);
            for &c in &comp {
                let idx = c as usize;
                let x = smin_x + (idx % sw) as i32;
                let z = smin_z + (idx / sw) as i32;
                let d = ocean_depth_for_cell(x, z, u16::from(dt[idx]), cm);
                nibble_set(&mut depth, idx, d as u8);
            }
        }
        (depth, sw, sh, smin_x, smin_z)
    }

    fn assert_matches_reference(label: &str, grid: Vec<Vec<u8>>) -> BigWaterField {
        let bbox = XZBBox::rect_from_min_max(0, 0, SIDE as i32 - 1, SIDE as i32 - 1).unwrap();
        let ground = ground_from(grid);
        let field = compute_big_water_field(&ground, &bbox);
        let (depth, sw, sh, smin_x, smin_z) = single_pass_reference(&ground, &bbox);
        assert_eq!((field.width, field.height), (sw, sh), "{label}: sub-rect");
        assert_eq!(
            (field.min_x, field.min_z),
            (smin_x, smin_z),
            "{label}: origin"
        );
        assert_eq!(field.depth, depth, "{label}: baked depths differ");
        assert!(
            depth.iter().any(|&b| b != 0),
            "{label}: no depth was carved, the comparison is vacuous"
        );
        field
    }

    #[test]
    fn frontier_walk_bakes_the_same_depths_as_the_single_pass_walk() {
        assert_matches_reference(
            "one open lake",
            water_grid(|x, z| (8..40).contains(&x) && (8..40).contains(&z)),
        );

        assert_matches_reference(
            "two components of different size",
            water_grid(|x, z| {
                ((2..22).contains(&x) && (2..22).contains(&z))
                    || ((30..44).contains(&x) && (30..44).contains(&z))
            }),
        );

        // Diagonal-only contact: 4-connectivity must keep these two components apart,
        // so each keeps its own comp_max and its own depth tier.
        assert_matches_reference(
            "diagonally touching bodies",
            water_grid(|x, z| {
                ((2..24).contains(&x) && (2..24).contains(&z))
                    || ((24..46).contains(&x) && (24..46).contains(&z))
            }),
        );

        // A ring around an island, plus a corridor: the re-walk has to reach every cell
        // through a shape where a level frontier and a head-pointer queue diverge in order.
        assert_matches_reference(
            "ring with an island and a corridor",
            water_grid(|x, z| {
                let ring = (4..36).contains(&x)
                    && (4..36).contains(&z)
                    && !((14..26).contains(&x) && (14..26).contains(&z));
                let corridor = (36..46).contains(&x) && (18..22).contains(&z);
                ring || corridor
            }),
        );
    }

    #[test]
    fn a_second_body_does_not_change_the_first_ones_depths() {
        let lone = assert_matches_reference(
            "lone lake",
            water_grid(|x, z| (2..22).contains(&x) && (2..22).contains(&z)),
        );
        let paired = assert_matches_reference(
            "same lake beside a larger one",
            water_grid(|x, z| {
                ((2..22).contains(&x) && (2..22).contains(&z))
                    || ((26..46).contains(&x) && (26..46).contains(&z))
            }),
        );
        for z in 2..22 {
            for x in 2..22 {
                assert_eq!(
                    lone.depth_at(x, z),
                    paired.depth_at(x, z),
                    "cell ({x},{z}) changed when an unrelated component was added"
                );
            }
        }
    }
}
