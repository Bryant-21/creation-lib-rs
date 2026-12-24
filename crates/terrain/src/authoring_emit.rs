use crate::btd::{BtdFile, BtdHeader, BtdTileCacheStats, CellTextureSet};
#[cfg(test)]
use crate::btd::QuadrantTextureSet;
use crate::diagnostics::{CellDiagnostic, TerrainDiagnostics};
use crate::global_blend::{
    GlobalLandscapeBlend, LAND_QUADRANT_VERTICES, SourceAlphaLookup,
    collect_required_source_ltex_object_ids_profiled, fo76_layer_alpha_passes,
};
use crate::height_resample::{
    AxisTap, LANCZOS2_REACH, LANCZOS2_TAPS, build_axis_taps, clamp_offset_index, lanczos2_kernel,
};
use crate::land_encode::{encode_vhgt, generate_vnml};
use crate::texture_bridge::{ConvertedTerrainGrass, ConvertedTerrainTexture, TextureManifest};
#[cfg(test)]
use crate::texture_layers::{decode_alpha_layers, map_cell_layers};
use rayon::prelude::*;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};
use thiserror::Error;

const CELL_SOURCE_SAMPLES: usize = 128;
const LAND_CELL_VERTICES: usize = 33;
const LAND_CELL_INTERVALS: usize = 32;
#[cfg(test)]
const CELL_SOURCE_QUADRANT_SAMPLES: usize = 64;
#[cfg(test)]
const MIN_GROUND_COVER_LAYER_COVERAGE: f32 = 0.2;
// Trace alpha under ~5/255 average masked contribution barely shows, so it does not select the GCVR-backed LTEX.
#[cfg(test)]
const MIN_GROUND_COVER_ALPHA_VISUAL_WEIGHT: f32 = 5.0 / 255.0;
const FO4_CELL_SIZE: f32 = 4096.0;
const VHGT_HEIGHT_STEP: f32 = 8.0;
// FO4 CK rewrites LAND with -128 VHGT deltas as corrupt height data.
const VHGT_MIN_DELTA_STEP: f32 = -127.0;
const VHGT_MAX_DELTA_STEP: f32 = 127.0;
const LAND_FLAG_HAS_VERTEX_NORMALS_HEIGHT_MAP: u32 = 0x01;
const LAND_FLAG_HAS_VERTEX_COLORS: u32 = 0x02;
const LAND_FLAG_HAS_LAYERS: u32 = 0x04;
const LAND_FLAG_UNKNOWN_4: u32 = 0x08;
const LAND_FLAG_AUTO_CALC_NORMALS: u32 = 0x10;
const FO76_VCLR_NEUTRAL_SRGB_BYTE: f32 = 187.67568;
const FO4_DEFAULT_WATER_OBJECT_ID: u32 = 0x0C8633;
const SOURCE_TEXTURE_ALPHA_CACHE_MAX_BYTES: usize = 256 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum AuthoringEmitError {
    #[error("{0}")]
    Message(String),
    #[error("BTD read failed: {0}")]
    Btd(#[from] crate::btd::BtdError),
    #[error("heightmap export failed: {0}")]
    Heightmap(#[from] crate::heightmap_dds::HeightmapDdsError),
    #[error("file operation failed: {0}")]
    Io(#[from] io::Error),
    #[error("JSON serialization failed: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone, Deserialize)]
pub struct ConvertOptions {
    pub btd_path: String,
    pub output_authoring_dir: String,
    pub plugin_name: String,
    pub worldspace_editor_id: String,
    pub source_min_x: i32,
    pub source_min_y: i32,
    pub source_max_x: i32,
    pub source_max_y: i32,
    #[serde(
        default = "default_first_form_id",
        deserialize_with = "deserialize_u32_or_default"
    )]
    pub first_form_id: u32,
    #[serde(default, deserialize_with = "deserialize_u32_or_zero")]
    pub world_form_id: u32,
    #[serde(default, deserialize_with = "deserialize_u32_or_zero")]
    pub first_cell_form_id: u32,
    pub resample_mode: String,
    #[serde(default, deserialize_with = "deserialize_string_or_default")]
    pub debug_output_dir: String,
    #[serde(default, deserialize_with = "deserialize_string_or_default")]
    pub texture_manifest_path: String,
    #[serde(default, deserialize_with = "deserialize_string_or_default")]
    pub water_manifest_path: String,
    pub emit_textures: bool,
    #[serde(default)]
    pub export_heightmap: bool,
    #[serde(default)]
    pub debug_flat_land: bool,
    #[serde(default)]
    pub preserve_source_ids: bool,
    #[serde(default)]
    pub reserved_object_ids: Vec<u32>,
    #[serde(default, deserialize_with = "deserialize_string_or_default")]
    pub source_worldspace_authoring_dir: String,
    #[serde(default, deserialize_with = "deserialize_string_or_default")]
    pub source_worldspace_terrain_ids_json: String,
    #[serde(default, deserialize_with = "deserialize_string_or_default")]
    pub heightmap_output_path: String,
    /// When non-empty, emit a `.btd4` dense terrain sidecar at this path (read by the B21_BTD plugin).
    #[serde(default, deserialize_with = "deserialize_string_or_default")]
    pub btd4_output_path: String,
    /// Unused; kept for compatibility.
    #[serde(default)]
    pub conversion_workers: Option<usize>,
    /// Ignored: LAND BTXT/ATXT always use the plain base LTEX; ground cover reaches the native scatter through the `.btd4` GCVR channel.
    #[serde(default)]
    pub land_skip_ground_cover_variants: bool,
    /// Unused; kept for compatibility.
    #[serde(default)]
    pub reuse_existing_textures: bool,
    /// `(top, floor)` of the converter id window: fresh ids go top-down from `top`, never below `floor`.
    /// `None` (standalone tools) allocates past the highest reserved id.
    #[serde(default)]
    pub fresh_id_window: Option<(u32, u32)>,
    #[serde(skip)]
    pub keyed_ids: Option<KeyedIds>,
}

/// Returns the id the registry holds for the stable key (`kind`, `identity`), else `fresh()`.
/// `taken` says which ids the terrain cannot hand out.
pub trait KeyedIdResolver: Send + Sync {
    fn resolve(&self, kind: &str, identity: &str, taken: &dyn Fn(u32) -> bool, fresh: &mut dyn FnMut() -> Option<u32>) -> Result<u32, String>;
}

#[derive(Clone)]
pub struct KeyedIds(pub Arc<dyn KeyedIdResolver>);

impl std::fmt::Debug for KeyedIds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("KeyedIds")
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ConvertReport {
    pub status: String,
    pub cells_written: u32,
    pub worldspace_editor_id: String,
    pub authoring_dir: String,
    pub diagnostics_path: String,
    pub required_ltex_form_ids: Vec<String>,
    pub height_rms_error: f32,
    pub height_max_error: f32,
    pub vhgt_delta_clamp_underflows: u32,
    pub vhgt_delta_clamp_overflows: u32,
    pub dropped_texture_layers: u32,
    #[serde(default)]
    pub ground_cover_layers: u32,
    #[serde(default)]
    pub no_ground_cover_layers: u32,
    #[serde(default)]
    pub grass_ltex_variants: u32,
    pub converted_texture_count: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub btd4_output_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub btd4_verify_path: Option<String>,
    /// Layers in the `.btd4` LAYR table beyond those the LAND's per-quadrant texture stack kept.
    #[serde(default)]
    pub layers_recovered: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heightmap_output_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heightmap_preview_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heightmap_stats_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heightmap_cell_0_0_output_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heightmap_cell_0_0_preview_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heightmap_cell_0_0_stats_path: Option<String>,
    /// Starfield only: FO4 quadrants whose BTXT-base area vote had a runner-up within 10% of the winner.
    #[serde(default)]
    pub quadrant_base_split: u32,
    #[serde(default)]
    pub operation_counts: BTreeMap<String, u64>,
    pub timings: Vec<TimingEntry>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TimingEntry {
    pub name: String,
    pub elapsed_seconds: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AuthoringRecordPayload {
    pub signature: String,
    pub relative_path: String,
    pub yaml: String,
}

#[derive(Debug, Clone)]
pub struct AuthoringRecordValuePayload {
    pub signature: String,
    pub relative_path: String,
    pub value: serde_json::Value,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct CollectedAuthoringOutput {
    pub plugin_yaml: String,
    pub records: Vec<AuthoringRecordPayload>,
}

#[derive(Debug, Clone, Copy)]
pub enum TerrainRecordOutput {
    WriteAuthoringFiles,
    CollectOnly,
    ReportOnly,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConvertOutput {
    pub report: ConvertReport,
    pub authoring: CollectedAuthoringOutput,
}

struct AuthoringOutput<'a> {
    output_dir: PathBuf,
    write_files: bool,
    collect_records: bool,
    record_sink:
        Option<&'a mut dyn FnMut(AuthoringRecordPayload) -> Result<(), AuthoringEmitError>>,
    record_value_sink:
        Option<&'a mut dyn FnMut(AuthoringRecordValuePayload) -> Result<(), AuthoringEmitError>>,
    plugin_yaml: String,
    records: Vec<AuthoringRecordPayload>,
    record_sink_elapsed: Duration,
    record_sink_payload_count: u64,
    record_sink_yaml_bytes: u64,
    structured_cell_payload_count: u64,
}

impl<'a> AuthoringOutput<'a> {
    fn write_files(output_dir: PathBuf) -> Self {
        Self {
            output_dir,
            write_files: true,
            collect_records: true,
            record_sink: None,
            record_value_sink: None,
            plugin_yaml: String::new(),
            records: Vec::new(),
            record_sink_elapsed: Duration::ZERO,
            record_sink_payload_count: 0,
            record_sink_yaml_bytes: 0,
            structured_cell_payload_count: 0,
        }
    }

    fn collect_only(output_dir: PathBuf) -> Self {
        Self {
            output_dir,
            write_files: false,
            collect_records: true,
            record_sink: None,
            record_value_sink: None,
            plugin_yaml: String::new(),
            records: Vec::new(),
            record_sink_elapsed: Duration::ZERO,
            record_sink_payload_count: 0,
            record_sink_yaml_bytes: 0,
            structured_cell_payload_count: 0,
        }
    }

    fn stream_records(
        output_dir: PathBuf,
        record_sink: &'a mut dyn FnMut(AuthoringRecordPayload) -> Result<(), AuthoringEmitError>,
    ) -> Self {
        Self {
            output_dir,
            write_files: false,
            collect_records: false,
            record_sink: Some(record_sink),
            record_value_sink: None,
            plugin_yaml: String::new(),
            records: Vec::new(),
            record_sink_elapsed: Duration::ZERO,
            record_sink_payload_count: 0,
            record_sink_yaml_bytes: 0,
            structured_cell_payload_count: 0,
        }
    }

    fn stream_records_with_structured_cells(
        output_dir: PathBuf,
        record_sink: &'a mut dyn FnMut(AuthoringRecordPayload) -> Result<(), AuthoringEmitError>,
        record_value_sink: &'a mut dyn FnMut(
            AuthoringRecordValuePayload,
        ) -> Result<(), AuthoringEmitError>,
    ) -> Self {
        Self {
            output_dir,
            write_files: false,
            collect_records: false,
            record_sink: Some(record_sink),
            record_value_sink: Some(record_value_sink),
            plugin_yaml: String::new(),
            records: Vec::new(),
            record_sink_elapsed: Duration::ZERO,
            record_sink_payload_count: 0,
            record_sink_yaml_bytes: 0,
            structured_cell_payload_count: 0,
        }
    }

    fn report_only(output_dir: PathBuf) -> Self {
        Self {
            output_dir,
            write_files: false,
            collect_records: false,
            record_sink: None,
            record_value_sink: None,
            plugin_yaml: String::new(),
            records: Vec::new(),
            record_sink_elapsed: Duration::ZERO,
            record_sink_payload_count: 0,
            record_sink_yaml_bytes: 0,
            structured_cell_payload_count: 0,
        }
    }

    fn write_plugin_yaml(&mut self, yaml: String) -> Result<(), AuthoringEmitError> {
        if self.write_files {
            fs::create_dir_all(&self.output_dir)?;
            fs::write(self.output_dir.join("plugin.yaml"), &yaml)?;
        }
        if self.collect_records {
            self.plugin_yaml = yaml;
        }
        Ok(())
    }

    fn write_record_yaml(
        &mut self,
        signature: &str,
        relative_path: PathBuf,
        yaml: String,
    ) -> Result<(), AuthoringEmitError> {
        if self.write_files {
            let path = self.output_dir.join(&relative_path);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(path, &yaml)?;
        }
        if self.collect_records || self.record_sink.is_some() {
            let payload = AuthoringRecordPayload {
                signature: signature.to_owned(),
                relative_path: relative_path.display().to_string().replace('\\', "/"),
                yaml,
            };
            if self.collect_records {
                self.records.push(payload.clone());
            }
            if let Some(record_sink) = self.record_sink.as_mut() {
                self.record_sink_payload_count = self.record_sink_payload_count.saturating_add(1);
                self.record_sink_yaml_bytes = self
                    .record_sink_yaml_bytes
                    .saturating_add(payload.yaml.len() as u64);
                let sink_started = Instant::now();
                let result = record_sink(payload);
                self.record_sink_elapsed += sink_started.elapsed();
                result?;
            }
        }
        Ok(())
    }

    fn write_record_value(
        &mut self,
        signature: &str,
        relative_path: PathBuf,
        value: serde_json::Value,
    ) -> Result<(), AuthoringEmitError> {
        let Some(record_value_sink) = self.record_value_sink.as_mut() else {
            return Err(AuthoringEmitError::Message(
                "structured terrain record sink is not configured".to_owned(),
            ));
        };
        self.record_sink_payload_count = self.record_sink_payload_count.saturating_add(1);
        self.structured_cell_payload_count = self.structured_cell_payload_count.saturating_add(1);
        let sink_started = Instant::now();
        let result = record_value_sink(AuthoringRecordValuePayload {
            signature: signature.to_owned(),
            relative_path: relative_path.display().to_string().replace('\\', "/"),
            value,
        });
        self.record_sink_elapsed += sink_started.elapsed();
        result
    }

    fn uses_structured_cell_sink(&self) -> bool {
        self.record_value_sink.is_some()
    }

    fn record_sink_profile(&self) -> (Duration, u64, u64, u64) {
        (
            self.record_sink_elapsed,
            self.record_sink_payload_count,
            self.record_sink_yaml_bytes,
            self.structured_cell_payload_count,
        )
    }

    fn finish(self) -> CollectedAuthoringOutput {
        CollectedAuthoringOutput {
            plugin_yaml: self.plugin_yaml,
            records: self.records,
        }
    }
}

#[derive(Debug, Default)]
struct PreservedTerrainIds {
    world_form_id: Option<u32>,
    world_editor_id: Option<String>,
    cells: HashMap<(i32, i32), PreservedCellIds>,
    used_object_ids: HashSet<u32>,
}

#[derive(Debug, Deserialize)]
struct SourceWorldspaceTerrainIdsPayload {
    world_form_id: Option<u32>,
    world_editor_id: Option<String>,
    #[serde(default)]
    cells: Vec<SourceWorldspaceTerrainCellIds>,
}

#[derive(Debug, Deserialize)]
struct SourceWorldspaceTerrainCellIds {
    x: i32,
    y: i32,
    cell_form_id: u32,
    #[serde(default)]
    cell_editor_id: String,
    land_form_id: Option<u32>,
}

#[derive(Debug, Default, Clone)]
struct PreservedCellIds {
    cell_form_id: Option<u32>,
    cell_editor_id: Option<String>,
    land_form_id: Option<u32>,
}

#[derive(Debug)]
struct TerrainIdPlan {
    world_form_id: u32,
    world_editor_id: Option<String>,
    preserved_cells: HashMap<(i32, i32), PreservedCellIds>,
    source_backed: bool,
    next_object_id_after_terrain: u32,
}

impl TerrainIdPlan {
    fn world_editor_id(&self, options: &ConvertOptions) -> String {
        self.world_editor_id
            .clone()
            .unwrap_or_else(|| options.worldspace_editor_id.clone())
    }

    fn cell_form_id(&self, options: &ConvertOptions, cell_x: i32, cell_y: i32, index: u32) -> u32 {
        self.preserved_cells
            .get(&(cell_x, cell_y))
            .and_then(|cell| cell.cell_form_id)
            .unwrap_or_else(|| cell_form_id(options, index))
    }

    fn cell_editor_id(&self, options: &ConvertOptions, cell_x: i32, cell_y: i32) -> Option<String> {
        if let Some(editor_id) = self
            .preserved_cells
            .get(&(cell_x, cell_y))
            .and_then(|cell| cell.cell_editor_id.clone())
        {
            return Some(editor_id);
        }
        if self.source_backed {
            return None;
        }
        let world_editor_id = self.world_editor_id(options);
        Some(cell_editor_id(&world_editor_id, cell_x, cell_y))
    }

    fn land_form_id(&self, options: &ConvertOptions, cell_x: i32, cell_y: i32, index: u32) -> u32 {
        self.preserved_cells
            .get(&(cell_x, cell_y))
            .and_then(|cell| cell.land_form_id)
            .unwrap_or_else(|| land_form_id(options, index))
    }
}

#[derive(Debug, Serialize)]
struct DiagnosticsReport {
    diagnostics: TerrainDiagnostics,
    btd_path: String,
    source_min_x: i32,
    source_min_y: i32,
    source_max_x: i32,
    source_max_y: i32,
    cells_written: u32,
    resample_mode: String,
    emit_textures: bool,
    texture_manifest_path: String,
    water_manifest_path: String,
    export_heightmap: bool,
    heightmap_output_path: Option<String>,
    heightmap_preview_path: Option<String>,
    heightmap_stats_path: Option<String>,
    heightmap_cell_0_0_output_path: Option<String>,
    heightmap_cell_0_0_preview_path: Option<String>,
    heightmap_cell_0_0_stats_path: Option<String>,
    operation_counts: BTreeMap<String, u64>,
    timings: Vec<TimingEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct RequiredTextureUsage {
    pub ltex_form_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ground_cover_form_key: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RequiredTextureUsageProfile {
    pub usages: Vec<RequiredTextureUsage>,
    // The BTD4-off set: only these may become LTEX/TXST/GRAS records. `usages` adds the raw .btd4
    // source bank, which is delivered as textures only.
    pub record_usages: Vec<RequiredTextureUsage>,
    pub timings: Vec<TimingEntry>,
    pub operation_counts: BTreeMap<String, u64>,
}

pub struct PreparedTerrainSource {
    btd: BtdFile,
    lanczos_heights: Option<TargetHeightGrid>,
    btd_path: String,
    source_min_x: i32,
    source_min_y: i32,
    source_max_x: i32,
    source_max_y: i32,
}

pub struct PreparedTerrainTextureScan {
    pub profile: RequiredTextureUsageProfile,
    pub source: PreparedTerrainSource,
}

#[derive(Debug, Clone)]
struct EmittedTexture {
    converted: ConvertedTerrainTexture,
    txst_object_id: u32,
    ltex_object_id: u32,
    grass_object_ids: Vec<u32>,
}

struct LandTextureFields {
    fields: Vec<LandTextureField>,
    layer_count: u32,
    ground_cover_layer_count: u32,
    no_ground_cover_layer_count: u32,
    // Authoritative v3 palette: four repetitions of [base, alpha0..alpha6].
    // Native LAND keeps a separate four-material fallback.
    btd4_layer_object_ids: Vec<Option<u32>>,
    btd4_source_layer_object_ids: Vec<Option<u32>>,
}

enum LandTextureField {
    Layer {
        signature: &'static str,
        texture_object_id: u32,
        plugin_name: String,
        quadrant: u8,
        layer: i16,
    },
    AlphaLayerData {
        raw_hex: String,
    },
}

impl LandTextureField {
    fn yaml(&self) -> String {
        match self {
            Self::Layer {
                signature,
                texture_object_id,
                plugin_name,
                quadrant,
                layer,
            } => land_texture_layer_field(
                signature,
                *texture_object_id,
                plugin_name,
                *quadrant,
                *layer,
            ),
            Self::AlphaLayerData { raw_hex } => {
                format!("    - AlphaLayerData:\n        raw_hex: \"{raw_hex}\"\n")
            }
        }
    }

    fn value(&self) -> serde_json::Value {
        match self {
            Self::Layer {
                signature,
                texture_object_id,
                plugin_name,
                quadrant,
                layer,
            } => {
                let unknown_byte_3 = if *signature == "BTXT" { 2 } else { 0 };
                let mut field = serde_json::Map::new();
                field.insert(
                    (*signature).to_owned(),
                    serde_json::json!({
                        "Texture": {
                            "reference": {
                                "plugin": plugin_name,
                                "object_id": form_id_hex(*texture_object_id),
                            }
                        },
                        "Quadrant": quadrant,
                        "UnknownByte3": unknown_byte_3,
                        "Layer": layer,
                    }),
                );
                serde_json::Value::Object(field)
            }
            Self::AlphaLayerData { raw_hex } => serde_json::json!({
                "AlphaLayerData": { "raw_hex": raw_hex }
            }),
        }
    }
}

#[derive(Default)]
struct TextureAlphaMasks {
    by_source_ltex_object_id: HashMap<u32, TextureAlphaMask>,
}

#[derive(Clone)]
struct TextureAlphaMask {
    width: usize,
    height: usize,
    alpha: Arc<[u8]>,
}

impl TextureAlphaMask {
    fn sample(&self, u: i32, v: i32) -> u8 {
        let x = u.rem_euclid(self.width as i32) as usize;
        let y = v.rem_euclid(self.height as i32) as usize;
        self.alpha[y * self.width + x]
    }
}

impl SourceAlphaLookup for TextureAlphaMasks {
    fn sample_alpha(&self, source_ltex_object_id: u32, u: i32, v: i32) -> u8 {
        self.by_source_ltex_object_id
            .get(&source_ltex_object_id)
            .map(|mask| mask.sample(u, v))
            .unwrap_or(u8::MAX)
    }
}

struct CachedTextureAlphaMask {
    file_len: u64,
    modified: Option<SystemTime>,
    last_used: u64,
    mask: TextureAlphaMask,
}

#[derive(Default)]
struct TextureAlphaMaskCache {
    entries: HashMap<PathBuf, CachedTextureAlphaMask>,
    bytes: usize,
    tick: u64,
}

impl TextureAlphaMaskCache {
    fn get(
        &mut self,
        path: &Path,
        file_len: u64,
        modified: Option<SystemTime>,
    ) -> Option<TextureAlphaMask> {
        self.tick = self.tick.wrapping_add(1);
        let entry = self.entries.get_mut(path)?;
        if entry.file_len != file_len || entry.modified != modified {
            return None;
        }
        entry.last_used = self.tick;
        Some(entry.mask.clone())
    }

    fn insert(
        &mut self,
        path: PathBuf,
        file_len: u64,
        modified: Option<SystemTime>,
        mask: TextureAlphaMask,
    ) {
        let mask_bytes = mask.alpha.len();
        if mask_bytes > SOURCE_TEXTURE_ALPHA_CACHE_MAX_BYTES {
            return;
        }
        if let Some(previous) = self.entries.remove(&path) {
            self.bytes = self.bytes.saturating_sub(previous.mask.alpha.len());
        }
        while self.bytes + mask_bytes > SOURCE_TEXTURE_ALPHA_CACHE_MAX_BYTES {
            let Some(oldest_path) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(path, _)| path.clone())
            else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest_path) {
                self.bytes = self.bytes.saturating_sub(removed.mask.alpha.len());
            }
        }
        self.tick = self.tick.wrapping_add(1);
        self.bytes += mask_bytes;
        self.entries.insert(
            path,
            CachedTextureAlphaMask {
                file_len,
                modified,
                last_used: self.tick,
                mask,
            },
        );
    }
}

static SOURCE_TEXTURE_ALPHA_CACHE: OnceLock<Mutex<TextureAlphaMaskCache>> = OnceLock::new();

#[derive(Debug, Clone, Deserialize)]
struct WaterManifest {
    #[serde(default = "default_water_object_id")]
    default_water_object_id: u32,
    #[serde(default)]
    cells: Vec<WaterManifestCell>,
}

#[derive(Debug, Clone, Deserialize)]
struct WaterManifestCell {
    x: i32,
    y: i32,
    height: f32,
    #[serde(default)]
    water_object_id: Option<u32>,
}

#[derive(Debug, Clone, Copy)]
struct WaterCell {
    height: f32,
    water_object_id: u32,
}

#[derive(Debug, Clone, Copy)]
enum ResampleMode {
    Sample4,
    Weighted,
    Feature,
    Lanczos,
}

#[derive(Debug, Clone)]
struct TargetHeightGrid {
    width: usize,
    height: usize,
    values: Vec<f32>,
}

impl TargetHeightGrid {
    fn get(&self, x: usize, y: usize) -> f32 {
        self.values[y * self.width + x]
    }
}

#[derive(Debug, Clone)]
struct HeightmapExportPaths {
    output_path: String,
    preview_path: String,
    stats_path: String,
}

#[derive(Debug, Clone, Copy, Default)]
struct VhgtDeltaClampStats {
    underflows: u32,
    overflows: u32,
}

impl VhgtDeltaClampStats {
    fn add(self, other: Self) -> Self {
        Self {
            underflows: self.underflows.saturating_add(other.underflows),
            overflows: self.overflows.saturating_add(other.overflows),
        }
    }
}

/// World frame of a BTD's source data, chosen once per header. FO76 identity: BTD == FO4 world,
/// half-cell shifted. Starfield: 100m SF cells converted via `sf_frame`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceFrame {
    Fo76Identity,
    Starfield,
}

impl SourceFrame {
    fn for_header(h: &BtdHeader) -> Self {
        if h.is_starfield_layout {
            Self::Starfield
        } else {
            Self::Fo76Identity
        }
    }
}

struct SourceCellCache {
    cells: HashMap<(i32, i32), Vec<f32>>,
    // Raw u16 samples: the .btd4 HGTS must be lossless, so it cannot be inverted from the f32 `cells`.
    raw_cells: HashMap<(i32, i32), Vec<u16>>,
    height_min: f32,
    height_scale: f32,
    source_min_x: i32,
    source_min_y: i32,
    source_width: usize,
    source_height: usize,
    frame: SourceFrame,
    // Starfield only: the BTD's own SF cell-min anchor and the FO4 window's first cell, which re-derive
    // `sf_frame` positions for resample modes that skip `axis_taps_*`.
    btd_cell_min_x: i32,
    btd_cell_min_y: i32,
    target_cell_min_x: i32,
    target_cell_min_y: i32,
    axis_taps_x: Option<Vec<AxisTap>>,
    axis_taps_y: Option<Vec<AxisTap>>,
}

impl SourceCellCache {
    fn new(
        header: &BtdHeader,
        options: &ConvertOptions,
        cells_x: usize,
        cells_y: usize,
        frame: SourceFrame,
    ) -> Result<Self, AuthoringEmitError> {
        match frame {
            SourceFrame::Fo76Identity => Self::new_fo76_identity(header, options, cells_x, cells_y),
            SourceFrame::Starfield => Self::new_starfield(header, options, cells_x, cells_y),
        }
    }

    fn new_fo76_identity(
        header: &BtdHeader,
        options: &ConvertOptions,
        cells_x: usize,
        cells_y: usize,
    ) -> Result<Self, AuthoringEmitError> {
        // Extra source cell per axis when the BTD extends past the range: the +HALF_CELL_SAMPLES shift reads into it.
        let extra_x = usize::from(options.source_max_x < header.cell_max_x);
        let extra_y = usize::from(options.source_max_y < header.cell_max_y);
        let source_width = cells_x
            .checked_add(extra_x)
            .and_then(|c| c.checked_mul(CELL_SOURCE_SAMPLES))
            .ok_or_else(|| AuthoringEmitError::Message("source grid width overflow".to_string()))?;
        let source_height = cells_y
            .checked_add(extra_y)
            .and_then(|c| c.checked_mul(CELL_SOURCE_SAMPLES))
            .ok_or_else(|| {
                AuthoringEmitError::Message("source grid height overflow".to_string())
            })?;
        Ok(Self {
            cells: HashMap::new(),
            raw_cells: HashMap::new(),
            height_min: header.world_height_min,
            height_scale: (header.world_height_max - header.world_height_min) / u16::MAX as f32,
            source_min_x: options.source_min_x,
            source_min_y: options.source_min_y,
            source_width,
            source_height,
            frame: SourceFrame::Fo76Identity,
            btd_cell_min_x: header.cell_min_x,
            btd_cell_min_y: header.cell_min_y,
            target_cell_min_x: options.source_min_x,
            target_cell_min_y: options.source_min_y,
            axis_taps_x: None,
            axis_taps_y: None,
        })
    }

    fn new_starfield(
        header: &BtdHeader,
        options: &ConvertOptions,
        cells_x: usize,
        cells_y: usize,
    ) -> Result<Self, AuthoringEmitError> {
        // Bounds are the BTD's real SF-cell extent, not the FO4 window.
        let source_width = header
            .cells_x
            .checked_mul(CELL_SOURCE_SAMPLES)
            .ok_or_else(|| AuthoringEmitError::Message("source grid width overflow".to_string()))?;
        let source_height = header
            .cells_y
            .checked_mul(CELL_SOURCE_SAMPLES)
            .ok_or_else(|| {
                AuthoringEmitError::Message("source grid height overflow".to_string())
            })?;
        let vertex_count_x = cells_x
            .checked_mul(LAND_CELL_INTERVALS)
            .and_then(|v| v.checked_add(1))
            .ok_or_else(|| AuthoringEmitError::Message("target grid width overflow".to_string()))?;
        let vertex_count_y = cells_y
            .checked_mul(LAND_CELL_INTERVALS)
            .and_then(|v| v.checked_add(1))
            .ok_or_else(|| {
                AuthoringEmitError::Message("target grid height overflow".to_string())
            })?;
        let axis_taps_x = build_axis_taps(
            vertex_count_x,
            options.source_min_x,
            header.cell_min_x,
            crate::sf_frame::SF_SAMPLES_PER_FO4_INTERVAL,
        );
        let axis_taps_y = build_axis_taps(
            vertex_count_y,
            options.source_min_y,
            header.cell_min_y,
            crate::sf_frame::SF_SAMPLES_PER_FO4_INTERVAL,
        );
        Ok(Self {
            cells: HashMap::new(),
            raw_cells: HashMap::new(),
            // Starfield header floats are meters; this is the only conversion to FO4 units.
            height_min: crate::sf_frame::meters_to_fo4_units(header.world_height_min as f64) as f32,
            height_scale: crate::sf_frame::meters_to_fo4_units(
                ((header.world_height_max - header.world_height_min) / u16::MAX as f32) as f64,
            ) as f32,
            source_min_x: header.cell_min_x,
            source_min_y: header.cell_min_y,
            source_width,
            source_height,
            frame: SourceFrame::Starfield,
            btd_cell_min_x: header.cell_min_x,
            btd_cell_min_y: header.cell_min_y,
            target_cell_min_x: options.source_min_x,
            target_cell_min_y: options.source_min_y,
            axis_taps_x: Some(axis_taps_x.taps),
            axis_taps_y: Some(axis_taps_y.taps),
        })
    }

    /// Fractional BTD sample position (relative to `btd_cell_min_x`) for resample modes that need a fractional center.
    fn starfield_center_x(&self, target_x: usize) -> f64 {
        let units = crate::sf_frame::fo4_land_vertex_units(self.target_cell_min_x, target_x);
        crate::sf_frame::fo4_units_to_btd_sample(units, self.btd_cell_min_x)
    }

    fn starfield_center_y(&self, target_y: usize) -> f64 {
        let units = crate::sf_frame::fo4_land_vertex_units(self.target_cell_min_y, target_y);
        crate::sf_frame::fo4_units_to_btd_sample(units, self.btd_cell_min_y)
    }

    fn retain_neighbor_rows(&mut self, cell_y: i32) {
        let min_y = cell_y.saturating_sub(1);
        let max_y = cell_y.saturating_add(1);
        self.cells
            .retain(|(_, cached_y), _| *cached_y >= min_y && *cached_y <= max_y);
        self.raw_cells
            .retain(|(_, cached_y), _| *cached_y >= min_y && *cached_y <= max_y);
    }

    /// Clamps a source index into bounds. FO76 identity callers pass the unshifted index and this adds the
    /// +HALF_CELL_SAMPLES shift; Starfield callers pass the `sf_frame` global index, which must not be shifted.
    fn resolve_sample_index(&self, source_x: usize, source_y: usize) -> (usize, usize) {
        match self.frame {
            SourceFrame::Fo76Identity => (
                (source_x + crate::fo4_frame::HALF_CELL_SAMPLES).min(self.source_width - 1),
                (source_y + crate::fo4_frame::HALF_CELL_SAMPLES).min(self.source_height - 1),
            ),
            SourceFrame::Starfield => (
                source_x.min(self.source_width - 1),
                source_y.min(self.source_height - 1),
            ),
        }
    }

    fn sample(
        &mut self,
        btd: &mut BtdFile,
        source_x: usize,
        source_y: usize,
    ) -> Result<f32, AuthoringEmitError> {
        let (source_x, source_y) = self.resolve_sample_index(source_x, source_y);
        let cell_offset_x = source_x / CELL_SOURCE_SAMPLES;
        let cell_offset_y = source_y / CELL_SOURCE_SAMPLES;
        let local_x = source_x % CELL_SOURCE_SAMPLES;
        let local_y = source_y % CELL_SOURCE_SAMPLES;
        let cell_x = self
            .source_min_x
            .checked_add(usize_to_i32(cell_offset_x)?)
            .ok_or_else(|| {
                AuthoringEmitError::Message("source cell x coordinate overflow".to_string())
            })?;
        let cell_y = self
            .source_min_y
            .checked_add(usize_to_i32(cell_offset_y)?)
            .ok_or_else(|| {
                AuthoringEmitError::Message("source cell y coordinate overflow".to_string())
            })?;
        let values = self.cell_values(btd, cell_x, cell_y)?;
        Ok(values[local_y * CELL_SOURCE_SAMPLES + local_x])
    }

    fn cell_values(
        &mut self,
        btd: &mut BtdFile,
        cell_x: i32,
        cell_y: i32,
    ) -> Result<&Vec<f32>, AuthoringEmitError> {
        if !self.cells.contains_key(&(cell_x, cell_y)) {
            let samples = btd.cell_height_map_u16(cell_x, cell_y, 0)?;
            if samples.len() != CELL_SOURCE_SAMPLES * CELL_SOURCE_SAMPLES {
                return Err(AuthoringEmitError::Message(format!(
                    "cell ({cell_x}, {cell_y}) returned {} height samples",
                    samples.len()
                )));
            }
            let values = samples
                .into_iter()
                .map(|sample| self.height_min + sample as f32 * self.height_scale)
                .collect();
            self.cells.insert((cell_x, cell_y), values);
        }
        Ok(self.cells.get(&(cell_x, cell_y)).unwrap())
    }

    fn raw_height_grid(
        &mut self,
        btd: &mut BtdFile,
        cell_offset_x: usize,
        cell_offset_y: usize,
    ) -> Result<Vec<u16>, AuthoringEmitError> {
        let side = CELL_SOURCE_SAMPLES + 1;
        let origin_x = cell_offset_x * CELL_SOURCE_SAMPLES;
        let origin_y = cell_offset_y * CELL_SOURCE_SAMPLES;
        let (first_x, first_y) = self.resolve_sample_index(origin_x, origin_y);
        let (last_x, last_y) = self.resolve_sample_index(origin_x + CELL_SOURCE_SAMPLES, origin_y + CELL_SOURCE_SAMPLES);
        let mut heights = Vec::with_capacity(side * side);
        for row in 0..side {
            let y = (first_y + row).min(last_y);
            let cell_y = self.source_min_y.checked_add(usize_to_i32(y / CELL_SOURCE_SAMPLES)?)
                .ok_or_else(|| AuthoringEmitError::Message("source cell y coordinate overflow".to_string()))?;
            let row_start = (y % CELL_SOURCE_SAMPLES) * CELL_SOURCE_SAMPLES;
            let mut x = first_x;
            while x <= last_x {
                let cell_x = self.source_min_x.checked_add(usize_to_i32(x / CELL_SOURCE_SAMPLES)?)
                    .ok_or_else(|| AuthoringEmitError::Message("source cell x coordinate overflow".to_string()))?;
                let local_x = x % CELL_SOURCE_SAMPLES;
                let width = (last_x - x + 1).min(CELL_SOURCE_SAMPLES - local_x);
                let values = self.cell_values_raw(btd, cell_x, cell_y)?;
                heights.extend_from_slice(&values[row_start + local_x..row_start + local_x + width]);
                x += width;
            }
            // At the BTD's east edge the remaining vertices repeat the final source sample.
            heights.resize((row + 1) * side, *heights.last().unwrap());
        }
        Ok(heights)
    }

    #[cfg(test)]
    fn sample_raw_u16(
        &mut self,
        btd: &mut BtdFile,
        source_x: usize,
        source_y: usize,
    ) -> Result<u16, AuthoringEmitError> {
        let (source_x, source_y) = self.resolve_sample_index(source_x, source_y);
        let cell_offset_x = source_x / CELL_SOURCE_SAMPLES;
        let cell_offset_y = source_y / CELL_SOURCE_SAMPLES;
        let local_x = source_x % CELL_SOURCE_SAMPLES;
        let local_y = source_y % CELL_SOURCE_SAMPLES;
        let cell_x = self
            .source_min_x
            .checked_add(usize_to_i32(cell_offset_x)?)
            .ok_or_else(|| {
                AuthoringEmitError::Message("source cell x coordinate overflow".to_string())
            })?;
        let cell_y = self
            .source_min_y
            .checked_add(usize_to_i32(cell_offset_y)?)
            .ok_or_else(|| {
                AuthoringEmitError::Message("source cell y coordinate overflow".to_string())
            })?;
        let values = self.cell_values_raw(btd, cell_x, cell_y)?;
        Ok(values[local_y * CELL_SOURCE_SAMPLES + local_x])
    }

    fn cell_values_raw(
        &mut self,
        btd: &mut BtdFile,
        cell_x: i32,
        cell_y: i32,
    ) -> Result<&Vec<u16>, AuthoringEmitError> {
        if !self.raw_cells.contains_key(&(cell_x, cell_y)) {
            let samples = btd.cell_height_map_u16(cell_x, cell_y, 0)?;
            if samples.len() != CELL_SOURCE_SAMPLES * CELL_SOURCE_SAMPLES {
                return Err(AuthoringEmitError::Message(format!(
                    "cell ({cell_x}, {cell_y}) returned {} height samples",
                    samples.len()
                )));
            }
            self.raw_cells.insert((cell_x, cell_y), samples);
        }
        Ok(self.raw_cells.get(&(cell_x, cell_y)).unwrap())
    }

    /// HGTS for target row `t` reads source rows `t` and `t + 1`, so earlier raw rows can be dropped.
    fn release_raw_rows_before(&mut self, target_row_offset: i32) {
        let first_needed = self.source_min_y.saturating_add(target_row_offset);
        self.raw_cells.retain(|&(_, cell_y), _| cell_y >= first_needed);
    }
}

pub fn convert_btd_to_authoring(options: ConvertOptions) -> Result<String, AuthoringEmitError> {
    let output = convert_btd(options, TerrainRecordOutput::WriteAuthoringFiles)?;
    Ok(serde_json::to_string(&output.report)?)
}

pub fn collect_required_ltex_form_ids_for_options(
    mut options: ConvertOptions,
) -> Result<Vec<String>, AuthoringEmitError> {
    let mut btd = BtdFile::open(&options.btd_path)?;
    resolve_full_extent_sentinel(&mut options, btd.header());
    validate_range(&options)?;
    validate_btd_bounds(&btd, &options)?;
    collect_required_ltex_form_ids(&mut btd, &options)
}

pub fn collect_required_texture_usages_for_options(
    mut options: ConvertOptions,
) -> Result<Vec<RequiredTextureUsage>, AuthoringEmitError> {
    let mut btd = BtdFile::open(&options.btd_path)?;
    resolve_full_extent_sentinel(&mut options, btd.header());
    validate_range(&options)?;
    validate_btd_bounds(&btd, &options)?;
    collect_required_texture_usages(&mut btd, &options)
}

pub fn collect_required_texture_usages_lightweight_for_options(
    options: ConvertOptions,
) -> Result<Vec<RequiredTextureUsage>, AuthoringEmitError> {
    collect_required_texture_usages_lightweight_profiled_for_options(options)
        .map(|profile| profile.usages)
}

pub fn collect_required_texture_usages_lightweight_profiled_for_options(
    options: ConvertOptions,
) -> Result<RequiredTextureUsageProfile, AuthoringEmitError> {
    prepare_texture_scan(options, false, |_| None).map(|prepared| prepared.profile)
}

pub fn prepare_terrain_texture_scan(
    options: ConvertOptions,
) -> Result<PreparedTerrainTextureScan, AuthoringEmitError> {
    prepare_texture_scan(options, true, |_| None)
}

/// [`prepare_terrain_texture_scan`] with the source's layers replaced by object id, in the emit pass too.
pub fn prepare_terrain_texture_scan_replacing(
    options: ConvertOptions,
    replacement: impl Fn(u32) -> Option<u32>,
) -> Result<PreparedTerrainTextureScan, AuthoringEmitError> {
    prepare_texture_scan(options, true, replacement)
}

fn prepare_texture_scan(
    mut options: ConvertOptions,
    prepare_heights: bool,
    replacement: impl Fn(u32) -> Option<u32>,
) -> Result<PreparedTerrainTextureScan, AuthoringEmitError> {
    let mut btd = BtdFile::open(&options.btd_path)?;
    btd.replace_land_textures(replacement);
    resolve_full_extent_sentinel(&mut options, btd.header());
    validate_range(&options)?;
    validate_btd_bounds(&btd, &options)?;
    let cache_before = btd.tile_cache_stats();
    let height_started = Instant::now();
    // FO76 stores heights and alpha in the same blocks, so heights resample first and leave the alpha tiles ready for discovery.
    let lanczos_heights = if prepare_heights {
        prepare_fo76_lanczos_heights(&mut btd, &options)?
    } else {
        None
    };
    let height_elapsed = height_started.elapsed();
    let mut profile = collect_required_texture_usages_lightweight_profiled(&mut btd, &options)?;
    if let Some(grid) = &lanczos_heights {
        btd.release_heights_before_cell_row(i64::MAX);
        profile.operation_counts.insert(
            "prepared_height_grid_bytes".to_owned(),
            std::mem::size_of_val(grid.values.as_slice()) as u64,
        );
        push_elapsed_timing(&mut profile.timings, "build_height_grid", height_elapsed);
    }
    append_btd_cache_counts(
        &mut profile.operation_counts,
        "btd_cache",
        cache_before,
        btd.tile_cache_stats(),
    );
    Ok(PreparedTerrainTextureScan {
        profile,
        source: PreparedTerrainSource {
            btd,
            lanczos_heights,
            btd_path: options.btd_path,
            source_min_x: options.source_min_x,
            source_min_y: options.source_min_y,
            source_max_x: options.source_max_x,
            source_max_y: options.source_max_y,
        },
    })
}

pub fn convert_btd_with_record_sink<F>(
    options: ConvertOptions,
    record_sink: &mut F,
) -> Result<ConvertReport, AuthoringEmitError>
where
    F: FnMut(AuthoringRecordPayload) -> Result<(), AuthoringEmitError>,
{
    let sink: &mut dyn FnMut(AuthoringRecordPayload) -> Result<(), AuthoringEmitError> =
        record_sink;
    let output = convert_btd_inner(
        options,
        TerrainRecordOutput::CollectOnly,
        Some(sink),
        None,
        None,
        None,
    )?;
    Ok(output.report)
}

pub fn convert_prepared_btd_with_record_sink<F>(
    prepared: PreparedTerrainSource,
    options: ConvertOptions,
    record_sink: &mut F,
) -> Result<ConvertReport, AuthoringEmitError>
where
    F: FnMut(AuthoringRecordPayload) -> Result<(), AuthoringEmitError>,
{
    let sink: &mut dyn FnMut(AuthoringRecordPayload) -> Result<(), AuthoringEmitError> =
        record_sink;
    let output = convert_btd_inner(
        options,
        TerrainRecordOutput::CollectOnly,
        Some(sink),
        None,
        Some(prepared),
        None,
    )?;
    Ok(output.report)
}

pub fn convert_btd(
    options: ConvertOptions,
    output: TerrainRecordOutput,
) -> Result<ConvertOutput, AuthoringEmitError> {
    convert_btd_inner(options, output, None, None, None, None)
}

pub fn convert_prepared_btd(
    prepared: PreparedTerrainSource,
    options: ConvertOptions,
    output: TerrainRecordOutput,
) -> Result<ConvertOutput, AuthoringEmitError> {
    convert_btd_inner(options, output, None, None, Some(prepared), None)
}

/// `planned_ids`: from a [`TerrainIdPlanner`] shared by several worldspaces; `None` plans them from `options` alone.
pub fn convert_prepared_btd_with_structured_cell_sink<F, G>(
    prepared: PreparedTerrainSource,
    options: ConvertOptions,
    planned_ids: Option<PlannedTerrainIds>,
    record_sink: &mut F,
    structured_cell_sink: &mut G,
) -> Result<ConvertReport, AuthoringEmitError>
where
    F: FnMut(AuthoringRecordPayload) -> Result<(), AuthoringEmitError>,
    G: FnMut(AuthoringRecordValuePayload) -> Result<(), AuthoringEmitError>,
{
    let record_sink: &mut dyn FnMut(AuthoringRecordPayload) -> Result<(), AuthoringEmitError> =
        record_sink;
    let structured_cell_sink: &mut dyn FnMut(
        AuthoringRecordValuePayload,
    ) -> Result<(), AuthoringEmitError> = structured_cell_sink;
    let output = convert_btd_inner(
        options,
        TerrainRecordOutput::CollectOnly,
        Some(record_sink),
        Some(structured_cell_sink),
        Some(prepared),
        planned_ids,
    )?;
    Ok(output.report)
}

fn convert_btd_inner(
    mut options: ConvertOptions,
    output: TerrainRecordOutput,
    record_sink: Option<&mut dyn FnMut(AuthoringRecordPayload) -> Result<(), AuthoringEmitError>>,
    record_value_sink: Option<
        &mut dyn FnMut(AuthoringRecordValuePayload) -> Result<(), AuthoringEmitError>,
    >,
    prepared_source: Option<PreparedTerrainSource>,
    planned_ids: Option<PlannedTerrainIds>,
) -> Result<ConvertOutput, AuthoringEmitError> {
    let total_started = Instant::now();
    let mut timings = Vec::new();
    let mut operation_counts = BTreeMap::new();
    let setup_started = Instant::now();
    let reused_prepared_source = prepared_source.is_some();
    let (mut btd, prepared_bounds, mut lanczos_heights) = match prepared_source {
        Some(prepared) => {
            if prepared.btd_path != options.btd_path {
                return Err(AuthoringEmitError::Message(
                    "prepared terrain BTD path does not match conversion options".to_owned(),
                ));
            }
            (
                prepared.btd,
                Some((
                    prepared.source_min_x,
                    prepared.source_min_y,
                    prepared.source_max_x,
                    prepared.source_max_y,
                )),
                prepared.lanczos_heights,
            )
        }
        None => (BtdFile::open(&options.btd_path)?, None, None),
    };
    let btd_cache_before = btd.tile_cache_stats();
    let frame = SourceFrame::for_header(btd.header());
    resolve_full_extent_sentinel(&mut options, btd.header());
    if prepared_bounds.is_some()
        && prepared_bounds
            != Some((
                options.source_min_x,
                options.source_min_y,
                options.source_max_x,
                options.source_max_y,
            ))
    {
        return Err(AuthoringEmitError::Message(
            "prepared terrain cell range does not match conversion options".to_owned(),
        ));
    }
    validate_range(&options)?;
    let cells_x = cell_span(options.source_min_x, options.source_max_x)?;
    let cells_y = cell_span(options.source_min_y, options.source_max_y)?;
    validate_btd_bounds(&btd, &options)?;
    let resample_mode = parse_resample_mode(&options.resample_mode)?;
    if !matches!(resample_mode, ResampleMode::Lanczos) {
        lanczos_heights = None;
    } else if lanczos_heights.is_none() {
        let started = Instant::now();
        lanczos_heights = prepare_fo76_lanczos_heights(&mut btd, &options)?;
        if lanczos_heights.is_some() {
            push_timing(&mut timings, "prepare_fo76_height_grid", started);
        }
    }

    let output_dir = PathBuf::from(&options.output_authoring_dir);
    let mut authoring_output = match output {
        TerrainRecordOutput::WriteAuthoringFiles => {
            fs::create_dir_all(&output_dir)?;
            ensure_game_file(&output_dir)?;
            AuthoringOutput::write_files(output_dir.clone())
        }
        TerrainRecordOutput::CollectOnly => match (record_sink, record_value_sink) {
            (Some(record_sink), Some(record_value_sink)) => {
                AuthoringOutput::stream_records_with_structured_cells(
                    output_dir.clone(),
                    record_sink,
                    record_value_sink,
                )
            }
            (Some(record_sink), None) => {
                AuthoringOutput::stream_records(output_dir.clone(), record_sink)
            }
            (None, None) => AuthoringOutput::collect_only(output_dir.clone()),
            (None, Some(_)) => {
                return Err(AuthoringEmitError::Message(
                    "structured terrain cell sink requires a YAML header sink".to_owned(),
                ));
            }
        },
        TerrainRecordOutput::ReportOnly => AuthoringOutput::report_only(output_dir.clone()),
    };

    let diagnostics_dir = if options.debug_output_dir.is_empty() {
        output_dir
            .parent()
            .unwrap_or(output_dir.as_path())
            .join("debug")
            .join("terrain")
    } else {
        PathBuf::from(&options.debug_output_dir)
    };
    fs::create_dir_all(&diagnostics_dir)?;
    let diagnostics_path = diagnostics_dir.join("terrain_diagnostics.json");
    push_timing(&mut timings, "setup", setup_started);

    let metadata_started = Instant::now();
    let cell_count_started = Instant::now();
    let cell_count = checked_cell_count(cells_x, cells_y)?;
    push_timing(
        &mut timings,
        "metadata_and_texture_setup.cell_count",
        cell_count_started,
    );

    let PlannedTerrainIds { id_plan, emitted_textures, timings: plan_timings } = match planned_ids {
        Some(planned) => planned,
        None => TerrainIdPlanner::for_options(&options).plan_range(&options, cells_x, cells_y)?,
    };
    timings.extend(plan_timings);

    let water_cells_started = Instant::now();
    let water_cells = load_water_cells(&options)?;
    push_timing(
        &mut timings,
        "metadata_and_texture_setup.load_water_cells",
        water_cells_started,
    );

    let next_object_id_started = Instant::now();
    let next_object_id =
        next_texture_object_id(id_plan.next_object_id_after_terrain, &emitted_textures)?;
    push_timing(
        &mut timings,
        "metadata_and_texture_setup.next_texture_object_id",
        next_object_id_started,
    );

    let texture_index_started = Instant::now();
    let textures_by_source_usage = index_textures_by_source_usage(&emitted_textures);
    let gcvr_grass_object_ids = index_grass_by_source_gcvr(&emitted_textures);
    let (btd4_plugin_names, btd4_grass_refs) =
        btd4_grass_targets(&emitted_textures, &options.plugin_name);
    push_timing(
        &mut timings,
        "metadata_and_texture_setup.index_textures_by_source_usage",
        texture_index_started,
    );

    let source_alpha_started = Instant::now();
    let source_alpha_masks = load_source_texture_alpha_masks(&options)?;
    push_timing(
        &mut timings,
        "metadata_and_texture_setup.load_source_texture_alpha_masks",
        source_alpha_started,
    );

    let global_blend_started = Instant::now();
    let release_land_alpha_after_materialization =
        should_release_land_alpha_after_materialization(frame, &options.btd4_output_path);
    let (global_blend, global_blend_profile) = GlobalLandscapeBlend::build_profiled_for_authoring(
        &mut btd,
        options.source_min_x,
        options.source_min_y,
        cells_x,
        cells_y,
        &source_alpha_masks,
        release_land_alpha_after_materialization,
    )?;
    if lanczos_heights.is_some() {
        btd.release_heights_before_cell_row(i64::MAX);
    }
    push_measured_timing(
        &mut timings,
        "metadata_and_texture_setup.build_global_landscape_blend.sample_and_materialize_vertices_exclusive",
        global_blend_profile.sample_and_materialize_seconds,
    );
    push_measured_timing(
        &mut timings,
        "metadata_and_texture_setup.build_global_landscape_blend.collect_quadrant_bases_exclusive",
        global_blend_profile.quadrant_bases_seconds,
    );
    push_measured_timing(
        &mut timings,
        "metadata_and_texture_setup.build_global_landscape_blend.plan_edge_retention_exclusive",
        global_blend_profile.edge_retention_seconds,
    );
    push_timing(
        &mut timings,
        "metadata_and_texture_setup.build_global_landscape_blend",
        global_blend_started,
    );
    operation_counts.insert(
        "global_blend.expected_global_vertices".to_owned(),
        global_blend_profile.global_vertex_count,
    );
    operation_counts.insert(
        "global_blend.expected_source_sample_selections".to_owned(),
        global_blend_profile.source_sample_selection_count,
    );
    operation_counts.insert(
        "global_blend.expected_quadrants".to_owned(),
        global_blend_profile.quadrant_count,
    );
    operation_counts.insert(
        "global_blend.vertex_entry_count".to_owned(),
        global_blend_profile.vertex_entry_count,
    );
    operation_counts.insert(
        "global_blend.nonempty_vertex_count".to_owned(),
        global_blend_profile.nonempty_vertex_count,
    );
    operation_counts.insert(
        "global_blend.max_vertex_entry_count".to_owned(),
        global_blend_profile.max_vertex_entry_count,
    );
    operation_counts.insert(
        "global_blend.vertex_offset_capacity_bytes".to_owned(),
        global_blend_profile.vertex_offset_capacity_bytes,
    );
    operation_counts.insert(
        "global_blend.vertex_entry_capacity_bytes".to_owned(),
        global_blend_profile.vertex_entry_capacity_bytes,
    );
    operation_counts.insert(
        "global_blend.legacy_vertex_map_header_bytes".to_owned(),
        global_blend_profile.legacy_vertex_map_header_bytes,
    );
    operation_counts.insert(
        "global_blend.legacy_vertex_map_capacity_slots".to_owned(),
        global_blend_profile.legacy_vertex_map_capacity_slots,
    );
    operation_counts.insert(
        "global_blend.land_alpha_payload_bytes_before_release".to_owned(),
        global_blend_profile.land_alpha_payload_bytes_before_release,
    );
    operation_counts.insert(
        "global_blend.land_alpha_payload_bytes_released".to_owned(),
        global_blend_profile.land_alpha_payload_bytes_released,
    );
    operation_counts.insert(
        "global_blend.land_alpha_payload_bytes_released_during_materialization".to_owned(),
        global_blend_profile.land_alpha_payload_bytes_released_during_materialization,
    );
    operation_counts.insert(
        "global_blend.land_alpha_payload_bytes_after_release".to_owned(),
        global_blend_profile.land_alpha_payload_bytes_after_release,
    );

    let required_ltex_started = Instant::now();
    let is_starfield_layout = btd.header().is_starfield_layout;
    let required_ltex_form_ids = global_blend
        .source_ltex_object_ids()
        .into_iter()
        .map(|object_id| source_ltex_form_key(object_id, is_starfield_layout))
        .collect::<Vec<_>>();
    push_timing(
        &mut timings,
        "metadata_and_texture_setup.collect_required_ltex_form_ids",
        required_ltex_started,
    );

    let converted_texture_count_started = Instant::now();
    let converted_texture_count = u32::try_from(emitted_textures.len())
        .map_err(|_| AuthoringEmitError::Message("texture count exceeds u32".to_string()))?;
    push_timing(
        &mut timings,
        "metadata_and_texture_setup.converted_texture_count",
        converted_texture_count_started,
    );
    push_timing(&mut timings, "metadata_and_texture_setup", metadata_started);

    let header_started = Instant::now();
    write_plugin_yaml(&mut authoring_output, &options, next_object_id)?;
    let world_editor_id = id_plan.world_editor_id(&options);
    let world_dir = PathBuf::from("records").join("WRLD").join(format!(
        "{} - {}_{}",
        world_editor_id,
        form_id_hex(id_plan.world_form_id),
        options.plugin_name
    ));
    write_world_yaml(
        &mut authoring_output,
        &world_dir,
        &options,
        &world_editor_id,
        id_plan.world_form_id,
    )?;
    write_texture_records(
        &mut authoring_output,
        &options,
        &emitted_textures,
        &world_editor_id,
    )?;
    push_timing(&mut timings, "write_header_records", header_started);
    let sink_profile_before_cells = authoring_output.record_sink_profile();

    let mut height_error_sum = 0.0f64;
    let mut height_error_count = 0u64;
    let mut height_max_error = 0.0f32;
    let mut dropped_texture_layers = 0u32;
    let mut ground_cover_layers = 0u32;
    let mut no_ground_cover_layers = 0u32;
    let mut vhgt_delta_clamp_stats = VhgtDeltaClampStats::default();
    let mut cell_diagnostics = Vec::with_capacity(cell_count as usize);
    let mut source_cache = SourceCellCache::new(btd.header(), &options, cells_x, cells_y, frame)?;
    let height_grid_started = Instant::now();
    let streamed_heights = lanczos_heights.is_some();
    let target_heights = match lanczos_heights {
        Some(grid) => grid,
        None => build_target_height_grid(
            &mut btd,
            &options,
            cells_x,
            cells_y,
            resample_mode,
            &mut source_cache,
        )?,
    };
    // Capture the global lattice origin so each cell is quantized in the write loop, not in a second full-worldspace f32 grid.
    let quant_origin = target_heights.values.first().copied();
    let debug_flat_height = if options.debug_flat_land {
        if target_heights.values.is_empty() {
            None
        } else {
            Some(
                target_heights.values.iter().copied().sum::<f32>()
                    / target_heights.values.len() as f32,
            )
        }
    } else {
        None
    };
    push_timing(&mut timings, "build_height_grid", height_grid_started);

    // The lossless raw grid exists only for FO76 identity; Starfield samples are already on the FO4 lattice.
    let raw_material_bank = raw_material_bank(&btd, &options)?;
    let raw_sidecar = raw_material_bank.is_some();
    let grass_points_plan = if raw_sidecar && frame == SourceFrame::Fo76Identity && !options.btd4_output_path.is_empty() {
        let ground_covers = load_ground_covers(&options)?;
        if ground_covers.is_empty() {
            None
        } else {
            Some(build_grass_points_plan(&ground_covers, &emitted_textures, &btd4_grass_refs)?)
        }
    } else {
        None
    };
    let mut grass_points_stats = GrassPointsStats::default();
    let btd4_cache_key = if raw_sidecar && frame == SourceFrame::Fo76Identity && !options.btd4_output_path.is_empty() {
        Some(btd4_cache_key(&options, &world_editor_id, &emitted_textures, &btd4_plugin_names, &btd4_grass_refs)?)
    } else {
        None
    };
    let btd4_key_path = btd4_cache_key_path(Path::new(&options.btd4_output_path));
    let btd4_reused = btd4_cache_key.as_deref().is_some_and(|key| {
        btd4_cache_record(key, Path::new(&options.btd4_output_path))
            .is_some_and(|record| source_vfs::read_to_string(&btd4_key_path).ok() == Some(record))
    });
    if btd4_reused {
        eprintln!("terrain_native: reusing {}: its inputs are unchanged", options.btd4_output_path);
    } else if btd4_cache_key.is_some() {
        let _ = fs::remove_file(&btd4_key_path);
    }
    operation_counts.insert("btd4.reused".to_owned(), u64::from(btd4_reused));
    let mut btd4_writer = if frame == SourceFrame::Starfield {
        if !options.btd4_output_path.is_empty() {
            eprintln!(
                "terrain_native: ignoring btd4_output_path=\"{}\" for a Starfield source — \
                 Starfield BTD samples are already resampled onto the FO4 lattice by the time \
                 LAND is emitted, so no lossless raw grid exists to write a .btd4 sidecar from.",
                options.btd4_output_path
            );
        }
        None
    } else if options.btd4_output_path.is_empty() {
        None
    } else if btd4_reused {
        None
    } else if let Some(bank) = raw_material_bank {
        let spill_path = crate::btd4::spill_path_for(Path::new(&options.btd4_output_path));
        Some(crate::btd4::Btd4Writer::with_spill_file(crate::btd4::Btd4Header {
            density: CELL_SOURCE_SAMPLES as u32,
            height_min: source_cache.height_min,
            height_scale: source_cache.height_scale,
            worldspace_editor_id: world_editor_id.clone(),
            plugin_names: btd4_plugin_names.clone(),
            cell_min_x: options.source_min_x,
            cell_min_y: options.source_min_y,
            cell_max_x: options.source_max_x,
            cell_max_y: options.source_max_y,
        }, bank, &spill_path)
        .map_err(AuthoringEmitError::Message)?)
    } else {
        eprintln!(
            "terrain_native: no .btd4 sidecar for {world_editor_id}: the source has no land textures \
             to build the raw material bank from, and every sidecar cell needs one."
        );
        None
    };
    let mut btd4_layers_recovered = 0u32;
    let mut btd4_dense_samples_unmatched = 0u64;
    // LAND and BTD4 workers read `share`d copies of these decoded tiles instead of each decoding their own.
    if frame == SourceFrame::Fo76Identity {
        btd.prewarm_tiles(
            options.source_min_x - 1,
            options.source_min_y - 1,
            options.source_max_x + 1,
            options.source_max_y + 1,
            !streamed_heights || btd4_writer.is_some(),
        )?;
    }
    let land_source = btd.share();
    let btd4_source = btd4_writer.is_some().then_some(&land_source);
    let structured_cells = authoring_output.uses_structured_cell_sink();
    let emit_btd4 = btd4_writer.is_some();
    let encode_btd4_cells = |jobs: &[Btd4CellJob],
                             source: &BtdFile,
                             writer: &crate::btd4::Btd4Writer|
     -> Result<Vec<Btd4CellResult>, AuthoringEmitError> {
        jobs.par_iter()
            .map_init(
                || {
                    let cache = SourceCellCache::new(source.header(), &options, cells_x, cells_y, frame)
                        .expect("the serial source cache was built from the same inputs");
                    (source.share(), cache)
                },
                |(btd, source_cache), job| {
                    let mut steps = [Duration::ZERO; CELL_STEP_NAMES.len()];
                    source_cache.release_raw_rows_before(job.cell_y - options.source_min_y);
                    let step_started = Instant::now();
                    let surface = Btd4CellSurface::read(btd, job.cell_x, job.cell_y)?;
                    let dense_texture_ids =
                        dense_cell_texture_object_ids(btd, job.cell_x, job.cell_y, &surface, &source_alpha_masks);
                    steps[2] += step_started.elapsed();
                    let step_started = Instant::now();
                    let mut gathered = gather_btd4_cell_channels(
                        btd,
                        job.cell_x,
                        job.cell_y,
                        job.offset_x,
                        job.offset_y,
                        &job.layer_object_ids,
                        &job.source_layer_object_ids,
                        &gcvr_grass_object_ids,
                        &btd4_grass_refs,
                        &dense_texture_ids,
                        &surface,
                        &global_blend,
                        source_cache,
                    )?;
                    let dense_samples_unmatched =
                        dense_samples_unmatched(&dense_texture_ids, &job.source_layer_object_ids);
                    steps[3] += step_started.elapsed();
                    let step_started = Instant::now();
                    if raw_sidecar {
                        let mut raw_cell = Vec::with_capacity(crate::raw_terrain::CELL_BYTES);
                        for quadrant in 0..4 {
                            let x = i64::from(job.cell_x) * 128 + 64 + (quadrant & 1) * 64;
                            let y = i64::from(job.cell_y) * 128 + 64 + (quadrant >> 1) * 64;
                            let origin = [i32::try_from(x).map_err(|_| AuthoringEmitError::Message("raw terrain X exceeds i32".into()))?,
                                          i32::try_from(y).map_err(|_| AuthoringEmitError::Message("raw terrain Y exceeds i32".into()))?];
                            let patch = btd.raw_terrain_patch(origin)?;
                            raw_cell.extend(crate::raw_terrain::encode_patch(&patch).map_err(AuthoringEmitError::Message)?);
                        }
                        gathered.channels.raw_terrain = Some(raw_cell);
                    }
                    steps[4] += step_started.elapsed();
                    let step_started = Instant::now();
                    let mut grass_stats = GrassPointsStats::default();
                    if let Some(plan) = &grass_points_plan {
                        gathered.channels.grass_points =
                            build_cell_grass_points(btd, job.cell_x, job.cell_y, &surface, plan, &mut grass_stats)?;
                    }
                    steps[5] += step_started.elapsed();
                    let step_started = Instant::now();
                    let cell = writer
                        .encode_cell(job.cell_x, job.cell_y, gathered.channels)
                        .map_err(AuthoringEmitError::Message)?;
                    steps[6] += step_started.elapsed();
                    Ok(Btd4CellResult {
                        cell,
                        layers_recovered: gathered.layers_recovered,
                        dense_samples_unmatched,
                        grass_stats,
                        steps,
                    })
                },
            )
            .collect()
    };

    let write_cells_started = Instant::now();
    let mut land_cells_elapsed = Duration::ZERO;
    let mut cell_payload_emit_elapsed = Duration::ZERO;
    let mut step_elapsed = [Duration::ZERO; CELL_STEP_NAMES.len()];
    let build_land_row = |cell_y: i32| -> Result<Vec<LandCell>, AuthoringEmitError> {
        let row_index = usize::try_from(cell_y - options.source_min_y)
            .ok()
            .and_then(|row_offset| u32::try_from(row_offset * cells_x).ok())
            .ok_or_else(|| AuthoringEmitError::Message("cell index exceeds u32".to_string()))?;
        (options.source_min_x..=options.source_max_x)
                .into_par_iter()
                .map_init(
                    || land_source.share(),
                    |btd, cell_x| -> Result<LandCell, AuthoringEmitError> {
                        let mut steps = [Duration::ZERO; CELL_STEP_NAMES.len()];
                        let target_cell_offset_x =
                            usize::try_from(cell_x - options.source_min_x).map_err(|_| {
                                AuthoringEmitError::Message(
                                    "target cell x offset cannot be represented".to_string(),
                                )
                            })?;
                        let target_cell_offset_y =
                            usize::try_from(cell_y - options.source_min_y).map_err(|_| {
                                AuthoringEmitError::Message(
                                    "target cell y offset cannot be represented".to_string(),
                                )
                            })?;
                        let step_started = Instant::now();
                        let heights = extract_target_cell_heights(
                            &target_heights,
                            target_cell_offset_x,
                            target_cell_offset_y,
                        );
                        let land_heights = if let Some(height) = debug_flat_height {
                            vec![height; LAND_CELL_VERTICES * LAND_CELL_VERTICES]
                        } else {
                            heights.clone()
                        };
                        // Quantizing with the global origin commutes with per-cell extraction, so this equals extracting from a fully quantized grid.
                        let quantized_heights = match quant_origin {
                            Some(origin) => quantize_cell_heights_to_lattice(&land_heights, origin),
                            None => land_heights.clone(),
                        };
                        let (base_encodable_heights, cell_vhgt_delta_clamp_stats) =
                            clamp_vhgt_delta_stream_with_stats(&quantized_heights);
                        let encodable_heights = base_encodable_heights;
                        let vhgt = encode_vhgt(&encodable_heights).map_err(AuthoringEmitError::Message)?;
                        let mut cell_error_sum = 0.0f64;
                        let mut cell_error_count = 0u64;
                        let mut cell_max_error = 0.0f32;
                        let mut height_errors = Vec::with_capacity(heights.len());
                        for (source, encoded) in heights.iter().zip(encodable_heights.iter()) {
                            let error = (source - encoded).abs();
                            height_errors.push(error);
                            cell_error_sum += f64::from(error * error);
                            cell_error_count += 1;
                            cell_max_error = cell_max_error.max(error);
                        }
                        let vnml = generate_vnml(&encodable_heights);
                        if vnml.len() != LAND_CELL_VERTICES * LAND_CELL_VERTICES * 3 {
                            return Err(AuthoringEmitError::Message(
                                "VNML generation returned an invalid byte count".to_string(),
                            ));
                        }
                        steps[0] += step_started.elapsed();
                        let step_started = Instant::now();
                        let vclr = build_land_vertex_colors(btd, cell_x, cell_y)?;
                        steps[1] += step_started.elapsed();
                        // Starfield's vclr is a synthetic neutral fill, so it never sets LAND_FLAG_HAS_VERTEX_COLORS.
                        let has_vertex_colors = frame == SourceFrame::Fo76Identity;

                        let cell_dir = world_dir
                            .join(format!(
                                "{}, {}",
                                floor_div(cell_x, 32),
                                floor_div(cell_y, 32)
                            ))
                            .join(format!(
                                "{}, {}",
                                floor_div(cell_x, 8),
                                floor_div(cell_y, 8)
                            ))
                            .join(format!("{cell_x}, {cell_y}"));
                        let step_started = Instant::now();
                        let mut dropped_texture_layers = 0u32;
                        let texture_fields = build_land_texture_fields(
                            cell_x,
                            cell_y,
                            &global_blend,
                            &textures_by_source_usage,
                            &options.plugin_name,
                            &mut dropped_texture_layers,
                            options.land_skip_ground_cover_variants,
                        )?;
                        steps[7] += step_started.elapsed();
                        let step_started = Instant::now();
                        let cell_index = row_index + u32::try_from(target_cell_offset_x).map_err(|_| {
                            AuthoringEmitError::Message("cell index exceeds u32".to_string())
                        })?;
                        let cell_eid = id_plan.cell_editor_id(&options, cell_x, cell_y);
                        let payload = build_cell_payload(
                            structured_cells,
                            &options,
                            cell_x,
                            cell_y,
                            cell_eid.as_deref(),
                            id_plan.cell_form_id(&options, cell_x, cell_y, cell_index),
                            id_plan.land_form_id(&options, cell_x, cell_y, cell_index),
                            &vnml,
                            &vhgt.raw,
                            &vclr,
                            has_vertex_colors,
                            &texture_fields.fields,
                            water_cells.get(&(cell_x, cell_y)),
                        );
                        steps[8] += step_started.elapsed();
                        let cell_rms_error = if cell_error_count == 0 {
                            0.0
                        } else {
                            (cell_error_sum / cell_error_count as f64).sqrt() as f32
                        };
                        Ok(LandCell {
                            cell_dir,
                            payload,
                            height_errors,
                            vhgt_delta_clamp_stats: cell_vhgt_delta_clamp_stats,
                            dropped_texture_layers,
                            ground_cover_layers: texture_fields.ground_cover_layer_count,
                            no_ground_cover_layers: texture_fields.no_ground_cover_layer_count,
                            diagnostic: CellDiagnostic {
                                x: cell_x,
                                y: cell_y,
                                rms_error: cell_rms_error,
                                max_error: cell_max_error,
                                vhgt_delta_clamp_underflows: cell_vhgt_delta_clamp_stats.underflows,
                                vhgt_delta_clamp_overflows: cell_vhgt_delta_clamp_stats.overflows,
                                layers: texture_fields.layer_count,
                            },
                            btd4_job: emit_btd4.then(|| Btd4CellJob {
                                cell_x,
                                cell_y,
                                offset_x: target_cell_offset_x,
                                offset_y: target_cell_offset_y,
                                layer_object_ids: texture_fields.btd4_layer_object_ids,
                                source_layer_object_ids: texture_fields.btd4_source_layer_object_ids,
                            }),
                            steps,
                        })
                    },
                )
                .collect::<Result<Vec<_>, _>>()
    };
    // Three-stage row pipeline on the rayon pool: while row N's LAND cells are built, the caller's thread emits row N-1
    // (sink, diagnostics and error sums stay serial) and row N-1's BTD4 cells are encoded. Results are checked in the
    // unpipelined order (emit N-1, BTD4 N-2, build N). The trailing `None` drains the last row.
    let mut built_row: Option<Vec<LandCell>> = None;
    let mut btd4_jobs: Vec<Btd4CellJob> = Vec::new();
    let mut encoded_row: Option<Result<Vec<Btd4CellResult>, AuthoringEmitError>> = None;
    for land_row in (options.source_min_y..=options.source_max_y).map(Some).chain([None]) {
        let previous_cells = built_row.take();
        let previous_jobs = std::mem::take(&mut btd4_jobs);
        let mut encoded = None;
        let mut built = None;
        let emitted = rayon::in_place_scope(|scope| -> Result<(), AuthoringEmitError> {
            if let (Some(source), Some(writer)) = (btd4_source, btd4_writer.as_ref()) {
                if !previous_jobs.is_empty() {
                    scope.spawn(|_| encoded = Some(encode_btd4_cells(&previous_jobs, source, writer)));
                }
            }
            if let Some(cell_y) = land_row {
                let build_land_row = &build_land_row;
                let built = &mut built;
                scope.spawn(move |_| {
                    let row_started = Instant::now();
                    let cells = build_land_row(cell_y);
                    *built = Some((cells, row_started.elapsed()));
                });
            }
            for cell in previous_cells.into_iter().flatten() {
                for error in cell.height_errors {
                    height_error_sum += f64::from(error * error);
                    height_error_count += 1;
                    height_max_error = height_max_error.max(error);
                }
                vhgt_delta_clamp_stats = vhgt_delta_clamp_stats.add(cell.vhgt_delta_clamp_stats);
                dropped_texture_layers =
                    dropped_texture_layers.saturating_add(cell.dropped_texture_layers);
                ground_cover_layers = ground_cover_layers.saturating_add(cell.ground_cover_layers);
                no_ground_cover_layers =
                    no_ground_cover_layers.saturating_add(cell.no_ground_cover_layers);
                let cell_payload_emit_started = Instant::now();
                emit_cell_payload(&mut authoring_output, &cell.cell_dir, cell.payload)?;
                cell_payload_emit_elapsed += cell_payload_emit_started.elapsed();
                cell_diagnostics.push(cell.diagnostic);
                for (total, step) in step_elapsed.iter_mut().zip(cell.steps) {
                    *total += step;
                }
            }
            Ok(())
        });
        emitted?;
        if let (Some(writer), Some(results)) = (btd4_writer.as_mut(), encoded_row.take()) {
            for result in results? {
                writer.add_encoded(result.cell).map_err(AuthoringEmitError::Message)?;
                btd4_layers_recovered = btd4_layers_recovered.saturating_add(result.layers_recovered);
                btd4_dense_samples_unmatched =
                    btd4_dense_samples_unmatched.saturating_add(result.dense_samples_unmatched);
                grass_points_stats.add(&result.grass_stats);
                for (total, step) in step_elapsed.iter_mut().zip(result.steps) {
                    *total += step;
                }
            }
        }
        encoded_row = encoded;
        if let Some((cells, elapsed)) = built {
            land_cells_elapsed += elapsed;
            let mut cells = cells?;
            btd4_jobs.extend(cells.iter_mut().filter_map(|cell| cell.btd4_job.take()));
            built_row = Some(cells);
        }
    }
    if let (Some(writer), Some(results)) = (btd4_writer.as_mut(), encoded_row.take()) {
        for result in results? {
            writer.add_encoded(result.cell).map_err(AuthoringEmitError::Message)?;
            btd4_layers_recovered = btd4_layers_recovered.saturating_add(result.layers_recovered);
            btd4_dense_samples_unmatched =
                btd4_dense_samples_unmatched.saturating_add(result.dense_samples_unmatched);
            grass_points_stats.add(&result.grass_stats);
            for (total, step) in step_elapsed.iter_mut().zip(result.steps) {
                *total += step;
            }
        }
    }
    let write_cells_elapsed = write_cells_started.elapsed();
    if btd4_writer.is_some() {
        operation_counts.insert(
            "btd4.dense_samples_unmatched".to_owned(),
            btd4_dense_samples_unmatched,
        );
    }
    if grass_points_plan.is_some() {
        for (name, value) in [
            ("cells", grass_points_stats.cells),
            ("runs", grass_points_stats.runs),
            ("points", grass_points_stats.points),
            ("unresolved_grass_params", grass_points_stats.unresolved_grass_params),
        ] {
            operation_counts.insert(format!("btd4.grass_points.{name}"), value);
        }
    }
    let sink_profile_after_cells = authoring_output.record_sink_profile();
    let cell_sink_elapsed = sink_profile_after_cells
        .0
        .saturating_sub(sink_profile_before_cells.0);
    let cell_sink_payload_count = sink_profile_after_cells
        .1
        .saturating_sub(sink_profile_before_cells.1);
    let cell_sink_yaml_bytes = sink_profile_after_cells
        .2
        .saturating_sub(sink_profile_before_cells.2);
    let structured_cell_payload_count = sink_profile_after_cells
        .3
        .saturating_sub(sink_profile_before_cells.3);
    let yaml_format_elapsed = cell_payload_emit_elapsed.saturating_sub(cell_sink_elapsed);
    let remaining_cell_work_elapsed = write_cells_elapsed
        .saturating_sub(land_cells_elapsed)
        .saturating_sub(cell_payload_emit_elapsed);
    push_elapsed_timing(
        &mut timings,
        "write_cells.build_land_cells_parallel",
        land_cells_elapsed,
    );
    let (yaml_elapsed, structured_value_elapsed) = if structured_cell_payload_count > 0 {
        (Duration::ZERO, yaml_format_elapsed)
    } else {
        (yaml_format_elapsed, Duration::ZERO)
    };
    push_elapsed_timing(
        &mut timings,
        "write_cells.format_cell_yaml_excluding_sink",
        yaml_elapsed,
    );
    push_elapsed_timing(
        &mut timings,
        "write_cells.build_structured_cell_values_excluding_sink",
        structured_value_elapsed,
    );
    push_elapsed_timing(
        &mut timings,
        "write_cells.record_sink_callback_exclusive",
        cell_sink_elapsed,
    );
    push_elapsed_timing(
        &mut timings,
        "write_cells.remaining_cell_work_exclusive",
        remaining_cell_work_elapsed,
    );
    for (name, elapsed) in CELL_STEP_NAMES.iter().zip(step_elapsed) {
        push_elapsed_timing(&mut timings, &format!("write_cells.{name}"), elapsed);
    }
    push_elapsed_timing(&mut timings, "write_cells", write_cells_elapsed);
    let cell_count_u64 = u64::from(cell_count);
    operation_counts.insert("write_cells.cells".to_owned(), cell_count_u64);
    operation_counts.insert(
        "write_cells.cell_yaml_documents".to_owned(),
        cell_count_u64.saturating_sub(structured_cell_payload_count),
    );
    operation_counts.insert(
        "write_cells.expected_quadrant_serializations".to_owned(),
        cell_count_u64.saturating_mul(4),
    );
    operation_counts.insert(
        "write_cells.expected_vertex_quantizations".to_owned(),
        cell_count_u64
            .saturating_mul(4)
            .saturating_mul((LAND_QUADRANT_VERTICES * LAND_QUADRANT_VERTICES) as u64),
    );
    operation_counts.insert(
        "write_cells.record_sink_payloads".to_owned(),
        cell_sink_payload_count,
    );
    operation_counts.insert(
        "write_cells.record_sink_yaml_bytes".to_owned(),
        cell_sink_yaml_bytes,
    );
    operation_counts.insert(
        "write_cells.structured_cell_payloads".to_owned(),
        structured_cell_payload_count,
    );

    let btd4_started = Instant::now();
    let btd4_output_path = if let Some(writer) = btd4_writer.take() {
        writer
            .finish(Path::new(&options.btd4_output_path))
            .map_err(AuthoringEmitError::Message)?;
        if let Some(record) = btd4_cache_key
            .as_deref()
            .and_then(|key| btd4_cache_record(key, Path::new(&options.btd4_output_path)))
        {
            if let Some(parent) = btd4_key_path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&btd4_key_path, record)?;
        }
        Some(options.btd4_output_path.clone())
    } else if btd4_reused {
        Some(options.btd4_output_path.clone())
    } else {
        None
    };
    push_timing(&mut timings, "write_btd4_sidecar", btd4_started);
    let btd4_verify_started = Instant::now();
    let btd4_verify_path = match &btd4_output_path {
        Some(path) => Some(verify_emitted_btd4(
            Path::new(path),
            &diagnostics_dir,
            &world_editor_id,
            &emitted_textures,
            &water_cells,
        )?),
        None => None,
    };
    push_timing(&mut timings, "verify_btd4_sidecar", btd4_verify_started);

    let heightmap_started = Instant::now();
    let (
        heightmap_output_path,
        heightmap_preview_path,
        heightmap_stats_path,
        heightmap_cell_0_0_output_path,
        heightmap_cell_0_0_preview_path,
        heightmap_cell_0_0_stats_path,
    ) = if options.export_heightmap {
        let heightmap = north_up_heightmap_grid(&target_heights);
        let path = if options.heightmap_output_path.is_empty() {
            diagnostics_dir.join(format!(
                "{}_heightmap_r32f.dds",
                options.worldspace_editor_id
            ))
        } else {
            PathBuf::from(&options.heightmap_output_path)
        };
        let stats_path = path.with_file_name(format!("{}_Stats.txt", options.worldspace_editor_id));
        let full_paths = write_heightmap_files(
            &path,
            &path.with_extension("bmp"),
            &stats_path,
            &options.worldspace_editor_id,
            id_plan.world_form_id,
            &heightmap,
        )?;

        let cell_paths = if source_range_contains_cell(&options, 0, 0) {
            let cell_offset_x = usize::try_from(0 - options.source_min_x).map_err(|_| {
                AuthoringEmitError::Message("cell 0,0 x offset overflow".to_string())
            })?;
            let cell_offset_y = usize::try_from(0 - options.source_min_y).map_err(|_| {
                AuthoringEmitError::Message("cell 0,0 y offset overflow".to_string())
            })?;
            let cell_heightmap =
                north_up_cell_heightmap_grid(&target_heights, cell_offset_x, cell_offset_y);
            let cell_path = path.with_file_name(format!(
                "{}_Cell_X{}_Y{}_heightmap_r32f.dds",
                options.worldspace_editor_id,
                coordinate_token(0),
                coordinate_token(0)
            ));
            let cell_stats_path = cell_path.with_file_name(format!(
                "{}_Cell_X{}_Y{}_Stats.txt",
                options.worldspace_editor_id,
                coordinate_token(0),
                coordinate_token(0)
            ));
            Some(write_heightmap_files(
                &cell_path,
                &cell_path.with_extension("bmp"),
                &cell_stats_path,
                &options.worldspace_editor_id,
                id_plan.world_form_id,
                &cell_heightmap,
            )?)
        } else {
            None
        };
        (
            Some(full_paths.output_path),
            Some(full_paths.preview_path),
            Some(full_paths.stats_path),
            cell_paths.as_ref().map(|paths| paths.output_path.clone()),
            cell_paths.as_ref().map(|paths| paths.preview_path.clone()),
            cell_paths.map(|paths| paths.stats_path),
        )
    } else {
        (None, None, None, None, None, None)
    };
    push_timing(&mut timings, "export_heightmaps", heightmap_started);
    let height_rms_error = if height_error_count == 0 {
        0.0
    } else {
        (height_error_sum / height_error_count as f64).sqrt() as f32
    };
    append_btd_cache_counts(
        &mut operation_counts,
        "btd_cache",
        btd_cache_before,
        btd.tile_cache_stats(),
    );
    operation_counts.insert(
        "btd_cache.prepared_source_reused".to_owned(),
        u64::from(reused_prepared_source),
    );

    let terrain_diagnostics = TerrainDiagnostics {
        height_rms_error,
        height_max_error,
        vhgt_delta_clamp_underflows: vhgt_delta_clamp_stats.underflows,
        vhgt_delta_clamp_overflows: vhgt_delta_clamp_stats.overflows,
        dropped_texture_layers,
        ground_cover_layers,
        no_ground_cover_layers,
        grass_ltex_variants: emitted_textures
            .iter()
            .filter(|texture| texture.converted.source_gcvr_form_key.is_some())
            .count() as u32,
        required_ltex_form_ids: required_ltex_form_ids.clone(),
        converted_texture_count,
        cells: cell_diagnostics,
    };
    let diagnostics = DiagnosticsReport {
        diagnostics: terrain_diagnostics,
        btd_path: options.btd_path.clone(),
        source_min_x: options.source_min_x,
        source_min_y: options.source_min_y,
        source_max_x: options.source_max_x,
        source_max_y: options.source_max_y,
        cells_written: cell_count,
        resample_mode: options.resample_mode.clone(),
        emit_textures: options.emit_textures,
        texture_manifest_path: options.texture_manifest_path.clone(),
        water_manifest_path: options.water_manifest_path.clone(),
        export_heightmap: options.export_heightmap,
        heightmap_output_path: heightmap_output_path.clone(),
        heightmap_preview_path: heightmap_preview_path.clone(),
        heightmap_stats_path: heightmap_stats_path.clone(),
        heightmap_cell_0_0_output_path: heightmap_cell_0_0_output_path.clone(),
        heightmap_cell_0_0_preview_path: heightmap_cell_0_0_preview_path.clone(),
        heightmap_cell_0_0_stats_path: heightmap_cell_0_0_stats_path.clone(),
        operation_counts: operation_counts.clone(),
        timings: timings.clone(),
    };
    let diagnostics_started = Instant::now();
    fs::write(
        &diagnostics_path,
        serde_json::to_string_pretty(&diagnostics)?,
    )?;
    push_timing(&mut timings, "write_diagnostics", diagnostics_started);
    push_timing(&mut timings, "total", total_started);

    let report = ConvertReport {
        status: "ok".to_string(),
        cells_written: cell_count,
        worldspace_editor_id: world_editor_id,
        authoring_dir: options.output_authoring_dir.clone(),
        diagnostics_path: diagnostics_path.display().to_string(),
        required_ltex_form_ids,
        height_rms_error,
        height_max_error,
        vhgt_delta_clamp_underflows: vhgt_delta_clamp_stats.underflows,
        vhgt_delta_clamp_overflows: vhgt_delta_clamp_stats.overflows,
        dropped_texture_layers,
        ground_cover_layers,
        no_ground_cover_layers,
        grass_ltex_variants: emitted_textures
            .iter()
            .filter(|texture| texture.converted.source_gcvr_form_key.is_some())
            .count() as u32,
        converted_texture_count,
        btd4_output_path,
        btd4_verify_path,
        layers_recovered: btd4_layers_recovered,
        heightmap_output_path,
        heightmap_preview_path,
        heightmap_stats_path,
        heightmap_cell_0_0_output_path,
        heightmap_cell_0_0_preview_path,
        heightmap_cell_0_0_stats_path,
        quadrant_base_split: global_blend.quadrant_base_split_count(),
        operation_counts,
        timings,
    };
    Ok(ConvertOutput {
        report,
        authoring: authoring_output.finish(),
    })
}

fn load_converted_textures(
    options: &ConvertOptions,
) -> Result<Vec<ConvertedTerrainTexture>, AuthoringEmitError> {
    if !options.emit_textures || options.texture_manifest_path.is_empty() {
        return Ok(Vec::new());
    }
    let manifest_text = source_vfs::read_to_string(&options.texture_manifest_path)?;
    let manifest: TextureManifest = serde_json::from_str(&manifest_text)?;
    crate::texture_bridge::plan_required_textures(&manifest).map_err(AuthoringEmitError::Message)
}

/// Every GCVR in a BTD's ground-cover table (`XXXXXX:SeventySix.esm`), in table order.
pub fn btd_ground_cover_form_keys(btd_path: &str) -> Result<Vec<String>, AuthoringEmitError> {
    let btd = BtdFile::open(btd_path)?;
    let header = btd.header();
    Ok((0..header.gcvr_count)
        .filter_map(|index| btd.ground_cover_form_id(index))
        .map(|form_id| source_ltex_form_key(form_id, header.is_starfield_layout))
        .collect())
}

fn load_ground_covers(
    options: &ConvertOptions,
) -> Result<Vec<crate::texture_bridge::GroundCoverManifest>, AuthoringEmitError> {
    if !options.emit_textures || options.texture_manifest_path.is_empty() {
        return Ok(Vec::new());
    }
    let manifest_text = source_vfs::read_to_string(&options.texture_manifest_path)?;
    let manifest: TextureManifest = serde_json::from_str(&manifest_text)?;
    Ok(manifest.ground_covers)
}

fn should_release_land_alpha_after_materialization(
    frame: SourceFrame,
    btd4_output_path: &str,
) -> bool {
    frame == SourceFrame::Starfield || btd4_output_path.is_empty()
}

fn load_source_texture_alpha_masks(
    options: &ConvertOptions,
) -> Result<TextureAlphaMasks, AuthoringEmitError> {
    if options.texture_manifest_path.is_empty() {
        return Ok(TextureAlphaMasks::default());
    }
    let manifest_text = source_vfs::read_to_string(&options.texture_manifest_path)?;
    let manifest: TextureManifest = serde_json::from_str(&manifest_text)?;
    let mut masks = TextureAlphaMasks::default();
    // Raw-bank-only bundles exist for the .btd4 source bank; LAND must blend as without it.
    for bundle in manifest.textures.into_iter().filter(|bundle| !bundle.raw_bank_only) {
        let Some(object_id) = object_id_from_source_form_key(&bundle.source_ltex_form_key) else {
            continue;
        };
        if masks.by_source_ltex_object_id.contains_key(&object_id) {
            continue;
        }
        masks.by_source_ltex_object_id.insert(
            object_id,
            load_source_texture_alpha_mask(Path::new(&bundle.diffuse_path))?,
        );
    }
    Ok(masks)
}

fn load_source_texture_alpha_mask(path: &Path) -> Result<TextureAlphaMask, AuthoringEmitError> {
    let file_len = source_vfs::len(path).map_err(|error| {
        AuthoringEmitError::Message(format!(
            "read terrain texture metadata {}: {error}",
            path.display()
        ))
    })?;
    let modified = source_vfs::modified(path).ok();
    let cache = SOURCE_TEXTURE_ALPHA_CACHE.get_or_init(Default::default);
    {
        let mut cache = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(mask) = cache.get(path, file_len, modified) {
            return Ok(mask);
        }
    }

    let image =
        directxtex_native::read_dds_rgba_image(path).map_err(AuthoringEmitError::Message)?;
    let mask = TextureAlphaMask {
        width: image.width as usize,
        height: image.height as usize,
        alpha: image
            .rgba
            .chunks_exact(4)
            .map(|pixel| pixel[3])
            .collect::<Vec<_>>()
            .into(),
    };

    let mut cache = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(cached) = cache.get(path, file_len, modified) {
        return Ok(cached);
    }
    cache.insert(path.to_path_buf(), file_len, modified, mask.clone());
    Ok(mask)
}

/// Hash of everything the `.btd4` bytes depend on. The sidecar never feeds the ESM, so a key matching the previous
/// run's reuses the file and skips the per-cell BTD4 work.
fn btd4_cache_key(
    options: &ConvertOptions,
    world_editor_id: &str,
    emitted_textures: &[EmittedTexture],
    plugin_names: &[String],
    grass_refs: &HashMap<u32, (u8, u32)>,
) -> Result<String, AuthoringEmitError> {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    env!("TERRAIN_SOURCE_HASH").hash(&mut hasher);
    file_stamp(Path::new(&options.btd_path))?.hash(&mut hasher);
    let manifest = source_vfs::read(&options.texture_manifest_path)?;
    manifest.hash(&mut hasher);
    let manifest: TextureManifest = serde_json::from_slice(&manifest)?;
    for bundle in manifest.textures.iter().filter(|bundle| !bundle.raw_bank_only) {
        file_stamp(Path::new(&bundle.diffuse_path))?.hash(&mut hasher);
    }
    (
        options.source_min_x,
        options.source_min_y,
        options.source_max_x,
        options.source_max_y,
        &options.plugin_name,
        world_editor_id,
    )
        .hash(&mut hasher);
    for texture in emitted_textures {
        (
            texture.txst_object_id,
            texture.ltex_object_id,
            &texture.grass_object_ids,
            format!("{:?}", texture.converted),
        )
            .hash(&mut hasher);
    }
    plugin_names.hash(&mut hasher);
    grass_refs.iter().collect::<BTreeMap<_, _>>().hash(&mut hasher);
    Ok(format!("{:016x}", hasher.finish()))
}

fn file_stamp(path: &Path) -> Result<(u64, Option<SystemTime>), AuthoringEmitError> {
    Ok((source_vfs::len(path)?, source_vfs::modified(path).ok()))
}

/// The key plus the sidecar's own stamp, so a sidecar replaced since the key was written misses.
fn btd4_cache_record(key: &str, btd4_path: &Path) -> Option<String> {
    let (len, modified) = file_stamp(btd4_path).ok()?;
    Some(format!("{key} {len} {modified:?}"))
}

/// `Terrain/` deploys loose wholesale, so the key sits beside it rather than in it.
fn btd4_cache_key_path(btd4_path: &Path) -> PathBuf {
    let name = format!("{}.key", btd4_path.file_name().unwrap_or_default().to_string_lossy());
    match btd4_path.parent().and_then(Path::parent) {
        Some(root) => root.join(".btd4_cache").join(name),
        None => btd4_path.with_file_name(name),
    }
}

/// Per-cell steps. They run on worker threads, so each is summed thread time, not wall time.
const CELL_STEP_NAMES: [&str; 9] = [
    "land_geometry",
    "land_vertex_colors",
    "btd4.dense_texture_ids",
    "btd4.gather_channels",
    "btd4.raw_terrain_patches",
    "btd4.grass_points",
    "btd4.add_cell",
    "land_texture_fields",
    "land_cell_payload",
];

fn push_timing(timings: &mut Vec<TimingEntry>, name: &str, started: Instant) {
    push_elapsed_timing(timings, name, started.elapsed());
}

fn push_elapsed_timing(timings: &mut Vec<TimingEntry>, name: &str, elapsed: Duration) {
    push_measured_timing(timings, name, elapsed.as_secs_f64());
}

fn push_measured_timing(timings: &mut Vec<TimingEntry>, name: &str, elapsed_seconds: f64) {
    timings.push(TimingEntry {
        name: name.to_owned(),
        elapsed_seconds: (elapsed_seconds * 1_000_000.0).round() / 1_000_000.0,
    });
}

fn append_btd_cache_counts(
    counts: &mut BTreeMap<String, u64>,
    prefix: &str,
    before: BtdTileCacheStats,
    after: BtdTileCacheStats,
) {
    counts.insert(
        format!("{prefix}.hits"),
        after.hits.saturating_sub(before.hits),
    );
    counts.insert(
        format!("{prefix}.misses"),
        after.misses.saturating_sub(before.misses),
    );
    counts.insert(format!("{prefix}.cached_tiles_start"), before.cached_tiles);
    counts.insert(format!("{prefix}.cached_tiles_end"), after.cached_tiles);
    counts.insert(
        format!("{prefix}.cached_payload_bytes_start"),
        before.cached_payload_bytes,
    );
    counts.insert(
        format!("{prefix}.cached_payload_bytes_end"),
        after.cached_payload_bytes,
    );
    counts.insert(
        format!("{prefix}.cached_height_payload_bytes_start"),
        before.cached_height_payload_bytes,
    );
    counts.insert(
        format!("{prefix}.cached_height_payload_bytes_end"),
        after.cached_height_payload_bytes,
    );
    counts.insert(
        format!("{prefix}.cached_land_alpha_payload_bytes_start"),
        before.cached_land_alpha_payload_bytes,
    );
    counts.insert(
        format!("{prefix}.cached_land_alpha_payload_bytes_end"),
        after.cached_land_alpha_payload_bytes,
    );
    counts.insert(
        format!("{prefix}.cached_ground_cover_payload_bytes_start"),
        before.cached_ground_cover_payload_bytes,
    );
    counts.insert(
        format!("{prefix}.cached_ground_cover_payload_bytes_end"),
        after.cached_ground_cover_payload_bytes,
    );
    counts.insert(
        format!("{prefix}.cached_vertex_color_payload_bytes_start"),
        before.cached_vertex_color_payload_bytes,
    );
    counts.insert(
        format!("{prefix}.cached_vertex_color_payload_bytes_end"),
        after.cached_vertex_color_payload_bytes,
    );
}

fn load_water_cells(
    options: &ConvertOptions,
) -> Result<HashMap<(i32, i32), WaterCell>, AuthoringEmitError> {
    if options.water_manifest_path.is_empty() {
        return Ok(HashMap::new());
    }
    let manifest_text = source_vfs::read_to_string(&options.water_manifest_path)?;
    let manifest: WaterManifest = serde_json::from_str(&manifest_text)?;
    let mut cells = HashMap::with_capacity(manifest.cells.len());
    for cell in manifest.cells {
        if !cell.height.is_finite() {
            return Err(AuthoringEmitError::Message(format!(
                "water height for cell ({}, {}) is not finite",
                cell.x, cell.y
            )));
        }
        cells.insert(
            (cell.x, cell.y),
            WaterCell {
                height: cell.height,
                water_object_id: cell
                    .water_object_id
                    .unwrap_or(manifest.default_water_object_id),
            },
        );
    }
    Ok(cells)
}

fn assign_texture_form_ids(
    first_texture_object_id: u32,
    converted: Vec<ConvertedTerrainTexture>,
    preserve_source_ids: bool,
    used_object_ids: &mut ObjectIdSet,
    mut window: Option<&mut WindowCursor>,
) -> Result<Vec<EmittedTexture>, AuthoringEmitError> {
    let mut emitted = Vec::with_capacity(converted.len());
    let mut next_object_id = first_texture_object_id;
    let mut txst_object_ids: HashMap<String, u32> = HashMap::new();
    let mut grass_object_ids_by_source: HashMap<String, u32> = HashMap::new();
    for texture in converted {
        let txst_key = txst_allocation_key(&texture);
        let txst_object_id = if let Some(object_id) = txst_object_ids.get(&txst_key).copied() {
            object_id
        } else {
            let object_id = preserved_or_allocated_object_id(
                &texture.source_txst_form_key,
                preserve_source_ids,
                &mut next_object_id,
                used_object_ids,
                window.as_deref_mut(),
                "TXST.terrain",
                &txst_identity(&texture),
            )?;
            txst_object_ids.insert(txst_key, object_id);
            object_id
        };
        let ltex_object_id = if texture.source_gcvr_form_key.is_some() {
            match window.as_deref_mut() {
                Some(window) => {
                    let gcvr = texture.source_gcvr_form_key.as_deref().unwrap_or_default();
                    window.take_keyed(used_object_ids, "LTEX.gcvr", &format!("{}|{}", texture.source_ltex_form_key.trim(), gcvr.trim()).to_ascii_lowercase())?
                }
                None => allocate_next_texture_object_id(&mut next_object_id, used_object_ids)?,
            }
        } else {
            preserved_or_allocated_object_id(
                &texture.source_ltex_form_key,
                preserve_source_ids,
                &mut next_object_id,
                used_object_ids,
                window.as_deref_mut(),
                "LTEX.terrain",
                &texture.source_ltex_form_key.trim().to_ascii_lowercase(),
            )?
        };
        let mut grass_object_ids = Vec::with_capacity(texture.grass.len());
        for grass in &texture.grass {
            let grass_key = normalize_source_form_key(&grass.source_form_key);
            let object_id =
                if let Some(object_id) = grass_object_ids_by_source.get(&grass_key).copied() {
                    object_id
                } else {
                    let object_id = preserved_or_allocated_object_id(
                        &grass.source_form_key,
                        preserve_source_ids,
                        &mut next_object_id,
                        used_object_ids,
                        window.as_deref_mut(),
                        "GRAS.terrain",
                        &grass.source_form_key.trim().to_ascii_lowercase(),
                    )?;
                    grass_object_ids_by_source.insert(grass_key, object_id);
                    object_id
                };
            grass_object_ids.push(object_id);
        }
        emitted.push(EmittedTexture {
            converted: texture,
            txst_object_id,
            ltex_object_id,
            grass_object_ids,
        });
    }
    Ok(emitted)
}

/// The source TXST's FormKey, else the four lowercase asset paths: what a TXST is made from, never an id.
fn txst_identity(texture: &ConvertedTerrainTexture) -> String {
    if normalize_source_form_key(&texture.source_txst_form_key) != "000000" {
        return texture.source_txst_form_key.trim().to_ascii_lowercase();
    }
    txst_allocation_key(texture)
}

fn txst_allocation_key(texture: &ConvertedTerrainTexture) -> String {
    let normalized_source = normalize_source_form_key(&texture.source_txst_form_key);
    if normalized_source != "000000" {
        return format!("source:{normalized_source}");
    }
    format!(
        "assets:{}|{}|{}|{}",
        texture.diffuse_rel_path.to_ascii_lowercase(),
        texture.normal_rel_path.to_ascii_lowercase(),
        texture.specgloss_rel_path.to_ascii_lowercase(),
        texture.glow_rel_path.to_ascii_lowercase()
    )
}

fn preserved_or_allocated_object_id(
    source_form_key: &str,
    preserve_source_ids: bool,
    next_object_id: &mut u32,
    used_object_ids: &mut ObjectIdSet,
    window: Option<&mut WindowCursor>,
    kind: &str,
    identity: &str,
) -> Result<u32, AuthoringEmitError> {
    if preserve_source_ids {
        if let Some(object_id) = object_id_from_source_form_key(source_form_key) {
            if used_object_ids.insert(object_id) {
                if window.is_none() && object_id >= *next_object_id {
                    *next_object_id = object_id.checked_add(1).ok_or_else(|| {
                        AuthoringEmitError::Message(
                            "texture form ID allocation overflow".to_string(),
                        )
                    })?;
                }
                return Ok(object_id);
            }
        }
    }
    match window {
        Some(window) => window.take_keyed(used_object_ids, kind, identity),
        None => allocate_next_texture_object_id(next_object_id, used_object_ids),
    }
}

fn allocate_next_texture_object_id(
    next_object_id: &mut u32,
    used_object_ids: &mut ObjectIdSet,
) -> Result<u32, AuthoringEmitError> {
    loop {
        let object_id = *next_object_id;
        *next_object_id = next_object_id.checked_add(1).ok_or_else(|| {
            AuthoringEmitError::Message("texture form ID allocation overflow".to_string())
        })?;
        if used_object_ids.insert(object_id) {
            return Ok(object_id);
        }
    }
}

fn object_id_from_source_form_key(value: &str) -> Option<u32> {
    for object in value.split([':', '@']) {
        let object = object.trim();
        let object = object.strip_prefix("0x").unwrap_or(object);
        if object.is_empty() {
            continue;
        }
        if let Ok(parsed) = u32::from_str_radix(object, 16) {
            return Some(parsed & 0x00FF_FFFF);
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SourceTextureUsageKey {
    ltex: String,
    gcvr: Option<String>,
}

fn index_textures_by_source_usage(
    textures: &[EmittedTexture],
) -> HashMap<SourceTextureUsageKey, &EmittedTexture> {
    let mut result = HashMap::new();
    for texture in textures {
        result.insert(
            SourceTextureUsageKey {
                ltex: normalize_source_form_key(&texture.converted.source_ltex_form_key),
                gcvr: texture
                    .converted
                    .source_gcvr_form_key
                    .as_deref()
                    .map(normalize_source_form_key),
            },
            texture,
        );
    }
    // A layer that only exists with its ground cover is also the plain layer.
    for texture in textures {
        let ltex = normalize_source_form_key(&texture.converted.source_ltex_form_key);
        result.entry(SourceTextureUsageKey { ltex, gcvr: None }).or_insert(texture);
    }
    result
}

/// The `.btd4` plugin table and, for each emitted GRAS the terrain import replaces with a
/// target-game record, that record as (plugin index, object id). Index 0 is the output plugin.
fn btd4_grass_targets(
    textures: &[EmittedTexture],
    output_plugin_name: &str,
) -> (Vec<String>, HashMap<u32, (u8, u32)>) {
    let mut plugin_names = vec![output_plugin_name.to_owned()];
    let mut targets = Vec::new();
    for texture in textures {
        for (grass, object_id) in texture.converted.grass.iter().zip(&texture.grass_object_ids) {
            if let Some((plugin, target_id)) =
                grass.target_form_key.as_deref().and_then(parse_target_form_key)
            {
                targets.push((*object_id, plugin, target_id));
            }
        }
    }
    let mut extra = targets
        .iter()
        .map(|(_, plugin, _)| plugin.clone())
        .filter(|plugin| !plugin.eq_ignore_ascii_case(output_plugin_name))
        .collect::<Vec<_>>();
    extra.sort_by_key(|plugin| plugin.to_ascii_lowercase());
    extra.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    plugin_names.extend(extra);
    let refs = targets
        .into_iter()
        .map(|(object_id, plugin, target_id)| {
            let index = plugin_names
                .iter()
                .position(|name| name.eq_ignore_ascii_case(&plugin))
                .expect("target plugin is in the table");
            (object_id, (index as u8, target_id))
        })
        .collect();
    (plugin_names, refs)
}

/// `0BA520:Fallout4.esm` (either order) -> (`Fallout4.esm`, 0x0BA520).
fn parse_target_form_key(key: &str) -> Option<(String, u32)> {
    let (left, right) = key.split_once(':')?;
    let hex = |text: &str| u32::from_str_radix(text.trim(), 16).ok().map(|id| id & 0x00FF_FFFF);
    match (hex(left), hex(right)) {
        (Some(id), _) if right.contains('.') => Some((right.trim().to_owned(), id)),
        (_, Some(id)) if left.contains('.') => Some((left.trim().to_owned(), id)),
        _ => None,
    }
}

fn index_grass_by_source_gcvr(textures: &[EmittedTexture]) -> HashMap<u32, Vec<u32>> {
    let mut result = HashMap::<u32, Vec<u32>>::new();
    let mut add = |source_gcvr: u32, object_id: u32| {
        let grass = result.entry(source_gcvr).or_default();
        if !grass.contains(&object_id) {
            grass.push(object_id);
            grass.sort_unstable();
        }
    };
    for texture in textures {
        if let Some(source_gcvr) = texture
            .converted
            .source_gcvr_form_key
            .as_deref()
            .and_then(object_id_from_source_form_key)
        {
            for object_id in &texture.grass_object_ids {
                add(source_gcvr, *object_id);
            }
        }
        // Plain LTEX bundles carry GCVR grass with the placing GCVRs on each entry.
        for (grass, object_id) in texture.converted.grass.iter().zip(&texture.grass_object_ids) {
            for source_gcvr in grass
                .source_gcvr_form_keys
                .iter()
                .filter_map(|key| object_id_from_source_form_key(key))
            {
                add(source_gcvr, *object_id);
            }
        }
    }
    result
}

fn collect_required_ltex_form_ids(
    btd: &mut BtdFile,
    options: &ConvertOptions,
) -> Result<Vec<String>, AuthoringEmitError> {
    let usages = collect_required_texture_usages(btd, options)?;
    let mut required = BTreeSet::new();
    for usage in usages {
        required.insert(usage.ltex_form_key);
    }
    Ok(required.into_iter().collect())
}

fn collect_required_texture_usages(
    btd: &mut BtdFile,
    options: &ConvertOptions,
) -> Result<Vec<RequiredTextureUsage>, AuthoringEmitError> {
    let cells_x = cell_span(options.source_min_x, options.source_max_x)?;
    let cells_y = cell_span(options.source_min_y, options.source_max_y)?;
    let source_alpha_masks = load_source_texture_alpha_masks(options)?;
    let blend = GlobalLandscapeBlend::build(
        btd,
        options.source_min_x,
        options.source_min_y,
        cells_x,
        cells_y,
        &source_alpha_masks,
    )?;
    let mut required_source_ltex_object_ids = BTreeSet::new();
    for cell_y in options.source_min_y..=options.source_max_y {
        for cell_x in options.source_min_x..=options.source_max_x {
            for quadrant in 0..4 {
                let Some(quadrant_blend) = blend
                    .serialize_quadrant(cell_x, cell_y, quadrant)
                    .map_err(AuthoringEmitError::Message)?
                else {
                    continue;
                };
                required_source_ltex_object_ids.insert(quadrant_blend.base_source_ltex_object_id);
                required_source_ltex_object_ids
                    .extend(quadrant_blend.alpha_source_ltex_object_ids.iter().copied());
            }
        }
    }
    include_raw_source_bank_ids(btd, options, &mut required_source_ltex_object_ids);
    texture_usages_for_required_ids(btd, options, &required_source_ltex_object_ids)
}

fn collect_required_texture_usages_lightweight_profiled(
    btd: &mut BtdFile,
    options: &ConvertOptions,
) -> Result<RequiredTextureUsageProfile, AuthoringEmitError> {
    let mut timings = Vec::new();
    let mut operation_counts = BTreeMap::new();
    let cells_x = cell_span(options.source_min_x, options.source_max_x)?;
    let cells_y = cell_span(options.source_min_y, options.source_max_y)?;
    let source_alpha_started = Instant::now();
    let source_alpha_masks = load_source_texture_alpha_masks(options)?;
    push_timing(
        &mut timings,
        "load_source_texture_alpha_masks_exclusive",
        source_alpha_started,
    );
    let (mut required_source_ltex_object_ids, blend_profile) =
        collect_required_source_ltex_object_ids_profiled(
            btd,
            options.source_min_x,
            options.source_min_y,
            cells_x,
            cells_y,
            &source_alpha_masks,
        )?;
    push_measured_timing(
        &mut timings,
        "sample_quantize_and_summarize_vertices_exclusive",
        blend_profile.sample_and_summarize_seconds,
    );
    push_measured_timing(
        &mut timings,
        "collect_quadrant_bases_exclusive",
        blend_profile.quadrant_bases_seconds,
    );
    push_measured_timing(
        &mut timings,
        "edge_retention_and_texture_selection_exclusive",
        blend_profile.retention_and_selection_seconds,
    );
    operation_counts.insert(
        "global_blend.expected_global_vertices".to_owned(),
        blend_profile.global_vertex_count,
    );
    operation_counts.insert(
        "global_blend.expected_source_sample_selections".to_owned(),
        blend_profile.source_sample_selection_count,
    );
    operation_counts.insert(
        "global_blend.expected_quadrants".to_owned(),
        blend_profile.quadrant_count,
    );

    let resolve_usages_started = Instant::now();
    let record_usages = texture_usages_for_required_ids(btd, options, &required_source_ltex_object_ids)?;
    include_raw_source_bank_ids(btd, options, &mut required_source_ltex_object_ids);
    let usages = texture_usages_for_required_ids(btd, options, &required_source_ltex_object_ids)?;
    push_timing(
        &mut timings,
        "resolve_texture_usages_exclusive",
        resolve_usages_started,
    );
    operation_counts.insert(
        "required_source_ltex_object_ids".to_owned(),
        required_source_ltex_object_ids.len() as u64,
    );
    operation_counts.insert("resolved_texture_usages".to_owned(), usages.len() as u64);
    Ok(RequiredTextureUsageProfile {
        usages,
        record_usages,
        timings,
        operation_counts,
    })
}

fn include_raw_source_bank_ids(btd: &BtdFile, options: &ConvertOptions, required: &mut BTreeSet<u32>) {
    if !options.btd4_output_path.is_empty() && !btd.header().is_starfield_layout {
        required.extend((0..btd.header().ltex_count).filter_map(|index| btd.land_texture_form_id(index)).map(|id| id & 0x00ff_ffff));
    }
}

fn raw_material_bank(btd: &BtdFile, options: &ConvertOptions) -> Result<Option<Vec<u8>>, AuthoringEmitError> {
    if options.btd4_output_path.is_empty() || btd.header().is_starfield_layout || btd.header().ltex_count == 0 { return Ok(None); }
    if options.texture_manifest_path.is_empty() {
        return Err(AuthoringEmitError::Message("FO76 BTD4 requires a texture manifest; regenerate terrain textures together with LAND/BTD4".into()));
    }
    let manifest: TextureManifest = serde_json::from_str(&source_vfs::read_to_string(&options.texture_manifest_path)?)?;
    if !manifest.textures.iter().any(|bundle| bundle.raw_source_prefix.is_some()) {
        return Err(AuthoringEmitError::Message("FO76 BTD4 requires raw terrain source data; regenerate terrain textures together with LAND/BTD4".into()));
    }
    let mut materials = Vec::with_capacity(btd.header().ltex_count);
    for ordinal in 0..btd.header().ltex_count {
        let id = btd.land_texture_form_id(ordinal).unwrap();
        let bundle = manifest.textures.iter().find(|bundle|
            bundle.source_gcvr_form_key.is_none() && object_id_from_source_form_key(&bundle.source_ltex_form_key) == Some(id & 0x00ff_ffff))
            .ok_or_else(|| AuthoringEmitError::Message(format!("raw terrain bank is missing source LTEX {id:08X}")))?;
        let prefix = bundle.raw_source_prefix.as_deref().ok_or_else(|| AuthoringEmitError::Message("raw terrain bundle has no source-copy prefix".into()))?;
        let expected = format!("{}_source", bundle.output_prefix.trim().replace('\\', "/"));
        if prefix != expected { return Err(AuthoringEmitError::Message("raw terrain bundle prefix disagrees with texture job".into())); }
        materials.push(crate::raw_terrain::MaterialSource {
            source_ltex_form_id: id,
            rows: bundle.raw_material_rows.ok_or_else(|| AuthoringEmitError::Message("raw terrain bundle has no native material rows".into()))?,
            textures: ["d", "n", "l", "r"].map(|map| format!("{prefix}_{map}.dds")),
        });
    }
    crate::raw_terrain::encode_bank(&materials).map(Some).map_err(AuthoringEmitError::Message)
}

fn texture_usages_for_required_ids(
    btd: &BtdFile,
    options: &ConvertOptions,
    required_source_ltex_object_ids: &BTreeSet<u32>,
) -> Result<Vec<RequiredTextureUsage>, AuthoringEmitError> {
    let is_starfield_layout = btd.header().is_starfield_layout;
    let mut usages = required_source_ltex_object_ids
        .iter()
        .copied()
        .map(|object_id| RequiredTextureUsage {
            ltex_form_key: source_ltex_form_key(object_id, is_starfield_layout),
            ground_cover_form_key: None,
        })
        .collect::<BTreeSet<_>>();

    if btd.header().gcvr_count == 0 {
        return Ok(usages.into_iter().collect());
    }

    for cell_y in options.source_min_y..=options.source_max_y {
        for cell_x in options.source_min_x..=options.source_max_x {
            let set = btd.cell_texture_set(cell_x, cell_y)?;
            for quad in &set.quadrants {
                add_ground_cover_usage_for_layer(
                    btd,
                    &required_source_ltex_object_ids,
                    quad.base,
                    quad.base_source_slot,
                    &quad.ground_cover,
                    &mut usages,
                );
                for (texture_index, source_slot) in quad
                    .additional
                    .iter()
                    .zip(quad.additional_source_slots.iter())
                {
                    add_ground_cover_usage_for_layer(
                        btd,
                        &required_source_ltex_object_ids,
                        *texture_index,
                        *source_slot,
                        &quad.ground_cover,
                        &mut usages,
                    );
                }
            }
        }
    }

    Ok(usages.into_iter().collect())
}

fn add_ground_cover_usage_for_layer(
    btd: &BtdFile,
    required_source_ltex_object_ids: &BTreeSet<u32>,
    texture_index: Option<u8>,
    source_slot: Option<u8>,
    ground_cover: &[Option<u8>; 8],
    usages: &mut BTreeSet<RequiredTextureUsage>,
) {
    let Some(texture_index) = texture_index else {
        return;
    };
    let Some(source_slot) = source_slot else {
        return;
    };
    let Some(source_ltex_object_id) = btd
        .land_texture_form_id(texture_index as usize)
        .map(|form_id| form_id & 0x00FF_FFFF)
    else {
        return;
    };
    if !required_source_ltex_object_ids.contains(&source_ltex_object_id) {
        return;
    }
    let Some(ground_cover_index) = ground_cover.get(source_slot as usize).copied().flatten() else {
        return;
    };
    let Some(ground_cover_object_id) = btd
        .ground_cover_form_id(ground_cover_index as usize)
        .map(|form_id| form_id & 0x00FF_FFFF)
    else {
        return;
    };
    usages.insert(RequiredTextureUsage {
        ltex_form_key: source_ltex_form_key(
            source_ltex_object_id,
            btd.header().is_starfield_layout,
        ),
        ground_cover_form_key: Some(source_ltex_form_key(
            ground_cover_object_id,
            btd.header().is_starfield_layout,
        )),
    });
}

fn resolve_full_extent_sentinel(options: &mut ConvertOptions, header: &BtdHeader) {
    if options.source_max_x != -1 || options.source_max_y != -1 {
        return;
    }
    match SourceFrame::for_header(header) {
        SourceFrame::Fo76Identity => {
            options.source_min_x = header.cell_min_x;
            options.source_min_y = header.cell_min_y;
            options.source_max_x = header.cell_max_x;
            options.source_max_y = header.cell_max_y;
        }
        // Under Starfield, source_min/max_x/y are FO4 cell coordinates, not SF cell indices: fill from the FO4 window
        // covering the BTD's full SF extent.
        SourceFrame::Starfield => {
            let (min_x, max_x) =
                crate::sf_frame::fo4_cell_range(header.cell_min_x, header.cell_max_x);
            let (min_y, max_y) =
                crate::sf_frame::fo4_cell_range(header.cell_min_y, header.cell_max_y);
            options.source_min_x = min_x;
            options.source_max_x = max_x;
            options.source_min_y = min_y;
            options.source_max_y = max_y;
        }
    }
}

fn validate_range(options: &ConvertOptions) -> Result<(), AuthoringEmitError> {
    if options.source_min_x > options.source_max_x || options.source_min_y > options.source_max_y {
        return Err(AuthoringEmitError::Message(
            "source min coordinates must be <= source max coordinates".to_string(),
        ));
    }
    Ok(())
}

fn validate_btd_bounds(btd: &BtdFile, options: &ConvertOptions) -> Result<(), AuthoringEmitError> {
    let header = btd.header();
    let (min_x, max_x, min_y, max_y) = match SourceFrame::for_header(header) {
        SourceFrame::Fo76Identity => (
            header.cell_min_x,
            header.cell_max_x,
            header.cell_min_y,
            header.cell_max_y,
        ),
        SourceFrame::Starfield => {
            let (min_x, max_x) =
                crate::sf_frame::fo4_cell_range(header.cell_min_x, header.cell_max_x);
            let (min_y, max_y) =
                crate::sf_frame::fo4_cell_range(header.cell_min_y, header.cell_max_y);
            (min_x, max_x, min_y, max_y)
        }
    };
    if options.source_min_x < min_x
        || options.source_max_x > max_x
        || options.source_min_y < min_y
        || options.source_max_y > max_y
    {
        return Err(AuthoringEmitError::Message(format!(
            "requested cell range ({}, {})..({}, {}) is outside BTD bounds ({}, {})..({}, {})",
            options.source_min_x,
            options.source_min_y,
            options.source_max_x,
            options.source_max_y,
            min_x,
            min_y,
            max_x,
            max_y
        )));
    }
    Ok(())
}

fn parse_resample_mode(mode: &str) -> Result<ResampleMode, AuthoringEmitError> {
    match mode {
        "sample4" => Ok(ResampleMode::Sample4),
        "weighted" => Ok(ResampleMode::Weighted),
        "feature" => Ok(ResampleMode::Feature),
        "lanczos" => Ok(ResampleMode::Lanczos),
        other => Err(AuthoringEmitError::Message(format!(
            "unsupported resample mode: {other}"
        ))),
    }
}

fn prepare_fo76_lanczos_heights(
    btd: &mut BtdFile,
    options: &ConvertOptions,
) -> Result<Option<TargetHeightGrid>, AuthoringEmitError> {
    // BTD4 needs the original u16 tiles after LAND resampling. Keep them decoded once.
    if btd.header().is_starfield_layout || options.resample_mode != "lanczos" || !options.btd4_output_path.is_empty() {
        return Ok(None);
    }
    let cells_x = cell_span(options.source_min_x, options.source_max_x)?;
    let cells_y = cell_span(options.source_min_y, options.source_max_y)?;
    let mut cache =
        SourceCellCache::new(btd.header(), options, cells_x, cells_y, SourceFrame::Fo76Identity)?;
    build_target_height_grid(btd, options, cells_x, cells_y, ResampleMode::Lanczos, &mut cache).map(Some)
}

fn build_target_height_grid(
    btd: &mut BtdFile,
    options: &ConvertOptions,
    cells_x: usize,
    cells_y: usize,
    mode: ResampleMode,
    source_cache: &mut SourceCellCache,
) -> Result<TargetHeightGrid, AuthoringEmitError> {
    let width = cells_x
        .checked_mul(LAND_CELL_INTERVALS)
        .and_then(|value| value.checked_add(1))
        .ok_or_else(|| AuthoringEmitError::Message("target grid width overflow".to_string()))?;
    let height = cells_y
        .checked_mul(LAND_CELL_INTERVALS)
        .and_then(|value| value.checked_add(1))
        .ok_or_else(|| AuthoringEmitError::Message("target grid height overflow".to_string()))?;
    let len = width
        .checked_mul(height)
        .ok_or_else(|| AuthoringEmitError::Message("target grid size overflow".to_string()))?;
    let max_vec_elements = isize::MAX as usize / std::mem::size_of::<f32>();
    if len > max_vec_elements {
        return Err(AuthoringEmitError::Message(
            "target grid exceeds Vec allocation limit".to_string(),
        ));
    }

    if matches!(mode, ResampleMode::Lanczos) {
        return match source_cache.frame {
            SourceFrame::Fo76Identity => build_fo76_lanczos_height_grid(
                btd, source_cache, width, height, options.btd4_output_path.is_empty(),
            ),
            SourceFrame::Starfield => build_starfield_lanczos_height_grid(btd, source_cache, width, height),
        };
    }
    let mut values = Vec::with_capacity(len);
    for target_y in 0..height {
        let source_y = target_y
            .saturating_mul(4)
            .min(source_cache.source_height - 1);
        let source_cell_y = options
            .source_min_y
            .checked_add(usize_to_i32(source_y / CELL_SOURCE_SAMPLES)?)
            .ok_or_else(|| {
                AuthoringEmitError::Message("source cell y coordinate overflow".to_string())
            })?;
        source_cache.retain_neighbor_rows(source_cell_y);
        for target_x in 0..width {
            let height = match mode {
                ResampleMode::Sample4 => {
                    sample4_target_height(btd, source_cache, target_x, target_y)?
                }
                ResampleMode::Weighted => {
                    weighted_target_height(btd, source_cache, target_x, target_y)?
                }
                ResampleMode::Feature => {
                    feature_target_height(btd, source_cache, target_x, target_y)?
                }
                ResampleMode::Lanczos => {
                    lanczos_target_height(btd, source_cache, target_x, target_y)?
                }
            };
            values.push(height);
        }
    }

    Ok(TargetHeightGrid {
        width,
        height,
        values,
    })
}

fn build_fo76_lanczos_height_grid(
    btd: &mut BtdFile,
    source_cache: &mut SourceCellCache,
    width: usize,
    height: usize,
    stream_height_tiles: bool,
) -> Result<TargetHeightGrid, AuthoringEmitError> {
    let kernel = lanczos2_kernel();
    let taps = |target: usize, extent: usize| -> [usize; LANCZOS2_TAPS] {
        std::array::from_fn(|index| {
            let unshifted = clamp_offset_index(
                target.saturating_mul(4),
                index as isize - LANCZOS2_REACH,
                extent,
            );
            (unshifted + crate::fo4_frame::HALF_CELL_SAMPLES).min(extent - 1)
        })
    };
    let x_taps: Vec<_> = (0..width)
        .map(|x| taps(x, source_cache.source_width))
        .collect();
    let mut rows: HashMap<usize, Vec<f32>> = HashMap::new();
    let mut values = Vec::with_capacity(width * height);
    let mut load_time = std::time::Duration::ZERO;
    let mut sample_time = std::time::Duration::ZERO;
    let last_cell_x = source_cache.source_min_x
        + usize_to_i32(source_cache.source_width / CELL_SOURCE_SAMPLES - 1)?;
    let mut last_prefetched_row = None;
    for target_y in 0..height {
        let ys = taps(target_y, source_cache.source_height);
        let started = Instant::now();
        let last_cell_y = source_cache.source_min_y
            + usize_to_i32(ys[LANCZOS2_TAPS - 1] / CELL_SOURCE_SAMPLES)?;
        if stream_height_tiles && last_prefetched_row != Some(last_cell_y) {
            let first_cell_y = source_cache.source_min_y + usize_to_i32(ys[0] / CELL_SOURCE_SAMPLES)?;
            btd.release_heights_before_cell_row(i64::from(first_cell_y));
            btd.prefetch_height_tiles(
                source_cache.source_min_x,
                last_cell_x,
                &[first_cell_y, last_cell_y],
            );
            last_prefetched_row = Some(last_cell_y);
        }
        rows.retain(|y, _| ys.contains(y));
        let center_cell_y = source_cache
            .source_min_y
            .checked_add(usize_to_i32(ys[LANCZOS2_TAPS / 2] / CELL_SOURCE_SAMPLES)?)
            .ok_or_else(|| {
                AuthoringEmitError::Message("source cell y coordinate overflow".into())
            })?;
        source_cache.retain_neighbor_rows(center_cell_y);
        for y in ys {
            if rows.contains_key(&y) {
                continue;
            }
            let cell_y = source_cache
                .source_min_y
                .checked_add(usize_to_i32(y / CELL_SOURCE_SAMPLES)?)
                .ok_or_else(|| {
                    AuthoringEmitError::Message("source cell y coordinate overflow".into())
                })?;
            let mut row = Vec::with_capacity(source_cache.source_width);
            for cell_offset_x in 0..source_cache.source_width / CELL_SOURCE_SAMPLES {
                let cell_x = source_cache
                    .source_min_x
                    .checked_add(usize_to_i32(cell_offset_x)?)
                    .ok_or_else(|| {
                        AuthoringEmitError::Message("source cell x coordinate overflow".into())
                    })?;
                let start = (y % CELL_SOURCE_SAMPLES) * CELL_SOURCE_SAMPLES;
                row.extend_from_slice(
                    &source_cache.cell_values(btd, cell_x, cell_y)?
                        [start..start + CELL_SOURCE_SAMPLES],
                );
            }
            rows.insert(y, row);
        }
        load_time += started.elapsed();
        let started = Instant::now();
        let source_rows: [&[f32]; LANCZOS2_TAPS] =
            std::array::from_fn(|index| rows[&ys[index]].as_slice());
        let row: Vec<f32> = x_taps
            .par_iter()
            .map(|xs| {
                let mut weighted_sum = 0.0f64;
                let mut min_value = f32::INFINITY;
                let mut max_value = f32::NEG_INFINITY;
                for (ky, wy) in kernel.iter().enumerate() {
                    for (kx, wx) in kernel.iter().enumerate() {
                        let value = source_rows[ky][xs[kx]];
                        min_value = min_value.min(value);
                        max_value = max_value.max(value);
                        weighted_sum += (wx * wy) as f64 * value as f64;
                    }
                }
                (weighted_sum as f32).clamp(min_value, max_value)
            })
            .collect();
        values.extend(row);
        sample_time += started.elapsed();
    }
    eprintln!(
        "[terrain_height_grid] frame=fo76 mode=lanczos vertices={} workers={} source_rows_ms={} resample_ms={}",
        values.len(),
        rayon::current_num_threads(),
        load_time.as_millis(),
        sample_time.as_millis()
    );
    if stream_height_tiles {
        btd.release_heights_before_cell_row(i64::MAX);
    }
    Ok(TargetHeightGrid {
        width,
        height,
        values,
    })
}

/// `lanczos_target_height`'s Starfield branch over the whole grid, bit for bit, with tap rows gathered once per target row.
fn build_starfield_lanczos_height_grid(
    btd: &mut BtdFile,
    source_cache: &mut SourceCellCache,
    width: usize,
    height: usize,
) -> Result<TargetHeightGrid, AuthoringEmitError> {
    let x_taps = source_cache
        .axis_taps_x
        .clone()
        .expect("Starfield frame must have precomputed axis_taps_x");
    let y_taps = source_cache
        .axis_taps_y
        .clone()
        .expect("Starfield frame must have precomputed axis_taps_y");
    if x_taps.len() != width || y_taps.len() != height {
        return Err(AuthoringEmitError::Message("Starfield axis taps do not match the target grid".into()));
    }
    let source_width = source_cache.source_width;
    let source_height = source_cache.source_height;
    let x_indices: Vec<[usize; crate::height_resample::SF_LANCZOS2_MAX_TAPS]> = x_taps
        .iter()
        .map(|tap| std::array::from_fn(|kx| clamp_absolute_index(tap.first + kx as i32, source_width)))
        .collect();
    let mut rows: HashMap<usize, Vec<f32>> = HashMap::new();
    let mut values = Vec::with_capacity(width * height);
    for tap_y in &y_taps {
        let count_y = tap_y.count as usize;
        let ys: Vec<usize> =
            (0..count_y).map(|ky| clamp_absolute_index(tap_y.first + ky as i32, source_height)).collect();
        rows.retain(|y, _| ys.contains(y));
        if let Some(&center_y) = ys.get(count_y / 2) {
            let center_cell_y = source_cache
                .source_min_y
                .checked_add(usize_to_i32(center_y / CELL_SOURCE_SAMPLES)?)
                .ok_or_else(|| AuthoringEmitError::Message("source cell y coordinate overflow".into()))?;
            source_cache.retain_neighbor_rows(center_cell_y);
        }
        for &y in &ys {
            if rows.contains_key(&y) {
                continue;
            }
            let cell_y = source_cache
                .source_min_y
                .checked_add(usize_to_i32(y / CELL_SOURCE_SAMPLES)?)
                .ok_or_else(|| AuthoringEmitError::Message("source cell y coordinate overflow".into()))?;
            let start = (y % CELL_SOURCE_SAMPLES) * CELL_SOURCE_SAMPLES;
            let mut row = Vec::with_capacity(source_width);
            for cell_offset_x in 0..source_width / CELL_SOURCE_SAMPLES {
                let cell_x = source_cache
                    .source_min_x
                    .checked_add(usize_to_i32(cell_offset_x)?)
                    .ok_or_else(|| AuthoringEmitError::Message("source cell x coordinate overflow".into()))?;
                row.extend_from_slice(
                    &source_cache.cell_values(btd, cell_x, cell_y)?[start..start + CELL_SOURCE_SAMPLES],
                );
            }
            rows.insert(y, row);
        }
        let source_rows: Vec<&[f32]> = ys.iter().map(|y| rows[y].as_slice()).collect();
        let row: Vec<f32> = x_taps
            .par_iter()
            .zip(&x_indices)
            .map(|(tap_x, xs)| {
                let mut weighted_sum = 0.0f64;
                let mut min_value = f32::INFINITY;
                let mut max_value = f32::NEG_INFINITY;
                for (ky, source_row) in source_rows.iter().enumerate() {
                    let wy = tap_y.weights[ky];
                    for kx in 0..tap_x.count as usize {
                        let value = source_row[xs[kx]];
                        min_value = min_value.min(value);
                        max_value = max_value.max(value);
                        weighted_sum += (tap_x.weights[kx] * wy) as f64 * value as f64;
                    }
                }
                (weighted_sum as f32).clamp(min_value, max_value)
            })
            .collect();
        values.extend(row);
    }
    Ok(TargetHeightGrid {
        width,
        height,
        values,
    })
}

fn north_up_heightmap_grid(grid: &TargetHeightGrid) -> TargetHeightGrid {
    let mut values = Vec::with_capacity(grid.values.len());
    for y in (0..grid.height).rev() {
        let row_start = y * grid.width;
        values.extend_from_slice(&grid.values[row_start..row_start + grid.width]);
    }

    TargetHeightGrid {
        width: grid.width,
        height: grid.height,
        values,
    }
}

fn north_up_cell_heightmap_grid(
    grid: &TargetHeightGrid,
    cell_offset_x: usize,
    cell_offset_y: usize,
) -> TargetHeightGrid {
    let values = extract_target_cell_heights(grid, cell_offset_x, cell_offset_y);
    let cell_grid = TargetHeightGrid {
        width: LAND_CELL_VERTICES,
        height: LAND_CELL_VERTICES,
        values,
    };
    north_up_heightmap_grid(&cell_grid)
}

fn write_heightmap_files(
    output_path: &Path,
    preview_path: &Path,
    stats_path: &Path,
    worldspace_editor_id: &str,
    world_form_id: u32,
    heightmap: &TargetHeightGrid,
) -> Result<HeightmapExportPaths, AuthoringEmitError> {
    let (height_min, height_max) = height_value_range(&heightmap.values)?;
    let normalized_heights = normalize_heightmap_values(&heightmap.values, height_min, height_max);
    crate::heightmap_dds::write_r32_float_dds(
        output_path,
        heightmap.width,
        heightmap.height,
        &normalized_heights,
    )?;
    crate::heightmap_dds::write_grayscale_bmp(
        preview_path,
        heightmap.width,
        heightmap.height,
        &normalized_heights,
    )?;
    write_heightmap_stats(
        stats_path,
        worldspace_editor_id,
        world_form_id,
        height_min,
        height_max,
    )?;
    Ok(HeightmapExportPaths {
        output_path: output_path.display().to_string(),
        preview_path: preview_path.display().to_string(),
        stats_path: stats_path.display().to_string(),
    })
}

fn source_range_contains_cell(options: &ConvertOptions, cell_x: i32, cell_y: i32) -> bool {
    options.source_min_x <= cell_x
        && cell_x <= options.source_max_x
        && options.source_min_y <= cell_y
        && cell_y <= options.source_max_y
}

fn height_value_range(values: &[f32]) -> Result<(f32, f32), AuthoringEmitError> {
    let mut min = f32::INFINITY;
    let mut max = f32::NEG_INFINITY;
    for value in values {
        if !value.is_finite() {
            return Err(AuthoringEmitError::Message(
                "heightmap values must be finite".to_string(),
            ));
        }
        min = min.min(*value);
        max = max.max(*value);
    }
    if values.is_empty() {
        return Err(AuthoringEmitError::Message(
            "heightmap values are empty".to_string(),
        ));
    }
    Ok((min, max))
}

fn normalize_heightmap_values(values: &[f32], min: f32, max: f32) -> Vec<f32> {
    let range = max - min;
    if range <= 0.0 {
        return vec![0.0; values.len()];
    }
    values
        .iter()
        .map(|value| ((*value - min) / range).clamp(0.0, 1.0))
        .collect()
}

fn write_heightmap_stats(
    path: &Path,
    worldspace_editor_id: &str,
    world_form_id: u32,
    height_min: f32,
    height_max: f32,
) -> Result<(), AuthoringEmitError> {
    let payload = format!(
        "Worldspace: {} [{}]\r\nMax height: {:.6}\r\nMin height: {:.6}\r\n",
        worldspace_editor_id,
        compact_form_id_hex(world_form_id),
        height_max,
        height_min
    );
    fs::write(path, payload)?;
    Ok(())
}

fn round_nonneg_index(value: f64) -> usize {
    value.round().max(0.0) as usize
}

fn sample4_target_height(
    btd: &mut BtdFile,
    source_cache: &mut SourceCellCache,
    target_x: usize,
    target_y: usize,
) -> Result<f32, AuthoringEmitError> {
    match source_cache.frame {
        SourceFrame::Fo76Identity => {
            source_cache.sample(btd, target_x.saturating_mul(4), target_y.saturating_mul(4))
        }
        SourceFrame::Starfield => {
            let x = round_nonneg_index(source_cache.starfield_center_x(target_x));
            let y = round_nonneg_index(source_cache.starfield_center_y(target_y));
            source_cache.sample(btd, x, y)
        }
    }
}

fn weighted_target_height(
    btd: &mut BtdFile,
    source_cache: &mut SourceCellCache,
    target_x: usize,
    target_y: usize,
) -> Result<f32, AuthoringEmitError> {
    let (center_x, center_y) = match source_cache.frame {
        SourceFrame::Fo76Identity => (
            target_x.saturating_mul(4) as f32,
            target_y.saturating_mul(4) as f32,
        ),
        SourceFrame::Starfield => (
            source_cache.starfield_center_x(target_x) as f32,
            source_cache.starfield_center_y(target_y) as f32,
        ),
    };
    let min_x = clamp_floor_index(center_x - 1.0, source_cache.source_width);
    let max_x = clamp_ceil_index(center_x + 2.0, source_cache.source_width);
    let min_y = clamp_floor_index(center_y - 1.0, source_cache.source_height);
    let max_y = clamp_ceil_index(center_y + 2.0, source_cache.source_height);

    let mut xs = [0usize; 25];
    let mut ys = [0usize; 25];
    let mut values = [0.0f32; 25];
    let mut count = 0usize;
    let mut min_value = f32::INFINITY;
    let mut max_value = f32::NEG_INFINITY;
    let mut sum = 0.0f32;

    for y in min_y..=max_y {
        for x in min_x..=max_x {
            let value = source_cache.sample(btd, x, y)?;
            xs[count] = x;
            ys[count] = y;
            values[count] = value;
            count += 1;
            min_value = min_value.min(value);
            max_value = max_value.max(value);
            sum += value;
        }
    }

    let mean = sum / count as f32;
    let variance = values[..count]
        .iter()
        .map(|value| {
            let diff = *value - mean;
            diff * diff
        })
        .sum::<f32>()
        / count as f32;
    let stddev = variance.sqrt();
    let mut weighted_sum = 0.0;
    let mut total_weight = 0.0;

    for i in 0..count {
        let value = values[i];
        let dx = xs[i] as f32 - center_x;
        let dy = ys[i] as f32 - center_y;
        let distance = (dx * dx + dy * dy).sqrt();
        let mut weight = 1.0 / (distance + 1.0);
        if stddev > 0.0 && (value - mean).abs() > stddev {
            weight *= 1.5;
        }
        weighted_sum += value * weight;
        total_weight += weight;
    }

    Ok((weighted_sum / total_weight).clamp(min_value, max_value))
}

fn feature_target_height(
    btd: &mut BtdFile,
    source_cache: &mut SourceCellCache,
    target_x: usize,
    target_y: usize,
) -> Result<f32, AuthoringEmitError> {
    let (center_x, center_y) = match source_cache.frame {
        SourceFrame::Fo76Identity => (
            target_x.saturating_mul(4) as f32,
            target_y.saturating_mul(4) as f32,
        ),
        SourceFrame::Starfield => (
            source_cache.starfield_center_x(target_x) as f32,
            source_cache.starfield_center_y(target_y) as f32,
        ),
    };
    let min_x = clamp_floor_index(center_x - 2.0, source_cache.source_width);
    let max_x = clamp_ceil_index(center_x + 2.0, source_cache.source_width);
    let min_y = clamp_floor_index(center_y - 2.0, source_cache.source_height);
    let max_y = clamp_ceil_index(center_y + 2.0, source_cache.source_height);

    let mut count = 0usize;
    let mut min_value = f32::INFINITY;
    let mut max_value = f32::NEG_INFINITY;
    let mut min_distance = f32::INFINITY;
    let mut max_distance = f32::INFINITY;
    let mut sum = 0.0f32;
    let mut weighted_sum = 0.0f32;
    let mut total_weight = 0.0f32;

    for y in min_y..=max_y {
        for x in min_x..=max_x {
            let value = source_cache.sample(btd, x, y)?;
            let dx = x as f32 - center_x;
            let dy = y as f32 - center_y;
            let distance = (dx * dx + dy * dy).sqrt();
            let weight = 1.0 / (distance + 1.0);
            if value < min_value {
                min_value = value;
                min_distance = distance;
            }
            if value > max_value {
                max_value = value;
                max_distance = distance;
            }
            sum += value;
            weighted_sum += value * weight;
            total_weight += weight;
            count += 1;
        }
    }

    let mean = sum / count as f32;
    let weighted = weighted_sum / total_weight;
    let relief = max_value - min_value;
    let high_centrality = 1.0 / (max_distance + 1.0);
    let low_centrality = 1.0 / (min_distance + 1.0);
    let (feature, centrality) =
        if (max_value - mean) * high_centrality >= (mean - min_value) * low_centrality {
            (max_value, high_centrality)
        } else {
            (min_value, low_centrality)
        };
    let blend = ((relief - 64.0) / 512.0).clamp(0.0, 1.0) * centrality;

    Ok((weighted * (1.0 - blend) + feature * blend).clamp(min_value, max_value))
}

/// Starfield twin of `clamp_offset_index`: takes an absolute (`AxisTap.first`-relative) sample index.
fn clamp_absolute_index(value: i32, extent: usize) -> usize {
    value.clamp(0, extent as i32 - 1) as usize
}

fn lanczos_target_height(
    btd: &mut BtdFile,
    source_cache: &mut SourceCellCache,
    target_x: usize,
    target_y: usize,
) -> Result<f32, AuthoringEmitError> {
    match source_cache.frame {
        SourceFrame::Fo76Identity => {
            let kernel = lanczos2_kernel();
            let center_x = target_x.saturating_mul(4);
            let center_y = target_y.saturating_mul(4);
            let mut weighted_sum = 0.0f64;
            let mut min_value = f32::INFINITY;
            let mut max_value = f32::NEG_INFINITY;

            for (ky, wy) in kernel.iter().enumerate() {
                let y = clamp_offset_index(
                    center_y,
                    ky as isize - LANCZOS2_REACH,
                    source_cache.source_height,
                );
                for (kx, wx) in kernel.iter().enumerate() {
                    let x = clamp_offset_index(
                        center_x,
                        kx as isize - LANCZOS2_REACH,
                        source_cache.source_width,
                    );
                    let value = source_cache.sample(btd, x, y)?;
                    min_value = min_value.min(value);
                    max_value = max_value.max(value);
                    weighted_sum += (wx * wy) as f64 * value as f64;
                }
            }

            // Clamp to the footprint range so negative-lobe ringing cannot exceed what the VHGT delta encode can represent.
            Ok((weighted_sum as f32).clamp(min_value, max_value))
        }
        // Starfield uses precomputed variable-width taps because the source/target ratio is SF_SAMPLES_PER_FO4_INTERVAL, not
        // the fixed 4 of the 15-tap kernel above. They come from the same `sf_frame` addressing as `starfield_center_x/y`.
        SourceFrame::Starfield => {
            let tap_x = source_cache
                .axis_taps_x
                .as_ref()
                .expect("Starfield frame must have precomputed axis_taps_x")[target_x]
                .clone();
            let tap_y = source_cache
                .axis_taps_y
                .as_ref()
                .expect("Starfield frame must have precomputed axis_taps_y")[target_y]
                .clone();
            let mut weighted_sum = 0.0f64;
            let mut min_value = f32::INFINITY;
            let mut max_value = f32::NEG_INFINITY;

            for ky in 0..tap_y.count as usize {
                let y = clamp_absolute_index(tap_y.first + ky as i32, source_cache.source_height);
                let wy = tap_y.weights[ky];
                for kx in 0..tap_x.count as usize {
                    let x =
                        clamp_absolute_index(tap_x.first + kx as i32, source_cache.source_width);
                    let wx = tap_x.weights[kx];
                    let value = source_cache.sample(btd, x, y)?;
                    min_value = min_value.min(value);
                    max_value = max_value.max(value);
                    weighted_sum += (wx * wy) as f64 * value as f64;
                }
            }

            Ok((weighted_sum as f32).clamp(min_value, max_value))
        }
    }
}

#[cfg(test)]
fn quantize_target_grid_to_vhgt_lattice(grid: &TargetHeightGrid) -> TargetHeightGrid {
    let Some(&origin) = grid.values.first() else {
        return grid.clone();
    };
    TargetHeightGrid {
        width: grid.width,
        height: grid.height,
        values: quantize_cell_heights_to_lattice(&grid.values, origin),
    }
}

/// Quantizes one cell's heights to the global VHGT lattice. Callers pass the global grid origin
/// (`grid.values[0]`) so the lattice is identical across cells.
fn quantize_cell_heights_to_lattice(heights: &[f32], origin: f32) -> Vec<f32> {
    heights
        .iter()
        .map(|height| origin + ((*height - origin) / VHGT_HEIGHT_STEP).round() * VHGT_HEIGHT_STEP)
        .collect()
}

fn extract_target_cell_heights(
    grid: &TargetHeightGrid,
    cell_offset_x: usize,
    cell_offset_y: usize,
) -> Vec<f32> {
    let base_x = cell_offset_x * LAND_CELL_INTERVALS;
    let base_y = cell_offset_y * LAND_CELL_INTERVALS;
    let mut heights = Vec::with_capacity(LAND_CELL_VERTICES * LAND_CELL_VERTICES);
    for y in 0..LAND_CELL_VERTICES {
        for x in 0..LAND_CELL_VERTICES {
            heights.push(grid.get(base_x + x, base_y + y));
        }
    }
    heights
}

fn build_land_vertex_colors(
    btd: &mut BtdFile,
    cell_x: i32,
    cell_y: i32,
) -> Result<Vec<u8>, AuthoringEmitError> {
    // Starfield BTDs have no vertex-colour LOD4 section.
    if btd.header().is_starfield_layout {
        return Ok(starfield_neutral_vertex_colors());
    }
    let (max_x, max_y) = (btd.header().cell_max_x, btd.header().cell_max_y);
    let colors = crate::fo4_frame::assemble_cell_grid(
        |cx, cy| btd.cell_terrain_color_u16(cx.min(max_x), cy.min(max_y), 0),
        cell_x,
        cell_y,
        None,
    )?;
    let mut out = Vec::with_capacity(LAND_CELL_VERTICES * LAND_CELL_VERTICES * 3);
    for y in 0..LAND_CELL_VERTICES {
        let source_y = (y * 4).min(CELL_SOURCE_SAMPLES - 1);
        for x in 0..LAND_CELL_VERTICES {
            let source_x = (x * 4).min(CELL_SOURCE_SAMPLES - 1);
            out.extend_from_slice(&fo76_vclr_to_fo4_vclr(
                colors[source_y * CELL_SOURCE_SAMPLES + source_x],
            ));
        }
    }
    Ok(out)
}

/// Neutral vertex-colour fill for a Starfield-sourced cell, derived from `FO76_VCLR_NEUTRAL_SRGB_BYTE` through
/// `fo76_vclr_channel_to_fo4_byte` so both share one constant.
fn starfield_neutral_vertex_colors() -> Vec<u8> {
    let neutral = (255.0 * 255.0 / FO76_VCLR_NEUTRAL_SRGB_BYTE)
        .round()
        .clamp(0.0, 255.0) as u8;
    vec![neutral; LAND_CELL_VERTICES * LAND_CELL_VERTICES * 3]
}

fn fo76_vclr_to_fo4_vclr(value: u16) -> [u8; 3] {
    static CHANNEL_BYTES: std::sync::LazyLock<[u8; 32]> = std::sync::LazyLock::new(|| {
        std::array::from_fn(|value| fo76_vclr_channel_to_fo4_byte(value as u8))
    });
    let r5 = ((value >> 10) & 0x1f) as usize;
    let g5 = ((value >> 5) & 0x1f) as usize;
    let b5 = (value & 0x1f) as usize;
    [CHANNEL_BYTES[r5], CHANNEL_BYTES[g5], CHANNEL_BYTES[b5]]
}

fn fo76_vclr_channel_to_fo4_byte(value: u8) -> u8 {
    let linear = f32::from(value.min(31)) / 31.0;
    let srgb = if linear <= 0.003_130_8 {
        linear * 12.92
    } else {
        1.055 * linear.powf(1.0 / 2.4) - 0.055
    };
    ((srgb * 255.0 * 255.0) / FO76_VCLR_NEUTRAL_SRGB_BYTE)
        .round()
        .clamp(0.0, 255.0) as u8
}

fn clamp_floor_index(value: f32, extent: usize) -> usize {
    value.floor().clamp(0.0, (extent - 1) as f32) as usize
}

fn clamp_ceil_index(value: f32, extent: usize) -> usize {
    value.ceil().clamp(0.0, (extent - 1) as f32) as usize
}

fn usize_to_i32(value: usize) -> Result<i32, AuthoringEmitError> {
    i32::try_from(value)
        .map_err(|_| AuthoringEmitError::Message("coordinate exceeds i32".to_string()))
}

#[cfg(test)]
fn clamp_vhgt_delta_stream(heights: &[f32]) -> Vec<f32> {
    clamp_vhgt_delta_stream_with_stats(heights).0
}

fn clamp_vhgt_delta_stream_with_stats(heights: &[f32]) -> (Vec<f32>, VhgtDeltaClampStats) {
    let Some((&first, rest)) = heights.split_first() else {
        return (Vec::new(), VhgtDeltaClampStats::default());
    };
    let mut result = Vec::with_capacity(heights.len());
    let mut stats = VhgtDeltaClampStats::default();
    result.push(first);
    let mut encoded_row_start = first;
    for (rest_index, height) in rest.iter().enumerate() {
        let index = rest_index + 1;
        let encoded_previous = if index % LAND_CELL_VERTICES == 0 {
            encoded_row_start
        } else {
            result[index - 1]
        };
        let unclamped_delta = ((*height - encoded_previous) / VHGT_HEIGHT_STEP).round();
        let delta = if unclamped_delta < VHGT_MIN_DELTA_STEP {
            stats.underflows = stats.underflows.saturating_add(1);
            VHGT_MIN_DELTA_STEP
        } else if unclamped_delta > VHGT_MAX_DELTA_STEP {
            stats.overflows = stats.overflows.saturating_add(1);
            VHGT_MAX_DELTA_STEP
        } else {
            unclamped_delta
        };
        let encodable = encoded_previous + delta * VHGT_HEIGHT_STEP;
        result.push(encodable);
        if index % LAND_CELL_VERTICES == 0 {
            encoded_row_start = encodable;
        }
    }
    (result, stats)
}

fn ensure_game_file(output_dir: &Path) -> Result<(), AuthoringEmitError> {
    if output_dir
        .file_name()
        .and_then(|value| value.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("yaml"))
    {
        if let Some(mod_root) = output_dir.parent() {
            fs::create_dir_all(mod_root)?;
            let game_path = mod_root.join(".game");
            if !source_vfs::exists(&game_path) {
                fs::write(game_path, "fo4\n")?;
            }
        }
    }
    Ok(())
}

fn write_plugin_yaml(
    output: &mut AuthoringOutput,
    options: &ConvertOptions,
    next_object_id: u32,
) -> Result<(), AuthoringEmitError> {
    let payload = format!(
        "format_version: 1\nplugin: {}\ngame: fo4\nheader_size: 24\nheader:\n  version: 1.0\n  num_records: 0\n  next_object_id: '{}'\n  author: ''\n  description: ''\n  masters:\n    - Fallout4.esm\n  master_sizes:\n    - 0\n  overridden_forms: []\n  flags: []\n  version_control: 0\n  extra_subrecords: []\n",
        options.plugin_name,
        form_id_hex(next_object_id)
    );
    output.write_plugin_yaml(payload)
}

fn write_world_yaml(
    output: &mut AuthoringOutput,
    world_dir: &Path,
    options: &ConvertOptions,
    world_editor_id: &str,
    form_id: u32,
) -> Result<(), AuthoringEmitError> {
    let min_x_world = options.source_min_x as f32 * FO4_CELL_SIZE;
    let min_y_world = options.source_min_y as f32 * FO4_CELL_SIZE;
    let max_x_world = (options.source_max_x + 1) as f32 * FO4_CELL_SIZE;
    let max_y_world = (options.source_max_y + 1) as f32 * FO4_CELL_SIZE;
    let payload = format!(
        "signature: WRLD\nform_id: \"{}:{}\"\nform_version: 131\nversion2: 1\neid: {}\nsubrecords:\n  - signature: EDID\n    data_hex: \"{}\"\n  - signature: NAMA\n    data_hex: \"{}\"\n  - signature: DATA\n    data_hex: \"00\"\n  - signature: NAM0\n    data_hex: \"{}{}\"\n  - signature: NAM9\n    data_hex: \"{}{}\"\n",
        form_id_hex(form_id),
        options.plugin_name,
        world_editor_id,
        zstring_hex(world_editor_id),
        f32_hex(1.0),
        f32_hex(min_x_world),
        f32_hex(min_y_world),
        f32_hex(max_x_world),
        f32_hex(max_y_world)
    );
    output.write_record_yaml("WRLD", world_dir.join("RecordData.yaml"), payload)
}

fn write_texture_records(
    output: &mut AuthoringOutput,
    options: &ConvertOptions,
    textures: &[EmittedTexture],
    worldspace_editor_id: &str,
) -> Result<(), AuthoringEmitError> {
    if textures.is_empty() {
        return Ok(());
    }
    let txst_dir = PathBuf::from("records").join("TXST");
    let ltex_dir = PathBuf::from("records").join("LTEX");
    let gras_dir = PathBuf::from("records").join("GRAS");
    let mut written_txst_object_ids = HashSet::new();
    let mut written_grass_object_ids = HashSet::new();
    for texture in textures {
        let txst_eid = preserved_or_generated_editor_id(
            options.preserve_source_ids,
            &texture.converted.source_txst_editor_id,
            || format!("{}_TXST_{}", worldspace_editor_id, texture.converted.suffix),
        );
        let ltex_eid = ltex_editor_id(
            options.preserve_source_ids,
            worldspace_editor_id,
            &texture.converted,
        );
        let txst_payload = written_txst_object_ids
            .insert(texture.txst_object_id)
            .then(|| {
                format!(
                    // The FO4 landscape shader has no glow permutation, so a Glow slot renders the quad black.
                    // Vanilla terrain TXSTs use Diffuse + NormalGloss + SmoothSpec only, with NoSpecularMap.
                    "form_id: \"{}\"\nform_version: 131\nversion2: 1\neid: {}\nfields:\n- ObjectBounds:\n    ObjectBoundsX1: -8\n    ObjectBoundsY1: -30\n    ObjectBoundsZ1: -20\n    ObjectBoundsX2: 7\n    ObjectBoundsY2: 30\n    ObjectBoundsZ2: 20\n- TexturesRgbAs:\n  - Diffuse: {}\n    NormalGloss: {}\n    SmoothSpec: {}\n- Flags:\n  - NoSpecularMap\n",
                    form_id_hex(texture.txst_object_id),
                    txst_eid,
                    yaml_quote(&texture_slot_path(&texture.converted.diffuse_rel_path)),
                    yaml_quote(&texture_slot_path(&texture.converted.normal_rel_path)),
                    yaml_quote(&texture_slot_path(&texture.converted.specgloss_rel_path))
                )
            });
        let material_type_payload = texture
            .converted
            .material_type_object_id
            .as_ref()
            .map(|object_id| {
                format!(
                    "- MaterialType:\n    reference:\n      plugin: {}\n      object_id: \"{}\"\n",
                    texture.converted.material_type_plugin.as_deref().unwrap_or("Fallout4.esm"),
                    object_id
                )
            })
            .unwrap_or_default();
        // BTD4 mode keeps LTEX grass: Tales swaps it for GCVR grass per sidecar cell, and it places grass when dense terrain is off.
        let grass_payload = texture
            .grass_object_ids
            .iter()
            .map(|object_id| {
                format!(
                    "- Grass:\n    reference:\n      plugin: {}\n      object_id: \"{}\"\n",
                    options.plugin_name,
                    form_id_hex(*object_id)
                )
            })
            .collect::<String>();
        let ltex_payload = format!(
            "form_id: \"{}\"\nform_version: 131\nversion2: 1\neid: {}\nfields:\n- TextureSet:\n    reference:\n      plugin: {}\n      object_id: \"{}\"\n{}- HavokData:\n    Friction: {}\n    Restitution: {}\n- TextureSpecularExponent: 30\n{}",
            form_id_hex(texture.ltex_object_id),
            ltex_eid,
            options.plugin_name,
            form_id_hex(texture.txst_object_id),
            material_type_payload,
            texture.converted.havok_friction,
            texture.converted.havok_restitution,
            grass_payload
        );
        for (grass, object_id) in texture
            .converted
            .grass
            .iter()
            .zip(texture.grass_object_ids.iter())
        {
            if !written_grass_object_ids.insert(*object_id) {
                continue;
            }
            let grass_eid = preserved_or_generated_editor_id(
                options.preserve_source_ids,
                &grass.source_editor_id,
                || grass_editor_id(worldspace_editor_id, &texture.converted.suffix, grass),
            );
            output.write_record_yaml(
                "GRAS",
                gras_dir.join(format!(
                    "{} - {}_{}.yaml",
                    grass_eid,
                    form_id_hex(*object_id),
                    options.plugin_name
                )),
                grass_payload_yaml(&grass_eid, *object_id, grass),
            )?;
        }
        if let Some(txst_payload) = txst_payload {
            output.write_record_yaml(
                "TXST",
                txst_dir.join(format!(
                    "{} - {}_{}.yaml",
                    txst_eid,
                    form_id_hex(texture.txst_object_id),
                    options.plugin_name
                )),
                txst_payload,
            )?;
        }
        output.write_record_yaml(
            "LTEX",
            ltex_dir.join(format!(
                "{} - {}_{}.yaml",
                ltex_eid,
                form_id_hex(texture.ltex_object_id),
                options.plugin_name
            )),
            ltex_payload,
        )?;
    }
    Ok(())
}

fn ltex_editor_id(
    preserve_source_ids: bool,
    worldspace_editor_id: &str,
    texture: &ConvertedTerrainTexture,
) -> String {
    let base = preserved_or_generated_editor_id(
        preserve_source_ids,
        &texture.source_ltex_editor_id,
        || format!("{}_LTEX_{}", worldspace_editor_id, texture.suffix),
    );
    if texture.source_gcvr_form_key.is_none() {
        return base;
    }
    let gcvr = texture
        .source_gcvr_editor_id
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| {
            texture
                .source_gcvr_form_key
                .as_deref()
                .and_then(object_id_from_source_form_key)
                .map(|object_id| format!("GCVR_{}", form_id_hex(object_id)))
        })
        .unwrap_or_else(|| "GCVR".to_owned());
    format!(
        "{}_GC_{}",
        safe_editor_token(&base),
        safe_editor_token(&gcvr)
    )
}

fn preserved_or_generated_editor_id(
    preserve_source_ids: bool,
    source_editor_id: &str,
    generated: impl FnOnce() -> String,
) -> String {
    let trimmed = source_editor_id.trim();
    if preserve_source_ids && !trimmed.is_empty() {
        trimmed.to_string()
    } else {
        generated()
    }
}

fn grass_editor_id(
    worldspace_editor_id: &str,
    texture_suffix: &str,
    grass: &ConvertedTerrainGrass,
) -> String {
    format!(
        "{}_GRAS_{}_{}",
        worldspace_editor_id,
        safe_editor_token(texture_suffix),
        safe_editor_token(&grass.source_editor_id)
    )
}

fn grass_payload_yaml(eid: &str, object_id: u32, grass: &ConvertedTerrainGrass) -> String {
    let bounds = &grass.object_bounds;
    let model_file_name = grass.model_file_name.replace('/', "\\");
    let flags = if grass.flags.is_empty() {
        "    Flags: []\n".to_string()
    } else {
        format!(
            "    Flags:\n{}",
            grass
                .flags
                .iter()
                .map(|flag| format!("    - {}\n", flag))
                .collect::<String>()
        )
    };
    format!(
        "form_id: \"{}\"\nform_version: 131\nversion2: 6\neid: {}\nfields:\n- ObjectBounds:\n    ObjectBoundsX1: {}\n    ObjectBoundsY1: {}\n    ObjectBoundsZ1: {}\n    ObjectBoundsX2: {}\n    ObjectBoundsY2: {}\n    ObjectBoundsZ2: {}\n- ModelFileName: {}\n- ModelInformation:\n    raw_hex: {}\n- DATA:\n    Density: {}\n    MaxSlope: {}\n    PositionRange: {}\n    HeightRange: {}\n    ColorRange: {}\n    WavePeriod: {}\n{}",
        form_id_hex(object_id),
        eid,
        bounds.x1,
        bounds.y1,
        bounds.z1,
        bounds.x2,
        bounds.y2,
        bounds.z2,
        yaml_quote(&model_file_name),
        yaml_quote(&grass.model_information),
        grass.density,
        grass.max_slope,
        grass.position_range,
        grass.height_range,
        grass.color_range,
        grass.wave_period,
        flags
    )
}

enum CellPayload {
    Value(serde_json::Value),
    Yaml(String),
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn write_cell_yaml(
    output: &mut AuthoringOutput,
    cell_dir: &Path,
    options: &ConvertOptions,
    cell_x: i32,
    cell_y: i32,
    cell_eid: Option<&str>,
    cell_form_id: u32,
    land_form_id: u32,
    vnml: &[u8],
    vhgt: &[u8],
    vclr: &[u8],
    has_vertex_colors: bool,
    texture_fields: &[LandTextureField],
    water_cell: Option<&WaterCell>,
) -> Result<(), AuthoringEmitError> {
    let payload = build_cell_payload(
        output.uses_structured_cell_sink(),
        options,
        cell_x,
        cell_y,
        cell_eid,
        cell_form_id,
        land_form_id,
        vnml,
        vhgt,
        vclr,
        has_vertex_colors,
        texture_fields,
        water_cell,
    );
    emit_cell_payload(output, cell_dir, payload)
}

fn emit_cell_payload(
    output: &mut AuthoringOutput,
    cell_dir: &Path,
    payload: CellPayload,
) -> Result<(), AuthoringEmitError> {
    let path = cell_dir.join("RecordData.yaml");
    match payload {
        CellPayload::Value(value) => output.write_record_value("CELL", path, value),
        CellPayload::Yaml(yaml) => output.write_record_yaml("CELL", path, yaml),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_cell_payload(
    structured: bool,
    options: &ConvertOptions,
    cell_x: i32,
    cell_y: i32,
    cell_eid: Option<&str>,
    cell_form_id: u32,
    land_form_id: u32,
    vnml: &[u8],
    vhgt: &[u8],
    vclr: &[u8],
    has_vertex_colors: bool,
    texture_fields: &[LandTextureField],
    water_cell: Option<&WaterCell>,
) -> CellPayload {
    if structured {
        return CellPayload::Value(cell_record_value(
            options,
            cell_x,
            cell_y,
            cell_eid,
            cell_form_id,
            land_form_id,
            vnml,
            vhgt,
            vclr,
            has_vertex_colors,
            texture_fields,
            water_cell,
        ));
    }
    let xclc_hex = format!("{}{}00000000", i32_hex(cell_x), i32_hex(cell_y));
    // FO4 exterior cells always have DATA bit 1 (has_water) set, as vanilla cells do. Without it CK adds the flag on
    // first save and the cell's render-init pass fails before grass spawns.
    let cell_data_flags = u16_hex(2);
    let (xclw_hex, xcwt_subrecord) = match water_cell {
        Some(water) => (
            f32_hex(water.height),
            format!(
                "  - signature: XCWT\n    data_hex: \"{}\"\n",
                u32_hex(master_form_id(water.water_object_id))
            ),
        ),
        // FFFF7F7F (f32 max) is the sentinel for "use the worldspace default water height".
        None => ("FFFF7F7F".to_string(), String::new()),
    };
    let land_data_flags = land_data_flags(!texture_fields.is_empty(), has_vertex_colors);
    let mut land_fields = format!(
        "    - Flags: {}\n    - VertexNormals:\n        raw_hex: \"{}\"\n    - VertexHeightMap:\n        raw_hex: \"{}\"\n",
        land_data_flags,
        bytes_hex(vnml),
        bytes_hex(vhgt)
    );
    if !vclr.is_empty() {
        land_fields.push_str(&format!(
            "    - VertexColors:\n        raw_hex: \"{}\"\n",
            bytes_hex(vclr)
        ));
    }
    for field in texture_fields {
        land_fields.push_str(&field.yaml());
    }
    let editor_id_fields = cell_eid
        .map(|eid| {
            format!(
                "eid: {eid}\nsubrecords:\n  - signature: EDID\n    data_hex: \"{}\"\n",
                zstring_hex(eid)
            )
        })
        .unwrap_or_else(|| "subrecords:\n".to_string());

    let payload = format!(
        "signature: CELL\nform_id: \"{}:{}\"\nform_version: 131\nversion2: 1\n{}  - signature: DATA\n    data_hex: \"{}\"\n  - signature: XCLC\n    data_hex: \"{}\"\n  - signature: LTMP\n    data_hex: \"00000000\"\n  - signature: XCLW\n    data_hex: \"{}\"\n{}Landscape:\n  signature: LAND\n  form_id: \"{}:{}\"\n  form_version: 131\n  version2: 1\n  fields:\n{}",
        form_id_hex(cell_form_id),
        options.plugin_name,
        editor_id_fields,
        cell_data_flags,
        xclc_hex,
        xclw_hex,
        xcwt_subrecord,
        form_id_hex(land_form_id),
        options.plugin_name,
        land_fields
    );
    CellPayload::Yaml(payload)
}

#[allow(clippy::too_many_arguments)]
fn cell_record_value(
    options: &ConvertOptions,
    cell_x: i32,
    cell_y: i32,
    cell_eid: Option<&str>,
    cell_form_id: u32,
    land_form_id: u32,
    vnml: &[u8],
    vhgt: &[u8],
    vclr: &[u8],
    has_vertex_colors: bool,
    texture_fields: &[LandTextureField],
    water_cell: Option<&WaterCell>,
) -> serde_json::Value {
    let mut subrecords = Vec::with_capacity(6);
    if let Some(eid) = cell_eid {
        subrecords.push(serde_json::json!({
            "signature": "EDID",
            "data_hex": zstring_hex(eid),
        }));
    }
    subrecords.push(serde_json::json!({
        "signature": "DATA",
        "data_hex": u16_hex(2),
    }));
    subrecords.push(serde_json::json!({
        "signature": "XCLC",
        "data_hex": format!("{}{}00000000", i32_hex(cell_x), i32_hex(cell_y)),
    }));
    subrecords.push(serde_json::json!({
        "signature": "LTMP",
        "data_hex": "00000000",
    }));
    subrecords.push(serde_json::json!({
        "signature": "XCLW",
        "data_hex": water_cell
            .map(|water| f32_hex(water.height))
            .unwrap_or_else(|| "FFFF7F7F".to_owned()),
    }));
    if let Some(water) = water_cell {
        subrecords.push(serde_json::json!({
            "signature": "XCWT",
            "data_hex": u32_hex(master_form_id(water.water_object_id)),
        }));
    }

    let mut land_fields = vec![
        serde_json::json!({
            "Flags": land_data_flags(!texture_fields.is_empty(), has_vertex_colors),
        }),
        serde_json::json!({
            "VertexNormals": { "raw_hex": bytes_hex(vnml) },
        }),
        serde_json::json!({
            "VertexHeightMap": { "raw_hex": bytes_hex(vhgt) },
        }),
    ];
    if !vclr.is_empty() {
        land_fields.push(serde_json::json!({
            "VertexColors": { "raw_hex": bytes_hex(vclr) },
        }));
    }
    land_fields.extend(texture_fields.iter().map(LandTextureField::value));

    let mut cell = serde_json::Map::new();
    cell.insert("signature".to_owned(), serde_json::json!("CELL"));
    cell.insert(
        "form_id".to_owned(),
        serde_json::json!(format!(
            "{}:{}",
            form_id_hex(cell_form_id),
            options.plugin_name
        )),
    );
    cell.insert("form_version".to_owned(), serde_json::json!(131));
    cell.insert("version2".to_owned(), serde_json::json!(1));
    if let Some(eid) = cell_eid {
        cell.insert("eid".to_owned(), serde_json::json!(eid));
    }
    cell.insert(
        "subrecords".to_owned(),
        serde_json::Value::Array(subrecords),
    );
    cell.insert(
        "Landscape".to_owned(),
        serde_json::json!({
            "signature": "LAND",
            "form_id": format!("{}:{}", form_id_hex(land_form_id), options.plugin_name),
            "form_version": 131,
            "version2": 1,
            "fields": land_fields,
        }),
    );
    serde_json::Value::Object(cell)
}

fn land_data_flags(has_layers: bool, has_vertex_colors: bool) -> u32 {
    let mut flags =
        LAND_FLAG_HAS_VERTEX_NORMALS_HEIGHT_MAP | LAND_FLAG_UNKNOWN_4 | LAND_FLAG_AUTO_CALC_NORMALS;
    if has_vertex_colors {
        flags |= LAND_FLAG_HAS_VERTEX_COLORS;
    }
    if has_layers {
        flags |= LAND_FLAG_HAS_LAYERS;
    }
    flags
}

/// Stencil-derived placements of one grass type for a cell. Unused outside tests; the position source for a
/// grass sidecar or SCOL emitter.
#[cfg(test)]
#[allow(dead_code)]
struct CellGrassType {
    name: String,
    gras_object_id: u32,
    instances: Vec<GrassInstance>,
}

#[cfg(test)]
#[allow(dead_code)]
struct GrassInstance {
    x: f32,
    y: f32,
    z: f32,
}

/// Grass placement from the FO76 BTD 128x128 ground-cover stencil: one instance per set mask bit (stride-thinned),
/// grouped by GRAS object id. Z is bilinear from the cell's LAND heights; XY uses the FO4 cell origin directly,
/// with no +2048 placed-record offset.
#[cfg(test)]
#[allow(dead_code)]
fn collect_cell_grass_instances(
    btd: &BtdFile,
    cell_x: i32,
    cell_y: i32,
    textures_by_source_usage: &HashMap<SourceTextureUsageKey, &EmittedTexture>,
    heights: &[f32],
    stride: usize,
) -> Result<Vec<CellGrassType>, AuthoringEmitError> {
    let max_x = btd.header().cell_max_x;
    let max_y = btd.header().cell_max_y;
    let set = crate::fo4_frame::assemble_cell_texture_set(btd, cell_x, cell_y)?;
    let mask = crate::fo4_frame::assemble_cell_grid(
        |cx, cy| btd.cell_ground_cover_mask_u8(cx.min(max_x), cy.min(max_y), 0),
        cell_x,
        cell_y,
        None,
    )?;
    let layers = map_cell_layers(&set);

    let mut types: Vec<CellGrassType> = Vec::new();
    let mut index_by_object_id: HashMap<u32, usize> = HashMap::new();

    for base in &layers.base_layers {
        accumulate_grass_for_layer(
            btd,
            &mask,
            heights,
            cell_x,
            cell_y,
            base.quadrant,
            base.source_slot,
            base.texture_index,
            base.ground_cover_index,
            textures_by_source_usage,
            stride,
            &mut types,
            &mut index_by_object_id,
        );
    }
    for alpha in &layers.alpha_layers {
        accumulate_grass_for_layer(
            btd,
            &mask,
            heights,
            cell_x,
            cell_y,
            alpha.quadrant,
            alpha.source_slot,
            alpha.texture_index,
            alpha.ground_cover_index,
            textures_by_source_usage,
            stride,
            &mut types,
            &mut index_by_object_id,
        );
    }
    Ok(types)
}

#[allow(clippy::too_many_arguments)]
#[cfg(test)]
#[allow(dead_code)]
fn accumulate_grass_for_layer(
    btd: &BtdFile,
    mask: &[u8],
    heights: &[f32],
    cell_x: i32,
    cell_y: i32,
    quadrant: u8,
    source_slot: Option<u8>,
    texture_index: u8,
    ground_cover_index: Option<u8>,
    textures_by_source_usage: &HashMap<SourceTextureUsageKey, &EmittedTexture>,
    stride: usize,
    types: &mut Vec<CellGrassType>,
    index_by_object_id: &mut HashMap<u32, usize>,
) {
    let (Some(slot), Some(gci)) = (source_slot, ground_cover_index) else {
        return;
    };
    let Some(bit) = ground_cover_mask_bit_for_source_slot(slot) else {
        return;
    };
    let Some(texture) = texture_for_layer(btd, texture_index, &[gci], textures_by_source_usage)
    else {
        return;
    };
    if texture.converted.grass.is_empty() {
        return;
    }

    let quadrant_x = usize::from(quadrant & 1);
    let quadrant_y = usize::from((quadrant >> 1) & 1);
    let origin_x = quadrant_x * CELL_SOURCE_QUADRANT_SAMPLES;
    let origin_y = quadrant_y * CELL_SOURCE_QUADRANT_SAMPLES;
    let sample_size = FO4_CELL_SIZE / CELL_SOURCE_SAMPLES as f32;
    let mut round_robin = 0usize;

    for sample_y in (origin_y..origin_y + CELL_SOURCE_QUADRANT_SAMPLES).step_by(stride) {
        for sample_x in (origin_x..origin_x + CELL_SOURCE_QUADRANT_SAMPLES).step_by(stride) {
            if mask
                .get(sample_y * CELL_SOURCE_SAMPLES + sample_x)
                .copied()
                .unwrap_or(0)
                & bit
                == 0
            {
                continue;
            }
            // A ground cover may resolve to several grass NIFs; spread them across samples rather than stacking them.
            let grass_index = round_robin % texture.converted.grass.len();
            round_robin += 1;
            let grass = &texture.converted.grass[grass_index];
            let object_id = texture
                .grass_object_ids
                .get(grass_index)
                .copied()
                .unwrap_or(0);

            let world_x = cell_x as f32 * FO4_CELL_SIZE + (sample_x as f32 + 0.5) * sample_size;
            let world_y = cell_y as f32 * FO4_CELL_SIZE + (sample_y as f32 + 0.5) * sample_size;
            let world_z = interpolate_cell_height(heights, sample_x, sample_y);

            let slot_index = *index_by_object_id.entry(object_id).or_insert_with(|| {
                types.push(CellGrassType {
                    name: grass.model_file_name.clone(),
                    gras_object_id: object_id,
                    instances: Vec::new(),
                });
                types.len() - 1
            });
            types[slot_index].instances.push(GrassInstance {
                x: world_x,
                y: world_y,
                z: world_z,
            });
        }
    }
}

#[cfg(test)]
#[allow(dead_code)]
fn interpolate_cell_height(heights: &[f32], sample_x: usize, sample_y: usize) -> f32 {
    let grid_x = (sample_x as f32 + 0.5) / CELL_SOURCE_SAMPLES as f32 * LAND_CELL_INTERVALS as f32;
    let grid_y = (sample_y as f32 + 0.5) / CELL_SOURCE_SAMPLES as f32 * LAND_CELL_INTERVALS as f32;
    let x0 = clamp_floor_index(grid_x, LAND_CELL_VERTICES);
    let y0 = clamp_floor_index(grid_y, LAND_CELL_VERTICES);
    let x1 = (x0 + 1).min(LAND_CELL_VERTICES - 1);
    let y1 = (y0 + 1).min(LAND_CELL_VERTICES - 1);
    let tx = (grid_x - x0 as f32).clamp(0.0, 1.0);
    let ty = (grid_y - y0 as f32).clamp(0.0, 1.0);
    let at = |x: usize, y: usize| heights[y * LAND_CELL_VERTICES + x];
    let top = at(x0, y0) * (1.0 - tx) + at(x1, y0) * tx;
    let bottom = at(x0, y1) * (1.0 - tx) + at(x1, y1) * tx;
    top * (1.0 - ty) + bottom * ty
}

fn build_land_texture_fields(
    cell_x: i32,
    cell_y: i32,
    global_blend: &GlobalLandscapeBlend,
    textures_by_source_usage: &HashMap<SourceTextureUsageKey, &EmittedTexture>,
    plugin_name: &str,
    dropped_texture_layers: &mut u32,
    _land_skip_ground_cover_variants: bool,
) -> Result<LandTextureFields, AuthoringEmitError> {
    if textures_by_source_usage.is_empty() {
        return Ok(LandTextureFields {
            fields: Vec::new(),
            layer_count: 0,
            ground_cover_layer_count: 0,
            no_ground_cover_layer_count: 0,
            btd4_layer_object_ids: vec![None; 32],
            btd4_source_layer_object_ids: vec![None; 32],
        });
    }

    let mut fields = Vec::new();
    let mut layer_count = 0u32;
    let mut ground_cover_layer_count = 0u32;
    let mut no_ground_cover_layer_count = 0u32;
    let mut btd4_layer_object_ids = vec![None; 32];
    let mut btd4_source_layer_object_ids = vec![None; 32];

    for quadrant in 0..4u8 {
        let Some(quadrant_blend) = global_blend
            .serialize_quadrant(cell_x, cell_y, quadrant)
            .map_err(AuthoringEmitError::Message)?
        else {
            continue;
        };
        *dropped_texture_layers = dropped_texture_layers.saturating_add(
            u32::try_from(quadrant_blend.dropped_source_ltex_object_ids.len()).map_err(|_| {
                AuthoringEmitError::Message("dropped texture layer count exceeds u32".to_string())
            })?,
        );

        let base_texture = texture_for_source_ltex_object_id(
            quadrant_blend.base_source_ltex_object_id,
            textures_by_source_usage,
        )
        .ok_or_else(|| {
            AuthoringEmitError::Message(format!(
                "missing converted plain LTEX for source {:06X} used as BTXT in cell ({cell_x},{cell_y}) quadrant {quadrant}",
                quadrant_blend.base_source_ltex_object_id
            ))
        })?;
        count_texture_layer_ground_cover(
            base_texture.converted.source_gcvr_form_key.is_some(),
            &mut ground_cover_layer_count,
            &mut no_ground_cover_layer_count,
        );
        fields.push(LandTextureField::Layer {
            signature: "BTXT",
            texture_object_id: base_texture.ltex_object_id,
            plugin_name: plugin_name.to_owned(),
            quadrant,
            layer: -1,
        });
        layer_count = layer_count.saturating_add(1);
        let btd4_base = quadrant as usize * 8;
        btd4_layer_object_ids[btd4_base] = Some(base_texture.ltex_object_id);
        btd4_source_layer_object_ids[btd4_base] = Some(quadrant_blend.base_source_ltex_object_id);

        let mut next_alpha_slot = 0usize;
        for (source_ltex_object_id, vtxt) in quadrant_blend
            .alpha_source_ltex_object_ids
            .iter()
            .copied()
            .zip(quadrant_blend.alpha_vtxt.iter())
        {
            let texture =
                texture_for_source_ltex_object_id(source_ltex_object_id, textures_by_source_usage)
                    .ok_or_else(|| {
                        AuthoringEmitError::Message(format!(
                            "missing converted plain LTEX for source {source_ltex_object_id:06X} used as ATXT in cell ({cell_x},{cell_y}) quadrant {quadrant}",
                        ))
                    })?;
            let new_slot = next_alpha_slot;
            if new_slot < 3 && !vtxt.is_empty() {
                count_texture_layer_ground_cover(
                    texture.converted.source_gcvr_form_key.is_some(),
                    &mut ground_cover_layer_count,
                    &mut no_ground_cover_layer_count,
                );
                fields.push(LandTextureField::Layer {
                    signature: "ATXT",
                    texture_object_id: texture.ltex_object_id,
                    plugin_name: plugin_name.to_owned(),
                    quadrant,
                    layer: new_slot as i16,
                });
                fields.push(LandTextureField::AlphaLayerData {
                    raw_hex: bytes_hex(vtxt),
                });
                layer_count = layer_count.saturating_add(1);
            }
            if new_slot < 7 {
                btd4_layer_object_ids[btd4_base + 1 + new_slot] = Some(texture.ltex_object_id);
                btd4_source_layer_object_ids[btd4_base + 1 + new_slot] =
                    Some(source_ltex_object_id);
            }
            next_alpha_slot += 1;
        }
    }

    Ok(LandTextureFields {
        fields,
        layer_count,
        ground_cover_layer_count,
        no_ground_cover_layer_count,
        btd4_layer_object_ids,
        btd4_source_layer_object_ids,
    })
}

/// Per-cell channel gather for the `.btd4` dense sidecar.
///
/// - HGTS: 129x129 raw u16, shifted and clamped like the f32 LAND heights (the LAND's 33x33 verts are the
///   {0,4,...,128} subset).
/// - LAYR: the 32-slot table (4 quadrants x base + 7 alpha); `kind = 0` (LTEX), `plugin_index = 0` (the producer)
///   or `u8::MAX` for an empty slot.
/// - GCVR: one 128x128 mask per producer GRAS object id; errors past FO4's 16 grass types per LAND interval.
/// - ALPH: seven final-coverage planes per quadrant in LAYR order; `None` without alpha layers.
/// - CLRS: 129x129 RGB from the BTD terrain colors.
/// `layers_recovered` is always 0.
struct Btd4CellGather {
    channels: crate::btd4::CellChannels,
    layers_recovered: u32,
}

#[allow(clippy::too_many_arguments)]
/// Re-reads the finished sidecar with the bounded-memory verifier and writes its report. A sidecar the runtime would
/// reject, or whose cell edges disagree, fails the conversion; references to LTEX/GRAS records this run did not write
/// only degrade those cells to vanilla at runtime, so they are reported.
fn verify_emitted_btd4(
    path: &Path,
    diagnostics_dir: &Path,
    world_editor_id: &str,
    textures: &[EmittedTexture],
    water_cells: &HashMap<(i32, i32), WaterCell>,
) -> Result<String, AuthoringEmitError> {
    let options = crate::btd4_verify::VerifyOptions {
        water_heights: {
            let mut heights: Vec<(i32, i32, f32)> = water_cells
                .iter()
                .map(|(&(x, y), water)| (x, y, water.height))
                .collect();
            heights.sort_by_key(|&(x, y, _)| (y, x));
            heights
        },
        road_layer_ids: textures
            .iter()
            .filter(|texture| {
                texture
                    .converted
                    .source_ltex_editor_id
                    .to_ascii_lowercase()
                    .contains("road")
            })
            .map(|texture| texture.ltex_object_id)
            .collect(),
        written_ltex_ids: Some(textures.iter().map(|texture| texture.ltex_object_id).collect()),
        // A GRAS with a target record is dropped by the import, so the sidecar must not reference it in the output plugin.
        written_grass_ids: Some(
            textures
                .iter()
                .flat_map(|texture| texture.converted.grass.iter().zip(&texture.grass_object_ids))
                .filter(|(grass, _)| grass.target_form_key.is_none())
                .map(|(_, object_id)| *object_id)
                .collect(),
        ),
        locations_per_category: 5,
    };
    let report =
        crate::btd4_verify::verify_btd4(path, &options).map_err(AuthoringEmitError::Message)?;
    let report_path = diagnostics_dir.join(format!("btd4_verify_{world_editor_id}.json"));
    fs::write(&report_path, serde_json::to_string_pretty(&report)?)?;
    if report.error_count > 0
        || report.height_edge_mismatches > 0
        || report.color_edge_mismatches > 0
    {
        return Err(AuthoringEmitError::Message(format!(
            "BTD4 sidecar {} failed verification ({} corrupt cells, {} height / {} color edge mismatches); see {}",
            path.display(),
            report.error_count,
            report.height_edge_mismatches,
            report.color_edge_mismatches,
            report_path.display()
        )));
    }
    if !report.is_valid() {
        eprintln!(
            "terrain_native: BTD4 {} references {} unwritten LTEX and {} unwritten GRAS ids and has {} cells with >16 grass types in one interval; those cells fall back to vanilla at runtime (see {})",
            path.display(),
            report.unresolved_ltex_ids.len(),
            report.unresolved_grass_ids.len(),
            report.grass_intervals_over_16_types,
            report_path.display()
        );
    }
    Ok(report_path.display().to_string())
}

fn gather_btd4_cell_channels(
    btd: &mut BtdFile,
    cell_x: i32,
    cell_y: i32,
    target_cell_offset_x: usize,
    target_cell_offset_y: usize,
    layer_object_ids: &[Option<u32>],
    source_layer_object_ids: &[Option<u32>],
    grass_object_ids_by_gcvr: &HashMap<u32, Vec<u32>>,
    grass_refs: &HashMap<u32, (u8, u32)>,
    dense_texture_ids: &[Option<u32>],
    surface: &Btd4CellSurface,
    global_blend: &GlobalLandscapeBlend,
    source_cache: &mut SourceCellCache,
) -> Result<Btd4CellGather, AuthoringEmitError> {
    let heights = source_cache.raw_height_grid(btd, target_cell_offset_x, target_cell_offset_y)?;

    if layer_object_ids.len() != 32 || source_layer_object_ids.len() != 32 {
        return Err(AuthoringEmitError::Message(format!(
            "cell ({cell_x},{cell_y}) did not produce the 32-slot BTD4 material table"
        )));
    }
    let layers: Vec<crate::btd4::LayerRef> = layer_object_ids
        .iter()
        .map(|object_id| crate::btd4::LayerRef {
            plugin_index: if object_id.is_some() { 0 } else { u8::MAX },
            object_id: object_id.unwrap_or(0),
            kind: 0,
        })
        .collect();

    let dense_alpha = dense_alpha_planes(dense_texture_ids, source_layer_object_ids, global_blend, cell_x, cell_y)
        .map_err(AuthoringEmitError::Message)?;
    let gcvr = dense_gcvr_entries(btd, surface, grass_object_ids_by_gcvr, grass_refs);
    let colors = dense_cell_colors(btd, cell_x, cell_y)?;

    Ok(Btd4CellGather {
        channels: crate::btd4::CellChannels {
            raw_terrain: None,
            heights: Some(heights),
            alphas: dense_alpha,
            layers: Some(layers),
            gcvr,
            colors: Some(colors),
            grass_points: None,
        },
        layers_recovered: 0,
    })
}

struct GrassPointsPlan {
    covers: HashMap<u32, crate::fo76_grass::GroundCover>,
    grasses: Vec<PlannedGrass>,
}

struct PlannedGrass {
    density: u8,
    /// `None` when the grass has no emitted record or no FO76 DNAM: its params still
    /// count toward the param index (seed), but get no points.
    placement: Option<((u8, u32), crate::fo76_grass::GrassDnam)>,
}

#[derive(Default)]
struct GrassPointsStats {
    cells: u64,
    runs: u64,
    points: u64,
    unresolved_grass_params: u64,
}

impl GrassPointsStats {
    fn add(&mut self, other: &Self) {
        self.cells += other.cells;
        self.runs += other.runs;
        self.points += other.points;
        self.unresolved_grass_params += other.unresolved_grass_params;
    }
}

struct LandCell {
    cell_dir: PathBuf,
    payload: CellPayload,
    height_errors: Vec<f32>,
    vhgt_delta_clamp_stats: VhgtDeltaClampStats,
    dropped_texture_layers: u32,
    ground_cover_layers: u32,
    no_ground_cover_layers: u32,
    diagnostic: CellDiagnostic,
    btd4_job: Option<Btd4CellJob>,
    steps: [Duration; CELL_STEP_NAMES.len()],
}

struct Btd4CellJob {
    cell_x: i32,
    cell_y: i32,
    offset_x: usize,
    offset_y: usize,
    layer_object_ids: Vec<Option<u32>>,
    source_layer_object_ids: Vec<Option<u32>>,
}

struct Btd4CellResult {
    cell: crate::btd4::EncodedCell,
    layers_recovered: u32,
    dense_samples_unmatched: u64,
    grass_stats: GrassPointsStats,
    steps: [Duration; CELL_STEP_NAMES.len()],
}

fn build_grass_points_plan(
    ground_covers: &[crate::texture_bridge::GroundCoverManifest],
    textures: &[EmittedTexture],
    grass_refs: &HashMap<u32, (u8, u32)>,
) -> Result<GrassPointsPlan, AuthoringEmitError> {
    let mut emitted = HashMap::new();
    for texture in textures {
        for (grass, object_id) in texture.converted.grass.iter().zip(&texture.grass_object_ids) {
            if let Some(source) = object_id_from_source_form_key(&grass.source_form_key) {
                emitted.entry(source).or_insert((*object_id, grass.fo76_dnam));
            }
        }
    }
    let mut keys = HashMap::new();
    let mut grasses: Vec<PlannedGrass> = Vec::new();
    let mut covers = HashMap::new();
    for cover in ground_covers {
        let Some(cover_id) = object_id_from_source_form_key(&cover.form_key) else { continue };
        let mut cover_grasses = Vec::with_capacity(cover.grasses.len());
        for grass in &cover.grasses {
            let Some(source) = object_id_from_source_form_key(&grass.form_key) else { continue };
            let key = *keys.entry(source).or_insert_with(|| {
                let placement = emitted.get(&source).and_then(|&(object_id, dnam)| {
                    let target = grass_refs.get(&object_id).copied().unwrap_or((0, object_id));
                    dnam.map(|dnam| (target, dnam))
                });
                grasses.push(PlannedGrass { density: placement.map_or(0, |(_, dnam)| dnam.density), placement });
                grasses.len() - 1
            });
            let pct = if grass.dnam == crate::fo76_grass::GCVR_DENSITY_FROM_GRASS {
                u16::from(grasses[key].density)
            } else {
                grass.dnam
            };
            // Above 100% the sampler's cbrt radius turns negative and its point count explodes;
            // FO76 data stays within it, so anything else is a manifest error.
            if pct > 100 {
                return Err(AuthoringEmitError::Message(format!(
                    "GCVR {} grass {} density {pct}% exceeds 100%",
                    cover.form_key, grass.form_key
                )));
            }
            cover_grasses.push((key, grass.dnam));
        }
        covers.insert(
            cover_id,
            crate::fo76_grass::GroundCover {
                land_textures: cover.ltex_form_keys.iter().filter_map(|key| object_id_from_source_form_key(key)).collect(),
                ynam: cover.ynam,
                grasses: cover_grasses,
            },
        );
    }
    Ok(GrassPointsPlan { covers, grasses })
}

/// FO76's ground-cover points for FO4 cell (`cell_x`, `cell_y`). Inputs are the FO4-frame grids the GCVR channel
/// uses, and the seeds use FO4 cell coordinates.
fn build_cell_grass_points(
    btd: &BtdFile,
    cell_x: i32,
    cell_y: i32,
    surface: &Btd4CellSurface,
    plan: &GrassPointsPlan,
    stats: &mut GrassPointsStats,
) -> Result<Option<crate::btd4::GrassPointsChunk>, AuthoringEmitError> {
    use crate::fo76_grass::{BLOCK_SAMPLES, CELL_UNITS, SAMPLE_UNITS};
    let header = btd.header();
    let (min_x, min_y, max_x, max_y) = (header.cell_min_x, header.cell_min_y, header.cell_max_x, header.cell_max_y);
    let ltex_count = header.ltex_count;
    let clamp = move |cx: i32, cy: i32| (cx.clamp(min_x, max_x), cy.clamp(min_y, max_y));
    if surface.ground_cover.iter().all(|&bits| bits == 0) {
        return Ok(None);
    }
    let mut quadrant_layers: [Vec<u32>; 4] = Default::default();
    let mut quadrant_ground_covers = [[None; 8]; 4];
    for q in 0..4usize {
        let ((dx, dy), (sqx, sqy)) = crate::fo4_frame::source_quadrant(q & 1, q >> 1);
        let (nx, ny) = clamp(cell_x + dx, cell_y + dy);
        let source_quadrant = (sqy << 1) | sqx;
        let palette = btd.cell_raw_ltex_palettes(nx, ny)?[source_quadrant];
        quadrant_layers[q] = crate::fo76_grass::quadrant_layer_indices(&palette, ltex_count)
            .into_iter()
            .map(|index| btd.land_texture_form_id(index).unwrap_or(0) & 0x00FF_FFFF)
            .collect();
        let slots = surface.textures.quadrants[q].ground_cover;
        for (slot, cover) in slots.into_iter().zip(quadrant_ground_covers[q].iter_mut()) {
            *cover = slot
                .and_then(|index| btd.ground_cover_form_id(usize::from(index)))
                .and_then(|form_id| plan.covers.get(&(form_id & 0x00FF_FFFF)));
        }
    }
    let source = crate::fo76_grass::CellSource {
        cell_x,
        cell_y,
        ground_cover: &surface.ground_cover,
        alpha_words: &surface.raw_alphas,
        quadrant_layers,
        quadrant_ground_covers,
    };
    let unresolved = std::sync::atomic::AtomicU64::new(0);
    let runs = crate::fo76_grass::cell_runs(&source, &|grass| plan.grasses[grass].density, &|grass| {
        let mask = plan.grasses[grass].placement.map(|(_, dnam)| crate::fo76_grass::ClumpMask::from_dnam(&dnam));
        unresolved.fetch_add(u64::from(mask.is_none()), std::sync::atomic::Ordering::Relaxed);
        mask
    });
    stats.unresolved_grass_params += unresolved.into_inner();
    if runs.is_empty() {
        return Ok(None);
    }

    let mut table_index = HashMap::new();
    let mut grasses = Vec::new();
    let mut chunk_runs = Vec::with_capacity(runs.len());
    for run in runs {
        let grass = *table_index.entry(run.grass).or_insert_with(|| {
            let ((plugin_index, object_id), dnam) = plan.grasses[run.grass].placement.expect("placed grass");
            grasses.push(crate::btd4::GrassPointsGrass { plugin_index, object_id, dnam });
            grasses.len() - 1
        });
        let grass = u8::try_from(grass).map_err(|_| {
            AuthoringEmitError::Message(format!("cell ({cell_x},{cell_y}) places more than 255 grass types"))
        })?;
        let block_origin = |cell: i32, block: u8| {
            f64::from(cell) * f64::from(CELL_UNITS) + f64::from(block) * f64::from(BLOCK_SAMPLES as f32 * SAMPLE_UNITS)
        };
        let (origin_x, origin_y) = (block_origin(cell_x, run.block_x), block_origin(cell_y, run.block_y));
        let encode = |value: f32, origin: f64| ((f64::from(value) - origin) * f64::from(crate::btd4::GRASS_POINT_UNITS)).round() as i16;
        stats.points += run.points.len() as u64;
        chunk_runs.push(crate::btd4::GrassPointsRun {
            block_x: run.block_x,
            block_y: run.block_y,
            param_index: run.param_index,
            grass,
            seed_after: run.seed_after,
            points: run.points.iter().map(|p| [encode(p[0], origin_x), encode(p[1], origin_y)]).collect(),
        });
    }
    stats.cells += 1;
    stats.runs += chunk_runs.len() as u64;
    Ok(Some(crate::btd4::GrassPointsChunk { grasses, runs: chunk_runs }))
}

struct Btd4CellSurface {
    textures: CellTextureSet,
    raw_alphas: Vec<u16>,
    ground_cover: Vec<u8>,
}

impl Btd4CellSurface {
    fn read(btd: &mut BtdFile, cell_x: i32, cell_y: i32) -> Result<Self, AuthoringEmitError> {
        let header = btd.header();
        let (min_x, min_y, max_x, max_y) = (header.cell_min_x, header.cell_min_y, header.cell_max_x, header.cell_max_y);
        let sf_min = header.is_starfield_layout.then_some((min_x, min_y));
        let textures = crate::fo4_frame::assemble_cell_texture_set(btd, cell_x, cell_y)?;
        let raw_alphas = crate::fo4_frame::assemble_cell_grid(
            |x, y| btd.cell_raw_land_alpha_u16(x.clamp(min_x, max_x), y.clamp(min_y, max_y), 0),
            cell_x, cell_y, sf_min,
        )?;
        let mut ground_cover = crate::fo4_frame::assemble_cell_grid(
            |x, y| btd.cell_ground_cover_mask_u8(x.clamp(min_x, max_x), y.clamp(min_y, max_y), 0),
            cell_x, cell_y, sf_min,
        )?;
        // The BTD reader returns bit 7-k for slot k; the shared surface uses FO76's native bit k.
        for bits in &mut ground_cover {
            *bits = bits.reverse_bits();
        }
        Ok(Self { textures, raw_alphas, ground_cover })
    }
}

fn dense_cell_texture_object_ids(
    btd: &BtdFile,
    cell_x: i32,
    cell_y: i32,
    surface: &Btd4CellSurface,
    alpha_lookup: &impl SourceAlphaLookup,
) -> Vec<Option<u32>> {
    let header = btd.header();
    let starfield_btd_cell_min = header.is_starfield_layout.then_some((header.cell_min_x, header.cell_min_y));
    let mut result = vec![None; CELL_SOURCE_SAMPLES * CELL_SOURCE_SAMPLES];
    for y in 0..CELL_SOURCE_SAMPLES {
        for x in 0..CELL_SOURCE_SAMPLES {
            let quadrant = (x / 64) | ((y / 64) << 1);
            let quad = &surface.textures.quadrants[quadrant];
            let alpha = surface.raw_alphas[y * CELL_SOURCE_SAMPLES + x];
            // Starfield: the true global source sample index via sf_frame, not the FO76 half-cell-shifted `cell*128+64+x`.
            let (source_world_x, source_world_y) = if let Some((min_x, min_y)) = starfield_btd_cell_min {
                (
                    crate::fo4_frame::starfield_global_sample_index(cell_x, x, min_x),
                    crate::fo4_frame::starfield_global_sample_index(cell_y, y, min_y),
                )
            } else {
                (
                    cell_x * CELL_SOURCE_SAMPLES as i32
                        + crate::fo4_frame::HALF_CELL_SAMPLES as i32
                        + x as i32,
                    cell_y * CELL_SOURCE_SAMPLES as i32
                        + crate::fo4_frame::HALF_CELL_SAMPLES as i32
                        + y as i32,
                )
            };
            let u = source_world_x - source_world_y;
            let v = source_world_x + source_world_y;
            let mut selected = None;
            for slot in (0..5usize).rev() {
                // Additional slots are the five raw BTD alpha groups in reverse order.
                let layer_value = ((alpha >> ((4 - slot) * 3)) & 0x7) as u8;
                let Some(texture_index) = quad.additional[slot] else {
                    continue;
                };
                let Some(source_ltex) = btd
                    .land_texture_form_id(texture_index as usize)
                    .map(|form_id| form_id & 0x00FF_FFFF)
                else {
                    continue;
                };
                if fo76_layer_alpha_passes(
                    layer_value,
                    alpha_lookup.sample_alpha(source_ltex, u, v),
                ) {
                    selected = Some(source_ltex);
                    break;
                }
            }
            if selected.is_none() {
                selected = quad.base.and_then(|texture_index| {
                    btd.land_texture_form_id(texture_index as usize)
                        .map(|form_id| form_id & 0x00FF_FFFF)
                });
            }
            result[y * CELL_SOURCE_SAMPLES + x] = selected;
        }
    }
    result
}

fn dense_samples_unmatched(
    texture_ids: &[Option<u32>],
    ordered_source_layers: &[Option<u32>],
) -> u64 {
    let mut unmatched = 0u64;
    for y in 0..CELL_SOURCE_SAMPLES {
        for x in 0..CELL_SOURCE_SAMPLES {
            let Some(id) = texture_ids[y * CELL_SOURCE_SAMPLES + x] else {
                continue;
            };
            let quadrant = (x / 64) | ((y / 64) << 1);
            if !ordered_source_layers[quadrant * 8..quadrant * 8 + 8].contains(&Some(id)) {
                unmatched += 1;
            }
        }
    }
    unmatched
}

fn dense_alpha_planes(
    texture_ids: &[Option<u32>],
    ordered_source_layers: &[Option<u32>],
    global_blend: &GlobalLandscapeBlend,
    cell_x: i32,
    cell_y: i32,
) -> Result<Option<Vec<Vec<u8>>>, String> {
    let has_alpha = (0..4usize).any(|quadrant| {
        ordered_source_layers[quadrant * 8 + 1..quadrant * 8 + 8]
            .iter().any(Option::is_some)
    });
    if !has_alpha { return Ok(None); }
    let mut planes = vec![vec![0u8; crate::btd4::ALPH_PLANE_LEN]; crate::btd4::ALPH_PLANE_COUNT];
    for quadrant in 0..4usize {
        let layers = &ordered_source_layers[quadrant * 8..quadrant * 8 + 8];
        if layers[0].is_none() { continue; }
        let qx = quadrant & 1;
        let qy = quadrant >> 1;
        for y in 0..crate::btd4::ALPH_PLANE_VERTS {
            for x in 0..crate::btd4::ALPH_PLANE_VERTS {
                let sample_x = qx * 64 + x.min(63);
                let sample_y = qy * 64 + y.min(63);
                let selected = texture_ids[sample_y * CELL_SOURCE_SAMPLES + sample_x];
                let slot = layers.iter().position(|id| id.is_some() && *id == selected);
                let coverage = if x > 0 && x < 64 && y > 0 && y < 64 && slot.is_some() {
                    let mut coverage = [0u8; 8];
                    coverage[slot.unwrap()] = 255;
                    coverage
                } else {
                    // Shared boundaries must use the LAND's retained blend, not each quadrant's base fallback.
                    dense_retained_coverage(global_blend, cell_x, cell_y, quadrant as u8, x, y, layers)?
                };
                for slot in 0..7usize {
                    planes[quadrant * 7 + slot][y * crate::btd4::ALPH_PLANE_VERTS + x] = coverage[slot + 1];
                }
            }
        }
    }
    Ok(Some(planes))
}

fn dense_retained_coverage(
    blend: &GlobalLandscapeBlend, cell_x: i32, cell_y: i32,
    quadrant: u8, x: usize, y: usize, layers: &[Option<u32>],
) -> Result<[u8; 8], String> {
    let mut coverage = [0.0f32; 8];
    let column = (x / 4).min(15);
    let row = (y / 4).min(15);
    let fx = (x - column * 4) as f32 * 0.25;
    let fy = (y - row * 4) as f32 * 0.25;
    for (dx, dy, weight) in [(0, 0, (1.0-fx)*(1.0-fy)), (1, 0, fx*(1.0-fy)),
        (0, 1, (1.0-fx)*fy), (1, 1, fx*fy)] {
        if weight == 0.0 { continue; }
        let source = blend.quadrant_vertex_weights(cell_x, cell_y, quadrant, row + dy, column + dx)?;
        let quantized = crate::global_blend::quantize_vertex_weights_to_bytes(source);
        let values: [f32; 8] = std::array::from_fn(|slot| layers[slot]
            .and_then(|id| quantized.get(&id).copied()).map_or(0.0, f32::from));
        let total: f32 = values.iter().sum();
        if total > 0.0 {
            for slot in 0..8 { coverage[slot] += weight * values[slot] / total; }
        } else {
            coverage[0] += weight;
        }
    }
    let mut bytes = coverage.map(|value| (value * 255.0).floor() as u8);
    let mut order = [0usize, 1, 2, 3, 4, 5, 6, 7];
    order.sort_by(|&left, &right| {
        let fraction = |slot: usize| coverage[slot] * 255.0 - f32::from(bytes[slot]);
        fraction(right).total_cmp(&fraction(left)).then_with(|| layers[left].cmp(&layers[right]))
    });
    let missing = 255 - bytes.iter().map(|&v| u16::from(v)).sum::<u16>();
    for &slot in order.iter().take(usize::from(missing)) { bytes[slot] += 1; }
    Ok(bytes)
}

fn dense_gcvr_entries(
    btd: &BtdFile,
    surface: &Btd4CellSurface,
    grass_object_ids_by_gcvr: &HashMap<u32, Vec<u32>>,
    grass_refs: &HashMap<u32, (u8, u32)>,
) -> Option<crate::btd4::GcvrChunk> {
    let mut masks = std::collections::BTreeMap::<u32, Vec<u8>>::new();
    for y in 0..CELL_SOURCE_SAMPLES {
        for x in 0..CELL_SOURCE_SAMPLES {
            let value = surface.ground_cover[y * CELL_SOURCE_SAMPLES + x];
            if value == 0 {
                continue;
            }
            let quadrant = (x / 64) | ((y / 64) << 1);
            let quad = &surface.textures.quadrants[quadrant];
            for source_slot in 0..8usize {
                let bit = 1u8 << source_slot;
                if value & bit == 0 {
                    continue;
                }
                let Some(gcvr_index) = quad.ground_cover[source_slot] else {
                    continue;
                };
                let Some(source_gcvr) = btd
                    .ground_cover_form_id(gcvr_index as usize)
                    .map(|form_id| form_id & 0x00FF_FFFF)
                else {
                    continue;
                };
                let Some(grass_ids) = grass_object_ids_by_gcvr.get(&source_gcvr) else {
                    continue;
                };
                for object_id in grass_ids {
                    masks
                        .entry(*object_id)
                        .or_insert_with(|| vec![0; CELL_SOURCE_SAMPLES * CELL_SOURCE_SAMPLES])
                        [y * CELL_SOURCE_SAMPLES + x] = u8::MAX;
                }
            }
        }
    }
    // FO4 allows at most 16 grass types per 4x4 interval; where FO76 layers
    // more, keep the 16 covering the most samples there.
    for interval_y in 0..32usize {
        for interval_x in 0..32usize {
            let samples = || {
                (interval_y * 4..interval_y * 4 + 4).flat_map(move |y| {
                    (interval_x * 4..interval_x * 4 + 4).map(move |x| y * CELL_SOURCE_SAMPLES + x)
                })
            };
            let mut covering: Vec<(usize, u32)> = masks
                .iter()
                .map(|(object_id, mask)| (samples().filter(|&i| mask[i] != 0).count(), *object_id))
                .filter(|(count, _)| *count > 0)
                .collect();
            if covering.len() <= 16 {
                continue;
            }
            covering.sort_by(|a, b| b.cmp(a));
            for (_, object_id) in &covering[16..] {
                let mask = masks.get_mut(object_id).unwrap();
                for i in samples() {
                    mask[i] = 0;
                }
            }
        }
    }
    masks.retain(|_, mask| mask.iter().any(|&v| v != 0));
    if masks.is_empty() {
        return None;
    }
    let mut entries = std::collections::BTreeMap::<(u8, u32), Vec<u8>>::new();
    for (object_id, mask) in masks {
        let key = grass_refs.get(&object_id).copied().unwrap_or((0, object_id));
        match entries.entry(key) {
            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert(mask);
            }
            std::collections::btree_map::Entry::Occupied(mut slot) => {
                for (merged, value) in slot.get_mut().iter_mut().zip(mask) {
                    *merged |= value;
                }
            }
        }
    }
    Some(crate::btd4::GcvrChunk {
        entries: entries
            .into_iter()
            .map(|((plugin_index, object_id), mask)| crate::btd4::GcvrEntry {
                plugin_index,
                object_id,
                mask,
            })
            .collect(),
    })
}

fn dense_cell_colors(
    btd: &mut BtdFile,
    cell_x: i32,
    cell_y: i32,
) -> Result<Vec<u8>, AuthoringEmitError> {
    let header = btd.header();
    let (min_x, min_y, max_x, max_y) = (
        header.cell_min_x,
        header.cell_min_y,
        header.cell_max_x,
        header.cell_max_y,
    );
    let starfield_btd_cell_min = header
        .is_starfield_layout
        .then_some((header.cell_min_x, header.cell_min_y));
    let mut fetch = |cx: i32, cy: i32| {
        crate::fo4_frame::assemble_cell_grid(
            |sx, sy| btd.cell_terrain_color_u16(sx.clamp(min_x, max_x), sy.clamp(min_y, max_y), 0),
            cx,
            cy,
            starfield_btd_cell_min,
        )
    };
    let current = fetch(cell_x, cell_y)?;
    let right = fetch(cell_x.saturating_add(1), cell_y)?;
    let top = fetch(cell_x, cell_y.saturating_add(1))?;
    let diagonal = fetch(cell_x.saturating_add(1), cell_y.saturating_add(1))?;
    let mut colors = Vec::with_capacity(129 * 129 * 3);
    for y in 0..=128usize {
        for x in 0..=128usize {
            let value = match (x == 128, y == 128) {
                (false, false) => current[y * CELL_SOURCE_SAMPLES + x],
                (true, false) => right[y * CELL_SOURCE_SAMPLES],
                (false, true) => top[x],
                (true, true) => diagonal[0],
            };
            colors.extend_from_slice(&fo76_vclr_to_fo4_vclr(value));
        }
    }
    Ok(colors)
}

fn count_texture_layer_ground_cover(
    has_ground_cover: bool,
    ground_cover_layer_count: &mut u32,
    no_ground_cover_layer_count: &mut u32,
) {
    if has_ground_cover {
        *ground_cover_layer_count = ground_cover_layer_count.saturating_add(1);
    } else {
        *no_ground_cover_layer_count = no_ground_cover_layer_count.saturating_add(1);
    }
}

#[cfg(test)]
fn effective_ground_cover_indices_for_layer(
    set: &CellTextureSet,
    ground_cover_mask: &[u8],
    quadrant: u8,
    source_slot: Option<u8>,
    ground_cover_index: Option<u8>,
    alpha_layer: Option<(&[u16], usize)>,
) -> Vec<u8> {
    let Some(quad) = set.quadrants.get(usize::from(quadrant)) else {
        return Vec::new();
    };
    let Some(source_slot) = source_slot else {
        return Vec::new();
    };
    let Some(ground_cover_index) = ground_cover_index else {
        return Vec::new();
    };
    if ground_cover_index_for_source_slot(quad, source_slot) != Some(ground_cover_index) {
        return Vec::new();
    }
    let Some(mask_bit) = ground_cover_mask_bit_for_source_slot(source_slot) else {
        return Vec::new();
    };
    let coverage = ground_cover_mask_coverage(ground_cover_mask, quadrant, mask_bit, alpha_layer);
    let min_visual_weight = if alpha_layer.is_some() {
        MIN_GROUND_COVER_ALPHA_VISUAL_WEIGHT
    } else {
        MIN_GROUND_COVER_LAYER_COVERAGE
    };
    if coverage.masked_fraction >= MIN_GROUND_COVER_LAYER_COVERAGE
        && coverage.visual_weight >= min_visual_weight
    {
        vec![ground_cover_index]
    } else {
        Vec::new()
    }
}

#[cfg(test)]
fn ground_cover_index_for_source_slot(quad: &QuadrantTextureSet, source_slot: u8) -> Option<u8> {
    quad.ground_cover
        .get(usize::from(source_slot))
        .copied()
        .flatten()
}

#[cfg(test)]
fn ground_cover_mask_bit_for_source_slot(source_slot: u8) -> Option<u8> {
    if source_slot >= 8 {
        return None;
    }
    Some(1u8 << (7 - source_slot))
}

#[derive(Debug, Clone, Copy)]
#[cfg(test)]
struct GroundCoverCoverage {
    masked_fraction: f32,
    visual_weight: f32,
}

#[cfg(test)]
fn ground_cover_mask_coverage(
    ground_cover_mask: &[u8],
    quadrant: u8,
    bit: u8,
    alpha_layer: Option<(&[u16], usize)>,
) -> GroundCoverCoverage {
    let quadrant_x = usize::from(quadrant & 1);
    let quadrant_y = usize::from((quadrant >> 1) & 1);
    let source_origin_x = quadrant_x * CELL_SOURCE_QUADRANT_SAMPLES;
    let source_origin_y = quadrant_y * CELL_SOURCE_QUADRANT_SAMPLES;
    let mut covered = 0.0f32;
    let mut total = 0.0f32;

    for y in source_origin_y..source_origin_y + CELL_SOURCE_QUADRANT_SAMPLES {
        for x in source_origin_x..source_origin_x + CELL_SOURCE_QUADRANT_SAMPLES {
            let weight = alpha_layer
                .and_then(|(alphas, layer)| {
                    alphas
                        .get(y * CELL_SOURCE_SAMPLES + x)
                        .map(|packed| decode_alpha_layers(*packed)[layer])
                })
                .unwrap_or(1.0);
            if weight <= 0.0 {
                continue;
            }
            total += weight;
            if ground_cover_mask
                .get(y * CELL_SOURCE_SAMPLES + x)
                .copied()
                .unwrap_or(0)
                & bit
                != 0
            {
                covered += weight;
            }
        }
    }
    GroundCoverCoverage {
        masked_fraction: if total > 0.0 { covered / total } else { 0.0 },
        visual_weight: covered
            / (CELL_SOURCE_QUADRANT_SAMPLES * CELL_SOURCE_QUADRANT_SAMPLES) as f32,
    }
}

#[cfg(test)]
#[allow(dead_code)]
fn texture_for_layer<'a>(
    btd: &BtdFile,
    texture_index: u8,
    ground_cover_indices: &[u8],
    textures_by_source_usage: &'a HashMap<SourceTextureUsageKey, &EmittedTexture>,
) -> Option<&'a EmittedTexture> {
    let source_form_id = btd.land_texture_form_id(texture_index as usize)?;
    let ltex = format!("{:06X}", source_form_id & 0x00FF_FFFF);
    let mut gcvr_form_keys = Vec::new();
    for ground_cover_index in ground_cover_indices {
        let Some(gcvr_form_key) = btd
            .ground_cover_form_id(usize::from(*ground_cover_index))
            .map(|form_id| format!("{:06X}", form_id & 0x00FF_FFFF))
        else {
            continue;
        };
        gcvr_form_keys.push(gcvr_form_key);
    }
    texture_for_source_usage(&ltex, &gcvr_form_keys, textures_by_source_usage)
}

fn texture_for_source_ltex_object_id<'a>(
    source_ltex_object_id: u32,
    textures_by_source_usage: &'a HashMap<SourceTextureUsageKey, &EmittedTexture>,
) -> Option<&'a EmittedTexture> {
    texture_for_source_usage(
        &format!("{:06X}", source_ltex_object_id & 0x00FF_FFFF),
        &[],
        textures_by_source_usage,
    )
}

fn texture_for_source_usage<'a>(
    ltex: &str,
    ground_cover_form_keys: &[String],
    textures_by_source_usage: &'a HashMap<SourceTextureUsageKey, &EmittedTexture>,
) -> Option<&'a EmittedTexture> {
    for gcvr in ground_cover_form_keys {
        if let Some(texture) = textures_by_source_usage
            .get(&SourceTextureUsageKey {
                ltex: ltex.to_owned(),
                gcvr: Some(gcvr.clone()),
            })
            .copied()
        {
            return Some(texture);
        }
    }
    textures_by_source_usage
        .get(&SourceTextureUsageKey {
            ltex: ltex.to_owned(),
            gcvr: None,
        })
        .copied()
}

fn land_texture_layer_field(
    signature: &str,
    texture_object_id: u32,
    plugin_name: &str,
    quadrant: u8,
    layer: i16,
) -> String {
    // v2/v5 baseline, known-good for grass; CK's re-save values (BTXT=1/ATXT=127) change nothing.
    let unknown_byte_3 = if signature == "BTXT" { 2 } else { 0 };
    format!(
        "    - {}:\n        Texture:\n          reference:\n            plugin: {}\n            object_id: \"{}\"\n        Quadrant: {}\n        UnknownByte3: {}\n        Layer: {}\n",
        signature,
        plugin_name,
        form_id_hex(texture_object_id),
        quadrant,
        unknown_byte_3,
        layer
    )
}

fn texture_slot_path(value: &str) -> String {
    let normalized = value.trim().replace('\\', "/");
    let stripped = normalized
        .strip_prefix("textures/")
        .or_else(|| normalized.strip_prefix("Textures/"))
        .unwrap_or(&normalized);
    stripped.replace('/', "\\")
}

fn cell_editor_id(worldspace_editor_id: &str, cell_x: i32, cell_y: i32) -> String {
    // CK silently strips '_' from CELL EditorIDs on first save. Emit the stripped form so the local YAML, local ESP
    // and deployed ESP agree.
    format!(
        "{}CellX{}Y{}",
        worldspace_editor_id,
        coordinate_token(cell_x),
        coordinate_token(cell_y)
    )
}

fn coordinate_token(value: i32) -> String {
    let sign = if value < 0 { 'N' } else { 'P' };
    format!("{sign}{:03}", value.unsigned_abs())
}

fn safe_editor_token(value: &str) -> String {
    let token = value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect::<String>()
        .trim_matches('_')
        .to_string();
    if token.is_empty() {
        "Grass".to_string()
    } else {
        token
    }
}

fn load_preserved_terrain_ids(
    options: &ConvertOptions,
) -> Result<PreservedTerrainIds, AuthoringEmitError> {
    let mut preserved = PreservedTerrainIds::default();
    if !options.preserve_source_ids {
        return Ok(preserved);
    }

    merge_preserved_terrain_ids_payload(options, &mut preserved)?;

    let source_worldspace_authoring_dir = options.source_worldspace_authoring_dir.trim();
    if source_worldspace_authoring_dir.is_empty() {
        return Ok(preserved);
    }

    let worldspace_dir = PathBuf::from(source_worldspace_authoring_dir);
    if !source_vfs::is_dir(&worldspace_dir) {
        return Ok(preserved);
    }

    let world_record = worldspace_dir.join("RecordData.yaml");
    if source_vfs::is_file(&world_record) {
        preserved.world_form_id = read_first_form_id(&world_record)?;
        if let Some(world_form_id) = preserved.world_form_id {
            preserved
                .used_object_ids
                .insert(world_form_id & 0x00FF_FFFF);
        }
        preserved.world_editor_id = read_record_eid(&world_record)?;
    }
    scan_preserved_record_data_files(&worldspace_dir, &mut preserved, true)?;
    Ok(preserved)
}

fn merge_preserved_terrain_ids_payload(
    options: &ConvertOptions,
    preserved: &mut PreservedTerrainIds,
) -> Result<(), AuthoringEmitError> {
    let payload_text = options.source_worldspace_terrain_ids_json.trim();
    if payload_text.is_empty() {
        return Ok(());
    }

    let payload: SourceWorldspaceTerrainIdsPayload = serde_json::from_str(payload_text)?;
    if let Some(world_form_id) = nonzero_object_id(payload.world_form_id) {
        preserved.world_form_id = Some(world_form_id);
        preserved.used_object_ids.insert(world_form_id);
    }
    if let Some(world_editor_id) = nonempty_trimmed(payload.world_editor_id) {
        preserved.world_editor_id = Some(world_editor_id);
    }
    for cell in payload.cells {
        let cell_form_id = nonzero_object_id(Some(cell.cell_form_id));
        let land_form_id = nonzero_object_id(cell.land_form_id);
        if let Some(id) = cell_form_id {
            preserved.used_object_ids.insert(id);
        }
        if let Some(id) = land_form_id {
            preserved.used_object_ids.insert(id);
        }
        preserved.cells.insert(
            (cell.x, cell.y),
            PreservedCellIds {
                cell_form_id,
                cell_editor_id: nonempty_trimmed(Some(cell.cell_editor_id)),
                land_form_id,
            },
        );
    }
    Ok(())
}

fn nonzero_object_id(value: Option<u32>) -> Option<u32> {
    value.map(|id| id & 0x00FF_FFFF).filter(|id| *id != 0)
}

fn nonempty_trimmed(value: Option<String>) -> Option<String> {
    value
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// One worldspace's CELL, LAND and texture FormIDs, planned before its cells are built.
pub struct PlannedTerrainIds {
    id_plan: TerrainIdPlan,
    emitted_textures: Vec<EmittedTexture>,
    timings: Vec<TimingEntry>,
}

/// Hands out FormIDs to worldspaces one after another. FormIDs are the only thing a worldspace takes from the ones
/// before it, so once planned, worldspaces can be built in any order.
pub struct TerrainIdPlanner {
    used_object_ids: ObjectIdSet,
    window: Option<WindowCursor>,
}

impl TerrainIdPlanner {
    /// `window` is the top-down range fresh ids come from, (highest, floor).
    pub fn new(reserved_object_ids: impl IntoIterator<Item = u32>, window: Option<(u32, u32)>, keyed: Option<KeyedIds>) -> Self {
        Self {
            used_object_ids: reserved_object_ids.into_iter().map(|id| id & 0x00FF_FFFF).filter(|id| *id != 0).collect(),
            window: window.map(|(top, floor)| WindowCursor { next: top.min(0x00FF_FFFF), floor: floor.max(0x800), keyed }),
        }
    }

    fn for_options(options: &ConvertOptions) -> Self {
        Self::new(options.reserved_object_ids.iter().copied(), options.fresh_id_window, options.keyed_ids.clone())
    }

    pub fn plan(&mut self, options: &ConvertOptions, prepared: &PreparedTerrainSource) -> Result<PlannedTerrainIds, AuthoringEmitError> {
        let mut options = options.clone();
        resolve_full_extent_sentinel(&mut options, prepared.btd.header());
        let cells_x = cell_span(options.source_min_x, options.source_max_x)?;
        let cells_y = cell_span(options.source_min_y, options.source_max_y)?;
        self.plan_range(&options, cells_x, cells_y)
    }

    fn plan_range(&mut self, options: &ConvertOptions, cells_x: usize, cells_y: usize) -> Result<PlannedTerrainIds, AuthoringEmitError> {
        let mut timings = Vec::new();
        let started = Instant::now();
        let preserved = load_preserved_terrain_ids(options)?;
        push_timing(&mut timings, "metadata_and_texture_setup.load_preserved_terrain_ids", started);

        let started = Instant::now();
        let id_plan = build_terrain_id_plan(options, &preserved, cells_x, cells_y, &mut self.used_object_ids, &mut self.window)?;
        push_timing(&mut timings, "metadata_and_texture_setup.build_terrain_id_plan", started);

        let started = Instant::now();
        let converted_textures = load_converted_textures(options)?;
        push_timing(&mut timings, "metadata_and_texture_setup.load_converted_textures", started);

        let started = Instant::now();
        let emitted_textures = assign_texture_form_ids(
            id_plan.next_object_id_after_terrain,
            converted_textures,
            options.preserve_source_ids,
            &mut self.used_object_ids,
            self.window.as_mut(),
        )?;
        push_timing(&mut timings, "metadata_and_texture_setup.assign_texture_form_ids", started);
        Ok(PlannedTerrainIds { id_plan, emitted_textures, timings })
    }
}

fn build_terrain_id_plan(
    options: &ConvertOptions,
    preserved: &PreservedTerrainIds,
    cells_x: usize,
    cells_y: usize,
    used_object_ids: &mut ObjectIdSet,
    window: &mut Option<WindowCursor>,
) -> Result<TerrainIdPlan, AuthoringEmitError> {
    let worldspace_identity = options.worldspace_editor_id.trim().to_ascii_lowercase();
    let mut max_object_id = used_object_ids.max().unwrap_or(0);
    let world_form_id = planned_world_form_id(options, preserved, used_object_ids, window.as_mut())?;
    max_object_id = max_object_id.max(world_form_id & 0x00FF_FFFF);
    let mut planned_cells = preserved.cells.clone();
    let use_preserved_ids = options.preserve_source_ids && !preserved.used_object_ids.is_empty();
    let mut missing_cell_ids = Vec::new();
    let mut missing_land_ids = Vec::new();
    let mut index = 0u32;

    for cell_y in options.source_min_y..=options.source_max_y {
        for cell_x in options.source_min_x..=options.source_max_x {
            if use_preserved_ids {
                let planned_cell = planned_cells.entry((cell_x, cell_y)).or_default();
                if !claim_planned_object_id(
                    planned_cell.cell_form_id,
                    used_object_ids,
                    &mut max_object_id,
                ) {
                    planned_cell.cell_form_id = None;
                    missing_cell_ids.push((cell_x, cell_y));
                }
                if !claim_planned_object_id(
                    planned_cell.land_form_id,
                    used_object_ids,
                    &mut max_object_id,
                ) {
                    planned_cell.land_form_id = None;
                    missing_land_ids.push((cell_x, cell_y));
                }
            } else if let Some(window) = window.as_mut() {
                let planned_cell = planned_cells.entry((cell_x, cell_y)).or_default();
                let identity = format!("{worldspace_identity}|{cell_x}|{cell_y}");
                planned_cell.cell_form_id = Some(claim_or_take_object_id(planned_cell.cell_form_id, used_object_ids, window, "CELL.exterior", &identity)?);
                planned_cell.land_form_id = Some(claim_or_take_object_id(planned_cell.land_form_id, used_object_ids, window, "LAND", &identity)?);
            } else {
                let planned_cell = planned_cells.entry((cell_x, cell_y)).or_default();
                let cell_id = planned_cell
                    .cell_form_id
                    .unwrap_or_else(|| cell_form_id(options, index));
                let land_id = planned_cell
                    .land_form_id
                    .unwrap_or_else(|| land_form_id(options, index));
                planned_cell.cell_form_id = Some(claim_or_allocate_object_id(
                    cell_id,
                    used_object_ids,
                    &mut max_object_id,
                )?);
                planned_cell.land_form_id = Some(claim_or_allocate_object_id(
                    land_id,
                    used_object_ids,
                    &mut max_object_id,
                )?);
            }
            index = index.checked_add(1).ok_or_else(|| {
                AuthoringEmitError::Message("terrain form ID allocation overflow".to_string())
            })?;
        }
    }

    let expected_count = checked_cell_count(cells_x, cells_y)?;
    if index != expected_count {
        return Err(AuthoringEmitError::Message(
            "terrain cell ID planning count mismatch".to_string(),
        ));
    }

    if use_preserved_ids {
        let mut next_synthetic_id = max_object_id.checked_add(1).ok_or_else(|| {
            AuthoringEmitError::Message("terrain form ID allocation overflow".to_string())
        })?;
        let mut fresh = |used: &mut ObjectIdSet, kind: &str, identity: &str| match window.as_mut() {
            Some(window) => window.take_keyed(used, kind, identity),
            None => allocate_unused_object_id(used, &mut next_synthetic_id),
        };
        for (cell_x, cell_y) in missing_cell_ids {
            let id = fresh(used_object_ids, "CELL.exterior", &format!("{worldspace_identity}|{cell_x}|{cell_y}"))?;
            planned_cells
                .entry((cell_x, cell_y))
                .or_default()
                .cell_form_id = Some(id);
        }
        for (cell_x, cell_y) in missing_land_ids {
            let id = fresh(used_object_ids, "LAND", &format!("{worldspace_identity}|{cell_x}|{cell_y}"))?;
            planned_cells
                .entry((cell_x, cell_y))
                .or_default()
                .land_form_id = Some(id);
        }
        max_object_id = used_object_ids
            .max()
            .unwrap_or(world_form_id & 0x00FF_FFFF);
    }

    let next_object_id_after_terrain = max_object_id.checked_add(1).ok_or_else(|| {
        AuthoringEmitError::Message("terrain form ID allocation overflow".to_string())
    })?;

    Ok(TerrainIdPlan {
        world_form_id,
        world_editor_id: preserved.world_editor_id.clone(),
        preserved_cells: planned_cells,
        source_backed: use_preserved_ids,
        next_object_id_after_terrain,
    })
}

#[derive(Clone, Debug)]
struct WindowCursor {
    next: u32,
    /// At least 0x800, so `next - 1` never wraps.
    floor: u32,
    keyed: Option<KeyedIds>,
}

impl WindowCursor {
    fn take_keyed(&mut self, used_object_ids: &mut ObjectIdSet, kind: &str, identity: &str) -> Result<u32, AuthoringEmitError> {
        let Some(keyed) = self.keyed.clone() else { return self.take(used_object_ids) };
        let (next, floor) = (&mut self.next, self.floor);
        let used = &*used_object_ids;
        let id = keyed
            .0
            .resolve(kind, identity, &|id| used.contains(&id), &mut || {
                while *next >= floor && used.contains(next) {
                    *next -= 1;
                }
                (*next >= floor).then(|| std::mem::replace(next, *next - 1))
            })
            .map_err(AuthoringEmitError::Message)?;
        used_object_ids.insert(id);
        Ok(id)
    }

    fn take(&mut self, used_object_ids: &mut ObjectIdSet) -> Result<u32, AuthoringEmitError> {
        while self.next >= self.floor && used_object_ids.contains(&self.next) {
            self.next -= 1;
        }
        if self.next < self.floor {
            return Err(AuthoringEmitError::Message("terrain: the converter id window is full".to_string()));
        }
        let id = self.next;
        used_object_ids.insert(id);
        self.next -= 1;
        Ok(id)
    }
}

fn claim_or_take_object_id(candidate: Option<u32>, used_object_ids: &mut ObjectIdSet, window: &mut WindowCursor, kind: &str, identity: &str) -> Result<u32, AuthoringEmitError> {
    match candidate.map(|id| id & 0x00FF_FFFF).filter(|id| *id != 0) {
        Some(id) if used_object_ids.insert(id) => Ok(id),
        _ => window.take_keyed(used_object_ids, kind, identity),
    }
}

/// One bit per object id: hashing the target's reserved ids (~4.5M for Starfield->FO4) into a `HashSet`
/// costs ~0.15 s per worldspace; this is 2 MB.
#[derive(Debug, Default)]
struct ObjectIdSet {
    words: Vec<u64>,
}

impl ObjectIdSet {
    fn split(id: u32) -> (usize, u64) {
        ((id >> 6) as usize, 1 << (id & 63))
    }

    fn contains(&self, id: &u32) -> bool {
        let (word, bit) = Self::split(*id);
        self.words.get(word).is_some_and(|w| w & bit != 0)
    }

    fn insert(&mut self, id: u32) -> bool {
        let (word, bit) = Self::split(id);
        if word >= self.words.len() {
            self.words.resize((word + 1).max(1 << 18), 0);
        }
        let added = self.words[word] & bit == 0;
        self.words[word] |= bit;
        added
    }

    fn remove(&mut self, id: &u32) -> bool {
        let (word, bit) = Self::split(*id);
        let Some(w) = self.words.get_mut(word) else { return false };
        let present = *w & bit != 0;
        *w &= !bit;
        present
    }

    fn max(&self) -> Option<u32> {
        let (word, bits) = self.words.iter().enumerate().rev().find(|(_, w)| **w != 0)?;
        Some(((word as u32) << 6) + 63 - bits.leading_zeros())
    }
}

impl FromIterator<u32> for ObjectIdSet {
    fn from_iter<I: IntoIterator<Item = u32>>(ids: I) -> Self {
        let mut set = Self::default();
        for id in ids {
            set.insert(id);
        }
        set
    }
}

fn planned_world_form_id(
    options: &ConvertOptions,
    preserved: &PreservedTerrainIds,
    used_object_ids: &mut ObjectIdSet,
    window: Option<&mut WindowCursor>,
) -> Result<u32, AuthoringEmitError> {
    let configured_world_form_id = terrain_world_form_id(options);
    // In the window `first_form_id` is no claim on an id: a world with none takes the window's next.
    let fallback_world_form_id = if window.is_some() { 0 } else { configured_world_form_id };
    let world_form_id = if options.world_form_id != 0 {
        configured_world_form_id
    } else {
        preserved.world_form_id.unwrap_or(fallback_world_form_id) & 0x00FF_FFFF
    };
    let world_object_id = world_form_id & 0x00FF_FFFF;
    if options.world_form_id != 0 {
        used_object_ids.remove(&world_object_id);
        used_object_ids.insert(world_object_id);
        return Ok(world_form_id);
    }
    if world_object_id != 0 && used_object_ids.insert(world_object_id) {
        return Ok(world_form_id);
    }
    if let Some(window) = window {
        return window.take_keyed(used_object_ids, "WRLD.terrain", options.worldspace_editor_id.trim().to_ascii_lowercase().as_str());
    }
    let mut next_object_id = used_object_ids
        .max()
        .unwrap_or(configured_world_form_id & 0x00FF_FFFF)
        .checked_add(1)
        .ok_or_else(|| {
            AuthoringEmitError::Message("terrain form ID allocation overflow".to_string())
        })?;
    allocate_unused_object_id(used_object_ids, &mut next_object_id)
}

fn claim_planned_object_id(
    object_id: Option<u32>,
    used_object_ids: &mut ObjectIdSet,
    max_object_id: &mut u32,
) -> bool {
    let Some(object_id) = object_id else {
        return false;
    };
    let object_id = object_id & 0x00FF_FFFF;
    if object_id == 0 || !used_object_ids.insert(object_id) {
        return false;
    }
    *max_object_id = (*max_object_id).max(object_id);
    true
}

fn claim_or_allocate_object_id(
    object_id: u32,
    used_object_ids: &mut ObjectIdSet,
    max_object_id: &mut u32,
) -> Result<u32, AuthoringEmitError> {
    let object_id = object_id & 0x00FF_FFFF;
    if object_id != 0 && used_object_ids.insert(object_id) {
        *max_object_id = (*max_object_id).max(object_id);
        return Ok(object_id);
    }
    let mut next_object_id = max_object_id.checked_add(1).ok_or_else(|| {
        AuthoringEmitError::Message("terrain form ID allocation overflow".to_string())
    })?;
    let allocated = allocate_unused_object_id(used_object_ids, &mut next_object_id)?;
    *max_object_id = (*max_object_id).max(allocated);
    Ok(allocated)
}

fn allocate_unused_object_id(
    used_object_ids: &mut ObjectIdSet,
    next_object_id: &mut u32,
) -> Result<u32, AuthoringEmitError> {
    while used_object_ids.contains(next_object_id) {
        *next_object_id = next_object_id.checked_add(1).ok_or_else(|| {
            AuthoringEmitError::Message("terrain form ID allocation overflow".to_string())
        })?;
    }
    let id = *next_object_id;
    used_object_ids.insert(id);
    *next_object_id = next_object_id.checked_add(1).ok_or_else(|| {
        AuthoringEmitError::Message("terrain form ID allocation overflow".to_string())
    })?;
    Ok(id)
}

fn read_first_form_id(path: &Path) -> Result<Option<u32>, AuthoringEmitError> {
    let file = source_vfs::open(path)?;
    let reader = BufReader::new(file);
    for line in reader.lines() {
        let line = line?;
        if let Some((key, value)) = line_key_value(&line) {
            if key == "form_id" {
                return Ok(object_id_from_value(&value));
            }
        }
    }
    Ok(None)
}

fn read_record_eid(path: &Path) -> Result<Option<String>, AuthoringEmitError> {
    let file = source_vfs::open(path)?;
    let reader = BufReader::new(file);
    for line in reader.lines() {
        let line = line?;
        if let Some((key, value)) = line_key_value(&line) {
            if (key == "eid" || key == "editor_id") && !value.is_empty() {
                return Ok(Some(value));
            }
        }
    }
    Ok(None)
}

fn scan_preserved_record_data_files(
    dir: &Path,
    preserved: &mut PreservedTerrainIds,
    is_worldspace_root: bool,
) -> Result<(), AuthoringEmitError> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if source_vfs::is_dir(&path) {
            scan_preserved_record_data_files(&path, preserved, false)?;
        } else if path.file_name().and_then(|name| name.to_str()) == Some("RecordData.yaml") {
            if is_worldspace_root {
                continue;
            }
            if let Some(((cell_x, cell_y), cell_ids)) = read_preserved_cell_ids(&path, preserved)? {
                preserved.cells.insert((cell_x, cell_y), cell_ids);
            }
        }
    }
    Ok(())
}

fn read_preserved_cell_ids(
    path: &Path,
    preserved: &mut PreservedTerrainIds,
) -> Result<Option<((i32, i32), PreservedCellIds)>, AuthoringEmitError> {
    let file = source_vfs::open(path)?;
    let reader = BufReader::new(file);
    let mut is_cell = false;
    let mut in_landscape = false;
    let mut expect_xclc_data = false;
    let mut cell_x = None;
    let mut cell_y = None;
    let mut cell_form_id = None;
    let mut cell_editor_id = None;
    let mut land_form_id = None;
    let mut saw_grid = false;
    let mut in_cell_children = false;

    for line in reader.lines() {
        let line = line?;
        let stripped = line.trim();
        if stripped == "Landscape:" {
            in_landscape = true;
            continue;
        }
        if stripped == "Persistent:"
            || stripped == "Temporary:"
            || stripped == "VisibleWhenDistant:"
            || stripped == "NavigationMeshes:"
        {
            in_cell_children = true;
        }
        if let Some((key, value)) = line_key_value(&line) {
            match key.as_str() {
                "signature" if value == "CELL" => is_cell = true,
                "Grid" => {
                    saw_grid = true;
                    is_cell = true;
                }
                "signature" if value == "XCLC" => expect_xclc_data = true,
                "eid" | "editor_id"
                    if !in_landscape && !in_cell_children && cell_editor_id.is_none() =>
                {
                    cell_editor_id = Some(value);
                }
                "form_id" => {
                    let object_id = object_id_from_value(&value);
                    if let Some(id) = object_id {
                        preserved.used_object_ids.insert(id & 0x00FF_FFFF);
                    }
                    if in_landscape && land_form_id.is_none() {
                        land_form_id = object_id;
                    } else if !in_landscape && cell_form_id.is_none() {
                        cell_form_id = object_id;
                    }
                }
                "data_hex" if expect_xclc_data => {
                    if let Some((x, y)) = cell_coords_from_xclc_hex(&value) {
                        cell_x = Some(x);
                        cell_y = Some(y);
                        is_cell = true;
                    }
                    expect_xclc_data = false;
                }
                "X" if cell_x.is_none() => {
                    cell_x = value.parse::<i32>().ok();
                    saw_grid = true;
                }
                "Y" if cell_y.is_none() => {
                    cell_y = value.parse::<i32>().ok();
                    saw_grid = true;
                }
                _ => {}
            }
        }
    }

    if !is_cell && !(saw_grid && cell_form_id.is_some()) {
        return Ok(None);
    }
    if saw_grid {
        cell_x = Some(cell_x.unwrap_or(0));
        cell_y = Some(cell_y.unwrap_or(0));
    }
    let Some(cell_x) = cell_x else {
        return Ok(None);
    };
    let Some(cell_y) = cell_y else {
        return Ok(None);
    };
    Ok(Some((
        (cell_x, cell_y),
        PreservedCellIds {
            cell_form_id,
            cell_editor_id,
            land_form_id,
        },
    )))
}

fn line_key_value(line: &str) -> Option<(String, String)> {
    let (key, value) = line.trim().split_once(':')?;
    let key = key
        .trim()
        .trim_start_matches("- ")
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim()
        .to_string();
    Some((key, unquote_yaml_scalar(value)))
}

fn unquote_yaml_scalar(value: &str) -> String {
    value
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim()
        .to_string()
}

fn object_id_from_value(value: &str) -> Option<u32> {
    let object_id = value.split(':').next().unwrap_or(value).trim();
    u32::from_str_radix(object_id.trim_start_matches("0x"), 16)
        .ok()
        .map(|value| value & 0x00FF_FFFF)
}

fn cell_coords_from_xclc_hex(value: &str) -> Option<(i32, i32)> {
    let hex: String = value.chars().filter(|ch| ch.is_ascii_hexdigit()).collect();
    if hex.len() < 16 {
        return None;
    }
    let mut bytes = [0u8; 8];
    for index in 0..8 {
        bytes[index] = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).ok()?;
    }
    let x = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let y = i32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    Some((x, y))
}

fn cell_span(min: i32, max: i32) -> Result<usize, AuthoringEmitError> {
    let span = i64::from(max) - i64::from(min) + 1;
    usize::try_from(span)
        .map_err(|_| AuthoringEmitError::Message("cell range span overflow".to_string()))
}

fn checked_cell_count(cells_x: usize, cells_y: usize) -> Result<u32, AuthoringEmitError> {
    let count = cells_x
        .checked_mul(cells_y)
        .ok_or_else(|| AuthoringEmitError::Message("cell count overflow".to_string()))?;
    u32::try_from(count)
        .map_err(|_| AuthoringEmitError::Message("cell count exceeds u32".to_string()))
}

#[cfg(test)]
fn next_terrain_object_id(first_form_id: u32, cell_count: u32) -> Result<u32, AuthoringEmitError> {
    first_form_id
        .checked_add(1)
        .and_then(|value| value.checked_add(cell_count.checked_mul(2)?))
        .ok_or_else(|| AuthoringEmitError::Message("form ID allocation overflow".to_string()))
}

fn next_texture_object_id(
    first_texture_object_id: u32,
    textures: &[EmittedTexture],
) -> Result<u32, AuthoringEmitError> {
    let mut next_object_id = first_texture_object_id;
    for texture in textures {
        for object_id in std::iter::once(texture.txst_object_id)
            .chain(std::iter::once(texture.ltex_object_id))
            .chain(texture.grass_object_ids.iter().copied())
        {
            if object_id >= next_object_id {
                next_object_id = object_id.checked_add(1).ok_or_else(|| {
                    AuthoringEmitError::Message("texture form ID allocation overflow".to_string())
                })?;
            }
        }
    }
    Ok(next_object_id)
}

fn zstring_hex(value: &str) -> String {
    let mut bytes = value.as_bytes().to_vec();
    bytes.push(0);
    bytes_hex(&bytes)
}

fn bytes_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    let mut hex = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        hex.push(char::from(DIGITS[usize::from(byte >> 4)]));
        hex.push(char::from(DIGITS[usize::from(byte & 0x0F)]));
    }
    hex
}

fn yaml_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn u16_hex(value: u16) -> String {
    bytes_hex(&value.to_le_bytes())
}

fn u32_hex(value: u32) -> String {
    bytes_hex(&value.to_le_bytes())
}

fn i32_hex(value: i32) -> String {
    bytes_hex(&value.to_le_bytes())
}

fn f32_hex(value: f32) -> String {
    bytes_hex(&value.to_le_bytes())
}

fn master_form_id(object_id: u32) -> u32 {
    object_id & 0x00FF_FFFF
}

fn normalize_source_form_key(value: &str) -> String {
    format!("{:06X}", object_id_from_source_form_key(value).unwrap_or(0))
}

fn floor_div(value: i32, divisor: i32) -> i32 {
    let quotient = value / divisor;
    let remainder = value % divisor;
    if remainder != 0 && ((remainder < 0) != (divisor < 0)) {
        quotient - 1
    } else {
        quotient
    }
}

fn cell_form_id(options: &ConvertOptions, index: u32) -> u32 {
    first_cell_form_id(options) + index * 2
}

fn land_form_id(options: &ConvertOptions, index: u32) -> u32 {
    first_cell_form_id(options) + 1 + index * 2
}

fn terrain_world_form_id(options: &ConvertOptions) -> u32 {
    if options.world_form_id != 0 {
        options.world_form_id
    } else {
        options.first_form_id
    }
}

fn first_cell_form_id(options: &ConvertOptions) -> u32 {
    if options.first_cell_form_id != 0 {
        options.first_cell_form_id
    } else {
        options.first_form_id + 1
    }
}

fn form_id_hex(value: u32) -> String {
    format!("{:06X}", value & 0x00FF_FFFF)
}

fn compact_form_id_hex(value: u32) -> String {
    format!("{:x}", value & 0x00FF_FFFF)
}

fn source_ltex_form_key(value: u32, is_starfield_layout: bool) -> String {
    let plugin_name = if is_starfield_layout {
        "Starfield.esm"
    } else {
        "SeventySix.esm"
    };
    format!("{:06X}:{plugin_name}", value & 0x00FF_FFFF)
}

fn default_first_form_id() -> u32 {
    0x000800
}

fn default_water_object_id() -> u32 {
    FO4_DEFAULT_WATER_OBJECT_ID
}

fn deserialize_u32_or_default<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<u32>::deserialize(deserializer)?.unwrap_or_else(default_first_form_id))
}

fn deserialize_u32_or_zero<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<u32>::deserialize(deserializer)?.unwrap_or_default())
}

fn deserialize_string_or_default<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan_ids(options: &ConvertOptions, preserved: &PreservedTerrainIds, cells_x: usize, cells_y: usize) -> Result<TerrainIdPlan, AuthoringEmitError> {
        let TerrainIdPlanner { mut used_object_ids, mut window } = TerrainIdPlanner::for_options(options);
        build_terrain_id_plan(options, preserved, cells_x, cells_y, &mut used_object_ids, &mut window)
    }

    #[test]
    fn dense_alpha_preserves_full_resolution_slot_changes() {
        let mut ordered_layers = vec![None; 32];
        ordered_layers[0] = Some(0x300);
        ordered_layers[8] = Some(0x300);
        ordered_layers[1] = Some(0x100);
        ordered_layers[2] = Some(0x200);
        ordered_layers[9] = Some(0x200);
        let mut texture_ids = vec![None; CELL_SOURCE_SAMPLES * CELL_SOURCE_SAMPLES];
        for y in 0..CELL_SOURCE_SAMPLES {
            for x in 0..CELL_SOURCE_SAMPLES {
                texture_ids[y * CELL_SOURCE_SAMPLES + x] =
                    Some(if x & 1 == 0 { 0x100 } else { 0x200 });
            }
            texture_ids[y * CELL_SOURCE_SAMPLES + 63] = Some(0x100);
            texture_ids[y * CELL_SOURCE_SAMPLES + 64] = Some(0x200);
        }

        let blend = GlobalLandscapeBlend::from_vertices(0, 0, 1, 1,
            vec![HashMap::from([(0x300, 1.0)]); 33 * 33]);
        let planes = dense_alpha_planes(&texture_ids, &ordered_layers, &blend, 0, 0)
            .expect("dense alpha").expect("planes");
        assert_eq!(planes.len(), crate::btd4::ALPH_PLANE_COUNT);
        assert_eq!(planes[0][65 + 10], u8::MAX);
        assert_eq!(planes[0][65 + 11], 0);
        assert_eq!(planes[1][65 + 10], 0);
        assert_eq!(planes[1][65 + 11], u8::MAX);
        assert_eq!(planes[0][64], 0);
        assert_eq!(planes[7][0], 0);
    }


    #[test]
    fn dense_alpha_six_layers_match_different_base_quadrant_and_cell_edges() {
        let vertices = (0..33).flat_map(|_| (0..65).map(|x| {
            let (a,b) = if x == 16 || x == 32 || x == 48 { (6.0, 5.0) }
                else if (x / 16) % 2 == 0 { (50.0, 5.0) } else { (6.0, 50.0) };
            HashMap::from([(1,a), (2,b), (3,4.0), (4,3.0), (5,2.0), (6,1.0)])
        })).collect();
        let blend = GlobalLandscapeBlend::from_vertices(0, 0, 2, 1, vertices);
        let left = dense_test_layers(&blend, 0, 0);
        let right = dense_test_layers(&blend, 1, 0);
        assert_ne!(left[0], left[8], "the regression needs distinct quadrant bases");
        assert_ne!(left[8], right[0], "the regression needs distinct cell-edge bases");
        assert!(left.contains(&Some(6)) && right.contains(&Some(6)));
        let ids = vec![Some(6); 128 * 128];
        let a = dense_alpha_planes(&ids, &left, &blend, 0, 0).unwrap().unwrap();
        let b = dense_alpha_planes(&ids, &right, &blend, 1, 0).unwrap().unwrap();
        for y in 0..65 {
            assert_eq!(dense_test_effective(&a,&left,0,64,y), dense_test_effective(&a,&left,1,0,y));
            assert_eq!(dense_test_effective(&a,&left,1,64,y), dense_test_effective(&b,&right,0,0,y));
        }
        for x in 0..65 {
            assert_eq!(dense_test_effective(&a,&left,0,x,64), dense_test_effective(&a,&left,2,x,0));
        }
    }


    #[test]
    fn eight_material_sidecar_retains_identity_while_land_stays_within_native_capacity() {
        let weights = (1..=8u32).map(|id| (id, 1.0)).collect::<HashMap<_,_>>();
        let blend = GlobalLandscapeBlend::from_vertices(0,0,1,1,vec![weights;33*33]);
        let textures = (1..=8u32).map(|id| {
            let mut texture = test_emitted_texture(None,0x800+id,vec![]);
            texture.converted.source_ltex_form_key = format!("{id:06X}:SeventySix.esm");
            texture.txst_object_id = 0x900 + id;
            texture.converted.diffuse_rel_path = format!("textures/terrain/layer{id}_d.dds");
            texture
        }).collect::<Vec<_>>();
        let index = index_textures_by_source_usage(&textures);
        let mut dropped = 0;
        let result = build_land_texture_fields(0,0,&blend,&index,"B21_Test.esp",&mut dropped,false).unwrap();
        assert_eq!(dropped,0);
        assert_eq!(result.btd4_layer_object_ids.len(),32);
        for quadrant in 0..4 {
            let ids = result.btd4_layer_object_ids[quadrant*8..quadrant*8+8].iter()
                .copied().flatten().collect::<std::collections::BTreeSet<_>>();
            assert_eq!(ids,(0x801..=0x808).collect());
        }
        assert_eq!(result.layer_count,16);
        let mut output = AuthoringOutput::collect_only(PathBuf::new());
        write_texture_records(&mut output, &base_options(), &textures, "APPALACHIA").unwrap();
        let records = output.finish().records;
        assert_eq!(records.iter().filter(|record| record.signature == "LTEX").count(), 8);
        assert_eq!(records.iter().filter(|record| record.signature == "TXST").count(), 8);
        for id in 1..=8u32 {
            let ltex = records.iter().find(|record| record.signature == "LTEX" &&
                record.yaml.contains(&format!("form_id: \"{:06X}\"", 0x800 + id))).unwrap();
            assert!(ltex.yaml.contains(&format!("object_id: \"{:06X}\"", 0x900 + id)));
            let txst = records.iter().find(|record| record.signature == "TXST" &&
                record.yaml.contains(&format!("form_id: \"{:06X}\"", 0x900 + id))).unwrap();
            assert!(txst.yaml.contains(&format!("layer{id}_d.dds")));
        }
        for field in result.fields {
            if let LandTextureField::Layer { signature,layer,.. } = field {
                assert!(signature == "BTXT" || (signature == "ATXT" && (0..=2).contains(&layer)));
            }
        }
    }

    #[test]
    fn a_layer_that_only_exists_with_its_ground_cover_paints_the_land() {
        let blend = GlobalLandscapeBlend::from_vertices(0, 0, 1, 1, vec![HashMap::from([(1u32, 1.0)]); 33 * 33]);
        let mut texture = test_emitted_texture(None, 0x801, vec![]);
        texture.converted.source_ltex_form_key = "000001:Starfield.esm".to_owned();
        texture.converted.source_gcvr_form_key = Some("000002:Starfield.esm".to_owned());
        let textures = [texture];
        let result = build_land_texture_fields(0, 0, &blend, &index_textures_by_source_usage(&textures), "Starfield.esm", &mut 0, false).unwrap();
        assert_eq!(result.btd4_layer_object_ids[0], Some(0x801));
        assert_eq!((result.ground_cover_layer_count, result.no_ground_cover_layer_count), (4, 0));
    }

    fn dense_test_layers(blend: &GlobalLandscapeBlend, cell_x: i32, cell_y: i32) -> Vec<Option<u32>> {
        let mut layers = vec![None; 32];
        for q in 0..4 {
            let quad = blend.serialize_quadrant(cell_x,cell_y,q as u8).unwrap().unwrap();
            layers[q*8] = Some(quad.base_source_ltex_object_id);
            for (slot, (&id, bytes)) in quad.alpha_source_ltex_object_ids.iter().zip(&quad.alpha_vtxt).enumerate() {
                assert!(!bytes.is_empty());
                layers[q*8+slot+1] = Some(id);
            }
        }
        layers
    }

    fn dense_test_effective(planes: &[Vec<u8>], layers: &[Option<u32>], q: usize, x: usize, y: usize) -> HashMap<u32,u8> {
        let overlays: [u8;7] = std::array::from_fn(|slot| planes[q*7+slot][y*65+x]);
        let total: u16 = overlays.iter().map(|&v| u16::from(v)).sum();
        assert!(total <= 255);
        let weights = [255-total as u8,overlays[0],overlays[1],overlays[2],overlays[3],overlays[4],overlays[5],overlays[6]];
        weights.into_iter().enumerate().filter_map(|(slot,weight)|
            (weight > 0).then(|| (layers[q*8+slot].unwrap(),weight))).collect()
    }

    #[test]
    fn per_cell_quantization_matches_full_grid_quantization() {
        let width = 2 * LAND_CELL_INTERVALS + 1;
        let height = 2 * LAND_CELL_INTERVALS + 1;
        let values: Vec<f32> = (0..width * height)
            .map(|i| 100.0 + (i as f32) * 0.37 + ((i * 7) % 13) as f32)
            .collect();
        let grid = TargetHeightGrid {
            width,
            height,
            values,
        };
        let origin = grid.values[0];
        assert_ne!(origin, 0.0, "origin must be nonzero to exercise the offset");

        let full = quantize_target_grid_to_vhgt_lattice(&grid);
        for cell_y in 0..2 {
            for cell_x in 0..2 {
                let raw = extract_target_cell_heights(&grid, cell_x, cell_y);
                let per_cell = quantize_cell_heights_to_lattice(&raw, origin);
                let from_full = extract_target_cell_heights(&full, cell_x, cell_y);
                assert_eq!(per_cell.len(), from_full.len());
                for (a, b) in per_cell.iter().zip(from_full.iter()) {
                    assert_eq!(a.to_bits(), b.to_bits(), "cell ({cell_x},{cell_y})");
                }
            }
        }
    }

    fn base_options() -> ConvertOptions {
        let mut options = texture_usage_options(Path::new(""), 0, 0);
        options.worldspace_editor_id = "B21_Test".to_string();
        options
    }

    fn test_grass(form_key: &str, editor_id: &str) -> crate::texture_bridge::ConvertedTerrainGrass {
        crate::texture_bridge::ConvertedTerrainGrass {
            source_form_key: form_key.to_string(),
            source_editor_id: editor_id.to_string(),
            object_bounds: crate::texture_bridge::ConvertedGrassObjectBounds::default(),
            model_file_name: format!("landscape/grass/{editor_id}.nif"),
            model_information: String::new(),
            density: 0,
            max_slope: 0,
            position_range: 0.0,
            height_range: 0.0,
            color_range: 0.0,
            wave_period: 0.0,
            flags: Vec::new(),
            source_gcvr_form_keys: Vec::new(),
            target_form_key: None,
            fo76_dnam: None,
        }
    }

    fn test_converted(
        ltex_form_key: &str,
        txst_form_key: &str,
        grass: Vec<crate::texture_bridge::ConvertedTerrainGrass>,
    ) -> ConvertedTerrainTexture {
        ConvertedTerrainTexture {
            source_ltex_form_key: ltex_form_key.to_string(),
            source_ltex_editor_id: "LTest".to_string(),
            source_gcvr_form_key: None,
            source_gcvr_editor_id: None,
            source_txst_form_key: txst_form_key.to_string(),
            source_txst_editor_id: "LandscapeTest".to_string(),
            suffix: "Test".to_string(),
            diffuse_rel_path: "textures/terrain/test_d.dds".to_string(),
            normal_rel_path: "textures/terrain/test_n.dds".to_string(),
            specgloss_rel_path: "textures/terrain/test_s.dds".to_string(),
            glow_rel_path: "textures/terrain/test_g.dds".to_string(),
            material_type_object_id: None,
            material_type_plugin: None,
            havok_friction: 30,
            havok_restitution: 30,
            grass,
        }
    }

    #[test]
    fn texture_form_ids_follow_terrain_range_or_preserved_source_ids() {
        let terrain_next = next_terrain_object_id(0x800, 6144).expect("terrain range should fit");
        let emitted = assign_texture_form_ids(
            terrain_next,
            vec![test_converted("001234", "001235", Vec::new())],
            false,
            &mut ObjectIdSet::default(),
            None,
        )
        .expect("texture IDs");
        assert_eq!(emitted[0].txst_object_id, terrain_next);
        assert_eq!(emitted[0].ltex_object_id, terrain_next + 1);
        assert_eq!(
            next_texture_object_id(terrain_next, &emitted).unwrap(),
            terrain_next + 2
        );

        // (ltex, txst, grass, reserved) -> (txst id, ltex id, grass ids)
        let cases = [
            (
                "001234:SeventySix.esm",
                "001235:SeventySix.esm",
                Some("3900A5:SeventySix.esm"),
                vec![],
                (0x001235, 0x001234, vec![0x3900A5]),
            ),
            (
                "SeventySix.esm:003B1B",
                "SeventySix.esm:001235",
                Some("SeventySix.esm:3B396F"),
                vec![],
                (0x001235, 0x003B1B, vec![0x3B396F]),
            ),
            (
                "001234:SeventySix.esm",
                "001235:SeventySix.esm",
                None,
                vec![0x001235],
                (0x800, 0x001234, vec![]),
            ),
        ];
        for (ltex, txst, grass, reserved, (want_txst, want_ltex, want_grass)) in cases {
            let grass = grass
                .map(|key| vec![test_grass(key, "Forest76GrassObj03A")])
                .unwrap_or_default();
            let emitted = assign_texture_form_ids(
                0x800,
                vec![test_converted(ltex, txst, grass)],
                true,
                &mut reserved.into_iter().collect(),
                None,
            )
            .expect("texture IDs");
            assert_eq!(emitted[0].txst_object_id, want_txst, "{ltex}");
            assert_eq!(emitted[0].ltex_object_id, want_ltex, "{ltex}");
            assert_eq!(emitted[0].grass_object_ids, want_grass, "{ltex}");
        }
        let emitted = assign_texture_form_ids(
            0x800,
            vec![test_converted(
                "001234:SeventySix.esm",
                "001235:SeventySix.esm",
                vec![test_grass("3900A5:SeventySix.esm", "Forest76GrassObj03A")],
            )],
            true,
            &mut ObjectIdSet::default(),
            None,
        )
        .unwrap();
        assert_eq!(next_texture_object_id(0x800, &emitted).unwrap(), 0x3900A6);
        assert_eq!(normalize_source_form_key("SeventySix.esm:3B396F"), "3B396F");
    }

    #[test]
    fn texture_form_ids_share_txst_and_grass_across_gcvr_variants() {
        let grass = crate::texture_bridge::ConvertedTerrainGrass {
            source_form_key: "3900A5:SeventySix.esm".to_string(),
            source_editor_id: "Forest76GrassObj03A".to_string(),
            object_bounds: crate::texture_bridge::ConvertedGrassObjectBounds::default(),
            model_file_name: "landscape/grass/Forest76GrassObj03A.nif".to_string(),
            model_information: String::new(),
            density: 0,
            max_slope: 0,
            position_range: 12.0,
            height_range: 0.0,
            color_range: 0.0,
            wave_period: 0.0,
            flags: Vec::new(),
            source_gcvr_form_keys: Vec::new(),
            target_form_key: None,
            fo76_dnam: None,
        };
        let base = ConvertedTerrainTexture {
            source_ltex_form_key: "001234:SeventySix.esm".to_string(),
            source_ltex_editor_id: "LForestGrass01".to_string(),
            source_gcvr_form_key: None,
            source_gcvr_editor_id: None,
            source_txst_form_key: "001235:SeventySix.esm".to_string(),
            source_txst_editor_id: "LandscapeForestGrass01".to_string(),
            suffix: "ForestGrass".to_string(),
            diffuse_rel_path: "textures/terrain/test_d.dds".to_string(),
            normal_rel_path: "textures/terrain/test_n.dds".to_string(),
            specgloss_rel_path: "textures/terrain/test_s.dds".to_string(),
            glow_rel_path: "textures/terrain/test_g.dds".to_string(),
            material_type_object_id: None,
            material_type_plugin: None,
            havok_friction: 30,
            havok_restitution: 30,
            grass: Vec::new(),
        };
        let mut variant = base.clone();
        variant.source_gcvr_form_key = Some("011C67:SeventySix.esm".to_string());
        variant.source_gcvr_editor_id = Some("GCForestGrass01".to_string());
        variant.grass = vec![grass.clone()];
        let mut second_variant = variant.clone();
        second_variant.source_gcvr_form_key = Some("081263:SeventySix.esm".to_string());
        second_variant.source_gcvr_editor_id = Some("GCForestLeaves01".to_string());
        second_variant.grass = vec![grass];

        let emitted = assign_texture_form_ids(
            0x800,
            vec![base, variant, second_variant],
            true,
            &mut ObjectIdSet::default(),
            None,
        )
        .expect("texture IDs");

        assert_eq!(emitted[0].txst_object_id, 0x001235);
        assert_eq!(emitted[1].txst_object_id, 0x001235);
        assert_eq!(emitted[2].txst_object_id, 0x001235);
        assert_eq!(emitted[0].ltex_object_id, 0x001234);
        assert_ne!(emitted[1].ltex_object_id, 0x001234);
        assert_ne!(emitted[2].ltex_object_id, 0x001234);
        assert_ne!(emitted[1].ltex_object_id, emitted[2].ltex_object_id);
        assert_eq!(emitted[1].grass_object_ids, vec![0x3900A5]);
        assert_eq!(emitted[2].grass_object_ids, vec![0x3900A5]);
    }

    #[test]
    fn texture_records_emit_fo4_texture_slots_from_converted_paths() {
        let output_dir = std::env::temp_dir().join(format!(
            "terrain_native_texture_records_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("time should be after epoch")
                .as_nanos()
        ));
        let options = ConvertOptions {
            btd_path: String::new(),
            output_authoring_dir: String::new(),
            plugin_name: "B21_Test.esp".to_string(),
            worldspace_editor_id: "B21_Test".to_string(),
            source_min_x: 0,
            source_min_y: 0,
            source_max_x: 0,
            source_max_y: 0,
            first_form_id: 0x800,
            world_form_id: 0,
            first_cell_form_id: 0,
            resample_mode: "sample4".to_string(),
            debug_output_dir: String::new(),
            texture_manifest_path: String::new(),
            water_manifest_path: String::new(),
            emit_textures: true,
            export_heightmap: false,
            debug_flat_land: false,
            preserve_source_ids: true,
            reserved_object_ids: Vec::new(),
            source_worldspace_authoring_dir: String::new(),
            source_worldspace_terrain_ids_json: String::new(),
            heightmap_output_path: String::new(),
            btd4_output_path: String::new(),
            conversion_workers: None,
            land_skip_ground_cover_variants: false,
            reuse_existing_textures: false,
            fresh_id_window: None,
            keyed_ids: None,
        };
        let texture = EmittedTexture {
            converted: ConvertedTerrainTexture {
                source_ltex_form_key: "001234".to_string(),
                source_ltex_editor_id: "LTest".to_string(),
                source_gcvr_form_key: None,
                source_gcvr_editor_id: None,
                source_txst_form_key: "001235".to_string(),
                source_txst_editor_id: "LandscapeTest".to_string(),
                suffix: "Test".to_string(),
                diffuse_rel_path: "textures/terrain/test_d.dds".to_string(),
                normal_rel_path: "textures/terrain/test_n.dds".to_string(),
                specgloss_rel_path: "textures/terrain/test_s.dds".to_string(),
                glow_rel_path: "textures/terrain/test_g.dds".to_string(),
                material_type_object_id: Some("012F38".to_string()),
                material_type_plugin: None,
                havok_friction: 30,
                havok_restitution: 30,
                grass: Vec::new(),
            },
            txst_object_id: 0x900,
            ltex_object_id: 0x901,
            grass_object_ids: Vec::new(),
        };

        let mut output = AuthoringOutput::write_files(output_dir.clone());
        write_texture_records(&mut output, &options, &[texture.clone()], "APPALACHIA")
            .expect("texture records");
        let txst_path = output_dir
            .join("records")
            .join("TXST")
            .join("LandscapeTest - 000900_B21_Test.esp.yaml");
        let payload = source_vfs::read_to_string(txst_path).expect("txst yaml");
        let ltex_payload = source_vfs::read_to_string(output_dir
            .join("records")
            .join("LTEX")
            .join("LTest - 000901_B21_Test.esp.yaml"))
        .expect("ltex yaml");
        let _ = fs::remove_dir_all(&output_dir);

        assert!(payload.contains("- TexturesRgbAs:\n"));
        assert!(payload.contains("  - Diffuse: 'terrain\\test_d.dds'\n"));
        assert!(payload.contains("    NormalGloss: 'terrain\\test_n.dds'\n"));
        assert!(payload.contains("    SmoothSpec: 'terrain\\test_s.dds'\n"));
        assert!(!payload.contains("Glow:"));
        assert!(payload.contains("- Flags:\n  - NoSpecularMap\n"));
        assert!(!payload.contains("- Material:"));
        assert!(ltex_payload.contains("- TextureSet:\n"));
        assert!(ltex_payload.contains("      plugin: B21_Test.esp\n"));
        assert!(ltex_payload.contains("      object_id: \"000900\"\n"));
        assert!(ltex_payload.contains("- MaterialType:\n"));
        assert!(ltex_payload.contains("      plugin: Fallout4.esm\n"));
        assert!(ltex_payload.contains("      object_id: \"012F38\"\n"));

        assert_eq!(
            texture_slot_path("Textures/Landscape/Ground/DriedGrass01_D.dds"),
            "Landscape\\Ground\\DriedGrass01_D.dds"
        );
        assert_eq!(
            source_ltex_form_key(0xFF00_ABCD, false),
            "00ABCD:SeventySix.esm"
        );
        assert_eq!(
            source_ltex_form_key(0xFF00_ABCD, true),
            "00ABCD:Starfield.esm"
        );
    }

    #[test]
    fn texture_records_emit_local_grass_and_link_from_ltex() {
        let output_dir = std::env::temp_dir().join(format!(
            "terrain_native_texture_grass_records_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("time should be after epoch")
                .as_nanos()
        ));
        let options = ConvertOptions {
            btd_path: String::new(),
            output_authoring_dir: String::new(),
            plugin_name: "B21_Test.esp".to_string(),
            worldspace_editor_id: "B21_Test".to_string(),
            source_min_x: 0,
            source_min_y: 0,
            source_max_x: 0,
            source_max_y: 0,
            first_form_id: 0x800,
            world_form_id: 0,
            first_cell_form_id: 0,
            resample_mode: "sample4".to_string(),
            debug_output_dir: String::new(),
            texture_manifest_path: String::new(),
            water_manifest_path: String::new(),
            emit_textures: true,
            export_heightmap: false,
            debug_flat_land: false,
            preserve_source_ids: true,
            reserved_object_ids: Vec::new(),
            source_worldspace_authoring_dir: String::new(),
            source_worldspace_terrain_ids_json: String::new(),
            heightmap_output_path: String::new(),
            btd4_output_path: String::new(),
            conversion_workers: None,
            land_skip_ground_cover_variants: false,
            reuse_existing_textures: false,
            fresh_id_window: None,
            keyed_ids: None,
        };
        let texture = EmittedTexture {
            converted: ConvertedTerrainTexture {
                source_ltex_form_key: "001234".to_string(),
                source_ltex_editor_id: "LForestGrass01".to_string(),
                source_gcvr_form_key: None,
                source_gcvr_editor_id: None,
                source_txst_form_key: "001235".to_string(),
                source_txst_editor_id: "LandscapeForestGrass01".to_string(),
                suffix: "ForestGrass".to_string(),
                diffuse_rel_path: "textures/terrain/test_d.dds".to_string(),
                normal_rel_path: "textures/terrain/test_n.dds".to_string(),
                specgloss_rel_path: "textures/terrain/test_s.dds".to_string(),
                glow_rel_path: "textures/terrain/test_g.dds".to_string(),
                material_type_object_id: Some("012F46".to_string()),
                material_type_plugin: Some("Starfield.esm".to_string()),
                havok_friction: 30,
                havok_restitution: 30,
                grass: vec![crate::texture_bridge::ConvertedTerrainGrass {
                    source_form_key: "3900A5:SeventySix.esm".to_string(),
                    source_editor_id: "Forest76GrassObj03A".to_string(),
                    object_bounds: crate::texture_bridge::ConvertedGrassObjectBounds {
                        x1: -43,
                        y1: -26,
                        z1: -3,
                        x2: 28,
                        y2: 36,
                        z2: 54,
                    },
                    model_file_name: "landscape/grass/Forest76GrassObj03A.nif".to_string(),
                    model_information: "0400000A".to_string(),
                    density: 94,
                    max_slope: 57,
                    position_range: 0.1,
                    height_range: 0.3,
                    color_range: 0.2,
                    wave_period: 145.0,
                    flags: vec!["VertexLighting".to_string(), "FitToSlope".to_string()],
                    source_gcvr_form_keys: Vec::new(),
                    target_form_key: None,
                    fo76_dnam: None,
                }],
            },
            txst_object_id: 0x900,
            ltex_object_id: 0x901,
            grass_object_ids: vec![0x902],
        };

        let mut output = AuthoringOutput::write_files(output_dir.clone());
        write_texture_records(&mut output, &options, &[texture.clone()], "APPALACHIA")
            .expect("texture records");
        let ltex_payload = source_vfs::read_to_string(output_dir
            .join("records")
            .join("LTEX")
            .join("LForestGrass01 - 000901_B21_Test.esp.yaml"))
        .expect("ltex yaml");
        let grass_payload = source_vfs::read_to_string(output_dir
            .join("records")
            .join("GRAS")
            .join("Forest76GrassObj03A - 000902_B21_Test.esp.yaml"))
        .expect("grass yaml");
        let _ = fs::remove_dir_all(&output_dir);

        assert!(ltex_payload.contains("- Grass:\n"));
        assert!(ltex_payload.contains("      plugin: B21_Test.esp\n"));
        assert!(ltex_payload.contains("      object_id: \"000902\"\n"));
        assert!(ltex_payload.contains("- MaterialType:\n    reference:\n      plugin: Starfield.esm\n      object_id: \"012F46\"\n"));
        assert!(grass_payload.contains("eid: Forest76GrassObj03A\n"));
        assert!(
            grass_payload
                .contains("- ModelFileName: 'landscape\\grass\\Forest76GrassObj03A.nif'\n")
        );
        assert!(grass_payload.contains("- ModelInformation:\n    raw_hex: '0400000A'\n"));
        assert!(grass_payload.contains("    Density: 94\n"));
        assert!(grass_payload.contains("    MaxSlope: 57\n"));
        assert!(grass_payload.contains("    PositionRange: 0.1\n"));
        assert!(grass_payload.contains("    HeightRange: 0.3\n"));
        assert!(grass_payload.contains("    ColorRange: 0.2\n"));
        assert!(grass_payload.contains("    WavePeriod: 145\n"));
        assert!(grass_payload.contains("    - VertexLighting\n"));
        assert!(grass_payload.contains("    - FitToSlope\n"));

        let mut btd4_options = options.clone();
        btd4_options.btd4_output_path = "Terrain/B21TestWorld.btd4".to_string();
        let mut btd4_output = AuthoringOutput::collect_only(output_dir);
        write_texture_records(&mut btd4_output, &btd4_options, &[texture], "APPALACHIA")
            .expect("BTD4 texture records");
        let records = btd4_output.finish();
        let btd4_ltex = records
            .records
            .iter()
            .find(|record| record.signature == "LTEX")
            .expect("BTD4 LTEX");
        assert!(btd4_ltex.yaml.contains("- Grass:\n"));
        assert_eq!(
            records
                .records
                .iter()
                .filter(|record| record.signature == "GRAS")
                .count(),
            1
        );
    }

    #[test]
    fn preserved_terrain_ids_load_from_authoring_dir_or_plugin_payload() {
        let temp = tempfile::tempdir().expect("tempdir");
        let world_dir = temp.path().join("world");
        let cell_dir = world_dir.join("0, -1").join("0, -1").join("3, -2");
        fs::create_dir_all(&cell_dir).expect("temp source cell dir");
        fs::write(
            world_dir.join("RecordData.yaml"),
            "signature: WRLD\nform_id: \"25DA15:SeventySix.esm\"\neid: APPALACHIA\n",
        )
        .expect("source world yaml");
        fs::write(
            cell_dir.join("RecordData.yaml"),
            "signature: CELL\nform_id: \"52ACBF:SeventySix.esm\"\neid: AppalachiaCell3Minus2\nsubrecords:\n  - signature: XCLC\n    data_hex: \"03000000FEFFFFFF00000000\"\nLandscape:\n  signature: LAND\n  form_id: \"52ACC0:SeventySix.esm\"\n",
        )
        .expect("source cell yaml");
        let mut from_dir = base_options();
        from_dir.plugin_name = "B21_Test.esm".to_string();
        from_dir.source_min_x = 3;
        from_dir.source_max_x = 3;
        from_dir.source_min_y = -2;
        from_dir.source_max_y = -2;
        from_dir.preserve_source_ids = true;
        let mut from_json = from_dir.clone();
        from_dir.source_worldspace_authoring_dir = world_dir.to_string_lossy().into_owned();
        from_json.source_worldspace_terrain_ids_json = serde_json::json!({
            "world_form_id": 0x25DA15u32,
            "world_editor_id": "APPALACHIA",
            "cells": [{
                "x": 3,
                "y": -2,
                "cell_form_id": 0x52ACBFu32,
                "cell_editor_id": "AppalachiaCell3Minus2",
                "land_form_id": 0x52ACC0u32
            }]
        })
        .to_string();

        for options in [from_dir, from_json] {
            let preserved = load_preserved_terrain_ids(&options).expect("preserved ids");
            let cell = preserved.cells.get(&(3, -2)).expect("cell ids");
            let plan = plan_ids(&options, &preserved, 1, 1).expect("id plan");
            assert_eq!(preserved.world_form_id, Some(0x25DA15));
            assert_eq!(preserved.world_editor_id.as_deref(), Some("APPALACHIA"));
            assert_eq!(cell.cell_form_id, Some(0x52ACBF));
            assert_eq!(cell.land_form_id, Some(0x52ACC0));
            assert_eq!(plan.world_form_id, 0x25DA15);
            assert_eq!(plan.world_editor_id(&options), "APPALACHIA");
            assert_eq!(plan.cell_form_id(&options, 3, -2, 0), 0x52ACBF);
            assert_eq!(
                plan.cell_editor_id(&options, 3, -2).as_deref(),
                Some("AppalachiaCell3Minus2")
            );
            assert_eq!(plan.cell_editor_id(&options, 4, -2), None);
            assert_eq!(plan.land_form_id(&options, 3, -2, 0), 0x52ACC0);
            assert_eq!(plan.next_object_id_after_terrain, 0x52ACC1);
        }
    }

    #[test]
    fn preserved_terrain_ids_read_projected_cells_but_not_world_cell_references() {
        let temp = tempfile::tempdir().expect("tempdir");
        let world_dir = temp.path().join("world");
        let cell_dir = world_dir.join("0, -1").join("0, -1").join("1, -1");
        let zero_cell_dir = world_dir.join("0, 0").join("0, 0").join("0, 0");
        fs::create_dir_all(&cell_dir).expect("temp source cell dir");
        fs::create_dir_all(&zero_cell_dir).expect("temp zero source cell dir");
        fs::write(
            world_dir.join("RecordData.yaml"),
            r#"form_id: "25DA15"
eid: APPALACHIA
fields:
- Cell:
    References:
    - Ref:
        reference:
          plugin: SeventySix.esm
          object_id: 52A823
      "Y": 7
    - Ref:
        reference:
          plugin: SeventySix.esm
          object_id: 52A80B
      X: 3
"#,
        )
        .expect("source world yaml");
        fs::write(
            cell_dir.join("RecordData.yaml"),
            r#"form_id: "000900"
eid: PreservedSourceCell
fields:
- Grid:
    X: 1
    "Y": -1
Temporary:
- form_id: "000950"
  signature: REFR
"#,
        )
        .expect("source cell yaml");
        fs::write(
            zero_cell_dir.join("RecordData.yaml"),
            "form_id: \"000901\"\nfields:\n- Grid:\n",
        )
        .expect("source zero cell yaml");
        let mut options = base_options();
        options.plugin_name = "B21_Test.esm".to_string();
        options.source_min_x = 1;
        options.source_max_x = 1;
        options.source_min_y = -1;
        options.source_max_y = -1;
        options.preserve_source_ids = true;
        options.source_worldspace_authoring_dir = world_dir.to_string_lossy().into_owned();

        let preserved = load_preserved_terrain_ids(&options).expect("preserved ids");
        let plan = plan_ids(&options, &preserved, 1, 1).expect("id plan");

        assert_eq!(preserved.world_form_id, Some(0x25DA15));
        assert!(!preserved.cells.contains_key(&(3, 7)), "world Cell refs are not cells");
        assert_eq!(
            preserved.cells.get(&(1, -1)).unwrap().cell_form_id,
            Some(0x900)
        );
        assert_eq!(
            preserved.cells.get(&(0, 0)).unwrap().cell_form_id,
            Some(0x901)
        );
        assert!(preserved.used_object_ids.contains(&0x950));
        assert_eq!(plan.cell_form_id(&options, 1, -1, 0), 0x900);
        assert_eq!(
            plan.cell_editor_id(&options, 1, -1).as_deref(),
            Some("PreservedSourceCell")
        );
        assert_eq!(plan.land_form_id(&options, 1, -1, 0), 0x25DA16);
        assert_eq!(plan.next_object_id_after_terrain, 0x25DA17);
    }

    #[test]
    fn terrain_id_plan_allocation_cases() {
        let appalachia_cell = |land_form_id| {
            let mut preserved = PreservedTerrainIds::default();
            preserved.world_form_id = Some(0x25DA15);
            preserved.used_object_ids.extend([0x25DA15, 0x52ACBF, 0x52ACC0]);
            preserved.cells.insert(
                (3, -2),
                PreservedCellIds {
                    cell_form_id: Some(0x52ACBF),
                    cell_editor_id: Some("AppalachiaCell3Minus2".to_string()),
                    land_form_id,
                },
            );
            preserved
        };
        // (preserve, world_form_id, first_cell_form_id, reserved, preserved)
        //   -> (world, cell, land, next)
        let cases = [
            (
                "missing land allocates above the reserved floor",
                true,
                0,
                0,
                vec![0x9FFFFF],
                appalachia_cell(None),
                (0x25DA15, 0x52ACBF, 0xA00000, 0xA00001),
            ),
            (
                "preserved ids reserved by the target are reallocated",
                true,
                0x25DA15,
                0x300000,
                vec![0x52ACBF, 0x52ACC0],
                appalachia_cell(Some(0x52ACC0)),
                (0x25DA15, 0x52ACC1, 0x52ACC2, 0x52ACC3),
            ),
            (
                "disabled preservation uses the generated range",
                false,
                0,
                0,
                vec![],
                PreservedTerrainIds::default(),
                (0x800, 0x801, 0x802, 0x803),
            ),
            (
                "generated ids can reuse the world and a new cell range",
                false,
                0x25DA15,
                0x300000,
                vec![],
                PreservedTerrainIds::default(),
                (0x25DA15, 0x300000, 0x300001, 0x300002),
            ),
        ];
        for (label, preserve, world, first_cell, reserved, preserved, want) in cases {
            let mut options = base_options();
            options.plugin_name = "B21_Test.esm".to_string();
            options.source_min_x = 3;
            options.source_max_x = 3;
            options.source_min_y = -2;
            options.source_max_y = -2;
            options.preserve_source_ids = preserve;
            options.world_form_id = world;
            options.first_cell_form_id = first_cell;
            options.reserved_object_ids = reserved;
            let plan = plan_ids(&options, &preserved, 1, 1).expect("id plan");
            assert_eq!(
                (
                    plan.world_form_id,
                    plan.cell_form_id(&options, 3, -2, 0),
                    plan.land_form_id(&options, 3, -2, 0),
                    plan.next_object_id_after_terrain,
                ),
                want,
                "{label}"
            );
            if !preserve && world == 0 {
                assert_eq!(
                    plan.cell_editor_id(&options, 3, -2).as_deref(),
                    Some("B21_TestCellXP003YN002")
                );
            }
        }
    }

    #[test]
    fn terrain_ids_in_the_converter_window_go_top_down_past_reserved_ids() {
        let mut fo76_cell = PreservedTerrainIds::default();
        fo76_cell.world_form_id = Some(0x25DA15);
        fo76_cell.used_object_ids.extend([0x25DA15, 0x52ACBF]);
        fo76_cell.cells.insert((3, -2), PreservedCellIds { cell_form_id: Some(0x52ACBF), cell_editor_id: None, land_form_id: None });
        // (preserve, world_form_id, reserved, preserved) -> (world, cell, land)
        let cases = [
            ("preserved ids stay; the missing land takes the window", true, 0, vec![0xFFFFFF], fo76_cell, (0x25DA15, 0x52ACBF, 0xFFFFFE)),
            ("a new world takes the window before its cells", false, 0, vec![0xFFFFFE], PreservedTerrainIds::default(), (0xFFFFFF, 0xFFFFFD, 0xFFFFFC)),
            ("an existing world keeps its id", false, 0x25DA15, vec![], PreservedTerrainIds::default(), (0x25DA15, 0xFFFFFF, 0xFFFFFE)),
        ];
        for (label, preserve, world, reserved, preserved, want) in cases {
            let mut options = base_options();
            (options.source_min_x, options.source_max_x, options.source_min_y, options.source_max_y) = (3, 3, -2, -2);
            options.preserve_source_ids = preserve;
            options.world_form_id = world;
            options.reserved_object_ids = reserved;
            options.fresh_id_window = Some((0xFFFFFF, 0x600000));
            let plan = plan_ids(&options, &preserved, 1, 1).expect("id plan");
            let got = (plan.world_form_id, plan.cell_form_id(&options, 3, -2, 0), plan.land_form_id(&options, 3, -2, 0));
            assert_eq!(got, want, "{label}");
        }
    }

    /// A stand-in registry: every key keeps the id it first took, new keys take the next free id.
    #[derive(Default)]
    struct TestIds(Mutex<HashMap<String, u32>>);

    impl KeyedIdResolver for TestIds {
        fn resolve(&self, kind: &str, identity: &str, taken: &dyn Fn(u32) -> bool, fresh: &mut dyn FnMut() -> Option<u32>) -> Result<u32, String> {
            let _ = taken;
            let mut ids = self.0.lock().unwrap();
            let key = format!("{kind}|{identity}");
            if let Some(id) = ids.get(&key) {
                return Ok(*id);
            }
            let id = fresh().ok_or("window full")?;
            ids.insert(key, id);
            Ok(id)
        }
    }

    #[test]
    fn keyed_terrain_ids_follow_the_worldspace_and_grid_not_the_grid_extent() {
        let ids = KeyedIds(Arc::new(TestIds::default()));
        let plan = |min_x: i32, max_x: i32| {
            let mut options = base_options();
            (options.source_min_x, options.source_max_x, options.source_min_y, options.source_max_y) = (min_x, max_x, 0, 0);
            options.worldspace_editor_id = "Appalachia".to_string();
            options.fresh_id_window = Some((0xFFFFFF, 0x600000));
            options.keyed_ids = Some(ids.clone());
            let plan = plan_ids(&options, &PreservedTerrainIds::default(), (max_x - min_x + 1) as usize, 1).expect("id plan");
            (plan.world_form_id, plan.cell_form_id(&options, 5, 0, 0), plan.land_form_id(&options, 5, 0, 0))
        };
        let first = plan(5, 5);
        let wider = plan(2, 5);
        assert_eq!(first, wider, "extra cells ahead of a cell move none of its ids");
        assert_eq!(plan(5, 5), first, "a second run gives the same ids");
    }

    fn test_emitted_texture(
        source_gcvr_form_key: Option<&str>,
        ltex_object_id: u32,
        grass_object_ids: Vec<u32>,
    ) -> EmittedTexture {
        EmittedTexture {
            converted: ConvertedTerrainTexture {
                source_ltex_form_key: "001234:SeventySix.esm".to_string(),
                source_ltex_editor_id: "LForestGrass01".to_string(),
                source_gcvr_form_key: source_gcvr_form_key.map(str::to_owned),
                source_gcvr_editor_id: source_gcvr_form_key.map(|_| "GCForestGrass01".to_string()),
                source_txst_form_key: "001235:SeventySix.esm".to_string(),
                source_txst_editor_id: "LandscapeForestGrass01".to_string(),
                suffix: "ForestGrass".to_string(),
                diffuse_rel_path: "textures/terrain/test_d.dds".to_string(),
                normal_rel_path: "textures/terrain/test_n.dds".to_string(),
                specgloss_rel_path: "textures/terrain/test_s.dds".to_string(),
                glow_rel_path: "textures/terrain/test_g.dds".to_string(),
                material_type_object_id: None,
                material_type_plugin: None,
                havok_friction: 30,
                havok_restitution: 30,
                grass: Vec::new(),
            },
            txst_object_id: 0x900,
            ltex_object_id,
            grass_object_ids,
        }
    }

    #[test]
    fn btd4_grass_follows_the_target_record_the_import_keeps() {
        let mut texture = test_emitted_texture(None, 0x800, vec![0x0BA520, 0x11071F, 0x00A000]);
        let grass = |form_key: &str, target: Option<&str>| crate::texture_bridge::ConvertedTerrainGrass {
            target_form_key: target.map(str::to_owned),
            ..test_grass(form_key, "Grass")
        };
        texture.converted.grass = vec![
            grass("0BA520:SeventySix.esm", Some("0BA520:Fallout4.esm")),
            grass("11071F:SeventySix.esm", Some("DLCCoast.esm:0087FD")),
            grass("00A000:SeventySix.esm", None),
        ];

        let (plugins, refs) = btd4_grass_targets(&[texture], "SeventySix.esm");

        assert_eq!(plugins, ["SeventySix.esm", "DLCCoast.esm", "Fallout4.esm"]);
        assert_eq!(refs[&0x0BA520], (2, 0x0BA520));
        assert_eq!(refs[&0x11071F], (1, 0x0087FD));
        assert!(!refs.contains_key(&0x00A000));
    }

    fn ground_cover_test_set(source_slot: usize, ground_cover_index: u8) -> CellTextureSet {
        let mut quad = QuadrantTextureSet {
            base: None,
            base_source_slot: None,
            additional: [None; 5],
            additional_source_slots: [None; 5],
            ground_cover: [None; 8],
        };
        quad.ground_cover[source_slot] = Some(ground_cover_index);
        CellTextureSet {
            quadrants: vec![quad],
        }
    }

    fn paint_alpha_and_mask_rows(
        alphas: &mut [u16],
        ground_cover_mask: &mut [u8],
        rows: usize,
        mask_bit: u8,
    ) {
        for y in 0..rows {
            for x in 0..CELL_SOURCE_QUADRANT_SAMPLES {
                alphas[y * CELL_SOURCE_SAMPLES + x] = 1;
                ground_cover_mask[y * CELL_SOURCE_SAMPLES + x] = mask_bit;
            }
        }
    }

    fn gcvr_keys_for_candidates(candidates: &[u8]) -> Vec<String> {
        candidates
            .iter()
            .map(|candidate| match candidate {
                0 => "011C67".to_string(),
                other => format!("{other:06X}"),
            })
            .collect()
    }

    #[test]
    fn ground_cover_alpha_selects_grass_or_no_grass_ltex() {
        let source_slot = 3usize;
        let mask_bit = ground_cover_mask_bit_for_source_slot(source_slot as u8).unwrap();
        assert_eq!(mask_bit, 1 << 4);
        let set = ground_cover_test_set(source_slot, 0);
        let textures = vec![
            test_emitted_texture(None, 0x901, Vec::new()),
            test_emitted_texture(Some("011C67:SeventySix.esm"), 0x902, vec![0x903]),
        ];
        let textures_by_source_usage = index_textures_by_source_usage(&textures);
        // painted rows -> (candidates, ltex, grass)
        for (rows, want_candidates, want_ltex, want_grass) in
            [(1, vec![], 0x901, vec![]), (16, vec![0], 0x902, vec![0x903])]
        {
            let mut ground_cover_mask = vec![0u8; CELL_SOURCE_SAMPLES * CELL_SOURCE_SAMPLES];
            let mut alphas = vec![0u16; CELL_SOURCE_SAMPLES * CELL_SOURCE_SAMPLES];
            paint_alpha_and_mask_rows(&mut alphas, &mut ground_cover_mask, rows, mask_bit);
            let candidates = effective_ground_cover_indices_for_layer(
                &set,
                &ground_cover_mask,
                0,
                Some(source_slot as u8),
                Some(0),
                Some((&alphas, 0)),
            );
            let selected = texture_for_source_usage(
                "001234",
                &gcvr_keys_for_candidates(&candidates),
                &textures_by_source_usage,
            )
            .expect("texture variant");
            assert_eq!(candidates, want_candidates, "{rows} rows");
            assert_eq!(selected.ltex_object_id, want_ltex, "{rows} rows");
            assert_eq!(selected.grass_object_ids, want_grass, "{rows} rows");
        }
    }

    #[test]
    fn vhgt_delta_clamp_keeps_stream_encodable() {
        let mut heights = vec![0.0; LAND_CELL_VERTICES * LAND_CELL_VERTICES];
        heights[1] = 4.0;
        heights[2] = -2000.0;
        encode_vhgt(&clamp_vhgt_delta_stream(&heights)).expect("clamped heights must be encodable");

        let heights = vec![
            0.0,
            (VHGT_MAX_DELTA_STEP + 1.0) * VHGT_HEIGHT_STEP,
            (VHGT_MIN_DELTA_STEP - 1.0) * VHGT_HEIGHT_STEP,
        ];
        let (_encodable, stats) = clamp_vhgt_delta_stream_with_stats(&heights);
        assert_eq!((stats.overflows, stats.underflows), (1, 1));

        let mut heights = vec![0.0; LAND_CELL_VERTICES * LAND_CELL_VERTICES];
        for x in 0..LAND_CELL_VERTICES {
            heights[x] = x as f32 * VHGT_MAX_DELTA_STEP * VHGT_HEIGHT_STEP;
        }
        heights[LAND_CELL_VERTICES] = VHGT_HEIGHT_STEP;
        let (encodable, stats) = clamp_vhgt_delta_stream_with_stats(&heights);
        assert_eq!((stats.overflows, stats.underflows), (0, 0), "resets at row start");
        assert_eq!(encodable[LAND_CELL_VERTICES], VHGT_HEIGHT_STEP);
    }

    #[test]
    fn structured_cell_value_matches_legacy_yaml_for_binary_and_scalar_edges() {
        let options = texture_usage_options(Path::new("unused.btd"), -7, -7);
        let cell_eid = "B21_Terrain_Été_XN007YP013";
        let water = WaterCell {
            height: -123.45679,
            water_object_id: 0x01C8633,
        };
        let vnml = [0x00, 0x7F, 0x80, 0xFF];
        let vhgt = [0xFF, 0x00, 0xA5, 0x5A];
        let vclr = [0x01, 0xFE, 0x10, 0xEF];
        let texture_fields = vec![
            LandTextureField::Layer {
                signature: "BTXT",
                texture_object_id: 0x008A26,
                plugin_name: options.plugin_name.clone(),
                quadrant: 3,
                layer: -1,
            },
            LandTextureField::Layer {
                signature: "ATXT",
                texture_object_id: 0x008A27,
                plugin_name: options.plugin_name.clone(),
                quadrant: 3,
                layer: 0,
            },
            LandTextureField::AlphaLayerData {
                raw_hex: "00FF7F80A55A".to_owned(),
            },
        ];

        let mut output = AuthoringOutput::collect_only(PathBuf::new());
        write_cell_yaml(
            &mut output,
            Path::new("-1, 1/-1, 1/-7, 13"),
            &options,
            -7,
            13,
            Some(cell_eid),
            0x801,
            0x802,
            &vnml,
            &vhgt,
            &vclr,
            true,
            &texture_fields,
            Some(&water),
        )
        .expect("legacy cell YAML");
        let legacy = output.finish().records.pop().expect("legacy CELL payload");
        let parsed: serde_json::Value =
            serde_saphyr::from_str(&legacy.yaml).expect("parse legacy CELL YAML");
        let structured = cell_record_value(
            &options,
            -7,
            13,
            Some(cell_eid),
            0x801,
            0x802,
            &vnml,
            &vhgt,
            &vclr,
            true,
            &texture_fields,
            Some(&water),
        );

        assert_eq!(structured, parsed);
        assert_eq!(
            structured["subrecords"][4]["data_hex"],
            serde_json::json!(f32_hex(water.height))
        );
        assert_eq!(
            structured["Landscape"]["fields"][6]["AlphaLayerData"]["raw_hex"],
            "00FF7F80A55A"
        );
    }

    /// One-cell BTD whose every LOD block decodes to a constant u16 `height_sample`.
    fn one_cell_btd_constant_height(height_sample: u16) -> Vec<u8> {
        one_cell_btd(height_sample, &[], [[0; 8]; 4])
    }

    fn one_cell_btd(
        height_sample: u16,
        ltex_form_ids: &[u32],
        quadrant_ltex_maps: [[u8; 8]; 4],
    ) -> Vec<u8> {
        btd_row_fixture(
            height_sample,
            ltex_form_ids,
            &[quadrant_ltex_maps],
            &[],
            &[[[0; 8]; 4]],
        )
    }

    fn btd_row_fixture(
        height_sample: u16,
        ltex_form_ids: &[u32],
        cell_ltex_maps: &[[[u8; 8]; 4]],
        gcvr_form_ids: &[u32],
        cell_gcvr_maps: &[[[u8; 8]; 4]],
    ) -> Vec<u8> {
        use flate2::Compression;
        use flate2::write::ZlibEncoder;
        use std::io::Write;

        assert_eq!(cell_ltex_maps.len(), cell_gcvr_maps.len());
        let cells_x = cell_ltex_maps.len();
        let ltex_count = ltex_form_ids.len();
        let gcvr_count = gcvr_form_ids.len();
        let cell_count = cells_x;
        let ltex_offset = 0x2cusize;
        let cell_height_minmax_offset = ltex_offset + ltex_count * 4;
        let ltex_map_offset = cell_height_minmax_offset + cell_count * 8;
        let gcvr_count_offset = ltex_map_offset + cell_count * 32;
        let gcvr_offset = gcvr_count_offset + 4;
        let gcvr_map_offset = gcvr_offset + gcvr_count * 4;
        let height_lod4_offset = gcvr_map_offset + cell_count * 32;
        let land_texture_lod4_offset = height_lod4_offset + cell_count * 128;
        let vertex_color_lod4_offset = land_texture_lod4_offset + cell_count * 128;
        let zlib_table_offset = vertex_color_lod4_offset + cell_count * 128;
        let lod3_count = cells_x.div_ceil(8) * 2;
        let lod2_count = cells_x.div_ceil(4) * 2;
        let lod1_count = cells_x.div_ceil(2);
        let lod0_count = cell_count * 2;
        let entry_count = lod3_count + lod2_count + lod1_count + lod0_count;
        let zlib_data_offset = zlib_table_offset + entry_count * 8;

        // Filling the 49152-byte block with `height_sample` makes every decoded sample equal it, whatever the line walk.
        let raw_block = {
            let mut b = vec![0u8; HEIGHT_LAND_BLOCK_LEN_TEST];
            for chunk in b.chunks_exact_mut(2) {
                chunk.copy_from_slice(&height_sample.to_le_bytes());
            }
            b
        };
        let compressed_block = {
            let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
            enc.write_all(&raw_block).unwrap();
            enc.finish().unwrap()
        };
        let raw_vclr_block = {
            let mut b = vec![0u8; 32768];
            for chunk in b.chunks_exact_mut(2) {
                chunk.copy_from_slice(&0xBDEFu16.to_le_bytes());
            }
            b
        };
        let compressed_vclr_block = {
            let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
            enc.write_all(&raw_vclr_block).unwrap();
            enc.finish().unwrap()
        };

        let mut bytes = vec![0u8; zlib_data_offset];
        bytes[0..4].copy_from_slice(b"BTDB");
        put_u32_le(&mut bytes, 0x04, 6); // version
        put_f32_le(&mut bytes, 0x08, 0.0); // world_height_min
        put_f32_le(&mut bytes, 0x0c, 1024.0); // world_height_max
        put_u32_le(&mut bytes, 0x10, (cells_x * 128) as u32); // resolution_x
        put_u32_le(&mut bytes, 0x14, 128); // resolution_y
        put_i32_le(&mut bytes, 0x18, 0); // cell_min_x
        put_i32_le(&mut bytes, 0x1c, 0); // cell_min_y
        put_i32_le(&mut bytes, 0x20, cells_x as i32 - 1); // cell_max_x
        put_i32_le(&mut bytes, 0x24, 0); // cell_max_y
        put_u32_le(&mut bytes, 0x28, ltex_count as u32);
        for (index, form_id) in ltex_form_ids.iter().copied().enumerate() {
            put_u32_le(&mut bytes, ltex_offset + index * 4, form_id);
        }
        for (cell_index, quadrant_maps) in cell_ltex_maps.iter().enumerate() {
            for (quadrant, texture_map) in quadrant_maps.iter().enumerate() {
                let offset = ltex_map_offset + cell_index * 32 + quadrant * 8;
                bytes[offset..offset + 8].copy_from_slice(texture_map);
            }
        }
        put_u32_le(&mut bytes, gcvr_count_offset, gcvr_count as u32);
        for (index, form_id) in gcvr_form_ids.iter().copied().enumerate() {
            put_u32_le(&mut bytes, gcvr_offset + index * 4, form_id);
        }
        for (cell_index, quadrant_maps) in cell_gcvr_maps.iter().enumerate() {
            for (quadrant, gcvr_map) in quadrant_maps.iter().enumerate() {
                let offset = gcvr_map_offset + cell_index * 32 + quadrant * 8;
                bytes[offset..offset + 8].copy_from_slice(gcvr_map);
            }
        }
        for chunk in bytes[vertex_color_lod4_offset..zlib_table_offset].chunks_exact_mut(2) {
            chunk.copy_from_slice(&0xBDEFu16.to_le_bytes());
        }

        // Height/land entries point at the 49152-byte block, vertex-color stream entries at the 32768-byte block.
        let height_block_off = 0u32; // relative to zlib_data_offset
        let height_block_len = compressed_block.len() as u32;
        let vclr_block_off = compressed_block.len() as u32;
        let vclr_block_len = compressed_vclr_block.len() as u32;
        for i in 0..entry_count {
            let entry = zlib_table_offset + i * 8;
            put_u32_le(&mut bytes, entry, height_block_off);
            put_u32_le(&mut bytes, entry + 4, height_block_len);
        }
        let lod2_offset = lod3_count;
        let terrain_color_entries = (1..lod3_count)
            .step_by(2)
            .chain((lod2_offset + 1..lod2_offset + lod2_count).step_by(2));
        for entry_index in terrain_color_entries {
            let entry = zlib_table_offset + entry_index * 8;
            put_u32_le(&mut bytes, entry, vclr_block_off);
            put_u32_le(&mut bytes, entry + 4, vclr_block_len);
        }
        bytes.extend_from_slice(&compressed_block);
        bytes.extend_from_slice(&compressed_vclr_block);
        bytes
    }

    fn two_by_two_starfield_btd(height_sample: u16, land_alpha_sample: u16) -> Vec<u8> {
        use flate2::Compression;
        use flate2::write::ZlibEncoder;
        use std::io::Write;

        const CELLS_X: usize = 2;
        const CELLS_Y: usize = 2;
        const CELL_COUNT: usize = CELLS_X * CELLS_Y;
        const STARFIELD_BLOCK_LEN_TEST: usize = 65536;

        let ltex_offset = 0x2cusize;
        let cell_height_minmax_offset = ltex_offset;
        let ltex_map_offset = cell_height_minmax_offset + CELL_COUNT * 8;
        let height_lod4_offset = ltex_map_offset + CELL_COUNT * 32;
        let land_texture_lod4_offset = height_lod4_offset + CELL_COUNT * 128;
        let zlib_table_offset = land_texture_lod4_offset + CELL_COUNT * 128;
        let entry_count = 1 + 1 + 1 + CELL_COUNT;
        let zlib_data_offset = zlib_table_offset + entry_count * 8;

        let mut raw_block = vec![0u8; STARFIELD_BLOCK_LEN_TEST];
        for chunk in raw_block[..STARFIELD_BLOCK_LEN_TEST / 2].chunks_exact_mut(2) {
            chunk.copy_from_slice(&height_sample.to_le_bytes());
        }
        for chunk in raw_block[STARFIELD_BLOCK_LEN_TEST / 2..].chunks_exact_mut(2) {
            chunk.copy_from_slice(&land_alpha_sample.to_le_bytes());
        }
        let compressed_block = {
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(&raw_block).unwrap();
            encoder.finish().unwrap()
        };

        let mut bytes = vec![0u8; zlib_data_offset];
        bytes[0..4].copy_from_slice(b"BTDB");
        put_u32_le(&mut bytes, 0x04, 6);
        put_f32_le(&mut bytes, 0x08, 0.0);
        put_f32_le(&mut bytes, 0x0c, 1024.0);
        put_u32_le(&mut bytes, 0x10, (CELLS_X * 128) as u32);
        put_u32_le(&mut bytes, 0x14, (CELLS_Y * 128) as u32);
        put_i32_le(&mut bytes, 0x18, 0);
        put_i32_le(&mut bytes, 0x1c, 0);
        put_i32_le(&mut bytes, 0x20, 0);
        put_i32_le(&mut bytes, 0x24, 0);
        put_u32_le(&mut bytes, 0x28, 0);
        for entry_index in 0..entry_count {
            let entry = zlib_table_offset + entry_index * 8;
            put_u32_le(&mut bytes, entry, 0);
            put_u32_le(&mut bytes, entry + 4, compressed_block.len() as u32);
        }
        bytes.extend_from_slice(&compressed_block);
        bytes
    }

    fn texture_usage_options(
        btd_path: &Path,
        source_min_x: i32,
        source_max_x: i32,
    ) -> ConvertOptions {
        ConvertOptions {
            btd_path: btd_path.display().to_string(),
            output_authoring_dir: String::new(),
            plugin_name: "B21_Test.esp".to_string(),
            worldspace_editor_id: "B21TestWorld".to_string(),
            source_min_x,
            source_min_y: 0,
            source_max_x,
            source_max_y: 0,
            first_form_id: 0x000800,
            world_form_id: 0,
            first_cell_form_id: 0,
            resample_mode: "sample4".to_string(),
            debug_output_dir: String::new(),
            texture_manifest_path: String::new(),
            water_manifest_path: String::new(),
            emit_textures: false,
            export_heightmap: false,
            debug_flat_land: false,
            preserve_source_ids: false,
            reserved_object_ids: Vec::new(),
            source_worldspace_authoring_dir: String::new(),
            source_worldspace_terrain_ids_json: String::new(),
            heightmap_output_path: String::new(),
            btd4_output_path: String::new(),
            conversion_workers: None,
            land_skip_ground_cover_variants: false,
            reuse_existing_textures: false,
            fresh_id_window: None,
            keyed_ids: None,
        }
    }

    fn alpha_fallthrough_options() -> (tempfile::TempDir, ConvertOptions) {
        let temp = tempfile::tempdir().expect("tempdir");
        let btd_path = temp.path().join("alpha_fallthrough.btd");
        fs::write(
            &btd_path,
            one_cell_btd(
                0x6000,
                &[0x000100, 0x000200],
                base_and_additional_texture_maps(),
            ),
        )
        .expect("write BTD fixture");

        let base_diffuse_path = temp.path().join("base_d.dds");
        let overlay_diffuse_path = temp.path().join("overlay_d.dds");
        directxtex_native::write_dds_rgba_image(
            &base_diffuse_path,
            2,
            2,
            &[
                10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 1, 2, 3, 255,
            ],
            "R8G8B8A8_UNORM",
            false,
        )
        .expect("write base DDS fixture");
        directxtex_native::write_dds_rgba_image(
            &overlay_diffuse_path,
            2,
            2,
            &[10, 20, 30, 0, 40, 50, 60, 0, 70, 80, 90, 0, 1, 2, 3, 0],
            "R8G8B8A8_UNORM",
            false,
        )
        .expect("write transparent overlay DDS fixture");

        let manifest_path = temp.path().join("texture_manifest.json");
        let texture_bundle = |object_id: &str, editor_id: &str, diffuse_path: &Path| {
            serde_json::json!({
                "source_ltex_form_key": format!("{object_id}:SeventySix.esm"),
                "source_ltex_editor_id": editor_id,
                "source_txst_form_key": format!("{object_id}:SeventySix.esm"),
                "source_txst_editor_id": format!("{editor_id}TXST"),
                "diffuse_path": diffuse_path,
                "normal_path": "",
                "reflectivity_path": "",
                "lighting_path": "",
                "output_prefix": format!("textures/terrain/{editor_id}"),
                "output_material_path": null,
                "material_type_object_id": null,
                "raw_source_prefix": format!("textures/terrain/{editor_id}_source"),
                "raw_material_rows": [[0.25,0.0,1.0,1.0/128.0],[0.0,0.0,0.0,0.0],[0.0,0.0,-1.0,1.0]],
                "havok_friction": 30,
                "havok_restitution": 30,
                "grass": [],
            })
        };
        fs::write(
            &manifest_path,
            serde_json::to_vec(&serde_json::json!({
                "textures": [
                    texture_bundle("000100", "B21_TestBase", &base_diffuse_path),
                    texture_bundle("000200", "B21_TestOverlay", &overlay_diffuse_path),
                ]
            }))
            .expect("serialize texture manifest"),
        )
        .expect("write texture manifest");

        let mut options = texture_usage_options(&btd_path, 0, 0);
        options.output_authoring_dir = temp.path().join("authoring").display().to_string();
        options.debug_output_dir = temp.path().join("debug").display().to_string();
        options.texture_manifest_path = manifest_path.display().to_string();
        options.emit_textures = true;
        (temp, options)
    }

    fn prepare_without_manifest(options: &ConvertOptions) -> PreparedTerrainTextureScan {
        let mut scan_options = options.clone();
        scan_options.emit_textures = false;
        scan_options.texture_manifest_path.clear();
        prepare_terrain_texture_scan(scan_options).expect("prepare texture scan")
    }

    #[test]
    fn prepared_lanczos_releases_raw_heights_and_accepts_a_changed_resampler() {
        let (_temp, mut options) = alpha_fallthrough_options();
        options.resample_mode = "lanczos".into();
        let prepared = prepare_without_manifest(&options);
        let counts = &prepared.profile.operation_counts;
        assert_eq!(counts["btd_cache.cached_height_payload_bytes_end"], 0);
        assert_eq!(counts["btd_cache.cached_land_alpha_payload_bytes_end"], 2 * 1024 * 1024);
        assert_eq!(counts["prepared_height_grid_bytes"], 33 * 33 * 4);

        options.resample_mode = "weighted".into();
        let mut reference = Vec::new();
        convert_btd_with_record_sink(options.clone(), &mut |record| {
            reference.push(record);
            Ok(())
        }).unwrap();
        let mut reused = Vec::new();
        convert_prepared_btd_with_record_sink(prepared.source, options, &mut |record| {
            reused.push(record);
            Ok(())
        }).unwrap();
        assert_yaml_records_equal(&reference, &reused);
    }

    fn assert_yaml_records_equal(
        left: &[AuthoringRecordPayload],
        right: &[AuthoringRecordPayload],
    ) {
        assert_eq!(left.len(), right.len());
        for (left, right) in left.iter().zip(right) {
            assert_eq!(left.signature, right.signature);
            assert_eq!(left.relative_path, right.relative_path);
            assert_eq!(left.yaml, right.yaml);
        }
    }

    fn report_without_measurements(report: &ConvertReport) -> serde_json::Value {
        let mut value = serde_json::to_value(report).expect("serialize report");
        let object = value.as_object_mut().expect("report object");
        object.remove("timings");
        object.remove("operation_counts");
        value
    }

    #[test]
    fn prepared_btd_reuse_matches_reopened_alpha_fallthrough() {
        let (_temp, options) = alpha_fallthrough_options();
        let prepared = prepare_without_manifest(&options);
        assert!(
            prepared
                .profile
                .usages
                .iter()
                .any(|usage| usage.ltex_form_key == "000200:SeventySix.esm"),
            "pass 1 must retain the overlay that needs a manifest alpha check in pass 2"
        );

        let mut reopened_records = Vec::new();
        let reopened_report = convert_btd_with_record_sink(options.clone(), &mut |record| {
            reopened_records.push(record);
            Ok(())
        })
        .expect("legacy reopened conversion");
        let mut prepared_records = Vec::new();
        let prepared_report =
            convert_prepared_btd_with_record_sink(prepared.source, options, &mut |record| {
                prepared_records.push(record);
                Ok(())
            })
            .expect("prepared conversion");

        assert_yaml_records_equal(&reopened_records, &prepared_records);
        assert_eq!(
            report_without_measurements(&reopened_report),
            report_without_measurements(&prepared_report)
        );
        let cell_yaml = prepared_records
            .iter()
            .find(|record| record.signature == "CELL")
            .expect("CELL record")
            .yaml
            .as_str();
        assert!(cell_yaml.contains("    - BTXT:"));
        assert!(
            !cell_yaml.contains("    - ATXT:"),
            "pass 2 must use the real transparent overlay alpha and fall through to the base"
        );
        assert_eq!(
            reopened_report
                .operation_counts
                .get("btd_cache.cached_tiles_start"),
            Some(&0)
        );
        assert!(
            prepared_report.operation_counts["btd_cache.cached_tiles_start"] > 0,
            "the prepared source must carry decoded tiles into pass 2"
        );
        assert!(
            prepared_report.operation_counts["btd_cache.misses"]
                < reopened_report.operation_counts["btd_cache.misses"]
        );
    }

    /// Re-points LOD0 stream 1 (ground cover) of `btd_row_fixture` at a 16384-byte block of `ground_cover_byte`
    /// (raw FO76 bit order).
    fn with_ground_cover_block(mut bytes: Vec<u8>, ground_cover_byte: u8) -> Vec<u8> {
        use std::io::Write;
        let path = temp_path("ground_cover_header", "btd");
        fs::write(&path, &bytes).unwrap();
        let header = BtdFile::open_header(path.to_str().unwrap()).unwrap();
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&vec![ground_cover_byte; 16384]).unwrap();
        let block = encoder.finish().unwrap();
        let block_offset = (bytes.len() - header.zlib_data_offset) as u32;
        let cells = header.cells_x * header.cells_y;
        for cell in 0..cells {
            let entry = header.zlib_lod0_offset + (cells + cell) * 8;
            put_u32_le(&mut bytes, entry, block_offset);
            put_u32_le(&mut bytes, entry + 4, block.len() as u32);
        }
        bytes.extend_from_slice(&block);
        bytes
    }

    #[test]
    fn btd4_grass_points_leave_every_emitted_record_unchanged() {
        // One cell whose every quadrant lists LTEX 0x200 as its only layer and GCVR 0x900 in
        // slot 5; every ground-cover sample sets raw bit 5. The GCVR places GRAS 0x950 at the
        // GRAS's own density (50%) and lists an unemitted GRAS 0x960 second (k = 1).
        let (temp, mut options) = alpha_fallthrough_options();
        let mut gcvr_maps = [[0xFFu8; 8]; 4];
        let mut ltex_maps = [[0u8; 8]; 4];
        for (gcvr, ltex) in gcvr_maps.iter_mut().zip(&mut ltex_maps) {
            gcvr[5] = 0;
            ltex[0] = 1; // ltexIndex = ltexCount - 1 = LTEX 0x200
        }
        let btd = btd_row_fixture(0x6000, &[0x000100, 0x000200], &[ltex_maps], &[0x000900], &[gcvr_maps]);
        fs::write(&options.btd_path, with_ground_cover_block(btd, 0x20)).unwrap();

        let dnam = crate::fo76_grass::GrassDnam {
            sharp: 95.0, freq_base: 0.1, height_range: 0.3, color_range: 0.2, wave_period: 145.0,
            water_above: 0, water_below: 0xFFFF, density: 50, min_slope: 0, max_slope: 57,
            flags: 0x15, cover: 97.0, lod_blend: 0.1,
        };
        let base: serde_json::Value = serde_json::from_str(&source_vfs::read_to_string(&options.texture_manifest_path).unwrap()).unwrap();
        let write_manifest = |name: &str, grass_points: bool| {
            let mut manifest = base.clone();
            let mut grass = serde_json::json!({
                "source_form_key": "000950:SeventySix.esm",
                "source_editor_id": "B21_TestGrass",
                "model_file_name": "Landscape/Grass/Test.nif",
                "model_information": "",
                "density": 7,
                "max_slope": 57,
                "position_range": 32.0,
                "height_range": 0.3,
                "color_range": 0.2,
                "wave_period": 145.0,
                "source_gcvr_form_keys": ["SeventySix.esm:000900"],
            });
            if grass_points {
                grass["fo76_dnam"] = serde_json::to_value(dnam).unwrap();
                manifest["ground_covers"] = serde_json::json!([{
                    "form_key": "000900:SeventySix.esm",
                    "editor_id": "B21_TestGCVR",
                    "ynam": 0.286,
                    "ltex_form_keys": ["000200:SeventySix.esm"],
                    "grasses": [
                        { "form_key": "SeventySix.esm:000950", "dnam": 0xFFFF },
                        { "form_key": "SeventySix.esm:000960", "dnam": 40 },
                    ],
                }]);
            }
            manifest["textures"][1]["grass"] = serde_json::json!([grass]);
            let path = temp.path().join(name);
            fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
            path.display().to_string()
        };
        let convert = |options: ConvertOptions| {
            let mut records = Vec::new();
            let output = convert_btd_with_record_sink(options, &mut |record| {
                records.push(record);
                Ok(())
            })
            .expect("convert");
            (output, records)
        };

        options.texture_manifest_path = write_manifest("plain.json", false);
        let (_, plain) = convert(options.clone());
        options.btd4_output_path = temp.path().join("no_points.btd4").display().to_string();
        let (_, v4) = convert(options.clone());
        options.texture_manifest_path = write_manifest("grass_points.json", true);
        options.btd4_output_path = temp.path().join("points.btd4").display().to_string();
        let (v5_output, v5) = convert(options.clone());

        assert!(plain.iter().any(|record| record.signature == "GRAS"));
        assert_yaml_records_equal(&plain, &v4);
        assert_yaml_records_equal(&plain, &v5);
        let v4_sidecar = crate::btd4::Btd4Reader::open(&temp.path().join("no_points.btd4")).unwrap();
        assert!(v4_sidecar.cell(0, 0).unwrap().gcvr.is_some());
        assert!(v4_sidecar.cell(0, 0).unwrap().grass_points.is_none());

        let sidecar = crate::btd4::Btd4Reader::open(&temp.path().join("points.btd4")).unwrap();
        let cell = sidecar.cell(0, 0).unwrap();
        assert_eq!(cell.gcvr, v4_sidecar.cell(0, 0).unwrap().gcvr, "GCVR channel is unchanged");
        let points = cell.grass_points.expect("GRSP");
        assert_eq!(points.grasses.len(), 1);
        let grass_object_id = points.grasses[0].object_id;
        assert_eq!(points.grasses[0].plugin_index, 0);
        assert_eq!(points.grasses[0].dnam, dnam);
        assert!(v5.iter().any(|record| record.signature == "GRAS"
            && record.relative_path.contains(&format!("{grass_object_id:06X}"))), "points name the emitted GRAS");
        assert_eq!(points.runs.len(), 256, "every block places the 50% grass; 0x960 has no record");
        assert!(points.runs.iter().all(|run| run.param_index == 0 && run.grass == 0));

        // Block (0, 1): k = 0, 64 densities of 1.0 * 50% at world centre (128, 384).
        let mask = crate::fo76_grass::ClumpMask::from_dnam(&dnam);
        let mut seed = crate::fo76_grass::block_seed(0, 0, 0, 8, 0);
        let expected = crate::fo76_grass::poisson_block(128.0, 384.0, &[0.5; 64], &mask, &mut seed);
        let run = &points.runs[1];
        assert_eq!((run.block_x, run.block_y, run.seed_after), (0, 1, seed));
        assert_eq!(run.points.len(), expected.len());
        for (stored, world) in run.points.iter().zip(&expected) {
            assert_eq!(stored[0], (world[0] * 16.0).round() as i16);
            assert_eq!(stored[1], ((world[1] - 256.0) * 16.0).round() as i16);
        }
        let counts = &v5_output.operation_counts;
        assert_eq!(counts["btd4.grass_points.cells"], 1);
        assert_eq!(counts["btd4.grass_points.runs"], 256);
        assert_eq!(counts["btd4.grass_points.unresolved_grass_params"], 256);
        assert_eq!(counts["btd4.grass_points.points"], points.runs.iter().map(|r| r.points.len() as u64).sum::<u64>());
    }

    #[test]
    fn raw_v4_authoring_carries_full_source_bank_and_native_patches() {
        // The raw bank rides in the texture manifest and the .btd4 only. Records match a BTD4-off run, each run building
        // its own scan and manifest as BACUP does.
        let (temp, mut options) = alpha_fallthrough_options();
        let fixture: serde_json::Value = serde_json::from_str(&source_vfs::read_to_string(&options.texture_manifest_path).unwrap()).unwrap();
        let source_ids: Vec<_> = (1..=12).map(|id|id*0x100).collect();
        fs::write(&options.btd_path,one_cell_btd(0x6000,&source_ids,base_and_additional_texture_maps())).unwrap();
        let bundle_for = |id: u32, raw: bool| {
            let mut bundle = if id == 0x200 { fixture["textures"][1].clone() } else { fixture["textures"][0].clone() };
            if id > 0x200 {
                let n = id / 0x100;
                bundle["source_ltex_form_key"]=serde_json::json!(format!("{id:06X}:SeventySix.esm"));
                bundle["source_ltex_editor_id"]=serde_json::json!(format!("B21_Bank{n}"));
                bundle["source_txst_form_key"]=bundle["source_ltex_form_key"].clone();
                bundle["source_txst_editor_id"]=serde_json::json!(format!("B21_Bank{n}TXST"));
                bundle["output_prefix"]=serde_json::json!(format!("textures/terrain/B21_Bank{n}"));
            }
            let object = bundle.as_object_mut().unwrap();
            if raw {
                object.insert("raw_source_prefix".into(), serde_json::json!(format!("{}_source", object["output_prefix"].as_str().unwrap())));
            } else {
                object.remove("raw_source_prefix");
                object.remove("raw_material_rows");
            }
            bundle
        };
        let usage_ids = |usages: &[RequiredTextureUsage]| -> BTreeSet<u32> {
            usages.iter().filter_map(|usage| object_id_from_source_form_key(&usage.ltex_form_key)).collect()
        };
        let convert = |options: &ConvertOptions, ids: &BTreeSet<u32>, record_ids: &BTreeSet<u32>, raw: bool| {
            let mut scan_options = options.clone();
            scan_options.texture_manifest_path.clear();
            let scan = prepare_terrain_texture_scan(scan_options).unwrap();
            let manifest_path = temp.path().join(if raw { "raw_manifest.json" } else { "plain_manifest.json" });
            let textures: Vec<_> = ids.iter().map(|id| {
                let mut bundle = bundle_for(*id, raw);
                if raw && !record_ids.contains(id) { bundle["raw_bank_only"] = serde_json::json!(true); }
                bundle
            }).collect();
            fs::write(&manifest_path, serde_json::to_vec(&serde_json::json!({ "textures": textures })).unwrap()).unwrap();
            let mut options = options.clone();
            options.texture_manifest_path = manifest_path.display().to_string();
            let mut records = Vec::new();
            convert_prepared_btd_with_record_sink(scan.source, options, &mut |record| { records.push(record); Ok(()) }).unwrap();
            (scan.profile, records)
        };

        let mut plain_options = options.clone();
        plain_options.btd4_output_path.clear();
        let mut plain_scan_options = plain_options.clone();
        plain_scan_options.texture_manifest_path.clear();
        let plain_ids = usage_ids(&prepare_terrain_texture_scan(plain_scan_options).unwrap().profile.usages);
        assert!(plain_ids.len() < 12, "the plain LAND must not need every bank row in this fixture");
        let (_, plain) = convert(&plain_options, &plain_ids, &plain_ids, false);

        options.btd4_output_path = temp.path().join("raw.btd4").display().to_string();
        let mut raw_scan_options = options.clone();
        raw_scan_options.texture_manifest_path.clear();
        let raw_scan = prepare_terrain_texture_scan(raw_scan_options).unwrap().profile;
        let bank_ids = usage_ids(&raw_scan.usages);
        assert_eq!(bank_ids, source_ids.iter().copied().collect::<BTreeSet<_>>());
        assert_eq!(raw_scan.record_usages, prepare_terrain_texture_scan({
            let mut o = plain_options.clone(); o.texture_manifest_path.clear(); o }).unwrap().profile.usages);
        let record_ids = usage_ids(&raw_scan.record_usages);
        let (_, raw) = convert(&options, &bank_ids, &record_ids, true);

        assert_yaml_records_equal(&plain, &raw);
        assert_eq!(raw.iter().filter(|record|record.signature=="LTEX").count(), plain_ids.len());
        assert_eq!(raw.iter().filter(|record|record.signature=="TXST").count(), plain_ids.len());

        let sidecar=crate::btd4::Btd4Reader::open(Path::new(&options.btd4_output_path)).unwrap();
        assert_eq!(crate::raw_terrain::validate_bank(sidecar.raw_material_bank()).unwrap(),12);
        let mut source=BtdFile::open(&options.btd_path).unwrap();
        for cell_y in options.source_min_y..=options.source_max_y {
            for cell_x in options.source_min_x..=options.source_max_x {
                let cell=sidecar.cell(cell_x,cell_y).unwrap();
                let raw=cell.raw_terrain.unwrap();
                for quadrant in 0..4 {
                    let origin=[cell_x*128+64+(quadrant&1)*64,cell_y*128+64+(quadrant>>1)*64];
                    let expected=crate::raw_terrain::encode_patch(&source.raw_terrain_patch(origin).unwrap()).unwrap();
                    assert_eq!(&raw[quadrant as usize*crate::raw_terrain::PATCH_BYTES..(quadrant as usize+1)*crate::raw_terrain::PATCH_BYTES],expected);
                }
            }
        }
    }

    #[test]
    fn prepared_structured_cells_match_reopened_legacy_yaml_records() {
        let (_temp, options) = alpha_fallthrough_options();
        let mut legacy_records = Vec::new();
        let legacy_report = convert_btd_with_record_sink(options.clone(), &mut |record| {
            legacy_records.push(record);
            Ok(())
        })
        .expect("legacy YAML conversion");

        let prepared = prepare_without_manifest(&options);
        let mut structured_headers = Vec::new();
        let mut structured_cells = Vec::new();
        let structured_report = convert_prepared_btd_with_structured_cell_sink(
            prepared.source,
            options,
            None,
            &mut |record| {
                structured_headers.push(record);
                Ok(())
            },
            &mut |record| {
                structured_cells.push(record);
                Ok(())
            },
        )
        .expect("prepared structured conversion");

        let legacy_headers = legacy_records
            .iter()
            .filter(|record| record.signature != "CELL")
            .cloned()
            .collect::<Vec<_>>();
        assert_yaml_records_equal(&legacy_headers, &structured_headers);
        let legacy_cells = legacy_records
            .iter()
            .filter(|record| record.signature == "CELL")
            .collect::<Vec<_>>();
        assert_eq!(legacy_cells.len(), structured_cells.len());
        for (legacy, structured) in legacy_cells.into_iter().zip(&structured_cells) {
            assert_eq!(legacy.signature, structured.signature);
            assert_eq!(legacy.relative_path, structured.relative_path);
            let parsed: serde_json::Value =
                serde_saphyr::from_str(&legacy.yaml).expect("parse legacy CELL YAML");
            assert_eq!(parsed, structured.value);
        }
        assert_eq!(
            report_without_measurements(&legacy_report),
            report_without_measurements(&structured_report)
        );
        assert_eq!(
            structured_report.operation_counts["write_cells.cell_yaml_documents"],
            0
        );
        assert_eq!(
            structured_report.operation_counts["write_cells.structured_cell_payloads"],
            1
        );
    }

    fn compare_texture_usage_collectors(options: ConvertOptions) -> Vec<RequiredTextureUsage> {
        let profile =
            collect_required_texture_usages_lightweight_profiled_for_options(options.clone())
                .unwrap();
        let cells_x = u64::try_from(options.source_max_x - options.source_min_x + 1).unwrap();
        let cells_y = u64::try_from(options.source_max_y - options.source_min_y + 1).unwrap();
        let global_vertices =
            (cells_x * LAND_CELL_INTERVALS as u64 + 1) * (cells_y * LAND_CELL_INTERVALS as u64 + 1);
        assert_eq!(
            profile
                .operation_counts
                .get("global_blend.expected_global_vertices"),
            Some(&global_vertices)
        );
        assert_eq!(
            profile
                .operation_counts
                .get("global_blend.expected_source_sample_selections"),
            Some(&(global_vertices * 16))
        );
        assert_eq!(
            profile
                .operation_counts
                .get("global_blend.expected_quadrants"),
            Some(&(cells_x * cells_y * 4))
        );
        assert_eq!(
            profile
                .timings
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            [
                "load_source_texture_alpha_masks_exclusive",
                "sample_quantize_and_summarize_vertices_exclusive",
                "collect_quadrant_bases_exclusive",
                "edge_retention_and_texture_selection_exclusive",
                "resolve_texture_usages_exclusive",
            ]
        );
        let lightweight = profile.usages;
        let blended = collect_required_texture_usages_for_options(options).unwrap();
        assert_eq!(lightweight, blended);
        lightweight
    }

    #[test]
    fn lightweight_texture_scan_matches_blended_required_usages() {
        let form_ids = [0x000100, 0x000200, 0x000300, 0x000400];
        let mut descending = [[0u8; 8]; 4];
        for (quadrant, texture_map) in descending.iter_mut().enumerate() {
            texture_map[7] = (form_ids.len() - quadrant) as u8;
        }
        let mut gcvr_maps = [[0xFFu8; 8]; 4];
        for map in &mut gcvr_maps {
            map[4] = 0;
        }
        let mut first_cell = [[0u8; 8]; 4];
        let mut second_cell = [[0u8; 8]; 4];
        for map in &mut first_cell {
            map[6] = 2;
        }
        for map in &mut second_cell {
            map[7] = 1;
        }
        let two = [0x000100, 0x000200];
        let usage_keys = |usages: &[RequiredTextureUsage]| {
            usages
                .iter()
                .map(|usage| {
                    (
                        usage.ltex_form_key.clone(),
                        usage.ground_cover_form_key.clone(),
                    )
                })
                .collect::<Vec<_>>()
        };
        let key = |ltex: &str| (format!("{ltex}:SeventySix.esm"), None::<String>);
        let cases: Vec<(&str, Vec<u8>, Box<dyn Fn(&[RequiredTextureUsage])>)> = vec![
            (
                "every quadrant maps a texture",
                one_cell_btd(0, &form_ids, descending),
                Box::new(move |usages: &[RequiredTextureUsage]| {
                    assert_eq!(
                        usage_keys(usages),
                        [key("000100"), key("000200"), key("000300"), key("000400")]
                    )
                }),
            ),
            (
                "unused additional layer",
                one_cell_btd(0, &two, base_and_additional_texture_maps()),
                Box::new(move |usages: &[RequiredTextureUsage]| assert_eq!(usage_keys(usages), [key("000100")])),
            ),
            (
                "nonzero additional layer",
                one_cell_btd(0x7000, &two, base_and_additional_texture_maps()),
                Box::new(|usages: &[RequiredTextureUsage]| {
                    assert!(
                        usages
                            .iter()
                            .any(|usage| usage.ltex_form_key == "000200:SeventySix.esm")
                    )
                }),
            ),
            (
                "ground cover association",
                btd_row_fixture(
                    0x7000,
                    &two,
                    &[base_and_additional_texture_maps()],
                    &[0x000900],
                    &[gcvr_maps],
                ),
                Box::new(|usages: &[RequiredTextureUsage]| {
                    assert!(usages.iter().any(|usage| {
                        usage.ltex_form_key == "000200:SeventySix.esm"
                            && usage.ground_cover_form_key.as_deref()
                                == Some("000900:SeventySix.esm")
                    }))
                }),
            ),
            (
                "partial range samples its neighbor",
                btd_row_fixture(
                    0,
                    &two,
                    &[first_cell, second_cell],
                    &[],
                    &[[[0; 8]; 4], [[0; 8]; 4]],
                ),
                Box::new(move |usages: &[RequiredTextureUsage]| {
                    assert_eq!(usage_keys(usages), [key("000100"), key("000200")])
                }),
            ),
        ];
        let temp = tempfile::tempdir().expect("tempdir");
        for (index, (label, bytes, check)) in cases.into_iter().enumerate() {
            let btd_path = temp.path().join(format!("case{index}.btd"));
            fs::write(&btd_path, bytes).unwrap();
            let usages = compare_texture_usage_collectors(texture_usage_options(&btd_path, 0, 0));
            eprintln!("case: {label}");
            check(&usages);
        }
    }

    fn base_and_additional_texture_maps() -> [[u8; 8]; 4] {
        let mut maps = [[0u8; 8]; 4];
        for map in &mut maps {
            map[4] = 1;
            map[6] = 2;
        }
        maps
    }

    #[test]
    fn lightweight_texture_scan_reports_malformed_alpha_at_sampling() {
        let btd_path = temp_path("malformed_alpha", "btd");
        let mut bytes = one_cell_btd(
            0x7000,
            &[0x000100, 0x000200],
            base_and_additional_texture_maps(),
        );
        fs::write(&btd_path, &bytes).unwrap();
        let zlib_data_offset = BtdFile::open_header(btd_path.to_str().unwrap())
            .unwrap()
            .zlib_data_offset;
        bytes[zlib_data_offset] ^= 0xFF;
        fs::write(&btd_path, bytes).unwrap();
        let options = texture_usage_options(&btd_path, 0, 0);

        let lightweight_error =
            collect_required_texture_usages_lightweight_for_options(options.clone())
                .unwrap_err()
                .to_string();
        let blended_error = collect_required_texture_usages_for_options(options)
            .unwrap_err()
            .to_string();
        let _ = fs::remove_file(&btd_path);

        assert_eq!(lightweight_error, blended_error);
        assert!(lightweight_error.contains("BTD"));
    }

    const HEIGHT_LAND_BLOCK_LEN_TEST: usize = 49152;

    fn put_u32_le(bytes: &mut [u8], offset: usize, value: u32) {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    fn put_i32_le(bytes: &mut [u8], offset: usize, value: i32) {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    fn put_f32_le(bytes: &mut [u8], offset: usize, value: f32) {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn temp_path(label: &str, ext: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("terrain_btd4_{label}_{unique}.{ext}"))
    }

    #[test]
    fn emits_btd4_sidecar_with_round_tripping_hgts() {
        let height_sample = 0x6000u16;
        let (temp, mut options) = alpha_fallthrough_options();
        let btd_path = std::path::PathBuf::from(&options.btd_path);
        let authoring_dir = temp.path().join("emit_out");
        let btd4_path = temp.path().join("emit_side.btd4");
        options.output_authoring_dir = authoring_dir.display().to_string();
        options.btd4_output_path = btd4_path.display().to_string();
        options.emit_textures = false;

        let output = convert_btd(options, TerrainRecordOutput::ReportOnly).expect("convert");
        assert_eq!(
            output.report.btd4_output_path.as_deref(),
            Some(btd4_path.display().to_string().as_str())
        );
        assert_eq!(
            output.report.operation_counts["global_blend.land_alpha_payload_bytes_released"],
            0
        );
        assert_eq!(
            output.report.operation_counts["btd_cache.cached_land_alpha_payload_bytes_end"],
            2 * 1024 * 1024
        );
        assert!(btd4_path.is_file(), "sidecar file must exist");

        let reader = crate::btd4::Btd4Reader::open(&btd4_path).expect("open sidecar");
        let header = reader.header();
        assert_eq!(header.density, 128);
        assert_eq!(header.cell_min_x, 0);
        assert_eq!(header.cell_max_x, 0);
        assert_eq!(header.plugin_names, vec!["B21_Test.esp".to_string()]);
        assert_eq!(header.height_min.to_bits(), 0.0f32.to_bits());
        assert_eq!(
            header.height_scale.to_bits(),
            (1024.0f32 / u16::MAX as f32).to_bits()
        );

        let cell = reader.cell(0, 0).expect("cell (0,0)");
        let hgts = cell.heights.expect("HGTS present");
        assert_eq!(hgts.len(), 129 * 129);
        assert!(
            hgts.iter().any(|h| *h == height_sample),
            "HGTS should carry the non-zero block value somewhere"
        );

        // HGTS must equal the raw source sampler over the same global coords, and its {0,4,...,128} subset must match
        // the f32 LAND's VHGT source samples.
        let mut btd2 = BtdFile::open(btd_path.to_str().unwrap()).unwrap();
        let probe_options = ConvertOptions {
            source_max_x: 0,
            source_max_y: 0,
            ..clone_options_for_probe(&btd_path)
        };
        let mut probe_cache = SourceCellCache::new(
            btd2.header(),
            &probe_options,
            1,
            1,
            SourceFrame::Fo76Identity,
        )
        .unwrap();
        for vy in 0..=128usize {
            for vx in 0..=128usize {
                let expected = probe_cache.sample_raw_u16(&mut btd2, vx, vy).unwrap();
                assert_eq!(
                    hgts[vy * 129 + vx],
                    expected,
                    "HGTS sample ({vx},{vy}) must equal sample_raw_u16"
                );
            }
        }
        for vy32 in 0..=32usize {
            for vx32 in 0..=32usize {
                let land_source = probe_cache
                    .sample_raw_u16(&mut btd2, vx32 * 4, vy32 * 4)
                    .unwrap();
                assert_eq!(
                    hgts[(vy32 * 4) * 129 + (vx32 * 4)],
                    land_source,
                    "LAND vert ({vx32},{vy32}) must be the matching HGTS sample"
                );
            }
        }

        let _ = fs::remove_file(&btd_path);
        let _ = fs::remove_file(&btd4_path);
        let _ = fs::remove_dir_all(&authoring_dir);
    }

    #[test]
    fn btd4_raw_height_grid_matches_scalar_at_tile_and_world_edges() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("height.btd");
        fs::write(&path, one_cell_btd_constant_height(0)).unwrap();
        let mut btd = BtdFile::open(path.to_str().unwrap()).unwrap();
        let mut header = btd.header().clone();
        header.cell_min_x = -2;
        header.cell_max_x = 0;
        header.cell_min_y = -1;
        header.cell_max_y = 0;
        let options = ConvertOptions {
            source_min_x: -2,
            source_min_y: -1,
            ..clone_options_for_probe(&path)
        };
        let mut cache = SourceCellCache::new(&header, &options, 3, 2, SourceFrame::Fo76Identity).unwrap();
        for y in 0..2 {
            for x in 0..3 {
                let samples = (0..CELL_SOURCE_SAMPLES * CELL_SOURCE_SAMPLES)
                    .map(|i| ((x + 3 * y) * 2917 + i * 31) as u16)
                    .collect();
                cache.raw_cells.insert((-2 + x as i32, -1 + y as i32), samples);
            }
        }
        for y in 0..2 {
            for x in 0..3 {
                let heights = cache.raw_height_grid(&mut btd, x, y).unwrap();
                assert_eq!(heights.len(), 129 * 129);
                for (i, actual) in heights.into_iter().enumerate() {
                    let sx = x * CELL_SOURCE_SAMPLES + i % 129;
                    let sy = y * CELL_SOURCE_SAMPLES + i / 129;
                    assert_eq!(actual, cache.sample_raw_u16(&mut btd, sx, sy).unwrap(), "sample ({sx},{sy})");
                }
            }
        }
    }

    fn clone_options_for_probe(btd_path: &Path) -> ConvertOptions {
        ConvertOptions {
            btd_path: btd_path.display().to_string(),
            output_authoring_dir: String::new(),
            plugin_name: "B21_Test.esp".to_string(),
            worldspace_editor_id: "B21TestWorld".to_string(),
            source_min_x: 0,
            source_min_y: 0,
            source_max_x: 0,
            source_max_y: 0,
            first_form_id: 0x000800,
            world_form_id: 0,
            first_cell_form_id: 0,
            resample_mode: "sample4".to_string(),
            // Empty would write debug/terrain under the crate dir, shared by every test process.
            debug_output_dir: btd_path.with_extension("debug").display().to_string(),
            texture_manifest_path: String::new(),
            water_manifest_path: String::new(),
            emit_textures: false,
            export_heightmap: false,
            debug_flat_land: false,
            preserve_source_ids: false,
            reserved_object_ids: Vec::new(),
            source_worldspace_authoring_dir: String::new(),
            source_worldspace_terrain_ids_json: String::new(),
            heightmap_output_path: String::new(),
            btd4_output_path: String::new(),
            conversion_workers: None,
            land_skip_ground_cover_variants: false,
            reuse_existing_textures: false,
            fresh_id_window: None,
            keyed_ids: None,
        }
    }

    fn lanczos_grid_probe(
        cells_x: usize,
        threads: usize,
    ) -> (std::time::Duration, std::time::Duration) {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("height.btd");
        fs::write(&path, one_cell_btd_constant_height(12345)).unwrap();
        let mut btd = BtdFile::open(path.to_str().unwrap()).unwrap();
        let mut options = clone_options_for_probe(&path);
        options.source_min_x = -2;
        options.source_max_x = cells_x as i32 - 3;
        options.source_max_y = 1;
        let cache = || {
            let mut cache = SourceCellCache::new(
                btd.header(),
                &options,
                cells_x,
                2,
                SourceFrame::Fo76Identity,
            )
            .unwrap();
            for cy in 0..cache.source_height / CELL_SOURCE_SAMPLES {
                for cx in 0..cache.source_width / CELL_SOURCE_SAMPLES {
                    let samples = (0..CELL_SOURCE_SAMPLES * CELL_SOURCE_SAMPLES)
                        .map(|index| {
                            let x = cx * CELL_SOURCE_SAMPLES + index % CELL_SOURCE_SAMPLES;
                            let y = cy * CELL_SOURCE_SAMPLES + index / CELL_SOURCE_SAMPLES;
                            ((x * 719 + y * 157 + x * y) % 65536) as f32 * 0.375 - 9000.0
                        })
                        .collect();
                    cache
                        .cells
                        .insert((options.source_min_x + cx as i32, cy as i32), samples);
                }
            }
            cache
        };
        let mut reference_cache = cache();
        let mut buffered_cache = cache();
        let width = cells_x * LAND_CELL_INTERVALS + 1;
        let height = 2 * LAND_CELL_INTERVALS + 1;
        let started = Instant::now();
        let mut reference = Vec::new();
        for y in 0..height {
            for x in 0..width {
                reference.push(
                    lanczos_target_height(&mut btd, &mut reference_cache, x, y)
                        .unwrap()
                        .to_bits(),
                );
            }
        }
        let reference_time = started.elapsed();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .unwrap();
        let started = Instant::now();
        let grid = pool
            .install(|| {
                build_target_height_grid(
                    &mut btd,
                    &options,
                    cells_x,
                    2,
                    ResampleMode::Lanczos,
                    &mut buffered_cache,
                )
            })
            .unwrap();
        let buffered_time = started.elapsed();
        assert_eq!(
            reference,
            grid.values.iter().map(|v| v.to_bits()).collect::<Vec<_>>()
        );
        (reference_time, buffered_time)
    }

    #[test]
    fn object_id_set_answers_like_a_hash_set() {
        let mut bits = ObjectIdSet::default();
        let mut reference = HashSet::new();
        assert_eq!(bits.max(), None);
        let mut state = 0x2545_F491_u32;
        for step in 0..20_000u32 {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            // Mostly 24-bit ids, some past 2^24 (allocation can run over), some repeats.
            let id = match step % 7 {
                0 => 0x00FF_FFF0 + (state & 0x3F),
                1 => state & 0x0FFF,
                _ => state & 0x00FF_FFFF,
            };
            if step % 5 == 0 {
                assert_eq!(bits.remove(&id), reference.remove(&id), "remove {id:#X}");
            } else {
                assert_eq!(bits.insert(id), reference.insert(id), "insert {id:#X}");
            }
            assert_eq!(bits.contains(&id), reference.contains(&id));
            assert_eq!(bits.contains(&(id ^ 1)), reference.contains(&(id ^ 1)));
            assert_eq!(bits.max(), reference.iter().copied().max(), "max after {id:#X}");
        }
        let started = Instant::now();
        let reserved: ObjectIdSet = (0x800..0x800 + 4_450_000u32).collect();
        let bits_time = started.elapsed();
        let started = Instant::now();
        let hashed: HashSet<u32> = (0x800..0x800 + 4_450_000u32).collect();
        let hash_time = started.elapsed();
        eprintln!("MEASURE 4.45M reserved ids: bit set {bits_time:?}, HashSet {hash_time:?}");
        assert_eq!(reserved.max(), hashed.iter().copied().max());
    }

    fn starfield_lanczos_grid_matches_per_vertex(
        btd: &mut BtdFile,
        options: &ConvertOptions,
        fill: Option<&dyn Fn(usize, usize) -> f32>,
        threads: usize,
    ) -> (std::time::Duration, std::time::Duration, usize) {
        let cells_x = cell_span(options.source_min_x, options.source_max_x).unwrap();
        let cells_y = cell_span(options.source_min_y, options.source_max_y).unwrap();
        let header = btd.header().clone();
        let cache = || {
            let mut cache = SourceCellCache::new(&header, options, cells_x, cells_y, SourceFrame::Starfield).unwrap();
            if let Some(fill) = fill {
                for cy in 0..cache.source_height / CELL_SOURCE_SAMPLES {
                    for cx in 0..cache.source_width / CELL_SOURCE_SAMPLES {
                        let samples = (0..CELL_SOURCE_SAMPLES * CELL_SOURCE_SAMPLES)
                            .map(|i| fill(cx * CELL_SOURCE_SAMPLES + i % CELL_SOURCE_SAMPLES, cy * CELL_SOURCE_SAMPLES + i / CELL_SOURCE_SAMPLES))
                            .collect();
                        cache.cells.insert((cache.source_min_x + cx as i32, cache.source_min_y + cy as i32), samples);
                    }
                }
            }
            cache
        };
        let width = cells_x * LAND_CELL_INTERVALS + 1;
        let height = cells_y * LAND_CELL_INTERVALS + 1;
        let mut reference_cache = cache();
        let started = Instant::now();
        let mut reference = Vec::with_capacity(width * height);
        for y in 0..height {
            for x in 0..width {
                reference.push(lanczos_target_height(btd, &mut reference_cache, x, y).unwrap().to_bits());
            }
        }
        let reference_time = started.elapsed();
        let mut grid_cache = cache();
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
        let started = Instant::now();
        let grid = pool
            .install(|| build_target_height_grid(btd, options, cells_x, cells_y, ResampleMode::Lanczos, &mut grid_cache))
            .unwrap();
        let grid_time = started.elapsed();
        assert_eq!((grid.width, grid.height), (width, height));
        assert!(reference == grid.values.iter().map(|v| v.to_bits()).collect::<Vec<_>>(), "height bits differ");
        (reference_time, grid_time, reference.len())
    }

    #[test]
    fn starfield_lanczos_grid_preserves_per_vertex_bits() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sf.btd");
        fs::write(&path, two_by_two_starfield_btd(12345, 0)).unwrap();
        let mut btd = BtdFile::open(path.to_str().unwrap()).unwrap();
        assert!(btd.header().is_starfield_layout);
        let mut options = clone_options_for_probe(&path);
        options.source_max_x = -1;
        options.source_max_y = -1;
        resolve_full_extent_sentinel(&mut options, btd.header());
        let ramp = |x: usize, y: usize| ((x * 719 + y * 157 + x * y) % 65536) as f32 * 0.375 - 9000.0;
        for threads in [1, 4] {
            starfield_lanczos_grid_matches_per_vertex(&mut btd, &options, Some(&ramp), threads);
        }
        starfield_lanczos_grid_matches_per_vertex(&mut btd, &options, None, 2);
    }

    #[test]
    fn buffered_lanczos_preserves_sample_bits_at_cell_and_world_edges() {
        for threads in [1, 4] {
            lanczos_grid_probe(2, threads);
            lanczos_grid_probe(3, threads);
        }
    }

    fn extract_raw_hex_field(yaml: &str, field_name: &str) -> Option<String> {
        let marker = format!("{field_name}:\n        raw_hex: \"");
        let start = yaml.find(&marker)? + marker.len();
        let end = yaml[start..].find('"')? + start;
        Some(yaml[start..end].to_string())
    }

    #[test]
    fn starfield_layout_converts_to_fo4_cell_window() {
        let temp = tempfile::tempdir().expect("tempdir");
        let btd_path = temp.path().join("starfield.btd");
        fs::write(&btd_path, two_by_two_starfield_btd(0x4321, 0x1357)).expect("write BTD");
        let header = BtdFile::open_header(btd_path.to_str().unwrap()).expect("header");
        assert!(header.is_starfield_layout);
        let (fo4_min_x, fo4_max_x) =
            crate::sf_frame::fo4_cell_range(header.cell_min_x, header.cell_max_x);
        let (fo4_min_y, fo4_max_y) =
            crate::sf_frame::fo4_cell_range(header.cell_min_y, header.cell_max_y);
        let expected_cells = (fo4_max_x - fo4_min_x + 1) * (fo4_max_y - fo4_min_y + 1);

        let mut options = clone_options_for_probe(&btd_path);
        options.source_max_x = -1;
        options.source_max_y = -1;
        options.resample_mode = "lanczos".to_string();
        let usages = collect_required_texture_usages_lightweight_for_options(options.clone())
            .expect("Starfield texture scan");
        assert!(usages.iter().all(|usage| usage.ground_cover_form_key.is_none()));
        let output = convert_btd(options, TerrainRecordOutput::CollectOnly).expect("convert");

        assert!(expected_cells > 0);
        assert_eq!(output.report.cells_written as i32, expected_cells);
        let cells = output
            .authoring
            .records
            .iter()
            .filter(|record| record.signature == "CELL")
            .count();
        assert_eq!(cells as i32, expected_cells);
    }

    /// The golden VHGT hex predates the Starfield frame: the FO76 identity path must stay bit-identical, so a change
    /// here means shared height code was altered instead of branched on `SourceFrame`.
    #[test]
    fn fo76_identity_frame_is_bit_identical() {
        let height_sample = 12345u16;
        let btd_bytes = one_cell_btd_constant_height(height_sample);
        let btd_path = temp_path("golden_identity", "btd");
        fs::write(&btd_path, &btd_bytes).unwrap();

        let options = clone_options_for_probe(&btd_path);
        let output = convert_btd(options, TerrainRecordOutput::CollectOnly).expect("convert");
        let _ = fs::remove_file(&btd_path);

        let cell_record = output
            .authoring
            .records
            .iter()
            .find(|record| record.signature == "CELL")
            .expect("CELL record present");
        let vhgt_hex = extract_raw_hex_field(&cell_record.yaml, "VertexHeightMap")
            .expect("VertexHeightMap raw_hex present");

        assert_eq!(
            vhgt_hex,
            "0000000000180000E8180000E8180000E81800000000000000000000000000000000000000180000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000E8180000E8180000E8180000E81800000000000000000000000000000000000000180000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000E8180000E8180000E8180000E81800000000000000000000000000000000000000180000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000E8180000E8180000E8180000E81800000000000000000000000000000000000000180000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
        );
    }

}
