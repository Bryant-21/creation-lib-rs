use crate::btd::{BtdError, BtdFile, CellTextureSet};
use rayon::prelude::*;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

pub const SOURCE_CELL_SAMPLES: usize = 128;
pub const SOURCE_QUADRANT_SAMPLES: usize = 64;
pub const LAND_CELL_INTERVALS: usize = 32;
pub const LAND_QUADRANT_INTERVALS: usize = 16;
pub const LAND_QUADRANT_VERTICES: usize = 17;
pub const LAND_ALPHA_DOWNSAMPLE_WIDTH: i32 = 4;
/// BTD4 retains eight materials; Tales and F4FS transport all eight independently of native LAND slots.
pub const MAX_TEXTURES_PER_QUADRANT: usize = 8;

type QuadrantKey = (i32, i32, u8);

pub trait SourceAlphaLookup: Sync {
    fn sample_alpha(&self, source_ltex_object_id: u32, u: i32, v: i32) -> u8;
}

#[derive(Debug, Clone)]
pub struct GlobalLandscapeBlend {
    min_cell_x: i32,
    min_cell_y: i32,
    width: usize,
    height: usize,
    vertices: CompactVertexWeights,
    quadrant_base_source_ltex_object_ids: HashMap<QuadrantKey, u32>,
    edge_retained_source_ltex_object_ids: HashMap<QuadrantKey, HashSet<u32>>,
    quadrant_base_split_count: u32,
}

#[derive(Debug, Clone, Default)]
pub struct GlobalBlendBuildProfile {
    pub sample_and_materialize_seconds: f64,
    pub quadrant_bases_seconds: f64,
    pub edge_retention_seconds: f64,
    pub global_vertex_count: u64,
    pub source_sample_selection_count: u64,
    pub quadrant_count: u64,
    pub vertex_entry_count: u64,
    pub nonempty_vertex_count: u64,
    pub max_vertex_entry_count: u64,
    pub vertex_offset_capacity_bytes: u64,
    pub vertex_entry_capacity_bytes: u64,
    pub legacy_vertex_map_header_bytes: u64,
    pub legacy_vertex_map_capacity_slots: u64,
    pub land_alpha_payload_bytes_before_release: u64,
    pub land_alpha_payload_bytes_released: u64,
    pub land_alpha_payload_bytes_released_during_materialization: u64,
    pub land_alpha_payload_bytes_after_release: u64,
}

#[derive(Debug, Clone)]
struct CompactVertexWeights {
    offsets: Vec<u32>,
    wide_offsets: Vec<usize>,
    entries: Vec<(u32, f32)>,
}

impl CompactVertexWeights {
    fn with_vertex_capacity(vertex_count: usize) -> Self {
        let mut offsets = Vec::with_capacity(vertex_count + 1);
        offsets.push(0);
        Self {
            offsets,
            wide_offsets: Vec::new(),
            entries: Vec::with_capacity(vertex_count),
        }
    }

    fn push(&mut self, weights: &[(u32, f32)]) {
        self.entries.extend_from_slice(weights);
        self.push_offset(self.entries.len());
    }

    fn push_offset(&mut self, offset: usize) {
        // Endpoints never decrease, so all offsets above u32::MAX form one suffix.
        if let Ok(narrow) = u32::try_from(offset) {
            self.offsets.push(narrow);
        } else {
            self.wide_offsets.push(offset);
        }
    }

    #[cfg(test)]
    fn from_hash_maps(vertices: Vec<HashMap<u32, f32>>) -> Self {
        let mut compact = Self::with_vertex_capacity(vertices.len());
        for weights in &vertices {
            compact.push(&weights.iter().map(|(&id, &weight)| (id, weight)).collect::<Vec<_>>());
        }
        compact
    }

    fn len(&self) -> usize {
        self.offsets.len() + self.wide_offsets.len() - 1
    }

    fn offset(&self, index: usize) -> Option<usize> {
        match self.offsets.get(index) {
            Some(&offset) => Some(offset as usize),
            None => self.wide_offsets.get(index - self.offsets.len()).copied(),
        }
    }

    fn get(&self, index: usize) -> Option<&[(u32, f32)]> {
        if let Some(&end) = self.offsets[1..].get(index) {
            return Some(&self.entries[self.offsets[index] as usize..end as usize]);
        }
        self.get_wide(index)
    }

    #[cold]
    fn get_wide(&self, index: usize) -> Option<&[(u32, f32)]> {
        let start = self.offset(index)?;
        let end = self.offset(index + 1)?;
        Some(&self.entries[start..end])
    }

    fn iter(&self) -> impl Iterator<Item = &[(u32, f32)]> {
        let narrow = self.offsets.windows(2)
            .map(|range| &self.entries[range[0] as usize..range[1] as usize]);
        let mut start = *self.offsets.last().unwrap() as usize;
        narrow.chain(self.wide_offsets.iter().map(move |&end| {
            let range = start..end;
            start = end;
            &self.entries[range]
        }))
    }

    fn entry_count(&self) -> usize {
        self.entries.len()
    }

    fn offset_capacity_bytes(&self) -> usize {
        self.offsets.capacity() * std::mem::size_of::<u32>()
            + self.wide_offsets.capacity() * std::mem::size_of::<usize>()
    }

    fn entry_capacity_bytes(&self) -> usize {
        self.entries.capacity() * std::mem::size_of::<(u32, f32)>()
    }
}

/// Reproduces `legacy_vertex_map_capacity_slots`: the capacity a single reused `HashMap<u32, f32>` (cleared before
/// each vertex) had after each vertex's inserts. With no removals that depends only on the maximum entry count so far.
#[derive(Default)]
struct LegacyVertexMapCapacity {
    map: HashMap<u32, f32>,
}

impl LegacyVertexMapCapacity {
    fn after_vertex(&mut self, entry_count: usize) -> usize {
        while self.map.len() < entry_count {
            self.map.insert(self.map.len() as u32, 0.0);
        }
        self.map.capacity()
    }
}

#[derive(Debug, Clone, Default)]
pub struct RequiredLtexCollectProfile {
    pub sample_and_summarize_seconds: f64,
    pub quadrant_bases_seconds: f64,
    pub retention_and_selection_seconds: f64,
    pub global_vertex_count: u64,
    pub source_sample_selection_count: u64,
    pub quadrant_count: u64,
}

#[derive(Debug, Clone)]
pub struct QuadrantBlend {
    pub base_source_ltex_object_id: u32,
    pub alpha_source_ltex_object_ids: Vec<u32>,
    pub alpha_vtxt: Vec<Vec<u8>>,
    pub dropped_source_ltex_object_ids: Vec<u32>,
}

impl GlobalLandscapeBlend {
    pub fn build(
        btd: &mut BtdFile,
        min_cell_x: i32,
        min_cell_y: i32,
        cells_x: usize,
        cells_y: usize,
        alpha_lookup: &impl SourceAlphaLookup,
    ) -> Result<Self, BtdError> {
        Self::build_profiled(btd, min_cell_x, min_cell_y, cells_x, cells_y, alpha_lookup)
            .map(|(blend, _)| blend)
    }

    pub fn build_profiled(
        btd: &mut BtdFile,
        min_cell_x: i32,
        min_cell_y: i32,
        cells_x: usize,
        cells_y: usize,
        alpha_lookup: &impl SourceAlphaLookup,
    ) -> Result<(Self, GlobalBlendBuildProfile), BtdError> {
        Self::build_profiled_internal(
            btd,
            min_cell_x,
            min_cell_y,
            cells_x,
            cells_y,
            alpha_lookup,
            false,
        )
    }

    pub(crate) fn build_profiled_for_authoring(
        btd: &mut BtdFile,
        min_cell_x: i32,
        min_cell_y: i32,
        cells_x: usize,
        cells_y: usize,
        alpha_lookup: &impl SourceAlphaLookup,
        release_land_alpha_after_materialization: bool,
    ) -> Result<(Self, GlobalBlendBuildProfile), BtdError> {
        Self::build_profiled_internal(
            btd,
            min_cell_x,
            min_cell_y,
            cells_x,
            cells_y,
            alpha_lookup,
            release_land_alpha_after_materialization,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build_profiled_internal(
        btd: &mut BtdFile,
        min_cell_x: i32,
        min_cell_y: i32,
        cells_x: usize,
        cells_y: usize,
        alpha_lookup: &impl SourceAlphaLookup,
        release_land_alpha_after_materialization: bool,
    ) -> Result<(Self, GlobalBlendBuildProfile), BtdError> {
        let width = cells_x * LAND_CELL_INTERVALS + 1;
        let height = cells_y * LAND_CELL_INTERVALS + 1;
        let sample_axis_width = if btd.header().is_starfield_layout {
            SF_LAND_ALPHA_DOWNSAMPLE_WIDTH as u64
        } else {
            LAND_ALPHA_DOWNSAMPLE_WIDTH as u64
        };
        let global_vertex_count = (width as u64).saturating_mul(height as u64);
        let mut profile = GlobalBlendBuildProfile {
            global_vertex_count,
            source_sample_selection_count: global_vertex_count
                .saturating_mul(sample_axis_width.saturating_mul(sample_axis_width)),
            quadrant_count: (cells_x as u64)
                .saturating_mul(cells_y as u64)
                .saturating_mul(4),
            ..GlobalBlendBuildProfile::default()
        };
        let mut vertices = CompactVertexWeights::with_vertex_capacity(width * height);
        let mut legacy_map_capacity = LegacyVertexMapCapacity::default();
        let sample_and_materialize_started = Instant::now();
        let released_during_materialization = sample_global_blend_rows(
            btd,
            min_cell_x,
            min_cell_y,
            cells_x,
            cells_y,
            alpha_lookup,
            release_land_alpha_after_materialization,
            |_, row| row,
            |_, row| {
                for weights in row.iter() {
                    profile.nonempty_vertex_count += u64::from(!weights.is_empty());
                    profile.max_vertex_entry_count =
                        profile.max_vertex_entry_count.max(weights.len() as u64);
                    profile.legacy_vertex_map_capacity_slots +=
                        legacy_map_capacity.after_vertex(weights.len()) as u64;
                    vertices.push(weights);
                }
            },
        )?;
        profile.sample_and_materialize_seconds = elapsed_seconds(sample_and_materialize_started);
        profile.vertex_entry_count = vertices.entry_count() as u64;
        profile.vertex_offset_capacity_bytes = vertices.offset_capacity_bytes() as u64;
        profile.vertex_entry_capacity_bytes = vertices.entry_capacity_bytes() as u64;
        profile.legacy_vertex_map_header_bytes =
            (vertices.len() * std::mem::size_of::<HashMap<u32, f32>>()) as u64;
        profile.land_alpha_payload_bytes_before_release =
            btd.tile_cache_stats().cached_land_alpha_payload_bytes;
        if release_land_alpha_after_materialization {
            profile.land_alpha_payload_bytes_released =
                released_during_materialization + btd.release_land_alpha_payloads();
        }
        profile.land_alpha_payload_bytes_released_during_materialization =
            released_during_materialization;
        profile.land_alpha_payload_bytes_after_release =
            btd.tile_cache_stats().cached_land_alpha_payload_bytes;

        let quadrant_bases_started = Instant::now();
        let (quadrant_base_source_ltex_object_ids, quadrant_base_split_count) =
            quadrant_base_source_ltex_object_ids(btd, min_cell_x, min_cell_y, cells_x, cells_y)?;
        profile.quadrant_bases_seconds = elapsed_seconds(quadrant_bases_started);

        let edge_retention_started = Instant::now();
        let edge_retained_source_ltex_object_ids =
            compute_edge_retention_plan(min_cell_x, min_cell_y, cells_x, cells_y, width, &vertices);
        profile.edge_retention_seconds = elapsed_seconds(edge_retention_started);

        Ok((
            Self {
                min_cell_x,
                min_cell_y,
                width,
                height,
                vertices,
                quadrant_base_source_ltex_object_ids,
                edge_retained_source_ltex_object_ids,
                quadrant_base_split_count,
            },
            profile,
        ))
    }

    /// Starfield BTXT-base area-vote ambiguity count; always 0 for FO76 identity.
    pub fn quadrant_base_split_count(&self) -> u32 {
        self.quadrant_base_split_count
    }

    #[cfg(test)]
    pub fn from_vertices(
        min_cell_x: i32,
        min_cell_y: i32,
        cells_x: usize,
        cells_y: usize,
        vertices: Vec<HashMap<u32, f32>>,
    ) -> Self {
        let width = cells_x * LAND_CELL_INTERVALS + 1;
        let height = cells_y * LAND_CELL_INTERVALS + 1;
        assert_eq!(vertices.len(), width * height);
        let quadrant_base_source_ltex_object_ids = HashMap::new();
        let vertices = CompactVertexWeights::from_hash_maps(vertices);
        let edge_retained_source_ltex_object_ids =
            compute_edge_retention_plan(min_cell_x, min_cell_y, cells_x, cells_y, width, &vertices);
        Self {
            min_cell_x,
            min_cell_y,
            width,
            height,
            vertices,
            quadrant_base_source_ltex_object_ids,
            edge_retained_source_ltex_object_ids,
            quadrant_base_split_count: 0,
        }
    }

    #[cfg(test)]
    fn from_vertices_with_bases(
        min_cell_x: i32,
        min_cell_y: i32,
        cells_x: usize,
        cells_y: usize,
        vertices: Vec<HashMap<u32, f32>>,
        quadrant_base_source_ltex_object_ids: HashMap<QuadrantKey, u32>,
    ) -> Self {
        let width = cells_x * LAND_CELL_INTERVALS + 1;
        let height = cells_y * LAND_CELL_INTERVALS + 1;
        assert_eq!(vertices.len(), width * height);
        let vertices = CompactVertexWeights::from_hash_maps(vertices);
        let edge_retained_source_ltex_object_ids =
            compute_edge_retention_plan(min_cell_x, min_cell_y, cells_x, cells_y, width, &vertices);
        Self {
            min_cell_x,
            min_cell_y,
            width,
            height,
            vertices,
            quadrant_base_source_ltex_object_ids,
            edge_retained_source_ltex_object_ids,
            quadrant_base_split_count: 0,
        }
    }

    pub fn source_ltex_object_ids(&self) -> BTreeSet<u32> {
        let mut ids = BTreeSet::new();
        for weights in self.vertices.iter() {
            ids.extend(weights.iter().map(|(id, _)| *id));
        }
        ids
    }

    pub fn serialize_quadrant(
        &self,
        cell_x: i32,
        cell_y: i32,
        quadrant: u8,
    ) -> Result<Option<QuadrantBlend>, String> {
        // Every map here holds a handful of ids, so short linear lists replace the hash maps;
        // all their uses are integer sums or id lookups, so the result is unchanged.
        let mut totals = Vec::<(u32, u32)>::new();
        let mut edge_ids = Vec::<u32>::new();
        let mut quadrant_weights = QuantizedQuadrant::default();
        let mut shared_edge_vertices = [false; LAND_QUADRANT_VERTICES * LAND_QUADRANT_VERTICES];
        let cell_offset_x = usize::try_from(cell_x - self.min_cell_x)
            .map_err(|_| format!("cell x {cell_x} is outside global blend"))?;
        let cell_offset_y = usize::try_from(cell_y - self.min_cell_y)
            .map_err(|_| format!("cell y {cell_y} is outside global blend"))?;
        let quadrant_origin_x = cell_offset_x * LAND_CELL_INTERVALS
            + usize::from(quadrant & 1) * LAND_QUADRANT_INTERVALS;
        let quadrant_origin_y = cell_offset_y * LAND_CELL_INTERVALS
            + usize::from((quadrant >> 1) & 1) * LAND_QUADRANT_INTERVALS;
        let mut quantized_values = Vec::new();
        for row in 0..LAND_QUADRANT_VERTICES {
            for column in 0..LAND_QUADRANT_VERTICES {
                quantize_vertex_weights(
                    self.quadrant_vertex_weights(cell_x, cell_y, quadrant, row, column)?,
                    &mut quantized_values,
                );
                let is_edge = row == 0
                    || row == LAND_QUADRANT_VERTICES - 1
                    || column == 0
                    || column == LAND_QUADRANT_VERTICES - 1;
                for &(id, byte, _fraction) in &quantized_values {
                    match totals.iter_mut().find(|(total_id, _)| *total_id == id) {
                        Some((_, total)) => *total += u32::from(byte),
                        None => totals.push((id, u32::from(byte))),
                    }
                    if is_edge && !edge_ids.contains(&id) {
                        edge_ids.push(id);
                    }
                    quadrant_weights.entries.push((id, byte));
                }
                quadrant_weights.ends.push(quadrant_weights.entries.len());
                let global_x = quadrant_origin_x + column;
                let global_y = quadrant_origin_y + row;
                shared_edge_vertices[row * LAND_QUADRANT_VERTICES + column] = (column == 0
                    && global_x > 0)
                    || (column == LAND_QUADRANT_VERTICES - 1 && global_x + 1 < self.width)
                    || (row == 0 && global_y > 0)
                    || (row == LAND_QUADRANT_VERTICES - 1 && global_y + 1 < self.height);
            }
        }

        let preferred_base_source_ltex_object_id = self
            .quadrant_base_source_ltex_object_ids
            .get(&(cell_x, cell_y, quadrant))
            .copied();
        let all_edge_ids;
        let retained_edge_ids = match self
            .edge_retained_source_ltex_object_ids
            .get(&(cell_x, cell_y, quadrant))
        {
            Some(retained_edge_ids) => retained_edge_ids,
            None => {
                all_edge_ids = edge_ids.iter().copied().collect::<HashSet<_>>();
                &all_edge_ids
            }
        };
        let Some(retained) = retained_quadrant_textures(
            &totals,
            &edge_ids,
            preferred_base_source_ltex_object_id,
            retained_edge_ids,
        ) else {
            return Ok(None);
        };
        let mut shared_edge_saturated_vertex_counts = Vec::<(u32, u16)>::new();
        for (position, is_shared_edge) in shared_edge_vertices.into_iter().enumerate() {
            if !is_shared_edge {
                continue;
            }
            let weights = quadrant_weights.vertex(position);
            let retained_weight_total = retained
                .source_ltex_object_ids
                .iter()
                .map(|id| u16::from(vertex_byte(weights, *id)))
                .sum::<u16>();
            if retained_weight_total == 0 {
                continue;
            }
            for id in &retained.source_ltex_object_ids {
                if u16::from(vertex_byte(weights, *id)) == retained_weight_total {
                    match shared_edge_saturated_vertex_counts
                        .iter_mut()
                        .find(|(count_id, _)| count_id == id)
                    {
                        Some((_, count)) => *count += 1,
                        None => shared_edge_saturated_vertex_counts.push((*id, 1)),
                    }
                    break;
                }
            }
        }
        let saturated_count = |id: u32| {
            shared_edge_saturated_vertex_counts
                .iter()
                .find(|(count_id, _)| *count_id == id)
                .map_or(0, |&(_, count)| count)
        };
        let mut alpha_source_ltex_object_ids = retained
            .source_ltex_object_ids
            .iter()
            .copied()
            .filter(|id| *id != retained.base_source_ltex_object_id)
            .collect::<Vec<_>>();
        alpha_source_ltex_object_ids.sort_by(|left, right| {
            saturated_count(*right)
                .cmp(&saturated_count(*left))
                .then_with(|| total_of(&totals, *right).cmp(&total_of(&totals, *left)))
                .then_with(|| left.cmp(right))
        });
        let alpha_vtxt = encode_alpha_vtxt(
            &quadrant_weights,
            retained.base_source_ltex_object_id,
            &alpha_source_ltex_object_ids,
        )?;

        Ok(Some(QuadrantBlend {
            base_source_ltex_object_id: retained.base_source_ltex_object_id,
            alpha_source_ltex_object_ids,
            alpha_vtxt,
            dropped_source_ltex_object_ids: retained.dropped_source_ltex_object_ids,
        }))
    }

    pub fn quadrant_vertex_weights(
        &self,
        cell_x: i32,
        cell_y: i32,
        quadrant: u8,
        row: usize,
        column: usize,
    ) -> Result<&[(u32, f32)], String> {
        if row >= LAND_QUADRANT_VERTICES || column >= LAND_QUADRANT_VERTICES || quadrant > 3 {
            return Err("quadrant vertex coordinate out of range".to_string());
        }
        let cell_offset_x = usize::try_from(cell_x - self.min_cell_x)
            .map_err(|_| format!("cell x {cell_x} is outside global blend"))?;
        let cell_offset_y = usize::try_from(cell_y - self.min_cell_y)
            .map_err(|_| format!("cell y {cell_y} is outside global blend"))?;
        let qx = usize::from(quadrant & 1);
        let qy = usize::from((quadrant >> 1) & 1);
        let global_x = cell_offset_x * LAND_CELL_INTERVALS + qx * LAND_QUADRANT_INTERVALS + column;
        let global_y = cell_offset_y * LAND_CELL_INTERVALS + qy * LAND_QUADRANT_INTERVALS + row;
        if global_x >= self.width || global_y >= self.height {
            return Err(format!(
                "cell ({cell_x},{cell_y}) quadrant {quadrant} vertex ({column},{row}) is outside global blend"
            ));
        }
        Ok(self
            .vertices
            .get(global_y * self.width + global_x)
            .expect("validated global blend vertex index"))
    }
}

struct RetainedQuadrantTextures {
    source_ltex_object_ids: Vec<u32>,
    base_source_ltex_object_id: u32,
    dropped_source_ltex_object_ids: Vec<u32>,
}

#[derive(Default)]
struct QuantizedQuadrant {
    entries: Vec<(u32, u8)>,
    ends: Vec<usize>,
}

impl QuantizedQuadrant {
    fn vertex(&self, position: usize) -> &[(u32, u8)] {
        let start = if position == 0 { 0 } else { self.ends[position - 1] };
        &self.entries[start..self.ends[position]]
    }
}

fn vertex_byte(weights: &[(u32, u8)], source_ltex_object_id: u32) -> u8 {
    weights
        .iter()
        .find(|(id, _)| *id == source_ltex_object_id)
        .map_or(0, |&(_, byte)| byte)
}

fn total_of(totals: &[(u32, u32)], source_ltex_object_id: u32) -> u32 {
    totals
        .iter()
        .find(|(id, _)| *id == source_ltex_object_id)
        .map_or(0, |&(_, total)| total)
}

/// `totals` and `edge_ids` hold distinct ids. Every ordering below breaks ties by id, so the
/// selection does not depend on the order of either list.
fn retained_quadrant_textures(
    totals: &[(u32, u32)],
    edge_ids: &[u32],
    preferred_base_source_ltex_object_id: Option<u32>,
    retained_edge_ids: &HashSet<u32>,
) -> Option<RetainedQuadrantTextures> {
    if totals.is_empty() {
        return None;
    }
    let total = |id: u32| total_of(totals, id);
    let by_total_then_id =
        |left: &u32, right: &u32| total(*right).cmp(&total(*left)).then_with(|| left.cmp(right));
    let is_blocked_edge_id = |id: u32| edge_ids.contains(&id) && !retained_edge_ids.contains(&id);
    let mut retained = Vec::new();

    let mut edge_candidates: Vec<u32> = retained_edge_ids.iter().copied().collect();
    edge_candidates.sort_by(by_total_then_id);
    for id in edge_candidates {
        if retained.contains(&id) {
            continue;
        }
        if retained.len() >= MAX_TEXTURES_PER_QUADRANT {
            break;
        }
        retained.push(id);
    }

    retained.sort_by(by_total_then_id);

    let mut interior: Vec<u32> = totals
        .iter()
        .map(|&(id, _)| id)
        .filter(|id| !retained.contains(id) && !is_blocked_edge_id(*id))
        .collect();
    interior.sort_by(by_total_then_id);
    for id in interior {
        if retained.len() >= MAX_TEXTURES_PER_QUADRANT {
            break;
        }
        retained.push(id);
    }
    retained.sort_by(by_total_then_id);

    if retained.is_empty() {
        if let Some(&(id, _)) = totals
            .iter()
            .max_by(|left, right| left.1.cmp(&right.1).then_with(|| right.0.cmp(&left.0)))
        {
            retained.push(id);
        }
    }

    let mut dropped_source_ltex_object_ids: Vec<u32> = totals
        .iter()
        .map(|&(id, _)| id)
        .filter(|id| !retained.contains(id))
        .collect();
    dropped_source_ltex_object_ids.sort_unstable();

    let base_source_ltex_object_id = preferred_base_source_ltex_object_id
        .filter(|preferred| {
            retained.contains(preferred)
                && retained.iter().all(|id| total(*preferred) >= total(*id))
        })
        .unwrap_or(retained[0]);

    Some(RetainedQuadrantTextures {
        source_ltex_object_ids: retained,
        base_source_ltex_object_id,
        dropped_source_ltex_object_ids,
    })
}

#[derive(Default)]
struct QuadrantTextureUsageSummary {
    totals: Vec<(u32, u32)>,
    /// `(id, edge weight, connectivity node)`; the node is created on the id's first edge use.
    edge_weights: Vec<(u32, u32, usize)>,
}

impl QuadrantTextureUsageSummary {
    fn add_total(&mut self, source_ltex_object_id: u32, amount: u32) {
        match self
            .totals
            .iter_mut()
            .find(|(id, _)| *id == source_ltex_object_id)
        {
            Some((_, total)) => *total += amount,
            None => self.totals.push((source_ltex_object_id, amount)),
        }
    }

    fn add_edge(
        &mut self,
        quadrant_index: usize,
        source_ltex_object_id: u32,
        byte: u8,
        connectivity: &mut EdgeConnectivity,
    ) {
        match self
            .edge_weights
            .iter_mut()
            .find(|(id, _, _)| *id == source_ltex_object_id)
        {
            Some((_, weight, _)) => *weight += u32::from(byte),
            None => {
                let node = connectivity.add_node(quadrant_index, source_ltex_object_id);
                self.edge_weights
                    .push((source_ltex_object_id, u32::from(byte), node));
            }
        }
    }

    fn edge_node(&self, source_ltex_object_id: u32) -> usize {
        self.edge_weights
            .iter()
            .find(|(id, _, _)| *id == source_ltex_object_id)
            .map(|&(_, _, node)| node)
            .expect("edge id has a connectivity node")
    }

    fn edge_weight(&self, source_ltex_object_id: u32) -> u32 {
        self.edge_weights
            .iter()
            .find(|(id, _, _)| *id == source_ltex_object_id)
            .map_or(0, |&(_, weight, _)| weight)
    }
}

#[derive(Default)]
struct EdgeConnectivity {
    nodes: Vec<(usize, u32)>,
    parents: Vec<usize>,
    ranks: Vec<u8>,
}

impl EdgeConnectivity {
    fn add_node(&mut self, quadrant_index: usize, source_ltex_object_id: u32) -> usize {
        let index = self.nodes.len();
        self.nodes.push((quadrant_index, source_ltex_object_id));
        self.parents.push(index);
        self.ranks.push(0);
        index
    }

    fn find(&mut self, index: usize) -> usize {
        let parent = self.parents[index];
        if parent == index {
            return index;
        }
        let root = self.find(parent);
        self.parents[index] = root;
        root
    }

    fn union(&mut self, left: usize, right: usize) {
        let mut left_root = self.find(left);
        let mut right_root = self.find(right);
        if left_root == right_root {
            return;
        }
        if self.ranks[left_root] < self.ranks[right_root] {
            std::mem::swap(&mut left_root, &mut right_root);
        }
        self.parents[right_root] = left_root;
        if self.ranks[left_root] == self.ranks[right_root] {
            self.ranks[left_root] += 1;
        }
    }

    fn into_components(
        mut self,
        summaries: &[QuadrantTextureUsageSummary],
        quadrant_keys: &[QuadrantKey],
    ) -> Vec<EdgeComponent> {
        let mut component_index_by_root = HashMap::new();
        let mut components: Vec<EdgeComponent> = Vec::new();
        for node_index in 0..self.nodes.len() {
            let root = self.find(node_index);
            let (quadrant_index, source_ltex_object_id) = self.nodes[node_index];
            let component_index = *component_index_by_root.entry(root).or_insert_with(|| {
                let index = components.len();
                components.push(EdgeComponent {
                    source_ltex_object_id,
                    quadrants: Vec::new(),
                    weight: 0,
                });
                index
            });
            let component = &mut components[component_index];
            component.quadrants.push(quadrant_keys[quadrant_index]);
            component.weight +=
                u64::from(summaries[quadrant_index].edge_weight(source_ltex_object_id));
        }
        for component in &mut components {
            component.quadrants.sort_unstable();
        }
        components
    }
}

pub fn collect_required_source_ltex_object_ids(
    btd: &mut BtdFile,
    min_cell_x: i32,
    min_cell_y: i32,
    cells_x: usize,
    cells_y: usize,
    alpha_lookup: &impl SourceAlphaLookup,
) -> Result<BTreeSet<u32>, BtdError> {
    collect_required_source_ltex_object_ids_profiled(
        btd,
        min_cell_x,
        min_cell_y,
        cells_x,
        cells_y,
        alpha_lookup,
    )
    .map(|(required, _)| required)
}

pub fn collect_required_source_ltex_object_ids_profiled(
    btd: &mut BtdFile,
    min_cell_x: i32,
    min_cell_y: i32,
    cells_x: usize,
    cells_y: usize,
    alpha_lookup: &impl SourceAlphaLookup,
) -> Result<(BTreeSet<u32>, RequiredLtexCollectProfile), BtdError> {
    let quadrant_grid_width = cells_x * 2;
    let quadrant_grid_height = cells_y * 2;
    let quadrant_count = quadrant_grid_width * quadrant_grid_height;
    let width = cells_x * LAND_CELL_INTERVALS + 1;
    let height = cells_y * LAND_CELL_INTERVALS + 1;
    let sample_axis_width = if btd.header().is_starfield_layout {
        SF_LAND_ALPHA_DOWNSAMPLE_WIDTH as u64
    } else {
        LAND_ALPHA_DOWNSAMPLE_WIDTH as u64
    };
    let global_vertex_count = (width as u64).saturating_mul(height as u64);
    let mut profile = RequiredLtexCollectProfile {
        global_vertex_count,
        source_sample_selection_count: global_vertex_count
            .saturating_mul(sample_axis_width.saturating_mul(sample_axis_width)),
        quadrant_count: quadrant_count as u64,
        ..RequiredLtexCollectProfile::default()
    };
    let mut summaries = (0..quadrant_count)
        .map(|_| QuadrantTextureUsageSummary::default())
        .collect::<Vec<_>>();
    let quadrant_keys = (0..quadrant_grid_height)
        .flat_map(|quadrant_y| {
            (0..quadrant_grid_width).map(move |quadrant_x| {
                quadrant_key_from_grid(min_cell_x, min_cell_y, quadrant_x, quadrant_y)
            })
        })
        .collect::<Vec<_>>();
    let mut connectivity = EdgeConnectivity::default();

    let sample_and_summarize_started = Instant::now();
    sample_global_blend_rows(
        btd,
        min_cell_x,
        min_cell_y,
        cells_x,
        cells_y,
        alpha_lookup,
        false,
        |vertex_y, row| {
            // Interior vertices (off every quadrant edge) only add to their quadrant's totals, which are order-independent
            // integer sums, so they aggregate in parallel here. Edge vertices also drive connectivity and are folded in order.
            let interior_row = vertex_y % LAND_QUADRANT_INTERVALS != 0;
            let mut quantized_row = QuantizedVertexRow {
                entries: Vec::new(),
                ends: Vec::with_capacity(row.ends.len()),
                interior_totals: Vec::new(),
            };
            let mut quantized = Vec::new();
            let mut quadrant_totals = QuadrantTextureUsageSummary::default();
            for (vertex_x, weights) in row.iter().enumerate() {
                quantize_vertex_weights(weights, &mut quantized);
                if interior_row && vertex_x % LAND_QUADRANT_INTERVALS != 0 {
                    for &(source_ltex_object_id, byte, _fraction) in &quantized {
                        quadrant_totals.add_total(source_ltex_object_id, u32::from(byte));
                    }
                    if (vertex_x + 1) % LAND_QUADRANT_INTERVALS == 0 {
                        let quadrant_x = vertex_x / LAND_QUADRANT_INTERVALS;
                        quantized_row.interior_totals.extend(
                            quadrant_totals
                                .totals
                                .drain(..)
                                .map(|(id, total)| (quadrant_x, id, total)),
                        );
                    }
                } else {
                    quantized_row
                        .entries
                        .extend(quantized.iter().map(|&(id, byte, _fraction)| (id, byte)));
                }
                quantized_row.ends.push(quantized_row.entries.len());
            }
            quantized_row
        },
        |vertex_y, row| {
            let (quadrant_ys, quadrant_y_count) =
                covering_quadrant_axis(vertex_y, quadrant_grid_height);
            for &(quadrant_x, source_ltex_object_id, total) in &row.interior_totals {
                summaries[quadrant_ys[0] * quadrant_grid_width + quadrant_x]
                    .add_total(source_ltex_object_id, total);
            }
            let edge_row = vertex_y % LAND_QUADRANT_INTERVALS == 0;
            let step = if edge_row { 1 } else { LAND_QUADRANT_INTERVALS };
            for vertex_x in (0..row.ends.len()).step_by(step) {
                let start = if vertex_x == 0 { 0 } else { row.ends[vertex_x - 1] };
                let quantized = &row.entries[start..row.ends[vertex_x]];
                let (quadrant_xs, quadrant_x_count) =
                    covering_quadrant_axis(vertex_x, quadrant_grid_width);
                let mut covered = [(0usize, 0usize, 0usize); 4];
                let mut covered_count = 0;
                for &quadrant_y in &quadrant_ys[..quadrant_y_count] {
                    for &quadrant_x in &quadrant_xs[..quadrant_x_count] {
                        let quadrant_index = quadrant_y * quadrant_grid_width + quadrant_x;
                        covered[covered_count] = (quadrant_index, quadrant_x, quadrant_y);
                        covered_count += 1;
                    }
                }

                for &(quadrant_index, _, _) in &covered[..covered_count] {
                    let summary = &mut summaries[quadrant_index];
                    for &(source_ltex_object_id, byte) in quantized {
                        summary.add_total(source_ltex_object_id, u32::from(byte));
                        summary.add_edge(
                            quadrant_index,
                            source_ltex_object_id,
                            byte,
                            &mut connectivity,
                        );
                    }
                }

                for left in 0..covered_count {
                    for right in left + 1..covered_count {
                        let (left_index, left_x, left_y) = covered[left];
                        let (right_index, right_x, right_y) = covered[right];
                        if left_x.abs_diff(right_x) + left_y.abs_diff(right_y) != 1 {
                            continue;
                        }
                        for &(source_ltex_object_id, _) in quantized {
                            connectivity.union(
                                summaries[left_index].edge_node(source_ltex_object_id),
                                summaries[right_index].edge_node(source_ltex_object_id),
                            );
                        }
                    }
                }
            }
        },
    )?;
    profile.sample_and_summarize_seconds = elapsed_seconds(sample_and_summarize_started);

    let quadrant_bases_started = Instant::now();
    let (quadrant_bases, _) =
        quadrant_base_source_ltex_object_ids(btd, min_cell_x, min_cell_y, cells_x, cells_y)?;
    profile.quadrant_bases_seconds = elapsed_seconds(quadrant_bases_started);
    let retention_and_selection_started = Instant::now();
    let quadrants = all_quadrant_keys(min_cell_x, min_cell_y, cells_x, cells_y);
    let mut retained = HashMap::with_capacity(quadrant_count);
    for (quadrant_index, summary) in summaries.iter().enumerate() {
        let key = quadrant_keys[quadrant_index];
        retained.insert(key, summary.edge_weights.iter().map(|&(id, _, _)| id).collect());
    }
    let components = connectivity.into_components(&summaries, &quadrant_keys);
    let retained = trim_edge_retention(&quadrants, retained, &components);

    let mut required = BTreeSet::new();
    for key in quadrants {
        let quadrant_index = quadrant_grid_index(min_cell_x, min_cell_y, quadrant_grid_width, key);
        let summary = &summaries[quadrant_index];
        let edge_ids = summary
            .edge_weights
            .iter()
            .map(|&(id, _, _)| id)
            .collect::<Vec<_>>();
        let all_edge_ids;
        let retained_edge_ids = match retained.get(&key) {
            Some(retained_edge_ids) => retained_edge_ids,
            None => {
                all_edge_ids = edge_ids.iter().copied().collect::<HashSet<_>>();
                &all_edge_ids
            }
        };
        if let Some(retained) = retained_quadrant_textures(
            &summary.totals,
            &edge_ids,
            quadrant_bases.get(&key).copied(),
            retained_edge_ids,
        ) {
            required.extend(retained.source_ltex_object_ids);
        }
    }
    profile.retention_and_selection_seconds = elapsed_seconds(retention_and_selection_started);
    Ok((required, profile))
}

fn elapsed_seconds(started: Instant) -> f64 {
    (started.elapsed().as_secs_f64() * 1_000_000.0).round() / 1_000_000.0
}

fn covering_quadrant_axis(vertex: usize, quadrant_count: usize) -> ([usize; 2], usize) {
    if vertex % LAND_QUADRANT_INTERVALS != 0 {
        return ([vertex / LAND_QUADRANT_INTERVALS, 0], 1);
    }
    let boundary = vertex / LAND_QUADRANT_INTERVALS;
    let mut quadrants = [0; 2];
    let mut count = 0;
    if boundary > 0 {
        quadrants[count] = boundary - 1;
        count += 1;
    }
    if boundary < quadrant_count {
        quadrants[count] = boundary;
        count += 1;
    }
    (quadrants, count)
}

fn quadrant_key_from_grid(
    min_cell_x: i32,
    min_cell_y: i32,
    quadrant_x: usize,
    quadrant_y: usize,
) -> QuadrantKey {
    (
        min_cell_x + (quadrant_x / 2) as i32,
        min_cell_y + (quadrant_y / 2) as i32,
        ((quadrant_y % 2) * 2 + quadrant_x % 2) as u8,
    )
}

fn quadrant_grid_index(
    min_cell_x: i32,
    min_cell_y: i32,
    quadrant_grid_width: usize,
    (cell_x, cell_y, quadrant): QuadrantKey,
) -> usize {
    let quadrant_x = (cell_x - min_cell_x) as usize * 2 + usize::from(quadrant & 1);
    let quadrant_y = (cell_y - min_cell_y) as usize * 2 + usize::from(quadrant >> 1);
    quadrant_y * quadrant_grid_width + quadrant_x
}

#[derive(Debug, Clone)]
struct EdgeComponent {
    source_ltex_object_id: u32,
    quadrants: Vec<QuadrantKey>,
    weight: u64,
}

/// One quadrant's edge-vertex usage: `(id, summed edge bytes)` in first-seen order, and the ids
/// present on its right (+x) and top (+y) shared edges.
#[derive(Default)]
struct QuadrantEdgeUsage {
    weights: Vec<(u32, u32)>,
    right_ids: Vec<u32>,
    top_ids: Vec<u32>,
}

impl QuadrantEdgeUsage {
    fn position(&self, source_ltex_object_id: u32) -> Option<usize> {
        self.weights
            .iter()
            .position(|(id, _)| *id == source_ltex_object_id)
    }
}

fn compute_edge_retention_plan(
    min_cell_x: i32,
    min_cell_y: i32,
    cells_x: usize,
    cells_y: usize,
    width: usize,
    vertices: &CompactVertexWeights,
) -> HashMap<QuadrantKey, HashSet<u32>> {
    let quadrants = all_quadrant_keys(min_cell_x, min_cell_y, cells_x, cells_y);
    let usages = quadrants
        .par_iter()
        .map(|&key| {
            let (origin_x, origin_y) = quadrant_global_origin(min_cell_x, min_cell_y, key);
            let mut usage = QuadrantEdgeUsage::default();
            let mut quantized = Vec::new();
            for (global_x, global_y) in quadrant_edge_global_vertices(min_cell_x, min_cell_y, key) {
                match vertices.get(global_y * width + global_x) {
                    Some(weights) => quantize_vertex_weights(weights, &mut quantized),
                    None => quantized.clear(),
                }
                for &(id, byte, _fraction) in &quantized {
                    match usage.position(id) {
                        Some(position) => usage.weights[position].1 += u32::from(byte),
                        None => usage.weights.push((id, u32::from(byte))),
                    }
                    if global_x == origin_x + LAND_QUADRANT_INTERVALS && !usage.right_ids.contains(&id) {
                        usage.right_ids.push(id);
                    }
                    if global_y == origin_y + LAND_QUADRANT_INTERVALS && !usage.top_ids.contains(&id) {
                        usage.top_ids.push(id);
                    }
                }
            }
            usage
        })
        .collect::<Vec<_>>();

    // Connected components of (quadrant, id) over shared edges where both quadrants retain the
    // id. Components are a set: retention trimming breaks every tie, so their order is free.
    let mut node_base = Vec::with_capacity(usages.len());
    let mut node_count = 0;
    for usage in &usages {
        node_base.push(node_count);
        node_count += usage.weights.len();
    }
    let mut parents = (0..node_count).collect::<Vec<_>>();
    fn find(parents: &mut [usize], mut node: usize) -> usize {
        while parents[node] != node {
            parents[node] = parents[parents[node]];
            node = parents[node];
        }
        node
    }
    let quadrant_index = |(cell_x, cell_y, quadrant): QuadrantKey| {
        ((cell_y - min_cell_y) as usize * cells_x + (cell_x - min_cell_x) as usize) * 4
            + usize::from(quadrant)
    };
    for (index, &key) in quadrants.iter().enumerate() {
        let (origin_x, _) = quadrant_global_origin(min_cell_x, min_cell_y, key);
        for neighbor in right_and_top_neighbors(key, min_cell_x, min_cell_y, cells_x, cells_y) {
            let neighbor_index = quadrant_index(neighbor);
            let (neighbor_x, _) = quadrant_global_origin(min_cell_x, min_cell_y, neighbor);
            let shared_ids = if neighbor_x == origin_x + LAND_QUADRANT_INTERVALS {
                &usages[index].right_ids
            } else {
                &usages[index].top_ids
            };
            for &id in shared_ids {
                let (Some(left), Some(right)) =
                    (usages[index].position(id), usages[neighbor_index].position(id))
                else {
                    continue;
                };
                let left_root = find(&mut parents, node_base[index] + left);
                let right_root = find(&mut parents, node_base[neighbor_index] + right);
                if left_root != right_root {
                    parents[right_root] = left_root;
                }
            }
        }
    }
    let mut component_by_root = HashMap::<usize, usize>::new();
    let mut components = Vec::<EdgeComponent>::new();
    for (index, usage) in usages.iter().enumerate() {
        for (position, &(id, weight)) in usage.weights.iter().enumerate() {
            let root = find(&mut parents, node_base[index] + position);
            let component_index = *component_by_root.entry(root).or_insert_with(|| {
                components.push(EdgeComponent {
                    source_ltex_object_id: id,
                    quadrants: Vec::new(),
                    weight: 0,
                });
                components.len() - 1
            });
            let component = &mut components[component_index];
            component.quadrants.push(quadrants[index]);
            component.weight += u64::from(weight);
        }
    }
    for component in &mut components {
        component.quadrants.sort_unstable();
    }

    let retained = quadrants
        .iter()
        .zip(&usages)
        .map(|(&key, usage)| (key, usage.weights.iter().map(|&(id, _)| id).collect()))
        .collect();
    trim_edge_retention(&quadrants, retained, &components)
}

fn trim_edge_retention(
    quadrants: &[QuadrantKey],
    mut retained: HashMap<QuadrantKey, HashSet<u32>>,
    components: &[EdgeComponent],
) -> HashMap<QuadrantKey, HashSet<u32>> {
    let mut component_by_quadrant_id = HashMap::<(QuadrantKey, u32), usize>::new();
    for (component_index, component) in components.iter().enumerate() {
        for quadrant in &component.quadrants {
            component_by_quadrant_id.insert(
                (*quadrant, component.source_ltex_object_id),
                component_index,
            );
        }
    }

    loop {
        let Some(overfull_key) = quadrants
            .iter()
            .copied()
            .filter(|key| retained_texture_count(*key, &retained) > MAX_TEXTURES_PER_QUADRANT)
            .max_by_key(|key| retained_texture_count(*key, &retained))
        else {
            break;
        };

        // Never trim a component whose removal would leave a member quadrant with no retained edge textures:
        // serialize_quadrant blocks non-retained edge ids, so it would have nothing to serve as BTXT.
        let would_empty_a_member = |component: &EdgeComponent| {
            component.quadrants.iter().any(|quadrant| {
                retained.get(quadrant).is_some_and(|ids| {
                    ids.len() <= 1 && ids.contains(&component.source_ltex_object_id)
                })
            })
        };
        let Some(component_index) = retained
            .get(&overfull_key)
            .into_iter()
            .flat_map(|ids| ids.iter().copied())
            .filter_map(|id| component_by_quadrant_id.get(&(overfull_key, id)).copied())
            .filter(|index| !would_empty_a_member(&components[*index]))
            .min_by(|left, right| {
                let left_component = &components[*left];
                let right_component = &components[*right];
                left_component
                    .weight
                    .cmp(&right_component.weight)
                    .then_with(|| {
                        left_component
                            .quadrants
                            .len()
                            .cmp(&right_component.quadrants.len())
                    })
                    .then_with(|| {
                        right_component
                            .source_ltex_object_id
                            .cmp(&left_component.source_ltex_object_id)
                    })
            })
        else {
            break;
        };

        let component = &components[component_index];
        for quadrant in &component.quadrants {
            if let Some(ids) = retained.get_mut(quadrant) {
                ids.remove(&component.source_ltex_object_id);
            }
        }
    }

    retained
}

fn retained_texture_count(
    key: QuadrantKey,
    retained: &HashMap<QuadrantKey, HashSet<u32>>,
) -> usize {
    retained.get(&key).map(|ids| ids.len()).unwrap_or(0)
}

fn all_quadrant_keys(
    min_cell_x: i32,
    min_cell_y: i32,
    cells_x: usize,
    cells_y: usize,
) -> Vec<QuadrantKey> {
    let mut keys = Vec::with_capacity(cells_x * cells_y * 4);
    for cell_y_offset in 0..cells_y {
        for cell_x_offset in 0..cells_x {
            let cell_x = min_cell_x + cell_x_offset as i32;
            let cell_y = min_cell_y + cell_y_offset as i32;
            for quadrant in 0..4 {
                keys.push((cell_x, cell_y, quadrant));
            }
        }
    }
    keys
}

fn right_and_top_neighbors(
    key: QuadrantKey,
    min_cell_x: i32,
    min_cell_y: i32,
    cells_x: usize,
    cells_y: usize,
) -> Vec<QuadrantKey> {
    let (cell_x, cell_y, quadrant) = key;
    let qx = quadrant & 1;
    let qy = (quadrant >> 1) & 1;
    let max_cell_x = min_cell_x + cells_x as i32 - 1;
    let max_cell_y = min_cell_y + cells_y as i32 - 1;
    let mut neighbors = Vec::with_capacity(2);
    if qx == 0 {
        neighbors.push((cell_x, cell_y, quadrant + 1));
    } else if cell_x < max_cell_x {
        neighbors.push((cell_x + 1, cell_y, quadrant - 1));
    }
    if qy == 0 {
        neighbors.push((cell_x, cell_y, quadrant + 2));
    } else if cell_y < max_cell_y {
        neighbors.push((cell_x, cell_y + 1, quadrant - 2));
    }
    neighbors
}

fn quadrant_edge_global_vertices(
    min_cell_x: i32,
    min_cell_y: i32,
    key: QuadrantKey,
) -> Vec<(usize, usize)> {
    let (origin_x, origin_y) = quadrant_global_origin(min_cell_x, min_cell_y, key);
    let mut vertices = Vec::with_capacity((LAND_QUADRANT_VERTICES * 4) - 4);
    for offset in 0..LAND_QUADRANT_VERTICES {
        vertices.push((origin_x + offset, origin_y));
        vertices.push((origin_x + offset, origin_y + LAND_QUADRANT_INTERVALS));
    }
    for offset in 1..LAND_QUADRANT_INTERVALS {
        vertices.push((origin_x, origin_y + offset));
        vertices.push((origin_x + LAND_QUADRANT_INTERVALS, origin_y + offset));
    }
    vertices
}

fn quadrant_global_origin(min_cell_x: i32, min_cell_y: i32, key: QuadrantKey) -> (usize, usize) {
    let (cell_x, cell_y, quadrant) = key;
    let cell_offset_x = usize::try_from(cell_x - min_cell_x).expect("quadrant x in range");
    let cell_offset_y = usize::try_from(cell_y - min_cell_y).expect("quadrant y in range");
    let qx = usize::from(quadrant & 1);
    let qy = usize::from((quadrant >> 1) & 1);
    (
        cell_offset_x * LAND_CELL_INTERVALS + qx * LAND_QUADRANT_INTERVALS,
        cell_offset_y * LAND_CELL_INTERVALS + qy * LAND_QUADRANT_INTERVALS,
    )
}

fn encode_alpha_vtxt(
    quadrant_weights: &QuantizedQuadrant,
    base_source_ltex_object_id: u32,
    alpha_source_ltex_object_ids: &[u32],
) -> Result<Vec<Vec<u8>>, String> {
    let mut per_slot = vec![Vec::new(); alpha_source_ltex_object_ids.len()];
    let mut retained_source_ltex_object_ids =
        Vec::with_capacity(alpha_source_ltex_object_ids.len() + 1);
    retained_source_ltex_object_ids.push(base_source_ltex_object_id);
    retained_source_ltex_object_ids.extend_from_slice(alpha_source_ltex_object_ids);
    let mut values = Vec::with_capacity(retained_source_ltex_object_ids.len());
    let mut normalized_weights = vec![0u8; retained_source_ltex_object_ids.len()];

    for row in 0..LAND_QUADRANT_VERTICES {
        for column in 0..LAND_QUADRANT_VERTICES {
            let position = row * LAND_QUADRANT_VERTICES + column;
            let weights = quadrant_weights.vertex(position);
            let retained_weight_total = retained_source_ltex_object_ids
                .iter()
                .map(|id| u16::from(vertex_byte(weights, *id)))
                .sum::<u16>();
            if retained_weight_total == 0 {
                continue;
            }

            values.clear();
            values.extend(
                retained_source_ltex_object_ids
                    .iter()
                    .enumerate()
                    .filter_map(|(retained_index, id)| {
                        let byte = vertex_byte(weights, *id);
                        (byte > 0).then(|| {
                            let numerator = u16::from(byte) * 255;
                            let floor = (numerator / retained_weight_total) as u8;
                            let remainder = numerator % retained_weight_total;
                            (retained_index, *id, floor, remainder)
                        })
                    }),
            );
            if values.is_empty() {
                continue;
            }

            let floor_sum: u16 = values
                .iter()
                .map(|(_, _, floor, _)| u16::from(*floor))
                .sum();
            let mut remaining = (255 - floor_sum.min(255)) as usize;
            values.sort_by(|left, right| right.3.cmp(&left.3).then_with(|| left.1.cmp(&right.1)));
            for (_retained_index, _id, byte, _remainder) in values.iter_mut() {
                if remaining == 0 {
                    break;
                }
                if *byte < u8::MAX {
                    *byte += 1;
                    remaining -= 1;
                }
            }
            normalized_weights.fill(0);
            for &(retained_index, _id, byte, _frac) in &values {
                normalized_weights[retained_index] = byte;
            }

            let position = position as u16;
            let mut prefix_weight = u16::from(normalized_weights[0]);
            for (retained_index, &weight) in normalized_weights.iter().enumerate().skip(1) {
                prefix_weight += u16::from(weight);
                if weight == 0 {
                    continue;
                }
                let slot = retained_index - 1;
                let numerator = u32::from(weight) * 255;
                let alpha_byte =
                    ((numerator + u32::from(prefix_weight) / 2) / u32::from(prefix_weight)) as u8;
                if alpha_byte == 0 {
                    continue;
                }
                per_slot[slot].extend_from_slice(&position.to_le_bytes());
                per_slot[slot].push(0);
                per_slot[slot].push(0);
                per_slot[slot].extend_from_slice(&(f32::from(alpha_byte) / 255.0).to_le_bytes());
            }
        }
    }
    Ok(per_slot)
}

pub(crate) trait VertexWeightSource {
    fn for_each(&self, visit: impl FnMut(u32, f32));
}

impl VertexWeightSource for HashMap<u32, f32> {
    fn for_each(&self, mut visit: impl FnMut(u32, f32)) {
        for (&id, &weight) in self {
            visit(id, weight);
        }
    }
}

impl VertexWeightSource for [(u32, f32)] {
    fn for_each(&self, mut visit: impl FnMut(u32, f32)) {
        for &(id, weight) in self {
            visit(id, weight);
        }
    }
}

pub(crate) fn quantize_vertex_weights_to_bytes<T: VertexWeightSource + ?Sized>(
    weights: &T,
) -> HashMap<u32, u8> {
    let mut values = Vec::new();
    quantize_vertex_weights(weights, &mut values);
    values
        .into_iter()
        .map(|(id, byte, _fraction)| (id, byte))
        .collect()
}

fn quantize_vertex_weights<T: VertexWeightSource + ?Sized>(
    weights: &T,
    values: &mut Vec<(u32, u8, f32)>,
) {
    values.clear();
    let mut total = 0.0;
    weights.for_each(|_, weight| {
        if weight > 0.0 {
            total += weight;
        }
    });
    if total <= 0.0 {
        return;
    }

    weights.for_each(|id, weight| {
        if weight > 0.0 {
            let scaled = (weight / total).clamp(0.0, 1.0) * 255.0;
            let floor = scaled.floor() as u8;
            values.push((id, floor, scaled - f32::from(floor)));
        }
    });
    let floor_sum: u16 = values.iter().map(|(_, floor, _)| u16::from(*floor)).sum();
    let mut remaining = (255 - floor_sum.min(255)) as usize;
    values.sort_by(|left, right| {
        right
            .2
            .total_cmp(&left.2)
            .then_with(|| left.0.cmp(&right.0))
    });
    for (_id, byte, _frac) in values.iter_mut() {
        if remaining == 0 {
            break;
        }
        if *byte < u8::MAX {
            *byte += 1;
            remaining -= 1;
        }
    }

    values.retain(|(_, byte, _fraction)| *byte > 0);
}

#[cfg(test)]
fn legacy_quantize_vertex_weights_to_bytes<T: VertexWeightSource + ?Sized>(
    weights: &T,
) -> HashMap<u32, u8> {
    let mut total = 0.0;
    weights.for_each(|_, weight| {
        if weight > 0.0 {
            total += weight;
        }
    });
    if total <= 0.0 {
        return HashMap::new();
    }

    let mut values = Vec::new();
    weights.for_each(|id, weight| {
        if weight > 0.0 {
            let scaled = (weight / total).clamp(0.0, 1.0) * 255.0;
            let floor = scaled.floor() as u8;
            values.push((id, floor, scaled - f32::from(floor)));
        }
    });
    let floor_sum: u16 = values.iter().map(|(_, floor, _)| u16::from(*floor)).sum();
    let mut remaining = (255 - floor_sum.min(255)) as usize;
    values.sort_by(|left, right| {
        right
            .2
            .total_cmp(&left.2)
            .then_with(|| left.0.cmp(&right.0))
    });
    for (_id, byte, _frac) in &mut values {
        if remaining == 0 {
            break;
        }
        if *byte < u8::MAX {
            *byte += 1;
            remaining -= 1;
        }
    }
    values
        .into_iter()
        .filter_map(|(id, byte, _fraction)| (byte > 0).then_some((id, byte)))
        .collect()
}

/// Quadrant texture slots are resolved to source LTEX object ids once per load, not per sample.
struct SourceCellBlendData {
    quadrants: Vec<ResolvedQuadrantTextures>,
    alphas: Vec<u16>,
}

#[derive(Clone, Copy)]
struct ResolvedQuadrantTextures {
    base: Option<u32>,
    additional: [Option<u32>; 5],
}

impl SourceCellBlendData {
    /// Loads source cells `first_cell_x..=last_cell_x` of row `cell_y`. Tiles load in the per-cell order
    /// `cell_land_alpha_u16` would use (same cache hits/misses and errors); only the sample copies run in parallel.
    fn load_row(
        btd: &mut BtdFile,
        first_cell_x: i32,
        last_cell_x: i32,
        cell_y: i32,
    ) -> Result<Vec<Self>, BtdError> {
        let mut sources =
            Vec::with_capacity(usize::try_from(last_cell_x - first_cell_x + 1).unwrap());
        for cell_x in first_cell_x..=last_cell_x {
            let textures: CellTextureSet = btd.cell_texture_set(cell_x, cell_y)?;
            let alphas = btd.cell_land_alpha_source(cell_x, cell_y, 0)?;
            let resolve = |texture_index: Option<u8>| {
                texture_index
                    .and_then(|texture_index| btd.land_texture_form_id(usize::from(texture_index)))
                    .map(|form_id| form_id & 0x00FF_FFFF)
            };
            let quadrants = textures
                .quadrants
                .iter()
                .map(|quad| ResolvedQuadrantTextures {
                    base: resolve(quad.base),
                    additional: quad.additional.map(resolve),
                })
                .collect::<Vec<_>>();
            sources.push((quadrants, alphas));
        }
        Ok(sources
            .into_par_iter()
            .map(|(quadrants, alphas)| Self {
                quadrants,
                alphas: alphas.extract(),
            })
            .collect())
    }
}

#[derive(Clone, Copy)]
struct SourceSampleCoordinate {
    cell: i32,
    local: usize,
    world: i32,
}

/// Per-vertex `(source LTEX object id, weight)` lists of one global vertex row, ids in first-sampled order. Every
/// consumer is order-independent (FO76 weights are multiples of 1/16, so sums are exact in any order).
struct VertexWeightRow {
    entries: Vec<(u32, f32)>,
    ends: Vec<usize>,
}

impl VertexWeightRow {
    fn iter(&self) -> impl Iterator<Item = &[(u32, f32)]> {
        let mut start = 0;
        self.ends.iter().map(move |&end| {
            let weights = &self.entries[start..end];
            start = end;
            weights
        })
    }
}

/// Per-vertex quantized `(source LTEX object id, byte)` lists of one global vertex row. Interior vertices of off-edge
/// rows carry no entries; their bytes are pre-summed per quadrant column in `interior_totals` as `(quadrant x, id, total)`.
struct QuantizedVertexRow {
    entries: Vec<(u32, u8)>,
    ends: Vec<usize>,
    interior_totals: Vec<(usize, u32, u32)>,
}

/// Vertex rows sampled together: loading stays sequential, in call order so tile-cache counters match, while a
/// band's rows sample in parallel and the next band loads concurrently.
const BLEND_BAND_ROWS: usize = 64;

struct BlendSampleGrid {
    width: usize,
    source_columns: Vec<[SourceSampleCoordinate; MAX_ALPHA_DOWNSAMPLE_WIDTH]>,
    count_x: usize,
    source_rows: Vec<[SourceSampleCoordinate; MAX_ALPHA_DOWNSAMPLE_WIDTH]>,
    count_y: usize,
    first_source_cell_x: i32,
    last_source_cell_x: i32,
    sample_weight: f32,
}

type LoadedSourceRow = Arc<Vec<SourceCellBlendData>>;

struct BlendRowLoader {
    loaded_rows: Vec<(i32, LoadedSourceRow)>,
    released_bytes: u64,
    first_loaded_row: Option<i32>,
    release_completed_alpha_rows: bool,
}

impl BlendRowLoader {
    fn load_band(
        &mut self,
        btd: &mut BtdFile,
        grid: &BlendSampleGrid,
        start: usize,
        end: usize,
    ) -> Result<Vec<[Option<LoadedSourceRow>; MAX_ALPHA_DOWNSAMPLE_WIDTH]>, BtdError> {
        let mut band_cell_rows: Vec<i32> = Vec::new();
        for coordinates in &grid.source_rows[start..end] {
            for coordinate in &coordinates[..grid.count_y] {
                if !band_cell_rows.contains(&coordinate.cell)
                    && !self
                        .loaded_rows
                        .iter()
                        .any(|(cell_y, _)| *cell_y == coordinate.cell)
                {
                    band_cell_rows.push(coordinate.cell);
                }
            }
        }
        btd.prefetch_height_land_tiles(
            grid.first_source_cell_x,
            grid.last_source_cell_x,
            &band_cell_rows,
            0,
        );
        let mut band = Vec::with_capacity(end - start);
        for vertex_y in start..end {
            let row_coordinates = &grid.source_rows[vertex_y][..grid.count_y];
            if self.release_completed_alpha_rows
                && self.first_loaded_row != Some(row_coordinates[0].cell)
            {
                // Sampling advances monotonically; no later vertex needs an earlier tile row.
                self.released_bytes +=
                    btd.release_land_alpha_before_cell_row(row_coordinates[0].cell);
                self.first_loaded_row = Some(row_coordinates[0].cell);
            }
            self.loaded_rows.retain(|(cell_y, _)| {
                row_coordinates
                    .iter()
                    .any(|coordinate| coordinate.cell == *cell_y)
            });
            for coordinate in row_coordinates {
                if self
                    .loaded_rows
                    .iter()
                    .any(|(cell_y, _)| *cell_y == coordinate.cell)
                {
                    continue;
                }
                let cells = SourceCellBlendData::load_row(
                    btd,
                    grid.first_source_cell_x,
                    grid.last_source_cell_x,
                    coordinate.cell,
                )?;
                self.loaded_rows.push((coordinate.cell, Arc::new(cells)));
            }
            band.push(std::array::from_fn(|index| {
                row_coordinates.get(index).map(|source_y| {
                    Arc::clone(
                        &self
                            .loaded_rows
                            .iter()
                            .find(|(cell_y, _)| *cell_y == source_y.cell)
                            .expect("source row loaded")
                            .1,
                    )
                })
            }));
        }
        Ok(band)
    }
}

fn sample_vertex_row(
    grid: &BlendSampleGrid,
    alpha_lookup: &impl SourceAlphaLookup,
    vertex_y: usize,
    source_cell_rows: &[Option<LoadedSourceRow>; MAX_ALPHA_DOWNSAMPLE_WIDTH],
) -> VertexWeightRow {
    let row_coordinates = &grid.source_rows[vertex_y][..grid.count_y];
    let mut row = VertexWeightRow {
        entries: Vec::with_capacity(grid.width * 2),
        ends: Vec::with_capacity(grid.width),
    };
    for vertex_x in 0..grid.width {
        let vertex_start = row.entries.len();
        for (source_y, source_cell_row) in row_coordinates.iter().zip(source_cell_rows) {
            let source_cell_row = source_cell_row.as_deref().expect("source row loaded");
            for source_x in &grid.source_columns[vertex_x][..grid.count_x] {
                let source_cell = &source_cell_row
                    [usize::try_from(source_x.cell - grid.first_source_cell_x).unwrap()];
                let Some(source_ltex_object_id) =
                    source_sample_texture_object_id(source_cell, alpha_lookup, *source_x, *source_y)
                else {
                    continue;
                };
                let weights = &mut row.entries[vertex_start..];
                match weights
                    .iter_mut()
                    .find(|(id, _)| *id == source_ltex_object_id)
                {
                    Some((_, weight)) => *weight += grid.sample_weight,
                    None => row
                        .entries
                        .push((source_ltex_object_id, 0.0 + grid.sample_weight)),
                }
            }
        }
        row.ends.push(row.entries.len());
    }
    row
}

#[allow(clippy::too_many_arguments)]
fn sample_global_blend_rows<R: Send>(
    btd: &mut BtdFile,
    min_cell_x: i32,
    min_cell_y: i32,
    cells_x: usize,
    cells_y: usize,
    alpha_lookup: &(impl SourceAlphaLookup + Sync),
    release_completed_alpha_rows: bool,
    map_row: impl Fn(usize, VertexWeightRow) -> R + Sync,
    mut fold_row: impl FnMut(usize, R),
) -> Result<u64, BtdError> {
    let width = cells_x * LAND_CELL_INTERVALS + 1;
    let height = cells_y * LAND_CELL_INTERVALS + 1;
    let header = btd.header();
    let is_starfield = header.is_starfield_layout;
    let (source_columns, count_x) = blend_sample_axis(
        min_cell_x,
        width,
        header.cell_min_x,
        header.cell_max_x,
        is_starfield,
    );
    let (source_rows, count_y) = blend_sample_axis(
        min_cell_y,
        height,
        header.cell_min_y,
        header.cell_max_y,
        is_starfield,
    );
    let grid = BlendSampleGrid {
        width,
        first_source_cell_x: source_columns[0][0].cell,
        last_source_cell_x: source_columns[width - 1][count_x - 1].cell,
        source_columns,
        count_x,
        source_rows,
        count_y,
        sample_weight: 1.0 / (count_x * count_y) as f32,
    };
    let mut loader = BlendRowLoader {
        loaded_rows: Vec::with_capacity(2),
        released_bytes: 0,
        first_loaded_row: None,
        release_completed_alpha_rows,
    };

    let mut band_start = 0;
    let mut band = loader.load_band(btd, &grid, 0, BLEND_BAND_ROWS.min(height))?;
    while !band.is_empty() {
        let next_start = band_start + band.len();
        let next_end = (next_start + BLEND_BAND_ROWS).min(height);
        let (next_band, mapped) = rayon::join(
            || loader.load_band(btd, &grid, next_start, next_end),
            || {
                band.par_iter()
                    .enumerate()
                    .map(|(offset, source_cell_rows)| {
                        let vertex_y = band_start + offset;
                        map_row(
                            vertex_y,
                            sample_vertex_row(&grid, alpha_lookup, vertex_y, source_cell_rows),
                        )
                    })
                    .collect::<Vec<_>>()
            },
        );
        for (offset, row) in mapped.into_iter().enumerate() {
            fold_row(band_start + offset, row);
        }
        band = next_band?;
        band_start = next_start;
    }
    Ok(loader.released_bytes)
}

/// Starfield's alpha-blend footprint width: the FO76 width of 4 would over-blur the coverage vote
/// by ~33% at Starfield's finer 0.78125m native sample spacing.
const SF_LAND_ALPHA_DOWNSAMPLE_WIDTH: i32 = 3;
const MAX_ALPHA_DOWNSAMPLE_WIDTH: usize = LAND_ALPHA_DOWNSAMPLE_WIDTH as usize;

/// Per-vertex alpha-sample footprint along one axis, plus how many of each array's `MAX_ALPHA_DOWNSAMPLE_WIDTH`
/// slots are valid (uniform across the axis: 4 for FO76 identity, 3 for Starfield).
fn blend_sample_axis(
    min_cell: i32,
    vertex_count: usize,
    header_min_cell: i32,
    header_max_cell: i32,
    is_starfield: bool,
) -> (
    Vec<[SourceSampleCoordinate; MAX_ALPHA_DOWNSAMPLE_WIDTH]>,
    usize,
) {
    let min_sample = header_min_cell * SOURCE_CELL_SAMPLES as i32;
    let max_sample = (header_max_cell + 1) * SOURCE_CELL_SAMPLES as i32 - 1;
    let width = if is_starfield {
        SF_LAND_ALPHA_DOWNSAMPLE_WIDTH
    } else {
        LAND_ALPHA_DOWNSAMPLE_WIDTH
    };
    let axis = (0..vertex_count)
        .map(|vertex| {
            let center = if is_starfield {
                // `header_min_cell` doubles as the Starfield `sf_frame` btd_cell_min anchor.
                let units = crate::sf_frame::fo4_land_vertex_units(min_cell, vertex);
                crate::sf_frame::fo4_units_to_btd_sample(units, header_min_cell).round() as i32
            } else {
                min_cell * SOURCE_CELL_SAMPLES as i32
                    + (SOURCE_CELL_SAMPLES / 2) as i32
                    + (vertex * 4) as i32
            };
            let mut coordinates = [SourceSampleCoordinate {
                cell: 0,
                local: 0,
                world: 0,
            }; MAX_ALPHA_DOWNSAMPLE_WIDTH];
            for offset in 0..width {
                let world = (center - width / 2 + offset).clamp(min_sample, max_sample);
                coordinates[offset as usize] = SourceSampleCoordinate {
                    cell: world.div_euclid(SOURCE_CELL_SAMPLES as i32),
                    local: world.rem_euclid(SOURCE_CELL_SAMPLES as i32) as usize,
                    world,
                };
            }
            coordinates
        })
        .collect();
    (axis, width as usize)
}

fn quadrant_base_source_ltex_object_ids(
    btd: &BtdFile,
    min_cell_x: i32,
    min_cell_y: i32,
    cells_x: usize,
    cells_y: usize,
) -> Result<(HashMap<QuadrantKey, u32>, u32), BtdError> {
    if btd.header().is_starfield_layout {
        return starfield_quadrant_base_source_ltex_object_ids(
            btd, min_cell_x, min_cell_y, cells_x, cells_y,
        );
    }
    let mut bases = HashMap::new();
    for cell_y_offset in 0..cells_y {
        for cell_x_offset in 0..cells_x {
            let cell_x = min_cell_x + cell_x_offset as i32;
            let cell_y = min_cell_y + cell_y_offset as i32;
            let set = btd.cell_texture_set(cell_x, cell_y)?;
            for (quadrant, quad) in set.quadrants.iter().enumerate() {
                let Some(texture_index) = quad.base else {
                    continue;
                };
                let Some(source_ltex_object_id) = btd
                    .land_texture_form_id(texture_index as usize)
                    .map(|form_id| form_id & 0x00FF_FFFF)
                else {
                    continue;
                };
                bases.insert((cell_x, cell_y, quadrant as u8), source_ltex_object_id);
            }
        }
    }
    Ok((bases, 0))
}

/// Starfield BTXT base: an FO4 quadrant overlaps up to 4 SF (cell, quadrant) fragments (per-axis spans from
/// `sf_frame::sf_quadrant_spans_for_fo4_quadrant`, crossed here). The base is the area-weighted majority; exact ties
/// go to the fragment containing the quadrant centre.
fn starfield_quadrant_base_source_ltex_object_ids(
    btd: &BtdFile,
    min_cell_x: i32,
    min_cell_y: i32,
    cells_x: usize,
    cells_y: usize,
) -> Result<(HashMap<QuadrantKey, u32>, u32), BtdError> {
    let header = btd.header();
    let (min_x, min_y, max_x, max_y) = (
        header.cell_min_x,
        header.cell_min_y,
        header.cell_max_x,
        header.cell_max_y,
    );
    let mut bases = HashMap::new();
    let mut split_count = 0u32;
    for cell_y_offset in 0..cells_y {
        for cell_x_offset in 0..cells_x {
            let cell_x = min_cell_x + cell_x_offset as i32;
            let cell_y = min_cell_y + cell_y_offset as i32;
            for quadrant in 0..4u8 {
                let qx = usize::from(quadrant & 1);
                let qy = usize::from((quadrant >> 1) & 1);
                let x_spans = crate::sf_frame::sf_quadrant_spans_for_fo4_quadrant(cell_x, qx);
                let y_spans = crate::sf_frame::sf_quadrant_spans_for_fo4_quadrant(cell_y, qy);

                let mut votes = HashMap::<u32, f64>::new();
                let mut combo_ids = HashMap::<(i32, i32, u8), Option<u32>>::new();
                for x_span in x_spans.iter().flatten() {
                    for y_span in y_spans.iter().flatten() {
                        // The FO4 window covering the BTD's SF extent can overshoot at the worldspace edge, so a span may name an SF cell
                        // just outside the file. Clamp to the in-range cell, as assemble_cell_texture_set does.
                        let sf_cell_x = x_span.sf_cell.clamp(min_x, max_x);
                        let sf_cell_y = y_span.sf_cell.clamp(min_y, max_y);
                        let area = x_span.meters * y_span.meters;
                        let sf_quadrant = (y_span.sf_quadrant_axis << 1) | x_span.sf_quadrant_axis;
                        let set = btd.cell_texture_set(sf_cell_x, sf_cell_y)?;
                        let id = set
                            .quadrants
                            .get(sf_quadrant as usize)
                            .and_then(|quad| quad.base)
                            .and_then(|texture_index| {
                                btd.land_texture_form_id(texture_index as usize)
                                    .map(|form_id| form_id & 0x00FF_FFFF)
                            });
                        combo_ids.insert((sf_cell_x, sf_cell_y, sf_quadrant), id);
                        if let Some(id) = id {
                            *votes.entry(id).or_insert(0.0) += area;
                        }
                    }
                }
                if votes.is_empty() {
                    continue;
                }

                let centre_x_units = crate::sf_frame::fo4_land_vertex_units(cell_x, qx * 16 + 8);
                let centre_y_units = crate::sf_frame::fo4_land_vertex_units(cell_y, qy * 16 + 8);
                let (centre_sf_cell_x, centre_half_x) =
                    crate::fo4_frame::sf_cell_and_half_for_units(centre_x_units);
                let (centre_sf_cell_y, centre_half_y) =
                    crate::fo4_frame::sf_cell_and_half_for_units(centre_y_units);
                let centre_combo = (
                    centre_sf_cell_x.clamp(min_x, max_x),
                    centre_sf_cell_y.clamp(min_y, max_y),
                    (centre_half_y << 1) | centre_half_x,
                );
                let centre_id = combo_ids.get(&centre_combo).copied().flatten();

                let mut ranked: Vec<(u32, f64)> = votes.into_iter().collect();
                ranked.sort_by(|left, right| {
                    right
                        .1
                        .partial_cmp(&left.1)
                        .unwrap()
                        .then_with(|| {
                            let left_is_centre = centre_id == Some(left.0);
                            let right_is_centre = centre_id == Some(right.0);
                            right_is_centre.cmp(&left_is_centre)
                        })
                        .then_with(|| left.0.cmp(&right.0))
                });
                let (winner_id, winner_area) = ranked[0];
                bases.insert((cell_x, cell_y, quadrant), winner_id);
                if ranked.len() > 1 && ranked[1].1 >= winner_area * 0.90 {
                    split_count += 1;
                }
            }
        }
    }
    Ok((bases, split_count))
}

fn source_sample_texture_object_id(
    source_cell: &SourceCellBlendData,
    alpha_lookup: &impl SourceAlphaLookup,
    source_x: SourceSampleCoordinate,
    source_y: SourceSampleCoordinate,
) -> Option<u32> {
    let quadrant = ((source_y.local / SOURCE_QUADRANT_SAMPLES) << 1)
        | (source_x.local / SOURCE_QUADRANT_SAMPLES);
    let quad = source_cell.quadrants.get(quadrant)?;
    let packed = source_cell.alphas[source_y.local * SOURCE_CELL_SAMPLES + source_x.local];
    let u = source_x.world - source_y.world;
    let v = source_x.world + source_y.world;
    for layer in (0..5usize).rev() {
        let value = ((packed >> (layer * 3)) & 0x7) as u8;
        if value == 0 {
            continue;
        }
        let Some(source_ltex_object_id) = quad.additional[layer] else {
            continue;
        };
        if !fo76_layer_alpha_passes(
            value,
            alpha_lookup.sample_alpha(source_ltex_object_id, u, v),
        ) {
            continue;
        }
        return Some(source_ltex_object_id);
    }

    quad.base
}

pub(crate) fn fo76_layer_alpha_passes(layer_value: u8, source_alpha: u8) -> bool {
    if layer_value == 0 {
        return false;
    }
    let threshold = f32::from(7 - layer_value.min(7)) * (255.5 / 7.0);
    f32::from(source_alpha) >= threshold
}

#[cfg(test)]
mod scratch_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn weights(entries: &[(u32, f32)]) -> HashMap<u32, f32> {
        entries.iter().copied().collect()
    }

    #[test]
    fn compact_vertices_match_hash_maps_with_less_memory() {
        {
            let originals = (0..=16)
                .map(|entry_count| {
                    let mut weights = HashMap::new();
                    for id in (1..=entry_count).rev() {
                        let weight = match id {
                            1 => 0.0,
                            2 => -1.0,
                            _ => id as f32 / 7.0,
                        };
                        weights.insert(0x110000 + id as u32, weight);
                    }
                    weights
                })
                .collect::<Vec<_>>();
            let expected_iterations = originals
                .iter()
                .map(|weights| {
                    weights
                        .iter()
                        .map(|(&id, &weight)| (id, weight))
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>();
            let expected_quantized = originals
                .iter()
                .map(legacy_quantize_vertex_weights_to_bytes)
                .collect::<Vec<_>>();

            let compact = CompactVertexWeights::from_hash_maps(originals);
            for index in 0..compact.len() {
                let actual = compact.get(index).unwrap();
                assert_eq!(actual, expected_iterations[index]);
                assert_eq!(
                    quantize_vertex_weights_to_bytes(actual),
                    expected_quantized[index]
                );
            }
        }
        {
            let vertex_count = 4096;
            let vertices = (0..vertex_count)
                .map(|position| weights(&[(position as u32, 1.0)]))
                .collect::<Vec<_>>();
            let legacy_header_bytes = vertices.len() * std::mem::size_of::<HashMap<u32, f32>>();

            let compact = CompactVertexWeights::from_hash_maps(vertices);
            let compact_capacity_bytes =
                compact.offset_capacity_bytes() + compact.entry_capacity_bytes();

            assert_eq!(compact.len(), vertex_count);
            assert_eq!(compact.entry_count(), vertex_count);
            assert!(
                compact_capacity_bytes < legacy_header_bytes,
                "compact={compact_capacity_bytes} legacy_headers={legacy_header_bytes}"
            );
        }
    }

    #[test]
    fn capacity_trim_keeps_strongest_edge_textures() {
        {
            let totals = (1..=10u32).map(|id| (id, 11 - id)).collect::<Vec<_>>();
            let edge_ids = totals.iter().map(|&(id, _)| id).collect::<Vec<_>>();
            let retained_edge_ids = edge_ids.iter().copied().collect::<HashSet<_>>();
            let retained =
                retained_quadrant_textures(&totals, &edge_ids, None, &retained_edge_ids).unwrap();

            assert_eq!(retained.source_ltex_object_ids.len(), MAX_TEXTURES_PER_QUADRANT);
            assert_eq!(retained.dropped_source_ltex_object_ids, (MAX_TEXTURES_PER_QUADRANT as u32 + 1..=10).collect::<Vec<_>>());
        }
        {
            let width = LAND_CELL_INTERVALS + 1;
            let height = LAND_CELL_INTERVALS + 1;
            let mut vertices = vec![HashMap::new(); width * height];
            let edge_count = MAX_TEXTURES_PER_QUADRANT as u32;
            for id in 1..=edge_count {
                vertices[id as usize] = weights(&[(id, 1.0)]);
            }
            vertices[8 * width + 8] = weights(&[(99, 1.0)]);
            let blend = GlobalLandscapeBlend::from_vertices(0, 0, 1, 1, vertices);

            let quad = blend.serialize_quadrant(0, 0, 0).unwrap().unwrap();
            assert!(quad.dropped_source_ltex_object_ids.contains(&99));
            for id in 1..=edge_count {
                assert!(
                    quad.base_source_ltex_object_id == id
                        || quad.alpha_source_ltex_object_ids.contains(&id)
                );
            }
        }
        {
            let width = LAND_CELL_INTERVALS + 1;
            let height = LAND_CELL_INTERVALS + 1;
            let mut vertices = vec![HashMap::new(); width * height];
            for id in 1..=11u32 {
                vertices[id as usize] = weights(&[(id, 1.0)]);
            }
            let blend = GlobalLandscapeBlend::from_vertices(0, 0, 1, 1, vertices);

            let quad = blend.serialize_quadrant(0, 0, 0).unwrap().unwrap();

            assert!(quad.dropped_source_ltex_object_ids.contains(&11));
            assert_eq!(
                quad.alpha_source_ltex_object_ids.len(),
                MAX_TEXTURES_PER_QUADRANT - 1
            );
            assert_eq!(
                quad.dropped_source_ltex_object_ids.len(),
                11 - MAX_TEXTURES_PER_QUADRANT
            );
        }
        {
            let width = LAND_CELL_INTERVALS + 1;
            let height = LAND_CELL_INTERVALS + 1;
            let mut vertices = vec![HashMap::new(); width * height];
            for id in 1..=MAX_TEXTURES_PER_QUADRANT as u32 {
                vertices[id as usize] = weights(&[(id, 1.0)]);
            }
            vertices[0] = weights(&[(1, 1.0), (11, 0.001)]);
            let blend = GlobalLandscapeBlend::from_vertices(0, 0, 1, 1, vertices);

            let quad = blend.serialize_quadrant(0, 0, 0).unwrap().unwrap();

            assert!(!quad.dropped_source_ltex_object_ids.contains(&11));
            assert!(
                quad.base_source_ltex_object_id != 11
                    && !quad.alpha_source_ltex_object_ids.contains(&11)
            );
        }
    }

    #[test]
    fn quadrant_alpha_layers_reconstruct_vertex_weights() {
        {
            let width = LAND_CELL_INTERVALS + 1;
            let height = LAND_CELL_INTERVALS + 1;
            let mut vertices = vec![HashMap::new(); width * height];
            vertices[0] = (1..=MAX_TEXTURES_PER_QUADRANT as u32).map(|id| (id, 1.0)).collect();
            let expected = quantize_vertex_weights_to_bytes(&vertices[0]);
            let blend = GlobalLandscapeBlend::from_vertices(0, 0, 1, 1, vertices);

            let quad = blend.serialize_quadrant(0, 0, 0).unwrap().unwrap();

            assert_eq!(quad.alpha_source_ltex_object_ids.len(), MAX_TEXTURES_PER_QUADRANT - 1);
            assert!(quad.alpha_vtxt.iter().all(|vtxt| !vtxt.is_empty()));
            assert!(quad.dropped_source_ltex_object_ids.is_empty());
            let actual = effective_bytes(&quad, 0);
            for (id, expected_byte) in expected {
                assert!(
                    actual
                        .get(&id)
                        .copied()
                        .unwrap_or(0)
                        .abs_diff(expected_byte)
                        <= 1,
                    "texture {id}: expected {expected_byte}, got {actual:?}"
                );
            }
        }
        {
            let width = LAND_CELL_INTERVALS + 1;
            let height = LAND_CELL_INTERVALS + 1;
            let mut vertices = vec![HashMap::new(); width * height];
            vertices[0] = weights(&[(1, 0.25), (2, 0.25), (3, 0.25), (4, 0.25)]);
            let expected = quantize_vertex_weights_to_bytes(&vertices[0]);
            let blend = GlobalLandscapeBlend::from_vertices(0, 0, 1, 1, vertices);

            let quad = blend.serialize_quadrant(0, 0, 0).unwrap().unwrap();
            let actual = effective_bytes(&quad, 0);
            for (id, expected_byte) in expected {
                assert!(
                    actual
                        .get(&id)
                        .copied()
                        .unwrap_or(0)
                        .abs_diff(expected_byte)
                        <= 1,
                    "texture {id}: expected {expected_byte}, got {actual:?}"
                );
            }

            let mut raw_alpha_sum = 0u16;
            for bytes in &quad.alpha_vtxt {
                if bytes.is_empty() {
                    continue;
                }
                let opacity = f32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
                raw_alpha_sum += (opacity * 255.0).round() as u16;
            }
            assert!(raw_alpha_sum > 255);
        }
    }

    #[test]
    fn shared_cell_edges_serialize_identical_weights() {
        {
            let width = 2 * LAND_CELL_INTERVALS + 1;
            let height = LAND_CELL_INTERVALS + 1;
            let mut vertices = vec![HashMap::new(); width * height];
            vertices[8 * width + LAND_CELL_INTERVALS] = weights(&[(0x111111, 0.25), (0x222222, 0.75)]);
            let blend = GlobalLandscapeBlend::from_vertices(0, 0, 2, 1, vertices);

            let left = blend
                .quadrant_vertex_weights(0, 0, 1, 8, LAND_QUADRANT_VERTICES - 1)
                .unwrap();
            let right = blend.quadrant_vertex_weights(1, 0, 0, 8, 0).unwrap();

            assert_eq!(left, right);
        }
        {
            let width = 2 * LAND_CELL_INTERVALS + 1;
            let height = LAND_CELL_INTERVALS + 1;
            let mut vertices = vec![HashMap::new(); width * height];
            for y in 0..LAND_QUADRANT_VERTICES {
                for x in LAND_QUADRANT_INTERVALS..=LAND_CELL_INTERVALS {
                    vertices[y * width + x] = weights(&[(0x111111, 1.0)]);
                }
                for x in LAND_CELL_INTERVALS..=LAND_CELL_INTERVALS + LAND_QUADRANT_INTERVALS {
                    vertices[y * width + x] = weights(&[(0x222222, 1.0)]);
                }
                vertices[y * width + LAND_CELL_INTERVALS] =
                    weights(&[(0x111111, 0.50), (0x222222, 0.50)]);
            }
            let blend = GlobalLandscapeBlend::from_vertices(0, 0, 2, 1, vertices);

            let left = blend.serialize_quadrant(0, 0, 1).unwrap().unwrap();
            let right = blend.serialize_quadrant(1, 0, 0).unwrap().unwrap();

            assert_eq!(left.base_source_ltex_object_id, 0x111111);
            assert_eq!(right.base_source_ltex_object_id, 0x222222);
            let left_position = 8 * LAND_QUADRANT_VERTICES + LAND_QUADRANT_VERTICES - 1;
            let right_position = 8 * LAND_QUADRANT_VERTICES;
            assert_eq!(
                effective_bytes(&left, left_position),
                effective_bytes(&right, right_position)
            );
        }
    }

    fn effective_bytes(quad: &QuadrantBlend, position: usize) -> HashMap<u32, u8> {
        let mut result = HashMap::<u32, f32>::from([(quad.base_source_ltex_object_id, 1.0)]);
        for (source_id, vtxt) in quad
            .alpha_source_ltex_object_ids
            .iter()
            .copied()
            .zip(quad.alpha_vtxt.iter())
        {
            let alpha = f32::from(vtxt_alpha_byte(vtxt, position)) / 255.0;
            if alpha <= 0.0 {
                continue;
            }
            for weight in result.values_mut() {
                *weight *= 1.0 - alpha;
            }
            result.insert(source_id, alpha);
        }
        result
            .into_iter()
            .filter_map(|(id, weight)| {
                let byte = (weight * 255.0).round().clamp(0.0, 255.0) as u8;
                (byte > 0).then_some((id, byte))
            })
            .collect()
    }

    fn vtxt_alpha_byte(vtxt: &[u8], position: usize) -> u8 {
        for chunk in vtxt.chunks_exact(8) {
            let pos = u16::from_le_bytes([chunk[0], chunk[1]]) as usize;
            if pos == position {
                let opacity = f32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
                return (opacity * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
        0
    }

    #[test]
    fn quadrant_base_is_the_dominant_used_texture() {
        {
            let width = LAND_CELL_INTERVALS + 1;
            let height = LAND_CELL_INTERVALS + 1;
            let mut vertices = vec![HashMap::new(); width * height];
            vertices[0] = weights(&[(0x111111, 0.20), (0x222222, 0.80)]);
            let blend = GlobalLandscapeBlend::from_vertices_with_bases(
                0,
                0,
                1,
                1,
                vertices,
                HashMap::from([((0, 0, 0), 0x111111)]),
            );

            let quad = blend.serialize_quadrant(0, 0, 0).unwrap().unwrap();

            assert_eq!(quad.base_source_ltex_object_id, 0x222222);
            assert!(quad.alpha_source_ltex_object_ids.contains(&0x111111));
        }
        {
            let width = LAND_CELL_INTERVALS + 1;
            let height = LAND_CELL_INTERVALS + 1;
            let mut vertices = vec![HashMap::new(); width * height];
            for id in 1..=MAX_TEXTURES_PER_QUADRANT as u32 {
                vertices[id as usize] = weights(&[(id, 1.0)]);
            }
            let blend = GlobalLandscapeBlend::from_vertices_with_bases(
                0,
                0,
                1,
                1,
                vertices,
                HashMap::from([((0, 0, 0), 99)]),
            );

            let quad = blend.serialize_quadrant(0, 0, 0).unwrap().unwrap();

            assert_ne!(quad.base_source_ltex_object_id, 99);
            assert!(!quad.alpha_source_ltex_object_ids.contains(&99));
            assert_eq!(
                1 + quad.alpha_source_ltex_object_ids.len(),
                MAX_TEXTURES_PER_QUADRANT
            );
            assert!(quad.dropped_source_ltex_object_ids.is_empty());
        }
    }

    #[test]
    fn capacity_trim_never_empties_a_single_texture_neighbor() {
        let width = LAND_CELL_INTERVALS + 1;
        let height = LAND_CELL_INTERVALS + 1;
        let mut vertices = vec![HashMap::new(); width * height];
        // Overfull BL quadrant: six strong single-quad edge textures...
        for id in 1..=MAX_TEXTURES_PER_QUADRANT as u32 {
            vertices[id as usize] = weights(&[(id, 1.0)]);
        }
        // ...plus a weak texture on the BL/BR shared edge that is the BR quadrant's ONLY texture.
        // Trimming it (the weakest component) emptied BR and panicked serialize_quadrant's base selection.
        vertices[8 * width + LAND_QUADRANT_INTERVALS] = weights(&[(99, 0.2)]);
        let blend = GlobalLandscapeBlend::from_vertices(0, 0, 1, 1, vertices);

        let bottom_left = blend.serialize_quadrant(0, 0, 0).unwrap().unwrap();
        let bottom_right = blend.serialize_quadrant(0, 0, 1).unwrap().unwrap();

        assert_eq!(bottom_right.base_source_ltex_object_id, 99);
        assert!(
            bottom_left.base_source_ltex_object_id == 99
                || bottom_left.alpha_source_ltex_object_ids.contains(&99)
        );
        assert!(1 + bottom_left.alpha_source_ltex_object_ids.len() <= MAX_TEXTURES_PER_QUADRANT);
    }

    #[test]
    fn capacity_trim_propagates_across_shared_quadrant_edge() {
        let width = LAND_CELL_INTERVALS + 1;
        let height = LAND_CELL_INTERVALS + 1;
        let mut vertices = vec![HashMap::new(); width * height];
        for id in 1..=MAX_TEXTURES_PER_QUADRANT as u32 {
            vertices[LAND_CELL_INTERVALS * width + id as usize] = weights(&[(id, 1.0)]);
        }
        vertices[LAND_QUADRANT_INTERVALS * width] = weights(&[(10, 1.0), (11, 0.10)]);
        let blend = GlobalLandscapeBlend::from_vertices(0, 0, 1, 1, vertices);

        let bottom_left = blend.serialize_quadrant(0, 0, 0).unwrap().unwrap();
        let top_left = blend.serialize_quadrant(0, 0, 2).unwrap().unwrap();
        let bottom_left_top_position = (LAND_QUADRANT_VERTICES - 1) * LAND_QUADRANT_VERTICES;
        let top_left_bottom_position = 0;

        assert!(bottom_left.dropped_source_ltex_object_ids.contains(&11));
        assert!(top_left.dropped_source_ltex_object_ids.contains(&11));
        assert_eq!(
            effective_bytes(&bottom_left, bottom_left_top_position),
            effective_bytes(&top_left, top_left_bottom_position)
        );
    }

    #[test]
    fn saturated_overlays_preserve_all_six_layers_and_edge_continuity() {
        {
            let width = LAND_CELL_INTERVALS + 1;
            let height = LAND_CELL_INTERVALS + 1;
            let mut vertices = vec![HashMap::new(); width * height];
            for position in 1..=5 {
                vertices[position] = weights(&[(1, 1.0)]);
            }
            for position in 6..=9 {
                vertices[position] = weights(&[(2, 1.0)]);
            }
            for position in 10..=12 {
                vertices[position] = weights(&[(3, 1.0)]);
            }
            for position in 13..=14 {
                vertices[position] = weights(&[(4, 1.0)]);
            }
            vertices[0] = weights(&[(5, 1.0)]);
            let blend = GlobalLandscapeBlend::from_vertices(0, 0, 1, 1, vertices);

            let quad = blend.serialize_quadrant(0, 0, 0).unwrap().unwrap();

            assert_eq!(quad.base_source_ltex_object_id, 1);
            assert_eq!(quad.alpha_source_ltex_object_ids, [2, 3, 4, 5]);
            assert!(quad.dropped_source_ltex_object_ids.is_empty());
            assert_eq!(vtxt_alpha_byte(&quad.alpha_vtxt[0], 6), 255);
            assert_eq!(vtxt_alpha_byte(&quad.alpha_vtxt[3], 0), 255);
            assert_eq!(effective_bytes(&quad, 0), HashMap::from([(5, 255)]));
        }
        {
            let width = LAND_CELL_INTERVALS + 1;
            let height = LAND_CELL_INTERVALS + 1;
            let mut vertices = vec![HashMap::new(); width * height];
            for x in 1..=5 {
                vertices[width + x] = weights(&[(1, 1.0)]);
            }
            for x in 6..=9 {
                vertices[width + x] = weights(&[(2, 1.0)]);
            }
            for x in 10..=12 {
                vertices[width + x] = weights(&[(3, 1.0)]);
            }
            for x in 13..=14 {
                vertices[width + x] = weights(&[(4, 1.0)]);
            }
            vertices[8 * width + LAND_QUADRANT_INTERVALS] = weights(&[(5, 1.0)]);
            for x in LAND_QUADRANT_INTERVALS + 1..=LAND_QUADRANT_INTERVALS + 5 {
                vertices[8 * width + x] = weights(&[(5, 1.0)]);
            }
            let blend = GlobalLandscapeBlend::from_vertices(0, 0, 1, 1, vertices);

            let left = blend.serialize_quadrant(0, 0, 0).unwrap().unwrap();
            let right = blend.serialize_quadrant(0, 0, 1).unwrap().unwrap();
            let left_edge_position = 8 * LAND_QUADRANT_VERTICES + LAND_QUADRANT_INTERVALS;
            let right_edge_position = 8 * LAND_QUADRANT_VERTICES;

            assert_eq!(left.base_source_ltex_object_id, 1);
            assert_eq!(left.alpha_source_ltex_object_ids, [5, 2, 3, 4]);
            assert_eq!(
                vtxt_alpha_byte(&left.alpha_vtxt[0], left_edge_position),
                255
            );
            assert_eq!(
                effective_bytes(&left, left_edge_position),
                effective_bytes(&right, right_edge_position)
            );
        }
    }

}
