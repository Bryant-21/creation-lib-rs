use flate2::read::ZlibDecoder;
use memmap2::MmapOptions;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Read;
use std::sync::Arc;

const HEADER_LEN: usize = 0x2c;
const CELL_SAMPLES: usize = 128;
const TILE_CELLS: usize = 8;
const TILE_SAMPLE_WIDTH: usize = TILE_CELLS * CELL_SAMPLES;
const TILE_SAMPLE_COUNT: usize = TILE_SAMPLE_WIDTH * TILE_SAMPLE_WIDTH;
const TILE_VERTEX_COLOR_WIDTH: usize = TILE_CELLS * 32;
const TILE_VERTEX_COLOR_SAMPLE_COUNT: usize = TILE_VERTEX_COLOR_WIDTH * TILE_VERTEX_COLOR_WIDTH;
const ZLIB_ENTRY_LEN: usize = 8;
const HEIGHT_LAND_BLOCK_LEN: usize = 49152;
const STARFIELD_HEIGHT_LAND_BLOCK_LEN: usize = 65536;
const GROUND_COVER_BLOCK_LEN: usize = 16384;
const VERTEX_COLOR_BLOCK_LEN: usize = 32768;

#[derive(Debug, thiserror::Error)]
pub enum BtdError {
    #[error("BTD input I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("BTD file is too small")]
    Truncated,
    #[error("input file format is not BTD")]
    BadMagic,
    #[error("unsupported BTD format version {0}")]
    UnsupportedVersion(u32),
    #[error("requested cell ({0}, {1}) is outside BTD bounds")]
    CellOutOfBounds(i32, i32),
    #[error("unsupported BTD lod {0}")]
    UnsupportedLod(u8),
    #[error("invalid raw terrain patch: {0}")]
    InvalidRawPatch(&'static str),
    #[error("zlib decode failed: {0}")]
    Zlib(String),
    #[error("BTD offset is outside file: {0}")]
    BadOffset(usize),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BtdHeaderReport {
    pub magic: String,
    pub version: u32,
    pub world_height_min: f32,
    pub world_height_max: f32,
    pub resolution_x: u32,
    pub resolution_y: u32,
    pub cell_min_x: i32,
    pub cell_min_y: i32,
    pub cell_max_x: i32,
    pub cell_max_y: i32,
    pub ltex_count: u32,
}

#[derive(Debug, Clone)]
pub struct BtdHeader {
    pub version: u32,
    pub world_height_min: f32,
    pub world_height_max: f32,
    pub resolution_x: u32,
    pub resolution_y: u32,
    pub cell_min_x: i32,
    pub cell_min_y: i32,
    pub cell_max_x: i32,
    pub cell_max_y: i32,
    pub cells_x: usize,
    pub cells_y: usize,
    pub ltex_count: usize,
    pub ltex_offset: usize,
    pub cell_height_minmax_offset: usize,
    pub ltex_map_offset: usize,
    pub gcvr_count: usize,
    pub gcvr_offset: usize,
    pub gcvr_map_offset: usize,
    pub height_lod4_offset: usize,
    pub land_texture_lod4_offset: usize,
    pub vertex_color_lod4_offset: usize,
    pub zlib_table_offset: usize,
    pub zlib_lod3_offset: usize,
    pub zlib_lod2_offset: usize,
    pub zlib_lod1_offset: usize,
    pub zlib_lod0_offset: usize,
    pub zlib_data_offset: usize,
    pub is_starfield_layout: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CellTextureSet {
    pub quadrants: Vec<QuadrantTextureSet>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuadrantTextureSet {
    pub base: Option<u8>,
    pub base_source_slot: Option<u8>,
    pub additional: [Option<u8>; 5],
    pub additional_source_slots: [Option<u8>; 5],
    pub ground_cover: [Option<u8>; 8],
}

pub const RAW_SELECTOR_SIDE: usize = 67;
pub const RAW_COLOR_SIDE: usize = 19;

#[derive(Debug, Clone, PartialEq)]
pub struct RawTerrainPatch {
    pub storage_origin: [i32; 2],
    pub native_grid_origin: [f32; 2],
    pub selectors: Vec<u16>,
    pub palettes: [[u8; 8]; 9],
    pub colors: Vec<u16>,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
struct TileData {
    x0: u16,
    y0: u16,
    block_mask: u32,
    heights: Vec<u16>,
    land_alphas: Vec<u16>,
    ground_cover: Vec<u8>,
    vertex_color: Vec<u16>,
}

struct CellTileSource {
    tile: Arc<TileData>,
    local_x: usize,
    local_y: usize,
    lod: u8,
    kind: ExtractKind,
}

impl CellTileSource {
    fn extract(&self, reorder_alpha: bool) -> Vec<u16> {
        let source = match self.kind {
            ExtractKind::Height => &self.tile.heights,
            ExtractKind::LandAlpha => &self.tile.land_alphas,
            ExtractKind::TerrainColor => unreachable!(),
        };
        let step = 1usize << self.lod;
        let samples = CELL_SAMPLES >> self.lod;
        let sample_x = self.local_x * CELL_SAMPLES;
        let sample_y = self.local_y * CELL_SAMPLES;
        let mut result = Vec::with_capacity(samples * samples);
        for row in 0..samples {
            let row_start = (sample_y + row * step) * TILE_SAMPLE_WIDTH + sample_x;
            for column in 0..samples {
                result.push(source[row_start + column * step]);
            }
        }
        if reorder_alpha && matches!(self.kind, ExtractKind::LandAlpha) {
            reorder_land_alpha_bits(&mut result);
        }
        result
    }
}

pub(crate) struct CellLandAlphaSource(CellTileSource);

impl CellLandAlphaSource {
    pub(crate) fn extract(&self) -> Vec<u16> {
        self.0.extract(true)
    }
}

enum BtdBytes {
    Mapped(memmap2::Mmap),
    Archived(Vec<u8>),
}

impl std::ops::Deref for BtdBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Mapped(bytes) => bytes,
            Self::Archived(bytes) => bytes,
        }
    }
}

pub struct BtdFile {
    bytes: Arc<BtdBytes>,
    header: BtdHeader,
    ltex_form_ids: Vec<u32>,
    gcvr_form_ids: Vec<u32>,
    tile_cache: HashMap<u32, Arc<TileData>>,
    tile_cache_hits: u64,
    tile_cache_misses: u64,
    // Tiles decoded ahead by `prefetch_height_land_tiles`. A `load_tile` miss takes its tile from here, so hit/miss
    // counts and cache contents match on-demand decoding.
    prefetched_tiles: HashMap<u32, TileData>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BtdTileCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub cached_tiles: u64,
    pub cached_payload_bytes: u64,
    pub cached_height_payload_bytes: u64,
    pub cached_land_alpha_payload_bytes: u64,
    pub cached_ground_cover_payload_bytes: u64,
    pub cached_vertex_color_payload_bytes: u64,
}

#[derive(Debug, Clone, Copy)]
enum ExtractKind {
    Height,
    LandAlpha,
    TerrainColor,
}

impl BtdHeader {
    pub fn to_report(&self) -> BtdHeaderReport {
        BtdHeaderReport {
            magic: "BTDB".to_owned(),
            version: self.version,
            world_height_min: self.world_height_min,
            world_height_max: self.world_height_max,
            resolution_x: self.resolution_x,
            resolution_y: self.resolution_y,
            cell_min_x: self.cell_min_x,
            cell_min_y: self.cell_min_y,
            cell_max_x: self.cell_max_x,
            cell_max_y: self.cell_max_y,
            ltex_count: self.ltex_count as u32,
        }
    }
}

impl BtdFile {
    pub fn open_header(path: &str) -> Result<BtdHeader, BtdError> {
        let bytes = source_vfs::read(path)?;
        Self::parse_header(&bytes)
    }

    pub fn open(path: &str) -> Result<Self, BtdError> {
        let bytes = match source_vfs::open(path)? {
            source_vfs::SourceFile::Disk(file) => {
                if file.metadata()?.len() < HEADER_LEN as u64 {
                    return Err(BtdError::Truncated);
                }
                // SAFETY: source terrain files remain immutable while the mapping is in use.
                BtdBytes::Mapped(unsafe { MmapOptions::new().map(&file) }?)
            }
            source_vfs::SourceFile::Archived(bytes) => BtdBytes::Archived(bytes.into_inner()),
        };
        let header = Self::parse_header(&bytes)?;
        let mut ltex_form_ids = Vec::with_capacity(header.ltex_count);
        for index in 0..header.ltex_count {
            ltex_form_ids.push(read_u32(&bytes, header.ltex_offset + index * 4)?);
        }
        let mut gcvr_form_ids = Vec::with_capacity(header.gcvr_count);
        for index in 0..header.gcvr_count {
            gcvr_form_ids.push(read_u32(&bytes, header.gcvr_offset + index * 4)?);
        }
        Ok(Self {
            bytes: Arc::new(bytes),
            header,
            ltex_form_ids,
            gcvr_form_ids,
            tile_cache: HashMap::new(),
            tile_cache_hits: 0,
            tile_cache_misses: 0,
            prefetched_tiles: HashMap::new(),
        })
    }

    pub fn header(&self) -> &BtdHeader {
        &self.header
    }

    /// Shares the source bytes and decoded tiles; tiles the copy decodes itself stay its own.
    pub(crate) fn share(&self) -> Self {
        Self {
            bytes: Arc::clone(&self.bytes),
            header: self.header.clone(),
            ltex_form_ids: self.ltex_form_ids.clone(),
            gcvr_form_ids: self.gcvr_form_ids.clone(),
            tile_cache: self.tile_cache.clone(),
            tile_cache_hits: 0,
            tile_cache_misses: 0,
            prefetched_tiles: HashMap::new(),
        }
    }

    pub(crate) fn prewarm_tiles(&mut self, min_x: i32, min_y: i32, max_x: i32, max_y: i32, heights: bool) -> Result<(), BtdError> {
        let h = &self.header;
        let tile_of = |cell: i32, min: i32, max: i32| (cell.clamp(min, max) - min) as usize / TILE_CELLS;
        let (x0, x1) = (tile_of(min_x, h.cell_min_x, h.cell_max_x), tile_of(max_x, h.cell_min_x, h.cell_max_x));
        let (y0, y1) = (tile_of(min_y, h.cell_min_y, h.cell_max_y), tile_of(max_y, h.cell_min_y, h.cell_max_y));
        for tile_y in y0..=y1 {
            for tile_x in x0..=x1 {
                if heights {
                    self.load_tile(tile_x, tile_y, 0, ExtractKind::Height)?;
                }
                self.load_tile(tile_x, tile_y, 2, ExtractKind::TerrainColor)?;
            }
        }
        Ok(())
    }

    /// Decodes in parallel the LOD-`lod` height/land-alpha tiles for the in-bounds rows of `cell_rows`. Nothing is
    /// cached or counted; a failed decode is left to `load_tile` to report.
    pub(crate) fn prefetch_height_land_tiles(
        &mut self,
        min_x: i32,
        max_x: i32,
        cell_rows: &[i32],
        lod: u8,
    ) {
        self.prefetch_tiles(min_x, max_x, cell_rows, lod, ExtractKind::LandAlpha);
    }

    pub(crate) fn prefetch_height_tiles(&mut self, min_x: i32, max_x: i32, cell_rows: &[i32]) {
        self.prefetch_tiles(min_x, max_x, cell_rows, 0, ExtractKind::Height);
    }

    fn prefetch_tiles(
        &mut self, min_x: i32, max_x: i32, cell_rows: &[i32], lod: u8, kind: ExtractKind,
    ) {
        let h = &self.header;
        let tiles_x = h.cells_x.div_ceil(TILE_CELLS);
        let tile_x_of = |cell: i32| {
            (cell.clamp(h.cell_min_x, h.cell_max_x) - h.cell_min_x) as usize / TILE_CELLS
        };
        let mut wanted = Vec::new();
        for &cell_y in cell_rows {
            if cell_y < h.cell_min_y || cell_y > h.cell_max_y {
                continue;
            }
            let tile_y = (cell_y - h.cell_min_y) as usize / TILE_CELLS;
            for tile_x in tile_x_of(min_x)..=tile_x_of(max_x) {
                let cache_key =
                    (u32::from(lod) << 24) | u32::try_from(tile_y * tiles_x + tile_x).unwrap();
                let cached = self
                    .tile_cache
                    .get(&cache_key)
                    .is_some_and(|tile| match kind {
                        ExtractKind::Height => tile.heights.len() >= TILE_SAMPLE_COUNT,
                        ExtractKind::LandAlpha => tile.land_alphas.len() >= TILE_SAMPLE_COUNT,
                        ExtractKind::TerrainColor => unreachable!(),
                    });
                let tile = (tile_x, tile_y, cache_key);
                if !cached
                    && !self.prefetched_tiles.contains_key(&cache_key)
                    && !wanted.contains(&tile)
                {
                    wanted.push(tile);
                }
            }
        }
        let this = &*self;
        let decoded: Vec<_> = wanted
            .par_iter()
            .filter_map(|&(tile_x, tile_y, cache_key)| {
                this.read_tile(tile_x, tile_y, lod, kind)
                    .ok()
                    .map(|tile| (cache_key, tile))
            })
            .collect();
        self.prefetched_tiles.extend(decoded);
    }

    pub fn tile_cache_stats(&self) -> BtdTileCacheStats {
        let cached_height_payload_bytes = self
            .tile_cache
            .values()
            .map(|tile| tile.heights.len() * std::mem::size_of::<u16>())
            .sum::<usize>();
        let cached_land_alpha_payload_bytes = self
            .tile_cache
            .values()
            .map(|tile| tile.land_alphas.len() * std::mem::size_of::<u16>())
            .sum::<usize>();
        let cached_ground_cover_payload_bytes = self
            .tile_cache
            .values()
            .map(|tile| tile.ground_cover.len())
            .sum::<usize>();
        let cached_vertex_color_payload_bytes = self
            .tile_cache
            .values()
            .map(|tile| tile.vertex_color.len() * std::mem::size_of::<u16>())
            .sum::<usize>();
        let cached_payload_bytes = cached_height_payload_bytes
            + cached_land_alpha_payload_bytes
            + cached_ground_cover_payload_bytes
            + cached_vertex_color_payload_bytes;
        BtdTileCacheStats {
            hits: self.tile_cache_hits,
            misses: self.tile_cache_misses,
            cached_tiles: self.tile_cache.len() as u64,
            cached_payload_bytes: cached_payload_bytes as u64,
            cached_height_payload_bytes: cached_height_payload_bytes as u64,
            cached_land_alpha_payload_bytes: cached_land_alpha_payload_bytes as u64,
            cached_ground_cover_payload_bytes: cached_ground_cover_payload_bytes as u64,
            cached_vertex_color_payload_bytes: cached_vertex_color_payload_bytes as u64,
        }
    }

    pub(crate) fn release_land_alpha_payloads(&mut self) -> u64 {
        self.tile_cache
            .values_mut()
            .map(|tile| {
                let tile = Arc::make_mut(tile);
                let released = tile.land_alphas.len() * std::mem::size_of::<u16>();
                drop(std::mem::take(&mut tile.land_alphas));
                released as u64
            })
            .sum()
    }

    pub(crate) fn release_heights_before_cell_row(&mut self, cell_y: i64) {
        let relative_y = cell_y.saturating_sub(i64::from(self.header.cell_min_y));
        for tile in self.tile_cache.values_mut() {
            if !tile.heights.is_empty() && i64::from(tile.y0) + TILE_CELLS as i64 <= relative_y {
                drop(std::mem::take(&mut Arc::make_mut(tile).heights));
            }
        }
    }

    pub(crate) fn release_land_alpha_before_cell_row(&mut self, cell_y: i32) -> u64 {
        let relative_y = i64::from(cell_y) - i64::from(self.header.cell_min_y);
        self.tile_cache
            .values_mut()
            .filter(|tile| i64::from(tile.y0) + TILE_CELLS as i64 <= relative_y)
            .map(|tile| {
                let tile = Arc::make_mut(tile);
                let bytes = tile.land_alphas.len() * std::mem::size_of::<u16>();
                drop(std::mem::take(&mut tile.land_alphas));
                bytes as u64
            })
            .sum()
    }

    /// Replaces layers by object id; layers given the same replacement blend as one.
    pub fn replace_land_textures(&mut self, replacement: impl Fn(u32) -> Option<u32>) {
        for id in &mut self.ltex_form_ids {
            *id = replacement(*id & 0x00FF_FFFF).unwrap_or(*id);
        }
    }

    pub fn land_texture_form_id(&self, index: usize) -> Option<u32> {
        self.ltex_form_ids.get(index).copied()
    }

    pub fn ground_cover_form_id(&self, index: usize) -> Option<u32> {
        self.gcvr_form_ids.get(index).copied()
    }

    pub fn cell_height_map_u16(
        &mut self,
        cell_x: i32,
        cell_y: i32,
        lod: u8,
    ) -> Result<Vec<u16>, BtdError> {
        self.extract_cell_u16(cell_x, cell_y, lod, ExtractKind::Height, true)
    }

    pub fn cell_land_alpha_u16(
        &mut self,
        cell_x: i32,
        cell_y: i32,
        lod: u8,
    ) -> Result<Vec<u16>, BtdError> {
        self.extract_cell_u16(cell_x, cell_y, lod, ExtractKind::LandAlpha, true)
    }

    /// Native selector words retain the original five 3-bit groups and unused high bit.
    pub fn cell_raw_land_alpha_u16(
        &mut self, cell_x: i32, cell_y: i32, lod: u8,
    ) -> Result<Vec<u16>, BtdError> {
        self.extract_cell_u16(cell_x, cell_y, lod, ExtractKind::LandAlpha, false)
    }

    pub fn cell_raw_ltex_palettes(&self, cell_x: i32, cell_y: i32) -> Result<[[u8; 8]; 4], BtdError> {
        self.assert_cell_in_bounds(cell_x, cell_y)?;
        let x = usize::try_from(cell_x - self.header.cell_min_x).unwrap();
        let y = usize::try_from(cell_y - self.header.cell_min_y).unwrap();
        let mut palettes = [[0u8; 8]; 4];
        for (q, palette) in palettes.iter_mut().enumerate() {
            let offset = ((((y << 1) | (q >> 1)) * (self.header.cells_x << 1) + ((x << 1) | (q & 1))) << 3)
                + self.header.ltex_map_offset;
            ensure_range(&self.bytes, offset, 8)?;
            palette.copy_from_slice(&self.bytes[offset..offset + 8]);
        }
        Ok(palettes)
    }

    pub fn raw_terrain_patch(&mut self, storage_origin: [i32; 2]) -> Result<RawTerrainPatch, BtdError> {
        if self.header.is_starfield_layout || storage_origin.iter().any(|v| v.rem_euclid(64) != 0) {
            return Err(BtdError::InvalidRawPatch("FO76 source origin must align to a 64-sample quadrant"));
        }
        if self.header.resolution_x as u64 != self.header.cells_x as u64 * 128 ||
            self.header.resolution_y as u64 != self.header.cells_y as u64 * 128 {
            return Err(BtdError::InvalidRawPatch("FO76 source dimensions must match the cell extent"));
        }
        let minimum = [i64::from(self.header.cell_min_x) * 128, i64::from(self.header.cell_min_y) * 128];
        let maximum = [(i64::from(self.header.cell_max_x) + 1) * 128 - 1,
                       (i64::from(self.header.cell_max_y) + 1) * 128 - 1];
        let origin = storage_origin.map(i64::from);
        if (0..2).any(|axis| origin[axis] + 65 < minimum[axis] || origin[axis] - 1 > maximum[axis]) {
            return Err(BtdError::InvalidRawPatch("requested rectangle is wholly outside BTD bounds"));
        }
        let in_bounds = |x: i64, y: i64| x >= minimum[0] && x <= maximum[0] && y >= minimum[1] && y <= maximum[1];
        let mut selectors = vec![0u16; RAW_SELECTOR_SIDE * RAW_SELECTOR_SIDE];
        let mut source_cells = HashMap::new();
        for row in 0..RAW_SELECTOR_SIDE {
            for column in 0..RAW_SELECTOR_SIDE {
                let x = origin[0] + column as i64 - 1;
                let y = origin[1] + row as i64 - 1;
                if !in_bounds(x, y) { continue; }
                let cell = (x.div_euclid(128) as i32, y.div_euclid(128) as i32);
                if let std::collections::hash_map::Entry::Vacant(entry) = source_cells.entry(cell) {
                    entry.insert(self.cell_raw_land_alpha_u16(cell.0, cell.1, 0)?);
                }
                selectors[row * RAW_SELECTOR_SIDE + column] = source_cells[&cell][
                    y.rem_euclid(128) as usize * 128 + x.rem_euclid(128) as usize];
            }
        }
        let mut palettes = [[0u8; 8]; 9];
        for row in 0..3 {
            for column in 0..3 {
                let x = origin[0] + (column as i64 - 1) * 64;
                let y = origin[1] + (row as i64 - 1) * 64;
                if !in_bounds(x, y) { continue; }
                let cell = (x.div_euclid(128) as i32, y.div_euclid(128) as i32);
                let source = self.cell_raw_ltex_palettes(cell.0, cell.1)?;
                let quadrant = (y.rem_euclid(128) / 64 * 2 + x.rem_euclid(128) / 64) as usize;
                palettes[row * 3 + column] = source[quadrant];
            }
        }
        let mut colors = vec![0u16; RAW_COLOR_SIDE * RAW_COLOR_SIDE];
        source_cells.clear();
        for row in 0..RAW_COLOR_SIDE {
            for column in 0..RAW_COLOR_SIDE {
                let x = origin[0] + (column as i64 - 1) * 4;
                let y = origin[1] + (row as i64 - 1) * 4;
                if !in_bounds(x, y) { continue; }
                let cell = (x.div_euclid(128) as i32, y.div_euclid(128) as i32);
                if let std::collections::hash_map::Entry::Vacant(entry) = source_cells.entry(cell) {
                    entry.insert(self.cell_terrain_color_u16(cell.0, cell.1, 2)?);
                }
                colors[row * RAW_COLOR_SIDE + column] = source_cells[&cell][
                    y.rem_euclid(128) as usize / 4 * 32 + x.rem_euclid(128) as usize / 4];
            }
        }
        let native_grid_origin = [
            (origin[0] - minimum[0]) as f32 - self.header.resolution_x as f32 * 0.5,
            (origin[1] - minimum[1]) as f32 - self.header.resolution_y as f32 * 0.5,
        ];
        Ok(RawTerrainPatch { storage_origin, native_grid_origin, selectors, palettes, colors })
    }

    pub fn cell_terrain_color_u16(
        &mut self,
        cell_x: i32,
        cell_y: i32,
        lod: u8,
    ) -> Result<Vec<u16>, BtdError> {
        self.extract_cell_u16(cell_x, cell_y, lod, ExtractKind::TerrainColor, true)
    }

    pub fn cell_texture_set(&self, cell_x: i32, cell_y: i32) -> Result<CellTextureSet, BtdError> {
        self.assert_cell_in_bounds(cell_x, cell_y)?;
        let x = usize::try_from(cell_x - self.header.cell_min_x).unwrap();
        let y = usize::try_from(cell_y - self.header.cell_min_y).unwrap();
        let mut quadrants = Vec::with_capacity(4);
        for q in 0..4usize {
            let offset =
                ((((y << 1) | (q >> 1)) * (self.header.cells_x << 1) + ((x << 1) | (q & 1))) << 3)
                    + self.header.ltex_map_offset;
            let mut slots = [None; 6];
            let mut slot_source_slots = [None; 6];
            let mut ground_cover = [None; 8];
            for i in 0..8usize {
                let raw = read_u8(&self.bytes, offset + i)?;
                let decoded = decode_reversed_index(raw, self.header.ltex_count);
                if i < 5 {
                    slots[5 - i] = decoded;
                    slot_source_slots[5 - i] = decoded.map(|_| i as u8);
                }
                if decoded.is_some() {
                    slots[0] = decoded;
                    slot_source_slots[0] = Some(i as u8);
                }
            }
            let gcvr_offset =
                ((((y << 1) | (q >> 1)) * (self.header.cells_x << 1) + ((x << 1) | (q & 1))) << 3)
                    + self.header.gcvr_map_offset;
            for (i, slot) in ground_cover.iter_mut().enumerate() {
                let raw = read_u8(&self.bytes, gcvr_offset + i)?;
                *slot = decode_direct_index(raw, self.header.gcvr_count);
            }
            quadrants.push(QuadrantTextureSet {
                base: slots[0],
                base_source_slot: slot_source_slots[0],
                additional: [slots[1], slots[2], slots[3], slots[4], slots[5]],
                additional_source_slots: [
                    slot_source_slots[1],
                    slot_source_slots[2],
                    slot_source_slots[3],
                    slot_source_slots[4],
                    slot_source_slots[5],
                ],
                ground_cover,
            });
        }
        Ok(CellTextureSet { quadrants })
    }

    pub fn cell_ground_cover_mask_u8(
        &self,
        cell_x: i32,
        cell_y: i32,
        lod: u8,
    ) -> Result<Vec<u8>, BtdError> {
        if lod > 4 {
            return Err(BtdError::UnsupportedLod(lod));
        }
        self.assert_cell_in_bounds(cell_x, cell_y)?;
        let samples = CELL_SAMPLES >> lod;
        if self.header.gcvr_count == 0 {
            return Ok(vec![0; samples * samples]);
        }

        let x = usize::try_from(cell_x - self.header.cell_min_x).unwrap();
        let y = usize::try_from(cell_y - self.header.cell_min_y).unwrap();
        let block_index = y * self.header.cells_x + x;
        let block = self.read_zlib_block_len(0, block_index, 1, GROUND_COVER_BLOCK_LEN)?;
        let step = 1usize << lod;
        let half = samples >> 1;
        let candidate_masks = [
            self.ground_cover_candidate_mask(cell_x, cell_y, 0)?,
            self.ground_cover_candidate_mask(cell_x, cell_y, 1)?,
            self.ground_cover_candidate_mask(cell_x, cell_y, 2)?,
            self.ground_cover_candidate_mask(cell_x, cell_y, 3)?,
        ];
        let mut result = Vec::with_capacity(samples * samples);
        for row in 0..samples {
            for column in 0..samples {
                let quadrant = u8::from(column >= half) | (u8::from(row >= half) << 1);
                let source = block[(row * step) * CELL_SAMPLES + column * step];
                let mask =
                    reorder_ground_cover_bits(source) & candidate_masks[usize::from(quadrant)];
                result.push(mask);
            }
        }
        Ok(result)
    }

    fn parse_header(bytes: &[u8]) -> Result<BtdHeader, BtdError> {
        if bytes.len() < HEADER_LEN {
            return Err(BtdError::Truncated);
        }
        if bytes.get(0..4) != Some(b"BTDB") {
            return Err(BtdError::BadMagic);
        }

        let version = read_u32(bytes, 0x04)?;
        if version != 5 && version != 6 {
            return Err(BtdError::UnsupportedVersion(version));
        }

        let world_height_min = read_f32(bytes, 0x08)?;
        let world_height_max = read_f32(bytes, 0x0c)?;
        let resolution_x = read_u32(bytes, 0x10)?;
        let resolution_y = read_u32(bytes, 0x14)?;
        let mut cell_min_x = read_i32(bytes, 0x18)?;
        let mut cell_min_y = read_i32(bytes, 0x1c)?;
        let mut cell_max_x = read_i32(bytes, 0x20)?;
        let mut cell_max_y = read_i32(bytes, 0x24)?;

        // Starfield BTD keeps the FO76 BTDB container and versions but zeroes the SW/NE cell coordinates and has no
        // ground-cover or vertex-color sections; bounds come from the height-map resolution. `resolution_x/y > 128`
        // rules out a one-cell FO76 world, which also reads as all-zero bounds. Reference: fo76utils btdfile.cpp (BTDFile::BTDFile).
        let is_starfield_layout = cell_min_x == 0
            && cell_min_y == 0
            && cell_max_x == 0
            && cell_max_y == 0
            && resolution_x > 128
            && resolution_y > 128;
        if is_starfield_layout {
            // No x8 here, unlike fo76utils' `worldHeightMin *= 8.0f`: Starfield's header floats are already
            // world units, as placed-ref Z ranges, WRLD LandData and slope plausibility confirm.
            cell_min_x =
                -(i32::try_from(resolution_x >> 8).map_err(|_| BtdError::BadOffset(0x10))?);
            cell_min_y =
                -(i32::try_from(resolution_y >> 8).map_err(|_| BtdError::BadOffset(0x14))?);
            cell_max_x = cell_min_x
                + i32::try_from(resolution_x >> 7).map_err(|_| BtdError::BadOffset(0x10))?
                - 1;
            cell_max_y = cell_min_y
                + i32::try_from(resolution_y >> 7).map_err(|_| BtdError::BadOffset(0x14))?
                - 1;
        }

        let ltex_count =
            usize::try_from(read_u32(bytes, 0x28)?).map_err(|_| BtdError::BadOffset(0x28))?;
        let cells_x = checked_cell_span(cell_min_x, cell_max_x, 0x20)?;
        let cells_y = checked_cell_span(cell_min_y, cell_max_y, 0x24)?;
        let cell_count = checked_mul(cells_x, cells_y, HEADER_LEN)?;

        let ltex_offset = HEADER_LEN;
        let cell_height_minmax_offset =
            checked_add(ltex_offset, checked_mul(ltex_count, 4, ltex_offset)?)?;
        let ltex_map_offset = checked_add(
            cell_height_minmax_offset,
            checked_mul(cell_count, 8, cell_height_minmax_offset)?,
        )?;

        // Starfield BTD has no GCVR section; LOD4 height data starts right after the LTEX quadrant map.
        let (gcvr_count, gcvr_offset, gcvr_map_offset, height_lod4_offset) = if is_starfield_layout
        {
            let after_ltex_map = checked_add(
                ltex_map_offset,
                checked_mul(cell_count, 32, ltex_map_offset)?,
            )?;
            (0usize, ltex_offset, ltex_offset, after_ltex_map)
        } else {
            let gcvr_count_offset = checked_add(
                ltex_map_offset,
                checked_mul(cell_count, 32, ltex_map_offset)?,
            )?;
            let gcvr_count = usize::try_from(read_u32(bytes, gcvr_count_offset)?)
                .map_err(|_| BtdError::BadOffset(gcvr_count_offset))?;
            let gcvr_offset = checked_add(gcvr_count_offset, 4)?;
            let gcvr_map_offset =
                checked_add(gcvr_offset, checked_mul(gcvr_count, 4, gcvr_offset)?)?;
            let after_gcvr_map = checked_add(
                gcvr_map_offset,
                checked_mul(cell_count, 32, gcvr_map_offset)?,
            )?;
            (gcvr_count, gcvr_offset, gcvr_map_offset, after_gcvr_map)
        };

        let land_texture_lod4_offset = checked_add(
            height_lod4_offset,
            checked_mul(cell_count, 128, height_lod4_offset)?,
        )?;

        // No vertex-color LOD4 section either: the ZLib block table follows the land-texture LOD4 data.
        let (vertex_color_lod4_offset, zlib_table_offset) = if is_starfield_layout {
            let zlib_table_offset = checked_add(
                land_texture_lod4_offset,
                checked_mul(cell_count, 128, land_texture_lod4_offset)?,
            )?;
            (land_texture_lod4_offset, zlib_table_offset)
        } else {
            let vertex_color_lod4_offset = checked_add(
                land_texture_lod4_offset,
                checked_mul(cell_count, 128, land_texture_lod4_offset)?,
            )?;
            let zlib_table_offset = checked_add(
                vertex_color_lod4_offset,
                checked_mul(cell_count, 128, vertex_color_lod4_offset)?,
            )?;
            (vertex_color_lod4_offset, zlib_table_offset)
        };

        // Starfield ZLib block tables hold one entry per block at every LOD, with no second stream to
        // interleave.
        let zlib_lod3_offset = zlib_table_offset;
        let zlib_lod3_block_count =
            checked_mul(cells_y.div_ceil(8), cells_x.div_ceil(8), zlib_lod3_offset)?;
        let zlib_lod3_entry_count = if is_starfield_layout {
            zlib_lod3_block_count
        } else {
            checked_mul(zlib_lod3_block_count, 2, zlib_lod3_offset)?
        };
        let zlib_lod2_offset = checked_add(
            zlib_lod3_offset,
            checked_mul(zlib_lod3_entry_count, ZLIB_ENTRY_LEN, zlib_lod3_offset)?,
        )?;
        let zlib_lod2_block_count =
            checked_mul(cells_y.div_ceil(4), cells_x.div_ceil(4), zlib_lod2_offset)?;
        let zlib_lod2_entry_count = if is_starfield_layout {
            zlib_lod2_block_count
        } else {
            checked_mul(zlib_lod2_block_count, 2, zlib_lod2_offset)?
        };
        let zlib_lod1_offset = checked_add(
            zlib_lod2_offset,
            checked_mul(zlib_lod2_entry_count, ZLIB_ENTRY_LEN, zlib_lod2_offset)?,
        )?;
        let zlib_lod1_count =
            checked_mul(cells_y.div_ceil(2), cells_x.div_ceil(2), zlib_lod1_offset)?;
        let zlib_lod0_offset = checked_add(
            zlib_lod1_offset,
            checked_mul(zlib_lod1_count, ZLIB_ENTRY_LEN, zlib_lod1_offset)?,
        )?;
        let zlib_lod0_entry_count = if is_starfield_layout {
            cell_count
        } else {
            checked_mul(cell_count, 2, zlib_lod0_offset)?
        };
        let zlib_data_offset = checked_add(
            zlib_lod0_offset,
            checked_mul(zlib_lod0_entry_count, ZLIB_ENTRY_LEN, zlib_lod0_offset)?,
        )?;
        ensure_range(bytes, zlib_data_offset, 0)?;

        Ok(BtdHeader {
            version,
            world_height_min,
            world_height_max,
            resolution_x,
            resolution_y,
            cell_min_x,
            cell_min_y,
            cell_max_x,
            cell_max_y,
            cells_x,
            cells_y,
            ltex_count,
            ltex_offset,
            cell_height_minmax_offset,
            ltex_map_offset,
            gcvr_count,
            gcvr_offset,
            gcvr_map_offset,
            height_lod4_offset,
            land_texture_lod4_offset,
            vertex_color_lod4_offset,
            zlib_table_offset,
            zlib_lod3_offset,
            zlib_lod2_offset,
            zlib_lod1_offset,
            zlib_lod0_offset,
            zlib_data_offset,
            is_starfield_layout,
        })
    }

    fn assert_cell_in_bounds(&self, cell_x: i32, cell_y: i32) -> Result<(), BtdError> {
        if cell_x < self.header.cell_min_x
            || cell_x > self.header.cell_max_x
            || cell_y < self.header.cell_min_y
            || cell_y > self.header.cell_max_y
        {
            return Err(BtdError::CellOutOfBounds(cell_x, cell_y));
        }
        Ok(())
    }

    fn cell_tile_position(&self, cell_x: i32, cell_y: i32) -> Result<(usize, usize, usize, usize), BtdError> {
        self.assert_cell_in_bounds(cell_x, cell_y)?;
        let x = usize::try_from(cell_x - self.header.cell_min_x).unwrap();
        let y = usize::try_from(cell_y - self.header.cell_min_y).unwrap();
        Ok((x / TILE_CELLS, y / TILE_CELLS, x % TILE_CELLS, y % TILE_CELLS))
    }

    /// Loads (and counts) the tile holding a cell; the returned source extracts its samples without the `BtdFile`.
    fn cell_tile_source(
        &mut self,
        cell_x: i32,
        cell_y: i32,
        lod: u8,
        kind: ExtractKind,
    ) -> Result<CellTileSource, BtdError> {
        let (tile_x, tile_y, local_x, local_y) = self.cell_tile_position(cell_x, cell_y)?;
        let tile = Arc::clone(self.load_tile(tile_x, tile_y, lod, kind)?);
        let source = match kind {
            ExtractKind::Height => &tile.heights,
            ExtractKind::LandAlpha => &tile.land_alphas,
            ExtractKind::TerrainColor => unreachable!(),
        };
        if source.len() < TILE_SAMPLE_COUNT {
            return Err(BtdError::BadOffset(source.len()));
        }
        Ok(CellTileSource { tile, local_x, local_y, lod, kind })
    }

    /// `cell_land_alpha_u16` in two steps: the tile is loaded (and counted) now, in call order;
    /// `CellLandAlphaSource::extract` produces the identical samples later.
    pub(crate) fn cell_land_alpha_source(
        &mut self,
        cell_x: i32,
        cell_y: i32,
        lod: u8,
    ) -> Result<CellLandAlphaSource, BtdError> {
        if lod > 4 {
            return Err(BtdError::UnsupportedLod(lod));
        }
        self.cell_tile_source(cell_x, cell_y, lod, ExtractKind::LandAlpha)
            .map(CellLandAlphaSource)
    }

    fn extract_cell_u16(
        &mut self,
        cell_x: i32,
        cell_y: i32,
        lod: u8,
        kind: ExtractKind,
        reorder_alpha: bool,
    ) -> Result<Vec<u16>, BtdError> {
        if lod > 4 {
            return Err(BtdError::UnsupportedLod(lod));
        }
        match kind {
            ExtractKind::Height | ExtractKind::LandAlpha => {
                Ok(self.cell_tile_source(cell_x, cell_y, lod, kind)?.extract(reorder_alpha))
            }
            ExtractKind::TerrainColor => {
                let (tile_x, tile_y, local_x, local_y) = self.cell_tile_position(cell_x, cell_y)?;
                let tile = self.load_tile(tile_x, tile_y, lod.max(2), kind)?;
                if tile.vertex_color.len() < TILE_VERTEX_COLOR_SAMPLE_COUNT {
                    return Err(BtdError::BadOffset(tile.vertex_color.len()));
                }
                let samples = CELL_SAMPLES >> lod;
                let sample_x = local_x * 32;
                let sample_y = local_y * 32;
                let mut result = Vec::with_capacity(samples * samples);
                for row in 0..samples {
                    let y = if lod >= 2 {
                        row << (usize::from(lod) - 2)
                    } else {
                        row >> (2 - usize::from(lod))
                    };
                    let row_start = (sample_y + y) * TILE_VERTEX_COLOR_WIDTH + sample_x;
                    for column in 0..samples {
                        let x = if lod >= 2 {
                            column << (usize::from(lod) - 2)
                        } else {
                            column >> (2 - usize::from(lod))
                        };
                        result.push(tile.vertex_color[row_start + x]);
                    }
                }
                Ok(result)
            }
        }
    }

    fn load_tile(
        &mut self,
        tile_x: usize,
        tile_y: usize,
        lod: u8,
        kind: ExtractKind,
    ) -> Result<&Arc<TileData>, BtdError> {
        let tiles_x = self.header.cells_x.div_ceil(TILE_CELLS);
        let tiles_y = self.header.cells_y.div_ceil(TILE_CELLS);
        if tile_x >= tiles_x || tile_y >= tiles_y {
            return Err(BtdError::BadOffset(tile_y * tiles_x + tile_x));
        }
        let tile_index = tile_y * tiles_x + tile_x;
        let kind_key = match kind {
            ExtractKind::Height | ExtractKind::LandAlpha => 0u32,
            ExtractKind::TerrainColor => 1u32,
        };
        let cache_key =
            (kind_key << 28) | ((u32::from(lod)) << 24) | u32::try_from(tile_index).unwrap();
        let cache_hit = self
            .tile_cache
            .get(&cache_key)
            .is_some_and(|tile| match kind {
                ExtractKind::Height => tile.heights.len() >= TILE_SAMPLE_COUNT,
                ExtractKind::LandAlpha => tile.land_alphas.len() >= TILE_SAMPLE_COUNT,
                ExtractKind::TerrainColor => {
                    tile.vertex_color.len() >= TILE_VERTEX_COLOR_SAMPLE_COUNT
                }
            });
        if !cache_hit {
            self.tile_cache_misses = self.tile_cache_misses.saturating_add(1);
            let mut decoded = match self.prefetched_tiles.remove(&cache_key) {
                Some(tile) => tile,
                None => self.read_tile(tile_x, tile_y, lod, kind)?,
            };
            if let Some(tile) = self.tile_cache.get_mut(&cache_key).map(Arc::make_mut) {
                match kind {
                    ExtractKind::Height => {
                        tile.heights = std::mem::take(&mut decoded.heights);
                    }
                    ExtractKind::LandAlpha => {
                        tile.land_alphas = std::mem::take(&mut decoded.land_alphas);
                    }
                    ExtractKind::TerrainColor => {
                        tile.vertex_color = std::mem::take(&mut decoded.vertex_color);
                    }
                }
            } else {
                self.tile_cache.insert(cache_key, Arc::new(decoded));
            }
        } else {
            self.tile_cache_hits = self.tile_cache_hits.saturating_add(1);
        }
        Ok(self.tile_cache.get(&cache_key).unwrap())
    }

    fn read_tile(
        &self,
        tile_x: usize,
        tile_y: usize,
        lod: u8,
        kind: ExtractKind,
    ) -> Result<TileData, BtdError> {
        if lod > 4 {
            return Err(BtdError::UnsupportedLod(lod));
        }
        let x0 = tile_x * TILE_CELLS;
        let y0 = tile_y * TILE_CELLS;
        let height_land = matches!(kind, ExtractKind::Height | ExtractKind::LandAlpha);
        let mut tile = TileData {
            x0: u16::try_from(x0).unwrap_or(u16::MAX),
            y0: u16::try_from(y0).unwrap_or(u16::MAX),
            block_mask: 0,
            heights: if height_land {
                vec![0; TILE_SAMPLE_COUNT]
            } else {
                Vec::new()
            },
            land_alphas: if height_land {
                vec![0; TILE_SAMPLE_COUNT]
            } else {
                Vec::new()
            },
            ground_cover: Vec::new(),
            vertex_color: if matches!(kind, ExtractKind::TerrainColor) {
                vec![0; TILE_VERTEX_COLOR_SAMPLE_COUNT]
            } else {
                Vec::new()
            },
        };

        if matches!(kind, ExtractKind::TerrainColor) {
            if self.header.is_starfield_layout {
                // Starfield BTD has no per-vertex terrain color: report the "no data" sentinel.
                tile.vertex_color.fill(0xFFFF);
                tile.block_mask = 0x02A0;
                return Ok(tile);
            }
            self.load_lod4_vertex_color(&mut tile, x0, y0)?;
            for block_lod in (lod.max(2)..4u8).rev() {
                let lod_scale = 1usize << block_lod;
                let block_width = 8usize >> block_lod;
                let row_width = self.header.cells_x.div_ceil(lod_scale);
                let row_count = self.header.cells_y.div_ceil(lod_scale);
                for yy in 0..block_width {
                    let block_y = (y0 >> block_lod) + yy;
                    if block_y >= row_count {
                        break;
                    }
                    for xx in 0..block_width {
                        let block_x = (x0 >> block_lod) + xx;
                        if block_x >= row_width {
                            break;
                        }
                        let block_index = block_y * row_width + block_x;
                        let data_offset = ((yy << 8) + xx) << (usize::from(block_lod) + 5);
                        let decoded = self.read_zlib_block_len(
                            block_lod,
                            block_index,
                            1,
                            VERTEX_COLOR_BLOCK_LEN,
                        )?;
                        load_vertex_color_block(
                            &mut tile.vertex_color,
                            data_offset,
                            block_lod,
                            &decoded,
                        )?;
                    }
                }
            }
            tile.block_mask = 0x02A0;
            return Ok(tile);
        }

        self.load_lod4_height_land(&mut tile, x0, y0)?;
        // FO76 blocks are progressive refinements (only samples absent from coarser LODs are stored), so the tile is
        // assembled LOD3 to LOD0. Starfield blocks are complete rasters at their own LOD.
        let block_lods: Vec<u8> = if self.header.is_starfield_layout {
            if lod <= 3 { vec![lod] } else { Vec::new() }
        } else {
            (lod..4u8).rev().collect()
        };
        for block_lod in block_lods {
            let lod_scale = 1usize << block_lod;
            let block_width = 8usize >> block_lod;
            let row_width = self.header.cells_x.div_ceil(lod_scale);
            let row_count = self.header.cells_y.div_ceil(lod_scale);
            for yy in 0..block_width {
                let block_y = (y0 >> block_lod) + yy;
                if block_y >= row_count {
                    break;
                }
                for xx in 0..block_width {
                    let block_x = (x0 >> block_lod) + xx;
                    if block_x >= row_width {
                        break;
                    }
                    let block_index = block_y * row_width + block_x;
                    let data_offset = ((yy << 10) + xx) << (usize::from(block_lod) + 7);
                    if self.header.is_starfield_layout {
                        let decoded = self.read_zlib_block_len(
                            block_lod,
                            block_index,
                            0,
                            STARFIELD_HEIGHT_LAND_BLOCK_LEN,
                        )?;
                        load_height_land_block_starfield(
                            &mut tile.heights,
                            &mut tile.land_alphas,
                            data_offset,
                            block_lod,
                            &decoded,
                        )?;
                    } else {
                        let decoded = self.read_zlib_block(block_lod, block_index, 0)?;
                        load_height_land_block(
                            &mut tile.heights,
                            &mut tile.land_alphas,
                            data_offset,
                            block_lod,
                            &decoded,
                        )?;
                    }
                }
            }
        }
        tile.block_mask = 0x0155;
        Ok(tile)
    }

    fn load_lod4_height_land(
        &self,
        tile: &mut TileData,
        x0: usize,
        y0: usize,
    ) -> Result<(), BtdError> {
        for yy in 0..64usize {
            if y0 + (yy >> 3) >= self.header.cells_y {
                break;
            }
            for xx in 0..64usize {
                if x0 + (xx >> 3) >= self.header.cells_x {
                    break;
                }
                let source_offset = (yy + (y0 << 3)) * (self.header.cells_x << 3) + xx + (x0 << 3);
                let dest_offset = ((yy << 10) + xx) << 4;
                tile.heights[dest_offset] = read_u16(
                    &self.bytes,
                    self.header.height_lod4_offset + (source_offset << 1),
                )?;
                tile.land_alphas[dest_offset] = read_u16(
                    &self.bytes,
                    self.header.land_texture_lod4_offset + (source_offset << 1),
                )?;
            }
        }
        Ok(())
    }

    fn load_lod4_vertex_color(
        &self,
        tile: &mut TileData,
        x0: usize,
        y0: usize,
    ) -> Result<(), BtdError> {
        for yy in 0..64usize {
            if y0 + (yy >> 3) >= self.header.cells_y {
                break;
            }
            for xx in 0..64usize {
                if x0 + (xx >> 3) >= self.header.cells_x {
                    break;
                }
                let source_offset = (yy + (y0 << 3)) * (self.header.cells_x << 3) + xx + (x0 << 3);
                let dest_offset = ((yy << 8) + xx) << 2;
                tile.vertex_color[dest_offset] = read_u16(
                    &self.bytes,
                    self.header.vertex_color_lod4_offset + (source_offset << 1),
                )?;
            }
        }
        Ok(())
    }

    fn read_zlib_block(
        &self,
        lod: u8,
        block_index: usize,
        stream: usize,
    ) -> Result<Vec<u8>, BtdError> {
        self.read_zlib_block_len(lod, block_index, stream, HEIGHT_LAND_BLOCK_LEN)
    }

    fn read_zlib_block_len(
        &self,
        lod: u8,
        block_index: usize,
        stream: usize,
        expected_len: usize,
    ) -> Result<Vec<u8>, BtdError> {
        let table_base = match lod {
            0 => self.header.zlib_lod0_offset,
            1 => self.header.zlib_lod1_offset,
            2 => self.header.zlib_lod2_offset,
            3 => self.header.zlib_lod3_offset,
            _ => return Err(BtdError::UnsupportedLod(lod)),
        };
        let table_index = if self.header.is_starfield_layout {
            block_index
        } else if lod == 0 && stream != 0 {
            block_index + (self.header.cells_x * self.header.cells_y)
        } else if lod >= 2 {
            (block_index << 1) + stream
        } else {
            block_index
        };
        let table_offset = table_base + table_index * ZLIB_ENTRY_LEN;
        let compressed_offset = usize::try_from(read_u32(&self.bytes, table_offset)?)
            .map_err(|_| BtdError::BadOffset(table_offset))?;
        let compressed_size = usize::try_from(read_u32(&self.bytes, table_offset + 4)?)
            .map_err(|_| BtdError::BadOffset(table_offset + 4))?;
        let absolute_offset = checked_add(self.header.zlib_data_offset, compressed_offset)?;
        decompress_block(&self.bytes, absolute_offset, compressed_size, expected_len)
    }

    fn ground_cover_candidate_mask(
        &self,
        cell_x: i32,
        cell_y: i32,
        quadrant: u8,
    ) -> Result<u8, BtdError> {
        let x = usize::try_from(cell_x - self.header.cell_min_x).unwrap();
        let y = usize::try_from(cell_y - self.header.cell_min_y).unwrap();
        let q = usize::from(quadrant);
        let offset = ((((y << 1) | (q >> 1)) * (self.header.cells_x << 1) + ((x << 1) | (q & 1)))
            << 3)
            + self.header.gcvr_map_offset;
        let mut mask = 0u8;
        for source_slot in 0..8usize {
            let raw = read_u8(&self.bytes, offset + source_slot)?;
            if decode_direct_index(raw, self.header.gcvr_count).is_some() {
                mask |= 1u8 << (7 - source_slot);
            }
        }
        Ok(mask)
    }
}

fn decode_reversed_index(raw: u8, count: usize) -> Option<u8> {
    if raw == 0 || usize::from(raw) > count {
        None
    } else {
        Some((count - usize::from(raw)) as u8)
    }
}

fn decode_direct_index(raw: u8, count: usize) -> Option<u8> {
    if usize::from(raw) >= count {
        None
    } else {
        Some(raw)
    }
}

fn reorder_ground_cover_bits(raw: u8) -> u8 {
    let rotated = raw.rotate_left(4);
    let swapped_pairs = ((rotated & 0xCC) >> 2) | ((rotated & 0x33) << 2);
    ((swapped_pairs & 0xAA) >> 1) | ((swapped_pairs & 0x55) << 1)
}

fn load_height_land_block(
    heights: &mut [u16],
    land_alphas: &mut [u16],
    data_offset: usize,
    lod: u8,
    bytes: &[u8],
) -> Result<(), BtdError> {
    if bytes.len() != HEIGHT_LAND_BLOCK_LEN {
        return Err(BtdError::Zlib(format!(
            "unexpected height/land block size {}",
            bytes.len()
        )));
    }
    let mut cursor = 0usize;
    let lod_shift = usize::from(lod);
    let xd = 1usize << lod_shift;
    let yd = (TILE_SAMPLE_WIDTH - CELL_SAMPLES) << lod_shift;
    for y in (0..CELL_SAMPLES).step_by(2) {
        load_block_lines_16(
            heights,
            data_offset + (y << (lod_shift + 10)),
            &bytes[cursor..cursor + 384],
            xd,
            yd,
        )?;
        cursor += 384;
    }
    for y in (0..CELL_SAMPLES).step_by(2) {
        load_block_lines_16(
            land_alphas,
            data_offset + (y << (lod_shift + 10)),
            &bytes[cursor..cursor + 384],
            xd,
            yd,
        )?;
        cursor += 384;
    }
    Ok(())
}

// Starfield blocks hold the full 128x128 height grid then the full 128x128 land-alpha grid, with no
// lower-LOD skip as in FO76's `load_height_land_block`. Reference: fo76utils `BTDFile::loadBlock_SF`.
fn load_height_land_block_starfield(
    heights: &mut [u16],
    land_alphas: &mut [u16],
    data_offset: usize,
    lod: u8,
    bytes: &[u8],
) -> Result<(), BtdError> {
    if bytes.len() != STARFIELD_HEIGHT_LAND_BLOCK_LEN {
        return Err(BtdError::Zlib(format!(
            "unexpected starfield height/land block size {}",
            bytes.len()
        )));
    }
    let xd = 1usize << usize::from(lod);
    let mut cursor = 0usize;
    for y in 0..CELL_SAMPLES {
        let mut index = data_offset + (y << (usize::from(lod) + 10));
        for _ in 0..CELL_SAMPLES {
            ensure_index_u16(heights, index)?;
            heights[index] = u16::from_le_bytes([bytes[cursor], bytes[cursor + 1]]);
            cursor += 2;
            index += xd;
        }
    }
    for y in 0..CELL_SAMPLES {
        let mut index = data_offset + (y << (usize::from(lod) + 10));
        for _ in 0..CELL_SAMPLES {
            ensure_index_u16(land_alphas, index)?;
            land_alphas[index] = u16::from_le_bytes([bytes[cursor], bytes[cursor + 1]]);
            cursor += 2;
            index += xd;
        }
    }
    Ok(())
}

fn load_vertex_color_block(
    vertex_color: &mut [u16],
    data_offset: usize,
    lod: u8,
    bytes: &[u8],
) -> Result<(), BtdError> {
    if bytes.len() != VERTEX_COLOR_BLOCK_LEN {
        return Err(BtdError::Zlib(format!(
            "unexpected vertex color block size {}",
            bytes.len()
        )));
    }
    let mut cursor = 0usize;
    let lod_shift = usize::from(lod);
    let xd = 1usize << (lod_shift - 2);
    let yd = 32usize << lod_shift;
    for y in (0..CELL_SAMPLES).step_by(2) {
        load_block_lines_16(
            vertex_color,
            data_offset + (y << (lod_shift + 6)),
            &bytes[cursor..cursor + 384],
            xd,
            yd,
        )?;
        cursor += 384;
    }
    Ok(())
}

fn load_block_lines_16(
    dst: &mut [u16],
    offset: usize,
    bytes: &[u8],
    xd: usize,
    yd: usize,
) -> Result<(), BtdError> {
    let mut cursor = 0usize;
    let mut index = offset;
    for _ in 0..64 {
        index += xd;
        ensure_index_u16(dst, index)?;
        dst[index] = u16::from_le_bytes([bytes[cursor], bytes[cursor + 1]]);
        cursor += 2;
        index += xd;
    }
    index += yd;
    for _ in 0..CELL_SAMPLES {
        ensure_index_u16(dst, index)?;
        dst[index] = u16::from_le_bytes([bytes[cursor], bytes[cursor + 1]]);
        index += xd;
        cursor += 2;
    }
    Ok(())
}

fn reorder_land_alpha_bits(values: &mut [u16]) {
    for value in values {
        let mut tmp = u32::from(*value);
        tmp = ((tmp & 0x7E00) >> 9) | (tmp & 0x01C0) | ((tmp & 0x003F) << 9);
        tmp = ((tmp & 0x7038) >> 3) | (tmp & 0x01C0) | ((tmp & 0x0E07) << 3);
        *value = tmp as u16;
    }
}

fn read_u8(bytes: &[u8], offset: usize) -> Result<u8, BtdError> {
    ensure_range(bytes, offset, 1)?;
    Ok(bytes[offset])
}

fn read_u16(bytes: &[u8], offset: usize) -> Result<u16, BtdError> {
    ensure_range(bytes, offset, 2)?;
    Ok(u16::from_le_bytes([bytes[offset], bytes[offset + 1]]))
}

fn read_u32(bytes: &[u8], offset: usize) -> Result<u32, BtdError> {
    ensure_range(bytes, offset, 4)?;
    Ok(u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ]))
}

fn read_i32(bytes: &[u8], offset: usize) -> Result<i32, BtdError> {
    ensure_range(bytes, offset, 4)?;
    Ok(i32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ]))
}

fn read_f32(bytes: &[u8], offset: usize) -> Result<f32, BtdError> {
    ensure_range(bytes, offset, 4)?;
    Ok(f32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ]))
}

fn decompress_block(
    bytes: &[u8],
    offset: usize,
    size: usize,
    expected_len: usize,
) -> Result<Vec<u8>, BtdError> {
    ensure_range(bytes, offset, size)?;
    let mut decoder = ZlibDecoder::new(&bytes[offset..offset + size]);
    let mut decoded = Vec::new();
    decoder
        .by_ref()
        .take(u64::try_from(expected_len).unwrap_or(u64::MAX) + 1)
        .read_to_end(&mut decoded)
        .map_err(|error| BtdError::Zlib(error.to_string()))?;
    if decoded.len() != expected_len {
        return Err(BtdError::Zlib(format!(
            "unexpected decoded block size {}",
            decoded.len()
        )));
    }
    Ok(decoded)
}

fn checked_add(a: usize, b: usize) -> Result<usize, BtdError> {
    a.checked_add(b).ok_or(BtdError::BadOffset(a))
}

fn checked_cell_span(min: i32, max: i32, offset: usize) -> Result<usize, BtdError> {
    let span = i64::from(max)
        .checked_sub(i64::from(min))
        .and_then(|value| value.checked_add(1))
        .ok_or(BtdError::BadOffset(offset))?;
    if span <= 0 {
        return Err(BtdError::BadOffset(offset));
    }
    usize::try_from(span).map_err(|_| BtdError::BadOffset(offset))
}

fn checked_mul(a: usize, b: usize, offset: usize) -> Result<usize, BtdError> {
    a.checked_mul(b).ok_or(BtdError::BadOffset(offset))
}

fn ensure_range(bytes: &[u8], offset: usize, len: usize) -> Result<(), BtdError> {
    let end = offset.checked_add(len).ok_or(BtdError::BadOffset(offset))?;
    if end > bytes.len() {
        return Err(BtdError::BadOffset(offset));
    }
    Ok(())
}

fn ensure_index_u16(values: &[u16], index: usize) -> Result<(), BtdError> {
    if index >= values.len() {
        return Err(BtdError::BadOffset(index));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, Write};

    #[test]
    fn raw_selectors_and_palettes_preserve_native_order_without_changing_legacy_decode() {
        let mut bytes = vec![0u8; 800];
        bytes[0..4].copy_from_slice(b"BTDB");
        bytes[4..8].copy_from_slice(&6u32.to_le_bytes());
        bytes[16..20].copy_from_slice(&128u32.to_le_bytes());
        bytes[20..24].copy_from_slice(&128u32.to_le_bytes());
        bytes[40..44].copy_from_slice(&6u32.to_le_bytes());
        for index in 0..6usize { bytes[44+index*4..48+index*4].copy_from_slice(&(100+index as u32).to_le_bytes()); }
        let palette_offset = 44 + 6*4 + 8;
        let palettes = [[1,2,3,4,5,6,0,0], [6,5,4,3,2,1,0,0], [2,4,6,0,0,0,0,0], [3,5,0,0,0,0,0,0]];
        for (q,palette) in palettes.iter().enumerate() {
            bytes[palette_offset+q*8..palette_offset+(q+1)*8].copy_from_slice(palette);
        }
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(&bytes).unwrap();
        let mut btd = BtdFile::open(file.path().to_str().unwrap()).unwrap();
        btd.tile_cache.insert(0, TileData { x0:0, y0:0, block_mask:0,
            heights:vec![0; TILE_SAMPLE_COUNT], land_alphas:vec![0x8123; TILE_SAMPLE_COUNT],
            ground_cover:Vec::new(), vertex_color:Vec::new() }.into());
        assert_eq!(btd.cell_raw_ltex_palettes(0,0).unwrap(), palettes);
        let raw = btd.cell_raw_land_alpha_u16(0,0,0).unwrap();
        assert!(raw.iter().all(|&word|word==0x8123));
        let mut expected=raw.clone(); reorder_land_alpha_bits(&mut expected);
        assert_ne!(raw,expected);
        assert_eq!(btd.cell_land_alpha_u16(0,0,0).unwrap(),expected);
        assert_eq!(btd.cell_raw_land_alpha_u16(0,0,0).unwrap(),raw);
        let decoded=btd.cell_texture_set(0,0).unwrap();
        assert_eq!(decoded.quadrants[0].base,Some(0));
        assert_eq!(decoded.quadrants[0].additional,[Some(1),Some(2),Some(3),Some(4),Some(5)]);
        assert!(btd.cell_raw_ltex_palettes(-1,0).is_err());
    }

    #[test]
    fn raw_patch_preserves_gutters_palette_order_color_spacing_and_native_zero_padding() {
        let mut bytes = vec![0u8; 20000];
        bytes[0..4].copy_from_slice(b"BTDB");
        bytes[4..8].copy_from_slice(&6u32.to_le_bytes());
        bytes[16..20].copy_from_slice(&256u32.to_le_bytes());
        bytes[20..24].copy_from_slice(&256u32.to_le_bytes());
        bytes[24..28].copy_from_slice(&(-1i32).to_le_bytes());
        bytes[28..32].copy_from_slice(&(-1i32).to_le_bytes());
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(&bytes).unwrap();
        let mut btd = BtdFile::open(file.path().to_str().unwrap()).unwrap();
        btd.header.cell_min_x = -1;
        btd.header.cell_min_y = -1;
        btd.header.cells_x = 2;
        btd.header.cells_y = 2;
        let palette_offset = btd.header.ltex_map_offset;
        drop(btd);
        for palette in 0..16usize {
            for slot in 0..8usize { bytes[palette_offset + palette * 8 + slot] = (palette * 8 + slot) as u8; }
        }
        file.as_file_mut().rewind().unwrap();
        file.write_all(&bytes).unwrap();
        let mut btd = BtdFile::open(file.path().to_str().unwrap()).unwrap();
        btd.header.cell_min_x = -1;
        btd.header.cell_min_y = -1;
        btd.header.cells_x = 2;
        btd.header.cells_y = 2;
        let mut alphas = vec![0u16; TILE_SAMPLE_COUNT];
        let mut colors = vec![0u16; TILE_VERTEX_COLOR_SAMPLE_COUNT];
        for y in 0..256usize {
            for x in 0..256usize { alphas[y * TILE_SAMPLE_WIDTH + x] = ((y * 256 + x) as u16) ^ 0x8000; }
        }
        for y in 0..64usize {
            for x in 0..64usize { colors[y * TILE_VERTEX_COLOR_WIDTH + x] = (y * 64 + x) as u16; }
        }
        btd.tile_cache.insert(0, TileData { x0:0, y0:0, block_mask:0, heights:Vec::new(),
            land_alphas:alphas, ground_cover:Vec::new(), vertex_color:Vec::new() }.into());
        btd.tile_cache.insert(0x1200_0000, TileData { x0:0, y0:0, block_mask:0, heights:Vec::new(),
            land_alphas:Vec::new(), ground_cover:Vec::new(), vertex_color:colors }.into());
        let left = btd.raw_terrain_patch([-64,-64]).unwrap();
        let right = btd.raw_terrain_patch([0,-64]).unwrap();
        for row in 0..67usize {
            for column in 0..67usize {
                let x = column + 63;
                let y = row + 63;
                assert_eq!(left.selectors[row * 67 + column], ((y * 256 + x) as u16) ^ 0x8000);
            }
            for column in 0..3usize { assert_eq!(left.selectors[row * 67 + 64 + column], right.selectors[row * 67 + column]); }
        }
        for row in 0..19usize {
            for column in 0..19usize {
                assert_eq!(left.colors[row * 19 + column], ((row + 15) * 64 + column + 15) as u16);
            }
            for column in 0..3usize { assert_eq!(left.colors[row * 19 + 16 + column], right.colors[row * 19 + column]); }
        }
        for row in 0..3usize {
            for column in 0..3usize {
                for slot in 0..8usize { assert_eq!(left.palettes[row * 3 + column][slot], ((row * 4 + column) * 8 + slot) as u8); }
            }
            for column in 0..2usize { assert_eq!(left.palettes[row * 3 + 1 + column], right.palettes[row * 3 + column]); }
        }
        let edge = btd.raw_terrain_patch([-128,-128]).unwrap();
        assert!(edge.selectors[..67].iter().all(|v| *v == 0));
        assert!((0..67).all(|row| edge.selectors[row * 67] == 0));
        assert_eq!(edge.selectors[68], 0x8000);
        assert!(edge.colors[..19].iter().all(|v| *v == 0));
        assert!((0..19).all(|row| edge.colors[row * 19] == 0));
        assert_eq!(edge.palettes[0], [0;8]);
        assert_eq!(edge.palettes[4], left.palettes[0]);
        assert!(btd.raw_terrain_patch([-256,-256]).is_err());
        assert!(btd.raw_terrain_patch([-63,-64]).is_err());
        btd.header.resolution_x += 1;
        assert!(btd.raw_terrain_patch([-64,-64]).is_err());
        btd.header.resolution_x -= 1;
        let color_lod0 = btd.cell_terrain_color_u16(-1,-1,0).unwrap();
        let color_lod2 = btd.cell_terrain_color_u16(-1,-1,2).unwrap();
        for y in 0..128usize {
            for x in 0..128usize { assert_eq!(color_lod0[y*128+x], color_lod2[(y/4)*32+x/4]); }
        }
    }

    #[test]
    fn alpha_row_release_preserves_boundary_rows_and_other_channels() {
        let mut bytes = vec![0u8; 600];
        bytes[0..4].copy_from_slice(b"BTDB");
        bytes[4..8].copy_from_slice(&6u32.to_le_bytes());
        bytes[16..20].copy_from_slice(&128u32.to_le_bytes());
        bytes[20..24].copy_from_slice(&128u32.to_le_bytes());
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(&bytes).unwrap();
        let mut btd = BtdFile::open(file.path().to_str().unwrap()).unwrap();
        btd.header.cell_min_y = -16;
        for row in 0..3u16 {
            btd.tile_cache.insert(
                u32::from(row),
                TileData {
                    x0: 0,
                    y0: row * 8,
                    block_mask: 0,
                    heights: vec![10; 4],
                    land_alphas: vec![20; 4],
                    ground_cover: vec![30; 4],
                    vertex_color: vec![40; 4],
                }
                .into(),
            );
        }
        assert_eq!(btd.release_land_alpha_before_cell_row(-9), 0);
        assert_eq!(btd.release_land_alpha_before_cell_row(-8), 8);
        assert_eq!(btd.release_land_alpha_before_cell_row(-8), 0);
        assert_eq!(btd.release_land_alpha_before_cell_row(0), 8);
        assert_eq!(btd.tile_cache[&2].land_alphas, vec![20; 4]);
        for tile in btd.tile_cache.values() {
            assert_eq!(tile.heights, vec![10; 4]);
            assert_eq!(tile.ground_cover, vec![30; 4]);
            assert_eq!(tile.vertex_color, vec![40; 4]);
        }
    }

    #[test]
    fn btd_virtual_input_matches_loose_and_preserves_errors() {
        struct ArchivedBtd(Vec<u8>);
        impl source_vfs::Source for ArchivedBtd {
            fn read(&self, key: &str) -> std::io::Result<Vec<u8>> {
                match key {
                    "valid.btd" => Ok(self.0.clone()),
                    "short.btd" => Ok(Vec::new()),
                    "bad.btd" => Ok(vec![0; HEADER_LEN]),
                    _ => Err(std::io::ErrorKind::PermissionDenied.into()),
                }
            }
            fn has_file(&self, key: &str) -> bool {
                matches!(key, "valid.btd" | "short.btd" | "bad.btd" | "unreadable.btd")
            }
            fn has_dir(&self, key: &str) -> bool { key.is_empty() }
            fn keys_under(&self, _: &str) -> Vec<&str> { Vec::new() }
        }
        let mut bytes = vec![0u8; 600];
        bytes[..4].copy_from_slice(b"BTDB");
        bytes[4..8].copy_from_slice(&6u32.to_le_bytes());
        bytes[16..20].copy_from_slice(&128u32.to_le_bytes());
        bytes[20..24].copy_from_slice(&128u32.to_le_bytes());
        let dir = tempfile::tempdir().unwrap();
        let _mount = source_vfs::mount(dir.path(), Arc::new(ArchivedBtd(bytes.clone())));
        let path = dir.path().join("valid.btd");
        let path = path.to_str().unwrap();
        let archived = BtdFile::open(path).unwrap();
        assert!(matches!(&*archived.bytes, BtdBytes::Archived(_)));
        assert_eq!(&**archived.bytes, bytes.as_slice());
        assert!(Arc::ptr_eq(&archived.bytes, &archived.share().bytes));
        std::fs::write(path, &bytes).unwrap();
        let loose = BtdFile::open(path).unwrap();
        assert!(matches!(&*loose.bytes, BtdBytes::Mapped(_)));
        assert_eq!(&**loose.bytes, &**archived.bytes);
        assert_eq!(loose.header.resolution_x, archived.header.resolution_x);
        drop(loose);
        std::fs::write(path, [0; HEADER_LEN]).unwrap();
        assert!(matches!(BtdFile::open(path), Err(BtdError::BadMagic)));
        for (name, expected) in [("short.btd", "short"), ("bad.btd", "bad"),
                                 ("unreadable.btd", "io"), ("missing.btd", "missing")] {
            let path = dir.path().join(name);
            for result in [BtdFile::open(path.to_str().unwrap()).map(|btd| btd.header),
                           BtdFile::open_header(path.to_str().unwrap())] {
                match (expected, result) {
                    ("short", Err(BtdError::Truncated)) | ("bad", Err(BtdError::BadMagic)) => {},
                    ("io", Err(BtdError::Io(error))) => assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied),
                    ("missing", Err(BtdError::Io(error))) => assert_eq!(error.kind(), std::io::ErrorKind::NotFound),
                    (_, result) => panic!("unexpected {expected} result: {result:?}"),
                }
            }
        }
    }

    #[test]
    fn block_line_decode_matches_fo76utils_destination_stride() {
        let mut dst = vec![0u16; TILE_SAMPLE_WIDTH * 2];
        let mut bytes = Vec::with_capacity(384);
        for value in 1u16..=192 {
            bytes.extend_from_slice(&value.to_le_bytes());
        }

        load_block_lines_16(&mut dst, 0, &bytes, 1, TILE_SAMPLE_WIDTH - CELL_SAMPLES).unwrap();

        assert_eq!(dst[1], 1);
        assert_eq!(dst[3], 2);
        assert_eq!(dst[127], 64);
        assert_eq!(dst[2], 0);
        assert_eq!(dst[64], 0);
        assert_eq!(dst[TILE_SAMPLE_WIDTH], 65);
        assert_eq!(dst[TILE_SAMPLE_WIDTH + 127], 192);
    }

    #[test]
    fn gcvr_indices_and_ground_cover_bits_match_fo76utils() {
        assert_eq!(decode_direct_index(0, 3), Some(0));
        assert_eq!(decode_direct_index(2, 3), Some(2));
        assert_eq!(decode_direct_index(3, 3), None);
        assert_eq!(decode_direct_index(0xFF, 3), None);
        assert_eq!(decode_reversed_index(1, 3), Some(2));
        for bit in 0..8 {
            assert_eq!(reorder_ground_cover_bits(1 << bit), 1 << (7 - bit));
        }
    }

    #[test]
    fn one_cell_zero_bounds_fixture_still_parses_as_fo76_layout() {
        // A one-cell FO76 world at the origin also has all-zero cell bounds; resolution 128 must keep it on the FO76
        // layout. 600 zero bytes cover the layout through zlib_data_offset (560).
        let mut bytes = vec![0u8; 600];
        bytes[0..4].copy_from_slice(b"BTDB");
        bytes[4..8].copy_from_slice(&6u32.to_le_bytes());
        bytes[16..20].copy_from_slice(&128u32.to_le_bytes());
        bytes[20..24].copy_from_slice(&128u32.to_le_bytes());
        let header = BtdFile::parse_header(&bytes).expect("minimal one-cell header parses");
        assert!(!header.is_starfield_layout);
        assert_eq!(header.cells_x, 1);
        assert_eq!(header.cells_y, 1);
    }
}
